//! The settings window's overlay: `settings.toml` beside `config.toml`.
//!
//! `config.toml` may be a read-only link (Home Manager points it into the Nix store), so the
//! settings window writes here instead. Tables merge key by key and the overlay wins per key; a
//! key the overlay leaves out comes from `config.toml`, then from the default. Migrations only
//! ever rewrite `config.toml`.

use std::io;
use std::path::{Path, PathBuf};

use toml::{Table, Value};
use toml_edit::{DocumentMut, Item, TableLike};

use crate::{
    AgentPolicyConfig, AgentPolicyRule, Config, MAX_POLICY_RULES, PolicyAction, PolicyDefault,
    replace_file, replace_file_private,
};

const FILE: &str = "settings.toml";

#[cfg(unix)]
const LOCK_FILE: &str = ".settings.toml.lock";

const HEADER: &str = "# Changed in Thurm's settings window. These win over config.toml, setting by\n\
# setting. Remove a line (or use Reset in the window) to go back to config.toml.\n";

/// Exclusive advisory lock on `.settings.toml.lock` beside `config.toml`, serializing
/// read-modify-write sequences across threads and processes.
#[cfg(unix)]
pub(crate) struct OverlayLock {
    fd: std::os::fd::OwnedFd,
}

#[cfg(unix)]
impl Drop for OverlayLock {
    fn drop(&mut self) {
        use std::os::fd::AsRawFd;
        // SAFETY: `self.fd` is an open lock file descriptor exclusively owned by `self`.
        unsafe {
            libc::flock(self.fd.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

#[cfg(not(unix))]
pub(crate) struct OverlayLock;

/// Acquires an exclusive advisory lock (`flock(LOCK_EX)`) on `.settings.toml.lock` beside
/// `config`. Never hold this lock while acquiring `thurm-ffi`'s `MANAGER` lock.
#[cfg(unix)]
pub(crate) fn lock_beside(config: &Path) -> Result<OverlayLock, String> {
    use std::ffi::CString;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

    let parent = config
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    let dir_fd =
        crate::edit::open_dir_nofollow(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    let c_lock = CString::new(LOCK_FILE).expect("lock filename has no NUL");
    // Open existing first, falling back to `O_CREAT | O_EXCL | O_NOFOLLOW` on `ENOENT` and
    // retrying on `EEXIST`/`ENOENT` so concurrent first-time creators avoid macOS XNU's
    // `O_CREAT | O_NOFOLLOW` VFS creation race.
    let owned = {
        let mut opened = None;
        for _ in 0..16 {
            let fd = unsafe {
                libc::openat(
                    dir_fd.as_raw_fd(),
                    c_lock.as_ptr(),
                    libc::O_RDWR | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
            if fd >= 0 {
                // SAFETY: `fd` is a newly opened descriptor exclusively owned here.
                opened = Some(unsafe { OwnedFd::from_raw_fd(fd) });
                break;
            }
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            if err.kind() != io::ErrorKind::NotFound {
                return Err(format!("{}: {err}", parent.join(LOCK_FILE).display()));
            }
            let fd = unsafe {
                libc::openat(
                    dir_fd.as_raw_fd(),
                    c_lock.as_ptr(),
                    libc::O_RDWR
                        | libc::O_CREAT
                        | libc::O_EXCL
                        | libc::O_NOFOLLOW
                        | libc::O_CLOEXEC,
                    0o600 as libc::c_uint,
                )
            };
            if fd >= 0 {
                // SAFETY: `fd` is a newly created descriptor exclusively owned here.
                opened = Some(unsafe { OwnedFd::from_raw_fd(fd) });
                break;
            }
            let err = io::Error::last_os_error();
            if matches!(
                err.kind(),
                io::ErrorKind::AlreadyExists
                    | io::ErrorKind::NotFound
                    | io::ErrorKind::Interrupted
            ) {
                continue;
            }
            return Err(format!("{}: {err}", parent.join(LOCK_FILE).display()));
        }
        opened.ok_or_else(|| {
            format!(
                "{}: could not open lock file after retries",
                parent.join(LOCK_FILE).display()
            )
        })?
    };

    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(owned.as_raw_fd(), &mut st) } != 0 {
        let err = io::Error::last_os_error();
        return Err(format!("{}: {err}", parent.join(LOCK_FILE).display()));
    }
    if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
        return Err(format!(
            "{}: lock path is not a regular file",
            parent.join(LOCK_FILE).display()
        ));
    }
    let euid = unsafe { libc::geteuid() };
    if st.st_uid != euid {
        return Err(format!(
            "{}: lock file is not owned by the current user",
            parent.join(LOCK_FILE).display()
        ));
    }
    let _ = unsafe { libc::fchmod(owned.as_raw_fd(), 0o600 as libc::mode_t) };

    loop {
        let rc = unsafe { libc::flock(owned.as_raw_fd(), libc::LOCK_EX) };
        if rc == 0 {
            break;
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        return Err(format!("{}: {err}", parent.join(LOCK_FILE).display()));
    }
    Ok(OverlayLock { fd: owned })
}

#[cfg(not(unix))]
pub(crate) fn lock_beside(_config: &Path) -> Result<OverlayLock, String> {
    Ok(OverlayLock)
}

/// The overlay beside the config file `config`.
pub fn path_beside(config: &Path) -> PathBuf {
    config.with_file_name(FILE)
}

/// The overlay's text; a missing file is empty.
pub fn read(overlay: &Path) -> io::Result<String> {
    match std::fs::read_to_string(overlay) {
        Ok(text) => Ok(text),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(e),
    }
}

/// Like [`read`], but only a missing file is empty: a symlink to a file that is missing (a
/// volume not mounted, a dotfiles checkout not there yet) is an error, since the settings it
/// points to may be ones the load must not go without. Writes still go through such a link
/// (see [`crate::replace_file`]).
pub fn read_for_load(overlay: &Path) -> io::Result<String> {
    match std::fs::read_to_string(overlay) {
        Ok(text) => Ok(text),
        Err(e) if e.kind() == io::ErrorKind::NotFound => match std::fs::symlink_metadata(overlay) {
            Ok(_) => Err(io::Error::new(
                io::ErrorKind::NotFound,
                "links to a file that does not exist",
            )),
            Err(_) => Ok(String::new()),
        },
        Err(e) => Err(e),
    }
}

/// Whether the overlay text sets `key` (a dotted path such as `font.size`).
pub fn holds(overlay: &str, key: &str) -> bool {
    toml::from_str::<Table>(overlay)
        .ok()
        .is_some_and(|t| get_path(&t, &segments(key)).is_some())
}

/// What the overlay contributes to a load.
pub struct Merged {
    /// The text to load.
    pub text: String,
    /// What was left out of the overlay, and why.
    pub warnings: Vec<String>,
    /// The overlay's settings that took effect, as dotted paths (a table's contents by path).
    pub applied: Vec<String>,
    /// The overlay's settings left out, as dotted paths; `["*"]` when it did not parse at all.
    pub rejected: Vec<String>,
}

/// `base` (the text of `config.toml`) with `overlay` merged over it. The overlay cannot fail a
/// load: a setting that names no option, does not parse or does not validate is left out with a
/// warning. A `base` that is not a valid config is an error.
pub fn merge(base: &str, overlay: &str) -> Result<Merged, String> {
    let base_table: Table = toml::from_str(base)
        .map_err(|e| crate::edit::format_toml_error(base, e.message(), e.span()))?;
    let (base_cfg, base_warnings) = Config::parse_with_warnings(base)?;
    let base_policy = &base_cfg.agents.policy;
    let file_deny_rules: Vec<AgentPolicyRule> = base_policy
        .rules
        .iter()
        .filter(|r| r.action == PolicyAction::Deny)
        .cloned()
        .collect();
    let mut warnings = Vec::new();
    let mut overlay_table: Table = match toml::from_str(overlay) {
        Ok(table) => table,
        Err(e) => {
            let msg = crate::edit::format_toml_error(overlay, e.message(), e.span());
            return Ok(Merged {
                text: base.to_owned(),
                warnings: vec![format!("settings.toml ignored: {msg}")],
                applied: vec![],
                rejected: vec!["*".to_owned()],
            });
        }
    };
    let mut pre_rejected = Vec::new();
    if overlay_table.remove("config_version").is_some() {
        warnings.push("settings.toml: config_version is not a setting, ignored".to_owned());
        pre_rejected.push("config_version".to_owned());
    }
    match overlay_table.get("agents") {
        Some(Value::Table(_)) => {
            let mut stripped_agent_key = false;
            let mut agents_now_empty = false;
            if let Some(agents) = overlay_table.get_mut("agents").and_then(Value::as_table_mut) {
                for key in [
                    "launcher_allow_full_access",
                    "launcher_allow_remote_full_access",
                    "launcher_models",
                    "acp",
                ] {
                    if agents.remove(key).is_some() {
                        stripped_agent_key = true;
                        let full = format!("agents.{key}");
                        warnings.push(format!(
                            "settings.toml: {full} is host-only and cannot be set via settings.toml, ignored"
                        ));
                        pre_rejected.push(full);
                    }
                }
                agents_now_empty = agents.is_empty();
            }
            if stripped_agent_key && agents_now_empty {
                overlay_table.remove("agents");
            }
        }
        Some(_) => {
            overlay_table.remove("agents");
            warnings.push("settings.toml: agents must be a table, ignored".to_owned());
            pre_rejected.push("agents".to_owned());
        }
        None => {}
    }
    let settings = leaves(&overlay_table);
    if settings.is_empty() {
        return Ok(Merged {
            text: base.to_owned(),
            warnings,
            applied: vec![],
            rejected: pre_rejected,
        });
    }
    let default_relaxed = overlay_relaxes_policy_default(&overlay_table, base_policy.default);
    let overlay_has_policy_rules = get_path(
        &overlay_table,
        &[
            "agents".to_owned(),
            "policy".to_owned(),
            "rules".to_owned(),
        ],
    )
    .is_some();
    let mut merged = base_table.clone();
    merge_tables(&mut merged, &overlay_table);
    if overlay_has_policy_rules {
        prepend_file_deny_rules(&mut merged, &file_deny_rules)?;
    }
    let whole = toml::to_string(&merged).map_err(|e| e.to_string())?;
    if !default_relaxed
        && names_options(&overlay_table)
        && let Ok((_, new)) = Config::parse_with_warnings(&whole)
        && new.iter().all(|w| base_warnings.contains(w))
    {
        let applied = settings.iter().map(|(path, _)| path.join(".")).collect();
        return Ok(Merged {
            text: whole,
            warnings,
            applied,
            rejected: pre_rejected,
        });
    }
    // Something in the overlay is wrong: keep every setting that works, one at a time.
    let mut current = base_table;
    let mut applied = Vec::new();
    let mut rejected = pre_rejected;
    for (path, value) in settings {
        let key = path.join(".");
        if path.len() == 3
            && path[0] == "agents"
            && path[1] == "policy"
            && path[2] == "default"
            && let Some(overlay_default) = parse_policy_default_value(&value)
            && overlay_default < base_policy.default
        {
            warnings.push(format!(
                "settings.toml: agents.policy.default ignored: cannot relax config.toml floor ({})",
                base_policy.default.as_str()
            ));
            rejected.push(key);
            continue;
        }
        let mut alone = Table::new();
        set_path(&mut alone, &path, value.clone());
        let mut candidate = current.clone();
        set_path(&mut candidate, &path, value);
        if path.len() == 3
            && path[0] == "agents"
            && path[1] == "policy"
            && path[2] == "rules"
        {
            prepend_file_deny_rules(&mut candidate, &file_deny_rules)?;
        }
        let text = toml::to_string(&candidate).map_err(|e| e.to_string())?;
        match Config::parse_with_warnings(&text) {
            Ok((_, new))
                if names_options(&alone) && new.iter().all(|w| base_warnings.contains(w)) =>
            {
                current = candidate;
                applied.push(key);
            }
            Ok(_) => {
                warnings.push(format!("settings.toml: {key} is not a setting, ignored"));
                rejected.push(key);
            }
            Err(e) => {
                warnings.push(format!("settings.toml: {key} ignored: {e}"));
                rejected.push(key);
            }
        }
    }
    let text = toml::to_string(&current).map_err(|e| e.to_string())?;
    Ok(Merged {
        text,
        warnings,
        applied,
        rejected,
    })
}

fn parse_policy_default_value(value: &Value) -> Option<PolicyDefault> {
    value.clone().try_into::<PolicyDefault>().ok()
}

fn overlay_relaxes_policy_default(overlay: &Table, base_default: PolicyDefault) -> bool {
    get_path(
        overlay,
        &[
            "agents".to_owned(),
            "policy".to_owned(),
            "default".to_owned(),
        ],
    )
    .and_then(parse_policy_default_value)
    .is_some_and(|d| d < base_default)
}

fn prepend_file_deny_rules(
    table: &mut Table,
    file_deny_rules: &[AgentPolicyRule],
) -> Result<(), String> {
    if file_deny_rules.is_empty() {
        return Ok(());
    }
    let Some(Value::Array(overlay_arr)) = table
        .get_mut("agents")
        .and_then(Value::as_table_mut)
        .and_then(|a| a.get_mut("policy"))
        .and_then(Value::as_table_mut)
        .and_then(|p| p.get_mut("rules"))
    else {
        return Ok(());
    };
    let mut combined = Vec::with_capacity(file_deny_rules.len() + overlay_arr.len());
    for rule in file_deny_rules {
        combined.push(Value::try_from(rule).map_err(|e| e.to_string())?);
    }
    combined.append(overlay_arr);
    *overlay_arr = combined;
    Ok(())
}

/// Whether every setting in `table` names an option. Checked on its own: comparing with the
/// warnings of `config.toml` would let an unknown key the file also sets slip through. Values
/// are judged in the merged config, so one that fails to load here on its own still passes.
fn names_options(table: &Table) -> bool {
    let Ok(text) = toml::to_string(table) else {
        return false;
    };
    Config::parse_with_warnings(&text).map_or(true, |(_, warnings)| warnings.is_empty())
}

/// Sets `key` in the overlay beside `config` to the TOML value `literal`, or removes it for
/// `None`, keeping the overlay's comments and formatting. Refused, and nothing is written, when
/// the result would not load the setting.
pub fn write(config: &Path, key: &str, literal: Option<&str>) -> Result<(), String> {
    let _lock = lock_beside(config)?;
    write_batch_locked(config, &[(key, literal)])
}

/// Applies all `(key, literal)` updates to the overlay beside `config` in one atomic write,
/// validating the merged result before touching disk. Caller must hold [`lock_beside`].
pub(crate) fn write_batch_locked(
    config: &Path,
    updates: &[(&str, Option<&str>)],
) -> Result<(), String> {
    let file = path_beside(config);
    let mut out = read(&file).map_err(|e| format!("{}: {e}", file.display()))?;
    for &(key, literal) in updates {
        let is_secret = crate::edit::is_secret_key(key);
        let value = literal
            .map(|l| {
                l.parse::<toml_edit::Value>()
                    .map_err(|e: toml_edit::TomlError| {
                        if is_secret {
                            format!("{key}: invalid TOML value ({})", e.message())
                        } else {
                            format!("{l:?}: {e}")
                        }
                    })
            })
            .transpose()?;
        out = edit(&out, key, value)?;
    }
    let has_secrets = has_inline_secrets(&out);
    let result = (|| {
        let base = read(config).map_err(|e| format!("{}: {e}", config.display()))?;
        let merged = merge(&base, &out)?;
        for &(key, _) in updates {
            let prefix = format!("settings.toml: {key} ");
            if let Some(w) = merged.warnings.iter().find(|w| w.starts_with(&prefix)) {
                return Err(w.clone());
            }
            if let Some(parent) = merged
                .rejected
                .iter()
                .find(|r| key.starts_with(&format!("{r}.")))
            {
                let parent_prefix = format!("settings.toml: {parent} ");
                let msg = merged
                    .warnings
                    .iter()
                    .find(|w| w.starts_with(&parent_prefix))
                    .cloned()
                    .unwrap_or_else(|| format!("settings.toml: {key} was rejected"));
                return Err(msg);
            }
            if merged.rejected.iter().any(|r| r == "*" || r == key) {
                return Err(format!("settings.toml: {key} rejected during merge"));
            }
        }
        if let Some(dir) = file.parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        }
        write_file(&file, &out, has_secrets).map_err(|e| format!("{}: {e}", file.display()))
    })();
    if has_secrets {
        crate::wireguard::zeroize_string(&mut out);
    }
    result
}

/// Writes `contents` atomically to `path`, forcing `0o600` whenever `force_private` is true or
/// `contents` contains inline secrets (`[wireguard]` `private_key`/`preshared_key` or `[ai]`
/// `api_key`).
pub(crate) fn write_file(path: &Path, contents: &str, force_private: bool) -> io::Result<()> {
    if force_private || has_inline_secrets(contents) {
        replace_file_private(path, contents.as_bytes())
    } else {
        replace_file(path, contents.as_bytes())
    }
}

pub(crate) fn has_inline_secrets(text: &str) -> bool {
    fn value_has_wg_secrets(val: &Value) -> bool {
        match val {
            Value::Table(t) => t.iter().any(|(k, v)| {
                matches!(k.as_str(), "private_key" | "preshared_key") || value_has_wg_secrets(v)
            }),
            Value::Array(items) => items.iter().any(value_has_wg_secrets),
            _ => false,
        }
    }
    let Ok(table) = toml::from_str::<Table>(text) else {
        return false;
    };
    let has_wg = table.get("wireguard").is_some_and(value_has_wg_secrets);
    let has_ai_key = table
        .get("ai")
        .and_then(Value::as_table)
        .is_some_and(|t| t.contains_key("api_key"));
    has_wg || has_ai_key
}

fn seed_missing_toml_edit_keys(dst: &mut dyn TableLike, src: &dyn TableLike) {
    for (k, v) in src.iter() {
        if let (Some(src_tbl), Some(dst_tbl)) = (
            v.as_table_like(),
            dst.get_mut(k).and_then(Item::as_table_like_mut),
        ) {
            seed_missing_toml_edit_keys(dst_tbl, src_tbl);
        } else if dst.get(k).is_none() {
            dst.insert(k, v.clone());
        }
    }
}

/// Applies `edit`, a rewrite of the `[[remote]]` entries, to the overlay beside `config`. An
/// overlay that doesn't set `remote` yet starts from config.toml's hosts, so none go missing;
/// one whose last host is removed keeps `remote = []` while config.toml has hosts, or they
/// would come back. Returns the overlay's path.
pub fn edit_remotes(
    config: &Path,
    edit: impl FnOnce(&str) -> Result<String, String>,
) -> Result<PathBuf, String> {
    let _lock = lock_beside(config)?;
    let file = path_beside(config);
    let base = read(config).map_err(|e| format!("{}: {e}", config.display()))?;
    let base_doc = base.parse::<DocumentMut>().map_err(|e| {
        format!(
            "{}: {}",
            config.display(),
            crate::edit::format_toml_error(&base, e.message(), e.span())
        )
    })?;
    let base_hosts = base_doc.get("remote").cloned().and_then(host_tables);
    let base_wg = base_doc.get("wireguard").cloned();
    let text = read(&file).map_err(|e| format!("{}: {e}", file.display()))?;
    let mut doc: DocumentMut = text.parse().map_err(|e: toml_edit::TomlError| {
        crate::edit::format_toml_error(&text, e.message(), e.span())
    })?;
    // Comments with no settings under them would end up below the hosts.
    let mut lead = String::new();
    if doc.is_empty() {
        lead = if text.trim().is_empty() {
            HEADER
        } else {
            text.trim_end()
        }
        .to_owned();
        doc = DocumentMut::new();
    }
    // The `with_remote_*` edits take `[[remote]]` tables; `remote = []` (no hosts) has none.
    let hosts = match doc.remove("remote") {
        None => base_hosts.clone(),
        Some(hosts) => host_tables(hosts),
    };
    if let Some(hosts) = hosts {
        doc.insert("remote", hosts);
    }
    // Supply `[wireguard.*]` definitions from `config.toml` (not overridden by the overlay) only
    // for `edit`'s validation, then restore the overlay's own `wireguard` table so it stays clean.
    let orig_overlay_wg = doc.get("wireguard").cloned();
    if let Some(base_wg_item) = base_wg {
        if orig_overlay_wg.is_none() {
            doc.insert("wireguard", base_wg_item);
        } else if let (Some(base_wg_table), Some(overlay_wg_table)) = (
            base_wg_item.as_table_like(),
            doc.get_mut("wireguard").and_then(Item::as_table_like_mut),
        ) {
            for (k, v) in base_wg_table.iter() {
                if k == "listen"
                    && let (Some(base_listen), Some(overlay_listen)) = (
                        v.as_table_like(),
                        overlay_wg_table
                            .get_mut("listen")
                            .and_then(Item::as_table_like_mut),
                    )
                {
                    seed_missing_toml_edit_keys(overlay_listen, base_listen);
                } else if overlay_wg_table.get(k).is_none() {
                    overlay_wg_table.insert(k, v.clone());
                }
            }
        }
    }
    let edited = edit(&doc.to_string())?;
    let mut doc: DocumentMut = edited.parse().map_err(|e: toml_edit::TomlError| {
        crate::edit::format_toml_error(&edited, e.message(), e.span())
    })?;
    match orig_overlay_wg {
        Some(wg) => {
            doc.insert("wireguard", wg);
        }
        None => {
            doc.remove("wireguard");
        }
    }
    if base_hosts.is_some() && !doc.contains_key("remote") {
        doc.insert("remote", toml_edit::value(toml_edit::Array::new()));
    }
    let out = match lead.trim_end() {
        "" => doc.to_string(),
        lead => format!("{lead}\n\n{doc}"),
    };
    let warnings = merge(&base, &out)?.warnings;
    if let Some(w) = warnings
        .iter()
        .find(|w| w.starts_with("settings.toml: remote "))
    {
        return Err(w.clone());
    }
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    write_file(&file, &out, false).map_err(|e| format!("{}: {e}", file.display()))?;
    Ok(file)
}

/// Atomically create or update `[wireguard.<name>]` in `settings.toml` beside `config`.
pub(crate) fn upsert_wireguard_profile_with_validator(
    config: &Path,
    name: &str,
    profile: &crate::WireGuardConfig,
    preserve_existing_secrets: bool,
    validate_resolved: impl FnOnce(&crate::WireGuardConfig) -> Result<(), String>,
) -> Result<(), String> {
    crate::validate_wireguard_name(name)?;
    let _lock = lock_beside(config)?;
    let file = path_beside(config);
    let base = read(config).map_err(|e| format!("{}: {e}", config.display()))?;
    let text = read(&file).map_err(|e| format!("{}: {e}", file.display()))?;

    let mut resolved = profile.clone();
    if preserve_existing_secrets {
        let existing = merge(&base, &text)
            .ok()
            .and_then(|merged| Config::parse(&merged.text).ok())
            .and_then(|cfg| cfg.wireguard(name).cloned());
        let priv_sentinel = resolved
            .private_key
            .as_ref()
            .is_some_and(|s| s.expose().trim() == crate::wireguard::WG_REDACTED_SENTINEL);
        let priv_omitted = resolved.private_key.is_none() || priv_sentinel;
        if resolved.private_key_file.is_none() && priv_omitted {
            if let Some(ex) = &existing {
                resolved.private_key = ex.private_key.clone();
                resolved.private_key_file = ex.private_key_file.clone();
            } else if priv_sentinel {
                resolved.private_key = None;
            }
        } else if priv_sentinel {
            resolved.private_key = None;
        }

        let psk_clear = resolved
            .preshared_key
            .as_ref()
            .is_some_and(|s| s.expose().trim().is_empty());
        let psk_sentinel = resolved
            .preshared_key
            .as_ref()
            .is_some_and(|s| s.expose().trim() == crate::wireguard::WG_REDACTED_SENTINEL);
        if psk_clear {
            resolved.preshared_key = None;
            resolved.preshared_key_file = None;
        } else if resolved.preshared_key_file.is_none()
            && (resolved.preshared_key.is_none() || psk_sentinel)
        {
            if let Some(ex) = &existing {
                resolved.preshared_key = ex.preshared_key.clone();
                resolved.preshared_key_file = ex.preshared_key_file.clone();
            } else if psk_sentinel {
                resolved.preshared_key = None;
            }
        } else if psk_sentinel {
            resolved.preshared_key = None;
        }
    }

    crate::validate_wireguard_profile(name, &resolved)?;
    validate_resolved(&resolved)?;

    let mut doc: DocumentMut = text.parse().map_err(|e: toml_edit::TomlError| {
        crate::edit::format_toml_error(&text, e.message(), e.span())
    })?;
    let mut lead = String::new();
    if doc.is_empty() {
        lead = if text.trim().is_empty() {
            HEADER
        } else {
            text.trim_end()
        }
        .to_owned();
        doc = DocumentMut::new();
    }

    let profile_table = wireguard_config_to_table(&resolved);
    let wg_table = doc
        .entry("wireguard")
        .or_insert_with(|| {
            let mut tbl = toml_edit::Table::new();
            tbl.set_implicit(true);
            Item::Table(tbl)
        })
        .as_table_like_mut()
        .ok_or_else(|| "[wireguard] is not a table".to_owned())?;
    wg_table.insert(name, Item::Table(profile_table));

    let mut out = match lead.trim_end() {
        "" => doc.to_string(),
        lead => format!("{lead}\n\n{doc}"),
    };
    let has_secrets = resolved.private_key.is_some() || resolved.preshared_key.is_some();

    let result = (|| {
        let merged = merge(&base, &out)?;
        let profile_key = format!("wireguard.{name}");
        if merged
            .rejected
            .iter()
            .any(|k| k == "*" || k == "wireguard" || k == &profile_key)
        {
            let msg = merged
                .warnings
                .into_iter()
                .find(|w| w.contains(&profile_key) || w.contains("wireguard"))
                .unwrap_or_else(|| format!("{profile_key} could not be saved"));
            return Err(msg);
        }
        let (cfg, _) = Config::parse_with_warnings(&merged.text)?;
        if cfg.wireguard(name).is_none() {
            return Err(format!("{profile_key} was not loaded after merge"));
        }
        if let Some(dir) = file.parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        }
        write_file(&file, &out, has_secrets).map_err(|e| format!("{}: {e}", file.display()))
    })();

    if has_secrets {
        crate::wireguard::zeroize_string(&mut out);
    }
    result
}

/// Atomically remove `[wireguard.<name>]`. When `name` is defined in a read-only `config.toml`
/// and overridden in `settings.toml`, removes only the `settings.toml` override so `config.toml`'s
/// definition (and any remote hosts referencing it) stay intact. Refuses if full removal would
/// orphan a `[[remote]]` host, or if `name` is defined only in a read-only `config.toml`.
pub(crate) fn remove_wireguard_profile(config: &Path, name: &str) -> Result<(), String> {
    remove_wireguard_profile_impl(config, name, false).map(|_| ())
}

/// Atomically detach `[wireguard.<name>]` from any referencing `[[remote]]` hosts (across
/// `settings.toml` and writable `config.toml`) and remove `[wireguard.<name>]`. Returns the names
/// of the effective remote hosts detached (empty when resetting a `settings.toml` override over a
/// read-only `config.toml`).
pub(crate) fn remove_wireguard_profile_force(
    config: &Path,
    name: &str,
) -> Result<Vec<String>, String> {
    remove_wireguard_profile_impl(config, name, true)
}

fn remove_wireguard_profile_impl(
    config: &Path,
    name: &str,
    force: bool,
) -> Result<Vec<String>, String> {
    crate::validate_wireguard_name(name)?;
    let _lock = lock_beside(config)?;
    let file = path_beside(config);
    let base = read(config).map_err(|e| format!("{}: {e}", config.display()))?;
    let text = read(&file).map_err(|e| format!("{}: {e}", file.display()))?;

    let merged = merge(&base, &text)?;
    let (merged_cfg, _) = Config::parse_with_warnings(&merged.text)?;
    if merged_cfg.wireguard(name).is_none() {
        return Err(format!("no wireguard profile named {name:?}"));
    }

    let mut overlay_doc: DocumentMut = text.parse().map_err(|e: toml_edit::TomlError| {
        crate::edit::format_toml_error(&text, e.message(), e.span())
    })?;
    let mut base_doc: DocumentMut = base.parse().map_err(|e: toml_edit::TomlError| {
        crate::edit::format_toml_error(&base, e.message(), e.span())
    })?;
    let in_overlay = overlay_doc
        .get("wireguard")
        .and_then(Item::as_table_like)
        .is_some_and(|t| t.contains_key(name));
    let in_base = base_doc
        .get("wireguard")
        .and_then(Item::as_table_like)
        .is_some_and(|t| t.contains_key(name));

    if in_base && crate::config_read_only(config) {
        if !in_overlay {
            return Err(format!(
                "wireguard profile {name:?} is defined in read-only config.toml; remove it there"
            ));
        }
        remove_wireguard_entry(&mut overlay_doc, name);
        let mut new_overlay = overlay_doc.to_string();
        let has_secrets = has_inline_secrets(&new_overlay);
        let result = (|| {
            let remerged = merge(&base, &new_overlay)?;
            let (remerged_cfg, _) = Config::parse_with_warnings(&remerged.text)?;
            if remerged_cfg.wireguard(name).is_none() {
                return Err(format!(
                    "wireguard profile {name:?} could not be restored from config.toml"
                ));
            }
            if let Some(dir) = file.parent() {
                std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
            }
            write_file(&file, &new_overlay, has_secrets)
                .map_err(|e| format!("{}: {e}", file.display()))
        })();
        if has_secrets {
            crate::wireguard::zeroize_string(&mut new_overlay);
        }
        return result.map(|()| Vec::new());
    }

    let merged_users: Vec<String> = merged_cfg
        .remote
        .iter()
        .filter(|r| r.wireguard.as_deref() == Some(name))
        .map(|r| r.name.clone())
        .collect();
    if !force && !merged_users.is_empty() {
        return Err(format!(
            "cannot remove wireguard profile {name:?}: still used by remote host(s): {}",
            merged_users.join(", ")
        ));
    }

    let mut base_detached = false;
    if in_base {
        let base_cfg = Config::parse(&base)?;
        let base_users: Vec<&str> = base_cfg
            .remote
            .iter()
            .filter(|r| r.wireguard.as_deref() == Some(name))
            .map(|r| r.name.as_str())
            .collect();
        if !base_users.is_empty() {
            if !force {
                return Err(format!(
                    "cannot remove wireguard profile {name:?}: still referenced in config.toml by remote host(s): {}",
                    base_users.join(", ")
                ));
            }
            base_detached = detach_wireguard_in_doc(&mut base_doc, name);
        }
        remove_wireguard_entry(&mut base_doc, name);
    }
    let overlay_detached = if force {
        detach_wireguard_in_doc(&mut overlay_doc, name)
    } else {
        false
    };
    if in_overlay {
        remove_wireguard_entry(&mut overlay_doc, name);
    }

    let write_base = in_base || base_detached;
    let write_overlay = in_overlay || overlay_detached;

    let mut new_base = if write_base {
        base_doc.to_string()
    } else {
        base.clone()
    };
    let mut new_overlay = if write_overlay {
        overlay_doc.to_string()
    } else {
        text.clone()
    };
    let orig_base_has_secrets = has_inline_secrets(&base);
    let base_has_secrets = has_inline_secrets(&new_base);
    let overlay_has_secrets = has_inline_secrets(&new_overlay);

    let result = (|| {
        if write_base {
            Config::parse_with_warnings(&new_base)?;
        }
        let remerged = merge(&new_base, &new_overlay)?;
        let (remerged_cfg, _) = Config::parse_with_warnings(&remerged.text)?;
        if remerged_cfg.wireguard(name).is_some() {
            return Err(format!(
                "wireguard profile {name:?} could not be removed cleanly"
            ));
        }
        if remerged_cfg
            .remote
            .iter()
            .any(|r| r.wireguard.as_deref() == Some(name))
        {
            return Err(format!(
                "cannot remove wireguard profile {name:?}: still referenced by a remote host"
            ));
        }

        if write_base {
            if let Some(dir) = config.parent() {
                std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
            }
            write_file(config, &new_base, base_has_secrets)
                .map_err(|e| format!("{}: {e}", config.display()))?;
        }
        if write_overlay {
            if let Some(dir) = file.parent() {
                std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
            }
            if let Err(e) = write_file(&file, &new_overlay, overlay_has_secrets) {
                if write_base {
                    let _ = write_file(config, &base, orig_base_has_secrets);
                }
                return Err(format!("{}: {e}", file.display()));
            }
        }
        Ok(if force { merged_users } else { Vec::new() })
    })();

    if base_has_secrets {
        crate::wireguard::zeroize_string(&mut new_base);
    }
    if overlay_has_secrets {
        crate::wireguard::zeroize_string(&mut new_overlay);
    }
    result
}

fn detach_wireguard_in_doc(doc: &mut DocumentMut, profile_name: &str) -> bool {
    let mut changed = false;
    let Some(remote_item) = doc.get_mut("remote") else {
        return false;
    };
    if let Some(tables) = remote_item.as_array_of_tables_mut() {
        for t in tables.iter_mut() {
            if t.get("wireguard").and_then(Item::as_str).map(str::trim) == Some(profile_name) {
                t.remove("wireguard");
                t.remove("daemon_id");
                changed = true;
            }
        }
    } else if let Some(arr) = remote_item.as_array_mut() {
        for item in arr.iter_mut() {
            if let Some(t) = item.as_inline_table_mut()
                && t.get("wireguard")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    == Some(profile_name)
            {
                t.remove("wireguard");
                t.remove("daemon_id");
                changed = true;
            }
        }
    }
    changed
}

fn remove_wireguard_entry(doc: &mut DocumentMut, name: &str) {
    if let Some(wg) = doc.get_mut("wireguard").and_then(Item::as_table_like_mut) {
        wg.remove(name);
        if wg.is_empty() {
            doc.remove("wireguard");
        }
    }
}

fn wireguard_config_to_table(cfg: &crate::WireGuardConfig) -> toml_edit::Table {
    let mut t = toml_edit::Table::new();
    if let Some(cf) = &cfg.config_file {
        t["config_file"] = toml_edit::value(cf.trim());
    }
    if let Some(ep) = &cfg.endpoint {
        t["endpoint"] = toml_edit::value(ep.trim());
    }
    if let Some(pk) = &cfg.server_public_key {
        t["server_public_key"] = toml_edit::value(pk.trim());
    }
    if let Some(sk) = &cfg.private_key {
        t["private_key"] = toml_edit::value(sk.expose().trim());
    }
    if let Some(path) = &cfg.private_key_file {
        t["private_key_file"] = toml_edit::value(path.trim());
    }
    if let Some(psk) = &cfg.preshared_key {
        t["preshared_key"] = toml_edit::value(psk.expose().trim());
    }
    if let Some(path) = &cfg.preshared_key_file {
        t["preshared_key_file"] = toml_edit::value(path.trim());
    }
    if let Some(addr) = &cfg.address {
        t["address"] = toml_edit::value(addr.trim());
    }
    if let Some(mtu) = cfg.mtu {
        t["mtu"] = toml_edit::value(i64::from(mtu));
    }
    if let Some(ka) = cfg.persistent_keepalive_secs {
        t["persistent_keepalive_secs"] = toml_edit::value(i64::from(ka));
    }
    if let Some(ips) = &cfg.allowed_ips {
        let mut arr = toml_edit::Array::new();
        for ip in ips {
            arr.push(ip.trim());
        }
        t["allowed_ips"] = toml_edit::value(arr);
    }
    t
}

/// Atomically saves `[agents.policy]` into `settings.toml` beside `config`, enforcing `config.toml`
/// non-relaxation (`default` floor and immutable `deny` rules), acquiring `.settings.toml.lock`,
/// and writing with `0o600` + `O_NOFOLLOW` via [`crate::replace_file_private`].
///
/// Never hold `.settings.toml.lock` while acquiring `thurm-ffi`'s `MANAGER` lock.
pub fn save_agent_policy(config: &Path, policy: &AgentPolicyConfig) -> Result<(), String> {
    policy.validate()?;
    let _lock = lock_beside(config)?;
    let file = path_beside(config);
    let base = read(config).map_err(|e| format!("{}: {e}", config.display()))?;
    let base_cfg = Config::parse(&base)?;
    let file_policy = &base_cfg.agents.policy;

    if policy.default < file_policy.default {
        return Err(format!(
            "cannot relax config.toml policy default ({}) to {}",
            file_policy.default.as_str(),
            policy.default.as_str()
        ));
    }

    let file_deny_rules: Vec<AgentPolicyRule> = file_policy
        .rules
        .iter()
        .filter(|r| r.action == PolicyAction::Deny)
        .cloned()
        .collect();

    // If the caller supplied `file_deny_rules` as the leading prefix of `policy.rules`, strip
    // them so `settings.toml` stores only the editable overlay rules (`merge` always prepends
    // `file_deny_rules` on load).
    let overlay_rules: &[AgentPolicyRule] = if !file_deny_rules.is_empty()
        && policy.rules.len() >= file_deny_rules.len()
        && policy.rules[..file_deny_rules.len()] == file_deny_rules[..]
    {
        &policy.rules[file_deny_rules.len()..]
    } else {
        &policy.rules
    };

    if file_deny_rules.len() + overlay_rules.len() > MAX_POLICY_RULES {
        return Err(format!(
            "agents.policy.rules has {} effective entries including config.toml deny floor (at most {MAX_POLICY_RULES})",
            file_deny_rules.len() + overlay_rules.len()
        ));
    }

    let text = read(&file).map_err(|e| format!("{}: {e}", file.display()))?;
    let mut doc: DocumentMut = text.parse().map_err(|e: toml_edit::TomlError| {
        crate::edit::format_toml_error(&text, e.message(), e.span())
    })?;
    let mut lead = String::new();
    if doc.is_empty() {
        lead = if text.trim().is_empty() {
            HEADER
        } else {
            text.trim_end()
        }
        .to_owned();
        doc = DocumentMut::new();
    }

    let policy_table = agent_policy_to_table(
        policy.default,
        policy.audit_enabled,
        policy.audit_max_entries,
        overlay_rules,
    );
    let agents_table = doc
        .entry("agents")
        .or_insert_with(|| {
            let mut tbl = toml_edit::Table::new();
            tbl.set_implicit(true);
            Item::Table(tbl)
        })
        .as_table_like_mut()
        .ok_or_else(|| "[agents] is not a table".to_owned())?;
    agents_table.insert("policy", Item::Table(policy_table));

    let out = match lead.trim_end() {
        "" => doc.to_string(),
        lead => format!("{lead}\n\n{doc}"),
    };

    let merged = merge(&base, &out)?;
    if merged.rejected.iter().any(|k| {
        k == "*" || k == "agents" || k == "agents.policy" || k.starts_with("agents.policy.")
    }) {
        let msg = merged
            .warnings
            .into_iter()
            .find(|w| w.contains("agents.policy") || w.contains("settings.toml"))
            .unwrap_or_else(|| "agents.policy could not be saved".to_owned());
        return Err(msg);
    }
    Config::parse_with_warnings(&merged.text)?;

    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    replace_file_private(&file, out.as_bytes()).map_err(|e| format!("{}: {e}", file.display()))
}

fn agent_policy_to_table(
    default: PolicyDefault,
    audit_enabled: bool,
    audit_max_entries: usize,
    rules: &[AgentPolicyRule],
) -> toml_edit::Table {
    let mut t = toml_edit::Table::new();
    t["default"] = toml_edit::value(default.as_str());
    t["audit_enabled"] = toml_edit::value(audit_enabled);
    t["audit_max_entries"] = toml_edit::value(audit_max_entries as i64);
    if rules.is_empty() {
        t["rules"] = toml_edit::value(toml_edit::Array::new());
    } else {
        let mut aot = toml_edit::ArrayOfTables::new();
        for rule in rules {
            let mut rt = toml_edit::Table::new();
            if !rule.name.is_empty() {
                rt["name"] = toml_edit::value(&rule.name);
            }
            rt["action"] = toml_edit::value(rule.action.as_str());
            if !rule.agents.is_empty() {
                let mut arr = toml_edit::Array::new();
                for a in &rule.agents {
                    arr.push(a.as_str());
                }
                rt["agents"] = toml_edit::value(arr);
            }
            if !rule.tools.is_empty() {
                let mut arr = toml_edit::Array::new();
                for tool in &rule.tools {
                    arr.push(tool.as_str());
                }
                rt["tools"] = toml_edit::value(arr);
            }
            if let Some(v) = &rule.command_glob {
                rt["command_glob"] = toml_edit::value(v.as_str());
            }
            if let Some(v) = &rule.command_regex {
                rt["command_regex"] = toml_edit::value(v.as_str());
            }
            if let Some(v) = &rule.path_glob {
                rt["path_glob"] = toml_edit::value(v.as_str());
            }
            if let Some(v) = &rule.workspace {
                rt["workspace"] = toml_edit::value(v.as_str());
            }
            if let Some(v) = &rule.repo {
                rt["repo"] = toml_edit::value(v.as_str());
            }
            if let Some(v) = rule.within_repo {
                rt["within_repo"] = toml_edit::value(v);
            }
            if rule.allow_outside_repo {
                rt["allow_outside_repo"] = toml_edit::value(true);
            }
            if rule.allow_shell_operators {
                rt["allow_shell_operators"] = toml_edit::value(true);
            }
            if rule.allow_destructive {
                rt["allow_destructive"] = toml_edit::value(true);
            }
            aot.push(rt);
        }
        t.insert("rules", Item::ArrayOfTables(aot));
    }
    t
}

/// `remote` as `[[remote]]` tables, also when written inline (`remote = [{ name = … }]`); `None`
/// when it holds no hosts.
fn host_tables(hosts: Item) -> Option<Item> {
    match hosts.into_array_of_tables() {
        Ok(tables) if tables.is_empty() => None,
        Ok(tables) => Some(Item::ArrayOfTables(tables)),
        Err(other) if other.as_array().is_some_and(|a| a.is_empty()) => None,
        Err(other) => Some(other),
    }
}

/// The overlay beside `config`, created with a short header when it does not exist yet.
pub fn ensure(config: &Path) -> io::Result<PathBuf> {
    let file = path_beside(config);
    if !file.exists() {
        if let Some(dir) = file.parent() {
            std::fs::create_dir_all(dir)?;
        }
        replace_file(&file, HEADER.as_bytes())?;
    }
    Ok(file)
}

fn edit(text: &str, key: &str, value: Option<toml_edit::Value>) -> Result<String, String> {
    let path: Vec<&str> = key.split('.').collect();
    if path.iter().any(|p| p.is_empty()) {
        return Err(format!("expected a setting name, got {key:?}"));
    }
    let mut doc: DocumentMut = text.parse().map_err(|e: toml_edit::TomlError| {
        crate::edit::format_toml_error(text, e.message(), e.span())
    })?;
    match value {
        Some(value) => {
            let (last, parents) = path.split_last().expect("a key has a name");
            let mut table: &mut dyn TableLike = doc.as_table_mut();
            for name in parents {
                table = table
                    .entry(name)
                    .or_insert(toml_edit::table())
                    .as_table_like_mut()
                    .ok_or_else(|| format!("[{name}] is not a table"))?;
            }
            match table.get_mut(last).and_then(Item::as_value_mut) {
                // Replace just the value: the key keeps its comments.
                Some(existing) => {
                    let decor = existing.decor().clone();
                    *existing = value;
                    *existing.decor_mut() = decor;
                }
                None => {
                    table.insert(last, Item::Value(value));
                }
            }
        }
        None => {
            remove_path(doc.as_table_mut(), &path);
        }
    }
    Ok(doc.to_string())
}

/// Removes the key at `path`, and the tables it leaves empty. Whether it was there.
fn remove_path(table: &mut dyn TableLike, path: &[&str]) -> bool {
    match path {
        [] => false,
        [last] => table.remove(last).is_some(),
        [first, rest @ ..] => {
            let Some(child) = table.get_mut(first).and_then(Item::as_table_like_mut) else {
                return false;
            };
            let removed = remove_path(child, rest);
            if removed && child.is_empty() {
                table.remove(first);
            }
            removed
        }
    }
}

fn segments(key: &str) -> Vec<String> {
    key.split('.').map(str::to_owned).collect()
}

fn get_path<'a>(table: &'a Table, path: &[String]) -> Option<&'a Value> {
    match path {
        [] => None,
        [last] => table.get(last),
        [first, rest @ ..] => match table.get(first)? {
            Value::Table(child) => get_path(child, rest),
            _ => None,
        },
    }
}

fn set_path(table: &mut Table, path: &[String], value: Value) {
    match path {
        [] => {}
        [last] => match table.get_mut(last) {
            // An empty table names a setting without a value: it must not clear what is there.
            Some(Value::Table(existing)) if matches!(&value, Value::Table(_)) => {
                if let Value::Table(new) = &value {
                    if last == "keybindings" {
                        merge_keybindings_tables(existing, new);
                    } else {
                        merge_tables(existing, new);
                    }
                }
            }
            _ => {
                table.insert(last.clone(), value);
            }
        },
        [first, rest @ ..] => {
            let child = table
                .entry(first.clone())
                .or_insert_with(|| Value::Table(Table::new()));
            if !matches!(child, Value::Table(_)) {
                *child = Value::Table(Table::new());
            }
            if let Value::Table(child) = child {
                if first == "wireguard"
                    && let [profile_name] = rest
                    && profile_name != "listen"
                {
                    child.insert(profile_name.clone(), value);
                    return;
                }
                if first == "keybindings"
                    && let [leaf] = rest
                    && let Ok(norm) = crate::normalize_key_sequence(leaf)
                {
                    child.retain(|k, _| {
                        crate::normalize_key_sequence(k)
                            .ok()
                            .is_none_or(|n| n != norm)
                    });
                }
                set_path(child, rest, value);
            }
        }
    }
}

fn merge_keybindings_tables(base: &mut Table, overlay: &Table) {
    let overlay_norms: std::collections::HashSet<String> = overlay
        .keys()
        .filter_map(|k| crate::normalize_key_sequence(k).ok())
        .collect();
    if !overlay_norms.is_empty() {
        base.retain(|k, _| {
            crate::normalize_key_sequence(k)
                .ok()
                .is_none_or(|n| !overlay_norms.contains(&n))
        });
    }
    for (key, value) in overlay {
        base.insert(key.clone(), value.clone());
    }
}

fn merge_tables(base: &mut Table, overlay: &Table) {
    for (key, value) in overlay {
        match (base.get_mut(key), value) {
            (Some(Value::Table(b)), Value::Table(o)) if key == "keybindings" => {
                merge_keybindings_tables(b, o);
            }
            (Some(Value::Table(b)), Value::Table(o)) if key == "wireguard" => {
                for (name, entry) in o {
                    if name == "listen"
                        && let (Some(Value::Table(bl)), Value::Table(ol)) =
                            (b.get_mut("listen"), entry)
                    {
                        merge_tables(bl, ol);
                    } else {
                        b.insert(name.clone(), entry.clone());
                    }
                }
            }
            (Some(Value::Table(b)), Value::Table(o)) => merge_tables(b, o),
            _ => {
                base.insert(key.clone(), value.clone());
            }
        }
    }
}

/// The settings of `table` with their paths: its values, arrays of tables, whole `[wireguard.<name>]`
/// profiles, and empty tables (a table with contents is only its contents).
fn leaves(table: &Table) -> Vec<(Vec<String>, Value)> {
    fn walk(table: &Table, prefix: &mut Vec<String>, out: &mut Vec<(Vec<String>, Value)>) {
        for (key, value) in table {
            prefix.push(key.clone());
            match value {
                Value::Table(child)
                    if !child.is_empty()
                        && !(prefix.len() == 2
                            && prefix[0] == "wireguard"
                            && prefix[1] != "listen") =>
                {
                    walk(child, prefix, out);
                }
                _ => out.push((prefix.clone(), value.clone())),
            }
            prefix.pop();
        }
    }
    let mut out = Vec::new();
    walk(table, &mut Vec::new(), &mut out);
    // Apply `[wireguard.*]` definitions before `[[remote]]` so hosts referencing overlay-defined
    // WireGuard profiles validate even when an unrelated overlay warning triggers the slow path.
    out.sort_by_key(|(path, _)| match path.first().map(String::as_str) {
        Some("wireguard") => 0u8,
        Some("remote") => 2u8,
        _ => 1u8,
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DEFAULT_CONFIG_TOML, PaneHeadersMode, TabStyle, migrate_config};

    fn temp_config(name: &str, text: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("thurm-overlay-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let config = dir.join("config.toml");
        std::fs::write(&config, text).unwrap();
        config
    }

    fn merged_hosts(config: &Path) -> Vec<(String, String)> {
        let overlay = read(&path_beside(config)).unwrap();
        let text = merge(&std::fs::read_to_string(config).unwrap(), &overlay)
            .unwrap()
            .text;
        Config::parse(&text)
            .unwrap()
            .remote
            .into_iter()
            .map(|r| (r.name, r.host))
            .collect()
    }

    fn remote(name: &str, host: &str) -> crate::RemoteConfig {
        crate::RemoteConfig {
            name: name.into(),
            host: host.into(),
            ..Default::default()
        }
    }

    fn pair(name: &str, host: &str) -> (String, String) {
        (name.into(), host.into())
    }

    #[test]
    fn hosts_edited_in_the_overlay_start_from_the_configs() {
        let config = temp_config(
            "remotes-seed",
            "[[remote]]\nname = \"pi\"\nhost = \"me@pi\"\n",
        );
        let add = remote("devbox", "me@devbox");
        edit_remotes(&config, |t| crate::with_remote_added(t, &add)).unwrap();
        assert_eq!(
            merged_hosts(&config),
            [pair("pi", "me@pi"), pair("devbox", "me@devbox")]
        );
        let overlay = read(&path_beside(&config)).unwrap();
        assert!(overlay.starts_with(HEADER), "{overlay}");

        edit_remotes(&config, |t| crate::with_remote_removed(t, "pi")).unwrap();
        edit_remotes(&config, |t| crate::with_remote_removed(t, "devbox")).unwrap();
        assert_eq!(merged_hosts(&config), []);
        assert!(holds(&read(&path_beside(&config)).unwrap(), "remote"));

        edit_remotes(&config, |t| crate::with_remote_added(t, &add)).unwrap();
        assert_eq!(merged_hosts(&config), [pair("devbox", "me@devbox")]);
    }

    #[test]
    fn hosts_edited_in_the_overlay_without_config_hosts() {
        let config = temp_config("remotes-none", "[font]\nsize = 14.0\n");
        let add = remote("devbox", "me@devbox");
        edit_remotes(&config, |t| crate::with_remote_added(t, &add)).unwrap();
        assert_eq!(merged_hosts(&config), [pair("devbox", "me@devbox")]);
        edit_remotes(&config, |t| {
            crate::with_remote_setting(t, "devbox", "enabled", "false")
        })
        .unwrap();
        let overlay = read(&path_beside(&config)).unwrap();
        assert!(overlay.contains("enabled = false"), "{overlay}");
        edit_remotes(&config, |t| crate::with_remote_removed(t, "devbox")).unwrap();
        assert!(!holds(&read(&path_beside(&config)).unwrap(), "remote"));
        assert_eq!(merged_hosts(&config), []);
    }

    #[test]
    fn inline_overlay_hosts_can_be_edited() {
        let config = temp_config("remotes-inline-overlay", "[font]\nsize = 14.0\n");
        std::fs::write(
            path_beside(&config),
            "remote = [{ name = \"pi\", host = \"me@pi\", clipboard_read = \"never\" }]\n",
        )
        .unwrap();
        let add = remote("devbox", "me@devbox");
        edit_remotes(&config, |t| crate::with_remote_added(t, &add)).unwrap();
        edit_remotes(&config, |t| {
            crate::with_remote_setting(t, "devbox", "enabled", "false")
        })
        .unwrap();
        edit_remotes(&config, |t| crate::with_remote_removed(t, "pi")).unwrap();
        assert_eq!(merged_hosts(&config), [pair("devbox", "me@devbox")]);
        let overlay = read(&path_beside(&config)).unwrap();
        assert!(overlay.contains("enabled = false"), "{overlay}");

        std::fs::write(
            path_beside(&config),
            "remote = [{ name = \"pi\", host = \"me@pi\", clipboard_read = \"never\" }]\n",
        )
        .unwrap();
        edit_remotes(&config, |t| crate::with_remote_added(t, &add)).unwrap();
        let overlay = read(&path_beside(&config)).unwrap();
        assert!(overlay.contains("clipboard_read = \"never\""), "{overlay}");
    }

    #[test]
    fn inline_config_hosts_are_seeded_as_tables() {
        let config = temp_config(
            "remotes-inline",
            "remote = [{ name = \"pi\", host = \"me@pi\" }]\n",
        );
        let add = remote("devbox", "me@devbox");
        edit_remotes(&config, |t| crate::with_remote_added(t, &add)).unwrap();
        assert_eq!(
            merged_hosts(&config),
            [pair("pi", "me@pi"), pair("devbox", "me@devbox")]
        );
    }

    #[test]
    fn overlay_wins_key_by_key() {
        let base = "[font]\nsize = 14.0\nfamily = \"Menlo\"\n";
        let overlay = "[font]\nsize = 15.0\n[window]\ntab_style = \"native\"\n";
        let Merged { text, warnings, .. } = merge(base, overlay).unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        let cfg = Config::parse(&text).unwrap();
        assert_eq!((cfg.font.size, cfg.font.family.as_str()), (15.0, "Menlo"));
        assert_eq!(cfg.window.tab_style, TabStyle::Native);
        assert_eq!(cfg.window.pane_headers, PaneHeadersMode::Always);
    }

    #[test]
    fn unknown_and_invalid_settings_warn_and_are_left_out() {
        let base = "[font]\nsize = 14.0\n";
        let overlay =
            "[font]\nfamliy = \"x\"\nsize = 1.0\n[window]\nopacity = \"half\"\nblur = 3\n";
        let Merged { text, warnings, .. } = merge(base, overlay).unwrap();
        assert_eq!(warnings.len(), 3, "{warnings:?}");
        assert!(
            warnings
                .iter()
                .any(|w| w.starts_with("settings.toml: font.famliy "))
        );
        assert!(
            warnings
                .iter()
                .any(|w| w.starts_with("settings.toml: font.size ignored"))
        );
        assert!(
            warnings
                .iter()
                .any(|w| w.starts_with("settings.toml: window.opacity ignored"))
        );
        let cfg = Config::parse(&text).unwrap();
        assert_eq!(
            (cfg.font.size, cfg.window.opacity, cfg.window.blur),
            (14.0, 1.0, 3)
        );
    }

    #[test]
    fn an_unreadable_overlay_is_ignored_with_a_warning() {
        let Merged { text, warnings, .. } =
            merge("[font]\nsize = 14.0\n", "[font\nsize =").unwrap();
        assert_eq!(text, "[font]\nsize = 14.0\n");
        assert_eq!(warnings.len(), 1, "{warnings:?}");
    }

    #[test]
    fn a_broken_config_file_is_still_an_error() {
        assert!(merge("[font\n", "[window]\nblur = 3\n").is_err());
    }

    #[test]
    fn reset_removes_the_key_and_the_tables_it_leaves_empty() {
        let config = temp_config("reset", DEFAULT_CONFIG_TOML);
        write(&config, "font.size", Some("15.0")).unwrap();
        write(&config, "notifications.waiting.notify", Some("false")).unwrap();
        let file = path_beside(&config);
        assert!(
            std::fs::read_to_string(&file)
                .unwrap()
                .contains("size = 15.0")
        );
        write(&config, "font.size", None).unwrap();
        write(&config, "notifications.waiting.notify", None).unwrap();
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(
            !text.contains("font") && !text.contains("notifications"),
            "{text}"
        );
        std::fs::remove_dir_all(config.parent().unwrap()).unwrap();
    }

    #[test]
    fn writes_keep_the_overlays_comments_and_refuse_what_does_not_load() {
        let config = temp_config("comments", "[font]\nsize = 14.0\n");
        let file = path_beside(&config);
        std::fs::write(&file, "# mine\n[font]\n# the size\nsize = 15.0\n").unwrap();
        write(&config, "font.family", Some("\"Menlo\"")).unwrap();
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(
            text.contains("# mine") && text.contains("# the size"),
            "{text}"
        );
        assert!(text.contains("family = \"Menlo\""), "{text}");
        assert!(write(&config, "font.size", Some("1.0")).is_err());
        assert!(write(&config, "font.famliy", Some("\"x\"")).is_err());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), text);
        std::fs::remove_dir_all(config.parent().unwrap()).unwrap();
    }

    #[test]
    fn a_read_only_config_stays_as_it_is_and_migrations_ignore_the_overlay() {
        use std::os::unix::fs::PermissionsExt;
        let old = "[font]\nsize = 14.0\n";
        let config = temp_config("readonly", old);
        let file = path_beside(&config);
        std::fs::write(&file, "[window]\npane_headers = false\n").unwrap();
        std::fs::set_permissions(&config, std::fs::Permissions::from_mode(0o444)).unwrap();

        write(&config, "font.family", Some("\"Menlo\"")).unwrap();
        assert_eq!(std::fs::read_to_string(&config).unwrap(), old);
        let overlay_before = std::fs::read_to_string(&file).unwrap();
        migrate_config(&config);
        assert_eq!(std::fs::read_to_string(&config).unwrap(), old);

        std::fs::set_permissions(&config, std::fs::Permissions::from_mode(0o644)).unwrap();
        migrate_config(&config);
        let migrated = std::fs::read_to_string(&config).unwrap();
        assert!(migrated.contains("config_version"), "{migrated}");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), overlay_before);
        let (cfg, warnings) = crate::Config::load_with_warnings_from(&config).unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(cfg.window.pane_headers, PaneHeadersMode::Hidden);
        assert_eq!(cfg.font.family, "Menlo");
        std::fs::remove_dir_all(config.parent().unwrap()).unwrap();
    }

