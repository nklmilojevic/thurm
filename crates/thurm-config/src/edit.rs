use std::path::Path;

use crate::Config;
use crate::migrate::ensure_default_config;
use crate::overlay;
use crate::paths::config_path;
use crate::themes::ThemeSpec;

/// Returns `text` (a config file) with `colors.theme` set to `spec`, keeping comments and
/// formatting. Fails if the result would not be a valid config.
pub fn with_theme(text: &str, spec: &ThemeSpec) -> Result<String, String> {
    with_setting(text, "colors.theme", &format!("{:?}", spec.to_string()))
}

pub(crate) fn is_secret_key(key: &str) -> bool {
    key == "ai.api_key"
        || (key.starts_with("wireguard.")
            && (key.ends_with(".private_key") || key.ends_with(".preshared_key")))
}

/// Returns `text` (a config file) with `key` ("section.name") set to `value`, a TOML value
/// literal (`"sidebar"`, `240.0`, `true`), keeping comments and formatting. Fails if the
/// result is not a valid config.
pub fn with_setting(text: &str, key: &str, value: &str) -> Result<String, String> {
    if key == "config_version" {
        return Err("config_version cannot be changed via with_setting".into());
    }
    let segments: Vec<&str> = key.split('.').collect();
    if key.is_empty() || segments.len() > 4 || segments.iter().any(|s| s.is_empty()) {
        return Err(format!(
            "expected a dotted key of 1 to 4 non-empty segments, got {key:?}"
        ));
    }
    let secret = is_secret_key(key);
    let value: toml_edit::Value = value.parse().map_err(|e: toml_edit::TomlError| {
        if secret {
            format!("{key}: invalid TOML value ({})", e.message())
        } else {
            format!("{value:?}: {e}")
        }
    })?;
    let mut doc: toml_edit::DocumentMut = text
        .parse()
        .map_err(|e: toml_edit::TomlError| format_toml_error(text, e.message(), e.span()))?;
    let seed_notice = match segments.as_slice() {
        ["notifications", state, _]
            if matches!(
                *state,
                "working" | "waiting" | "blocked" | "finished" | "failed" | "idle"
            ) && doc.get("notifications").and_then(|n| n.get(*state)).is_none() =>
        {
            let notifs = Config::parse(text)?.notifications;
            let rule = match *state {
                "working" => notifs.working,
                "waiting" => notifs.waiting,
                "blocked" => notifs.blocked,
                "finished" => notifs.finished,
                "failed" => notifs.failed,
                _ => notifs.idle,
            };
            Some(rule)
        }
        _ => None,
    };
    let mut table: &mut dyn toml_edit::TableLike = doc.as_table_mut();
    for section in &segments[..segments.len() - 1] {
        table = table
            .entry(section)
            .or_insert_with(toml_edit::table)
            .as_table_like_mut()
            .ok_or_else(|| format!("[{section}] is not a table"))?;
    }
    if let Some(rule) = seed_notice {
        table.insert(
            "tab_indicator",
            toml_edit::Item::Value(toml_edit::Value::from(rule.tab_indicator)),
        );
        table.insert(
            "notify",
            toml_edit::Item::Value(toml_edit::Value::from(rule.notify)),
        );
        table.insert(
            "badge",
            toml_edit::Item::Value(toml_edit::Value::from(rule.badge)),
        );
        table.insert(
            "sound",
            toml_edit::Item::Value(toml_edit::Value::from(rule.sound)),
        );
    }
    let name = segments[segments.len() - 1];
    match table.get_mut(name) {
        Some(item) => {
            let Some(existing) = item.as_value_mut() else {
                return Err(format!("{key:?} is not a scalar setting"));
            };
            // Replace just the value: the key keeps its leading comment, the value its trailing one.
            let decor = existing.decor().clone();
            *existing = value;
            *existing.decor_mut() = decor;
        }
        None => {
            table.insert(name, toml_edit::Item::Value(value));
        }
    }
    let out = doc.to_string();
    check_edit(text, &out)?;
    Ok(out)
}

