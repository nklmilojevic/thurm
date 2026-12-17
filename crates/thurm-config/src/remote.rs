use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::edit::{check_edit, config_read_only, edit_config, overlay_holds};
use crate::iroh::{IrohRemoteTarget, validate_iroh_remote};
use crate::overlay;
use crate::paths::config_path;

/// Whether a `[[remote]]` host attaches to a remote `thurmd` daemon or connects directly via
/// pure-Rust SSH / Mosh (`thurm-direct`).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RemoteMode {
    #[default]
    Thurmd,
    Direct,
}

/// Transport used by a `mode = "direct"` `[[remote]]` host.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DirectTransport {
    /// Mosh, falling back to SSH when `mosh-server` cannot start or UDP is blocked.
    #[default]
    Mosh,
    /// Mosh only (no SSH shell fallback).
    MoshOnly,
    /// Plain SSH PTY shell only.
    Ssh,
}

/// A host whose `thurmd` the app attaches to over the system `ssh`, or over the tailnet, or a
/// host reached directly over pure-Rust SSH/Mosh (`mode = "direct"`).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct RemoteConfig {
    /// Shown in the sidebar and used by `thurm --remote NAME`: letters, digits, `-`, `_`.
    pub name: String,
    /// ssh target: a `Host` alias, `user@host` or `ssh://user@host:port`. Empty for a host
    /// reached over the tailnet only (see [`RemoteConfig::ssh_target`]).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub host: String,
    /// The remote daemon's socket; discovered with `thurm socket-path` when unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub socket: Option<String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// OSC 52 clipboard reads by this host's programs: ask every time, always allow, or never.
    #[serde(default)]
    pub clipboard_read: ClipboardRead,
    /// Reach the daemon over the tailnet instead of an ssh tunnel: its
    /// `wss://<node>.<tailnet>.ts.net/v1/connect`, a `ws://<address>:<port>/v1/connect` of its
    /// host listener, or a peer's name (see [`parse_remote_tailnet`]). `host` stays ssh's, for
    /// installing, the doctor and handoff, when it has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tailnet: Option<String>,
    /// Reach the daemon peer-to-peer over Iroh QUIC (`mode = "thurmd"` only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub iroh: Option<IrohRemoteTarget>,
    /// The daemon's identifier as it was when the host was added, to refuse adding the same
    /// daemon under a second name. Dropped when the host's `host`, `tailnet`, `iroh`, `socket`,
    /// `wireguard`, or `mode` is changed ([`with_remote_setting`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub daemon_id: Option<String>,
    /// Cmd-click on a `localhost` link in this host's panes opens it through a forward of that
    /// port to this Mac, instead of this Mac's own port.
    #[serde(default = "default_true")]
    pub forward_links: bool,
    /// Icon shown for this host in the sidebar and pickers: a preset (`mac-studio`, `mac-mini`,
    /// `macbook`, `imac`, `mac-pro`, `pc`, `server`, `cloud`, `cpu`, `drive`, `terminal`,
    /// `globe`), or an SF Symbol name on macOS. Unset = the default globe.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    /// Named `[wireguard.<name>]` profile to route connections to this host through.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wireguard: Option<String>,
    /// Connection mode: `"thurmd"` (default) or `"direct"` (pure-Rust SSH/Mosh).
    #[serde(default)]
    pub mode: RemoteMode,
    /// Direct transport (`"mosh"`, `"mosh_only"`, `"ssh"`). Only valid when `mode = "direct"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transport: Option<DirectTransport>,
    /// Optional SSH username override for `mode = "direct"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    /// Optional private key path for `mode = "direct"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity_file: Option<String>,
    /// Pinned server host key fingerprints (`SHA256:<base64>`) for `mode = "direct"`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub host_keys: Vec<String>,
    /// Optional remote `mosh-server` binary path for `mode = "direct"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mosh_server: Option<String>,
    /// Optional UDP port or `START:END` range for Mosh in `mode = "direct"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mosh_ports: Option<String>,
    /// Explicit session-link host aliases (e.g. `"Work Mac"` from an iOS direct host) that
    /// resolve incoming `thurm://session?host=…` links to this remote's canonical `name`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<String>,
}

impl Default for RemoteConfig {
    fn default() -> Self {
        Self {
            name: String::new(),
            host: String::new(),
            socket: None,
            enabled: true,
            clipboard_read: ClipboardRead::default(),
            tailnet: None,
            iroh: None,
            daemon_id: None,
            forward_links: true,
            icon: None,
            wireguard: None,
            mode: RemoteMode::Thurmd,
            transport: None,
            user: None,
            identity_file: None,
            host_keys: Vec::new(),
            mosh_server: None,
            mosh_ports: None,
            aliases: Vec::new(),
        }
    }
}

impl RemoteConfig {
    /// Its ssh target, `None` for a host reached over the tailnet only.
    pub fn ssh_target(&self) -> Option<&str> {
        Some(self.host.trim()).filter(|h| !h.is_empty())
    }

    /// Whether localhost link forwarding is active for this host (`mode = "thurmd"` only).
    pub fn effective_forward_links(&self) -> bool {
        self.mode == RemoteMode::Thurmd && self.forward_links
    }

    /// Effective direct transport (defaults to `Mosh`).
    pub fn effective_transport(&self) -> DirectTransport {
        self.transport.unwrap_or_default()
    }

    /// Parses [`Self::tailnet`] when present and valid.
    pub fn tailnet_target(&self) -> Option<TailnetTarget> {
        self.tailnet
            .as_deref()
            .and_then(|t| parse_remote_tailnet(t).ok())
    }

    /// Reports whether this `[[remote]]` entry already refers to the given tailnet peer
    /// (by `daemon_id`, MagicDNS FQDN / first label, or tailnet IP address).
    pub fn matches_tailnet_peer(
        &self,
        dns_name: &str,
        addrs: &[String],
        daemon_id: Option<&str>,
    ) -> bool {
        if let (Some(saved_id), Some(peer_id)) = (
            self.daemon_id.as_deref().filter(|s| !s.is_empty()),
            daemon_id.filter(|s| !s.is_empty()),
        ) && saved_id == peer_id
        {
            return true;
        }
        let fqdn = dns_name.trim().trim_end_matches('.');
        let first_label = fqdn.split('.').next().unwrap_or("");
        match self.tailnet_target() {
            Some(TailnetTarget::Url { host, .. }) => {
                let h = host.trim().trim_end_matches('.');
                let h_unbracketed = h.strip_prefix('[').and_then(|s| s.strip_suffix(']')).unwrap_or(h);
                (!fqdn.is_empty() && h.eq_ignore_ascii_case(fqdn))
                    || addrs.iter().any(|a| a.eq_ignore_ascii_case(h_unbracketed))
            }
            Some(TailnetTarget::Name(name)) => {
                let n = name.trim().trim_end_matches('.');
                (!fqdn.is_empty() && n.eq_ignore_ascii_case(fqdn))
                    || (!n.contains('.') && !first_label.is_empty() && n.eq_ignore_ascii_case(first_label))
            }
            None => false,
        }
    }

