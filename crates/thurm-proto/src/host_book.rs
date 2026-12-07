//! Host-book synchronization and tailnet peer auto-discovery wire types.
//!
//! All types and helpers in this module are pure Rust + `serde` (`wasm32`-clean) and strictly
//! exclude local secrets (SSH private keys/passphrases, WireGuard private/preshared keys,
//! push secrets, Keychain credential IDs).

use std::collections::HashSet;

use serde::{Deserialize, Serialize};

use crate::tailnet::CONNECT_PATH;

/// Maximum number of host records carried in a [`SignedHostBook`] or [`HostBookPatch`].
pub const HOST_BOOK_MAX_RECORDS: usize = 256;
/// Maximum number of plain `ws://` tailnet URLs stored per [`SyncedHostRecord`].
pub const HOST_BOOK_MAX_TAILNET_URLS: usize = 4;
/// Maximum number of pinned SSH host keys stored per [`SyncedHostRecord`].
pub const HOST_BOOK_MAX_HOST_KEYS: usize = 8;
/// Maximum UTF-8 byte length of a [`SyncedHostRecord::id`] or `book_id`.
pub const HOST_BOOK_ID_MAX_BYTES: usize = 128;
/// Maximum UTF-8 byte length of a [`SyncedHostRecord::name`].
pub const HOST_BOOK_NAME_MAX_BYTES: usize = 64;
/// Maximum number of netmap peers probed per tailnet discovery pass.
pub const DISCOVER_MAX_PEERS: usize = 256;

/// Minimum allowed per-peer probe timeout (`500 ms`).
pub const DISCOVER_TIMEOUT_MIN_MS: u32 = 500;
/// Maximum allowed per-peer probe timeout (`8000 ms`, matching `CONNECT_TIMEOUT`).
pub const DISCOVER_TIMEOUT_MAX_MS: u32 = 8000;
/// Default per-peer probe timeout when unspecified (`3000 ms`).
pub const DISCOVER_TIMEOUT_DEFAULT_MS: u32 = 3000;