/// A command-line value as a TOML literal: anything TOML parses as a value is used as is
/// (`true`, `240.0`, `"x"`), a bare word becomes a string.
pub fn value_literal(v: &str) -> String {
    if v.parse::<toml_edit::Value>().is_ok() {
        v.to_owned()
    } else {
        toml_edit::Value::from(v).to_string()
    }
}

/// Persist `spec` as the theme in the config file (created from the default if missing).
pub fn write_theme(spec: &ThemeSpec) -> Result<(), String> {
    write_setting(
        "colors.theme",
        &toml_edit::Value::from(spec.to_string()).to_string(),
    )
}

/// Persist one setting (see [`with_setting`]) in the config file, or in the settings overlay
/// when the overlay already sets it (it would win over the file otherwise) or when setting
/// `ai.api_key` (written `0o600` via [`overlay::write`]).
pub fn write_setting(key: &str, value: &str) -> Result<(), String> {
    let config = config_path();
    if key == "ai.api_key" {
        let parsed: toml_edit::Value = value.parse().map_err(|e: toml_edit::TomlError| {
            format!("{key}: invalid TOML value ({})", e.message())
        })?;
        let literal = match parsed.as_str() {
            Some(s) if s.trim().is_empty() => None,
            _ => Some(value),
        };
        return overlay::write(&config, key, literal);
    }
    if overlay_holds(&config, key) {
        return overlay::write(&config, key, Some(value));
    }
    edit_config(|text| with_setting(text, key, value))
}

/// Persists a batch of `(key, toml_value_literal)` settings as a single atomic config edit.
///
/// Chooses one destination under `.settings.toml.lock`: uses `settings.toml` whenever `config.toml`
/// is read-only, any key is `ai.api_key`, or `settings.toml` already overrides any requested key;
/// otherwise edits `config.toml` directly. Validates the full resulting configuration before
/// writing so partial updates never hit disk.
pub fn write_settings(updates: &[(&str, &str)]) -> Result<(), String> {
    if updates.is_empty() {
        return Ok(());
    }
    let config = config_path();
    let _lock = overlay::lock_beside(&config)?;
    let overlay_text = overlay::read(&overlay::path_beside(&config)).unwrap_or_default();
    let use_overlay = config_read_only(&config)
        || updates
            .iter()
            .any(|&(k, _)| k == "ai.api_key" || overlay::holds(&overlay_text, k));
    if use_overlay {
        let mut batch = Vec::with_capacity(updates.len());
        for &(key, value) in updates {
            let literal = if key == "ai.api_key" {
                let parsed: toml_edit::Value =
                    value.parse().map_err(|e: toml_edit::TomlError| {
                        format!("{key}: invalid TOML value ({})", e.message())
                    })?;
                match parsed.as_str() {
                    Some(s) if s.trim().is_empty() => None,
                    _ => Some(value),
                }
            } else {
                Some(value)
            };
            batch.push((key, literal));
        }
        return overlay::write_batch_locked(&config, &batch);
    }

    let path = ensure_default_config().map_err(|e| e.to_string())?;
    let text = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
    let mut out = text;
    for &(key, value) in updates {
        out = with_setting(&out, key, value)?;
    }
    let has_secrets = overlay::has_inline_secrets(&out);
    let res = if has_secrets {
        replace_file_private(&path, out.as_bytes())
    } else {
        replace_file(&path, out.as_bytes())
    }
    .map_err(|e| format!("{}: {e}", path.display()));
    if has_secrets {
        crate::wireguard::zeroize_string(&mut out);
    }
    res
}

/// Whether the settings overlay beside `config` sets `key`. An overlay that can't be read is
/// skipped by loading too (with a warning), so it holds nothing here either.
pub(crate) fn overlay_holds(config: &Path, key: &str) -> bool {
    overlay::read(&overlay::path_beside(config)).is_ok_and(|text| overlay::holds(&text, key))
}

/// Whether `config` exists and can't be written, as a file Home Manager links into the Nix
/// store.
pub fn config_read_only(config: &Path) -> bool {
    std::fs::metadata(config).is_ok_and(|m| m.permissions().readonly())
}

