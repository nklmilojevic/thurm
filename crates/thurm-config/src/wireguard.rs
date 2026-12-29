use std::fmt;
use std::net::{IpAddr, Ipv4Addr, SocketAddrV6};

use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Minimum allowed WireGuard tunnel MTU (IPv6 minimum link MTU).
pub const WG_MIN_MTU: u16 = 1280;

/// Maximum allowed WireGuard tunnel MTU (standard WireGuard over 1500-byte Ethernet).
pub const WG_MAX_MTU: u16 = 1420;

/// Default WireGuard tunnel MTU.
pub const WG_DEFAULT_MTU: u16 = 1280;

/// Default WireGuard persistent keepalive interval in seconds.
pub const WG_DEFAULT_KEEPALIVE_SECS: u16 = 25;

/// Maximum number of local interface addresses per WireGuard profile.
pub const WG_MAX_INTERFACE_ADDRESSES: usize = 8;

/// Maximum accepted `wg-quick` `.conf` document size (64 KiB).
pub const WG_MAX_CONF_BYTES: usize = 64 * 1024;

/// Maximum number of `AllowedIPs` CIDRs per WireGuard profile.
pub const WG_MAX_ALLOWED_IPS: usize = 256;

/// Default UDP listen address for `[wireguard.listen]`.
pub const WG_DEFAULT_LISTEN_ADDR: &str = "0.0.0.0:51820";

/// Default in-tunnel TCP port for `[wireguard.listen]`.
pub const WG_DEFAULT_LISTEN_PORT: u16 = 7297;

/// Maximum number of allowlisted peers in `[wireguard.listen]`.
pub const WG_MAX_LISTEN_PEERS: usize = 64;

/// Sentinel emitted in redacted views; never accepted as a literal secret value.
pub const REDACTED_SENTINEL: &str = "[REDACTED]";

/// Sentinel emitted in redacted views; never accepted as a literal key value.
pub const WG_REDACTED_SENTINEL: &str = REDACTED_SENTINEL;

fn zeroize_bytes(bytes: &mut [u8]) {
    for b in bytes.iter_mut() {
        // SAFETY: `bytes` is exclusively borrowed; volatile write prevents dead-store elimination.
        unsafe { std::ptr::write_volatile(b, 0) };
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
}

pub(crate) fn zeroize_string(s: &mut String) {
    // SAFETY: overwriting UTF-8 bytes with ASCII NUL (0x00) preserves valid UTF-8.
    let bytes = unsafe { s.as_bytes_mut() };
    zeroize_bytes(bytes);
    s.clear();
}

/// Secret string zeroized on drop and redacted in `Debug`, `Display`, and `Serialize`.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct RedactedSecret(String);

impl RedactedSecret {
    pub fn new(value: String) -> Self {
        Self(value)
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl From<String> for RedactedSecret {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl From<&str> for RedactedSecret {
    fn from(value: &str) -> Self {
        Self(value.to_owned())
    }
}

impl Drop for RedactedSecret {
    fn drop(&mut self) {
        // SAFETY: `self.0` is exclusively owned in `drop`; overwriting with zeroes keeps UTF-8 valid.
        let bytes = unsafe { self.0.as_bytes_mut() };
        zeroize_bytes(bytes);
    }
}

impl fmt::Debug for RedactedSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

impl fmt::Display for RedactedSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

impl Serialize for RedactedSecret {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str("[REDACTED]")
    }
}

impl<'de> Deserialize<'de> for RedactedSecret {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer).map(RedactedSecret)
    }
}

/// Userspace WireGuard tunnel profile (`[wireguard.<name>]`).
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default)]
pub struct WireGuardConfig {
    /// Server UDP endpoint (`"host:port"`, `"ipv4:port"`, or `"[ipv6]:port"`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    /// Server Curve25519 public key (standard base64, 32 bytes).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server_public_key: Option<String>,
    /// Client Curve25519 private key (standard base64, 32 bytes).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub private_key: Option<RedactedSecret>,
    /// Path to a `0o600`/`0o400` regular file holding the base64 client private key.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub private_key_file: Option<String>,
    /// Optional Curve25519 preshared key (standard base64, 32 bytes).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preshared_key: Option<RedactedSecret>,
    /// Path to a `0o600`/`0o400` regular file holding the base64 preshared key.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preshared_key_file: Option<String>,
    /// Tunnel client address CIDR(s), e.g. `"10.0.10.2/24"` or `"10.0.10.2/24, fd00::2/64"`.
    #[serde(skip_serializing_if = "Option::is_none", alias = "client_ip")]
    pub address: Option<String>,
    /// Optional tunnel MTU (clamped to `1280..=1420`, default `1280`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mtu: Option<u16>,
    /// Optional persistent keepalive in seconds (`0` disables, unset defaults to `25`).
    #[serde(skip_serializing_if = "Option::is_none", alias = "persistent_keepalive")]
    pub persistent_keepalive_secs: Option<u16>,
    /// Allowed destination CIDRs inside the tunnel (defaults to `["0.0.0.0/0", "::/0"]`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allowed_ips: Option<Vec<String>>,
    /// Optional path to a standard `wg-quick` `.conf` file (explicit TOML fields override it).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub config_file: Option<String>,
}