    /// Suggests a valid `[[remote]]` name (1..=32 `[A-Za-z0-9_-]`, not `"local"`) from an
    /// arbitrary display name (used when adopting an iOS-added host record onto Mac config).
    pub fn suggest_name(raw: &str) -> String {
        let mut out = String::with_capacity(raw.len().min(32));
        let mut prev_dash = false;
        for ch in raw.trim().chars() {
            if out.len() >= 32 {
                break;
            }
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                out.push(ch);
                prev_dash = false;
            } else if !out.is_empty() && !prev_dash {
                out.push('-');
                prev_dash = true;
            }
        }
        while out.ends_with('-') || out.ends_with('_') {
            out.pop();
        }
        if validate_new_remote_name(&out).is_err() {
            "remote-host".to_owned()
        } else {
            out
        }
    }

    /// Reconstructs a secret-free `mode = "thurmd"` [`RemoteConfig`] from a [`thurm_proto::SyncedHostRecord`].
    ///
    /// Always leaves `clipboard_read` at [`ClipboardRead::Ask`] and `wireguard` at `None`.
    pub fn from_synced_record(record: &thurm_proto::SyncedHostRecord) -> Result<Self, String> {
        thurm_proto::validate_synced_host_record(record)?;
        validate_new_remote_name(&record.name)?;
        if record.deleted {
            return Err(format!("remote {:?} is deleted", record.name));
        }
        let ssh_target = record
            .ssh_target
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let ssh_host = record
            .ssh_host
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let ssh_user = record
            .ssh_user
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if let Some(u) = ssh_user {
            validate_remote_user(u)?;
        }
        let host = if let Some(target) = ssh_target {
            if target.chars().any(|c| is_unsafe_unicode_scalar(c) || c.is_whitespace()) {
                return Err("ssh_target contains invalid characters".into());
            }
            target.to_owned()
        } else if let Some(h) = ssh_host {
            if h.chars().any(|c| is_unsafe_unicode_scalar(c) || c.is_whitespace()) {
                return Err("ssh_host contains invalid characters".into());
            }
            match (ssh_user, record.ssh_port) {
                (Some(u), Some(port)) if port != 22 => {
                    let hp = if h.contains(':') && !h.starts_with('[') {
                        format!("[{h}]")
                    } else {
                        h.to_owned()
                    };
                    format!("ssh://{u}@{hp}:{port}")
                }
                (None, Some(port)) if port != 22 => {
                    let hp = if h.contains(':') && !h.starts_with('[') {
                        format!("[{h}]")
                    } else {
                        h.to_owned()
                    };
                    format!("ssh://{hp}:{port}")
                }
                (Some(u), _) => format!("{u}@{h}"),
                (None, _) => h.to_owned(),
            }
        } else {
            String::new()
        };
        let tailnet = record
            .tailnet_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                record
                    .plain_urls
                    .first()
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
            });
        if let Some(t) = &tailnet {
            parse_remote_tailnet(t)?;
        }
        let remote = Self {
            name: record.name.clone(),
            host,
            socket: record
                .ssh_socket
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
            enabled: record.enabled,
            clipboard_read: ClipboardRead::Ask,
            tailnet,
            iroh: None,
            daemon_id: record
                .daemon_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
            forward_links: record.forward_links,
            icon: record
                .icon
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
            wireguard: None,
            mode: RemoteMode::Thurmd,
            transport: None,
            user: None,
            identity_file: None,
            host_keys: Vec::new(),
            mosh_server: None,
            mosh_ports: None,
            aliases: Vec::new(),
        };
        remote.validate()?;
        Ok(remote)
    }

    /// Validates this `[[remote]]` entry's fields and cross-field invariants.
    pub fn validate(&self) -> Result<(), String> {
        validate_remote_name(&self.name)?;
        if self.host.trim().starts_with('-') {
            return Err(format!("remote {:?}: host must not start with '-'", self.name));
        }
        if let Some(icon) = &self.icon {
            validate_remote_icon(icon)?;
        }
        let mut seen_aliases = std::collections::HashSet::new();
        for alias in &self.aliases {
            validate_session_link_alias(alias)
                .map_err(|e| format!("remote {:?}: {e}", self.name))?;
            let nfc = normalize_session_link_alias_key(alias);
            if nfc == self.name {
                return Err(format!(
                    "remote {:?}: alias {:?} duplicates remote name",
                    self.name, alias
                ));
            }
            if !seen_aliases.insert(nfc) {
                return Err(format!(
                    "remote {:?}: duplicate alias {:?}",
                    self.name, alias
                ));
            }
        }
        if self.tailnet.is_some() && self.wireguard.is_some() {
            return Err(format!(
                "remote {:?} cannot combine tailnet and wireguard transports",
                self.name
            ));
        }
        if self.tailnet.is_some() && self.iroh.is_some() {
            return Err(format!(
                "remote {:?} cannot combine tailnet and iroh transports",
                self.name
            ));
        }
        if self.iroh.is_some() && self.wireguard.is_some() {
            return Err(format!(
                "remote {:?} cannot combine iroh and wireguard transports",
                self.name
            ));
        }
        if let Some(wg_name) = &self.wireguard
            && (wg_name.trim() != wg_name
                || crate::wireguard::validate_wireguard_name(wg_name).is_err())
        {
            return Err(format!(
                "remote {:?} has invalid wireguard profile name {:?}",
                self.name, wg_name
            ));
        }
        if let Some(iroh) = &self.iroh {
            validate_iroh_remote(iroh).map_err(|e| format!("remote {:?}: {e}", self.name))?;
        }
        match self.mode {
            RemoteMode::Thurmd => {
                if self.host.trim().is_empty() && self.tailnet.is_none() && self.iroh.is_none() {
                    return Err(format!(
                        "remote {:?} needs a host (its ssh target), a tailnet address, or an iroh target",
                        self.name
                    ));
                }
                if self.transport.is_some()
                    || self.user.is_some()
                    || self.identity_file.is_some()
                    || !self.host_keys.is_empty()
                    || self.mosh_server.is_some()
                    || self.mosh_ports.is_some()
                {
                    return Err(format!(
                        "remote {:?} sets direct-only options (transport/user/identity_file/host_keys/mosh_server/mosh_ports) without mode = \"direct\"",
                        self.name
                    ));
                }
            }
            RemoteMode::Direct => {
                let host = self.host.trim();
                if host.is_empty() {
                    return Err(format!(
                        "remote {:?} with mode = \"direct\" requires a host",
                        self.name
                    ));
                }
                if host.chars().any(|c| is_unsafe_unicode_scalar(c) || c.is_whitespace()) {
                    return Err(format!(
                        "remote {:?}: host must not contain whitespace, control, or format characters",
                        self.name
                    ));
                }
                let lower = host.to_ascii_lowercase();
                if lower.starts_with("ws://") || lower.starts_with("wss://") {
                    return Err(format!(
                        "remote {:?}: ws:// and wss:// tailnet daemon URLs require mode = \"thurmd\"",
                        self.name
                    ));
                }
                if self.socket.is_some() {
                    return Err(format!(
                        "remote {:?} with mode = \"direct\" cannot set a thurmd socket",
                        self.name
                    ));
                }
                if self.tailnet.is_some() {
                    return Err(format!(
                        "remote {:?} with mode = \"direct\" cannot set a tailnet daemon URL (put *.ts.net in host instead)",
                        self.name
                    ));
                }
                if self.iroh.is_some() {
                    return Err(format!(
                        "remote {:?} with mode = \"direct\" cannot set an iroh target (iroh requires mode = \"thurmd\")",
                        self.name
                    ));
                }
                if self.transport == Some(DirectTransport::Ssh)
                    && (self.mosh_server.is_some() || self.mosh_ports.is_some())
                {
                    return Err(format!(
                        "remote {:?} cannot set mosh_server or mosh_ports when transport = \"ssh\"",
                        self.name
                    ));
                }
                if let Some(u) = &self.user {
                    validate_remote_user(u).map_err(|e| format!("remote {:?}: {e}", self.name))?;
                }
                if let Some(p) = &self.identity_file {
                    validate_identity_file_str(p)
                        .map_err(|e| format!("remote {:?}: {e}", self.name))?;
                }
                for key in &self.host_keys {
                    validate_host_key_fingerprint(key)
                        .map_err(|e| format!("remote {:?}: {e}", self.name))?;
                }
                if let Some(srv) = &self.mosh_server {
                    validate_mosh_server(srv)
                        .map_err(|e| format!("remote {:?}: {e}", self.name))?;
                }
                if let Some(ports) = &self.mosh_ports {
                    validate_mosh_ports(ports)
                        .map_err(|e| format!("remote {:?}: {e}", self.name))?;
                }
            }
        }
        Ok(())
    }
}

/// Where a `[[remote]]`'s `tailnet` points.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TailnetTarget {
    /// A daemon's WebSocket: `url` as the client opens it, `host` and `port` to dial.
    Url {
        url: String,
        tls: bool,
        host: String,
        port: u16,
    },
    /// A peer's name, resolved through the embedded node to its `wss://` address.
    Name(String),
}

