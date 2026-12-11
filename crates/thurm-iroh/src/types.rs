//! Domain types, validated target/peer primitives, and zeroizing secret key helpers.

use std::fmt;
use std::net::SocketAddr;
use std::str::FromStr;

use base64::Engine as _;
use iroh::{EndpointAddr, EndpointId, RelayUrl, SecretKey};
use zeroize::Zeroizing;

use crate::error::IrohError;

/// Validated 32-byte Ed25519 peer identity (`iroh::EndpointId`).
///
/// String parsing enforces canonical 64-character lowercase hexadecimal encoding (matching
/// `thurm_config::validate_iroh_endpoint_id` and `iroh_base::EndpointId::Display`), rejects
/// all-zero keys, and verifies that the bytes decode to a valid Ed25519 curve point.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PeerId(EndpointId);

impl PeerId {
    /// Wraps an already-validated [`iroh::EndpointId`].
    pub fn from_inner(id: EndpointId) -> Self {
        Self(id)
    }

    /// Returns the underlying [`iroh::EndpointId`].
    pub fn into_inner(self) -> EndpointId {
        self.0
    }

    /// Returns the raw 32-byte compressed Ed25519 public key.
    pub fn as_bytes(&self) -> &[u8; 32] {
        self.0.as_bytes()
    }

    /// Constructs a [`PeerId`] from 32 bytes, rejecting all-zero and invalid Ed25519 keys.
    pub fn from_bytes(bytes: &[u8; 32]) -> Result<Self, IrohError> {
        if bytes.iter().all(|&b| b == 0) {
            return Err(IrohError::InvalidPeerId(
                "endpoint id must not be all zeros".to_owned(),
            ));
        }
        EndpointId::from_bytes(bytes)
            .map(Self)
            .map_err(|e| IrohError::InvalidPeerId(e.to_string()))
    }
}

impl From<EndpointId> for PeerId {
    fn from(id: EndpointId) -> Self {
        Self(id)
    }
}

impl From<PeerId> for EndpointId {
    fn from(id: PeerId) -> Self {
        id.0
    }
}

impl FromStr for PeerId {
    type Err = IrohError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let canonical = thurm_config::validate_iroh_endpoint_id(s)
            .map_err(IrohError::InvalidPeerId)?;
        let id = EndpointId::from_str(&canonical)
            .map_err(|e| IrohError::InvalidPeerId(e.to_string()))?;
        Ok(Self(id))
    }
}

impl fmt::Display for PeerId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, f)
    }
}

impl fmt::Debug for PeerId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "PeerId({})", self.0)
    }
}

/// Origin of an allowlisted peer entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PeerSource {
    /// Statically configured in `[iroh.listen.peers]`.
    Config,
    /// Dynamically paired and persisted by the daemon (`iroh-peers.json`).
    Paired,
}

impl PeerSource {
    /// Canonical wire string matching `thurm_proto::IrohPeerInfo::source`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Config => "config",
            Self::Paired => "paired",
        }
    }
}

/// Allowlisted peer identity and metadata stored in the server's peer gate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PeerMeta {
    pub id: PeerId,
    pub name: Option<String>,
    pub source: PeerSource,
}

/// Validated remote Iroh peer destination.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IrohTarget {
    endpoint_id: PeerId,
    relay_urls: Vec<String>,
    parsed_relays: Vec<RelayUrl>,
    direct_addrs: Vec<SocketAddr>,
}

impl IrohTarget {
    /// Constructs a validated [`IrohTarget`], checking `relay_url` against both
    /// `thurm_config::validate_iroh_relay_url` (`https://`, no userinfo/query/fragment) and
    /// `iroh::RelayUrl` parsing.
    pub fn new(endpoint_id: PeerId, relay_url: Option<&str>) -> Result<Self, IrohError> {
        let mut relay_urls = Vec::new();
        let mut parsed_relays = Vec::new();
        if let Some(raw) = relay_url {
            let normalized = thurm_config::validate_iroh_relay_url(raw)
                .map_err(IrohError::InvalidRelayUrl)?;
            let parsed: RelayUrl = normalized
                .parse()
                .map_err(|e| IrohError::InvalidRelayUrl(format!("{e}")))?;
            relay_urls.push(normalized);
            parsed_relays.push(parsed);
        }
        Ok(Self {
            endpoint_id,
            relay_urls,
            parsed_relays,
            direct_addrs: Vec::new(),
        })
    }

    /// Constructs an [`IrohTarget`] from a live [`iroh::EndpointAddr`], preserving all direct IP
    /// addresses and all validated relay URL hints. If an additional relay hint fails validation,
    /// it is ignored as long as at least one direct address or valid relay hint remains.
    pub fn from_endpoint_addr(addr: &EndpointAddr) -> Result<Self, IrohError> {
        let peer_id = PeerId::from_bytes(addr.id.as_bytes())?;
        let direct_addrs: Vec<SocketAddr> = addr.ip_addrs().copied().collect();
        let mut relay_urls = Vec::new();
        let mut parsed_relays = Vec::new();
        let mut first_invalid: Option<IrohError> = None;
        for relay in addr.relay_urls() {
            match thurm_config::validate_iroh_relay_url(relay.as_str())
                .map_err(IrohError::InvalidRelayUrl)
                .and_then(|normalized| {
                    let parsed: RelayUrl = normalized
                        .parse()
                        .map_err(|e| IrohError::InvalidRelayUrl(format!("{e}")))?;
                    Ok((normalized, parsed))
                }) {
                Ok((normalized, parsed)) => {
                    if !parsed_relays.contains(&parsed) {
                        relay_urls.push(normalized);
                        parsed_relays.push(parsed);
                    }
                }
                Err(err) => {
                    if first_invalid.is_none() {
                        first_invalid = Some(err);
                    }
                }
            }
        }
        if relay_urls.is_empty()
            && direct_addrs.is_empty()
            && let Some(err) = first_invalid
        {
            return Err(err);
        }
        Ok(Self {
            endpoint_id: peer_id,
            relay_urls,
            parsed_relays,
            direct_addrs,
        })
    }

