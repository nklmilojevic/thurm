use std::net::{IpAddr, Ipv6Addr};
use std::path::Path;

use crate::Config;
use crate::notifications::notification_keys;
use crate::overlay;
use crate::paths::config_path;
use crate::policy::PolicyAction;
use crate::resume::{ResumeProgramsMode, resume_rule_warnings};
use crate::schema::{AiConfig, ConfigError, HookEvent};
use crate::themes::ThemeSpec;
use crate::iroh::validate_iroh_listen;
use crate::wireguard::{REDACTED_SENTINEL, validate_wireguard_listen, validate_wireguard_profile};

/// The theme chosen in this process when the config file cannot record it (read-only, e.g.
/// managed by Nix or Home Manager): [`Config::load`] puts it over the file's for this session.
#[cfg(not(test))]
static SESSION_THEME: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

#[cfg(test)]
std::thread_local! {
    static SESSION_THEME: std::cell::RefCell<Option<String>> =
        const { std::cell::RefCell::new(None) };
}

/// Sets (or with `None` clears) the session's theme, as [`SESSION_THEME`].
pub fn set_session_theme(spec: Option<&ThemeSpec>) {
    let val = spec.map(ThemeSpec::to_string);
    #[cfg(not(test))]
    {
        *SESSION_THEME.lock().unwrap_or_else(|e| e.into_inner()) = val;
    }
    #[cfg(test)]
    {
        SESSION_THEME.with(|cell| *cell.borrow_mut() = val);
    }
}

fn with_session_theme(mut cfg: Config) -> Config {
    #[cfg(not(test))]
    let spec = SESSION_THEME
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    #[cfg(test)]
    let spec = SESSION_THEME.with(|cell| cell.borrow().clone());
    if let Some(spec) = spec {
        cfg.colors.theme = Some(spec);
    }
    cfg
}

impl Config {
    /// Load the config file; a missing file yields the defaults.
    pub fn load() -> Result<Config, ConfigError> {
        Self::load_with_warnings().map(|(cfg, _)| cfg)
    }

