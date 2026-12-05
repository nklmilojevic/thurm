use crate::error::WgError;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use std::fmt;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4, SocketAddrV6};
use std::str::FromStr;
use zeroize::Zeroize;

/// Maximum accepted `.conf` file size (64 KiB).
pub const MAX_CONF_BYTES: usize = 64 * 1024;

/// Minimum allowed tunnel MTU (IPv6 minimum link MTU).
pub const MIN_MTU: u16 = 1280;

/// Maximum allowed tunnel MTU (standard WireGuard over 1500-byte Ethernet).
pub const MAX_MTU: u16 = 1420;

/// Default tunnel MTU (safe across mobile, PPPoE, and NAT links).
pub const DEFAULT_MTU: u16 = 1280;

/// A 32-byte WireGuard secret key or preshared key, redacted in `Debug` and zeroized on drop.
#[derive(Clone)]
pub struct SecretKey([u8; 32]);

impl SecretKey {
    /// Wrap a raw 32-byte key, rejecting an all-zero key.
    pub fn from_bytes(bytes: [u8; 32]) -> Result<Self, WgError> {
        if bytes.iter().all(|&b| b == 0) {
            return Err(WgError::Config("secret key must not be all zeros".into()));
        }
        Ok(Self(bytes))
    }

    /// Generate a fresh random Curve25519 static secret key.
    pub fn generate() -> Self {
        let mut raw: [u8; 32] = rand::random();
        // Loop avoids the negligible 2^-256 probability of an all-zero scalar.
        while raw.iter().all(|&b| b == 0) {
            raw = rand::random();
        }
        let secret = boringtun::x25519::StaticSecret::from(raw);
        raw.zeroize();
        Self(secret.to_bytes())
    }

    /// Decode a standard base64-encoded 32-byte key.
    pub fn from_base64(encoded: &str) -> Result<Self, WgError> {
        let mut bytes = decode_key_32(encoded, "secret key")?;
        let res = Self::from_bytes(bytes);
        bytes.zeroize();
        res
    }

    /// Borrow the raw 32-byte key material.
    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    /// Derive the corresponding Curve25519 public key.
    pub fn public_key(&self) -> PublicKey {
        let secret = boringtun::x25519::StaticSecret::from(self.0);
        let public = boringtun::x25519::PublicKey::from(&secret);
        PublicKey(public.to_bytes())
    }
}

impl Drop for SecretKey {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

impl fmt::Debug for SecretKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SecretKey([REDACTED])")
    }
}

/// A 32-byte WireGuard Curve25519 public key.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct PublicKey([u8; 32]);

impl PublicKey {
    /// Wrap a raw 32-byte public key, rejecting an all-zero key.
    pub fn from_bytes(bytes: [u8; 32]) -> Result<Self, WgError> {
        if bytes.iter().all(|&b| b == 0) {
            return Err(WgError::Config("public key must not be all zeros".into()));
        }
        Ok(Self(bytes))
    }

    /// Decode a standard base64-encoded 32-byte public key.
    pub fn from_base64(encoded: &str) -> Result<Self, WgError> {
        let bytes = decode_key_32(encoded, "public key")?;
        Self::from_bytes(bytes)
    }

    /// Borrow the raw 32-byte public key.
    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    /// Encode the public key as standard base64.
    pub fn to_base64(&self) -> String {
        BASE64.encode(self.0)
    }
}

impl fmt::Debug for PublicKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "PublicKey({})", self.to_base64())
    }
}

impl fmt::Display for PublicKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_base64())
    }
}

fn decode_key_32(encoded: &str, kind: &str) -> Result<[u8; 32], WgError> {
    let trimmed = encoded.trim();
    let mut raw = BASE64
        .decode(trimmed)
        .map_err(|_| WgError::Config(format!("invalid base64 {kind}")))?;
    if raw.len() != 32 {
        raw.zeroize();
        return Err(WgError::Config(format!(
            "{kind} must decode to 32 bytes (got {})",
            raw.len()
        )));
    }
    let mut out = [0u8; 32];
    out.copy_from_slice(&raw);
    raw.zeroize();
    Ok(out)
}

/// An IPv4 or IPv6 CIDR prefix (`addr/prefix_len`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct IpCidr {
    pub addr: IpAddr,
    pub prefix_len: u8,
}

