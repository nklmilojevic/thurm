//! Configuration types and pure (`wasm32`-safe) validation for Iroh peer-to-peer QUIC transport.

use std::collections::HashSet;
use std::net::{Ipv4Addr, Ipv6Addr};

use serde::{Deserialize, Serialize};

/// Maximum number of static allowlisted peers in `[iroh.listen]`.
pub const IROH_MAX_LISTEN_PEERS: usize = 64;

/// Maximum UTF-8 byte length accepted for an Iroh relay URL.
pub const IROH_MAX_RELAY_URL_BYTES: usize = 2048;

/// Static allowlisted peer entry under `[[iroh.listen.peers]]`.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default)]
pub struct IrohListenPeerConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub endpoint_id: String,
}

/// Daemon Iroh peer-to-peer QUIC listener configuration (`[iroh.listen]`).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(default)]
pub struct IrohListenConfig {
    pub enabled: bool,
    /// Optional path to a `0o600` key file; defaults to `~/.config/thurm/iroh.key`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub secret_key_file: Option<String>,
    /// Optional custom `https://` relay URL; when unset, uses n0 default relays.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub relay_url: Option<String>,
    /// Enable public Pkarr/DNS endpoint discovery (defaults to `true`).
    pub discovery: bool,
    #[serde(default)]
    pub peers: Vec<IrohListenPeerConfig>,
}

impl Default for IrohListenConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            secret_key_file: None,
            relay_url: None,
            discovery: true,
            peers: Vec::new(),
        }
    }
}

/// Iroh peer-to-peer remote target under `[[remote]]` (`iroh = { endpoint_id = "...", relay_url = "..." }`).
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default)]
pub struct IrohRemoteTarget {
    pub endpoint_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub relay_url: Option<String>,
}

fn is_unsafe_format_scalar(c: char) -> bool {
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

/// Validates a canonical 64-character lowercase hexadecimal Iroh `EndpointId` (32-byte Ed25519
/// public key, matching `iroh_base::EndpointId::from_str` / `HEXLOWER` encoding).
pub fn validate_iroh_endpoint_id(raw: &str) -> Result<String, String> {
    if raw.chars().any(is_unsafe_format_scalar) {
        return Err("iroh endpoint_id must not contain control or format characters".to_owned());
    }
    let trimmed = raw.trim();
    if trimmed.len() != 64 {
        return Err(
            "iroh endpoint_id must be a 64-character lowercase hex 32-byte Ed25519 key".to_owned(),
        );
    }
    if !trimmed
        .bytes()
        .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(
            "iroh endpoint_id must contain only lowercase hexadecimal characters (0-9, a-f)"
                .to_owned(),
        );
    }
    if trimmed.bytes().all(|b| b == b'0') {
        return Err("iroh endpoint_id must not be all zeros".to_owned());
    }
    Ok(trimmed.to_owned())
}

/// Validates an Iroh relay URL (`https://` only, non-empty host, no userinfo/query/fragment/
/// whitespace/control/backslash characters).
pub fn validate_iroh_relay_url(raw: &str) -> Result<String, String> {
    if raw.is_empty() || raw.len() > IROH_MAX_RELAY_URL_BYTES {
        return Err(format!(
            "iroh relay_url must be 1..={IROH_MAX_RELAY_URL_BYTES} bytes"
        ));
    }
    if raw
        .chars()
        .any(|c| c.is_whitespace() || is_unsafe_format_scalar(c))
    {
        return Err(
            "iroh relay_url must not contain whitespace, control, or format characters".to_owned(),
        );
    }
    if raw.contains('\\') {
        return Err("iroh relay_url must not contain backslashes".to_owned());
    }
    if raw.contains('?') || raw.contains('#') {
        return Err("iroh relay_url must not contain query or fragment components".to_owned());
    }
    let Some((scheme, after)) = raw.split_once("://") else {
        return Err("iroh relay_url must start with https://".to_owned());
    };
    if !scheme.eq_ignore_ascii_case("https") {
        return Err("iroh relay_url must use https:// scheme".to_owned());
    }
    let (authority, _path) = match after.find('/') {
        Some(idx) => after.split_at(idx),
        None => (after, ""),
    };
    validate_relay_authority(authority)?;
    Ok(format!("https://{after}"))
}

