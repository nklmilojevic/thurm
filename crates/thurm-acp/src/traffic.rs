//! Redacted JSON-RPC traffic ring buffer for ACP diagnostics.
//!
//! Keeps the last [`CAPACITY`] messages with secret values redacted and each
//! serialized JSON payload capped at [`MAX_JSON`] bytes.

use std::collections::VecDeque;
use std::fmt::Write as _;
use std::time::{SystemTime, UNIX_EPOCH};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Maximum number of messages retained in the ring buffer.
pub const CAPACITY: usize = 2000;

/// Maximum serialized JSON length kept per recorded message.
pub const MAX_JSON: usize = 64 * 1024;

/// Placeholder replacing redacted secret values.
pub const REDACTED: &str = "<redacted>";

/// Secret key substrings matched as components or suffixes after normalizing
/// ASCII case and stripping `-` / `_`.
const SECRET_KEY_SUFFIXES: &[&str] = &[
    "apikey",
    "token",
    "password",
    "secret",
    "privatekey",
    "passphrase",
    "authorization",
    "cookie",
    "credential",
    "credentials",
];

/// Direction of a recorded wire message.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Direction {
    Out,
    In,
}

impl Direction {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Out => "out",
            Self::In => "in",
        }
    }
}

/// One recorded ACP JSON-RPC message (or malformed line from stdout).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrafficMessage {
    /// Monotonic sequence number starting at 1.
    pub seq: u64,
    /// Unix timestamp in milliseconds when the message was recorded.
    pub timestamp_ms: u64,
    pub direction: Direction,
    pub method: Option<String>,
    pub id: Option<Value>,
    pub error: bool,
    /// Wire byte length (excluding trailing newline).
    pub bytes: usize,
    /// Redacted JSON text, truncated at [`MAX_JSON`] bytes.
    pub json: String,
}

/// Bounded ring buffer of redacted JSON-RPC traffic.
#[derive(Default)]
pub struct TrafficRecorder {
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    ring: VecDeque<TrafficMessage>,
    newest: u64,
}

impl TrafficRecorder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record a raw JSON-RPC message value (secrets are redacted before storage).
    pub fn record_value(&self, direction: Direction, raw_bytes: usize, mut value: Value) {
        let method = value
            .get("method")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let id = value.get("id").cloned();
        let error = value.get("error").is_some_and(|e| !e.is_null());
        redact(&mut value);
        let serialized = serde_json::to_string(&value).unwrap_or_default();
        let json = clip(&serialized);
        self.push(direction, method, id, error, raw_bytes, json);
    }

    /// Record a non-JSON line received from stdout without storing raw content verbatim.
    pub fn record_raw_line(&self, direction: Direction, line: &str) {
        let bytes = line.len();
        let note = format!("[non-json output: {bytes} bytes redacted]");
        self.push(direction, None, None, false, bytes, note);
    }

    /// Record a pre-redacted diagnostic note (for example, dropped oversized line).
    pub fn record_note(&self, direction: Direction, raw_bytes: usize, note: String) {
        self.push(direction, None, None, false, raw_bytes, clip(&note));
    }

    fn push(
        &self,
        direction: Direction,
        method: Option<String>,
        id: Option<Value>,
        error: bool,
        bytes: usize,
        json: String,
    ) {
        let mut st = self.state.lock();
        st.newest = st.newest.saturating_add(1);
        let seq = st.newest;
        if st.ring.len() >= CAPACITY {
            st.ring.pop_front();
        }
        st.ring.push_back(TrafficMessage {
            seq,
            timestamp_ms: now_ms(),
            direction,
            method,
            id,
            error,
            bytes,
            json,
        });
    }

    /// Return all recorded messages with sequence number strictly greater than `since_seq`.
    pub fn since(&self, since_seq: u64) -> Vec<TrafficMessage> {
        let st = self.state.lock();
        st.ring
            .iter()
            .filter(|m| m.seq > since_seq)
            .cloned()
            .collect()
    }

    pub fn newest_seq(&self) -> u64 {
        self.state.lock().newest
    }
}

/// Recursively replaces secret values in `value` with [`REDACTED`].
pub fn redact(value: &mut Value) {
    match value {
        Value::Object(fields) => {
            for (key, val) in fields.iter_mut() {
                if val.is_null() {
                    continue;
                }
                if is_secret_key(key) {
                    *val = Value::String(REDACTED.to_owned());
                    continue;
                }
                if holds_pairs(key) {
                    hide_pair_values(val);
                }
                redact(val);
            }
        }
        Value::Array(items) => {
            for item in items {
                redact(item);
            }
        }
        _ => {}
    }
}