    #[test]
    fn config_version_in_the_overlay_never_applies() {
        let fast = merge(
            DEFAULT_CONFIG_TOML,
            "config_version = 3\n[font]\nsize = 15.0\n",
        )
        .unwrap();
        let slow = merge(
            DEFAULT_CONFIG_TOML,
            "config_version = 3\n[font]\nsize = 1.0\n",
        )
        .unwrap();
        for merged in [fast, slow] {
            assert!(
                merged.warnings.iter().any(|w| w.contains("config_version")),
                "{:?}",
                merged.warnings
            );
            assert_eq!(Config::parse(&merged.text).unwrap().config_version, 9);
        }
    }

    #[test]
    fn an_unknown_key_config_toml_also_sets_is_still_reported() {
        let base = "[window]\nnonsense = 1\n";
        let merged = merge(base, "[window]\nnonsense = 2\n").unwrap();
        assert!(
            merged
                .warnings
                .iter()
                .any(|w| w.starts_with("settings.toml: window.nonsense ")),
            "{:?}",
            merged.warnings
        );
        assert!(merged.applied.is_empty(), "{:?}", merged.applied);
        let merged = merge(base, "[window]\nnonsense = 2\n[font]\nsize = 15.0\n").unwrap();
        assert_eq!(merged.applied, vec!["font.size".to_owned()]);
    }