fn validate_relay_authority(authority: &str) -> Result<(), String> {
    if authority.is_empty() {
        return Err("iroh relay_url must include a host".to_owned());
    }
    if authority.contains('@') {
        return Err("iroh relay_url must not contain userinfo".to_owned());
    }
    if authority.contains('%') {
        return Err("iroh relay_url host contains invalid characters".to_owned());
    }
    let (host, port) = if let Some(rest) = authority.strip_prefix('[') {
        let Some((addr, after)) = rest.split_once(']') else {
            return Err("iroh relay_url has an unclosed IPv6 host".to_owned());
        };
        if addr.parse::<Ipv6Addr>().is_err() {
            return Err("iroh relay_url has an invalid IPv6 host".to_owned());
        }
        let port = if after.is_empty() {
            None
        } else {
            Some(
                after
                    .strip_prefix(':')
                    .ok_or_else(|| "iroh relay_url has invalid characters after IPv6 host".to_owned())?,
            )
        };
        (addr, port)
    } else {
        if authority.contains('[') || authority.contains(']') {
            return Err("iroh relay_url host has stray brackets".to_owned());
        }
        match authority.split_once(':') {
            Some((h, p)) => {
                if p.contains(':') {
                    return Err("iroh relay_url host has invalid port separator".to_owned());
                }
                (h, Some(p))
            }
            None => (authority, None),
        }
    };
    if let Some(port_str) = port
        && (port_str.is_empty()
            || !port_str.bytes().all(|b| b.is_ascii_digit())
            || port_str.parse::<u16>().ok().filter(|&p| p >= 1).is_none())
    {
        return Err("iroh relay_url port must be 1..=65535".to_owned());
    }
    if host.is_empty() {
        return Err("iroh relay_url must include a non-empty host".to_owned());
    }
    if !authority.starts_with('[') {
        // Canonical dotted-quad IPv4 (`192.0.2.1`) is accepted as-is by `url::Url` / `iroh::RelayUrl`.
        if host.parse::<Ipv4Addr>().is_err() {
            let trimmed = host.strip_suffix('.').unwrap_or(host);
            if trimmed.is_empty() || trimmed.len() > 253 {
                return Err("iroh relay_url has an invalid hostname".to_owned());
            }
            let mut last_label = "";
            for label in trimmed.split('.') {
                if label.is_empty()
                    || label.len() > 63
                    || label.starts_with('-')
                    || label.ends_with('-')
                    || !label
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-')
                {
                    return Err("iroh relay_url has an invalid hostname".to_owned());
                }
                // Reject raw `xn--` labels because WHATWG URL / IDNA validation rejects malformed
                // Punycode labels that an ASCII syntax check cannot distinguish without UTS #46 tables.
                if label.len() >= 4 && label[..4].eq_ignore_ascii_case("xn--") {
                    return Err("iroh relay_url hostname must not contain punycode xn-- labels".to_owned());
                }
                last_label = label;
            }
            // WHATWG URL (`url::Url` / `iroh::RelayUrl`) parses any host whose final label is a
            // decimal/octal/hex number (`ends-in-a-number`) as an IPv4 address and rejects
            // non-IPv4 forms like `999.999.999.999`, `1.2.3.4.5`, `foo.123`, or `0x10`.
            if is_whatwg_ipv4_number_label(last_label) {
                return Err("iroh relay_url has an invalid IPv4 or numeric-TLD host".to_owned());
            }
        }
    }
    Ok(())
}

fn is_whatwg_ipv4_number_label(label: &str) -> bool {
    if label.is_empty() {
        return false;
    }
    if label.bytes().all(|b| b.is_ascii_digit()) {
        return true;
    }
    if let Some(hex) = label
        .strip_prefix("0x")
        .or_else(|| label.strip_prefix("0X"))
    {
        return hex.bytes().all(|b| b.is_ascii_hexdigit());
    }
    false
}