/// Reads a `[[remote]]`'s `tailnet`: a `wss://` or `ws://` URL (path `/v1/connect` or none; a
/// `ws://` one needs its port), or a peer's MagicDNS name.
pub fn parse_remote_tailnet(value: &str) -> Result<TailnetTarget, String> {
    let value = value.trim();
    let bad = |why: &str| Err(format!("tailnet address {value:?}: {why}"));
    let (tls, rest) = if let Some(r) = value.strip_prefix("wss://") {
        (true, r)
    } else if let Some(r) = value.strip_prefix("ws://") {
        (false, r)
    } else if value.contains("://") || value.contains('/') {
        return bad("use wss://, ws:// or a peer's name");
    } else {
        let name = value.trim_end_matches('.');
        let ok = !name.is_empty()
            && name.len() <= 253
            && name.split('.').all(thurm_proto::tailnet::valid_hostname);
        return if ok {
            Ok(TailnetTarget::Name(name.to_owned()))
        } else {
            bad("not a peer's name")
        };
    };
    let (authority, path) = match rest.find('/') {
        Some(i) => rest.split_at(i),
        None => (rest, ""),
    };
    if !(path.is_empty() || path == thurm_proto::tailnet::CONNECT_PATH) {
        return bad("the path must be /v1/connect");
    }
    let (host, port) = if let Some(v6) = authority.strip_prefix('[') {
        let Some((addr, after)) = v6.split_once(']') else {
            return bad("unclosed [");
        };
        // Nothing after the bracket but its port.
        let port = match after {
            "" => None,
            p => match p.strip_prefix(':') {
                Some(p) => Some(p),
                None => return bad("bad host"),
            },
        };
        (addr, port)
    } else {
        match authority.rsplit_once(':') {
            Some((h, p)) => (h, Some(p)),
            None => (authority, None),
        }
    };
    if host.is_empty() || host.contains(['@', '?', '#', ' ']) {
        return bad("no host");
    }
    let port = match port {
        Some(p) => match p.parse::<u16>() {
            Ok(p) if p > 0 => p,
            _ => return bad("bad port"),
        },
        None if tls => 443,
        None => return bad("a ws:// address needs its port (the host listener's, like :7297)"),
    };
    let shown = if host.contains(':') {
        format!("[{host}]")
    } else {
        host.to_owned()
    };
    let scheme = if tls { "wss" } else { "ws" };
    let path = thurm_proto::tailnet::CONNECT_PATH;
    let url = if tls && port == 443 {
        format!("{scheme}://{shown}{path}")
    } else {
        format!("{scheme}://{shown}:{port}{path}")
    };
    Ok(TailnetTarget::Url {
        url,
        tls,
        host: host.trim_end_matches('.').to_owned(),
        port,
    })
}

fn default_true() -> bool {
    true
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ClipboardRead {
    #[default]
    Ask,
    Always,
    Never,
}

/// The name the app gives this machine's own daemon; no `[[remote]]` may use it.
pub const LOCAL_HOST: &str = "local";

/// Checks a `[[remote]]` name (it names files and appears in commands).
///
/// Preserves compatibility for legacy configs that already use mixed-case `"Local"`, while
/// rejecting exact `"local"` (which names the local host). For newly added or adopted remotes,
/// prefer [`validate_new_remote_name`] to also forbid case-insensitive `"local"` variants.
pub fn validate_remote_name(name: &str) -> Result<(), String> {
    if name.is_empty() || name.len() > 32 {
        return Err(format!("remote name {name:?} must be 1-32 characters"));
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(format!(
            "remote name {name:?} may only contain letters, digits, '-' and '_'"
        ));
    }
    if name == LOCAL_HOST {
        return Err(format!("{LOCAL_HOST:?} is reserved for this machine"));
    }
    Ok(())
}

/// Checks a newly added or adopted `[[remote]]` name, rejecting case-insensitive `"local"` too.
pub fn validate_new_remote_name(name: &str) -> Result<(), String> {
    validate_remote_name(name)?;
    if name.eq_ignore_ascii_case(LOCAL_HOST) {
        return Err(format!("{LOCAL_HOST:?} is reserved for this machine"));
    }
    Ok(())
}

/// Canonical NFC key for comparing session-link aliases consistently with Swift `String`
/// canonical equivalence (so e.g. composed vs decomposed `"Café Mac"` or `"Kit"` vs `"Kit"`
/// collide at config load time rather than silently dropping on macOS).
pub(crate) fn normalize_session_link_alias_key(alias: &str) -> String {
    icu_normalizer::ComposingNormalizer::new_nfc()
        .normalize(alias)
        .into_owned()
}

/// Checks an explicit session-link alias on `[[remote]].aliases`. Allows interior ASCII spaces
/// (such as `"Work Mac"`) matching iOS `SessionDeepLink.isValidHost` while rejecting `"local"`,
/// leading/trailing spaces, non-space whitespace, control/format/separator scalars, and `/`, `\`, `:`.
pub fn validate_session_link_alias(alias: &str) -> Result<(), String> {
    let len = alias.chars().count();
    if len == 0 || len > 253 {
        return Err(format!(
            "session-link alias {alias:?} must be 1-253 characters"
        ));
    }
    if normalize_session_link_alias_key(alias) == LOCAL_HOST {
        return Err(format!("{LOCAL_HOST:?} is reserved for this machine"));
    }
    if alias.starts_with(' ') || alias.ends_with(' ') {
        return Err(format!(
            "session-link alias {alias:?} must not have leading or trailing spaces"
        ));
    }
    for ch in alias.chars() {
        if matches!(ch, '\0' | '/' | '\\' | ':') {
            return Err(format!(
                "session-link alias {alias:?} contains disallowed character {ch:?}"
            ));
        }
        if ch == ' ' {
            continue;
        }
        if ch.is_whitespace() || is_unsafe_unicode_scalar(ch) {
            return Err(format!(
                "session-link alias {alias:?} contains disallowed whitespace or format character"
            ));
        }
    }
    Ok(())
}

/// Checks a `[[remote]]` icon (a preset name or an SF Symbol name; empty resets to default).
pub fn validate_remote_icon(icon: &str) -> Result<(), String> {
    let icon = icon.trim();
    if icon.len() > 64 {
        return Err(format!(
            "remote icon {icon:?} must be at most 64 characters"
        ));
    }
    if icon.chars().any(char::is_control) {
        return Err(format!(
            "remote icon {icon:?} must not contain control characters"
        ));
    }
    Ok(())
}

fn is_unsafe_unicode_scalar(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{00AD}'
                | '\u{0600}'..='\u{0605}'
                | '\u{061C}'
                | '\u{06DD}'
                | '\u{070F}'
                | '\u{0890}'..='\u{0891}'
                | '\u{08E2}'
                | '\u{180E}'
                | '\u{200B}'..='\u{200F}'
                | '\u{2028}'..='\u{202E}'
                | '\u{2060}'..='\u{2064}'
                | '\u{2066}'..='\u{206F}'
                | '\u{FEFF}'
                | '\u{FFF9}'..='\u{FFFB}'
                | '\u{110BD}'
                | '\u{110CD}'
                | '\u{13430}'..='\u{1343F}'
                | '\u{1BCA0}'..='\u{1BCA3}'
                | '\u{1D173}'..='\u{1D17A}'
                | '\u{E0001}'
                | '\u{E0020}'..='\u{E007F}'
        )
}

/// Validates an SSH username override (`user` on `[[remote]]`).
pub fn validate_remote_user(user: &str) -> Result<(), String> {
    if user.is_empty() {
        return Err("user must not be empty".to_owned());
    }
    if user.starts_with('-') {
        return Err(format!("user {user:?} must not start with '-'"));
    }
    if user.chars().any(|c| {
        c.is_whitespace()
            || is_unsafe_unicode_scalar(c)
            || matches!(c, '@' | ':' | '/' | '\'' | '\\' | '"' | '%' | '$')
    }) {
        return Err(format!("user {user:?} contains disallowed characters"));
    }
    Ok(())
}

/// Validates a configured `identity_file` path string purely (`wasm32`-safe).
pub fn validate_identity_file_str(path: &str) -> Result<(), String> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return Err("identity_file must not be empty".to_owned());
    }
    if path.chars().any(is_unsafe_unicode_scalar) {
        return Err("identity_file must not contain control or format characters".to_owned());
    }
    Ok(())
}

/// Validates a `SHA256:<base64>` host key fingerprint (accepting standard unpadded or padded
/// base64 without whitespace that decodes to exactly 32 bytes).
pub fn validate_host_key_fingerprint(raw: &str) -> Result<(), String> {
    if raw.chars().any(is_unsafe_unicode_scalar) {
        return Err("host_keys entry must not contain control or format characters".to_owned());
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("host_keys entry must not be empty".to_owned());
    }
    let Some(b64) = trimmed.strip_prefix("SHA256:") else {
        return Err(format!(
            "host key fingerprint {trimmed:?} must start with \"SHA256:\""
        ));
    };
    if b64.is_empty() || b64.chars().any(char::is_whitespace) {
        return Err(format!(
            "host key fingerprint {trimmed:?} must be SHA256:<base64> without whitespace"
        ));
    }
    let decoded = decode_base64_standard(b64).ok_or_else(|| {
        format!("host key fingerprint {trimmed:?} is not valid standard base64")
    })?;
    if decoded.len() != 32 {
        return Err(format!(
            "host key fingerprint {trimmed:?} decoded to {} bytes (expected 32)",
            decoded.len()
        ));
    }
    Ok(())
}

