//! Secret redaction, interactive password-prompt detection, and stateful VT SGR-8 (`conceal`)
//! byte-stream masking.
//!
//! All items in this module are pure Rust and `wasm32`-clean (no filesystem or `libc` I/O).

use std::borrow::Cow;
use std::sync::OnceLock;

use regex::Regex;

/// Replacement placeholder emitted for all redacted secrets.
pub const REDACTED: &str = "[REDACTED]";

const MAX_CSI_BUF: usize = 256;
const MAX_CTRL_STRING_BYTES: usize = 8 * 1024 * 1024;

fn secret_rules() -> &'static [(Regex, &'static str)] {
    static RULES: OnceLock<Vec<(Regex, &'static str)>> = OnceLock::new();
    RULES.get_or_init(|| {
        let specs: &[(&str, &str)] = &[
            // Multi-line PEM private key blocks (matched before single-line token rules).
            (
                r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----[\s\S]*?(?:-----END [A-Z0-9 ]*PRIVATE KEY-----|$)",
                REDACTED,
            ),
            // URLs with embedded user:password@ credentials.
            (
                r"(?i)(https?|postgres(?:ql)?|mysql|redis|amqps?|mongodb(?:\+srv)?)://[^/\s:@]+:[^/\s@]+@",
                "${1}://[REDACTED]@",
            ),
            // Authorization / X-API-Key HTTP headers.
            (r"(?i)\b(Authorization\s*:\s*)[^\r\n]+", "${1}[REDACTED]"),
            (r#"(?i)\b(X-API-Key\s*:\s*)[^\s"']+"#, "${1}[REDACTED]"),
            // Bearer auth tokens (`Basic` tokens are handled by `redact_basic_tokens` below).
            (
                r"(?i)\b(Bearer\s+)[A-Za-z0-9._~+/=-]{4,}",
                "${1}[REDACTED]",
            ),
            // Known API / provider token prefixes.
            (r"\bsk-(?:ant-|proj-)?[A-Za-z0-9_-]{16,}", REDACTED),
            (r"\bgh[pousr]_[A-Za-z0-9_]{20,}", REDACTED),
            (r"\bgithub_pat_[A-Za-z0-9_]{20,}", REDACTED),
            (r"\bglpat-[A-Za-z0-9_-]{16,}", REDACTED),
            (r"\bxox[baprs]-[A-Za-z0-9-]{10,}", REDACTED),
            (r"\b(?:AKIA|ASIA)[0-9A-Z]{16}\b", REDACTED),
            (r"\bAIza[0-9A-Za-z_-]{30,}", REDACTED),
            (r"\bhf_[A-Za-z0-9]{20,}", REDACTED),
            (r"\bnpm_[A-Za-z0-9]{20,}", REDACTED),
            (r"\bpypi-[A-Za-z0-9_-]{20,}", REDACTED),
            // JWTs (header.payload.signature).
            (
                r"\beyJ[A-Za-z0-9_-]{10,}\.eyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}",
                REDACTED,
            ),
            // Sensitive environment variables and key/value assignments, preserving the key name.
            (
                r#"(?i)\b([A-Z0-9_]*(?:OPENAI_API_KEY|ANTHROPIC_API_KEY|AWS_SECRET_ACCESS_KEY|API_KEY|SECRET_KEY|ACCESS_KEY|AUTH_TOKEN|ACCESS_TOKEN|REFRESH_TOKEN|PASSWORD|PASSWD|PRIVATE_KEY|GITHUB_TOKEN|GH_TOKEN))(["']?\s*[:=]\s*)(?:"[^"\r\n]+"|'[^'\r\n]+'|[^\s"';,#]+)"#,
                "${1}${2}[REDACTED]",
            ),
        ];
        specs
            .iter()
            .map(|(pat, rep)| (Regex::new(pat).expect("valid secret redaction regex"), *rep))
            .collect()
    })
}

fn basic_auth_rule() -> &'static Regex {
    static BASIC: OnceLock<Regex> = OnceLock::new();
    BASIC.get_or_init(|| {
        Regex::new(r"\b(Basic\s+)([A-Za-z0-9+/=_-]{8,})").expect("valid basic auth regex")
    })
}

fn looks_like_basic_token(tok: &str) -> bool {
    if tok.len() < 8
        || !tok
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'='))
    {
        return false;
    }
    let pad = tok.bytes().rev().take_while(|&b| b == b'=').count();
    if pad > 2 {
        return false;
    }
    let body = &tok[..tok.len() - pad];
    if body.contains('=') {
        return false;
    }
    // 1. Valid `=`/`==` Base64 padding (total length divisible by 4).
    if pad >= 1 && tok.len().is_multiple_of(4) {
        return true;
    }
    // 2. Contains Base64 digits or symbols (`0-9`, `+`, `/`).
    if body
        .bytes()
        .any(|b| b.is_ascii_digit() || b == b'+' || b == b'/')
    {
        return true;
    }
    // 3. Pure-alphabetic unpadded Base64: length >= 8, divisible by 4, and mixed case `[a-z][A-Z]`.
    pad == 0
        && tok.len().is_multiple_of(4)
        && body
            .as_bytes()
            .windows(2)
            .any(|w| w[0].is_ascii_lowercase() && w[1].is_ascii_uppercase())
}