/// Validates `[iroh.listen]` purely (without reading files on disk so `wasm32` and config parsing
/// stay side-effect free).
pub fn validate_iroh_listen(cfg: &IrohListenConfig) -> Result<(), String> {
    if let Some(path) = &cfg.secret_key_file {
        if path.chars().any(is_unsafe_format_scalar) {
            return Err(
                "iroh.listen.secret_key_file must not contain control or format characters"
                    .to_owned(),
            );
        }
        if path.trim().is_empty() {
            return Err("iroh.listen.secret_key_file cannot be empty".to_owned());
        }
    }
    if let Some(relay_url) = &cfg.relay_url {
        validate_iroh_relay_url(relay_url)
            .map_err(|e| format!("iroh.listen.relay_url: {e}"))?;
    }
    if cfg.peers.len() > IROH_MAX_LISTEN_PEERS {
        return Err(format!(
            "iroh.listen.peers exceeds maximum of {IROH_MAX_LISTEN_PEERS} peers"
        ));
    }
    let mut seen = HashSet::with_capacity(cfg.peers.len());
    for (idx, peer) in cfg.peers.iter().enumerate() {
        if let Some(name) = &peer.name {
            if name.chars().any(is_unsafe_format_scalar) {
                return Err(format!(
                    "iroh.listen.peers[{idx}].name must not contain control or format characters"
                ));
            }
            let trimmed = name.trim();
            if trimmed.is_empty() || trimmed.chars().count() > 64 {
                return Err(format!(
                    "iroh.listen.peers[{idx}].name must be 1-64 characters"
                ));
            }
        }
        let canonical = validate_iroh_endpoint_id(&peer.endpoint_id)
            .map_err(|e| format!("iroh.listen.peers[{idx}].endpoint_id: {e}"))?;
        if !seen.insert(canonical) {
            return Err(format!(
                "iroh.listen.peers[{idx}]: duplicate peer endpoint_id"
            ));
        }
    }
    Ok(())
}