    #[test]
    fn unknown_empty_tables_are_reported() {
        let merged = merge("", "[nonsense]\n").unwrap();
        assert!(
            merged
                .warnings
                .iter()
                .any(|w| w.starts_with("settings.toml: nonsense ")),
            "{:?}",
            merged.warnings
        );
        let merged = merge("", "[keybindings]\n").unwrap();
        assert!(merged.warnings.is_empty(), "{:?}", merged.warnings);
        assert_eq!(merged.applied, vec!["keybindings".to_owned()]);
    }

    #[test]
    fn applied_lists_only_the_settings_that_took_effect() {
        let merged = merge("", "[font]\nsize = 1.0\nfamily = \"Menlo\"\n").unwrap();
        assert_eq!(merged.applied, vec!["font.family".to_owned()]);
        assert_eq!(merged.warnings.len(), 1, "{:?}", merged.warnings);
    }

    #[test]
    fn ensure_creates_an_empty_overlay_once() {
        let config = temp_config("ensure", DEFAULT_CONFIG_TOML);
        let file = ensure(&config).unwrap();
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(text.starts_with('#') && !holds(&text, "font.size"));
        std::fs::write(&file, "[font]\nsize = 15.0\n").unwrap();
        ensure(&config).unwrap();
        assert!(holds(&std::fs::read_to_string(&file).unwrap(), "font.size"));
        std::fs::remove_dir_all(config.parent().unwrap()).unwrap();
    }

