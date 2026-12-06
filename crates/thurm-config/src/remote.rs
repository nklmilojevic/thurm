use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::edit::{check_edit, config_read_only, edit_config, overlay_holds};
use crate::overlay;
use crate::paths::config_path;

/// A host whose `thurmd` the app attaches to over the system `ssh`, or over the tailnet.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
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
    /// The daemon's identifier as it was when the host was added, to refuse adding the same
    /// daemon under a second name. Dropped when the host's `host`, `tailnet` or `socket` is
    /// changed ([`with_remote_setting`]).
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
}

impl RemoteConfig {
    /// Its ssh target, `None` for a host reached over the tailnet only.
    pub fn ssh_target(&self) -> Option<&str> {
        Some(self.host.trim()).filter(|h| !h.is_empty())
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

/// Returns `text` (a config file) with a `[[remote]]` entry for `remote` added, keeping
/// comments and formatting. Fails when the name is taken or the result is invalid.
pub fn with_remote_added(text: &str, remote: &RemoteConfig) -> Result<String, String> {
    validate_remote_name(&remote.name)?;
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
    if !remote.forward_links {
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
    let old = table
        .get(key)
        .and_then(toml_edit::Item::as_str)
        .unwrap_or("");
    if matches!(key, "host" | "tailnet" | "socket" | "wireguard")
        && old.trim() != value.as_str().unwrap_or("").trim()
    {
        table.remove("daemon_id");
    }
    if key == "icon" && value.as_str().is_some_and(|s| s.trim().is_empty()) {
        table.remove("icon");
    } else if key == "wireguard" && value.as_str().is_some_and(|s| s.trim().is_empty()) {
        table.remove("wireguard");
    } else {
        table[key] = toml_edit::Item::Value(value);
    }
    let out = doc.to_string();
    check_edit(text, &out)?;
    Ok(out)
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
            socket: None,
            enabled: true,
            clipboard_read: ClipboardRead::Ask,
            tailnet: None,
            forward_links: true,
            daemon_id: None,
            icon: None,
            wireguard: None,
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
            socket: None,
            enabled: true,
            clipboard_read: ClipboardRead::Ask,
            tailnet: Some("wss://bastion.tail1234.ts.net/v1/connect".into()),
            forward_links: true,
            daemon_id: None,
            icon: Some("mac-mini".into()),
            wireguard: None,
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
            socket: None,
            enabled: true,
            clipboard_read: ClipboardRead::Ask,
            tailnet: Some("wss://bastion.tail2177a1.ts.net/v1/connect".into()),
            forward_links: true,
            daemon_id: Some("0123abcd".into()),
            icon: None,
            wireguard: None,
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
}
