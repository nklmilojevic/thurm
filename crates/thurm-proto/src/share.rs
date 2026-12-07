//! Scoped ephemeral pane/workspace sharing (`CAP_SHARE`) and live peer presence (`CAP_PRESENCE`).
//!
//! All types and validators in this module are pure Rust + `serde` (`wasm32`-clean and
//! `aarch64-apple-ios`-clean) with no filesystem, network, or process dependencies.

use serde::{Deserialize, Serialize};

use crate::PaneId;

/// Minimum allowed share lifetime in seconds (`10 s`).
pub const MIN_SHARE_TTL_SECS: u32 = 10;
/// Default share lifetime in seconds (`30 min`).
pub const DEFAULT_SHARE_TTL_SECS: u32 = 1800;
/// Maximum allowed share lifetime in seconds (`24 h`).
pub const MAX_SHARE_TTL_SECS: u32 = 86_400;

/// Maximum concurrent active shares held in memory by a daemon.
pub const MAX_ACTIVE_SHARES: usize = 64;
/// Maximum concurrent connected guest peers per share.
pub const MAX_PEERS_PER_SHARE: usize = 16;
/// Maximum peer presence entries tracked and broadcast per pane.
pub const MAX_PRESENCE_PER_PANE: usize = 32;
/// Maximum UTF-8 byte length of an optional share display label.
pub const MAX_SHARE_LABEL_BYTES: usize = 128;
/// Maximum UTF-8 byte length of an optional keyboard-control request reason.
pub const MAX_CONTROL_REASON_BYTES: usize = 160;

/// Exact character length of a URL-safe base64 (no padding) 16-byte `share_id`.
pub const SHARE_ID_LEN: usize = 22;
/// Exact character length of a URL-safe base64 (no padding) 32-byte `secret`.
pub const SHARE_SECRET_LEN: usize = 43;

/// What a share token grants access to.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum ShareScope {
    Pane(PaneId),
    Workspace(u64),
}

/// Initial interaction mode granted by a share token.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ShareMode {
    #[default]
    ReadOnly,
    Interactive,
}

/// Public metadata describing an active share (never contains secrets or token hashes).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct ShareInfo {
    pub id: String,
    pub scope: ShareScope,
    pub mode: ShareMode,
    #[serde(default)]
    pub label: Option<String>,
    pub created_at_ms: u64,
    pub expires_at_ms: u64,
    pub peer_count: u32,
    #[serde(default)]
    pub pending_control_requests: Vec<ShareControlRequest>,
}

/// A guest peer's pending request to upgrade a read-only share connection to interactive control.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct ShareControlRequest {
    pub request_id: u64,
    pub share_id: String,
    pub peer_id: u64,
    pub peer_display: String,
    #[serde(default)]
    pub peer_node: Option<String>,
    #[serde(default)]
    pub reason: Option<String>,
    pub scope: ShareScope,
    pub requested_at_ms: u64,
}

/// Per-connection share session state returned by [`crate::Request::AuthenticateShare`] and
/// [`crate::Request::ShareStatus`].
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct ShareSessionState {
    pub is_share: bool,
    #[serde(default)]
    pub share_id: Option<String>,
    pub peer_id: u64,
    #[serde(default)]
    pub scope: Option<ShareScope>,
    pub interactive: bool,
    pub can_edit_layout: bool,
    #[serde(default)]
    pub expires_at_ms: Option<u64>,
    pub control_requested: bool,
}

/// Live presence cursor/identity state for one peer viewing a pane ([`crate::Event::PanePresence`]).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct PeerPresence {
    pub peer_id: u64,
    pub label: String,
    pub color_index: u8,
    pub interactive: bool,
    pub is_share: bool,
    #[serde(default)]
    pub col: Option<u16>,
    #[serde(default)]
    pub row: Option<u16>,
}

fn is_unsafe_share_scalar(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{0600}'..='\u{0605}'
                | '\u{061C}'
                | '\u{200B}'..='\u{200F}'
                | '\u{2028}'..='\u{202E}'
                | '\u{2060}'..='\u{206F}'
                | '\u{FEFF}'
        )
}

fn is_url_safe_b64_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

/// Validates that `ttl_secs` is within `MIN_SHARE_TTL_SECS..=MAX_SHARE_TTL_SECS`.
pub fn validate_share_ttl(ttl_secs: u32) -> Result<u32, &'static str> {
    if !(MIN_SHARE_TTL_SECS..=MAX_SHARE_TTL_SECS).contains(&ttl_secs) {
        return Err("share ttl_secs must be between 10 and 86400 seconds");
    }
    Ok(ttl_secs)
}

/// Validates and trims an optional share display label.
///
/// Rejects empty/whitespace-only labels, labels exceeding [`MAX_SHARE_LABEL_BYTES`], and labels
/// containing control characters or Unicode format/bidi/line-separator scalars.
pub fn validate_share_label(label: &str) -> Result<String, &'static str> {
    if label.chars().any(is_unsafe_share_scalar) {
        return Err("share label must not contain control characters");
    }
    let trimmed = label.trim();
    if trimmed.is_empty() {
        return Err("share label must not be empty");
    }
    if trimmed.len() > MAX_SHARE_LABEL_BYTES {
        return Err("share label must not exceed 128 bytes");
    }
    Ok(trimmed.to_owned())
}