/// Allowlisted peer entry for `[wireguard.listen]`.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default)]
pub struct WireGuardListenPeerConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub public_key: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preshared_key: Option<RedactedSecret>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preshared_key_file: Option<String>,
    #[serde(default)]
    pub allowed_ips: Vec<String>,
}

/// Userspace WireGuard daemon listener (`[wireguard.listen]`).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(default)]
pub struct WireGuardListenConfig {
    pub enabled: bool,
    pub listen: String,
    pub port: u16,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub private_key: Option<RedactedSecret>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub private_key_file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub address: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mtu: Option<u16>,
    #[serde(default)]
    pub peers: Vec<WireGuardListenPeerConfig>,
}

impl Default for WireGuardListenConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            listen: WG_DEFAULT_LISTEN_ADDR.to_owned(),
            port: WG_DEFAULT_LISTEN_PORT,
            private_key: None,
            private_key_file: None,
            address: None,
            mtu: None,
            peers: Vec::new(),
        }
    }
}

/// Validate a `[wireguard.<name>]` profile name.
pub fn validate_wireguard_name(name: &str) -> Result<(), String> {
    if name.eq_ignore_ascii_case("listen") {
        return Err(format!("wireguard profile name {name:?} is reserved"));
    }
    if name.is_empty() || name.len() > 32 {
        return Err(format!(
            "wireguard profile name {name:?} must be 1-32 characters"
        ));
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(format!(
            "wireguard profile name {name:?} may only contain letters, digits, '-' and '_'"
        ));
    }
    Ok(())
}

/// Validate one `[wireguard.<name>]` profile purely (without reading files on disk so `wasm32`
/// and config parsing stay side-effect free).
pub fn validate_wireguard_profile(name: &str, wg: &WireGuardConfig) -> Result<(), String> {
    validate_wireguard_name(name)?;

    for (field, val) in [
        ("endpoint", wg.endpoint.as_deref()),
        ("server_public_key", wg.server_public_key.as_deref()),
        (
            "private_key",
            wg.private_key.as_ref().map(RedactedSecret::expose),
        ),
        ("private_key_file", wg.private_key_file.as_deref()),
        (
            "preshared_key",
            wg.preshared_key.as_ref().map(RedactedSecret::expose),
        ),
        ("preshared_key_file", wg.preshared_key_file.as_deref()),
        ("address", wg.address.as_deref()),
        ("config_file", wg.config_file.as_deref()),
    ] {
        if let Some(s) = val
            && s.contains('\0')
        {
            return Err(format!(
                "wireguard.{name}.{field} must not contain NUL bytes"
            ));
        }
    }

    if wg.private_key.is_some() && wg.private_key_file.is_some() {
        return Err(format!(
            "wireguard.{name}: specify either private_key or private_key_file, not both"
        ));
    }
    if wg.preshared_key.is_some() && wg.preshared_key_file.is_some() {
        return Err(format!(
            "wireguard.{name}: specify either preshared_key or preshared_key_file, not both"
        ));
    }

    if let Some(key) = &wg.private_key {
        validate_base64_key32(key.expose(), &format!("wireguard.{name}.private_key"))?;
    }
    if let Some(path) = &wg.private_key_file
        && path.trim().is_empty()
    {
        return Err(format!("wireguard.{name}.private_key_file cannot be empty"));
    }
    if let Some(psk) = &wg.preshared_key {
        validate_base64_key32(psk.expose(), &format!("wireguard.{name}.preshared_key"))?;
    }
    if let Some(path) = &wg.preshared_key_file
        && path.trim().is_empty()
    {
        return Err(format!(
            "wireguard.{name}.preshared_key_file cannot be empty"
        ));
    }
    if let Some(pk) = &wg.server_public_key {
        validate_base64_key32(pk, &format!("wireguard.{name}.server_public_key"))?;
    }
    if let Some(ep) = &wg.endpoint {
        validate_endpoint(ep, &format!("wireguard.{name}.endpoint"))?;
    }
    if let Some(raw_addr) = &wg.address {
        let mut count = 0usize;
        for part in raw_addr.split(',') {
            let trimmed = part.trim();
            if trimmed.is_empty() {
                return Err(format!(
                    "wireguard.{name}.address contains an empty CIDR entry"
                ));
            }
            validate_cidr(trimmed, false, &format!("wireguard.{name}.address"))?;
            count += 1;
        }
        if count == 0 || count > WG_MAX_INTERFACE_ADDRESSES {
            return Err(format!(
                "wireguard.{name}.address must have 1..={WG_MAX_INTERFACE_ADDRESSES} CIDRs"
            ));
        }
    }
    if wg.mtu == Some(0) {
        return Err(format!("wireguard.{name}.mtu must be non-zero"));
    }
    if let Some(ips) = &wg.allowed_ips {
        if ips.is_empty() {
            return Err(format!(
                "wireguard.{name}.allowed_ips must contain at least one CIDR"
            ));
        }
        if ips.len() > WG_MAX_ALLOWED_IPS {
            return Err(format!(
                "wireguard.{name}.allowed_ips exceeds maximum of {WG_MAX_ALLOWED_IPS} entries"
            ));
        }
        for ip in ips {
            if ip.contains('\0') {
                return Err(format!(
                    "wireguard.{name}.allowed_ips must not contain NUL bytes"
                ));
            }
            validate_cidr(ip.trim(), true, &format!("wireguard.{name}.allowed_ips"))?;
        }
    }
    if let Some(cf) = &wg.config_file {
        if cf.trim().is_empty() {
            return Err(format!("wireguard.{name}.config_file cannot be empty"));
        }
    } else {
        if wg.endpoint.is_none() {
            return Err(format!("wireguard.{name}: missing endpoint"));
        }
        if wg.server_public_key.is_none() {
            return Err(format!("wireguard.{name}: missing server_public_key"));
        }
        if wg.private_key.is_none() && wg.private_key_file.is_none() {
            return Err(format!(
                "wireguard.{name}: missing private_key or private_key_file"
            ));
        }
        if wg.address.is_none() {
            return Err(format!("wireguard.{name}: missing address"));
        }
    }

    Ok(())
}

