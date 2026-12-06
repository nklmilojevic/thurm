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
    let value: toml_edit::Value = value.parse().map_err(|e| format!("{value:?}: {e}"))?;
    let mut doc: toml_edit::DocumentMut = text.parse().map_err(|e| format!("{e}"))?;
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
/// when the overlay already sets it (it would win over the file otherwise).
pub fn write_setting(key: &str, value: &str) -> Result<(), String> {
    let config = config_path();
    if overlay_holds(&config, key) {
        return overlay::write(&config, key, Some(value));
    }
    edit_config(|text| with_setting(text, key, value))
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
/// missing), atomically.
pub fn edit_config(edit: impl FnOnce(&str) -> Result<String, String>) -> Result<(), String> {
    let path = ensure_default_config().map_err(|e| e.to_string())?;
    let text = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
    let out = edit(&text)?;
    replace_file(&path, out.as_bytes()).map_err(|e| format!("{}: {e}", path.display()))
}

/// Replaces the contents of `path` atomically, keeping what the user set up around it: a
/// symlink (a Home Manager or dotfiles link) stays a link and its target gets the new
/// contents, and the file keeps its permissions (a new file is private; modes on unix only).
pub fn replace_file(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    replace_file_impl(path, contents, false)
}

/// Like [`replace_file`], but unconditionally enforces `0o600` permissions via `fchmod` before
/// `fsync` and atomic `rename` (even if the existing file had looser permissions such as `0o644`).
/// Use whenever the written file contains inline secrets such as WireGuard keys.
pub fn replace_file_private(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    replace_file_impl(path, contents, true)
}

fn replace_file_impl(path: &Path, contents: &[u8], force_private: bool) -> std::io::Result<()> {
    use std::io::Write;
    #[cfg(not(unix))]
    let _ = force_private;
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
    let mode = if force_private {
        0o600
    } else {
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
            !window.sidebar_all_workspaces
                && !window.sidebar_active_only
                && !window.sidebar_compact,
            "opt-in"
        );
        let out = with_setting(&out, "window.sidebar_group_by_repo", "false").unwrap();
        let out = with_setting(&out, "window.sidebar_all_workspaces", "true").unwrap();
        let out = with_setting(&out, "window.sidebar_active_only", "true").unwrap();
        let out = with_setting(&out, "window.sidebar_compact", "true").unwrap();
        let window = Config::parse(&out).unwrap().window;
        assert!(!window.sidebar_group_by_repo);
        assert!(
            window.sidebar_all_workspaces && window.sidebar_active_only && window.sidebar_compact
        );
        assert!(
            !window.sidebar_by_host && window.sidebar_host.is_empty(),
            "opt-in"
        );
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
        static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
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
}