    #[test]
    fn keybindings_overlay_replaces_case_and_modifier_aliases() {
        let base = "[keybindings]\n\"Cmd+Shift+D\" = \"split_down\"\n\"cmd+t\" = \"new_tab\"\n";
        let overlay = "[keybindings]\n\"shift+cmd+d\" = \"split_right\"\n";
        let merged = merge(base, overlay).unwrap();
        assert!(merged.warnings.is_empty(), "{:?}", merged.warnings);
        let cfg = Config::parse(&merged.text).unwrap();
        assert!(!cfg.keybindings.contains_key("Cmd+Shift+D"));
        assert_eq!(
            cfg.keybindings.get("shift+cmd+d").map(String::as_str),
            Some("split_right")
        );
        assert_eq!(
            cfg.keybindings.get("cmd+t").map(String::as_str),
            Some("new_tab")
        );
    }

    #[test]
    fn edit_remotes_preserves_and_validates_wireguard_on_readonly_base() {
        let valid_pub = "AgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgI=";
        let base = format!(
            "[wireguard.home]\n\
             endpoint = \"203.0.113.10:51820\"\n\
             server_public_key = \"{valid_pub}\"\n\
             private_key_file = \"/tmp/wg.key\"\n\
             address = \"10.0.10.2/24\"\n\n\
             [[remote]]\n\
             name = \"homelab\"\n\
             host = \"me@10.0.10.5\"\n\
             wireguard = \"home\"\n"
        );
        let config = temp_config("wg-readonly", &base);
        let file = edit_remotes(&config, |t| {
            crate::with_remote_setting(t, "homelab", "enabled", "false")
        })
        .unwrap();
        let overlay_text = std::fs::read_to_string(&file).unwrap();
        assert!(!overlay_text.contains("[wireguard"), "{overlay_text}");
        let (cfg, _) = Config::load_with_warnings_from(&config).unwrap();
        assert!(!cfg.remote("homelab").unwrap().enabled);
        assert_eq!(cfg.remote("homelab").unwrap().wireguard.as_deref(), Some("home"));

        // Setting an unknown wireguard profile still fails closed without corrupting settings.toml.
        let err = edit_remotes(&config, |t| {
            crate::with_remote_setting(t, "homelab", "wireguard", "\"unknown\"")
        })
        .unwrap_err();
        assert!(err.contains("unknown"), "{err}");
        let (cfg_after, _) = Config::load_with_warnings_from(&config).unwrap();
        assert_eq!(
            cfg_after.remote("homelab").unwrap().wireguard.as_deref(),
            Some("home")
        );

        std::fs::remove_dir_all(config.parent().unwrap()).unwrap();
    }