/// Validate `[wireguard.listen]` purely (without reading files on disk so `wasm32` and config
/// parsing stay side-effect free). Enforces fail-closed disjoint peer `allowed_ips` and
/// non-empty allowlist requirements when `enabled = true`.
pub fn validate_wireguard_listen(cfg: &WireGuardListenConfig) -> Result<(), String> {
    for (field, val) in [
        ("listen", Some(cfg.listen.as_str())),
        (
            "private_key",
            cfg.private_key.as_ref().map(RedactedSecret::expose),
        ),
        ("private_key_file", cfg.private_key_file.as_deref()),
        ("address", cfg.address.as_deref()),
    ] {
        if let Some(s) = val
            && s.contains('\0')
        {
            return Err(format!(
                "wireguard.listen.{field} must not contain NUL bytes"
            ));
        }
    }

    let listen_addr: std::net::SocketAddr = cfg
        .listen
        .trim()
        .parse()
        .map_err(|_| format!("wireguard.listen.listen: invalid SocketAddr {:?}", cfg.listen))?;
    if listen_addr.port() == 0 {
        return Err("wireguard.listen.listen port must be non-zero".to_owned());
    }
    if is_disallowed_special_ip_for_listen(listen_addr.ip()) {
        return Err(format!(
            "wireguard.listen.listen IP {} cannot be multicast or broadcast",
            listen_addr.ip()
        ));
    }
    if cfg.port == 0 {
        return Err("wireguard.listen.port must be non-zero".to_owned());
    }
    if cfg.mtu == Some(0) {
        return Err("wireguard.listen.mtu must be non-zero".to_owned());
    }

    if cfg.private_key.is_some() && cfg.private_key_file.is_some() {
        return Err(
            "wireguard.listen: specify either private_key or private_key_file, not both".to_owned(),
        );
    }
    if let Some(key) = &cfg.private_key {
        validate_base64_key32(key.expose(), "wireguard.listen.private_key")?;
    }
    if let Some(path) = &cfg.private_key_file
        && path.trim().is_empty()
    {
        return Err("wireguard.listen.private_key_file cannot be empty".to_owned());
    }

    let mut iface_addrs: Vec<(IpAddr, u8)> = Vec::new();
    if let Some(raw_addr) = &cfg.address {
        for part in raw_addr.split(',') {
            let trimmed = part.trim();
            if trimmed.is_empty() {
                return Err("wireguard.listen.address contains an empty CIDR entry".to_owned());
            }
            let cidr = parse_cidr(trimmed, false, "wireguard.listen.address")?;
            iface_addrs.push(cidr);
        }
        if iface_addrs.is_empty() || iface_addrs.len() > WG_MAX_INTERFACE_ADDRESSES {
            return Err(format!(
                "wireguard.listen.address must have 1..={WG_MAX_INTERFACE_ADDRESSES} CIDRs"
            ));
        }
    }

    if cfg.peers.len() > WG_MAX_LISTEN_PEERS {
        return Err(format!(
            "wireguard.listen.peers exceeds maximum of {WG_MAX_LISTEN_PEERS} peers"
        ));
    }

    let mut seen_keys = std::collections::HashSet::with_capacity(cfg.peers.len());
    let mut assigned_cidrs: Vec<(usize, (IpAddr, u8))> = Vec::new();

    for (idx, peer) in cfg.peers.iter().enumerate() {
        for (field, val) in [
            ("name", peer.name.as_deref()),
            ("public_key", Some(peer.public_key.as_str())),
            (
                "preshared_key",
                peer.preshared_key.as_ref().map(RedactedSecret::expose),
            ),
            ("preshared_key_file", peer.preshared_key_file.as_deref()),
        ] {
            if let Some(s) = val
                && s.contains('\0')
            {
                return Err(format!(
                    "wireguard.listen.peers[{idx}].{field} must not contain NUL bytes"
                ));
            }
        }
        if let Some(name) = &peer.name {
            let trimmed = name.trim();
            if trimmed.is_empty() || trimmed.chars().count() > 64 {
                return Err(format!(
                    "wireguard.listen.peers[{idx}].name must be 1-64 characters"
                ));
            }
            if name
                .chars()
                .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
            {
                return Err(format!(
                    "wireguard.listen.peers[{idx}].name must not contain control characters"
                ));
            }
        }
        let pub_bytes = decode_base64_key32(
            &peer.public_key,
            &format!("wireguard.listen.peers[{idx}].public_key"),
        )?;
        if !seen_keys.insert(pub_bytes) {
            return Err(format!(
                "wireguard.listen.peers[{idx}]: duplicate peer public key"
            ));
        }
        if peer.preshared_key.is_some() && peer.preshared_key_file.is_some() {
            return Err(format!(
                "wireguard.listen.peers[{idx}]: specify either preshared_key or preshared_key_file, not both"
            ));
        }
        if let Some(psk) = &peer.preshared_key {
            validate_base64_key32(
                psk.expose(),
                &format!("wireguard.listen.peers[{idx}].preshared_key"),
            )?;
        }
        if let Some(path) = &peer.preshared_key_file
            && path.trim().is_empty()
        {
            return Err(format!(
                "wireguard.listen.peers[{idx}].preshared_key_file cannot be empty"
            ));
        }
        if peer.allowed_ips.is_empty() || peer.allowed_ips.len() > WG_MAX_ALLOWED_IPS {
            return Err(format!(
                "wireguard.listen.peers[{idx}].allowed_ips must have 1..={WG_MAX_ALLOWED_IPS} entries"
            ));
        }
        for ip in &peer.allowed_ips {
            if ip.contains('\0') {
                return Err(format!(
                    "wireguard.listen.peers[{idx}].allowed_ips must not contain NUL bytes"
                ));
            }
            let cidr = parse_cidr(
                ip.trim(),
                true,
                &format!("wireguard.listen.peers[{idx}].allowed_ips"),
            )?;
            for &(iface_ip, _) in &iface_addrs {
                if cidr_contains(cidr, iface_ip) {
                    return Err(format!(
                        "wireguard.listen.peers[{idx}].allowed_ips {ip:?} overlaps local interface address {iface_ip}"
                    ));
                }
            }
            for &(other_idx, other_cidr) in &assigned_cidrs {
                if other_idx != idx && cidrs_overlap(cidr, other_cidr) {
                    return Err(format!(
                        "wireguard.listen.peers[{idx}].allowed_ips {ip:?} overlaps another peer's allowed_ips"
                    ));
                }
            }
            assigned_cidrs.push((idx, cidr));
        }
    }

    if cfg.enabled {
        if cfg.private_key.is_none() && cfg.private_key_file.is_none() {
            return Err(
                "wireguard.listen: enabled = true requires private_key or private_key_file"
                    .to_owned(),
            );
        }
        if cfg.address.is_none() {
            return Err("wireguard.listen: enabled = true requires address".to_owned());
        }
        if cfg.peers.is_empty() {
            return Err("wireguard.listen: enabled = true requires at least one peer".to_owned());
        }
    }

    Ok(())
}