    pub fn load_from(path: &Path) -> Result<Config, ConfigError> {
        match std::fs::read_to_string(path) {
            Ok(text) => Self::parse(&text).map_err(|message| ConfigError {
                path: path.to_owned(),
                message,
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
            Err(e) => Err(ConfigError {
                path: path.to_owned(),
                message: e.to_string(),
            }),
        }
    }

    pub fn parse(text: &str) -> Result<Config, String> {
        Self::parse_with_warnings(text).map(|(cfg, _)| cfg)
    }

    /// Like [`Config::parse`], plus the keys it didn't know (a typo, or a setting of a newer
    /// Thurm): they are ignored, with a warning, instead of failing the whole file.
    pub fn parse_with_warnings(text: &str) -> Result<(Config, Vec<String>), String> {
        let mut unknown = Vec::new();
        let de = toml::Deserializer::parse(text)
            .map_err(|e| crate::edit::format_toml_error(text, e.message(), e.span()))?;
        let mut cfg: Config = serde_ignored::deserialize(de, |path| {
            unknown.push(format!("unknown setting `{path}` ignored"));
        })
        .map_err(|e| crate::edit::format_toml_error(text, e.message(), e.span()))?;
        cfg.notifications
            .apply_replaced_keys(&notification_keys(text));
        cfg.agents.bring_to_middle_pause_ms = cfg.agents.bring_to_middle_pause_ms.clamp(
            crate::schema::MIN_BRING_TO_MIDDLE_PAUSE_MS,
            crate::schema::MAX_BRING_TO_MIDDLE_PAUSE_MS,
        );
        cfg.validate()?;
        cfg.terminal.trusted_url_schemes =
            normalize_trusted_url_schemes(&cfg.terminal.trusted_url_schemes)?;
        cfg.drop_unusable_entries(&mut unknown);
        unknown.extend(resume_rule_warnings(
            cfg.session.resume_default_rules,
            &cfg.session.resume_rules,
        ));
        unknown.extend(cfg.agents.acp.warnings());
        Ok((cfg, unknown))
    }

    /// Like [`Config::parse`], but an unknown key is an error: for text Thurm writes (`thurm
    /// set`, remotes), where a typo must not be saved.
    pub fn parse_strict(text: &str) -> Result<Config, String> {
        let (cfg, warnings) = Self::parse_with_warnings(text)?;
        match warnings.first() {
            Some(w) => Err(w.clone()),
            None => Ok(cfg),
        }
    }

    /// Like [`Config::load`], with the warnings of [`Config::parse_with_warnings`].
    pub fn load_with_warnings() -> Result<(Config, Vec<String>), ConfigError> {
        Self::load_with_warnings_from(&config_path())
    }

    /// The config file at `path`, with the settings overlay beside it merged over it (see
    /// `overlay`), as [`Config::load_with_warnings`] reads it; the session's theme over both.
    pub(crate) fn load_with_warnings_from(
        path: &Path,
    ) -> Result<(Config, Vec<String>), ConfigError> {
        let path = path.to_owned();
        let fail = |message: String| ConfigError {
            path: path.clone(),
            message,
        };
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(fail(e.to_string())),
        };
        let file_policy = Self::parse_with_warnings(&text)
            .map_err(fail)?
            .0
            .agents
            .policy;
        let overlay_path = overlay::path_beside(&path);
        // Whether program resume or encrypted scrollback persistence settings in the overlay may
        // have been lost: it could not be read or parsed, or one of them was left out.
        let (merged_text, mut warnings, resume_lost, persist_scrollback_lost) =
            match overlay::read_for_load(&overlay_path) {
                Ok(overlay) => {
                    let merged = overlay::merge(&text, &overlay).map_err(fail)?;
                    let r_lost = merged
                        .rejected
                        .iter()
                        .any(|k| k == "*" || k == "session" || k.starts_with("session.resume"));
                    let p_lost = merged.rejected.iter().any(|k| {
                        k == "*"
                            || k == "session"
                            || k == "session.persist"
                            || k == "session.persist_scrollback_encrypted"
                            || k == "session.persist_scrollback_ttl_secs"
                    });
                    (merged.text, merged.warnings, r_lost, p_lost)
                }
                Err(e) => (
                    text,
                    vec![format!("{}: {e}", overlay_path.display())],
                    true,
                    true,
                ),
            };
        let (mut cfg, unknown) = Self::parse_with_warnings(&merged_text).map_err(fail)?;
        warnings.extend(unknown);
        // Defense-in-depth: never let an overlay relax `config.toml`'s `[agents.policy]` floor or
        // drop `config.toml` `deny` rules.
        cfg.agents.policy.default = std::cmp::max(file_policy.default, cfg.agents.policy.default);
        let file_deny_rules: Vec<_> = file_policy
            .rules
            .iter()
            .filter(|r| r.action == PolicyAction::Deny)
            .collect();
        let effective_deny_rules: Vec<_> = cfg
            .agents
            .policy
            .rules
            .iter()
            .filter(|r| r.action == PolicyAction::Deny)
            .collect();
        if !file_deny_rules.is_empty() && !effective_deny_rules.starts_with(&file_deny_rules) {
            cfg.agents.policy = file_policy;
            warnings.push(format!(
                "{}: agents.policy overlay ignored to preserve config.toml guardrails",
                overlay_path.display()
            ));
        }
        // It may have been the overlay that turned program resume off: the base config (or the
        // defaults) must not run a saved command the user meant to stop.
        if resume_lost && cfg.session.resume_programs != ResumeProgramsMode::Off {
            cfg.session.resume_programs = ResumeProgramsMode::Off;
            warnings.push(format!(
                "{}: program resume is off until it loads",
                overlay_path.display()
            ));
        }
        // Fail closed for encrypted scrollback persistence too if the overlay failed or rejected
        // session persistence keys.
        if persist_scrollback_lost && cfg.session.persist_scrollback_encrypted {
            cfg.session.persist_scrollback_encrypted = false;
            warnings.push(format!(
                "{}: encrypted scrollback persistence is off until it loads",
                overlay_path.display()
            ));
        }
        Ok((with_session_theme(cfg), warnings))
    }

    /// Drops the `[[commands]]` and `[[on]]` entries that cannot run, with a warning each: one
    /// mistake there (or an event of a newer Thurm) should not cost the rest of the file.
    fn drop_unusable_entries(&mut self, warnings: &mut Vec<String>) {
        let mut names = std::collections::HashSet::new();
        self.commands.retain(|c| {
            let problem = if c.name.trim().is_empty() {
                Some("has no name")
            } else if c.exec.is_empty() || c.exec[0].is_empty() {
                Some("has no exec")
            } else if !names.insert(c.name.clone()) {
                Some("has the name of an earlier one")
            } else {
                None
            };
            if let Some(p) = problem {
                warnings.push(format!("command {:?} {p}; ignored", c.name));
            }
            problem.is_none()
        });
        self.on.retain(|h| {
            let problem = if h.event().is_none() {
                Some(format!(
                    "unknown event {:?} (known: {})",
                    h.event,
                    HookEvent::ALL.map(HookEvent::name).join(", ")
                ))
            } else if h.exec.is_empty() || h.exec[0].is_empty() {
                Some(format!("{:?} has no exec", h.event))
            } else {
                None
            };
            if let Some(p) = &problem {
                warnings.push(format!("[[on]] {p}; ignored"));
            }
            problem.is_none()
        });
        self.keybindings.retain(|key, action| {
            let problem = if let Err(err) = crate::parse_key_sequence(key) {
                Some(err)
            } else if action.trim().is_empty() {
                Some("has no action".to_owned())
            } else {
                None
            };
            if let Some(p) = &problem {
                warnings.push(format!("keybindings {key:?} {p}; ignored"));
            }
            problem.is_none()
        });
    }

    fn validate(&self) -> Result<(), String> {
        // Numbers the app turns into sizes and pixel counts: a value out of these ranges would
        // be saved and then break (or crash) every launch.
        let f = &self.font;
        let w = &self.window;
        let q = &self.quick_terminal;
        let t = &self.terminal;
        for (key, value, lo, hi) in [
            ("font.size", f.size, 4.0, 200.0),
            ("font.line_height", f.line_height, 0.5, 4.0),
            ("font.letter_spacing", f.letter_spacing, -20.0, 100.0),
            ("window.padding_x", w.padding_x, 0.0, 200.0),
            ("window.padding_y", w.padding_y, 0.0, 200.0),
            ("window.opacity", w.opacity, 0.0, 1.0),
            (
                "window.unfocused_split_dim",
                w.unfocused_split_dim,
                0.0,
                1.0,
            ),
            ("window.pane_gap", w.pane_gap, 0.0, 64.0),
            ("window.sidebar_width", w.sidebar_width, 0.0, 2000.0),
            ("cursor.thickness", self.cursor.thickness, 0.0, 20.0),
            (
                "terminal.scroll_multiplier",
                t.scroll_multiplier,
                0.01,
                100.0,
            ),
            (
                "terminal.selection_corner_radius",
                t.selection_corner_radius,
                0.0,
                32.0,
            ),
            ("quick_terminal.size", q.size, 0.0, 1.0),
            (
                "quick_terminal.animation_duration",
                q.animation_duration,
                0.0,
                5.0,
            ),
            ("quick_terminal.opacity", q.opacity.unwrap_or(1.0), 0.0, 1.0),
        ] {
            check_range(key, value, lo, hi)?;
        }
        for (key, value, hi) in [
            ("window.blur", u64::from(w.blur), 100),
            ("window.columns", u64::from(w.columns), 1000),
            ("window.rows", u64::from(w.rows), 1000),
            (
                "cursor.shader_min_distance",
                u64::from(self.cursor.shader_min_distance),
                u64::from(crate::schema::MAX_CURSOR_SHADER_MIN_DISTANCE),
            ),
            ("terminal.scrollback", t.scrollback as u64, 10_000_000),
            (
                "terminal.image_memory_mib",
                t.image_memory_mib as u64,
                16_384,
            ),
            ("session.idle_suspend_secs", self.session.idle_suspend_secs, 86_400),
            (
                "session.persist_scrollback_ttl_secs",
                self.session.persist_scrollback_ttl_secs,
                crate::schema::MAX_PERSIST_SCROLLBACK_TTL_SECS,
            ),
        ] {
            if value > hi {
                return Err(format!("{key} = {value} is out of range (at most {hi})"));
            }
        }
        if self.cursor.shader_custom_path.contains('\0') {
            return Err("cursor.shader_custom_path must not contain NUL bytes".to_owned());
        }
        self.agents.policy.validate()?;
        validate_ai_config(&self.ai)?;
        crate::ssh_agent::validate_ssh_agent_socket_str(&self.ssh_agent_socket)?;
        if t.trusted_url_schemes.len() > MAX_TRUSTED_URL_SCHEMES {
            return Err(format!(
                "terminal.trusted_url_schemes has {} entries (at most {MAX_TRUSTED_URL_SCHEMES})",
                t.trusted_url_schemes.len()
            ));
        }
        for scheme in &t.trusted_url_schemes {
            validate_trusted_url_scheme(scheme)?;
        }
        if t.disabled_lenses.len() > 128 {
            return Err(format!(
                "terminal.disabled_lenses has {} entries (at most 128)",
                t.disabled_lenses.len()
            ));
        }
        for lens_id in &t.disabled_lenses {
            if lens_id.is_empty()
                || lens_id.len() > 64
                || !lens_id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
            {
                return Err(format!(
                    "terminal.disabled_lenses: invalid lens id {lens_id:?}"
                ));
            }
        }
        for (name, wg) in &self.wireguard {
            validate_wireguard_profile(name, wg)?;
        }
        validate_wireguard_listen(&self.wireguard_listen)?;
        validate_iroh_listen(&self.iroh_listen)?;
        let mut seen = std::collections::HashSet::new();
        let mut seen_aliases = std::collections::HashSet::new();
        for r in &self.remote {
            r.validate()?;
            if !seen.insert(r.name.as_str()) {
                return Err(format!("remote {:?} is defined twice", r.name));
            }
            if let Some(wg_name) = &r.wireguard
                && !self.wireguard.contains_key(wg_name)
            {
                return Err(format!(
                    "remote {:?} references unknown wireguard profile {:?}",
                    r.name, wg_name
                ));
            }
        }
        for r in &self.remote {
            for alias in &r.aliases {
                let nfc = crate::remote::normalize_session_link_alias_key(alias);
                if seen.contains(nfc.as_str()) {
                    return Err(format!(
                        "remote {:?}: alias {:?} conflicts with a configured remote name",
                        r.name, alias
                    ));
                }
                if !seen_aliases.insert(nfc) {
                    return Err(format!(
                        "remote {:?}: alias {:?} is already claimed by another remote",
                        r.name, alias
                    ));
                }
            }
        }
        Ok(())
    }
}

fn check_range(key: &str, value: f64, lo: f64, hi: f64) -> Result<(), String> {
    if value.is_finite() && (lo..=hi).contains(&value) {
        Ok(())
    } else {
        Err(format!("{key} = {value} is out of range ({lo} to {hi})"))
    }
}

pub const MAX_TRUSTED_URL_SCHEMES: usize = 256;
pub const MAX_URL_SCHEME_LEN: usize = 64;

const BLOCKED_URL_SCHEMES: &[&str] = &[
    "javascript",
    "data",
    "vbscript",
    "blob",
    "about",
    "file",
    "applescript",
    "osascript",
    "shortcuts",
    "x-man-page",
    "scripteditor",
    "x-apple.scripteditor",
];

const PROMPT_ONLY_URL_SCHEMES: &[&str] = &[
    "smb", "afp", "nfs", "cifs", "ssh", "telnet", "vnc", "rdp",
];

/// Returns `true` if `scheme` (any ASCII case) is a blocked dangerous scheme that must never
/// be allowlisted or opened automatically from terminal links.
pub fn is_blocked_url_scheme(scheme: &str) -> bool {
    let lower = scheme.to_ascii_lowercase();
    BLOCKED_URL_SCHEMES.contains(&lower.as_str())
}

/// Validates and normalizes one `terminal.trusted_url_schemes` entry to lowercase ASCII
/// per RFC 3986 (`[a-z][a-z0-9+.-]*`), rejecting blocked schemes, prompt-only network/remote-shell
/// schemes, and `http`/`https`.
pub fn validate_trusted_url_scheme(raw: &str) -> Result<String, String> {
    if raw.is_empty() || raw.len() > MAX_URL_SCHEME_LEN {
        return Err(format!(
            "terminal.trusted_url_schemes: invalid scheme {raw:?} (must be 1..={MAX_URL_SCHEME_LEN} ASCII characters)"
        ));
    }
    let bytes = raw.as_bytes();
    if !bytes[0].is_ascii_alphabetic()
        || !bytes[1..]
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'.' | b'-'))
    {
        return Err(format!(
            "terminal.trusted_url_schemes: invalid URL scheme {raw:?} (expected [a-z][a-z0-9+.-]*)"
        ));
    }
    let lower = raw.to_ascii_lowercase();
    if is_blocked_url_scheme(&lower) {
        return Err(format!(
            "terminal.trusted_url_schemes: scheme {lower:?} is blocked for security"
        ));
    }
    if PROMPT_ONLY_URL_SCHEMES.contains(&lower.as_str()) {
        return Err(format!(
            "terminal.trusted_url_schemes: scheme {lower:?} cannot be auto-trusted and always requires confirmation"
        ));
    }
    if lower == "http" || lower == "https" {
        return Err(format!(
            "terminal.trusted_url_schemes: {lower:?} is always allowed and cannot be listed"
        ));
    }
    Ok(lower)
}