fn decode_base64_standard(input: &str) -> Option<Vec<u8>> {
    let bytes = input.as_bytes();
    if bytes.is_empty() {
        return None;
    }
    let (data, pad_len) = if let Some(stripped) = bytes.strip_suffix(b"==") {
        if !bytes.len().is_multiple_of(4) {
            return None;
        }
        (stripped, 2usize)
    } else if let Some(stripped) = bytes.strip_suffix(b"=") {
        if !bytes.len().is_multiple_of(4) {
            return None;
        }
        (stripped, 1usize)
    } else {
        (bytes, 0usize)
    };
    if data.len() % 4 == 1 {
        return None;
    }
    if pad_len > 0 && !(data.len() + pad_len).is_multiple_of(4) {
        return None;
    }
    let val = |b: u8| -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    };
    let mut out = Vec::with_capacity((data.len() * 3) / 4);
    let mut i = 0;
    while i + 4 <= data.len() {
        let a = val(data[i])?;
        let b = val(data[i + 1])?;
        let c = val(data[i + 2])?;
        let d = val(data[i + 3])?;
        out.push((a << 2) | (b >> 4));
        out.push((b << 4) | (c >> 2));
        out.push((c << 6) | d);
        i += 4;
    }
    match data.len() - i {
        0 => {}
        2 => {
            let a = val(data[i])?;
            let b = val(data[i + 1])?;
            if (b & 0x0f) != 0 {
                return None;
            }
            out.push((a << 2) | (b >> 4));
        }
        3 => {
            let a = val(data[i])?;
            let b = val(data[i + 1])?;
            let c = val(data[i + 2])?;
            if (c & 0x03) != 0 {
                return None;
            }
            out.push((a << 2) | (b >> 4));
            out.push((b << 4) | (c >> 2));
        }
        _ => return None,
    }
    Some(out)
}

/// Validates a `mosh_server` path or executable name (`[A-Za-z0-9._/~-]`, no leading `-` or
/// `..` components).
pub fn validate_mosh_server(server: &str) -> Result<(), String> {
    if server.chars().any(is_unsafe_unicode_scalar) {
        return Err("mosh_server must not contain control or format characters".to_owned());
    }
    let trimmed = server.trim();
    if trimmed.is_empty() {
        return Err("mosh_server must not be empty".to_owned());
    }
    if trimmed.starts_with('-') {
        return Err(format!(
            "mosh_server {trimmed:?} must not start with '-'"
        ));
    }
    if !trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '/' | '~' | '-'))
    {
        return Err(format!(
            "mosh_server {trimmed:?} may only contain ASCII letters, digits, and . _ / ~ -"
        ));
    }
    if trimmed.split('/').any(|seg| seg == "..") {
        return Err(format!(
            "mosh_server {trimmed:?} must not contain '..' path components"
        ));
    }
    Ok(())
}

/// Validates a `mosh_ports` specification (`PORT` or `START:END`, `1..=65535`, `start <= end`).
pub fn validate_mosh_ports(ports: &str) -> Result<(), String> {
    let trimmed = ports.trim();
    if trimmed.is_empty() {
        return Err("mosh_ports must not be empty".to_owned());
    }
    let parse_port = |s: &str| -> Result<u16, String> {
        if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
            return Err(format!("invalid mosh_ports value {trimmed:?}"));
        }
        let p = s
            .parse::<u16>()
            .map_err(|_| format!("invalid mosh_ports value {trimmed:?}"))?;
        if p == 0 {
            return Err(format!("mosh_ports {trimmed:?}: port must be 1..=65535"));
        }
        Ok(p)
    };
    if let Some((start_s, end_s)) = trimmed.split_once(':') {
        if end_s.contains(':') {
            return Err(format!(
                "invalid mosh_ports range {trimmed:?} (expected PORT or START:END)"
            ));
        }
        let start = parse_port(start_s)?;
        let end = parse_port(end_s)?;
        if start > end {
            return Err(format!(
                "invalid mosh_ports range {trimmed:?} (start {start} > end {end})"
            ));
        }
    } else {
        let _ = parse_port(trimmed)?;
    }
    Ok(())
}

/// Returns `text` (a config file) with a `[[remote]]` entry for `remote` added, keeping
/// comments and formatting. Fails when the name is taken or the result is invalid.
pub fn with_remote_added(text: &str, remote: &RemoteConfig) -> Result<String, String> {
    remote.validate()?;
    let mut doc: toml_edit::DocumentMut = text.parse().map_err(|e: toml_edit::TomlError| {
        crate::edit::format_toml_error(text, e.message(), e.span())
    })?;
    let item = doc
        .entry("remote")
        .or_insert_with(|| toml_edit::Item::ArrayOfTables(Default::default()));
    let tables = item
        .as_array_of_tables_mut()
        .ok_or("`remote` is not an array of tables ([[remote]])")?;
    if tables
        .iter()
        .any(|t| t.get("name").and_then(|v| v.as_str()) == Some(remote.name.as_str()))
    {
        return Err(format!("a remote named {:?} exists already", remote.name));
    }
    let mut t = toml_edit::Table::new();
    t["name"] = toml_edit::value(remote.name.as_str());
    if let Some(host) = remote.ssh_target() {
        t["host"] = toml_edit::value(host);
    }
    if let Some(sock) = &remote.socket {
        t["socket"] = toml_edit::value(sock.as_str());
    }
    if let Some(tailnet) = &remote.tailnet {
        t["tailnet"] = toml_edit::value(tailnet.as_str());
    }
    if let Some(iroh) = &remote.iroh {
        let mut inline = toml_edit::InlineTable::new();
        inline.insert("endpoint_id", iroh.endpoint_id.as_str().into());
        if let Some(relay_url) = &iroh.relay_url {
            inline.insert("relay_url", relay_url.as_str().into());
        }
        t["iroh"] = toml_edit::Item::Value(toml_edit::Value::InlineTable(inline));
    }
    if !remote.enabled {
        t["enabled"] = toml_edit::value(false);
    }
    if remote.clipboard_read != ClipboardRead::Ask {
        t["clipboard_read"] = toml_edit::value(match remote.clipboard_read {
            ClipboardRead::Always => "always",
            ClipboardRead::Never => "never",
            ClipboardRead::Ask => "ask",
        });
    }
    if !remote.forward_links || remote.mode == RemoteMode::Direct {
        t["forward_links"] = toml_edit::value(false);
    }
    if let Some(id) = &remote.daemon_id {
        t["daemon_id"] = toml_edit::value(id.as_str());
    }
    if let Some(icon) = remote
        .icon
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        validate_remote_icon(icon)?;
        t["icon"] = toml_edit::value(icon);
    }
    if let Some(wg) = remote
        .wireguard
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        crate::wireguard::validate_wireguard_name(wg)?;
        t["wireguard"] = toml_edit::value(wg);
    }
    if remote.mode == RemoteMode::Direct {
        t["mode"] = toml_edit::value("direct");
    }
    if let Some(transport) = remote.transport {
        t["transport"] = toml_edit::value(match transport {
            DirectTransport::Mosh => "mosh",
            DirectTransport::MoshOnly => "mosh_only",
            DirectTransport::Ssh => "ssh",
        });
    }
    if let Some(user) = remote
        .user
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        validate_remote_user(user)?;
        t["user"] = toml_edit::value(user);
    }
    if let Some(identity_file) = remote
        .identity_file
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        validate_identity_file_str(identity_file)?;
        t["identity_file"] = toml_edit::value(identity_file);
    }
    if !remote.host_keys.is_empty() {
        let mut arr = toml_edit::Array::new();
        for key in &remote.host_keys {
            let trimmed = key.trim();
            validate_host_key_fingerprint(trimmed)?;
            arr.push(trimmed);
        }
        t["host_keys"] = toml_edit::Item::Value(toml_edit::Value::Array(arr));
    }
    if let Some(mosh_server) = remote
        .mosh_server
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        validate_mosh_server(mosh_server)?;
        t["mosh_server"] = toml_edit::value(mosh_server);
    }
    if let Some(mosh_ports) = remote
        .mosh_ports
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        validate_mosh_ports(mosh_ports)?;
        t["mosh_ports"] = toml_edit::value(mosh_ports);
    }
    if !remote.aliases.is_empty() {
        let mut arr = toml_edit::Array::new();
        for alias in &remote.aliases {
            validate_session_link_alias(alias)?;
            arr.push(alias.as_str());
        }
        t["aliases"] = toml_edit::Item::Value(toml_edit::Value::Array(arr));
    }
    tables.push(t);
    let out = doc.to_string();
    check_edit(text, &out)?;
    Ok(out)
}