/// Validates a standard-base64 32-byte non-zero key without echoing key bytes in errors.
fn validate_base64_key32(raw: &str, label: &str) -> Result<(), String> {
    let mut decoded = decode_base64_key32(raw, label)?;
    zeroize_bytes(&mut decoded);
    Ok(())
}

/// Decodes a standard-base64 32-byte non-zero key without echoing key bytes in errors.
fn decode_base64_key32(raw: &str, label: &str) -> Result<[u8; 32], String> {
    let s = raw.trim().as_bytes();
    if s.len() != 44 || s[43] != b'=' {
        return Err(format!(
            "{label}: expected 44-character standard base64 32-byte key"
        ));
    }
    let mut decoded = [0u8; 32];
    let decode_byte = |c: u8| -> Option<u8> {
        match c {
            b'A'..=b'Z' => Some(c - b'A'),
            b'a'..=b'z' => Some(c - b'a' + 26),
            b'0'..=b'9' => Some(c - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    };

    let mut out_idx = 0usize;
    let (chunks, _) = s[..40].as_chunks::<4>();
    for chunk in chunks {
        let (Some(a), Some(b), Some(c), Some(d)) = (
            decode_byte(chunk[0]),
            decode_byte(chunk[1]),
            decode_byte(chunk[2]),
            decode_byte(chunk[3]),
        ) else {
            zeroize_bytes(&mut decoded);
            return Err(format!("{label}: invalid base64 character"));
        };
        decoded[out_idx] = (a << 2) | (b >> 4);
        decoded[out_idx + 1] = (b << 4) | (c >> 2);
        decoded[out_idx + 2] = (c << 6) | d;
        out_idx += 3;
    }
    let (Some(a), Some(b), Some(c)) = (
        decode_byte(s[40]),
        decode_byte(s[41]),
        decode_byte(s[42]),
    ) else {
        zeroize_bytes(&mut decoded);
        return Err(format!("{label}: invalid base64 character"));
    };
    if c & 0x03 != 0 {
        zeroize_bytes(&mut decoded);
        return Err(format!("{label}: invalid base64 trailing bits"));
    }
    decoded[30] = (a << 2) | (b >> 4);
    decoded[31] = (b << 4) | (c >> 2);

    let all_zero = decoded.iter().all(|&byte| byte == 0);
    if all_zero {
        zeroize_bytes(&mut decoded);
        return Err(format!("{label}: key must not be all zeros"));
    }
    Ok(decoded)
}

fn is_disallowed_special_ip_for_listen(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_multicast() || v4.is_broadcast(),
        IpAddr::V6(v6) => {
            v6.is_multicast()
                || v6
                    .to_ipv4_mapped()
                    .is_some_and(|v4| v4.is_multicast() || v4.is_broadcast())
        }
    }
}

fn is_disallowed_special_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_unspecified() || v4.is_multicast() || v4.is_broadcast(),
        IpAddr::V6(v6) => {
            v6.is_unspecified()
                || v6.is_multicast()
                || v6
                    .to_ipv4_mapped()
                    .is_some_and(|v4| v4.is_unspecified() || v4.is_multicast() || v4.is_broadcast())
        }
    }
}