impl IpCidr {
    /// Construct a validated CIDR.
    pub fn new(addr: IpAddr, prefix_len: u8) -> Result<Self, WgError> {
        let max = match addr {
            IpAddr::V4(_) => 32,
            IpAddr::V6(_) => 128,
        };
        if prefix_len > max {
            return Err(WgError::Config(format!(
                "CIDR prefix length {prefix_len} exceeds max {max} for {addr}"
            )));
        }
        Ok(Self { addr, prefix_len })
    }

    /// Return `true` if `ip` falls inside this CIDR prefix.
    pub fn contains(&self, ip: IpAddr) -> bool {
        match (self.addr, ip) {
            (IpAddr::V4(net), IpAddr::V4(target)) => {
                if self.prefix_len == 0 {
                    return true;
                }
                let mask = u32::MAX << (32 - u32::from(self.prefix_len));
                (u32::from(net) & mask) == (u32::from(target) & mask)
            }
            (IpAddr::V6(net), IpAddr::V6(target)) => {
                if self.prefix_len == 0 {
                    return true;
                }
                let mask = u128::MAX << (128 - u32::from(self.prefix_len));
                (u128::from(net) & mask) == (u128::from(target) & mask)
            }
            _ => false,
        }
    }

    /// Convert to `smoltcp::wire::IpCidr`.
    pub(crate) fn to_smoltcp_cidr(self) -> smoltcp::wire::IpCidr {
        match self.addr {
            IpAddr::V4(ip) => {
                smoltcp::wire::IpCidr::Ipv4(smoltcp::wire::Ipv4Cidr::new(ip, self.prefix_len))
            }
            IpAddr::V6(ip) => {
                smoltcp::wire::IpCidr::Ipv6(smoltcp::wire::Ipv6Cidr::new(ip, self.prefix_len))
            }
        }
    }
}

impl FromStr for IpCidr {
    type Err = WgError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let s = s.trim();
        let (addr_str, prefix_str) = s
            .split_once('/')
            .ok_or_else(|| WgError::Config(format!("invalid CIDR '{s}': missing '/'")))?;
        if prefix_str.contains('/') {
            return Err(WgError::Config(format!("invalid CIDR '{s}': extra '/'")));
        }
        let addr: IpAddr = addr_str
            .trim()
            .parse()
            .map_err(|_| WgError::Config(format!("invalid IP in CIDR '{s}'")))?;
        let prefix_len: u8 = prefix_str
            .trim()
            .parse()
            .map_err(|_| WgError::Config(format!("invalid prefix length in CIDR '{s}'")))?;
        Self::new(addr, prefix_len)
    }
}

impl fmt::Display for IpCidr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.addr, self.prefix_len)
    }
}

/// WireGuard `[Peer] Endpoint`, either a literal `SocketAddr` or a `hostname:port`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WgEndpoint {
    Ip(SocketAddr),
    Host { host: String, port: u16 },
}

impl WgEndpoint {
    /// Parse `host:port`, `ipv4:port`, or `[ipv6]:port`.
    pub fn parse(raw: &str) -> Result<Self, WgError> {
        let s = raw.trim();
        if s.is_empty() {
            return Err(WgError::Config("empty Endpoint".into()));
        }
        if s.starts_with('[') {
            let v6: SocketAddrV6 = s
                .parse()
                .map_err(|_| WgError::Config(format!("invalid IPv6 Endpoint '{s}'")))?;
            if v6.port() == 0 {
                return Err(WgError::Config("Endpoint port must be non-zero".into()));
            }
            validate_endpoint_ip(IpAddr::V6(*v6.ip()))?;
            return Ok(Self::Ip(SocketAddr::V6(v6)));
        }

        let (host, port_str) = s
            .rsplit_once(':')
            .ok_or_else(|| WgError::Config(format!("invalid Endpoint '{s}': missing ':port'")))?;
        if host.contains(':') {
            return Err(WgError::Config(format!(
                "IPv6 Endpoint '{s}' must bracket the address as [addr]:port"
            )));
        }
        let port: u16 = port_str
            .parse()
            .map_err(|_| WgError::Config(format!("invalid Endpoint port in '{s}'")))?;
        if port == 0 {
            return Err(WgError::Config("Endpoint port must be non-zero".into()));
        }

        if let Ok(v4) = host.parse::<Ipv4Addr>() {
            validate_endpoint_ip(IpAddr::V4(v4))?;
            return Ok(Self::Ip(SocketAddr::V4(SocketAddrV4::new(v4, port))));
        }

        validate_hostname(host)?;
        Ok(Self::Host {
            host: host.to_string(),
            port,
        })
    }
}