/// Validates, normalizes to lowercase ASCII, and deduplicates `schemes` in first-seen order.
pub fn normalize_trusted_url_schemes(schemes: &[String]) -> Result<Vec<String>, String> {
    if schemes.len() > MAX_TRUSTED_URL_SCHEMES {
        return Err(format!(
            "terminal.trusted_url_schemes has {} entries (at most {MAX_TRUSTED_URL_SCHEMES})",
            schemes.len()
        ));
    }
    let mut out = Vec::with_capacity(schemes.len());
    let mut seen = std::collections::HashSet::new();
    for raw in schemes {
        let normalized = validate_trusted_url_scheme(raw)?;
        if seen.insert(normalized.clone()) {
            out.push(normalized);
        }
    }
    Ok(out)
}

/// Validated AI backend endpoint components.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AiEndpointInfo {
    pub url: String,
    pub scheme: String,
    pub host: String,
    pub port: u16,
    pub is_loopback: bool,
}

fn is_valid_ai_dns_label(label: &str) -> bool {
    !label.is_empty()
        && label.len() <= 63
        && !label.starts_with('-')
        && !label.ends_with('-')
        && label
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn is_ipv4_numeric_part(part: &str) -> bool {
    if let Some(hex) = part.strip_prefix("0x").or_else(|| part.strip_prefix("0X")) {
        !hex.is_empty() && hex.bytes().all(|b| b.is_ascii_hexdigit())
    } else {
        !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit())
    }
}