fn validate_cidr(raw: &str, allow_special_ip: bool, label: &str) -> Result<(), String> {
    parse_cidr(raw, allow_special_ip, label).map(|_| ())
}

fn parse_cidr(raw: &str, allow_special_ip: bool, label: &str) -> Result<(IpAddr, u8), String> {
    let (addr_str, prefix_str) = raw
        .split_once('/')
        .ok_or_else(|| format!("{label}: invalid CIDR {raw:?} (missing '/')"))?;
    if prefix_str.contains('/') {
        return Err(format!("{label}: invalid CIDR {raw:?} (extra '/')"));
    }
    let addr: IpAddr = addr_str
        .trim()
        .parse()
        .map_err(|_| format!("{label}: invalid IP in CIDR {raw:?}"))?;
    let prefix: u8 = prefix_str
        .trim()
        .parse()
        .map_err(|_| format!("{label}: invalid prefix length in CIDR {raw:?}"))?;
    let max = match addr {
        IpAddr::V4(_) => 32,
        IpAddr::V6(_) => 128,
    };
    if prefix > max {
        return Err(format!(
            "{label}: prefix length {prefix} exceeds {max} in CIDR {raw:?}"
        ));
    }
    if !allow_special_ip && is_disallowed_special_ip(addr) {
        return Err(format!(
            "{label}: address {addr} cannot be unspecified, multicast, or broadcast"
        ));
    }
    Ok((addr, prefix))
}

fn cidr_contains(cidr: (IpAddr, u8), ip: IpAddr) -> bool {
    match (cidr.0, ip) {
        (IpAddr::V4(net), IpAddr::V4(target)) => {
            if cidr.1 > 32 {
                return false;
            }
            if cidr.1 == 0 {
                return true;
            }
            let mask = u32::MAX << (32 - u32::from(cidr.1));
            (u32::from(net) & mask) == (u32::from(target) & mask)
        }
        (IpAddr::V6(net), IpAddr::V6(target)) => {
            if cidr.1 > 128 {
                return false;
            }
            if cidr.1 == 0 {
                return true;
            }
            let mask = u128::MAX << (128 - u32::from(cidr.1));
            (u128::from(net) & mask) == (u128::from(target) & mask)
        }
        _ => false,
    }
}

fn cidrs_overlap(a: (IpAddr, u8), b: (IpAddr, u8)) -> bool {
    a.0.is_ipv4() == b.0.is_ipv4() && (cidr_contains(a, b.0) || cidr_contains(b, a.0))
}