/// Rewrites the config file with `edit` applied to its text (created from the default if
/// missing), atomically, serialized with `.settings.toml.lock`. Enforces `0o600` private write
/// (`replace_file_private`, refusing symlinks via `O_NOFOLLOW`) whenever inline secrets exist.
pub fn edit_config(edit: impl FnOnce(&str) -> Result<String, String>) -> Result<(), String> {
    let path = ensure_default_config().map_err(|e| e.to_string())?;
    let _lock = overlay::lock_beside(&path)?;
    let text = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
    let mut out = edit(&text)?;
    let has_secrets = overlay::has_inline_secrets(&out);
    let res = if has_secrets {
        replace_file_private(&path, out.as_bytes())
    } else {
        replace_file(&path, out.as_bytes())
    }
    .map_err(|e| format!("{}: {e}", path.display()));
    if has_secrets {
        crate::wireguard::zeroize_string(&mut out);
    }
    res
}

/// Replaces the contents of `path` atomically, keeping what the user set up around it: a
/// symlink (a Home Manager or dotfiles link) stays a link and its target gets the new
/// contents, and the file keeps its permissions (a new file is private; modes on unix only).
pub fn replace_file(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let target = match std::fs::canonicalize(path) {
        Ok(t) => t,
        // A link to a file that doesn't exist yet: create that file, keep the link.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // Follow the chain of links to the missing file at its end.
            let mut at = path.to_owned();
            for _ in 0..40 {
                match std::fs::symlink_metadata(&at) {
                    Ok(m) if m.file_type().is_symlink() => {
                        let link = std::fs::read_link(&at)?;
                        at = match at.parent() {
                            Some(dir) if link.is_relative() => dir.join(link),
                            _ => link,
                        };
                    }
                    _ => break,
                }
            }
            at
        }
        Err(e) => return Err(e),
    };
    #[cfg(unix)]
    let mode = {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(&target)
            .map(|m| m.permissions().mode() & 0o7777)
            .unwrap_or(0o600)
    };
    let name = target
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = target.with_file_name(format!(".{name}.tmp{}-{seq}", std::process::id()));
    // Only a file this call created is removed on failure.
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut f = options.open(&tmp)?;
    let result = (|| {
        f.write_all(contents)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            f.set_permissions(std::fs::Permissions::from_mode(mode))?;
        }
        f.sync_all()?;
        std::fs::rename(&tmp, &target)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// Opens `dir` as a directory without following a symlink at `dir` itself (`O_NOFOLLOW`).
#[cfg(unix)]
pub(crate) fn open_dir_nofollow(dir: &Path) -> std::io::Result<std::os::fd::OwnedFd> {
    use std::ffi::CString;
    use std::os::fd::FromRawFd;
    use std::os::unix::ffi::OsStrExt;
    let c_dir = CString::new(dir.as_os_str().as_bytes()).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "directory path contains interior NUL byte",
        )
    })?;
    let fd = unsafe {
        libc::open(
            c_dir.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `fd` is a newly opened, valid file descriptor owned exclusively by this function.
    Ok(unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) })
}