fn is_canonical_ipv4_part(part: &str) -> bool {
    (part == "0" || (!part.starts_with('0') && !part.is_empty()))
        && part.bytes().all(|b| b.is_ascii_digit())
        && part.parse::<u8>().is_ok()
}

fn is_disallowed_ai_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            v4.is_unspecified() || v4.is_link_local() || v4.is_broadcast() || v4.is_multicast()
        }
        IpAddr::V6(v6) => {
            let link_local = (v6.segments()[0] & 0xffc0) == 0xfe80;
            v6.is_unspecified()
                || v6.is_multicast()
                || link_local
                || v6.to_ipv4_mapped().is_some_and(|v4| {
                    v4.is_unspecified()
                        || v4.is_link_local()
                        || v4.is_broadcast()
                        || v4.is_multicast()
                })
        }
    }
}

/// Returns `true` if `host` (with or without `[...]` brackets or a trailing `.`) is a loopback
/// host (`localhost`, `*.localhost`, `127.0.0.0/8`, `::1`, or `::ffff:127.0.0.0/104`).
pub fn is_loopback_host(host: &str) -> bool {
    let trimmed = host.trim();
    if trimmed.is_empty() {
        return false;
    }
    let unbracketed = trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(trimmed);
    if let Ok(ip) = unbracketed.parse::<IpAddr>() {
        return match ip {
            IpAddr::V4(v4) => v4.is_loopback(),
            IpAddr::V6(v6) => {
                v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
            }
        };
    }
    let normalized = trimmed.strip_suffix('.').unwrap_or(trimmed);
    if normalized.eq_ignore_ascii_case("localhost") {
        return true;
    }
    if normalized.len() > ".localhost".len() {
        let split_at = normalized.len() - ".localhost".len();
        if normalized.is_char_boundary(split_at)
            && normalized[split_at..].eq_ignore_ascii_case(".localhost")
        {
            return normalized[..split_at]
                .split('.')
                .all(is_valid_ai_dns_label);
        }
    }
    false
}