impl fmt::Display for WgEndpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Ip(addr) => write!(f, "{addr}"),
            Self::Host { host, port } => write!(f, "{host}:{port}"),
        }
    }
}

fn validate_endpoint_ip(ip: IpAddr) -> Result<(), WgError> {
    if ip.is_unspecified() || ip.is_multicast() {
        return Err(WgError::Config(format!(
            "Endpoint IP {ip} cannot be unspecified or multicast"
        )));
    }
    Ok(())
}

fn validate_hostname(host: &str) -> Result<(), WgError> {
    if host.is_empty() || host.len() > 253 {
        return Err(WgError::Config(format!(
            "invalid Endpoint hostname '{host}'"
        )));
    }
    let trimmed = host.strip_suffix('.').unwrap_or(host);
    if trimmed.is_empty() {
        return Err(WgError::Config(format!(
            "invalid Endpoint hostname '{host}'"
        )));
    }
    for label in trimmed.split('.') {
        if label.is_empty() || label.len() > 63 {
            return Err(WgError::Config(format!(
                "invalid Endpoint hostname '{host}'"
            )));
        }
        if label.starts_with('-') || label.ends_with('-') {
            return Err(WgError::Config(format!(
                "invalid Endpoint hostname '{host}'"
            )));
        }
        if !label
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return Err(WgError::Config(format!(
                "invalid Endpoint hostname '{host}'"
            )));
        }
    }
    Ok(())
}

/// `[Peer]` section of a WireGuard tunnel configuration.
#[derive(Debug, Clone)]
pub struct WgPeerConfig {
    pub public_key: PublicKey,
    pub preshared_key: Option<SecretKey>,
    pub endpoint: WgEndpoint,
    pub allowed_ips: Vec<IpCidr>,
    pub persistent_keepalive: Option<u16>,
}

/// Parsed and validated WireGuard client configuration.
#[derive(Debug, Clone)]
pub struct WgConfig {
    pub private_key: SecretKey,
    pub addresses: Vec<IpCidr>,
    pub mtu: u16,
    pub dns: Vec<IpAddr>,
    pub peer: WgPeerConfig,
}

