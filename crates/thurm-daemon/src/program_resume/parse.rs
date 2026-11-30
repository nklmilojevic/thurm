//! OSC 7577 report parsing, MAC/time authentication, and field validation.

use std::collections::HashSet;

use base64::Engine;
use base64::alphabet::STANDARD;
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};

use super::*;

/// Keys implemented by this terminal (used to evaluate `need=`).
pub(super) const KNOWN_KEYS: &[&str] = &["pid", "time", "mac", "argv", "cwd", "clear", "need"];

/// Standard base64 decoders: padding is optional, but when present it MUST be canonical (per spec).
const BASE64_STD_CANONICAL: GeneralPurpose = GeneralPurpose::new(
    &STANDARD,
    GeneralPurposeConfig::new()
        .with_decode_padding_mode(DecodePaddingMode::RequireCanonical)
        .with_decode_allow_trailing_bits(false),
);
const BASE64_STD_NO_PAD: GeneralPurpose = GeneralPurpose::new(
    &STANDARD,
    GeneralPurposeConfig::new()
        .with_decode_padding_mode(DecodePaddingMode::RequireNone)
        .with_decode_allow_trailing_bits(false),
);

fn decode_hex_32(hex: &[u8]) -> Option<[u8; 32]> {
    if hex.len() != 64 {
        return None;
    }
    let nibble = |b: u8| -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            _ => None,
        }
    };
    let mut out = [0u8; 32];
    for (i, pair) in hex.as_chunks::<2>().0.iter().enumerate() {
        out[i] = (nibble(pair[0])? << 4) | nibble(pair[1])?;
    }
    Some(out)
}

fn is_pos_int(bytes: &[u8]) -> bool {
    !bytes.is_empty() && matches!(bytes[0], b'1'..=b'9') && bytes.iter().all(u8::is_ascii_digit)
}

fn parse_pos_u64(bytes: &[u8]) -> Option<u64> {
    if !is_pos_int(bytes) {
        return None;
    }
    std::str::from_utf8(bytes).ok()?.parse().ok()
}

fn parse_usable_pid(bytes: &[u8]) -> Option<u32> {
    let n = parse_pos_u64(bytes)?;
    (n <= i32::MAX as u64).then_some(n as u32)
}

fn is_valid_key(bytes: &[u8]) -> bool {
    !bytes.is_empty() && bytes.iter().all(|b| b.is_ascii_lowercase())
}

fn is_valid_value(bytes: &[u8]) -> bool {
    bytes.iter().all(|b| {
        b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b',' | b'+' | b'/' | b'=' | b'-')
    })
}

pub(super) fn has_control_char(s: &str) -> bool {
    s.chars().any(has_control_char_char)
}

fn decode_b64_text(raw: &[u8]) -> Option<String> {
    let engine = if raw.contains(&b'=') {
        &BASE64_STD_CANONICAL
    } else {
        &BASE64_STD_NO_PAD
    };
    let bytes = engine.decode(raw).ok()?;
    let s = String::from_utf8(bytes).ok()?;
    if has_control_char(&s) {
        return None;
    }
    Some(s)
}

pub(super) fn has_control_char_char(c: char) -> bool {
    matches!(c, '\u{0000}'..='\u{001F}' | '\u{007F}'..='\u{009F}')
}