/// Atomically writes `contents` to `path` with strict `0o600` permissions and symlink refusal.
///
/// On Unix, opens the parent directory with `O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC`,
/// rejects a symlinked or non-regular destination file via `fstatat(..., AT_SYMLINK_NOFOLLOW)`,
/// creates a private temp file via `openat(..., O_WRONLY | O_CREAT | O_EXCL | O_NOFOLLOW | O_CLOEXEC, 0o600)`
/// retrying on `EEXIST`, enforces `fchmod(0o600)`, writes + `fsync(tmp_fd)`, commits with
/// `renameat`, and `fsync`s the parent directory. Use whenever the file contains inline secrets
/// such as WireGuard keys.
#[cfg(unix)]
pub fn replace_file_private(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    use std::ffi::CString;
    use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;

    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let file_name = path.file_name().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "missing file name")
    })?;
    let c_dst = CString::new(file_name.as_bytes()).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "file name contains interior NUL byte",
        )
    })?;

    let dir_fd = open_dir_nofollow(parent)?;

    // Reject symlinked or non-regular targets when writing secrets.
    let mut dst_st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe {
        libc::fstatat(
            dir_fd.as_raw_fd(),
            c_dst.as_ptr(),
            &mut dst_st,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } == 0
    {
        if (dst_st.st_mode & libc::S_IFMT) != libc::S_IFREG {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "refusing to write inline WireGuard secrets through a symlink or non-regular file; use a regular file or reference a 0600 private_key_file / config_file instead",
            ));
        }
    } else {
        let err = std::io::Error::last_os_error();
        if err.kind() != std::io::ErrorKind::NotFound {
            return Err(err);
        }
    }

    let name = file_name.to_string_lossy();
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let (tmp_fd, c_tmp) = {
        let mut created = None;
        for _ in 0..64 {
            let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let tmp_name = format!(".{name}.tmp.{}-{seq}", std::process::id());
            let c_tmp = CString::new(tmp_name.as_bytes()).map_err(|_| {
                std::io::Error::new(std::io::ErrorKind::InvalidInput, "invalid temp file name")
            })?;
            let fd = unsafe {
                libc::openat(
                    dir_fd.as_raw_fd(),
                    c_tmp.as_ptr(),
                    libc::O_WRONLY
                        | libc::O_CREAT
                        | libc::O_EXCL
                        | libc::O_NOFOLLOW
                        | libc::O_CLOEXEC,
                    0o600 as libc::c_uint,
                )
            };
            if fd >= 0 {
                // SAFETY: newly created exclusive fd owned here.
                created = Some((unsafe { OwnedFd::from_raw_fd(fd) }, c_tmp));
                break;
            }
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::AlreadyExists {
                continue;
            }
            return Err(err);
        }
        created.ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "could not allocate unique temp file",
            )
        })?
    };

    let write_res = (|| -> std::io::Result<()> {
        if unsafe { libc::fchmod(tmp_fd.as_raw_fd(), 0o600 as libc::mode_t) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        let mut written = 0usize;
        while written < contents.len() {
            let n = unsafe {
                libc::write(
                    tmp_fd.as_raw_fd(),
                    contents[written..].as_ptr().cast(),
                    contents.len() - written,
                )
            };
            if n < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            }
            if n == 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::WriteZero,
                    "write returned 0 bytes",
                ));
            }
            written += n as usize;
        }
        if unsafe { libc::fsync(tmp_fd.as_raw_fd()) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        let raw_fd = tmp_fd.into_raw_fd();
        if unsafe { libc::close(raw_fd) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        if unsafe {
            libc::renameat(
                dir_fd.as_raw_fd(),
                c_tmp.as_ptr(),
                dir_fd.as_raw_fd(),
                c_dst.as_ptr(),
            )
        } != 0
        {
            return Err(std::io::Error::last_os_error());
        }
        let _ = unsafe { libc::fsync(dir_fd.as_raw_fd()) };
        Ok(())
    })();

    if write_res.is_err() {
        unsafe { libc::unlinkat(dir_fd.as_raw_fd(), c_tmp.as_ptr(), 0) };
    }
    write_res
}

/// Atomically replaces `path` with `contents` (on non-Unix targets, delegates to [`replace_file`]).
#[cfg(not(unix))]
pub fn replace_file_private(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    replace_file(path, contents)
}

/// Formats a TOML parse error with line/column coordinates WITHOUT quoting source snippets so
/// inline secrets (such as WireGuard `private_key` / `preshared_key`) can never leak into
/// warnings, `thurm_settings_json()`, or FFI error strings.
pub(crate) fn format_toml_error(
    source: &str,
    message: &str,
    span: Option<std::ops::Range<usize>>,
) -> String {
    if let Some(range) = span
        && range.start <= source.len()
        && source.is_char_boundary(range.start)
    {
        let prefix = &source[..range.start];
        let line = prefix.bytes().filter(|&b| b == b'\n').count() + 1;
        let col = prefix
            .rsplit_once('\n')
            .map_or(prefix.chars().count(), |(_, tail)| tail.chars().count())
            + 1;
        return format!("TOML parse error at line {line}, column {col}: {message}");
    }
    format!("TOML parse error: {message}")
}