impl WgConfig {
    /// Parse a standard WireGuard `.conf` document (`[Interface]` + `[Peer]`).
    pub fn from_conf(input: &str) -> Result<Self, WgError> {
        if input.len() > MAX_CONF_BYTES {
            return Err(WgError::Config(format!(
                "WireGuard config exceeds {MAX_CONF_BYTES} bytes"
            )));
        }

        #[derive(Clone, Copy, PartialEq, Eq)]
        enum Section {
            Interface,
            Peer,
        }

        let mut section: Option<Section> = None;
        let mut seen_interface = false;
        let mut seen_peer = false;

        let mut private_key: Option<SecretKey> = None;
        let mut addresses: Vec<IpCidr> = Vec::new();
        let mut mtu: Option<u16> = None;
        let mut dns: Vec<IpAddr> = Vec::new();
        let mut listen_port_seen = false;

        let mut peer_public_key: Option<PublicKey> = None;
        let mut peer_preshared_key: Option<SecretKey> = None;
        let mut peer_endpoint: Option<WgEndpoint> = None;
        let mut peer_allowed_ips: Vec<IpCidr> = Vec::new();
        let mut peer_keepalive: Option<Option<u16>> = None;

        for (idx, raw_line) in input.lines().enumerate() {
            let line_no = idx + 1;
            let without_comment = strip_comment(raw_line).trim();
            if without_comment.is_empty() {
                continue;
            }

            if without_comment.starts_with('[') || without_comment.ends_with(']') {
                if !(without_comment.starts_with('[') && without_comment.ends_with(']')) {
                    return Err(WgError::Config(format!(
                        "line {line_no}: malformed section header"
                    )));
                }
                let name = without_comment[1..without_comment.len() - 1].trim();
                if name.eq_ignore_ascii_case("interface") {
                    if seen_interface {
                        return Err(WgError::Config(format!(
                            "line {line_no}: duplicate [Interface] section"
                        )));
                    }
                    seen_interface = true;
                    section = Some(Section::Interface);
                } else if name.eq_ignore_ascii_case("peer") {
                    if seen_peer {
                        return Err(WgError::Config(format!(
                            "line {line_no}: duplicate [Peer] section"
                        )));
                    }
                    seen_peer = true;
                    section = Some(Section::Peer);
                } else {
                    return Err(WgError::Config(format!(
                        "line {line_no}: unknown section [{name}]"
                    )));
                }
                continue;
            }

            let current = section.ok_or_else(|| {
                WgError::Config(format!("line {line_no}: key-value pair before any section"))
            })?;

            let (raw_key, raw_val) = without_comment.split_once('=').ok_or_else(|| {
                WgError::Config(format!("line {line_no}: expected 'Key = Value'"))
            })?;
            let key = raw_key.trim();
            let val = raw_val.trim();
            if key.is_empty() || val.is_empty() {
                return Err(WgError::Config(format!(
                    "line {line_no}: empty key or value"
                )));
            }

            match current {
                Section::Interface => {
                    if key.eq_ignore_ascii_case("PrivateKey") {
                        if private_key.is_some() {
                            return Err(WgError::Config(format!(
                                "line {line_no}: duplicate PrivateKey"
                            )));
                        }
                        private_key = Some(SecretKey::from_base64(val)?);
                    } else if key.eq_ignore_ascii_case("Address") {
                        for item in split_csv(val)? {
                            let cidr: IpCidr = item.parse()?;
                            validate_interface_address(cidr.addr)?;
                            addresses.push(cidr);
                        }
                    } else if key.eq_ignore_ascii_case("MTU") {
                        if mtu.is_some() {
                            return Err(WgError::Config(format!("line {line_no}: duplicate MTU")));
                        }
                        let parsed: u16 = val.parse().map_err(|_| {
                            WgError::Config(format!("line {line_no}: invalid MTU '{val}'"))
                        })?;
                        if parsed == 0 {
                            return Err(WgError::Config(format!(
                                "line {line_no}: MTU must be non-zero"
                            )));
                        }
                        mtu = Some(parsed.clamp(MIN_MTU, MAX_MTU));
                    } else if key.eq_ignore_ascii_case("DNS") {
                        for item in split_csv(val)? {
                            let ip: IpAddr = item.parse().map_err(|_| {
                                WgError::Config(format!("line {line_no}: invalid DNS IP '{item}'"))
                            })?;
                            dns.push(ip);
                        }
                    } else if key.eq_ignore_ascii_case("ListenPort") {
                        if listen_port_seen {
                            return Err(WgError::Config(format!(
                                "line {line_no}: duplicate ListenPort"
                            )));
                        }
                        let _port: u16 = val.parse().map_err(|_| {
                            WgError::Config(format!("line {line_no}: invalid ListenPort '{val}'"))
                        })?;
                        listen_port_seen = true;
                    } else {
                        return Err(WgError::Config(format!(
                            "line {line_no}: unsupported [Interface] key '{key}'"
                        )));
                    }
                }
                Section::Peer => {
                    if key.eq_ignore_ascii_case("PublicKey") {
                        if peer_public_key.is_some() {
                            return Err(WgError::Config(format!(
                                "line {line_no}: duplicate PublicKey"
                            )));
                        }
                        peer_public_key = Some(PublicKey::from_base64(val)?);
                    } else if key.eq_ignore_ascii_case("PresharedKey") {
                        if peer_preshared_key.is_some() {
                            return Err(WgError::Config(format!(
                                "line {line_no}: duplicate PresharedKey"
                            )));
                        }
                        peer_preshared_key = Some(SecretKey::from_base64(val)?);
                    } else if key.eq_ignore_ascii_case("Endpoint") {
                        if peer_endpoint.is_some() {
                            return Err(WgError::Config(format!(
                                "line {line_no}: duplicate Endpoint"
                            )));
                        }
                        peer_endpoint = Some(WgEndpoint::parse(val)?);
                    } else if key.eq_ignore_ascii_case("AllowedIPs") {
                        for item in split_csv(val)? {
                            peer_allowed_ips.push(item.parse()?);
                        }
                    } else if key.eq_ignore_ascii_case("PersistentKeepalive") {
                        if peer_keepalive.is_some() {
                            return Err(WgError::Config(format!(
                                "line {line_no}: duplicate PersistentKeepalive"
                            )));
                        }
                        let parsed: u16 = val.parse().map_err(|_| {
                            WgError::Config(format!(
                                "line {line_no}: invalid PersistentKeepalive '{val}'"
                            ))
                        })?;
                        peer_keepalive = Some(if parsed == 0 { None } else { Some(parsed) });
                    } else {
                        return Err(WgError::Config(format!(
                            "line {line_no}: unsupported [Peer] key '{key}'"
                        )));
                    }
                }
            }
        }

        if !seen_interface {
            return Err(WgError::Config("missing [Interface] section".into()));
        }
        if !seen_peer {
            return Err(WgError::Config("missing [Peer] section".into()));
        }
        if addresses.is_empty() {
            return Err(WgError::Config(
                "[Interface] must specify at least one Address".into(),
            ));
        }
        if peer_allowed_ips.is_empty() {
            return Err(WgError::Config(
                "[Peer] must specify at least one AllowedIPs entry".into(),
            ));
        }

        Ok(Self {
            private_key: private_key
                .ok_or_else(|| WgError::Config("[Interface] missing PrivateKey".into()))?,
            addresses,
            mtu: mtu.unwrap_or(DEFAULT_MTU),
            dns,
            peer: WgPeerConfig {
                public_key: peer_public_key
                    .ok_or_else(|| WgError::Config("[Peer] missing PublicKey".into()))?,
                preshared_key: peer_preshared_key,
                endpoint: peer_endpoint
                    .ok_or_else(|| WgError::Config("[Peer] missing Endpoint".into()))?,
                allowed_ips: peer_allowed_ips,
                persistent_keepalive: peer_keepalive.flatten(),
            },
        })
    }

