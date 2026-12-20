//! Redacted JSON-RPC traffic ring buffer for ACP diagnostics.
//!
//! Keeps the last [`CAPACITY`] messages with secret values redacted and each
//! serialized JSON payload capped at [`MAX_JSON`] bytes.

use std::borrow::Cow;
use std::collections::VecDeque;
use std::time::{SystemTime, UNIX_EPOCH};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Maximum number of messages retained in the ring buffer.
pub const CAPACITY: usize = 2000;

/// Maximum serialized JSON length kept per recorded message (including truncation marker).
pub const MAX_JSON: usize = 64 * 1024;

/// Allowlisted ACP / JSON-RPC method names retained in diagnostics.
const KNOWN_METHODS: &[&str] = &[
    "initialize",
    "authenticate",
    "ping",
    "session/new",
    "session/load",
    "session/resume",
    "session/list",
    "session/fork",
    "session/close",
    "session/prompt",
    "session/cancel",
    "session/update",
    "session/request_permission",
    "session/set_mode",
    "session/set_config_option",
    "session/set_model",
    "_session/steering",
    "_session/rewind",
    "_session/rollback",
    "_session/compact",
];

/// Allowlisted `params.update.sessionUpdate` tags retained in diagnostics.
const KNOWN_SESSION_UPDATES: &[&str] = &[
    "agent_message_chunk",
    "agent_thought_chunk",
    "user_message_chunk",
    "tool_call",
    "tool_call_update",
    "plan",
    "available_commands_update",
    "current_mode_update",
    "config_option_update",
    "subagent_spawned",
    "subagent_state_update",
    "session_info_update",
    "usage_update",
];

/// Allowlisted `result.stopReason` values retained in diagnostics.
const KNOWN_STOP_REASONS: &[&str] = &[
    "end_turn",
    "max_tokens",
    "max_turn_requests",
    "refusal",
    "cancelled",
];

/// Placeholder replacing redacted secret values.
pub const REDACTED: &str = "<redacted>";

/// Secret key substrings matched as components or suffixes after normalizing
/// ASCII case and stripping `-` / `_`.
const SECRET_KEY_SUFFIXES: &[&str] = &[
    "apikey",
    "token",
    "password",
    "passwd",
    "secret",
    "privatekey",
    "passphrase",
    "authorization",
    "cookie",
    "credential",
    "credentials",
];