fn validate_endpoint(raw: &str, label: &str) -> Result<(), String> {
    let s = raw.trim();
    if s.is_empty() {
        return Err(format!("{label}: empty endpoint"));
    }
    if s.starts_with('[') {
        let v6: SocketAddrV6 = s
            .parse()
            .map_err(|_| format!("{label}: invalid IPv6 endpoint {s:?}"))?;
        if v6.port() == 0 {
            return Err(format!("{label}: endpoint port must be non-zero"));
        }
        if is_disallowed_special_ip(IpAddr::V6(*v6.ip())) {
            return Err(format!("{label}: disallowed IPv6 endpoint address"));
        }
        return Ok(());
    }
    let (host, port_str) = s
        .rsplit_once(':')
        .ok_or_else(|| format!("{label}: invalid endpoint {s:?} (missing ':port')"))?;
    if host.contains(':') {
        return Err(format!(
            "{label}: IPv6 endpoint {s:?} must bracket the address as [addr]:port"
        ));
    }
    let port: u16 = port_str
        .parse()
        .map_err(|_| format!("{label}: invalid endpoint port in {s:?}"))?;
    if port == 0 {
        return Err(format!("{label}: endpoint port must be non-zero"));
    }
    if let Ok(v4) = host.parse::<Ipv4Addr>() {
        if is_disallowed_special_ip(IpAddr::V4(v4)) {
            return Err(format!("{label}: disallowed IPv4 endpoint address"));
        }
        return Ok(());
    }
    validate_hostname(host, label)
}

fn validate_hostname(host: &str, label: &str) -> Result<(), String> {
    if host.is_empty() || host.len() > 253 {
        return Err(format!("{label}: invalid endpoint hostname {host:?}"));
    }
    let trimmed = host.strip_suffix('.').unwrap_or(host);
    if trimmed.is_empty() {
        return Err(format!("{label}: invalid endpoint hostname {host:?}"));
    }
    for part in trimmed.split('.') {
        if part.is_empty()
            || part.len() > 63
            || part.starts_with('-')
            || part.ends_with('-')
            || !part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return Err(format!("{label}: invalid endpoint hostname {host:?}"));
        }
    }
    Ok(())
}