    /// Return `true` if `ip` is covered by the peer's `AllowedIPs`.
    pub fn matches_allowed_ips(&self, ip: IpAddr) -> bool {
        self.peer.allowed_ips.iter().any(|cidr| cidr.contains(ip))
    }

    /// Return `true` if the local `[Interface]` has an address of the same IP family as `ip`.
    pub fn has_address_family(&self, ip: IpAddr) -> bool {
        match ip {
            IpAddr::V4(_) => self.addresses.iter().any(|c| c.addr.is_ipv4()),
            IpAddr::V6(_) => self.addresses.iter().any(|c| c.addr.is_ipv6()),
        }
    }
}

fn strip_comment(line: &str) -> &str {
    let idx = line.find(['#', ';']);
    match idx {
        Some(pos) => &line[..pos],
        None => line,
    }
}

fn split_csv(val: &str) -> Result<Vec<&str>, WgError> {
    let mut out = Vec::new();
    for part in val.split(',') {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            return Err(WgError::Config(
                "empty entry in comma-separated list".into(),
            ));
        }
        out.push(trimmed);
    }
    Ok(out)
}

fn validate_interface_address(ip: IpAddr) -> Result<(), WgError> {
    if ip.is_unspecified() || ip.is_multicast() {
        return Err(WgError::Config(format!(
            "[Interface] Address {ip} cannot be unspecified or multicast"
        )));
    }
    if let IpAddr::V4(v4) = ip
        && v4.is_broadcast()
    {
        return Err(WgError::Config(format!(
            "[Interface] Address {ip} cannot be broadcast"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_conf(extra_iface: &str, extra_peer: &str) -> String {
        let priv_key = SecretKey::generate();
        let peer_pub = SecretKey::generate().public_key();
        let priv_b64 = BASE64.encode(priv_key.as_bytes());
        let pub_b64 = peer_pub.to_base64();
        format!(
            "# UniFi WireGuard client export\n\
             [Interface]\n\
             PrivateKey = {priv_b64} ; inline comment\n\
             Address = 10.66.66.2/24, fd00:66::2/64\n\
             DNS = 1.1.1.1, 2606:4700:4700::1111\n\
             {extra_iface}\n\
             \n\
             [Peer]\n\
             PublicKey = {pub_b64}\n\
             Endpoint = vpn.example.com:51820\n\
             AllowedIPs = 10.66.66.0/24, 192.168.10.0/24, fd00:66::/64\n\
             {extra_peer}\n"
        )
    }

    #[test]
    fn parses_unifi_style_conf_and_redacts_secrets() {
        let psk = SecretKey::generate();
        let psk_b64 = BASE64.encode(psk.as_bytes());
        let priv_key = SecretKey::generate();
        let priv_b64 = BASE64.encode(priv_key.as_bytes());
        let peer_pub = SecretKey::generate().public_key();
        let conf = format!(
            "; Header comment\n\
             [Interface]\n\
             PrivateKey = {priv_b64}\n\
             Address = 10.66.66.2/24, fd00:66::2/64\n\
             MTU = 1380 # inline\n\
             DNS = 10.66.66.1\n\
             \n\
             [Peer]\n\
             PublicKey = {}\n\
             PresharedKey = {psk_b64}\n\
             Endpoint = [2001:db8::1]:51820\n\
             AllowedIPs = 10.66.66.0/24, fd00:66::/64\n\
             PersistentKeepalive = 25\n",
            peer_pub.to_base64()
        );

        let parsed = WgConfig::from_conf(&conf).expect("valid config");
        assert_eq!(parsed.mtu, 1380);
        assert_eq!(parsed.addresses.len(), 2);
        assert_eq!(parsed.dns, vec!["10.66.66.1".parse::<IpAddr>().unwrap()]);
        assert_eq!(parsed.peer.persistent_keepalive, Some(25));
        assert_eq!(
            parsed.peer.endpoint,
            WgEndpoint::Ip("[2001:db8::1]:51820".parse().unwrap())
        );

        let dbg = format!("{parsed:?}");
        assert!(dbg.contains("[REDACTED]"));
        assert!(!dbg.contains(&priv_b64));
        assert!(!dbg.contains(&psk_b64));
    }

    #[test]
    fn clamps_mtu_and_rejects_zero() {
        let low = WgConfig::from_conf(&sample_conf("MTU = 500", "")).unwrap();
        assert_eq!(low.mtu, MIN_MTU);

        let high = WgConfig::from_conf(&sample_conf("MTU = 9000", "")).unwrap();
        assert_eq!(high.mtu, MAX_MTU);

        let default_mtu = WgConfig::from_conf(&sample_conf("", "")).unwrap();
        assert_eq!(default_mtu.mtu, DEFAULT_MTU);

        assert!(WgConfig::from_conf(&sample_conf("MTU = 0", "")).is_err());
    }

    #[test]
    fn allowed_ips_matching_v4_and_v6() {
        let cfg = WgConfig::from_conf(&sample_conf("", "")).unwrap();
        assert!(cfg.matches_allowed_ips("10.66.66.1".parse().unwrap()));
        assert!(cfg.matches_allowed_ips("192.168.10.42".parse().unwrap()));
        assert!(cfg.matches_allowed_ips("fd00:66::99".parse().unwrap()));
        assert!(!cfg.matches_allowed_ips("8.8.8.8".parse().unwrap()));
        assert!(!cfg.matches_allowed_ips("2001:4860:4860::8888".parse().unwrap()));

        let default_v4: IpCidr = "0.0.0.0/0".parse().unwrap();
        assert!(default_v4.contains("1.2.3.4".parse().unwrap()));
        assert!(!default_v4.contains("::1".parse().unwrap()));
    }

    #[test]
    fn rejects_invalid_keys_oversized_and_missing_fields() {
        // Oversized config
        let huge = "a".repeat(MAX_CONF_BYTES + 1);
        assert!(WgConfig::from_conf(&huge).is_err());

        // All-zero key
        let zeros = BASE64.encode([0u8; 32]);
        assert!(SecretKey::from_base64(&zeros).is_err());
        assert!(PublicKey::from_base64(&zeros).is_err());

        // Wrong base64 / wrong length
        assert!(SecretKey::from_base64("not!base64").is_err());
        assert!(SecretKey::from_base64(&BASE64.encode([1u8; 31])).is_err());

        // Missing Peer
        let priv_b64 = BASE64.encode(SecretKey::generate().as_bytes());
        assert!(
            WgConfig::from_conf(&format!(
                "[Interface]\nPrivateKey = {priv_b64}\nAddress = 10.0.0.2/24\n"
            ))
            .is_err()
        );

        // Unbracketed IPv6 endpoint / zero port / invalid CIDR
        assert!(WgEndpoint::parse("2001:db8::1:51820").is_err());
        assert!(WgEndpoint::parse("1.2.3.4:0").is_err());
        assert!(WgEndpoint::parse("0.0.0.0:51820").is_err());
        assert!("10.0.0.1/33".parse::<IpCidr>().is_err());
        assert!("fe80::1/129".parse::<IpCidr>().is_err());
    }
}