/// Returns `text` without the `[[remote]]` entry named `name`.
pub fn with_remote_removed(text: &str, name: &str) -> Result<String, String> {
    let mut doc: toml_edit::DocumentMut = text.parse().map_err(|e: toml_edit::TomlError| {
        crate::edit::format_toml_error(text, e.message(), e.span())
    })?;
    let tables = doc
        .get_mut("remote")
        .and_then(toml_edit::Item::as_array_of_tables_mut)
        .ok_or_else(|| format!("no remote named {name:?}"))?;
    let before = tables.len();
    tables.retain(|t| t.get("name").and_then(|v| v.as_str()) != Some(name));
    if tables.len() == before {
        return Err(format!("no remote named {name:?}"));
    }
    if tables.is_empty() {
        doc.remove("remote");
    }
    let out = doc.to_string();
    check_edit(text, &out)?;
    Ok(out)
}

/// Returns `text` with `key` of the `[[remote]]` named `name` set to `value` (a TOML literal).
pub fn with_remote_setting(
    text: &str,
    name: &str,
    key: &str,
    value: &str,
) -> Result<String, String> {
    let value: toml_edit::Value = value.parse().map_err(|e| format!("{value:?}: {e}"))?;
    let mut doc: toml_edit::DocumentMut = text.parse().map_err(|e: toml_edit::TomlError| {
        crate::edit::format_toml_error(text, e.message(), e.span())
    })?;
    let table = doc
        .get_mut("remote")
        .and_then(toml_edit::Item::as_array_of_tables_mut)
        .and_then(|ts| {
            ts.iter_mut()
                .find(|t| t.get("name").and_then(|v| v.as_str()) == Some(name))
        })
        .ok_or_else(|| format!("no remote named {name:?}"))?;
    // Another destination: the daemon recorded when it was added may not be the one there, so
    // it is forgotten; the next connection says which daemon is (see `saved_daemon_id`).
    let destination_changed = match key {
        "host" | "tailnet" | "socket" | "wireguard" | "mode" => {
            let old = table
                .get(key)
                .and_then(toml_edit::Item::as_str)
                .unwrap_or("");
            old.trim() != value.as_str().unwrap_or("").trim()
        }
        "iroh" => !iroh_setting_matches(table.get("iroh"), &value),
        _ => false,
    };
    if destination_changed {
        table.remove("daemon_id");
    }
    if matches!(
        key,
        "icon"
            | "wireguard"
            | "iroh"
            | "transport"
            | "user"
            | "identity_file"
            | "mosh_server"
            | "mosh_ports"
    ) && value.as_str().is_some_and(|s| s.trim().is_empty())
    {
        table.remove(key);
    } else if key == "host_keys" && value.as_array().is_some_and(|a| a.is_empty()) {
        table.remove("host_keys");
    } else {
        table[key] = toml_edit::Item::Value(value);
    }
    let out = doc.to_string();
    check_edit(text, &out)?;
    Ok(out)
}

fn iroh_setting_matches(old: Option<&toml_edit::Item>, new: &toml_edit::Value) -> bool {
    if old.is_none() && new.as_str().is_some_and(|s| s.trim().is_empty()) {
        return true;
    }
    fn field<'a>(tbl: &'a dyn toml_edit::TableLike, key: &str) -> Option<&'a str> {
        tbl.get(key)
            .and_then(toml_edit::Item::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }
    let (Some(old_tbl), Some(new_tbl)) = (
        old.and_then(toml_edit::Item::as_table_like),
        new.as_inline_table(),
    ) else {
        return false;
    };
    old_tbl.len() == new_tbl.len()
        && field(old_tbl, "endpoint_id") == field(new_tbl, "endpoint_id")
        && field(old_tbl, "relay_url") == field(new_tbl, "relay_url")
}