/// Parse and validate a standard `wg-quick` `.conf` document (`[Interface]` + `[Peer]`) into a
/// [`WireGuardConfig`], without reading any files on disk.
///
/// Mirrors `thurm-wg`'s `.conf` grammar: accepts `#` and `;` comments, optional `MTU` (clamped
/// to `1280..=1420`, rejecting `0`), optional `DNS` / `ListenPort` (validated and ignored),
/// multiple `Address` and `AllowedIPs` lines, and `PersistentKeepalive` (`off` or `0` maps to
/// `Some(0)` so disabling keepalive is preserved over `WireGuardConfig`'s default of 25s).
/// Never embeds private or preshared key bytes in error messages.
pub fn parse_wg_quick_conf(contents: &str) -> Result<WireGuardConfig, String> {
    let input = contents.strip_prefix('\u{feff}').unwrap_or(contents);
    if input.len() > WG_MAX_CONF_BYTES {
        return Err(format!(
            "WireGuard config exceeds {WG_MAX_CONF_BYTES} bytes"
        ));
    }
    if input.contains('\0') {
        return Err("WireGuard config must not contain NUL bytes".to_owned());
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Section {
        Interface,
        Peer,
    }

    let mut section: Option<Section> = None;
    let mut seen_interface = false;
    let mut seen_peer = false;

    let mut private_key: Option<RedactedSecret> = None;
    let mut addresses: Vec<String> = Vec::new();
    let mut mtu: Option<u16> = None;
    let mut listen_port_seen = false;

    let mut server_public_key: Option<String> = None;
    let mut preshared_key: Option<RedactedSecret> = None;
    let mut endpoint: Option<String> = None;
    let mut allowed_ips: Vec<String> = Vec::new();
    let mut keepalive_seen = false;
    let mut persistent_keepalive_secs: Option<u16> = None;

    for (idx, raw_line) in input.lines().enumerate() {
        let line_no = idx + 1;
        let without_comment = match raw_line.find(['#', ';']) {
            Some(pos) => &raw_line[..pos],
            None => raw_line,
        }
        .trim();
        if without_comment.is_empty() {
            continue;
        }

        if without_comment.starts_with('[') || without_comment.ends_with(']') {
            if !(without_comment.starts_with('[') && without_comment.ends_with(']')) {
                return Err(format!("line {line_no}: malformed section header"));
            }
            let name = without_comment[1..without_comment.len() - 1].trim();
            if name.eq_ignore_ascii_case("interface") {
                if seen_interface {
                    return Err(format!("line {line_no}: duplicate [Interface] section"));
                }
                seen_interface = true;
                section = Some(Section::Interface);
            } else if name.eq_ignore_ascii_case("peer") {
                if seen_peer {
                    return Err(format!("line {line_no}: duplicate [Peer] section"));
                }
                seen_peer = true;
                section = Some(Section::Peer);
            } else {
                return Err(format!("line {line_no}: unknown section [{name}]"));
            }
            continue;
        }

        let current = section
            .ok_or_else(|| format!("line {line_no}: key-value pair before any section"))?;

        let (raw_key, raw_val) = without_comment
            .split_once('=')
            .ok_or_else(|| format!("line {line_no}: expected 'Key = Value'"))?;
        let key = raw_key.trim();
        let val = raw_val.trim();
        if key.is_empty() || val.is_empty() {
            return Err(format!("line {line_no}: empty key or value"));
        }

        match current {
            Section::Interface => {
                if key.eq_ignore_ascii_case("PrivateKey") {
                    if private_key.is_some() {
                        return Err(format!("line {line_no}: duplicate PrivateKey"));
                    }
                    validate_base64_key32(val, &format!("line {line_no}: PrivateKey"))?;
                    private_key = Some(RedactedSecret::new(val.to_owned()));
                } else if key.eq_ignore_ascii_case("Address") {
                    for item in split_conf_csv(val, line_no)? {
                        validate_cidr(item, false, &format!("line {line_no}: Address"))?;
                        addresses.push(item.to_owned());
                    }
                } else if key.eq_ignore_ascii_case("MTU") {
                    if mtu.is_some() {
                        return Err(format!("line {line_no}: duplicate MTU"));
                    }
                    let parsed: u16 = val
                        .parse()
                        .map_err(|_| format!("line {line_no}: invalid MTU '{val}'"))?;
                    if parsed == 0 {
                        return Err(format!("line {line_no}: MTU must be non-zero"));
                    }
                    mtu = Some(parsed.clamp(WG_MIN_MTU, WG_MAX_MTU));
                } else if key.eq_ignore_ascii_case("DNS") {
                    for item in split_conf_csv(val, line_no)? {
                        let _: IpAddr = item
                            .parse()
                            .map_err(|_| format!("line {line_no}: invalid DNS IP '{item}'"))?;
                    }
                } else if key.eq_ignore_ascii_case("ListenPort") {
                    if listen_port_seen {
                        return Err(format!("line {line_no}: duplicate ListenPort"));
                    }
                    let _: u16 = val
                        .parse()
                        .map_err(|_| format!("line {line_no}: invalid ListenPort '{val}'"))?;
                    listen_port_seen = true;
                } else {
                    return Err(format!("line {line_no}: unsupported [Interface] key '{key}'"));
                }
            }
            Section::Peer => {
                if key.eq_ignore_ascii_case("PublicKey") {
                    if server_public_key.is_some() {
                        return Err(format!("line {line_no}: duplicate PublicKey"));
                    }
                    validate_base64_key32(val, &format!("line {line_no}: PublicKey"))?;
                    server_public_key = Some(val.to_owned());
                } else if key.eq_ignore_ascii_case("PresharedKey") {
                    if preshared_key.is_some() {
                        return Err(format!("line {line_no}: duplicate PresharedKey"));
                    }
                    validate_base64_key32(val, &format!("line {line_no}: PresharedKey"))?;
                    preshared_key = Some(RedactedSecret::new(val.to_owned()));
                } else if key.eq_ignore_ascii_case("Endpoint") {
                    if endpoint.is_some() {
                        return Err(format!("line {line_no}: duplicate Endpoint"));
                    }
                    validate_endpoint(val, &format!("line {line_no}: Endpoint"))?;
                    endpoint = Some(val.to_owned());
                } else if key.eq_ignore_ascii_case("AllowedIPs") {
                    for item in split_conf_csv(val, line_no)? {
                        validate_cidr(item, true, &format!("line {line_no}: AllowedIPs"))?;
                        allowed_ips.push(item.to_owned());
                    }
                } else if key.eq_ignore_ascii_case("PersistentKeepalive") {
                    if keepalive_seen {
                        return Err(format!("line {line_no}: duplicate PersistentKeepalive"));
                    }
                    keepalive_seen = true;
                    if val.eq_ignore_ascii_case("off") {
                        persistent_keepalive_secs = Some(0);
                    } else {
                        let parsed: u16 = val.parse().map_err(|_| {
                            format!("line {line_no}: invalid PersistentKeepalive '{val}'")
                        })?;
                        persistent_keepalive_secs = Some(parsed);
                    }
                } else {
                    return Err(format!("line {line_no}: unsupported [Peer] key '{key}'"));
                }
            }
        }
    }

    if !seen_interface {
        return Err("missing [Interface] section".to_owned());
    }
    if !seen_peer {
        return Err("missing [Peer] section".to_owned());
    }
    if addresses.is_empty() {
        return Err("[Interface] must specify at least one Address".to_owned());
    }
    if addresses.len() > WG_MAX_INTERFACE_ADDRESSES {
        return Err(format!(
            "[Interface] must have 1..={WG_MAX_INTERFACE_ADDRESSES} addresses (got {})",
            addresses.len()
        ));
    }
    if allowed_ips.is_empty() {
        return Err("[Peer] must specify at least one AllowedIPs entry".to_owned());
    }
    if allowed_ips.len() > WG_MAX_ALLOWED_IPS {
        return Err(format!(
            "[Peer] AllowedIPs exceeds maximum of {WG_MAX_ALLOWED_IPS} entries"
        ));
    }

    let cfg = WireGuardConfig {
        endpoint: Some(endpoint.ok_or_else(|| "[Peer] missing Endpoint".to_owned())?),
        server_public_key: Some(
            server_public_key.ok_or_else(|| "[Peer] missing PublicKey".to_owned())?,
        ),
        private_key: Some(private_key.ok_or_else(|| "[Interface] missing PrivateKey".to_owned())?),
        private_key_file: None,
        preshared_key,
        preshared_key_file: None,
        address: Some(addresses.join(", ")),
        mtu,
        persistent_keepalive_secs,
        allowed_ips: Some(allowed_ips),
        config_file: None,
    };
    validate_wireguard_profile("import", &cfg)?;
    Ok(cfg)
}

fn split_conf_csv(val: &str, line_no: usize) -> Result<Vec<&str>, String> {
    let mut out = Vec::new();
    for part in val.split(',') {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            return Err(format!(
                "line {line_no}: empty entry in comma-separated list"
            ));
        }
        out.push(trimmed);
    }
    Ok(out)
}