    /// Attaches direct socket address hints (useful for local/loopback dialing without discovery).
    pub fn with_direct_addrs(mut self, addrs: impl IntoIterator<Item = SocketAddr>) -> Self {
        self.direct_addrs.extend(addrs);
        self
    }

    pub fn endpoint_id(&self) -> PeerId {
        self.endpoint_id
    }

    /// Primary relay URL hint, if any.
    pub fn relay_url(&self) -> Option<&str> {
        self.relay_urls.first().map(String::as_str)
    }

    /// All preserved relay URL hints in priority order.
    pub fn relay_urls(&self) -> &[String] {
        &self.relay_urls
    }

    pub fn direct_addrs(&self) -> &[SocketAddr] {
        &self.direct_addrs
    }

    /// Converts this validated target into an [`iroh::EndpointAddr`] for dialing.
    pub fn to_endpoint_addr(&self) -> EndpointAddr {
        let mut addr = EndpointAddr::new(self.endpoint_id.into_inner());
        for relay in &self.parsed_relays {
            addr = addr.with_relay_url(relay.clone());
        }
        for &ip in &self.direct_addrs {
            addr = addr.with_ip_addr(ip);
        }
        addr
    }
}

/// Generates a fresh random Ed25519 [`SecretKey`].
pub fn generate_secret_key() -> SecretKey {
    SecretKey::generate()
}

/// Constructs a [`SecretKey`] from 32 raw bytes, rejecting all-zero seeds and zeroizing the
/// temporary copy on drop.
pub fn secret_key_from_bytes(bytes: [u8; 32]) -> Result<SecretKey, IrohError> {
    let buf = Zeroizing::new(bytes);
    if buf.iter().all(|&b| b == 0) {
        return Err(IrohError::InvalidSecretKey(
            "secret key must not be all zeros".to_owned(),
        ));
    }
    Ok(SecretKey::from_bytes(&buf))
}

/// Parses a 64-character hexadecimal Ed25519 secret key seed, zeroizing intermediate buffers and
/// never including key material in error messages.
pub fn parse_secret_key_hex(raw: &str) -> Result<SecretKey, IrohError> {
    let trimmed = raw.trim();
    if trimmed.len() != 64 {
        return Err(IrohError::InvalidSecretKey(
            "expected 64-character hex secret key".to_owned(),
        ));
    }
    let mut bytes = Zeroizing::new([0u8; 32]);
    let src = trimmed.as_bytes();
    for i in 0..32 {
        let hi = decode_hex_nibble(src[i * 2]).ok_or_else(|| {
            IrohError::InvalidSecretKey("invalid hexadecimal character in secret key".to_owned())
        })?;
        let lo = decode_hex_nibble(src[i * 2 + 1]).ok_or_else(|| {
            IrohError::InvalidSecretKey("invalid hexadecimal character in secret key".to_owned())
        })?;
        bytes[i] = (hi << 4) | lo;
    }
    if bytes.iter().all(|&b| b == 0) {
        return Err(IrohError::InvalidSecretKey(
            "secret key must not be all zeros".to_owned(),
        ));
    }
    Ok(SecretKey::from_bytes(&bytes))
}

/// Parses a standard-base64 32-byte Ed25519 secret key seed, zeroizing intermediate buffers
/// (even when decoding fails partway through) and never including key material in error messages.
pub fn parse_secret_key_base64(raw: &str) -> Result<SecretKey, IrohError> {
    let trimmed = raw.trim();
    if trimmed.len() > 64 {
        return Err(IrohError::InvalidSecretKey(
            "base64 secret key must decode to exactly 32 bytes".to_owned(),
        ));
    }
    let mut decoded = Zeroizing::new(Vec::new());
    base64::engine::general_purpose::STANDARD
        .decode_vec(trimmed, &mut decoded)
        .map_err(|_| IrohError::InvalidSecretKey("invalid base64 secret key".to_owned()))?;
    if decoded.len() != 32 {
        return Err(IrohError::InvalidSecretKey(
            "base64 secret key must decode to exactly 32 bytes".to_owned(),
        ));
    }
    let mut bytes = Zeroizing::new([0u8; 32]);
    bytes.copy_from_slice(&decoded);
    if bytes.iter().all(|&b| b == 0) {
        return Err(IrohError::InvalidSecretKey(
            "secret key must not be all zeros".to_owned(),
        ));
    }
    Ok(SecretKey::from_bytes(&bytes))
}

/// Encodes a [`SecretKey`]'s 32-byte seed as lowercase hexadecimal inside a [`Zeroizing`] buffer.
pub fn encode_secret_key_hex(key: &SecretKey) -> Zeroizing<String> {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let raw = Zeroizing::new(key.to_bytes());
    let mut out = Zeroizing::new(String::with_capacity(64));
    for &b in raw.iter() {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn decode_hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}