fn is_secret_key(key: &str) -> bool {
    let normalized: String = key
        .bytes()
        .filter(|b| !matches!(b, b'-' | b'_'))
        .map(|b| (b.to_ascii_lowercase()) as char)
        .collect();
    if SECRET_KEY_SUFFIXES
        .iter()
        .any(|suffix| normalized.ends_with(suffix))
    {
        return true;
    }
    key.split(['-', '_', '.']).any(|part| {
            let low = part.to_ascii_lowercase();
            SECRET_KEY_SUFFIXES.contains(&low.as_str())
        })
}

fn holds_pairs(key: &str) -> bool {
    key.eq_ignore_ascii_case("env") || key.eq_ignore_ascii_case("headers")
}

fn hide_pair_values(value: &mut Value) {
    match value {
        Value::Object(map) => {
            for v in map.values_mut().filter(|v| !v.is_null()) {
                *v = Value::String(REDACTED.to_owned());
            }
        }
        Value::Array(items) => {
            for v in items
                .iter_mut()
                .filter_map(|item| item.get_mut("value"))
                .filter(|v| !v.is_null())
            {
                *v = Value::String(REDACTED.to_owned());
            }
        }
        _ => {}
    }
}

fn clip(text: &str) -> String {
    if text.len() <= MAX_JSON {
        return text.to_owned();
    }
    let mut end = MAX_JSON;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut clipped = String::with_capacity(end + 48);
    clipped.push_str(&text[..end]);
    let _ = write!(clipped, " … [truncated: {} bytes]", text.len());
    clipped
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn redacts_secret_keys_and_env_headers() {
        let mut msg = json!({
            "method": "authenticate",
            "params": {
                "apiKey": "sk-123",
                "_meta": { "api-key": { "apiKey": "sk-456" } },
                "headers": { "X-Custom": "secret-val", "Empty": null },
                "env": [
                    { "name": "FOO", "value": "bar" },
                    { "name": "BAZ", "value": null }
                ],
                "nested": { "access_token": "tok", "ok": "visible" }
            }
        });
        redact(&mut msg);
        assert_eq!(msg["params"]["apiKey"], REDACTED);
        assert_eq!(msg["params"]["_meta"]["api-key"], REDACTED);
        assert_eq!(msg["params"]["headers"]["X-Custom"], REDACTED);
        assert!(msg["params"]["headers"]["Empty"].is_null());
        assert_eq!(msg["params"]["env"][0]["value"], REDACTED);
        assert!(msg["params"]["env"][1]["value"].is_null());
        assert_eq!(msg["params"]["nested"]["access_token"], REDACTED);
        assert_eq!(msg["params"]["nested"]["ok"], "visible");
    }

    #[test]
    fn ring_buffer_bounds_and_queries_since() {
        let rec = TrafficRecorder::new();
        for i in 0..(CAPACITY + 5) {
            rec.record_value(Direction::Out, 10, json!({ "method": "ping", "i": i }));
        }
        assert_eq!(rec.newest_seq(), (CAPACITY + 5) as u64);
        let all = rec.since(0);
        assert_eq!(all.len(), CAPACITY);
        assert_eq!(all.first().unwrap().seq, 6);
        let tail = rec.since((CAPACITY + 3) as u64);
        assert_eq!(tail.len(), 2);
    }

    #[test]
    fn redacts_secret_suffixes_components_and_raw_lines() {
        let mut msg = json!({
            "params": {
                "service_token": "tok-1",
                "myPrivateKey": "pem",
                "dbPassphrase": "pw",
                "aws_credential": "cred",
                "awsCredentials": "creds",
                "token_value": "tok-2",
                "safe_label": "ok",
            }
        });
        redact(&mut msg);
        assert_eq!(msg["params"]["service_token"], REDACTED);
        assert_eq!(msg["params"]["myPrivateKey"], REDACTED);
        assert_eq!(msg["params"]["dbPassphrase"], REDACTED);
        assert_eq!(msg["params"]["aws_credential"], REDACTED);
        assert_eq!(msg["params"]["awsCredentials"], REDACTED);
        assert_eq!(msg["params"]["token_value"], REDACTED);
        assert_eq!(msg["params"]["safe_label"], "ok");

        let rec = TrafficRecorder::new();
        rec.record_raw_line(Direction::In, "Bearer super-secret-value");
        let entries = rec.since(0);
        assert_eq!(entries.len(), 1);
        assert!(!entries[0].json.contains("super-secret-value"));
        assert!(entries[0].json.contains("bytes redacted"));
    }

    #[test]
    fn clips_long_utf8_safely() {
        let text = "é".repeat(MAX_JSON);
        let out = clip(&text);
        assert!(out.contains("[truncated:"));
        assert!(out.len() < text.len());
    }
}