/// Atomically create or update `[wireguard.<name>]` in `settings.toml` beside `config_path`.
///
/// When `preserve_existing_secrets` is `true`, an omitted (or `"[REDACTED]"`) `private_key` or
/// `preshared_key` carries forward the existing key (or `*_file`) from the effective merged
/// config, allowing UI edits without ever reading secrets back out. Passing an empty
/// `preshared_key` (`Some(RedactedSecret::from(""))`) while `preserve_existing_secrets` is `true`
/// explicitly removes any stored preshared key (inline or `preshared_key_file`).
///
/// Enforces `0o600` permissions via `openat`/`fchmod`/`fsync`/`renameat` whenever inline secrets
/// are written, holds an exclusive advisory lock across read-modify-write, and validates the
/// merged config before committing.
pub fn upsert_wireguard_profile(
    config_path: &std::path::Path,
    name: &str,
    profile: &WireGuardConfig,
    preserve_existing_secrets: bool,
) -> Result<(), String> {
    upsert_wireguard_profile_with_validator(
        config_path,
        name,
        profile,
        preserve_existing_secrets,
        |_| Ok(()),
    )
}

/// Like [`upsert_wireguard_profile`], invoking `validate_resolved` on the resolved
/// [`WireGuardConfig`] (under the overlay lock, before writing `settings.toml`) so callers can
/// perform disk/crypto validation (such as `resolve_wg_config`) fail-closed before commit.
pub fn upsert_wireguard_profile_with_validator(
    config_path: &std::path::Path,
    name: &str,
    profile: &WireGuardConfig,
    preserve_existing_secrets: bool,
    validate_resolved: impl FnOnce(&WireGuardConfig) -> Result<(), String>,
) -> Result<(), String> {
    crate::overlay::upsert_wireguard_profile_with_validator(
        config_path,
        name,
        profile,
        preserve_existing_secrets,
        validate_resolved,
    )
}

/// Atomically remove `[wireguard.<name>]` (or, when defined in a read-only `config.toml` and
/// overridden in `settings.toml`, remove only the `settings.toml` override to restore
/// `config.toml`'s definition).
///
/// Refuses with an actionable error if removing the profile would orphan any `[[remote]]` host
/// referencing `wireguard = "<name>"`, or if the profile is defined only in a read-only
/// `config.toml`.
pub fn remove_wireguard_profile(config_path: &std::path::Path, name: &str) -> Result<(), String> {
    crate::overlay::remove_wireguard_profile(config_path, name)
}

/// Atomically detach `[wireguard.<name>]` from referencing `[[remote]]` hosts and remove the
/// profile (returning the detached remote names).
///
/// When `name` is defined in a read-only `config.toml` and overridden in `settings.toml`, removes
/// only the `settings.toml` override so `config.toml`'s definition and referencing remotes stay
/// intact (returning an empty `Vec`). Refuses if defined only in a read-only `config.toml`.
pub fn remove_wireguard_profile_force(
    config_path: &std::path::Path,
    name: &str,
) -> Result<Vec<String>, String> {
    crate::overlay::remove_wireguard_profile_force(config_path, name)
}