/// Domain-separation prefix signed into [`SignedHostBook::signature`].
pub const HOST_BOOK_SIGN_DOMAIN: &[u8] = b"thurm-host-book-v1\n";
/// Domain-separation prefix signed into [`HostBookPatch::signature`].
pub const HOST_BOOK_PATCH_SIGN_DOMAIN: &[u8] = b"thurm-host-book-write-v1\n";

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PeerProbeStatus {
    Ready,
    ProtocolMismatch,
    NotThurm,
    Offline,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct DiscoveredPeer {
    pub name: String,
    pub dns_name: String,
    pub addrs: Vec<String>,
    pub online: bool,
    pub status: PeerProbeStatus,
    pub url: Option<String>,
    pub via: Option<String>,
    pub protocol: Option<u32>,
    pub build: Option<String>,
    pub daemon_id: Option<String>,
    pub already_saved: bool,
    #[serde(default)]
    pub detail: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct TailnetDiscoverOptions {
    #[serde(default)]
    pub include_non_thurm: bool,
    #[serde(default)]
    pub include_offline: bool,
    #[serde(default)]
    pub include_plain: bool,
    /// Clamped server-side to 500..=8000 ms (default 3000 ms).
    #[serde(default)]
    pub timeout_ms: Option<u32>,
}

impl TailnetDiscoverOptions {
    /// Returns the per-peer timeout clamped to `500..=8000 ms` (default `3000 ms`).
    pub fn effective_timeout_ms(&self) -> u32 {
        self.timeout_ms
            .unwrap_or(DISCOVER_TIMEOUT_DEFAULT_MS)
            .clamp(DISCOVER_TIMEOUT_MIN_MS, DISCOVER_TIMEOUT_MAX_MS)
    }
}

/// Strictly secret-free, lossless host-book entry bridging Mac `RemoteConfig`, CLI, and iOS `PairedHost`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct SyncedHostRecord {
    /// Stable sync identifier: `daemon_id` when known, else normalized host key `"name:<name>"`.
    pub id: String,
    /// Display / remote name (validated: non-empty, <= 64 bytes, never `"local"` case-insensitively).
    pub name: String,
    /// Lossless SSH fields resolved via `ssh -G` / `HostEntry` on Mac or stored directly on iOS.
    #[serde(default)]
    pub ssh_host: Option<String>,
    #[serde(default)]
    pub ssh_port: Option<u16>,
    #[serde(default)]
    pub ssh_user: Option<String>,
    /// Original Mac `[[remote]]` ssh alias/target string if distinct from `ssh_host` (never secrets).
    #[serde(default)]
    pub ssh_target: Option<String>,
    #[serde(default)]
    pub ssh_socket: Option<String>,
    #[serde(default)]
    pub ssh_host_keys: Vec<String>,
    /// Primary HTTPS/WSS endpoint (`wss://.../v1/connect`), mapped losslessly to `PairedHost.tailnet`.
    #[serde(default)]
    pub tailnet_url: Option<String>,
    /// Plain `ws://.../v1/connect` routes, mapped losslessly to `PairedHost.plain`.
    #[serde(default)]
    pub plain_urls: Vec<String>,
    #[serde(default)]
    pub daemon_id: Option<String>,
    #[serde(default)]
    pub icon: Option<String>,
    pub forward_links: bool,
    pub enabled: bool,
    pub rev: u64,
    pub updated_at_ms: u64,
    /// Base64 65-byte SEC1 pubkey or `"local"` for local Mac daemon writes.
    pub writer_id: String,
    pub deleted: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct SignedHostBook {
    pub book_id: String,
    pub revision: u64,
    pub updated_at_ms: u64,
    /// Base64 standard (with padding) of 65-byte uncompressed SEC1 P-256 public key (`0x04 || X || Y`).
    pub signing_pubkey: String,
    /// Base64 standard (with padding) of 64-byte raw `(r || s)` ECDSA P-256 SHA-256 signature.
    pub signature: String,
    pub records: Vec<SyncedHostRecord>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct HostBookPatch {
    pub book_id: String,
    /// Base64 standard of 65-byte uncompressed SEC1 P-256 public key of the writing device.
    pub writer_pubkey: String,
    pub base_revision: u64,
    pub records: Vec<SyncedHostRecord>,
    /// Base64 standard of 64-byte raw `(r || s)` ECDSA P-256 SHA-256 signature over canonical patch bytes.
    pub signature: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct TrustedWriter {
    /// Human device label matching `thurm-ios:<label>` and `RevokePhone { name }` / `PendingPushRevokesStore`.
    pub label: String,
    /// Normalized base64 65-byte uncompressed SEC1 P-256 public key (primary key in store).
    pub pubkey: String,
    pub added_at_ms: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct HostBookWriterInfo {
    pub name: String,
    pub pubkey: String,
    pub added_at_ms: u64,
}

// Note: `serde_json` in this workspace enables `preserve_order`, so struct field order is
// emitted verbatim. Keep every `Canonical*` struct's fields strictly in alphabetical order to
// match Swift's `JSONEncoder` with `[.sortedKeys, .withoutEscapingSlashes]`.
#[derive(Serialize)]
struct CanonicalHostBook<'a> {
    book_id: &'a str,
    records: Vec<CanonicalSyncedHostRecord<'a>>,
    revision: u64,
    signing_pubkey: &'a str,
    updated_at_ms: u64,
}

#[derive(Serialize)]
struct CanonicalHostBookPatch<'a> {
    base_revision: u64,
    book_id: &'a str,
    records: Vec<CanonicalSyncedHostRecord<'a>>,
    writer_pubkey: &'a str,
}

#[derive(Serialize)]
struct CanonicalSyncedHostRecord<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    daemon_id: Option<&'a str>,
    deleted: bool,
    enabled: bool,
    forward_links: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    icon: Option<&'a str>,
    id: &'a str,
    name: &'a str,
    plain_urls: Vec<&'a str>,
    rev: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    ssh_host: Option<&'a str>,
    ssh_host_keys: Vec<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    ssh_port: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    ssh_socket: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    ssh_target: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    ssh_user: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tailnet_url: Option<&'a str>,
    updated_at_ms: u64,
    writer_id: &'a str,
}

/// Normalizes a [`SyncedHostRecord`]'s list fields (`ssh_host_keys`, `plain_urls`) in place
/// by sorting ascending and deduplicating.
pub fn normalize_record(record: &mut SyncedHostRecord) {
    record.ssh_host_keys.sort();
    record.ssh_host_keys.dedup();
    record.plain_urls.sort();
    record.plain_urls.dedup();
}

fn canonical_records(records: &[SyncedHostRecord]) -> Vec<CanonicalSyncedHostRecord<'_>> {
    let mut sorted: Vec<&SyncedHostRecord> = records.iter().collect();
    sorted.sort_by(|a, b| a.id.as_bytes().cmp(b.id.as_bytes()));
    sorted
        .into_iter()
        .map(|r| {
            let mut ssh_host_keys: Vec<&str> = r.ssh_host_keys.iter().map(String::as_str).collect();
            ssh_host_keys.sort_unstable();
            ssh_host_keys.dedup();

            let mut plain_urls: Vec<&str> = r.plain_urls.iter().map(String::as_str).collect();
            plain_urls.sort_unstable();
            plain_urls.dedup();

            CanonicalSyncedHostRecord {
                daemon_id: r.daemon_id.as_deref(),
                deleted: r.deleted,
                enabled: r.enabled,
                forward_links: r.forward_links,
                icon: r.icon.as_deref(),
                id: &r.id,
                name: &r.name,
                plain_urls,
                rev: r.rev,
                ssh_host: r.ssh_host.as_deref(),
                ssh_host_keys,
                ssh_port: r.ssh_port,
                ssh_socket: r.ssh_socket.as_deref(),
                ssh_target: r.ssh_target.as_deref(),
                ssh_user: r.ssh_user.as_deref(),
                tailnet_url: r.tailnet_url.as_deref(),
                updated_at_ms: r.updated_at_ms,
                writer_id: &r.writer_id,
            }
        })
        .collect()
}

/// Serializes the canonical signing bytes for a [`SignedHostBook`]:
/// `b"thurm-host-book-v1\n"` followed by compact UTF-8 JSON with sorted keys and unescaped `/`.
pub fn canonical_host_book_bytes(book: &SignedHostBook) -> Result<Vec<u8>, serde_json::Error> {
    let canonical = CanonicalHostBook {
        book_id: &book.book_id,
        records: canonical_records(&book.records),
        revision: book.revision,
        signing_pubkey: &book.signing_pubkey,
        updated_at_ms: book.updated_at_ms,
    };
    let mut out = Vec::with_capacity(HOST_BOOK_SIGN_DOMAIN.len() + 256);
    out.extend_from_slice(HOST_BOOK_SIGN_DOMAIN);
    serde_json::to_writer(&mut out, &canonical)?;
    Ok(out)
}

/// Serializes the canonical signing bytes for a [`HostBookPatch`]:
/// `b"thurm-host-book-write-v1\n"` followed by compact UTF-8 JSON with sorted keys and unescaped `/`.
pub fn canonical_host_book_patch_bytes(
    patch: &HostBookPatch,
) -> Result<Vec<u8>, serde_json::Error> {
    let canonical = CanonicalHostBookPatch {
        base_revision: patch.base_revision,
        book_id: &patch.book_id,
        records: canonical_records(&patch.records),
        writer_pubkey: &patch.writer_pubkey,
    };
    let mut out = Vec::with_capacity(HOST_BOOK_PATCH_SIGN_DOMAIN.len() + 256);
    out.extend_from_slice(HOST_BOOK_PATCH_SIGN_DOMAIN);
    serde_json::to_writer(&mut out, &canonical)?;
    Ok(out)
}

fn has_unsafe_scalar(s: &str) -> bool {
    s.chars().any(crate::is_unsafe_browser_format_scalar)
}

fn validate_ws_endpoint(raw: &str, require_tls: bool) -> Result<(), String> {
    if raw.is_empty() || raw.len() > 512 {
        return Err("tailnet URL must be 1..=512 bytes".into());
    }
    if raw.chars().any(|c| c.is_whitespace()) || has_unsafe_scalar(raw) {
        return Err("tailnet URL must not contain whitespace, control, or format characters".into());
    }
    if raw.contains(['?', '#', '@', '\\']) {
        return Err("tailnet URL must not contain userinfo, query, fragment, or backslash".into());
    }
    let rest = if require_tls {
        raw.strip_prefix("wss://")
            .ok_or_else(|| "tailnet_url must use wss://".to_owned())?
    } else {
        raw.strip_prefix("ws://")
            .ok_or_else(|| "plain_urls entries must use ws://".to_owned())?
    };
    let Some((authority, path)) = rest.split_once('/') else {
        return Err(format!("tailnet URL must end with {CONNECT_PATH}"));
    };
    if format!("/{path}") != CONNECT_PATH {
        return Err(format!("tailnet URL path must be {CONNECT_PATH}"));
    }
    if authority.is_empty() {
        return Err("tailnet URL must include a host".into());
    }
    let (host, port_opt) = if let Some(after_open) = authority.strip_prefix('[') {
        let Some((h, tail)) = after_open.split_once(']') else {
            return Err("tailnet URL has an unclosed IPv6 host".into());
        };
        let port = if tail.is_empty() {
            None
        } else {
            Some(
                tail.strip_prefix(':')
                    .ok_or_else(|| "tailnet URL has invalid port".to_owned())?,
            )
        };
        (h, port)
    } else {
        match authority.split_once(':') {
            Some((h, p)) => (h, Some(p)),
            None => (authority, None),
        }
    };
    if host.is_empty() {
        return Err("tailnet URL must include a non-empty host".into());
    }
    if let Some(p) = port_opt {
        let parsed = p
            .parse::<u16>()
            .map_err(|_| "tailnet URL has an invalid port".to_owned())?;
        if parsed == 0 {
            return Err("tailnet URL port must be 1..=65535".into());
        }
    }
    Ok(())
}

/// Validates a [`SyncedHostRecord`] against wire bounds and formatting invariants.
pub fn validate_synced_host_record(record: &SyncedHostRecord) -> Result<(), String> {
    if record.id.is_empty() || record.id.len() > HOST_BOOK_ID_MAX_BYTES {
        return Err(format!(
            "record id must be 1..={HOST_BOOK_ID_MAX_BYTES} bytes"
        ));
    }
    if record.id.chars().any(char::is_whitespace) || has_unsafe_scalar(&record.id) {
        return Err("record id contains invalid characters".into());
    }
    if record.name.is_empty() || record.name.len() > HOST_BOOK_NAME_MAX_BYTES {
        return Err(format!(
            "record name must be 1..={HOST_BOOK_NAME_MAX_BYTES} bytes"
        ));
    }
    if has_unsafe_scalar(&record.name) {
        return Err("record name contains control or format characters".into());
    }
    if record.name.trim().eq_ignore_ascii_case("local") {
        return Err("record name \"local\" is reserved".into());
    }
    if record.writer_id.is_empty() || record.writer_id.len() > 128 {
        return Err("writer_id must be 1..=128 bytes".into());
    }
    if record.writer_id.chars().any(char::is_whitespace) || has_unsafe_scalar(&record.writer_id) {
        return Err("writer_id contains invalid characters".into());
    }
    if record.ssh_port == Some(0) {
        return Err("ssh_port must be 1..=65535".into());
    }
    for (field, val) in [
        ("ssh_host", record.ssh_host.as_deref()),
        ("ssh_user", record.ssh_user.as_deref()),
        ("ssh_target", record.ssh_target.as_deref()),
        ("ssh_socket", record.ssh_socket.as_deref()),
        ("daemon_id", record.daemon_id.as_deref()),
        ("icon", record.icon.as_deref()),
    ] {
        if let Some(v) = val {
            if v.len() > 512 {
                return Err(format!("{field} exceeds 512 bytes"));
            }
            if has_unsafe_scalar(v) {
                return Err(format!("{field} contains control or format characters"));
            }
        }
    }
    if record.ssh_host_keys.len() > HOST_BOOK_MAX_HOST_KEYS {
        return Err(format!(
            "ssh_host_keys exceeds max of {HOST_BOOK_MAX_HOST_KEYS}"
        ));
    }
    for key in &record.ssh_host_keys {
        if key.is_empty() || key.len() > 256 || has_unsafe_scalar(key) {
            return Err("invalid ssh_host_keys entry".into());
        }
    }
    if let Some(url) = &record.tailnet_url {
        validate_ws_endpoint(url, true)?;
    }
    if record.plain_urls.len() > HOST_BOOK_MAX_TAILNET_URLS {
        return Err(format!(
            "plain_urls exceeds max of {HOST_BOOK_MAX_TAILNET_URLS}"
        ));
    }
    for url in &record.plain_urls {
        validate_ws_endpoint(url, false)?;
    }
    Ok(())
}

/// Validates a [`SignedHostBook`]'s structural bounds (signature verified separately by caller).
pub fn validate_signed_host_book(book: &SignedHostBook) -> Result<(), String> {
    if book.book_id.is_empty() || book.book_id.len() > HOST_BOOK_ID_MAX_BYTES {
        return Err(format!(
            "book_id must be 1..={HOST_BOOK_ID_MAX_BYTES} bytes"
        ));
    }
    if book.book_id.chars().any(char::is_whitespace) || has_unsafe_scalar(&book.book_id) {
        return Err("book_id contains invalid characters".into());
    }
    if book.records.len() > HOST_BOOK_MAX_RECORDS {
        return Err(format!(
            "host book exceeds max of {HOST_BOOK_MAX_RECORDS} records"
        ));
    }
    let mut seen_ids = HashSet::with_capacity(book.records.len());
    for record in &book.records {
        validate_synced_host_record(record)?;
        if !seen_ids.insert(record.id.as_str()) {
            return Err(format!("duplicate record id {:?}", record.id));
        }
    }
    Ok(())
}

/// Validates a [`HostBookPatch`]'s structural bounds (signature verified separately by daemon).
pub fn validate_host_book_patch(patch: &HostBookPatch) -> Result<(), String> {
    if patch.book_id.is_empty() || patch.book_id.len() > HOST_BOOK_ID_MAX_BYTES {
        return Err(format!(
            "book_id must be 1..={HOST_BOOK_ID_MAX_BYTES} bytes"
        ));
    }
    if patch.book_id.chars().any(char::is_whitespace) || has_unsafe_scalar(&patch.book_id) {
        return Err("book_id contains invalid characters".into());
    }
    if patch.writer_pubkey.is_empty()
        || patch.writer_pubkey.len() > 128
        || patch.writer_pubkey.chars().any(char::is_whitespace)
        || has_unsafe_scalar(&patch.writer_pubkey)
    {
        return Err("writer_pubkey is invalid".into());
    }
    if patch.records.len() > HOST_BOOK_MAX_RECORDS {
        return Err(format!(
            "host book patch exceeds max of {HOST_BOOK_MAX_RECORDS} records"
        ));
    }
    let mut seen_ids = HashSet::with_capacity(patch.records.len());
    for record in &patch.records {
        validate_synced_host_record(record)?;
        if !seen_ids.insert(record.id.as_str()) {
            return Err(format!("duplicate record id {:?}", record.id));
        }
    }
    Ok(())
}

/// Validates a [`TrustedWriter`] descriptor.
pub fn validate_trusted_writer(writer: &TrustedWriter) -> Result<(), String> {
    let label = writer.label.trim();
    if label.is_empty() || label.len() > 128 || has_unsafe_scalar(label) {
        return Err("trusted writer label must be 1..=128 safe characters".into());
    }
    if writer.pubkey.is_empty()
        || writer.pubkey.len() > 128
        || writer.pubkey.chars().any(char::is_whitespace)
        || has_unsafe_scalar(&writer.pubkey)
    {
        return Err("trusted writer pubkey is invalid".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_record(id: &str, name: &str) -> SyncedHostRecord {
        SyncedHostRecord {
            id: id.into(),
            name: name.into(),
            ssh_host: Some("devbox.tail1234.ts.net".into()),
            ssh_port: Some(22),
            ssh_user: Some("alice".into()),
            ssh_target: Some("devbox".into()),
            ssh_socket: None,
            ssh_host_keys: vec!["SHA256:zzz".into(), "SHA256:aaa".into(), "SHA256:aaa".into()],
            tailnet_url: Some("wss://devbox.tail1234.ts.net/v1/connect".into()),
            plain_urls: vec![
                "ws://100.64.0.2:7297/v1/connect".into(),
                "ws://100.64.0.1:7297/v1/connect".into(),
            ],
            daemon_id: Some("daemon-1".into()),
            icon: Some("server".into()),
            forward_links: true,
            enabled: true,
            rev: 3,
            updated_at_ms: 1_700_000_000_000,
            writer_id: "local".into(),
            deleted: false,
        }
    }

    fn assert_keys_strictly_sorted(val: &serde_json::Value) {
        match val {
            serde_json::Value::Object(map) => {
                let keys: Vec<&str> = map.keys().map(String::as_str).collect();
                let mut sorted = keys.clone();
                sorted.sort_unstable();
                assert_eq!(keys, sorted, "JSON object keys not sorted: {keys:?}");
                for v in map.values() {
                    assert_keys_strictly_sorted(v);
                }
            }
            serde_json::Value::Array(arr) => {
                for v in arr {
                    assert_keys_strictly_sorted(v);
                }
            }
            _ => {}
        }
    }

    #[test]
    fn canonical_host_book_bytes_are_deterministic_sorted_and_unescaped() {
        let rec_b = sample_record("b-id", "beta");
        let rec_a = SyncedHostRecord {
            id: "a-id".into(),
            name: "alpha".into(),
            ssh_host: None,
            ssh_port: None,
            ssh_user: None,
            ssh_target: None,
            ssh_socket: None,
            ssh_host_keys: vec![],
            tailnet_url: None,
            plain_urls: vec![],
            daemon_id: None,
            icon: None,
            forward_links: false,
            enabled: true,
            rev: 1,
            updated_at_ms: 10,
            writer_id: "local".into(),
            deleted: false,
        };
        let book = SignedHostBook {
            book_id: "book-1".into(),
            revision: 5,
            updated_at_ms: 1_700_000_000_123,
            signing_pubkey: "BKTestPubkey==".into(),
            signature: "ignored-in-canonical-bytes".into(),
            records: vec![rec_b.clone(), rec_a.clone()],
        };
        let bytes = canonical_host_book_bytes(&book).unwrap();
        assert!(bytes.starts_with(HOST_BOOK_SIGN_DOMAIN));
        let json_str = std::str::from_utf8(&bytes[HOST_BOOK_SIGN_DOMAIN.len()..]).unwrap();

        // Must NOT escape '/' (Swift JSONEncoder uses .withoutEscapingSlashes).
        assert!(json_str.contains("wss://devbox.tail1234.ts.net/v1/connect"));
        assert!(!json_str.contains("\\/"));
        // Must NOT contain null for None optional fields, and MUST emit empty arrays explicitly.
        assert!(!json_str.contains("null"));
        assert!(json_str.contains(r#""plain_urls":[]"#));
        assert!(json_str.contains(r#""ssh_host_keys":[]"#));
        // Signature itself is excluded from signed canonical payload.
        assert!(!json_str.contains("ignored-in-canonical-bytes"));

        let parsed: serde_json::Value = serde_json::from_str(json_str).unwrap();
        assert_keys_strictly_sorted(&parsed);

        // Records sorted by id ascending ("a-id" before "b-id").
        let recs = parsed["records"].as_array().unwrap();
        assert_eq!(recs[0]["id"], "a-id");
        assert_eq!(recs[1]["id"], "b-id");
        // Nested arrays sorted and deduplicated.
        assert_eq!(
            recs[1]["ssh_host_keys"],
            serde_json::json!(["SHA256:aaa", "SHA256:zzz"])
        );
        assert_eq!(
            recs[1]["plain_urls"],
            serde_json::json!([
                "ws://100.64.0.1:7297/v1/connect",
                "ws://100.64.0.2:7297/v1/connect"
            ])
        );

        // Swapping record order produces identical canonical bytes.
        let book_reordered = SignedHostBook {
            records: vec![rec_a, rec_b],
            ..book
        };
        assert_eq!(bytes, canonical_host_book_bytes(&book_reordered).unwrap());
    }

    #[test]
    fn canonical_host_book_patch_bytes_are_deterministic_and_sorted() {
        let patch = HostBookPatch {
            book_id: "book-1".into(),
            writer_pubkey: "BKWriterPubkey==".into(),
            base_revision: 4,
            records: vec![sample_record("r2", "two"), sample_record("r1", "one")],
            signature: "ignored".into(),
        };
        let bytes = canonical_host_book_patch_bytes(&patch).unwrap();
        assert!(bytes.starts_with(HOST_BOOK_PATCH_SIGN_DOMAIN));
        let json_str = std::str::from_utf8(&bytes[HOST_BOOK_PATCH_SIGN_DOMAIN.len()..]).unwrap();
        assert!(!json_str.contains("ignored"));
        let parsed: serde_json::Value = serde_json::from_str(json_str).unwrap();
        assert_keys_strictly_sorted(&parsed);
        assert_eq!(parsed["records"][0]["id"], "r1");
        assert_eq!(parsed["records"][1]["id"], "r2");
    }

    #[test]
    fn validation_enforces_bounds_and_rejects_local_and_bad_urls() {
        let valid = sample_record("rec-1", "devbox");
        assert!(validate_synced_host_record(&valid).is_ok());

        for bad_name in ["", "local", "LOCAL", "Local", "a\nb", &"x".repeat(65)] {
            let mut r = valid.clone();
            r.name = bad_name.into();
            assert!(
                validate_synced_host_record(&r).is_err(),
                "expected error for name {bad_name:?}"
            );
        }

        for bad_url in [
            "ws://devbox.ts.net/v1/connect",
            "wss://user@devbox.ts.net/v1/connect",
            "wss://devbox.ts.net/other",
            "wss://devbox.ts.net/v1/connect?x=1",
            "wss://devbox.ts.net/v1/connect#frag",
            "wss://devbox.ts.net:0/v1/connect",
        ] {
            let mut r = valid.clone();
            r.tailnet_url = Some(bad_url.into());
            assert!(
                validate_synced_host_record(&r).is_err(),
                "expected error for tailnet_url {bad_url:?}"
            );
        }

        let mut bad_plain = valid.clone();
        bad_plain.plain_urls = vec!["wss://100.64.0.1/v1/connect".into()];
        assert!(validate_synced_host_record(&bad_plain).is_err());

        assert_eq!(
            TailnetDiscoverOptions::default().effective_timeout_ms(),
            3000
        );
        assert_eq!(
            TailnetDiscoverOptions {
                timeout_ms: Some(10),
                ..Default::default()
            }
            .effective_timeout_ms(),
            500
        );
        assert_eq!(
            TailnetDiscoverOptions {
                timeout_ms: Some(99_999),
                ..Default::default()
            }
            .effective_timeout_ms(),
            8000
        );
    }
}