/// Free-form content keys excluded from the diagnostics traffic cache so raw
/// prompts, tool inputs/outputs, commands, and diffs are never retained.
const SENSITIVE_CONTENT_KEYS: &[&str] = &[
    "prompt",
    "text",
    "content",
    "rawinput",
    "rawoutput",
    "input",
    "output",
    "command",
    "cmd",
    "args",
    "arguments",
    "stdin",
    "stdout",
    "stderr",
    "diff",
    "patch",
    "oldtext",
    "newtext",
    "data",
    "body",
    "thinking",
    "task",
    "title",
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

    /// Record a JSON-RPC message using an allowlist of safe protocol metadata.
    ///
    /// Free-form strings, arbitrary payload keys, `error.message`, `error.data`,
    /// unrecognized method names, and non-numeric IDs are omitted rather than
    /// pattern-scrubbed so echoed credentials can never enter the diagnostics ring.
    pub fn record_value(&self, direction: Direction, raw_bytes: usize, value: Value) {
        let obj = value.as_object();
        let raw_method = obj.and_then(|m| m.get("method")).and_then(Value::as_str);
        let method = raw_method.and_then(|m| KNOWN_METHODS.iter().copied().find(|k| *k == m).map(str::to_owned));
        let id = match obj.and_then(|m| m.get("id")) {
            Some(Value::Null) => Some(Value::Null),
            Some(Value::Number(n)) => Some(Value::Number(n.clone())),
            Some(_) => Some(Value::String(REDACTED.to_owned())),
            None => None,
        };
        let has_result = obj.is_some_and(|m| m.contains_key("result"));
        let has_error = obj.is_some_and(|m| m.contains_key("error"));
        let error = obj
            .and_then(|m| m.get("error"))
            .is_some_and(|e| !e.is_null());
        let error_code = obj
            .and_then(|m| m.get("error"))
            .and_then(Value::as_object)
            .and_then(|e| e.get("code"))
            .and_then(Value::as_i64);

        let kind = match (raw_method.is_some(), obj.and_then(|m| m.get("id")).is_some_and(|v| !v.is_null()), has_result || has_error) {
            (true, true, _) => "request",
            (true, false, _) => "notification",
            (false, _, true) => "response",
            _ => "message",
        };

        let mut summary = serde_json::Map::new();
        summary.insert("direction".into(), Value::String(direction.as_str().into()));
        summary.insert("kind".into(), Value::String(kind.into()));
        summary.insert("bytes".into(), Value::from(raw_bytes));
        if obj.and_then(|m| m.get("jsonrpc")).and_then(Value::as_str) == Some("2.0") {
            summary.insert("jsonrpc".into(), Value::String("2.0".into()));
        }
        if let Some(m) = &method {
            summary.insert("method".into(), Value::String(m.clone()));
        } else if raw_method.is_some() {
            summary.insert("method".into(), Value::String("<unknown>".into()));
        }
        if let Some(id_val) = &id {
            summary.insert("id".into(), id_val.clone());
        }
        if has_result {
            summary.insert("hasResult".into(), Value::Bool(true));
        }
        if has_error {
            summary.insert("hasError".into(), Value::Bool(true));
        }
        if let Some(code) = error_code {
            summary.insert("errorCode".into(), Value::from(code));
        }
        if let Some(update) = obj
            .and_then(|m| m.get("params"))
            .and_then(|p| p.get("update"))
            .and_then(|u| u.get("sessionUpdate"))
            .and_then(Value::as_str)
            .and_then(|u| KNOWN_SESSION_UPDATES.iter().copied().find(|k| *k == u))
        {
            summary.insert("sessionUpdate".into(), Value::String(update.into()));
        }
        if let Some(reason) = obj
            .and_then(|m| m.get("result"))
            .and_then(|r| r.get("stopReason"))
            .and_then(Value::as_str)
            .and_then(|r| KNOWN_STOP_REASONS.iter().copied().find(|k| *k == r))
        {
            summary.insert("stopReason".into(), Value::String(reason.into()));
        }

        let serialized = serde_json::to_string(&Value::Object(summary)).unwrap_or_default();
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
        self.push(
            direction,
            None,
            None,
            false,
            raw_bytes,
            clip(&scrub_freeform_secrets(&note)),
        );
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

/// Recursively replaces secret values and free-form payload fields in `value` with [`REDACTED`].
pub fn redact(value: &mut Value) {
    match value {
        Value::Object(fields) => {
            for (key, val) in fields.iter_mut() {
                if val.is_null() {
                    continue;
                }
                if is_secret_key(key) || is_sensitive_content_key(key) {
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
        Value::String(s) => {
            if let Cow::Owned(cleaned) = scrub_freeform_secrets(s) {
                *s = cleaned;
            }
        }
        _ => {}
    }
}

fn normalize_key(key: &str) -> String {
    key.bytes()
        .filter(|b| !matches!(b, b'-' | b'_'))
        .map(|b| (b.to_ascii_lowercase()) as char)
        .collect()
}

fn is_secret_key(key: &str) -> bool {
    let normalized = normalize_key(key);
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

fn is_sensitive_content_key(key: &str) -> bool {
    let normalized = normalize_key(key);
    SENSITIVE_CONTENT_KEYS.contains(&normalized.as_str())
}

fn scrub_freeform_secrets(input: &str) -> Cow<'_, str> {
    let mut out = input.to_owned();
    let mut changed = false;

    if let Some(redacted) = scrub_pem_blocks(&out) {
        out = redacted;
        changed = true;
    }
    if let Some(redacted) = scrub_auth_schemes(&out) {
        out = redacted;
        changed = true;
    }
    if let Some(redacted) = scrub_url_userinfo(&out) {
        out = redacted;
        changed = true;
    }
    if let Some(redacted) = scrub_token_prefixes(&out) {
        out = redacted;
        changed = true;
    }
    if let Some(redacted) = scrub_kv_secrets(&out) {
        out = redacted;
        changed = true;
    }

    if changed {
        Cow::Owned(out)
    } else {
        Cow::Borrowed(input)
    }
}

fn is_token_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'/' | b'+' | b'=')
}

fn scrub_pem_blocks(s: &str) -> Option<String> {
    let marker = "-----BEGIN ";
    let mut pos = s.find(marker)?;
    let mut out = String::with_capacity(s.len());
    let mut cursor = 0;
    loop {
        out.push_str(&s[cursor..pos]);
        out.push_str(REDACTED);
        let rest = &s[pos..];
        if let Some(end_idx) = rest.find("-----END ") {
            let after_end = &rest[end_idx..];
            let block_end = after_end
                .find("-----")
                .and_then(|i| after_end[i + 5..].find("-----").map(|j| i + 5 + j + 5))
                .unwrap_or(after_end.len());
            cursor = pos + end_idx + block_end;
        } else {
            cursor = s.len();
        }
        match s[cursor..].find(marker) {
            Some(rel) => pos = cursor + rel,
            None => break,
        }
    }
    out.push_str(&s[cursor..]);
    Some(out)
}

fn scrub_auth_schemes(s: &str) -> Option<String> {
    let mut out = String::new();
    let mut cursor = 0;
    let mut changed = false;
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let matched = ["bearer ", "basic "]
            .iter()
            .find(|scheme| {
                i + scheme.len() <= bytes.len()
                    && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric())
                    && bytes[i..i + scheme.len()].eq_ignore_ascii_case(scheme.as_bytes())
            })
            .copied();
        if let Some(scheme) = matched {
            let val_start = i + scheme.len();
            let mut val_end = val_start;
            while val_end < bytes.len() && is_token_byte(bytes[val_end]) {
                val_end += 1;
            }
            if val_end > val_start && &s[val_start..val_end] != REDACTED {
                out.push_str(&s[cursor..val_start]);
                out.push_str(REDACTED);
                cursor = val_end;
                i = val_end;
                changed = true;
                continue;
            }
        }
        // Advance to next char boundary.
        let ch = s[i..].chars().next().map_or(1, char::len_utf8);
        i += ch;
    }
    if !changed {
        return None;
    }
    out.push_str(&s[cursor..]);
    Some(out)
}

fn scrub_url_userinfo(s: &str) -> Option<String> {
    let mut out = String::new();
    let mut cursor = 0;
    let mut changed = false;
    let mut search = 0;
    while let Some(rel) = s[search..].find("://") {
        let after_scheme = search + rel + 3;
        let rest = &s[after_scheme..];
        let auth_end = rest
            .find(['/', '?', '#', ' ', '\t', '\n', '\r', '"', '\''])
            .unwrap_or(rest.len());
        let authority = &rest[..auth_end];
        if let Some(at) = authority.rfind('@') {
            let userinfo = &authority[..at];
            if !userinfo.is_empty() && userinfo != REDACTED {
                out.push_str(&s[cursor..after_scheme]);
                out.push_str(REDACTED);
                cursor = after_scheme + at;
                changed = true;
            }
        }
        search = after_scheme + auth_end;
    }
    if !changed {
        return None;
    }
    out.push_str(&s[cursor..]);
    Some(out)
}

fn scrub_token_prefixes(s: &str) -> Option<String> {
    const PREFIXES: &[&str] = &[
        "github_pat_",
        "ghp_",
        "gho_",
        "ghu_",
        "ghs_",
        "ghr_",
        "glpat-",
        "xoxb-",
        "xoxp-",
        "xoxa-",
        "xoxr-",
        "sk-",
        "AKIA",
        "ASIA",
        "AIza",
        "npm_",
        "pypi-",
    ];
    let bytes = s.as_bytes();
    let mut out = String::new();
    let mut cursor = 0;
    let mut changed = false;
    let mut i = 0;
    while i < bytes.len() {
        let prev_ok = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
        if prev_ok
            && let Some(prefix) = PREFIXES
                .iter()
                .find(|p| s[i..].starts_with(**p))
                .copied()
        {
            let tail_start = i + prefix.len();
            let mut tail_end = tail_start;
            while tail_end < bytes.len()
                && (bytes[tail_end].is_ascii_alphanumeric()
                    || matches!(bytes[tail_end], b'-' | b'_'))
            {
                tail_end += 1;
            }
            if tail_end - tail_start >= 8 {
                out.push_str(&s[cursor..i]);
                out.push_str(REDACTED);
                cursor = tail_end;
                i = tail_end;
                changed = true;
                continue;
            }
        }
        let ch = s[i..].chars().next().map_or(1, char::len_utf8);
        i += ch;
    }
    if !changed {
        return None;
    }
    out.push_str(&s[cursor..]);
    Some(out)
}

fn scrub_kv_secrets(s: &str) -> Option<String> {
    const KEYS: &[&str] = &[
        "password",
        "passwd",
        "passphrase",
        "api_key",
        "apikey",
        "secret",
        "token",
    ];
    let bytes = s.as_bytes();
    let mut out = String::new();
    let mut cursor = 0;
    let mut changed = false;
    let mut i = 0;
    while i < bytes.len() {
        let prev_ok = i == 0 || (!bytes[i - 1].is_ascii_alphanumeric() && bytes[i - 1] != b'_');
        if prev_ok
            && let Some(key) = KEYS
                .iter()
                .find(|k| {
                    i + k.len() < bytes.len()
                        && bytes[i..i + k.len()].eq_ignore_ascii_case(k.as_bytes())
                })
                .copied()
        {
            let sep_idx = i + key.len();
            let sep = bytes[sep_idx];
            if sep == b'=' || sep == b':' {
                let mut val_start = sep_idx + 1;
                if sep == b':' {
                    while val_start < bytes.len() && bytes[val_start] == b' ' {
                        val_start += 1;
                    }
                }
                let mut val_end = val_start;
                while val_end < bytes.len()
                    && !matches!(bytes[val_end], b' ' | b'\t' | b'\r' | b'\n' | b'&' | b';' | b'"' | b'\'')
                {
                    val_end += 1;
                }
                if val_end > val_start && &s[val_start..val_end] != REDACTED {
                    out.push_str(&s[cursor..val_start]);
                    out.push_str(REDACTED);
                    cursor = val_end;
                    i = val_end;
                    changed = true;
                    continue;
                }
            }
        }
        let ch = s[i..].chars().next().map_or(1, char::len_utf8);
        i += ch;
    }
    if !changed {
        return None;
    }
    out.push_str(&s[cursor..]);
    Some(out)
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
    clip_to(text, MAX_JSON)
}

fn clip_to(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let suffix = format!(" … [truncated: {} bytes]", text.len());
    if suffix.len() >= max_bytes {
        let mut end = max_bytes;
        while end > 0 && !suffix.is_char_boundary(end) {
            end -= 1;
        }
        return suffix[..end].to_owned();
    }
    let mut end = max_bytes - suffix.len();
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut clipped = String::with_capacity(end + suffix.len());
    clipped.push_str(&text[..end]);
    clipped.push_str(&suffix);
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
        assert!(out.len() <= MAX_JSON);
        assert!(clip_to(&text, 10).len() <= 10);
    }

    #[test]
    fn allowlist_summary_excludes_freeform_strings_and_error_text() {
        let rec = TrafficRecorder::new();
        let big_method = "m".repeat(10_000);
        let big_id = "i".repeat(10_000);
        rec.record_value(
            Direction::In,
            30_000,
            json!({
                "jsonrpc": "2.0",
                "method": big_method,
                "id": big_id,
                "params": {
                    "prompt": [{ "type": "text", "text": "paste sk-1234567890abcdef" }],
                    "rawInput": { "command": "curl -H 'Authorization: Bearer topsecret'" },
                    "diff": "+secret line",
                    "note": "auth failed with Bearer abc123456 and https://user:pw@example.com/x",
                    "pem": "-----BEGIN PRIVATE KEY-----\nMIIE...\n-----END PRIVATE KEY-----",
                    "inline": "password=my-db-pass",
                    "prefixed": "ghp_1234567890abcdef",
                    "arbitraryKeySecret": "plain-value"
                }
            }),
        );
        let entry = rec.since(0).pop().unwrap();
        assert_eq!(entry.method, None);
        assert_eq!(entry.id, Some(Value::String(REDACTED.to_owned())));
        for leaked in [
            "sk-1234567890abcdef",
            "topsecret",
            "+secret line",
            "abc123456",
            "user:pw",
            "MIIE",
            "my-db-pass",
            "ghp_1234567890abcdef",
            "arbitraryKeySecret",
            "plain-value",
            "mmm",
            "iii",
        ] {
            assert!(
                !entry.json.contains(leaked),
                "traffic cache leaked {leaked:?}: {}",
                entry.json
            );
        }

        // Echoed quoted credential in error.message must never enter TrafficMessage.
        rec.record_value(
            Direction::In,
            128,
            json!({
                "jsonrpc": "2.0",
                "id": 42,
                "error": {
                    "code": -32000,
                    "message": "bad auth password=\"quoted-super-secret\"",
                    "data": { "extra": "leak-in-data" }
                }
            }),
        );
        let err_entry = rec.since(1).pop().unwrap();
        assert!(err_entry.error);
        assert_eq!(err_entry.id, Some(json!(42)));
        assert!(err_entry.json.contains("\"errorCode\":-32000"));
        assert!(!err_entry.json.contains("quoted-super-secret"));
        assert!(!err_entry.json.contains("bad auth"));
        assert!(!err_entry.json.contains("leak-in-data"));

        // Recognized method & sessionUpdate / stopReason survive.
        rec.record_value(
            Direction::In,
            64,
            json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": { "update": { "sessionUpdate": "agent_message_chunk", "content": { "text": "private" } } }
            }),
        );
        let upd = rec.since(2).pop().unwrap();
        assert_eq!(upd.method.as_deref(), Some("session/update"));
        assert!(upd.json.contains("\"sessionUpdate\":\"agent_message_chunk\""));
        assert!(!upd.json.contains("private"));

        // Non-scalar id is redacted instead of cloning arbitrary payloads.
        rec.record_value(
            Direction::In,
            64,
            json!({ "jsonrpc": "2.0", "id": { "secret": "hidden" }, "result": { "stopReason": "end_turn" } }),
        );
        let last = rec.since(3).pop().unwrap();
        assert_eq!(last.id, Some(Value::String(REDACTED.to_owned())));
        assert!(last.json.contains("\"stopReason\":\"end_turn\""));
        assert!(!last.json.contains("hidden"));
    }

    #[test]
    fn scrubbers_handle_multibyte_utf8_at_probe_boundaries() {
        // Place multibyte characters so fixed-length ASCII scheme / key probes land mid-codepoint.
        let mut msg = json!({
            "a": "b12345é",
            "b": "b1234é",
            "c": "p123456éx",
            "d": "t123éx",
            "e": "bearer cafe_tok",
            "f": "password=sécüré",
            "g": "b\u{00e9}arer",
            "h": "passw\u{00f6}rd=1"
        });
        redact(&mut msg);
        assert_eq!(msg["a"], "b12345é");
        assert_eq!(msg["b"], "b1234é");
        assert_eq!(msg["c"], "p123456éx");
        assert_eq!(msg["d"], "t123éx");
        assert_eq!(msg["e"], format!("bearer {REDACTED}"));
        assert_eq!(msg["f"], format!("password={REDACTED}"));
        assert_eq!(msg["g"], "b\u{00e9}arer");
        assert_eq!(msg["h"], "passw\u{00f6}rd=1");
    }
}