/// Normalizes and validates a guest keyboard-control request reason.
///
/// Replaces `\r\n`, `\r`, and `\n` with spaces, rejects any remaining control or format/bidi
/// scalars, trims surrounding whitespace, rejects empty results, and caps length at
/// [`MAX_CONTROL_REASON_BYTES`].
pub fn validate_control_reason(reason: &str) -> Result<String, &'static str> {
    let normalized = reason.replace("\r\n", " ").replace(['\r', '\n'], " ");
    if normalized.chars().any(is_unsafe_share_scalar) {
        return Err("control reason must not contain control characters");
    }
    let trimmed = normalized.trim();
    if trimmed.is_empty() {
        return Err("control reason must not be empty");
    }
    if trimmed.len() > MAX_CONTROL_REASON_BYTES {
        return Err("control reason must not exceed 160 bytes");
    }
    Ok(trimmed.to_owned())
}

/// Validates a `share_id` against `^[A-Za-z0-9_-]{22}$`.
pub fn validate_share_id(id: &str) -> Result<(), &'static str> {
    if id.len() != SHARE_ID_LEN || !id.bytes().all(is_url_safe_b64_byte) {
        return Err("invalid share id");
    }
    Ok(())
}

/// Validates a share `secret` against `^[A-Za-z0-9_-]{43}$`.
pub fn validate_share_secret(secret: &str) -> Result<(), &'static str> {
    if secret.len() != SHARE_SECRET_LEN || !secret.bytes().all(is_url_safe_b64_byte) {
        return Err("invalid share secret");
    }
    Ok(())
}

/// Constant-time comparison of two 32-byte digests.
pub fn ct_eq_32(a: &[u8; 32], b: &[u8; 32]) -> bool {
    let mut diff = 0u8;
    for i in 0..32 {
        diff |= std::hint::black_box(a[i]) ^ std::hint::black_box(b[i]);
    }
    std::hint::black_box(diff) == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ttl_validation_enforces_bounds() {
        assert!(validate_share_ttl(0).is_err());
        assert!(validate_share_ttl(MIN_SHARE_TTL_SECS - 1).is_err());
        assert_eq!(
            validate_share_ttl(MIN_SHARE_TTL_SECS).unwrap(),
            MIN_SHARE_TTL_SECS
        );
        assert_eq!(
            validate_share_ttl(DEFAULT_SHARE_TTL_SECS).unwrap(),
            DEFAULT_SHARE_TTL_SECS
        );
        assert_eq!(
            validate_share_ttl(MAX_SHARE_TTL_SECS).unwrap(),
            MAX_SHARE_TTL_SECS
        );
        assert!(validate_share_ttl(MAX_SHARE_TTL_SECS + 1).is_err());
    }

    #[test]
    fn label_and_reason_validation_enforces_sanitization_and_caps() {
        assert_eq!(
            validate_share_label("  Pair debug  ").unwrap(),
            "Pair debug"
        );
        assert!(validate_share_label("").is_err());
        assert!(validate_share_label("   \t ").is_err());
        assert!(validate_share_label("bad\nline").is_err());
        assert!(validate_share_label("bad\u{202E}bidi").is_err());
        assert!(validate_share_label("bad\x1b[31m").is_err());
        assert!(validate_share_label(&"a".repeat(MAX_SHARE_LABEL_BYTES)).is_ok());
        assert!(validate_share_label(&"a".repeat(MAX_SHARE_LABEL_BYTES + 1)).is_err());

        assert_eq!(
            validate_control_reason("  need to\r\nrun tests\nnow  ").unwrap(),
            "need to run tests now"
        );
        assert!(validate_control_reason("").is_err());
        assert!(validate_control_reason("\r\n   \n").is_err());
        assert!(validate_control_reason("bad\x00null").is_err());
        assert!(validate_control_reason("bad\x1b[0m").is_err());
        assert!(validate_control_reason("bad\u{202E}bidi").is_err());
        assert!(validate_control_reason(&"r".repeat(MAX_CONTROL_REASON_BYTES)).is_ok());
        assert!(validate_control_reason(&"r".repeat(MAX_CONTROL_REASON_BYTES + 1)).is_err());
    }

    #[test]
    fn id_secret_and_ct_eq_validation() {
        let valid_id = "AbCdEf0123456789_-abcd";
        assert_eq!(valid_id.len(), 22);
        assert!(validate_share_id(valid_id).is_ok());
        assert!(validate_share_id(&"a".repeat(21)).is_err());
        assert!(validate_share_id(&"a".repeat(23)).is_err());
        assert!(validate_share_id("AbCdEf0123456789_+abcd").is_err());
        assert!(validate_share_id("AbCdEf0123456789_/abcd").is_err());
        assert!(validate_share_id("AbCdEf0123456789_=abcd").is_err());

        let valid_secret = "0123456789abcdefghijklmnopqrstuvwxyz_-ABCDE";
        assert_eq!(valid_secret.len(), 43);
        assert!(validate_share_secret(valid_secret).is_ok());
        assert!(validate_share_secret(&"s".repeat(42)).is_err());
        assert!(validate_share_secret(&"s".repeat(44)).is_err());
        assert!(validate_share_secret(&format!("{}+", "s".repeat(42))).is_err());

        let a = [0x42u8; 32];
        let mut b = [0x42u8; 32];
        assert!(ct_eq_32(&a, &b));
        b[31] = 0x43;
        assert!(!ct_eq_32(&a, &b));
        b[31] = 0x42;
        b[0] = 0x00;
        assert!(!ct_eq_32(&a, &b));
    }
}