/// Validates an `[ai] endpoint` URL:
/// - rejects empty strings, whitespace, control characters, `?`, `#`, and `userinfo@`
/// - requires `http://` or `https://`
/// - requires non-empty valid host (`[ipv6]`, canonical IPv4, or DNS name) and `1..=65535` port
/// - rejects unspecified, link-local, broadcast, and multicast IP literals (including IPv4-mapped IPv6)
/// - enforces `https://` for all non-loopback hosts (`http://` is permitted only on loopback).
pub fn validate_ai_endpoint(endpoint: &str) -> Result<AiEndpointInfo, String> {
    if endpoint
        .chars()
        .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
    {
        return Err("ai.endpoint must not contain control characters".into());
    }
    let trimmed = endpoint.trim();
    if trimmed.is_empty() {
        return Err("ai.endpoint cannot be empty".into());
    }
    if trimmed.chars().any(char::is_whitespace) {
        return Err("ai.endpoint must not contain whitespace".into());
    }
    if trimmed.contains('?') || trimmed.contains('#') {
        return Err("ai.endpoint must not contain query strings or fragments".into());
    }
    let Some((scheme_raw, after)) = trimmed.split_once("://") else {
        return Err("ai.endpoint must use http:// or https://".into());
    };
    let scheme = if scheme_raw.eq_ignore_ascii_case("http") {
        "http"
    } else if scheme_raw.eq_ignore_ascii_case("https") {
        "https"
    } else {
        return Err("ai.endpoint scheme must be http or https".into());
    };

    let (authority, path) = match after.find('/') {
        Some(idx) => (&after[..idx], &after[idx..]),
        None => (after, ""),
    };
    if authority.is_empty() {
        return Err("ai.endpoint must include a host".into());
    }
    if authority.contains('@') {
        return Err("ai.endpoint must not contain userinfo".into());
    }
    if authority.contains('\\') || authority.contains('%') || path.contains('\\') {
        return Err("ai.endpoint contains invalid characters".into());
    }

    let (host_clean, port_opt) = if authority.starts_with('[') {
        let Some(close) = authority.find(']') else {
            return Err("ai.endpoint has an unclosed IPv6 host".into());
        };
        let inner = &authority[1..close];
        let v6 = inner
            .parse::<Ipv6Addr>()
            .map_err(|_| "ai.endpoint has an invalid IPv6 host".to_owned())?;
        if is_disallowed_ai_ip(IpAddr::V6(v6)) {
            return Err("ai.endpoint IP address is disallowed (unspecified, link-local, broadcast, or multicast)".into());
        }
        let rest = &authority[close + 1..];
        let port = if rest.is_empty() {
            None
        } else {
            Some(
                rest.strip_prefix(':')
                    .ok_or_else(|| "ai.endpoint has invalid characters after IPv6 host".to_owned())?,
            )
        };
        (v6.to_string(), port)
    } else {
        if authority.contains('[') || authority.contains(']') {
            return Err("ai.endpoint host has stray brackets".into());
        }
        let (host_raw, port) = match authority.split_once(':') {
            Some((h, p)) => {
                if p.contains(':') {
                    return Err("ai.endpoint host has invalid port separator".into());
                }
                (h, Some(p))
            }
            None => (authority, None),
        };
        if host_raw.is_empty() || host_raw.len() > 253 {
            return Err("ai.endpoint must include a valid non-empty host".into());
        }
        let trimmed_dot = host_raw.strip_suffix('.').unwrap_or(host_raw);
        if trimmed_dot.is_empty() {
            return Err("ai.endpoint must include a non-empty host".into());
        }
        let parts: Vec<&str> = trimmed_dot.split('.').collect();
        if (1..=4).contains(&parts.len()) && parts.iter().all(|p| is_ipv4_numeric_part(p)) {
            let is_canonical = !host_raw.ends_with('.')
                && parts.len() == 4
                && parts.iter().all(|p| is_canonical_ipv4_part(p));
            if !is_canonical {
                return Err("ai.endpoint non-canonical IPv4 host is not allowed".into());
            }
        }
        if let Ok(ip) = host_raw.parse::<IpAddr>() {
            if is_disallowed_ai_ip(ip) {
                return Err("ai.endpoint IP address is disallowed (unspecified, link-local, broadcast, or multicast)".into());
            }
            (ip.to_string(), port)
        } else {
            if !parts.iter().all(|p| is_valid_ai_dns_label(p)) {
                return Err("ai.endpoint has an invalid hostname".into());
            }
            (host_raw.to_ascii_lowercase(), port)
        }
    };

    let port = match port_opt {
        Some(port_str) => {
            if port_str.is_empty() || !port_str.bytes().all(|b| b.is_ascii_digit()) {
                return Err("ai.endpoint port must be 1..=65535".into());
            }
            port_str
                .parse::<u16>()
                .ok()
                .filter(|&p| p >= 1)
                .ok_or_else(|| "ai.endpoint port must be 1..=65535".to_owned())?
        }
        None => {
            if scheme == "https" {
                443
            } else {
                80
            }
        }
    };

    let is_loopback = is_loopback_host(&host_clean);
    if scheme == "http" && !is_loopback {
        return Err(
            "ai.endpoint must use https:// for non-loopback hosts (plain http:// is allowed only for loopback hosts)"
                .into(),
        );
    }

    Ok(AiEndpointInfo {
        url: format!("{scheme}://{authority}{path}"),
        scheme: scheme.to_owned(),
        host: host_clean,
        port,
        is_loopback,
    })
}