    #[test]
    fn merge_slow_path_applies_wireguard_before_remote() {
        let valid_pub = "AgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgI=";
        let valid_priv = "AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE=";
        let overlay = format!(
            "[font]\n\
             size = 1.0\n\
             bogus_key = true\n\n\
             [[remote]]\n\
             name = \"homelab\"\n\
             host = \"me@10.0.10.5\"\n\
             wireguard = \"home\"\n\n\
             [wireguard.home]\n\
             endpoint = \"203.0.113.10:51820\"\n\
             server_public_key = \"{valid_pub}\"\n\
             private_key = \"{valid_priv}\"\n\
             address = \"10.0.10.2/24\"\n"
        );
        let merged = merge(DEFAULT_CONFIG_TOML, &overlay).unwrap();
        assert!(
            !merged.warnings.is_empty(),
            "unrelated bad settings should trigger slow path"
        );
        let cfg = Config::parse(&merged.text).unwrap();
        assert!(cfg.wireguard("home").is_some(), "wireguard.home must survive");
        let host = cfg.remote("homelab").expect("remote referencing overlay wireguard must survive slow path");
        assert_eq!(host.wireguard.as_deref(), Some("home"));
    }

    #[test]
    fn preserve_existing_secrets_on_config_file_and_validated_existing() {
        let valid_pub = "AgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgI=";
        let valid_priv = "AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE=";
        let valid_psk = "AwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwM=";

        // 1. Existing config_file profile WITH inline private_key & preshared_key overrides.
        let config = temp_config("wg-preserve-cf", "");
        let initial = crate::WireGuardConfig {
            config_file: Some("/tmp/wg.conf".into()),
            endpoint: Some("203.0.113.10:51820".into()),
            private_key: Some(crate::RedactedSecret::from(valid_priv)),
            preshared_key: Some(crate::RedactedSecret::from(valid_psk)),
            ..Default::default()
        };
        crate::upsert_wireguard_profile(&config, "home", &initial, false).unwrap();

        // Editing endpoint while keeping config_file and omitting keys preserves both inline secrets.
        let edited = crate::WireGuardConfig {
            config_file: Some("/tmp/wg.conf".into()),
            endpoint: Some("203.0.113.99:51820".into()),
            ..Default::default()
        };
        crate::upsert_wireguard_profile(&config, "home", &edited, true).unwrap();
        let (cfg, _) = Config::load_with_warnings_from(&config).unwrap();
        let home = cfg.wireguard("home").unwrap();
        assert_eq!(home.endpoint.as_deref(), Some("203.0.113.99:51820"));
        assert_eq!(
            home.private_key.as_ref().map(crate::RedactedSecret::expose),
            Some(valid_priv)
        );
        assert_eq!(
            home.preshared_key.as_ref().map(crate::RedactedSecret::expose),
            Some(valid_psk)
        );

        // Switching to private_key_file while sending "[REDACTED]" drops the sentinel cleanly.
        let switch_to_file = crate::WireGuardConfig {
            config_file: Some("/tmp/wg.conf".into()),
            endpoint: Some("203.0.113.99:51820".into()),
            private_key: Some(crate::RedactedSecret::from(crate::WG_REDACTED_SENTINEL)),
            private_key_file: Some("/tmp/wg.key".into()),
            preshared_key: Some(crate::RedactedSecret::from(crate::WG_REDACTED_SENTINEL)),
            preshared_key_file: Some("/tmp/wg.psk".into()),
            ..Default::default()
        };
        crate::upsert_wireguard_profile(&config, "home", &switch_to_file, true).unwrap();
        let (cfg2, _) = Config::load_with_warnings_from(&config).unwrap();
        let home2 = cfg2.wireguard("home").unwrap();
        assert!(home2.private_key.is_none());
        assert_eq!(home2.private_key_file.as_deref(), Some("/tmp/wg.key"));
        assert!(home2.preshared_key.is_none());
        assert_eq!(home2.preshared_key_file.as_deref(), Some("/tmp/wg.psk"));

        // 2. Unvalidated/broken overlay entry falls back to valid base profile for `existing`.
        let base_cfg = format!(
            "[wireguard.office]\n\
             endpoint = \"203.0.113.10:51820\"\n\
             server_public_key = \"{valid_pub}\"\n\
             private_key = \"{valid_priv}\"\n\
             address = \"10.0.20.2/24\"\n"
        );
        let config2 = temp_config("wg-validated-existing", &base_cfg);
        let overlay2 = path_beside(&config2);
        // Write an invalid override (bad endpoint) with a bogus key that merge() rejects.
        std::fs::write(
            &overlay2,
            format!(
                "[wireguard.office]\n\
                 endpoint = \"not-a-valid-endpoint\"\n\
                 server_public_key = \"{valid_pub}\"\n\
                 private_key = \"BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB=\"\n\
                 address = \"10.0.20.2/24\"\n"
            ),
        )
        .unwrap();
        let fix = crate::WireGuardConfig {
            endpoint: Some("203.0.113.77:51820".into()),
            server_public_key: Some(valid_pub.into()),
            address: Some("10.0.20.2/24".into()),
            ..Default::default()
        };
        crate::upsert_wireguard_profile(&config2, "office", &fix, true).unwrap();
        let (cfg3, _) = Config::load_with_warnings_from(&config2).unwrap();
        assert_eq!(
            cfg3.wireguard("office")
                .unwrap()
                .private_key
                .as_ref()
                .map(crate::RedactedSecret::expose),
            Some(valid_priv),
            "must preserve secret from effective validated base, not rejected overlay entry"
        );

        std::fs::remove_dir_all(config.parent().unwrap()).unwrap();
        std::fs::remove_dir_all(config2.parent().unwrap()).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn remove_wireguard_profile_resets_overlay_override_for_readonly_base_while_referenced() {
        use std::os::unix::fs::PermissionsExt;

        let valid_pub = "AgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgI=";
        let valid_priv = "AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE=";
        let base = format!(
            "[wireguard.home]\n\
             endpoint = \"203.0.113.10:51820\"\n\
             server_public_key = \"{valid_pub}\"\n\
             private_key = \"{valid_priv}\"\n\
             address = \"10.0.10.2/24\"\n\n\
             [[remote]]\n\
             name = \"homelab\"\n\
             host = \"me@10.0.10.5\"\n\
             wireguard = \"home\"\n"
        );
        let config = temp_config("wg-ro-override-reset", &base);
        std::fs::set_permissions(&config, std::fs::Permissions::from_mode(0o444)).unwrap();

        // Override [wireguard.home] in settings.toml.
        let override_prof = crate::WireGuardConfig {
            endpoint: Some("203.0.113.88:51820".into()),
            server_public_key: Some(valid_pub.into()),
            address: Some("10.0.10.2/24".into()),
            ..Default::default()
        };
        crate::upsert_wireguard_profile(&config, "home", &override_prof, true).unwrap();
        let (cfg_over, _) = Config::load_with_warnings_from(&config).unwrap();
        assert_eq!(
            cfg_over.wireguard("home").unwrap().endpoint.as_deref(),
            Some("203.0.113.88:51820")
        );

        // Removing while referenced by `homelab` resets ONLY the settings.toml override.
        crate::remove_wireguard_profile(&config, "home").unwrap();
        let (cfg_restored, _) = Config::load_with_warnings_from(&config).unwrap();
        assert_eq!(
            cfg_restored.wireguard("home").unwrap().endpoint.as_deref(),
            Some("203.0.113.10:51820")
        );
        assert_eq!(
            cfg_restored.remote("homelab").unwrap().wireguard.as_deref(),
            Some("home")
        );
        let overlay_text = read(&path_beside(&config)).unwrap();
        assert!(!overlay_text.contains("[wireguard"), "{overlay_text}");

        // A second removal now fails with the read-only config.toml error.
        let err = crate::remove_wireguard_profile(&config, "home").unwrap_err();
        assert!(err.contains("read-only config.toml"), "{err}");

        std::fs::set_permissions(&config, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::remove_dir_all(config.parent().unwrap()).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn replace_file_private_rejects_symlinks_and_enforces_0600() {
        use std::os::unix::fs::PermissionsExt;

        let config = temp_config("wg-private-write", "");
        let dir = config.parent().unwrap();

        // Existing 0o644 file gets tightened to 0o600 atomically.
        let secret_file = dir.join("settings.toml");
        std::fs::write(&secret_file, "old").unwrap();
        std::fs::set_permissions(&secret_file, std::fs::Permissions::from_mode(0o644)).unwrap();
        replace_file_private(&secret_file, b"secret-content").unwrap();
        let mode = std::fs::metadata(&secret_file).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert_eq!(std::fs::read_to_string(&secret_file).unwrap(), "secret-content");

        // Symlinked target file is refused.
        let target = dir.join("target.toml");
        std::fs::write(&target, "untouched").unwrap();
        let link = dir.join("link.toml");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(replace_file_private(&link, b"leak").is_err());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "untouched");

        // Symlinked parent directory is refused.
        let link_dir = dir.join("linked_dir");
        std::os::unix::fs::symlink(dir, &link_dir).unwrap();
        assert!(replace_file_private(&link_dir.join("out.toml"), b"leak").is_err());

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn toml_parse_errors_never_leak_inline_wireguard_secrets() {
        let secret_priv = "SECRET_PRIV_KEY_DO_NOT_LEAK_123456789012345=";
        let secret_psk = "SECRET_PSK_KEY_DO_NOT_LEAK_9876543210987654=";

        // Broken TOML right next to inline secrets in config.toml.
        let broken_base = format!(
            "[wireguard.home]\n\
             private_key = \"{secret_priv}\"\n\
             preshared_key = \"{secret_psk}\"\n\
             endpoint = \"203.0.113.10:51820\" oops\n"
        );
        let parse_err = Config::parse(&broken_base).unwrap_err();
        assert!(!parse_err.contains(secret_priv), "Config::parse leaked private_key: {parse_err}");
        assert!(!parse_err.contains(secret_psk), "Config::parse leaked preshared_key: {parse_err}");

        let merge_base_err = merge(&broken_base, "").err().expect("broken base must err");
        assert!(!merge_base_err.contains(secret_priv), "merge(base) leaked private_key: {merge_base_err}");
        assert!(!merge_base_err.contains(secret_psk), "merge(base) leaked preshared_key: {merge_base_err}");

        // Broken TOML right next to inline secrets in settings.toml.
        let merged = merge(DEFAULT_CONFIG_TOML, &broken_base).unwrap();
        assert!(!merged.warnings.is_empty());
        for w in &merged.warnings {
            assert!(!w.contains(secret_priv), "merge(overlay) warning leaked private_key: {w}");
            assert!(!w.contains(secret_psk), "merge(overlay) warning leaked preshared_key: {w}");
        }

        // settings::view_at must never expose secrets in error/warnings.
        let config = temp_config("wg-scrub-err", &broken_base);
        let view = crate::settings::view_at(&config).to_string();
        assert!(!view.contains(secret_priv), "view_at leaked private_key: {view}");
        assert!(!view.contains(secret_psk), "view_at leaked preshared_key: {view}");

        // upsert_wireguard_profile against corrupt settings.toml must never leak secrets.
        let config2 = temp_config("wg-scrub-overlay", "");
        std::fs::write(path_beside(&config2), &broken_base).unwrap();
        let valid = crate::WireGuardConfig {
            endpoint: Some("203.0.113.10:51820".into()),
            server_public_key: Some("AgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgI=".into()),
            private_key: Some(crate::RedactedSecret::from(
                "AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE=",
            )),
            address: Some("10.0.10.2/24".into()),
            ..Default::default()
        };
        let upsert_err = crate::upsert_wireguard_profile(&config2, "other", &valid, false).unwrap_err();
        assert!(!upsert_err.contains(secret_priv), "upsert leaked private_key: {upsert_err}");
        assert!(!upsert_err.contains(secret_psk), "upsert leaked preshared_key: {upsert_err}");

        std::fs::remove_dir_all(config.parent().unwrap()).unwrap();
        std::fs::remove_dir_all(config2.parent().unwrap()).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn concurrent_overlay_mutations_do_not_lose_profiles_or_settings() {
        let valid_pub = "AgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgI=";
        let valid_priv = "AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE=";
        let config = temp_config("wg-flock-concurrency", "");
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(10));
        let mut handles = Vec::new();

        for i in 0..6usize {
            let cfg_path = config.clone();
            let bar = barrier.clone();
            handles.push(std::thread::spawn(move || {
                let name = format!("wg{i}");
                let prof = crate::WireGuardConfig {
                    endpoint: Some(format!("203.0.113.{}:51820", 10 + i)),
                    server_public_key: Some(valid_pub.into()),
                    private_key: Some(crate::RedactedSecret::from(valid_priv)),
                    address: Some(format!("10.0.{i}.2/24")),
                    ..Default::default()
                };
                bar.wait();
                crate::upsert_wireguard_profile(&cfg_path, &name, &prof, false).unwrap();
            }));
        }

        for (idx, (chord, action)) in [
            ("cmd+shift+1", "new_tab"),
            ("cmd+shift+2", "split_right"),
        ]
        .into_iter()
        .enumerate()
        {
            let cfg_path = config.clone();
            let bar = barrier.clone();
            let _ = idx;
            handles.push(std::thread::spawn(move || {
                bar.wait();
                crate::settings::set_keybinding_at(&cfg_path, chord, Some(action)).unwrap();
            }));
        }

        for (key, val) in [
            ("font.size", serde_json::json!(16.0)),
            ("window.padding_x", serde_json::json!(12.0)),
        ] {
            let cfg_path = config.clone();
            let bar = barrier.clone();
            handles.push(std::thread::spawn(move || {
                bar.wait();
                crate::settings::set_at(&cfg_path, key, &val).unwrap();
            }));
        }

        for h in handles {
            h.join().expect("worker thread panicked");
        }

        let (cfg, warnings) = Config::load_with_warnings_from(&config).unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        for i in 0..6usize {
            let name = format!("wg{i}");
            let p = cfg
                .wireguard(&name)
                .unwrap_or_else(|| panic!("concurrent write lost profile {name}"));
            assert_eq!(p.endpoint.as_deref(), Some(format!("203.0.113.{}:51820", 10 + i).as_str()));
        }
        let k1 = crate::normalize_key_sequence("cmd+shift+1").unwrap();
        let k2 = crate::normalize_key_sequence("cmd+shift+2").unwrap();
        assert_eq!(cfg.keybindings.get(&k1).map(String::as_str), Some("new_tab"));
        assert_eq!(cfg.keybindings.get(&k2).map(String::as_str), Some("split_right"));
        assert_eq!(cfg.font.size, 16.0);
        assert_eq!(cfg.window.padding_x, 12.0);

        std::fs::remove_dir_all(config.parent().unwrap()).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn remove_wireguard_rolls_back_config_toml_if_overlay_write_fails() {
        let valid_pub = "AgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgI=";
        let valid_priv = "AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE=";
        let base_text = format!(
            "[wireguard.home]\n\
             endpoint = \"203.0.113.10:51820\"\n\
             server_public_key = \"{valid_pub}\"\n\
             private_key = \"{valid_priv}\"\n\
             address = \"10.0.10.2/24\"\n"
        );
        let config = temp_config("wg-remove-rollback", &base_text);
        let dir = config.parent().unwrap();

        // Point settings.toml at a symlink containing `home` plus another inline-secret profile so
        // removing `home` still leaves inline secrets in settings.toml and triggers symlink refusal.
        let overlay_target = dir.join("external-settings.toml");
        let overlay_text = format!(
            "[wireguard.home]\n\
             endpoint = \"203.0.113.11:51820\"\n\
             server_public_key = \"{valid_pub}\"\n\
             private_key = \"{valid_priv}\"\n\
             address = \"10.0.10.2/24\"\n\
             [wireguard.other]\n\
             endpoint = \"203.0.113.12:51820\"\n\
             server_public_key = \"{valid_pub}\"\n\
             private_key = \"{valid_priv}\"\n\
             address = \"10.0.11.2/24\"\n"
        );
        std::fs::write(&overlay_target, &overlay_text).unwrap();
        let overlay_link = path_beside(&config);
        std::os::unix::fs::symlink(&overlay_target, &overlay_link).unwrap();

        let err = remove_wireguard_profile(&config, "home").unwrap_err();
        assert!(err.contains("private_key_file"), "{err}");

        // config.toml must be rolled back intact (still defining [wireguard.home]).
        let after_base = std::fs::read_to_string(&config).unwrap();
        assert_eq!(after_base, base_text);

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn remove_wireguard_profile_force_detaches_writable_config_and_overlay_atomically() {
        use std::os::unix::fs::PermissionsExt;

        let valid_pub = "AgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgI=";
        let valid_priv = "AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE=";
        let base_text = format!(
            "[wireguard.home]\n\
             endpoint = \"203.0.113.10:51820\"\n\
             server_public_key = \"{valid_pub}\"\n\
             private_key = \"{valid_priv}\"\n\
             address = \"10.0.10.2/24\"\n\n\
             [[remote]]\n\
             name = \"box\"\n\
             host = \"me@10.0.10.5\"\n\
             wireguard = \"home\"\n"
        );
        let config = temp_config("wg-force-detach", &base_text);
        let dir = config.parent().unwrap();

        // Add a second profile in settings.toml (which causes overlay_holds(config, "wireguard")).
        let office = crate::WireGuardConfig {
            endpoint: Some("203.0.113.20:51820".into()),
            server_public_key: Some(valid_pub.into()),
            private_key: Some(crate::RedactedSecret::from(valid_priv)),
            address: Some("10.0.20.2/24".into()),
            ..Default::default()
        };
        crate::upsert_wireguard_profile(&config, "office", &office, false).unwrap();

        // Forced removal detaches `box` in config.toml and removes [wireguard.home], keeping
        // [wireguard.office] in settings.toml and leaving config.toml valid standalone TOML.
        let detached = remove_wireguard_profile_force(&config, "home").unwrap();
        assert_eq!(detached, vec!["box"]);

        let (cfg, warnings) = Config::load_with_warnings_from(&config).unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        assert!(cfg.wireguard("home").is_none());
        assert!(cfg.wireguard("office").is_some());
        assert_eq!(cfg.remote("box").unwrap().wireguard, None);

        let standalone_base = Config::parse(&std::fs::read_to_string(&config).unwrap()).unwrap();
        assert!(standalone_base.wireguard("home").is_none());
        assert_eq!(standalone_base.remote("box").unwrap().wireguard, None);

        // Read-only config.toml with an overlay override + referencing remote: force resets ONLY
        // the overlay override and keeps config.toml's profile & remote intact; a second call
        // fails closed without mutating anything.
        let ro_config = temp_config("wg-force-ro-override", &base_text);
        let ro_dir = ro_config.parent().unwrap();
        std::fs::set_permissions(&ro_config, std::fs::Permissions::from_mode(0o444)).unwrap();
        let override_home = crate::WireGuardConfig {
            endpoint: Some("203.0.113.88:51820".into()),
            server_public_key: Some(valid_pub.into()),
            address: Some("10.0.10.2/24".into()),
            ..Default::default()
        };
        crate::upsert_wireguard_profile(&ro_config, "home", &override_home, true).unwrap();

        let ro_detached = remove_wireguard_profile_force(&ro_config, "home").unwrap();
        assert!(ro_detached.is_empty(), "{ro_detached:?}");
        let (ro_cfg, _) = Config::load_with_warnings_from(&ro_config).unwrap();
        assert_eq!(
            ro_cfg.wireguard("home").unwrap().endpoint.as_deref(),
            Some("203.0.113.10:51820")
        );
        assert_eq!(
            ro_cfg.remote("box").unwrap().wireguard.as_deref(),
            Some("home")
        );
        let err = remove_wireguard_profile_force(&ro_config, "home").unwrap_err();
        assert!(err.contains("read-only config.toml"), "{err}");

        std::fs::set_permissions(&ro_config, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::remove_dir_all(ro_dir).unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }
}