fn redact_basic_tokens<'a>(input: &'a str) -> Cow<'a, str> {
    let re = basic_auth_rule();
    let mut out: Option<String> = None;
    let mut last = 0;
    for caps in re.captures_iter(input) {
        let Some(full) = caps.get(0) else {
            continue;
        };
        let Some(prefix) = caps.get(1) else {
            continue;
        };
        let Some(tok) = caps.get(2) else {
            continue;
        };
        if !looks_like_basic_token(tok.as_str()) {
            continue;
        }
        let buf = out.get_or_insert_with(|| String::with_capacity(input.len()));
        buf.push_str(&input[last..full.start()]);
        buf.push_str(prefix.as_str());
        buf.push_str(REDACTED);
        last = full.end();
    }
    match out {
        Some(mut buf) => {
            buf.push_str(&input[last..]);
            Cow::Owned(buf)
        }
        None => Cow::Borrowed(input),
    }
}

/// Redacts common API keys, tokens, JWTs, PEM private keys, URL userinfo, HTTP auth headers,
/// and sensitive env/config assignments from `input`.
pub fn redact_secrets(input: &str) -> String {
    let mut out: Cow<'_, str> = Cow::Borrowed(input);
    for (re, rep) in secret_rules() {
        if let Cow::Owned(replaced) = re.replace_all(&out, *rep) {
            out = Cow::Owned(replaced);
        }
    }
    if let Cow::Owned(replaced) = redact_basic_tokens(&out) {
        out = Cow::Owned(replaced);
    }
    out.into_owned()
}