/// Rewrites the `[[remote]]` hosts with `edit` (see [`with_remote_added`]). They are in
/// config.toml, unless config.toml can't be written (a Home Manager link into the Nix store),
/// the settings overlay already sets `remote`, or the settings overlay defines `[wireguard.*]`
/// profiles (so a host referencing an overlay WireGuard tunnel never breaks standalone
/// `config.toml` validation): then the edit goes to the overlay, which starts from
/// config.toml's hosts. Returns the file edited.
pub fn edit_remotes(edit: impl FnOnce(&str) -> Result<String, String>) -> Result<PathBuf, String> {
    let config = config_path();
    if !config_read_only(&config)
        && !overlay_holds(&config, "remote")
        && !overlay_holds(&config, "wireguard")
    {
        edit_config(edit)?;
        return Ok(config);
    }
    overlay::edit_remotes(&config, edit)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Config;
    use crate::edit::with_setting;

    #[test]
    fn remotes_parse_and_validate() {
        let cfg = Config::parse(
            r#"
[[remote]]
name = "devbox"
host = "nkl@devbox"

[[remote]]
name = "mini"
host = "ssh://me@mini.local:2222"
socket = "/tmp/x.sock"
enabled = false
clipboard_read = "always"
"#,
        )
        .unwrap();
        assert_eq!(cfg.remote.len(), 2);
        let d = cfg.remote("devbox").unwrap();
        assert!(d.enabled && d.socket.is_none() && d.clipboard_read == ClipboardRead::Ask);
        let m = cfg.remote("mini").unwrap();
        assert!(!m.enabled && m.clipboard_read == ClipboardRead::Always);
        for bad in [
            "[[remote]]\nname = \"local\"\nhost = \"x\"",
            "[[remote]]\nname = \"a/b\"\nhost = \"x\"",
            "[[remote]]\nname = \"a\"\nhost = \"-oProxyCommand=x\"",
            "[[remote]]\nname = \"a\"\nhost = \"x\"\n[[remote]]\nname = \"a\"\nhost = \"y\"",
        ] {
            assert!(Config::parse(bad).is_err(), "{bad}");
        }
        // An unknown key is ignored when loading, refused when Thurm writes the file.
        let typo = "[[remote]]\nname = \"a\"\nhost = \"x\"\nport = 1";
        assert_eq!(Config::parse_with_warnings(typo).unwrap().1.len(), 1);
        assert!(Config::parse_strict(typo).is_err());
        // Edits keep unknown keys the file already had, and refuse new ones.
        let newer = "[window]\nfuture_setting = true\n";
        let out = with_setting(newer, "font.size", "15.0").unwrap();
        assert!(out.contains("future_setting"));
        assert!(with_remote_setting(typo, "a", "enabled", "false").is_ok());
        assert!(with_setting(newer, "window.nope", "1").is_err());
    }

    #[test]
    fn remotes_added_and_removed_keeping_comments() {
        let text = "# my config\n[font]\nsize = 14.0 # big\n";
        let r = RemoteConfig {
            name: "devbox".into(),
            host: "devbox".into(),
            ..Default::default()
        };
        let added = with_remote_added(text, &r).unwrap();
        assert!(added.starts_with("# my config") && added.contains("# big"));
        assert_eq!(Config::parse(&added).unwrap().remote, vec![r.clone()]);
        assert!(with_remote_added(&added, &r).is_err(), "names are unique");
        let always = with_remote_setting(&added, "devbox", "clipboard_read", "\"always\"").unwrap();
        assert_eq!(
            Config::parse(&always).unwrap().remote[0].clipboard_read,
            ClipboardRead::Always
        );
        assert!(with_remote_setting(&added, "devbox", "clipboard_read", "\"maybe\"").is_err());
        let with_icon = with_remote_setting(&always, "devbox", "icon", "\"mac-studio\"").unwrap();
        assert_eq!(
            Config::parse(&with_icon).unwrap().remote[0].icon.as_deref(),
            Some("mac-studio")
        );
        let cleared = with_remote_setting(&with_icon, "devbox", "icon", "\"\"").unwrap();
        assert_eq!(Config::parse(&cleared).unwrap().remote[0].icon, None);
        assert!(!cleared.contains("icon"), "{cleared}");
        let removed = with_remote_removed(&cleared, "devbox").unwrap();
        assert!(Config::parse(&removed).unwrap().remote.is_empty());
        assert!(!removed.contains("[[remote]]"));
        assert!(with_remote_removed(&removed, "devbox").is_err());
    }

    #[test]
    fn tailnet_remotes_round_trip() {
        let r = RemoteConfig {
            name: "bastion".into(),
            host: "bastion".into(),
            tailnet: Some("wss://bastion.tail1234.ts.net/v1/connect".into()),
            icon: Some("mac-mini".into()),
            ..Default::default()
        };
        let added = with_remote_added("", &r).unwrap();
        assert!(added.contains("tailnet = \"wss://bastion.tail1234.ts.net/v1/connect\""));
        assert!(added.contains("icon = \"mac-mini\""));
        let (cfg, warnings) = Config::parse_with_warnings(&added).unwrap();
        assert_eq!(cfg.remote, vec![r]);
        assert!(warnings.is_empty(), "{warnings:?}");
        // Without it, an entry is the ssh remote it always was.
        let ssh = Config::parse("[[remote]]\nname = \"a\"\nhost = \"a\"\n").unwrap();
        assert_eq!(ssh.remote[0].tailnet, None);
        assert_eq!(ssh.remote[0].icon, None);
    }

    #[test]
    fn a_tailnet_only_remote_round_trips_without_a_host() {
        let r = RemoteConfig {
            name: "bastion".into(),
            host: String::new(),
            tailnet: Some("wss://bastion.tail2177a1.ts.net/v1/connect".into()),
            daemon_id: Some("0123abcd".into()),
            ..Default::default()
        };
        let added = with_remote_added("", &r).unwrap();
        assert!(!added.contains("host"), "{added}");
        assert!(added.contains("daemon_id = \"0123abcd\""), "{added}");
        let (cfg, warnings) = Config::parse_with_warnings(&added).unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(cfg.remote, vec![r.clone()]);
        assert_eq!(cfg.remote[0].ssh_target(), None);
        // An empty or blank host written by hand is no ssh target either.
        let blank = "[[remote]]\nname = \"b\"\nhost = \" \"\ntailnet = \"bastion\"\n";
        assert_eq!(Config::parse(blank).unwrap().remote[0].ssh_target(), None);
        // Given one later, it is an ssh host reached over the tailnet.
        let with_ssh = with_remote_setting(&added, "bastion", "host", "\"me@bastion\"").unwrap();
        let cfg = Config::parse(&with_ssh).unwrap();
        assert_eq!(cfg.remote[0].ssh_target(), Some("me@bastion"));
        assert_eq!(cfg.remote[0].tailnet, r.tailnet);
        // A new destination forgets the daemon recorded at the old one; the next connection
        // says which it is. Another setting, or the same destination again, keeps it.
        assert_eq!(cfg.remote[0].daemon_id, None);
        for (key, value) in [
            ("enabled", "false"),
            ("clipboard_read", "\"always\""),
            ("icon", "\"mac-studio\""),
            ("tailnet", "\"wss://bastion.tail2177a1.ts.net/v1/connect\""),
            ("host", "\"\""),
        ] {
            let kept = with_remote_setting(&added, "bastion", key, value).unwrap();
            let id = Config::parse(&kept).unwrap().remote[0].daemon_id.clone();
            assert_eq!(id.as_deref(), Some("0123abcd"), "{key}");
        }
        for (key, value) in [
            ("tailnet", "\"wss://other.tail2177a1.ts.net/v1/connect\""),
            ("socket", "\"/run/t.sock\""),
        ] {
            let moved = with_remote_setting(&added, "bastion", key, value).unwrap();
            assert_eq!(
                Config::parse(&moved).unwrap().remote[0].daemon_id,
                None,
                "{key}"
            );
        }
        // Neither an ssh target nor a tailnet address: nothing to reach it with.
        let e = Config::parse("[[remote]]\nname = \"c\"\n").unwrap_err();
        assert!(e.to_string().contains("needs a host"), "{e}");
        // Entries written before tailnet-only hosts and daemon identifiers read as they did.
        let old = "[[remote]]\nname = \"d\"\nhost = \"me@d\"\nsocket = \"/run/t.sock\"\n";
        let (cfg, warnings) = Config::parse_with_warnings(old).unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        let d = &cfg.remote[0];
        assert_eq!(d.ssh_target(), Some("me@d"));
        assert_eq!((d.tailnet.as_deref(), d.daemon_id.as_deref()), (None, None));
    }

    #[test]
    fn tailnet_addresses_parsed() {
        let url = |u: &str, tls: bool, host: &str, port: u16| TailnetTarget::Url {
            url: u.into(),
            tls,
            host: host.into(),
            port,
        };
        for (input, want) in [
            (
                "wss://bastion.tail1234.ts.net/v1/connect",
                url(
                    "wss://bastion.tail1234.ts.net/v1/connect",
                    true,
                    "bastion.tail1234.ts.net",
                    443,
                ),
            ),
            (
                "wss://bastion.tail1234.ts.net",
                url(
                    "wss://bastion.tail1234.ts.net/v1/connect",
                    true,
                    "bastion.tail1234.ts.net",
                    443,
                ),
            ),
            (
                "wss://bastion.tail1234.ts.net:8443/v1/connect",
                url(
                    "wss://bastion.tail1234.ts.net:8443/v1/connect",
                    true,
                    "bastion.tail1234.ts.net",
                    8443,
                ),
            ),
            (
                "ws://100.64.0.1:7297/v1/connect",
                url("ws://100.64.0.1:7297/v1/connect", false, "100.64.0.1", 7297),
            ),
            (
                "ws://[fd7a:115c:a1e0::1]:7297",
                url(
                    "ws://[fd7a:115c:a1e0::1]:7297/v1/connect",
                    false,
                    "fd7a:115c:a1e0::1",
                    7297,
                ),
            ),
            ("bastion", TailnetTarget::Name("bastion".into())),
            (
                "bastion.tail1234.ts.net.",
                TailnetTarget::Name("bastion.tail1234.ts.net".into()),
            ),
        ] {
            assert_eq!(parse_remote_tailnet(input), Ok(want), "{input}");
        }
        for bad in [
            "",
            "https://bastion.ts.net",
            "ws://100.64.0.1/v1/connect",
            "wss://bastion.ts.net/other",
            "wss://:443",
            "wss://bastion.ts.net:0",
            "wss://[bastion]oops/v1/connect",
            "ws://[fd7a:115c:a1e0::1]x:7297",
            "wss://me@bastion.ts.net",
            "bad name",
            "-bastion",
            "bastion/x",
        ] {
            assert!(parse_remote_tailnet(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn direct_mode_schema_validation_and_roundtrip() {
        let valid_fp = "SHA256:47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU";
        let valid_fp_padded = "SHA256:47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU=";

        // Minimal direct host omits forward_links (defaults to true in struct, inactive effectively).
        let minimal = Config::parse(
            r#"
[[remote]]
name = "bastion"
host = "deploy@bastion.example.com"
mode = "direct"
"#,
        )
        .unwrap();
        let d = minimal.remote("bastion").unwrap();
        assert_eq!(d.mode, RemoteMode::Direct);
        assert!(d.forward_links);
        assert!(!d.effective_forward_links());
        assert_eq!(d.effective_transport(), DirectTransport::Mosh);

        // Thurmd host keeps effective_forward_links() == forward_links.
        let thurmd = Config::parse("[[remote]]\nname = \"a\"\nhost = \"a\"\n").unwrap();
        assert!(thurmd.remote("a").unwrap().effective_forward_links());

        // Padded and unpadded 32-byte SHA256 fingerprints are accepted.
        assert!(validate_host_key_fingerprint(valid_fp).is_ok());
        assert!(validate_host_key_fingerprint(valid_fp_padded).is_ok());
        for bad_fp in [
            "",
            "MD5:47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU",
            "SHA256:not-base64!",
            "SHA256:47DE Qpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU",
            "SHA256:AAAA",
            "SHA256:47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU==",
        ] {
            assert!(validate_host_key_fingerprint(bad_fp).is_err(), "{bad_fp}");
        }

        // Thurmd rejects direct-only options.
        for bad_thurmd in [
            "[[remote]]\nname = \"a\"\nhost = \"a\"\ntransport = \"ssh\"\n",
            "[[remote]]\nname = \"a\"\nhost = \"a\"\nuser = \"me\"\n",
            "[[remote]]\nname = \"a\"\nhost = \"a\"\nidentity_file = \"~/.ssh/id_ed25519\"\n",
            &format!("[[remote]]\nname = \"a\"\nhost = \"a\"\nhost_keys = [\"{valid_fp}\"]\n"),
            "[[remote]]\nname = \"a\"\nhost = \"a\"\nmosh_server = \"/usr/bin/mosh-server\"\n",
            "[[remote]]\nname = \"a\"\nhost = \"a\"\nmosh_ports = \"60000:60010\"\n",
        ] {
            assert!(Config::parse(bad_thurmd).is_err(), "{bad_thurmd}");
        }

        // Direct rejects socket, tailnet, ssh+mosh_*, bad user/mosh_server/mosh_ports.
        let wg_hdr = "[wireguard.home]\nendpoint = \"1.2.3.4:51820\"\n\
                      server_public_key = \"AgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgI=\"\n\
                      private_key = \"AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE=\"\n\
                      address = \"10.0.0.2/24\"\n";
        for bad_direct in [
            "[[remote]]\nname = \"a\"\nhost = \"\"\nmode = \"direct\"\n",
            "[[remote]]\nname = \"a\"\nhost = \"ws://100.64.0.1:7297\"\nmode = \"direct\"\n",
            "[[remote]]\nname = \"a\"\nhost = \"wss://box.ts.net\"\nmode = \"direct\"\n",
            "[[remote]]\nname = \"a\"\nhost = \"a\"\nmode = \"direct\"\nsocket = \"/tmp/t.sock\"\n",
            "[[remote]]\nname = \"a\"\nhost = \"a\"\nmode = \"direct\"\ntailnet = \"wss://a.ts.net\"\n",
            "[[remote]]\nname = \"a\"\nhost = \"a\"\nmode = \"direct\"\ntransport = \"ssh\"\nmosh_server = \"mosh-server\"\n",
            "[[remote]]\nname = \"a\"\nhost = \"a\"\nmode = \"direct\"\ntransport = \"ssh\"\nmosh_ports = \"60000\"\n",
            "[[remote]]\nname = \"a\"\nhost = \"a\"\nmode = \"direct\"\nuser = \"-bad\"\n",
            "[[remote]]\nname = \"a\"\nhost = \"a\"\nmode = \"direct\"\nuser = \"a@b\"\n",
            "[[remote]]\nname = \"a\"\nhost = \"a\"\nmode = \"direct\"\nmosh_server = \"/usr/../bin/mosh\"\n",
            "[[remote]]\nname = \"a\"\nhost = \"a\"\nmode = \"direct\"\nmosh_server = \"mosh;rm -rf /\"\n",
            "[[remote]]\nname = \"a\"\nhost = \"a\"\nmode = \"direct\"\nmosh_ports = \"0\"\n",
            "[[remote]]\nname = \"a\"\nhost = \"a\"\nmode = \"direct\"\nmosh_ports = \"61000:60000\"\n",
            "[[remote]]\nname = \"a\"\nhost = \"a\"\nmode = \"direct\"\nidentity_file = \"\"\n",
        ] {
            assert!(Config::parse(bad_direct).is_err(), "{bad_direct}");
        }
        let wg_mosh_only = format!(
            "{wg_hdr}[[remote]]\nname = \"a\"\nhost = \"10.0.0.5\"\nmode = \"direct\"\ntransport = \"mosh_only\"\nwireguard = \"home\"\n"
        );
        let wg_mosh_only_cfg = Config::parse(&wg_mosh_only).expect("mosh_only + wireguard parses");
        assert_eq!(
            wg_mosh_only_cfg.remote[0].transport,
            Some(DirectTransport::MoshOnly)
        );
        assert_eq!(
            wg_mosh_only_cfg.remote[0].wireguard.as_deref(),
            Some("home")
        );

        // with_remote_added & with_remote_setting round-trip.
        let r = RemoteConfig {
            name: "edge".into(),
            host: "ssh://edge.example.com:2222".into(),
            mode: RemoteMode::Direct,
            transport: Some(DirectTransport::Mosh),
            user: Some("ops".into()),
            identity_file: Some("~/.ssh/id_ed25519".into()),
            host_keys: vec![valid_fp.into()],
            mosh_server: Some("/opt/homebrew/bin/mosh-server".into()),
            mosh_ports: Some("60000:60050".into()),
            forward_links: false,
            ..Default::default()
        };
        let added = with_remote_added("", &r).unwrap();
        assert!(added.contains("mode = \"direct\""), "{added}");
        assert!(added.contains("forward_links = false"), "{added}");
        assert_eq!(Config::parse_strict(&added).unwrap().remote, vec![r]);

        let updated = with_remote_setting(&added, "edge", "transport", "\"ssh\"").unwrap_err();
        assert!(updated.contains("mosh_server"), "{updated}");
        let cleared_srv = with_remote_setting(&added, "edge", "mosh_server", "\"\"").unwrap();
        let cleared_ports =
            with_remote_setting(&cleared_srv, "edge", "mosh_ports", "\"\"").unwrap();
        let switched_ssh =
            with_remote_setting(&cleared_ports, "edge", "transport", "\"ssh\"").unwrap();
        let parsed = Config::parse_strict(&switched_ssh).unwrap();
        assert_eq!(parsed.remote[0].transport, Some(DirectTransport::Ssh));
        assert_eq!(parsed.remote[0].mosh_server, None);
        assert_eq!(parsed.remote[0].mosh_ports, None);

        // No deny_unknown_fields on RemoteConfig: unknown key yields warning in parse_with_warnings.
        let warn_cfg = "[[remote]]\nname = \"edge\"\nhost = \"edge\"\nmode = \"direct\"\nfuture_field = 1\n";
        let (cfg, warnings) = Config::parse_with_warnings(warn_cfg).unwrap();
        assert_eq!(cfg.remote[0].mode, RemoteMode::Direct);
        assert_eq!(warnings.len(), 1);
    }

    #[test]
    fn direct_validation_rejects_leading_dash_mosh_server_and_bidi_user() {
        assert!(validate_mosh_server("-").is_err());
        assert!(validate_mosh_server("-foo").is_err());
        assert!(validate_remote_user("alice\u{202E}bob").is_err());
        assert!(validate_remote_user("alice\u{0600}bob").is_err());
        assert!(validate_remote_user("alice\u{200B}bob").is_err());
    }

    #[test]
    fn synced_record_conversion_and_peer_matching() {
        assert!(validate_remote_name("local").is_err());
        assert!(validate_remote_name("LOCAL").is_ok());
        assert!(validate_remote_name("Local").is_ok());
        assert!(validate_new_remote_name("local").is_err());
        assert!(validate_new_remote_name("LOCAL").is_err());
        assert!(validate_new_remote_name("Local").is_err());

        // Existing config with legacy `name = "Local"` must still load cleanly.
        let legacy_cfg: crate::Config = toml::from_str(
            r#"
[[remote]]
name = "Local"
host = "me@localbox.example"
"#,
        )
        .unwrap();
        legacy_cfg.remote[0].validate().unwrap();

        assert_eq!(RemoteConfig::suggest_name("My Mac Studio!"), "My-Mac-Studio");
        assert_eq!(RemoteConfig::suggest_name("Local"), "remote-host");

        let rec = thurm_proto::SyncedHostRecord {
            id: "d-1".into(),
            name: "studio".into(),
            ssh_host: Some("studio.tail1234.ts.net".into()),
            ssh_port: Some(2222),
            ssh_user: Some("alice".into()),
            ssh_target: None,
            ssh_socket: Some("/run/thurm.sock".into()),
            ssh_host_keys: vec!["SHA256:47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU".into()],
            tailnet_url: Some("wss://studio.tail1234.ts.net/v1/connect".into()),
            plain_urls: vec!["ws://100.64.0.9:7297/v1/connect".into()],
            daemon_id: Some("d-1".into()),
            icon: Some("mac-studio".into()),
            forward_links: true,
            enabled: true,
            rev: 1,
            updated_at_ms: 100,
            writer_id: "local".into(),
            deleted: false,
        };
        let remote = RemoteConfig::from_synced_record(&rec).unwrap();
        assert_eq!(remote.host, "ssh://alice@studio.tail1234.ts.net:2222");
        assert_eq!(
            remote.tailnet.as_deref(),
            Some("wss://studio.tail1234.ts.net/v1/connect")
        );
        assert_eq!(remote.socket.as_deref(), Some("/run/thurm.sock"));
        assert_eq!(remote.clipboard_read, ClipboardRead::Ask);
        assert_eq!(remote.wireguard, None);

        assert!(remote.matches_tailnet_peer(
            "studio.tail1234.ts.net",
            &["100.64.0.9".into()],
            Some("d-1")
        ));
        assert!(remote.matches_tailnet_peer(
            "studio.tail1234.ts.net",
            &["100.64.0.9".into()],
            None
        ));
        assert!(!remote.matches_tailnet_peer(
            "other.tail1234.ts.net",
            &["100.64.0.10".into()],
            Some("d-2")
        ));

        // Invalid remote name (spaces, or case-insensitive "local") is rejected by from_synced_record.
        let mut bad = rec.clone();
        bad.name = "My Studio".into();
        assert!(RemoteConfig::from_synced_record(&bad).is_err());
        bad.name = "Local".into();
        assert!(RemoteConfig::from_synced_record(&bad).is_err());
        bad.name = "LOCAL".into();
        assert!(RemoteConfig::from_synced_record(&bad).is_err());

        // Deleted tombstone cannot be adopted as an active remote.
        let mut deleted = rec;
        deleted.deleted = true;
        assert!(RemoteConfig::from_synced_record(&deleted).is_err());
    }

    #[test]
    fn with_remote_setting_clears_daemon_id_when_iroh_target_changes() {
        let id_a = "ae58ff8833241ac82d6ff7611046ed67b5072d142c588d0063e942d9a75502b6";
        let id_b = "1111111111111111111111111111111111111111111111111111111111111111";
        let initial = RemoteConfig {
            name: "studio".into(),
            daemon_id: Some("d-orig".into()),
            iroh: Some(IrohRemoteTarget {
                endpoint_id: id_a.into(),
                relay_url: Some("https://relay-a.example.com".into()),
            }),
            ..Default::default()
        };
        let toml_text = with_remote_added("", &initial).unwrap();
        assert!(toml_text.contains("daemon_id = \"d-orig\""), "{toml_text}");

        // Setting the exact same Iroh target preserves daemon_id.
        let same = with_remote_setting(
            &toml_text,
            "studio",
            "iroh",
            &format!("{{ endpoint_id = \"{id_a}\", relay_url = \"https://relay-a.example.com\" }}"),
        )
        .unwrap();
        assert_eq!(
            Config::parse(&same).unwrap().remote[0].daemon_id.as_deref(),
            Some("d-orig")
        );

        // Changing endpoint_id clears daemon_id.
        let changed_id = with_remote_setting(
            &toml_text,
            "studio",
            "iroh",
            &format!("{{ endpoint_id = \"{id_b}\", relay_url = \"https://relay-a.example.com\" }}"),
        )
        .unwrap();
        assert_eq!(Config::parse(&changed_id).unwrap().remote[0].daemon_id, None);

        // Changing relay_url also clears daemon_id.
        let changed_relay = with_remote_setting(
            &toml_text,
            "studio",
            "iroh",
            &format!("{{ endpoint_id = \"{id_a}\", relay_url = \"https://relay-b.example.com\" }}"),
        )
        .unwrap();
        assert_eq!(
            Config::parse(&changed_relay).unwrap().remote[0].daemon_id,
            None
        );

        // Adding an Iroh target to an existing SSH remote clears daemon_id too.
        let ssh_only = RemoteConfig {
            name: "box".into(),
            host: "me@box".into(),
            daemon_id: Some("d-ssh".into()),
            ..Default::default()
        };
        let ssh_toml = with_remote_added("", &ssh_only).unwrap();
        // Clearing an already-absent Iroh target on an SSH-only remote is a no-op and preserves daemon_id.
        let noop_clear = with_remote_setting(&ssh_toml, "box", "iroh", "\"\"").unwrap();
        assert_eq!(
            Config::parse(&noop_clear).unwrap().remote[0].daemon_id.as_deref(),
            Some("d-ssh")
        );

        let with_iroh = with_remote_setting(
            &ssh_toml,
            "box",
            "iroh",
            &format!("{{ endpoint_id = \"{id_a}\" }}"),
        )
        .unwrap();
        assert_eq!(Config::parse(&with_iroh).unwrap().remote[0].daemon_id, None);

        // Clearing a present Iroh target on an SSH+Iroh remote removes iroh and clears daemon_id.
        let ssh_and_iroh = RemoteConfig {
            name: "dual".into(),
            host: "me@dual".into(),
            daemon_id: Some("d-dual".into()),
            iroh: Some(IrohRemoteTarget {
                endpoint_id: id_a.into(),
                relay_url: None,
            }),
            ..Default::default()
        };
        let dual_toml = with_remote_added("", &ssh_and_iroh).unwrap();
        let cleared_iroh = with_remote_setting(&dual_toml, "dual", "iroh", "\"\"").unwrap();
        let parsed = &Config::parse(&cleared_iroh).unwrap().remote[0];
        assert!(parsed.iroh.is_none());
        assert_eq!(parsed.daemon_id, None);
    }

    #[test]
    fn remote_validate_rejects_iroh_combined_with_tailnet_or_wireguard() {
        let id_a = "ae58ff8833241ac82d6ff7611046ed67b5072d142c588d0063e942d9a75502b6";

        let tailnet_remote = RemoteConfig {
            name: "tsbox".into(),
            tailnet: Some("tsbox.tail1234.ts.net".into()),
            ..Default::default()
        };
        let ts_toml = with_remote_added("", &tailnet_remote).unwrap();
        let err = with_remote_setting(
            &ts_toml,
            "tsbox",
            "iroh",
            &format!("{{ endpoint_id = \"{id_a}\" }}"),
        )
        .unwrap_err();
        assert!(err.contains("cannot combine tailnet and iroh"), "{err}");

        let wg_toml = r#"
[wireguard.home]
endpoint = "203.0.113.1:51820"
private_key = "AgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgI="
server_public_key = "AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE="
client_ip = "10.99.0.2/32"

[[remote]]
name = "wgbox"
host = "me@10.99.0.1"
wireguard = "home"
"#;
        let err = with_remote_setting(
            wg_toml,
            "wgbox",
            "iroh",
            &format!("{{ endpoint_id = \"{id_a}\" }}"),
        )
        .unwrap_err();
        assert!(err.contains("cannot combine iroh and wireguard"), "{err}");
    }

    #[test]
    fn remote_aliases_round_trip_and_reject_conflicts() {
        let r = RemoteConfig {
            name: "Work-Mac".into(),
            host: "work.internal".into(),
            aliases: vec!["Work Mac".into()],
            ..Default::default()
        };
        let toml_text = with_remote_added("", &r).unwrap();
        let parsed = Config::parse_strict(&toml_text).unwrap();
        assert_eq!(parsed.remote[0].aliases, vec!["Work Mac"]);

        // Reject leading/trailing spaces, local, duplicates, and cross-remote conflicts.
        let bad_leading = "[[remote]]\nname = \"Work-Mac\"\nhost = \"h\"\naliases = [\" Work\"]\n";
        assert!(Config::parse(bad_leading).is_err());

        let bad_conflict = r#"
[[remote]]
name = "Work-Mac"
host = "a"
aliases = ["Shared Alias"]

[[remote]]
name = "Dev-Box"
host = "b"
aliases = ["Shared Alias"]
"#;
        assert!(Config::parse(bad_conflict).is_err());

        let bad_name_clash = r#"
[[remote]]
name = "Work-Mac"
host = "a"
aliases = ["Dev-Box"]

[[remote]]
name = "Dev-Box"
host = "b"
"#;
        assert!(Config::parse(bad_name_clash).is_err());

        // Unicode NFC canonical equivalence: composed vs decomposed "Café Mac" collide across
        // remotes, and Kelvin sign "Kit" collides with canonical ASCII remote name "Kit".
        let bad_unicode_dup = "[[remote]]\nname = \"A\"\nhost = \"a\"\naliases = [\"Caf\u{00E9} Mac\"]\n\n[[remote]]\nname = \"B\"\nhost = \"b\"\naliases = [\"Cafe\u{0301} Mac\"]\n";
        assert!(Config::parse(bad_unicode_dup).is_err());

        let bad_kelvin = "[[remote]]\nname = \"Kit\"\nhost = \"a\"\naliases = [\"\u{212A}it\"]\n";
        assert!(Config::parse(bad_kelvin).is_err());

        // Format scalar U+0600 is rejected consistently with Swift `.format`; unassigned U+2065 is not classified as format.
        assert!(validate_session_link_alias("Work\u{0600} Mac").is_err());
        assert!(validate_session_link_alias("Work\u{2065}Mac").is_ok());
    }
}