/// Validates `after`, an edit of the config text `before`: it must parse, and add no unknown
/// key (a typo in `thurm set`). Unknown keys `before` already had (settings of a newer build)
/// stay.
pub(crate) fn check_edit(before: &str, after: &str) -> Result<(), String> {
    let (_, new) = Config::parse_with_warnings(after)?;
    let old = Config::parse_with_warnings(before)
        .map(|(_, w)| w)
        .unwrap_or_default();
    match new.into_iter().find(|w| !old.contains(w)) {
        Some(w) => Err(w),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DEFAULT_CONFIG_TOML, TabStyle};

    #[test]
    fn an_unreadable_overlay_holds_nothing() {
        let dir = std::env::temp_dir().join(format!("thurm-overlay-holds-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let config = dir.join("config.toml");
        std::fs::write(&config, "").unwrap();
        let overlay = overlay::path_beside(&config);
        std::fs::write(&overlay, "[font]\nsize = 14.0\n").unwrap();
        assert!(overlay_holds(&config, "font.size"));
        std::fs::remove_file(&overlay).unwrap();
        std::fs::create_dir(&overlay).unwrap();
        assert!(!overlay_holds(&config, "font.size"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn settings_written_and_validated() {
        let out = with_setting(DEFAULT_CONFIG_TOML, "window.tab_style", "\"native\"").unwrap();
        assert_eq!(
            Config::parse(&out).unwrap().window.tab_style,
            TabStyle::Native
        );
        assert!(out.contains("# Tabs:"), "comments kept");
        let out = with_setting(&out, "window.sidebar_width", "300.0").unwrap();
        assert_eq!(Config::parse(&out).unwrap().window.sidebar_width, 300.0);
        let window = Config::parse(&out).unwrap().window;
        assert!(window.sidebar_group_by_repo, "grouped by default");
        assert!(
            !window.sidebar_all_workspaces && !window.sidebar_active_only,
            "opt-in"
        );
        assert!(window.sidebar_compact, "compact by default");
        assert!(
            window.sidebar_by_host && window.sidebar_host.is_empty(),
            "all hosts by default"
        );
        let out = with_setting(&out, "window.sidebar_group_by_repo", "false").unwrap();
        let out = with_setting(&out, "window.sidebar_all_workspaces", "true").unwrap();
        let out = with_setting(&out, "window.sidebar_active_only", "true").unwrap();
        let out = with_setting(&out, "window.sidebar_compact", "false").unwrap();
        let window = Config::parse(&out).unwrap().window;
        assert!(!window.sidebar_group_by_repo);
        assert!(
            window.sidebar_all_workspaces && window.sidebar_active_only && !window.sidebar_compact
        );
        let out = with_setting(&out, "window.sidebar_compact", "true").unwrap();
        assert!(Config::parse(&out).unwrap().window.sidebar_compact);
        let out = with_setting(&out, "window.sidebar_by_host", "false").unwrap();
        assert!(!Config::parse(&out).unwrap().window.sidebar_by_host);
        let out = with_setting(&out, "window.sidebar_by_host", "true").unwrap();
        let out = with_setting(&out, "window.sidebar_host", "\"devbox\"").unwrap();
        let window = Config::parse(&out).unwrap().window;
        assert!(window.sidebar_by_host);
        assert_eq!(window.sidebar_host, "devbox");
        // As the Mac app escapes a host name (`SessionManager.tomlString`).
        let out = with_setting(&out, "window.sidebar_host", r#""dev\"box\\x\u0001""#).unwrap();
        let window = Config::parse(&out).unwrap().window;
        assert_eq!(window.sidebar_host, "dev\"box\\x\u{1}");
        let window = Config::parse(&out).unwrap().window;
        assert!(
            !window.sidebar_usage_claude
                && !window.sidebar_usage_codex
                && !window.sidebar_usage_agy,
            "opt-in"
        );
        let out = with_setting(&out, "window.sidebar_usage_codex", "true").unwrap();
        let out = with_setting(&out, "window.sidebar_usage_agy", "true").unwrap();
        let window = Config::parse(&out).unwrap().window;
        assert!(
            !window.sidebar_usage_claude
                && window.sidebar_usage_codex
                && window.sidebar_usage_agy
        );
        assert!(with_setting(&out, "window.tab_style", "\"diagonal\"").is_err());
        assert!(with_setting(&out, "window.nope", "1").is_err());
        assert!(with_setting(&out, "tab_style", "1").is_err());
        assert!(with_setting(&out, "config_version", "1").is_err());
        assert!(with_setting(&out, "window", "\"not-a-table\"").is_err());
        assert!(with_setting("[[remote]]\nname = \"box\"\nhost = \"box\"\n", "remote", "\"nope\"").is_err());
        let with_notif = with_setting(&out, "notifications.working.notify", "true").unwrap();
        assert!(Config::parse(&with_notif).unwrap().notifications.working.notify);
        let with_wait_sound = with_setting("", "notifications.waiting.sound", "\"none\"").unwrap();
        let wait_cfg = Config::parse(&with_wait_sound).unwrap().notifications.waiting;
        assert_eq!(wait_cfg.sound, "none");
        assert!(wait_cfg.notify && wait_cfg.badge && wait_cfg.tab_indicator);
        assert!(with_setting(&out, "notifications.working.bogus", "true").is_err());

        let with_agent = with_setting(&out, "ssh_agent", "\"1password\"").unwrap();
        assert_eq!(Config::parse(&with_agent).unwrap().ssh_agent, crate::SshAgent::OnePassword);
        assert_eq!(value_literal("sidebar"), "\"sidebar\"");
        assert_eq!(value_literal("300.0"), "300.0");
        assert_eq!(value_literal("true"), "true");
    }

    #[test]
    fn theme_written_preserving_comments() {
        let spec = ThemeSpec::single("nord");
        let out = with_theme(DEFAULT_CONFIG_TOML, &spec).unwrap();
        assert!(out.contains("# Built-in: thurm"));
        assert_eq!(
            Config::parse(&out).unwrap().colors.theme.as_deref(),
            Some("nord")
        );

        let out = with_theme("[font]\nsize = 14.0\n", &ThemeSpec::parse("light:a,dark:b")).unwrap();
        assert!(out.contains("size = 14.0"));
        assert_eq!(
            Config::parse(&out).unwrap().colors.theme.as_deref(),
            Some("light:a,dark:b")
        );
        let out = with_theme(&out, &spec).unwrap();
        assert_eq!(out.matches("theme =").count(), 1);
    }

    #[test]
    fn value_literals_are_valid_toml() {
        for v in [
            "plain",
            "tab\there",
            "esc\u{1b}[31m",
            "quote\"and\\slash",
            "snow ☃",
        ] {
            let lit = value_literal(v);
            let parsed: toml_edit::Value = lit.parse().unwrap_or_else(|e| panic!("{lit}: {e}"));
            assert_eq!(parsed.as_str(), Some(v), "{lit}");
        }
        assert_eq!(value_literal("true"), "true");
        assert_eq!(value_literal("240.0"), "240.0");
    }

    #[test]
    fn replacing_a_file_keeps_links_and_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("thurm-replace-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("dotfiles")).unwrap();
        let real = dir.join("dotfiles/config.toml");
        std::fs::write(&real, "old").unwrap();
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o640)).unwrap();
        let link = dir.join("config.toml");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        replace_file(&link, b"new").unwrap();
        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(std::fs::read_to_string(&real).unwrap(), "new");
        let mode = std::fs::metadata(&real).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o640);
        // A link to a file not created yet stays a link.
        let dangling = dir.join("dangling.toml");
        std::os::unix::fs::symlink("dotfiles/later.toml", &dangling).unwrap();
        replace_file(&dangling, b"x").unwrap();
        assert!(
            std::fs::symlink_metadata(&dangling)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("dotfiles/later.toml")).unwrap(),
            "x"
        );
        // And a chain of links ending at a missing file.
        std::os::unix::fs::symlink("hop.toml", dir.join("chain.toml")).unwrap();
        std::os::unix::fs::symlink("dotfiles/end.toml", dir.join("hop.toml")).unwrap();
        replace_file(&dir.join("chain.toml"), b"y").unwrap();
        for l in ["chain.toml", "hop.toml"] {
            assert!(
                std::fs::symlink_metadata(dir.join(l))
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );
        }
        assert_eq!(
            std::fs::read_to_string(dir.join("dotfiles/end.toml")).unwrap(),
            "y"
        );
        // Someone else's leftover temporary file is not deleted.
        let leftover = dir.join(format!("dotfiles/.config.toml.tmp{}", std::process::id()));
        std::fs::write(&leftover, "keep").unwrap();
        replace_file(&link, b"newer").unwrap();
        assert_eq!(std::fs::read_to_string(&leftover).unwrap(), "keep");
        // A new file is private.
        let fresh = dir.join("fresh.json");
        replace_file(&fresh, b"{}").unwrap();
        let mode = std::fs::metadata(&fresh).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let _ = std::fs::remove_dir_all(dir);
    }

    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn write_theme_quotes_numeric_and_boolean_like_names() {
        struct ConfigDirGuard(Option<std::ffi::OsString>);
        impl Drop for ConfigDirGuard {
            fn drop(&mut self) {
                unsafe {
                    match &self.0 {
                        Some(prev) => std::env::set_var("THURM_CONFIG_DIR", prev),
                        None => std::env::remove_var("THURM_CONFIG_DIR"),
                    }
                }
            }
        }
        let _lock = ENV_LOCK.lock().unwrap();
        let dir = std::env::temp_dir().join(format!("thurm-write-theme-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let _guard = ConfigDirGuard(std::env::var_os("THURM_CONFIG_DIR"));
        unsafe {
            std::env::set_var("THURM_CONFIG_DIR", &dir);
        }

        for raw in ["true", "false", "1984", "light:true,dark:1984"] {
            let spec = ThemeSpec::parse(raw);
            write_theme(&spec).unwrap();
            let cfg = Config::load().unwrap();
            assert_eq!(cfg.colors.theme.as_deref(), Some(raw), "raw={raw}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_setting_and_edit_config_enforce_private_mode_for_ai_api_key() {
        struct ConfigDirGuard(Option<std::ffi::OsString>);
        impl Drop for ConfigDirGuard {
            fn drop(&mut self) {
                unsafe {
                    match &self.0 {
                        Some(prev) => std::env::set_var("THURM_CONFIG_DIR", prev),
                        None => std::env::remove_var("THURM_CONFIG_DIR"),
                    }
                }
            }
        }
        let _lock = ENV_LOCK.lock().unwrap();
        let dir = std::env::temp_dir().join(format!("thurm-write-ai-key-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let _guard = ConfigDirGuard(std::env::var_os("THURM_CONFIG_DIR"));
        unsafe {
            std::env::set_var("THURM_CONFIG_DIR", &dir);
        }

        let cfg_path = dir.join("config.toml");
        std::fs::write(&cfg_path, DEFAULT_CONFIG_TOML).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&cfg_path, std::fs::Permissions::from_mode(0o644)).unwrap();
        }

        // Reject sentinel via write_setting.
        assert!(write_setting("ai.api_key", "\"[REDACTED]\"").is_err());

        // write_setting("ai.api_key", ...) writes settings.toml with 0600.
        let secret = "sk-write-setting-1234567890abcdef";
        write_setting("ai.api_key", &format!("\"{secret}\"")).unwrap();
        let overlay_path = overlay::path_beside(&cfg_path);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&overlay_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        assert_eq!(
            Config::load().unwrap().ai.api_key.as_ref().map(|s| s.expose().to_owned()),
            Some(secret.to_owned())
        );

        // Reject malformed TOML literals via write_setting without leaking secret value.
        for bad_lit in [
            &format!("\"{secret}"),
            secret,
            &format!("\"{secret}\" trailing"),
        ] {
            let err = write_setting("ai.api_key", bad_lit).unwrap_err();
            assert!(
                !err.contains(secret),
                "write_setting leaked secret on malformed literal {bad_lit:?}: {err}"
            );
        }

        // Clearing via empty string removes from overlay.
        write_setting("ai.api_key", "\"\"").unwrap();
        assert!(Config::load().unwrap().ai.api_key.is_none());

        // edit_config with inline ai.api_key enforces 0600 on config.toml too.
        edit_config(|text| with_setting(text, "ai.api_key", &format!("\"{secret}\""))).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&cfg_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