/// Strips VT/ANSI escape sequences (CSI, OSC, DCS/APC/PM/SOS, and 2-byte ESC sequences) so
/// interactive prompt heuristics inspect visible text only.
fn strip_ansi_escapes(text: &str) -> String {
    #[derive(Clone, Copy)]
    enum State {
        Ground,
        Esc,
        EscIntermediate,
        Csi,
        CtrlString,
        CtrlStringEsc,
    }

    let mut out = Vec::with_capacity(text.len());
    let mut state = State::Ground;
    for &b in text.as_bytes() {
        match state {
            State::Ground => {
                if b == 0x1b {
                    state = State::Esc;
                } else {
                    out.push(b);
                }
            }
            State::Esc => match b {
                b'[' => state = State::Csi,
                b']' | b'P' | b'_' | b'^' | b'X' => state = State::CtrlString,
                0x20..=0x2f => state = State::EscIntermediate,
                0x1b => state = State::Esc,
                _ => state = State::Ground,
            },
            State::EscIntermediate => {
                if (0x30..=0x7e).contains(&b) {
                    state = State::Ground;
                } else if b == 0x1b {
                    state = State::Esc;
                } else if b == 0x18 || b == 0x1a {
                    state = State::Ground;
                }
            }
            State::Csi => {
                if (0x40..=0x7e).contains(&b) || b == 0x18 || b == 0x1a {
                    state = State::Ground;
                } else if b == 0x1b {
                    state = State::Esc;
                }
            }
            State::CtrlString => {
                if b == 0x07 || b == 0x18 || b == 0x1a {
                    state = State::Ground;
                } else if b == 0x1b {
                    state = State::CtrlStringEsc;
                }
            }
            State::CtrlStringEsc => {
                if b == b'\\' {
                    state = State::Ground;
                } else {
                    state = match b {
                        b'[' => State::Csi,
                        b']' | b'P' | b'_' | b'^' | b'X' => State::CtrlString,
                        0x20..=0x2f => State::EscIntermediate,
                        0x1b => State::Esc,
                        _ => State::Ground,
                    };
                }
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn prompt_regexes() -> &'static (Regex, Regex) {
    static PROMPTS: OnceLock<(Regex, Regex)> = OnceLock::new();
    PROMPTS.get_or_init(|| {
        (
            Regex::new(
                r"(?i)(?:^|\b)(?:password|passphrase|pin|otp|2fa|verification code|secret(?:\s+key)?|token)(?:\s+for\s+[^\n]+)?\s*:\s*$",
            )
            .expect("valid prompt regex"),
            Regex::new(r"(?i)\[sudo\]\s+password\b").expect("valid sudo prompt regex"),
        )
    })
}

/// Returns `true` if the trailing non-empty lines of `text` (after stripping ANSI escapes) look
/// like an interactive password, passphrase, PIN, OTP, 2FA, or token prompt.
pub fn looks_like_password_prompt(text: &str) -> bool {
    let stripped = strip_ansi_escapes(text);
    let (general, sudo) = prompt_regexes();
    stripped
        .lines()
        .rev()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .take(3)
        .any(|line| general.is_match(line) || sudo.is_match(line))
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum FilterState {
    #[default]
    Ground,
    Esc,
    EscIntermediate,
    Csi,
    CtrlString,
    CtrlStringEsc,
}

/// Stateful VT byte-stream filter that replaces visible text rendered while SGR 8 (conceal /
/// hidden) is active with spaces (`' '`, one per UTF-8 codepoint), preserving VT escape sequences,
/// control strings (`OSC`/`DCS`/`APC`/`PM`/`SOS`), and `\r`/`\n`/`\t` framing across arbitrary
/// chunk boundaries.
#[derive(Clone, Debug, Default)]
pub struct Sgr8StreamFilter {
    state: FilterState,
    sgr8_active: bool,
    csi_buf: Vec<u8>,
    csi_overflow: bool,
    ctrl_len: usize,
    utf8_remaining: u8,
}

impl Sgr8StreamFilter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reset(&mut self) {
        self.state = FilterState::Ground;
        self.sgr8_active = false;
        self.csi_buf.clear();
        self.csi_overflow = false;
        self.ctrl_len = 0;
        self.utf8_remaining = 0;
    }

    pub fn is_sgr8_active(&self) -> bool {
        self.sgr8_active
    }

    pub fn filter(&mut self, input: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(input.len());
        for &b in input {
            self.step(b, &mut out);
        }
        out
    }

    fn step(&mut self, b: u8, out: &mut Vec<u8>) {
        match self.state {
            FilterState::Ground => self.step_ground(b, out),
            FilterState::Esc => self.step_esc(b, out, true),
            FilterState::EscIntermediate => {
                out.push(b);
                if (0x30..=0x7e).contains(&b) || b == 0x18 || b == 0x1a {
                    self.state = FilterState::Ground;
                } else if b == 0x1b {
                    self.state = FilterState::Esc;
                }
            }
            FilterState::Csi => {
                out.push(b);
                if (0x40..=0x7e).contains(&b) {
                    if b == b'm' && !self.csi_overflow {
                        self.apply_sgr();
                    }
                    self.csi_buf.clear();
                    self.csi_overflow = false;
                    self.state = FilterState::Ground;
                } else if b == 0x1b {
                    self.csi_buf.clear();
                    self.csi_overflow = false;
                    self.state = FilterState::Esc;
                } else if b == 0x18 || b == 0x1a {
                    self.csi_buf.clear();
                    self.csi_overflow = false;
                    self.state = FilterState::Ground;
                } else if (0x20..=0x3f).contains(&b) {
                    if self.csi_buf.len() < MAX_CSI_BUF {
                        self.csi_buf.push(b);
                    } else {
                        self.csi_overflow = true;
                    }
                }
            }
            FilterState::CtrlString => {
                out.push(b);
                self.ctrl_len = self.ctrl_len.saturating_add(1);
                if b == 0x07 || b == 0x18 || b == 0x1a {
                    self.ctrl_len = 0;
                    self.state = FilterState::Ground;
                } else if b == 0x1b {
                    self.state = FilterState::CtrlStringEsc;
                } else if self.ctrl_len >= MAX_CTRL_STRING_BYTES {
                    self.ctrl_len = 0;
                    self.state = FilterState::Ground;
                }
            }
            FilterState::CtrlStringEsc => {
                if b == b'\\' {
                    out.push(b);
                    self.ctrl_len = 0;
                    self.state = FilterState::Ground;
                } else {
                    // The previous ESC aborted the control string and begins a new ESC sequence.
                    self.ctrl_len = 0;
                    self.step_esc(b, out, true);
                }
            }
        }
    }

    fn step_ground(&mut self, b: u8, out: &mut Vec<u8>) {
        if b == 0x1b {
            self.utf8_remaining = 0;
            out.push(0x1b);
            self.state = FilterState::Esc;
            return;
        }
        if !self.sgr8_active {
            self.utf8_remaining = 0;
            out.push(b);
            return;
        }
        if b < 0x20 || b == 0x7f {
            self.utf8_remaining = 0;
            out.push(b);
        } else if (0x20..=0x7e).contains(&b) {
            self.utf8_remaining = 0;
            out.push(b' ');
        } else if (0x80..=0xbf).contains(&b) {
            if self.utf8_remaining > 0 {
                self.utf8_remaining -= 1;
            } else {
                out.push(b' ');
            }
        } else if (0xc2..=0xdf).contains(&b) {
            self.utf8_remaining = 1;
            out.push(b' ');
        } else if (0xe0..=0xef).contains(&b) {
            self.utf8_remaining = 2;
            out.push(b' ');
        } else if (0xf0..=0xf4).contains(&b) {
            self.utf8_remaining = 3;
            out.push(b' ');
        } else {
            self.utf8_remaining = 0;
            out.push(b' ');
        }
    }

    fn step_esc(&mut self, b: u8, out: &mut Vec<u8>, emit_byte: bool) {
        if emit_byte {
            out.push(b);
        }
        match b {
            b'[' => {
                self.csi_buf.clear();
                self.csi_overflow = false;
                self.state = FilterState::Csi;
            }
            b']' | b'P' | b'_' | b'^' | b'X' => {
                self.ctrl_len = 0;
                self.state = FilterState::CtrlString;
            }
            b'c' => {
                // RIS resets all terminal attributes including SGR 8.
                self.sgr8_active = false;
                self.utf8_remaining = 0;
                self.state = FilterState::Ground;
            }
            0x20..=0x2f => {
                self.state = FilterState::EscIntermediate;
            }
            0x1b => {
                self.state = FilterState::Esc;
            }
            _ => {
                self.state = FilterState::Ground;
            }
        }
    }

    fn apply_sgr(&mut self) {
        let params = &self.csi_buf;
        // Ignore private CSI prefixes (`?`, `>`, `<`, `=`) and intermediate bytes.
        if params
            .iter()
            .any(|&b| !(b.is_ascii_digit() || b == b';' || b == b':'))
        {
            return;
        }
        if params.is_empty() {
            self.sgr8_active = false;
            return;
        }
        let tokens: Vec<&[u8]> = params.split(|&b| b == b';').collect();
        let mut i = 0;
        while i < tokens.len() {
            let tok = tokens[i];
            if tok.contains(&b':') {
                // Colon sub-parameters (e.g. `38:5:8`, `4:0`) are skipped as one token.
                i += 1;
                continue;
            }
            let code = if tok.is_empty() {
                0
            } else {
                match std::str::from_utf8(tok).ok().and_then(|s| s.parse::<u32>().ok()) {
                    Some(n) => n,
                    None => {
                        i += 1;
                        continue;
                    }
                }
            };
            match code {
                0 | 28 => self.sgr8_active = false,
                8 => self.sgr8_active = true,
                38 | 48 | 58 => {
                    if let Some(kind_tok) = tokens.get(i + 1)
                        && !kind_tok.contains(&b':')
                    {
                        let kind = if kind_tok.is_empty() {
                            None
                        } else {
                            std::str::from_utf8(kind_tok)
                                .ok()
                                .and_then(|s| s.parse::<u32>().ok())
                        };
                        match kind {
                            Some(5) => {
                                i += 3;
                                continue;
                            }
                            Some(2) => {
                                i += 5;
                                continue;
                            }
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
            i += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_tokens_headers_urls_pem_and_env_assignments() {
        let samples = [
            ("Bearer sk_live_1234567890abcdef", "Bearer [REDACTED]"),
            ("Basic dXNlcjpwYXNz", "Basic [REDACTED]"),
            ("Basic YTpiY2Rl", "Basic [REDACTED]"),
            ("Basic dXNlcjphYnJhaGFt", "Basic [REDACTED]"),
            ("Basic YWRtaW46YWRtaW4=", "Basic [REDACTED]"),
            ("Basic dXNlcjpwYXNzd29yZA==", "Basic [REDACTED]"),
            ("Basic YWxpY2U6c2VjcmV0", "Basic [REDACTED]"),
            (
                "Authorization: Bearer eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.dozjgNryP4J3jVmNHl0w5N_XgL0n3I9PlFUP0THsR8U",
                "Authorization: [REDACTED]",
            ),
            (
                "Proxy-Authorization: Basic dXNlcjpwYXNz",
                "Proxy-Authorization: [REDACTED]",
            ),
            ("X-API-Key: super-secret-value", "X-API-Key: [REDACTED]"),
            ("sk-ant-api03-abcdef1234567890abcdef", "[REDACTED]"),
            ("sk-proj-abcdef1234567890abcdef", "[REDACTED]"),
            ("ghp_1234567890abcdefghijklmnop", "[REDACTED]"),
            ("github_pat_1234567890abcdefghijklmnop", "[REDACTED]"),
            ("glpat-1234567890abcdef", "[REDACTED]"),
            ("xoxb-1234567890-abcdef", "[REDACTED]"),
            ("AKIAIOSFODNN7EXAMPLE", "[REDACTED]"),
            ("ASIAIOSFODNN7EXAMPLE", "[REDACTED]"),
            ("AIzaSyDaGmWKa4JsXZ-HjGw7ISLn_3namBGt5x0", "[REDACTED]"),
            ("hf_abcdefghijklmnopqrstuv", "[REDACTED]"),
            ("npm_abcdefghijklmnopqrstuv", "[REDACTED]"),
            ("pypi-abcdefghijklmnopqrstuv", "[REDACTED]"),
            (
                "https://alice:s3cr3t@example.com/path",
                "https://[REDACTED]@example.com/path",
            ),
            (
                "postgres://dbuser:dbpass@db.internal:5432/app",
                "postgres://[REDACTED]@db.internal:5432/app",
            ),
            (
                "OPENAI_API_KEY=sk-proj-1234567890abcdef1234",
                "OPENAI_API_KEY=[REDACTED]",
            ),
            ("DB_PASSWORD=\"hunter2\"", "DB_PASSWORD=[REDACTED]"),
            (
                "-----BEGIN OPENSSH PRIVATE KEY-----\nabc\n-----END OPENSSH PRIVATE KEY-----",
                "[REDACTED]",
            ),
        ];
        for (input, expected) in samples {
            assert_eq!(redact_secrets(input), expected, "input={input}");
        }

        // Normal prose and non-secret URLs must pass through untouched.
        let benign = "Basic usage: https://example.com/docs?q=1\nBasic configuration\nBasic initialization\nBasic authentication guide\nBasic Configuration\nBasic Authentication\nBasic CONFIGURATION\nBasic JavaScript\nBasic TypeScript\nBasic PostgreSQL\ncargo test --workspace";
        assert_eq!(redact_secrets(benign), benign);
    }

    #[test]
    fn detects_password_prompts_across_ansi_and_ignores_normal_output() {
        assert!(looks_like_password_prompt("Password:"));
        assert!(looks_like_password_prompt("\x1b[1;33m[sudo] password for alice:\x1b[0m "));
        assert!(looks_like_password_prompt(
            "Enter passphrase for key '/Users/alice/.ssh/id_ed25519': "
        ));
        assert!(looks_like_password_prompt(
            "Password for 'https://alice@github.com': "
        ));
        assert!(looks_like_password_prompt("Enter 2FA verification code: "));
        assert!(!looks_like_password_prompt("Finished `dev` profile in 1.23s"));
        assert!(!looks_like_password_prompt(
            "error: unexpected token ';' at line 42"
        ));
        // Only trailing 3 non-empty lines count.
        assert!(!looks_like_password_prompt(
            "Password:\nline1\nline2\nline3\n"
        ));
    }

    #[test]
    fn sgr8_stream_filter_masks_across_chunks_and_ignores_extended_colors() {
        let mut f = Sgr8StreamFilter::new();
        assert_eq!(
            String::from_utf8(f.filter(b"before \x1b[8msecret\x1b[28m after")).unwrap(),
            "before \x1b[8m      \x1b[28m after"
        );
        assert!(!f.is_sgr8_active());

        // Split ESC [ 8 m and multi-byte UTF-8 across arbitrary slice boundaries.
        f.reset();
        let stream = b"\x1b[8mp\xc3\xa9\xe4\xb8\xad\x1b[0mok";
        let mut out = Vec::new();
        for chunk in stream.chunks(2) {
            out.extend_from_slice(&f.filter(chunk));
        }
        assert_eq!(String::from_utf8(out).unwrap(), "\x1b[8m   \x1b[0mok");

        // 256-color and truecolor params containing 8, 28, or 0 must NOT toggle SGR 8.
        f.reset();
        let colors = b"\x1b[38;5;8mvisible\x1b[48;2;8;28;0mstill-visible\x1b[38:5:8mcolon-ok\x1b[m";
        assert_eq!(f.filter(colors), colors);
        assert!(!f.is_sgr8_active());

        // Private CSI `?8m` must not enable SGR 8.
        f.reset();
        let priv_csi = b"\x1b[?8mvisible\x1b[m";
        assert_eq!(f.filter(priv_csi), priv_csi);

        // SGR 8 remains active across 38;5;0 and OSC/DCS/APC control strings; RIS clears it.
        f.reset();
        let mixed = b"\x1b[8m\x1b[38;5;0mhi\x1b]0;my-title\x07\x1bP1;2\x1b\\secret\r\n\x1bctest";
        assert_eq!(
            String::from_utf8(f.filter(mixed)).unwrap(),
            "\x1b[8m\x1b[38;5;0m  \x1b]0;my-title\x07\x1bP1;2\x1b\\      \r\n\x1bctest"
        );
        assert!(!f.is_sgr8_active());
    }
}