/// Validates a `[[remote]].iroh` target purely.
pub fn validate_iroh_remote(target: &IrohRemoteTarget) -> Result<(), String> {
    validate_iroh_endpoint_id(&target.endpoint_id)?;
    if let Some(relay_url) = &target.relay_url {
        validate_iroh_relay_url(relay_url)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Config;

    const VALID_ID_A: &str = "ae58ff8833241ac82d6ff7611046ed67b5072d142c588d0063e942d9a75502b6";
    const VALID_ID_B: &str = "1111111111111111111111111111111111111111111111111111111111111111";

    #[test]
    fn endpoint_id_validation() {
        assert_eq!(validate_iroh_endpoint_id(VALID_ID_A).unwrap(), VALID_ID_A);
        assert_eq!(
            validate_iroh_endpoint_id(&format!("  {VALID_ID_A}  ")).unwrap(),
            VALID_ID_A
        );

        // Wrong length, uppercase hex, non-hex, all-zeros, control chars.
        assert!(validate_iroh_endpoint_id("").is_err());
        assert!(validate_iroh_endpoint_id(&VALID_ID_A[..63]).is_err());
        assert!(validate_iroh_endpoint_id(&format!("{VALID_ID_A}0")).is_err());
        assert!(validate_iroh_endpoint_id(&VALID_ID_A.to_ascii_uppercase()).is_err());
        assert!(validate_iroh_endpoint_id(&"g".repeat(64)).is_err());
        assert!(validate_iroh_endpoint_id(&"0".repeat(64)).is_err());
        assert!(validate_iroh_endpoint_id(&format!("{VALID_ID_A}\0")).is_err());
        assert!(validate_iroh_endpoint_id(&format!("{VALID_ID_A}\u{202e}")).is_err());
    }

    #[test]
    fn relay_url_validation() {
        assert_eq!(
            validate_iroh_relay_url("https://relay.example.com").unwrap(),
            "https://relay.example.com"
        );
        assert_eq!(
            validate_iroh_relay_url("HTTPS://relay.example.com:8443/path").unwrap(),
            "https://relay.example.com:8443/path"
        );
        assert_eq!(
            validate_iroh_relay_url("https://[2001:db8::1]:443").unwrap(),
            "https://[2001:db8::1]:443"
        );
        assert_eq!(
            validate_iroh_relay_url("https://192.0.2.1:8443").unwrap(),
            "https://192.0.2.1:8443"
        );
        assert_eq!(
            validate_iroh_relay_url("https://relay.example.com.").unwrap(),
            "https://relay.example.com."
        );

        for bad in [
            "",
            "http://relay.example.com",
            "ws://relay.example.com",
            "https://",
            "https:///path",
            "https://user:pass@relay.example.com",
            "https://relay.example.com?foo=bar",
            "https://relay.example.com#frag",
            "https://relay.example.com\\evil",
            "https://relay.example.com/a b",
            "https://relay.example.com\n",
            "https://relay.example.com:0",
            "https://relay.example.com:99999",
            "https://-bad.example.com",
            "https://bad..example.com",
            "https://[not-ipv6]",
            "https://999.999.999.999",
            "https://1.2.3.4.5",
            "https://foo.123",
            "https://0x10",
            "https://foo.0x1a",
            "https://0177.0.0.1",
            "https://127.0.0.1.",
            "https://xn--",
            "https://xn--invalid---.example.com",
        ] {
            assert!(
                validate_iroh_relay_url(bad).is_err(),
                "expected error for {bad:?}"
            );
        }
    }

    #[test]
    fn iroh_listen_toml_roundtrip_and_validation() {
        let def = Config::default();
        assert!(!def.iroh_listen.enabled);
        assert!(def.iroh_listen.discovery);
        assert!(def.iroh_listen.peers.is_empty());

        let toml_src = format!(
            r#"
[iroh.listen]
enabled = true
secret_key_file = "~/.config/thurm/iroh.key"
relay_url = "https://relay.example.com"
discovery = false

[[iroh.listen.peers]]
name = "iphone"
endpoint_id = "{VALID_ID_A}"
"#
        );
        let cfg = Config::parse(&toml_src).unwrap();
        assert!(cfg.iroh_listen.enabled);
        assert!(!cfg.iroh_listen.discovery);
        assert_eq!(
            cfg.iroh_listen.secret_key_file.as_deref(),
            Some("~/.config/thurm/iroh.key")
        );
        assert_eq!(
            cfg.iroh_listen.relay_url.as_deref(),
            Some("https://relay.example.com")
        );
        assert_eq!(cfg.iroh_listen.peers.len(), 1);
        assert_eq!(cfg.iroh_listen.peers[0].name.as_deref(), Some("iphone"));
        assert_eq!(cfg.iroh_listen.peers[0].endpoint_id, VALID_ID_A);

        // Serializing and reparsing preserves [iroh.listen].
        let serialized = toml::to_string(&cfg).unwrap();
        let reparsed = Config::parse(&serialized).unwrap();
        assert_eq!(reparsed.iroh_listen, cfg.iroh_listen);

        // Duplicate peer is rejected.
        let dup = format!(
            r#"
[iroh.listen]
enabled = true

[[iroh.listen.peers]]
name = "a"
endpoint_id = "{VALID_ID_A}"

[[iroh.listen.peers]]
name = "b"
endpoint_id = "{VALID_ID_A}"
"#
        );
        assert!(Config::parse(&dup).is_err());

        // Default discovery = true when omitted.
        let minimal = "[iroh.listen]\nenabled = true\n";
        let min_cfg = Config::parse(minimal).unwrap();
        assert!(min_cfg.iroh_listen.enabled);
        assert!(min_cfg.iroh_listen.discovery);
    }

    #[test]
    fn remote_iroh_validation_and_toml_roundtrip() {
        // Iroh-only remote (empty host) is valid under mode = "thurmd".
        let src = format!(
            r#"
[[remote]]
name = "studio"
iroh = {{ endpoint_id = "{VALID_ID_A}", relay_url = "https://relay.example.com" }}
"#
        );
        let cfg = Config::parse(&src).unwrap();
        assert_eq!(cfg.remote.len(), 1);
        assert_eq!(cfg.remote[0].host, "");
        assert_eq!(
            cfg.remote[0].iroh,
            Some(IrohRemoteTarget {
                endpoint_id: VALID_ID_A.to_owned(),
                relay_url: Some("https://relay.example.com".to_owned()),
            })
        );

        // with_remote_added roundtrips an iroh-only remote.
        let added = crate::with_remote_added("", &cfg.remote[0]).unwrap();
        let reparsed = Config::parse(&added).unwrap();
        assert_eq!(reparsed.remote, cfg.remote);

        // Rejects iroh + mode = "direct".
        let direct = format!(
            r#"
[[remote]]
name = "bad-direct"
host = "example.com"
mode = "direct"
iroh = {{ endpoint_id = "{VALID_ID_B}" }}
"#
        );
        assert!(Config::parse(&direct).is_err());

        // Rejects invalid endpoint_id or http relay_url in remote.iroh.
        let bad_id = r#"
[[remote]]
name = "bad-id"
iroh = { endpoint_id = "not-a-key" }
"#;
        assert!(Config::parse(bad_id).is_err());

        let bad_relay = format!(
            r#"
[[remote]]
name = "bad-relay"
iroh = {{ endpoint_id = "{VALID_ID_A}", relay_url = "http://insecure.example.com" }}
"#
        );
        assert!(Config::parse(&bad_relay).is_err());
    }
}