/// Validates `[ai]` configuration fields without performing network or filesystem I/O
/// (`wasm32`-clean).
pub fn validate_ai_config(ai: &AiConfig) -> Result<(), String> {
    if !(1..=120).contains(&ai.timeout_secs) {
        return Err(format!(
            "ai.timeout_secs = {} is out of range (1 to 120)",
            ai.timeout_secs
        ));
    }
    if !ai.endpoint.trim().is_empty() {
        validate_ai_endpoint(&ai.endpoint)?;
    }
    if ai
        .model
        .chars()
        .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
    {
        return Err("ai.model must not contain control characters".into());
    }
    if let Some(secret) = &ai.api_key {
        let raw = secret.expose();
        if raw.trim().is_empty() {
            return Err("ai.api_key cannot be empty".into());
        }
        if raw.trim() == REDACTED_SENTINEL {
            return Err(format!("ai.api_key cannot be {REDACTED_SENTINEL}"));
        }
        if raw
            .chars()
            .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
        {
            return Err("ai.api_key must not contain control characters".into());
        }
    }
    if !ai.api_key_env.is_empty() {
        if ai.api_key_env.len() > 128 {
            return Err("ai.api_key_env exceeds 128 characters".into());
        }
        let bytes = ai.api_key_env.as_bytes();
        if !(bytes[0].is_ascii_alphabetic() || bytes[0] == b'_')
            || !bytes[1..]
                .iter()
                .all(|b| b.is_ascii_alphanumeric() || *b == b'_')
        {
            return Err(
                "ai.api_key_env must match ^[A-Za-z_][A-Za-z0-9_]*$".into(),
            );
        }
    }
    Ok(())
}