pub(super) fn is_invisible_format(c: char) -> bool {
    matches!(
        c,
        '\u{00AD}'
            | '\u{061C}'
            | '\u{180E}'
            | '\u{200B}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{2064}'
            | '\u{2066}'..='\u{2069}'
            | '\u{FEFF}'
            | '\u{FFF9}'..='\u{FFFB}'
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReportKind {
    Set {
        argv: Vec<String>,
        cwd: Option<String>,
    },
    Clear,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedReport {
    pub pid: u32,
    pub time: u64,
    pub kind: ReportKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParseOutcome {
    /// Failed `mac`, `time`, reserved `?`, or older timestamp than last accepted for `pid`.
    /// MUST have no effect on existing records.
    Ignore,
    /// Passed `mac` and `time`, but failed strict validation or limits.
    /// MUST remove all records for `pid` (if a usable `pid` was present).
    Reject {
        pid: Option<u32>,
        reason: &'static str,
    },
    /// Validated report.
    Accept(ParsedReport),
}

/// Parses and authenticates one OSC 7577 report body (everything after `7577;`).
///
/// Follows the spec's exact check order:
/// 1. `?` reserved query -> Ignore
/// 2. Trailing `:mac=<64 lowercase hex>` constant-time SHA-256 verification -> Ignore on fail
/// 3. `time` presence, format, and `±TIME_WINDOW_SECS` clock window -> Ignore on fail
/// 4. Monotonic `time` check against `last_accepted_time` for the same `pid` -> Ignore if older
/// 5. Strict syntax, limits, `need`, base64, UTF-8, control chars, `argv` XOR `clear` -> Reject
pub fn parse_report(
    body: &[u8],
    total_len: usize,
    token: &str,
    now_secs: u64,
    last_accepted_time: impl Fn(u32) -> Option<u64>,
) -> ParseOutcome {
    if body == b"?" {
        return ParseOutcome::Ignore;
    }

    // Step 1: trailing `:mac=<64 lowercase hex>` verified BEFORE anything else.
    const MAC_MARKER: &[u8] = b":mac=";
    let Some(mac_pos) = body.len().checked_sub(MAC_MARKER.len() + 64) else {
        return ParseOutcome::Ignore;
    };
    if mac_pos == 0 || &body[mac_pos..mac_pos + MAC_MARKER.len()] != MAC_MARKER {
        return ParseOutcome::Ignore;
    }
    let prefix = &body[..mac_pos];
    let mac_hex = &body[mac_pos + MAC_MARKER.len()..];
    let Some(expected_mac) = decode_hex_32(mac_hex) else {
        return ParseOutcome::Ignore;
    };
    let actual_mac = compute_mac(prefix, token);
    if !ct_eq(&actual_mac, &expected_mac) {
        return ParseOutcome::Ignore;
    }

    // Step 2: verify `time` BEFORE rejecting anything.
    let mut found_time: Option<u64> = None;
    let mut pid_count = 0usize;
    let mut usable_pid: Option<u32> = None;
    for pair in prefix.split(|&b| b == b':') {
        if let Some(eq) = pair.iter().position(|&b| b == b'=') {
            let k = &pair[..eq];
            let v = &pair[eq + 1..];
            if k == b"time" {
                let Some(t) = parse_pos_u64(v) else {
                    return ParseOutcome::Ignore;
                };
                if now_secs.abs_diff(t) > TIME_WINDOW_SECS {
                    return ParseOutcome::Ignore;
                }
                found_time = Some(t);
            } else if k == b"pid" {
                pid_count += 1;
                if pid_count == 1 {
                    usable_pid = parse_usable_pid(v);
                } else {
                    usable_pid = None;
                }
            }
        }
    }
    let Some(report_time) = found_time else {
        return ParseOutcome::Ignore;
    };

    // Step 3: monotonic time per pid (strictly earlier is ignored, equal is allowed).
    if let Some(pid) = usable_pid
        && let Some(prev) = last_accepted_time(pid)
        && report_time < prev
    {
        return ParseOutcome::Ignore;
    }

    // From here on, `mac` and `time` passed: any violation is a Reject (clearing `usable_pid`).
    let reject = |reason: &'static str| ParseOutcome::Reject {
        pid: usable_pid,
        reason,
    };

    if total_len > MAX_REPORT_BYTES {
        return reject("report exceeds length limit");
    }

    let mut seen: HashSet<&[u8]> = HashSet::new();
    let mut raw_argv: Option<&[u8]> = None;
    let mut raw_cwd: Option<&[u8]> = None;
    let mut raw_clear: Option<&[u8]> = None;
    let mut raw_need: Option<&[u8]> = None;
    let mut has_pid = false;

    for pair in prefix.split(|&b| b == b':') {
        let Some(eq) = pair.iter().position(|&b| b == b'=') else {
            return reject("malformed pair");
        };
        let k = &pair[..eq];
        let v = &pair[eq + 1..];
        if !is_valid_key(k) || !is_valid_value(v) {
            return reject("invalid key or value character");
        }
        if k == b"mac" || !seen.insert(k) {
            return reject("duplicate key");
        }
        match k {
            b"pid" => {
                if parse_usable_pid(v).is_none() {
                    return reject("invalid pid");
                }
                has_pid = true;
            }
            b"time" => {} // Already checked above.
            b"argv" => raw_argv = Some(v),
            b"cwd" => raw_cwd = Some(v),
            b"clear" => raw_clear = Some(v),
            b"need" => raw_need = Some(v),
            _ => {} // Unknown keys are ignored unless listed in `need`.
        }
    }

    if !has_pid {
        return reject("missing pid");
    }
    let Some(pid) = usable_pid else {
        return reject("invalid pid");
    };

    if let Some(need) = raw_need {
        if need.is_empty() {
            return reject("empty need");
        }
        for req in need.split(|&b| b == b',') {
            if !is_valid_key(req) {
                return reject("invalid key in need");
            }
            let Ok(name) = std::str::from_utf8(req) else {
                return reject("invalid key in need");
            };
            if !KNOWN_KEYS.contains(&name) {
                return reject("unsupported key in need");
            }
        }
    }

    // Validate `cwd` if present (even alongside `clear`).
    let cwd = match raw_cwd {
        Some(raw) => {
            let Some(decoded) = decode_b64_text(raw) else {
                return reject("invalid base64 or utf-8 in cwd");
            };
            if !is_valid_cwd(&decoded) {
                return reject("cwd must be an absolute path");
            }
            Some(decoded)
        }
        None => None,
    };

    match (raw_argv, raw_clear) {
        (Some(_), Some(_)) | (None, None) => reject("must specify exactly one of argv or clear"),
        (None, Some(c)) => {
            if c != b"1" {
                return reject("clear must be 1");
            }
            ParseOutcome::Accept(ParsedReport {
                pid,
                time: report_time,
                kind: ReportKind::Clear,
            })
        }
        (Some(raw), None) => {
            if raw.is_empty() {
                return reject("empty argv");
            }
            let mut argv = Vec::new();
            for (idx, elem) in raw.split(|&b| b == b',').enumerate() {
                if argv.len() >= MAX_ARGV {
                    return reject("too many argv elements");
                }
                if idx == 0 && elem.is_empty() {
                    return reject("empty program name");
                }
                let Some(decoded) = decode_b64_text(elem) else {
                    return reject("invalid base64 or utf-8 in argv");
                };
                if idx == 0 && !is_valid_program(&decoded) {
                    return reject("invalid program name in argv[0]");
                }
                argv.push(decoded);
            }
            ParseOutcome::Accept(ParsedReport {
                pid,
                time: report_time,
                kind: ReportKind::Set { argv, cwd },
            })
        }
    }
}
