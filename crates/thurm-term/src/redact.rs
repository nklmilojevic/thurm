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
        self.filter_cow(input).into_owned()
    }

    /// Scans `input` from a fresh parser state (assumed to start at line 0) and returns `None` if
    /// no byte would be concealed under SGR 8, or `Some(mask)` where `mask[line]` is `true` for
    /// every `\n`-delimited line that contains at least one concealed byte.
    ///
    /// Note that `mask` may be shorter than the total number of lines in `input`: lines at or past
    /// `mask.len()` are implicitly `false`, so callers must query it with
    /// `mask.get(line).copied().unwrap_or(false)`.
    pub fn concealed_lines(input: &[u8]) -> Option<Vec<bool>> {
        let mut filter = Self::new();
        let mut i = filter.scan_unmodified(input);
        if i == input.len() {
            return None;
        }
        let mut line_idx = memchr::memchr_iter(b'\n', &input[..i]).count();
        let mut lines = vec![false; line_idx + 1];
        lines[line_idx] = true;
        while i < input.len() {
            match filter.state {
                FilterState::Ground if !filter.sgr8_active => {
                    match memchr::memchr(0x1b, &input[i..]) {
                        Some(off) => {
                            line_idx += memchr::memchr_iter(b'\n', &input[i..i + off]).count();
                            filter.utf8_remaining = 0;
                            i += off + 1;
                            filter.state = FilterState::Esc;
                        }
                        None => {
                            filter.utf8_remaining = 0;
                            break;
                        }
                    }
                }
                FilterState::Ground => {
                    let b = input[i];
                    i += 1;
                    if b == 0x1b {
                        filter.utf8_remaining = 0;
                        filter.state = FilterState::Esc;
                    } else if b == b'\n' {
                        filter.utf8_remaining = 0;
                        line_idx += 1;
                    } else if b < 0x20 || b == 0x7f {
                        filter.utf8_remaining = 0;
                    } else {
                        if lines.len() <= line_idx {
                            lines.resize(line_idx + 1, false);
                        }
                        lines[line_idx] = true;
                    }
                }
                _ => {
                    let start = i;
                    i = filter.advance_non_ground(input, i);
                    line_idx += memchr::memchr_iter(b'\n', &input[start..i]).count();
                }
            }
        }
        Some(lines)
    }

    pub fn filter_cow<'a>(&mut self, input: &'a [u8]) -> Cow<'a, [u8]> {
        let mut i = self.scan_unmodified(input);
        if i == input.len() {
            return Cow::Borrowed(input);
        }

        let mut out = Vec::with_capacity(input.len());
        out.extend_from_slice(&input[..i]);
        while i < input.len() {
            if self.state == FilterState::Ground {
                if !self.sgr8_active {
                    match memchr::memchr(0x1b, &input[i..]) {
                        Some(off) => {
                            out.extend_from_slice(&input[i..i + off + 1]);
                            self.utf8_remaining = 0;
                            i += off + 1;
                            self.state = FilterState::Esc;
                            continue;
                        }
                        None => {
                            out.extend_from_slice(&input[i..]);
                            self.utf8_remaining = 0;
                            break;
                        }
                    }
                }
                self.step_ground(input[i], &mut out);
                i += 1;
            } else {
                let next = self.advance_non_ground(input, i);
                out.extend_from_slice(&input[i..next]);
                i = next;
            }
        }
        Cow::Owned(out)
    }

    /// Advances the parser up to, but not past, the first byte subject to concealment,
    /// even if it is already a space. Returns `input.len()` if no such byte is found.
    fn scan_unmodified(&mut self, input: &[u8]) -> usize {
        let mut i = 0;
        while i < input.len() {
            match self.state {
                FilterState::Ground if !self.sgr8_active => {
                    match memchr::memchr(0x1b, &input[i..]) {
                        Some(off) => {
                            self.utf8_remaining = 0;
                            i += off + 1;
                            self.state = FilterState::Esc;
                        }
                        None => {
                            self.utf8_remaining = 0;
                            return input.len();
                        }
                    }
                }
                FilterState::Ground => {
                    let b = input[i];
                    if b == 0x1b {
                        self.utf8_remaining = 0;
                        self.state = FilterState::Esc;
                        i += 1;
                    } else if b < 0x20 || b == 0x7f {
                        self.utf8_remaining = 0;
                        i += 1;
                    } else {
                        break;
                    }
                }
                _ => {
                    i = self.advance_non_ground(input, i);
                }
            }
        }
        i
    }

    fn advance_non_ground(&mut self, input: &[u8], mut i: usize) -> usize {
        match self.state {
            FilterState::Esc => {
                self.step_esc_state(input[i]);
                i += 1;
            }
            FilterState::EscIntermediate => {
                let b = input[i];
                i += 1;
                if (0x30..=0x7e).contains(&b) || b == 0x18 || b == 0x1a {
                    self.state = FilterState::Ground;
                } else if b == 0x1b {
                    self.state = FilterState::Esc;
                }
            }
            FilterState::Csi => {
                let rest = &input[i..];
                let mut consumed = 0;
                while consumed < rest.len() {
                    let b = rest[consumed];
                    consumed += 1;
                    if (0x40..=0x7e).contains(&b) {
                        if b == b'm' && !self.csi_overflow {
                            self.apply_sgr();
                        }
                        self.csi_buf.clear();
                        self.csi_overflow = false;
                        self.state = FilterState::Ground;
                        break;
                    } else if (0x20..=0x3f).contains(&b) {
                        if self.csi_buf.len() < MAX_CSI_BUF {
                            self.csi_buf.push(b);
                        } else {
                            self.csi_overflow = true;
                        }
                    } else if b == 0x1b {
                        self.csi_buf.clear();
                        self.csi_overflow = false;
                        self.state = FilterState::Esc;
                        break;
                    } else if b == 0x18 || b == 0x1a {
                        self.csi_buf.clear();
                        self.csi_overflow = false;
                        self.state = FilterState::Ground;
                        break;
                    }
                }
                i += consumed;
            }
            FilterState::CtrlString => {
                let budget = MAX_CTRL_STRING_BYTES.saturating_sub(self.ctrl_len).max(1);
                let scan = &input[i..i + budget.min(input.len() - i)];
                let pos1 = memchr::memchr3(0x07, 0x1b, 0x18, scan);
                let prefix = &scan[..pos1.unwrap_or(scan.len())];
                let pos = memchr::memchr(0x1a, prefix).or(pos1);
                if let Some(off) = pos {
                    let b = scan[off];
                    i += off + 1;
                    if b == 0x1b {
                        self.ctrl_len = self.ctrl_len.saturating_add(off + 1);
                        self.state = FilterState::CtrlStringEsc;
                    } else {
                        self.ctrl_len = 0;
                        self.state = FilterState::Ground;
                    }
                } else {
                    self.ctrl_len = self.ctrl_len.saturating_add(scan.len());
                    i += scan.len();
                    if self.ctrl_len >= MAX_CTRL_STRING_BYTES {
                        self.ctrl_len = 0;
                        self.state = FilterState::Ground;
                    }
                }
            }
            FilterState::CtrlStringEsc => {
                let b = input[i];
                i += 1;
                if b == b'\\' {
                    self.ctrl_len = 0;
                    self.state = FilterState::Ground;
                } else {
                    self.ctrl_len = 0;
                    self.step_esc_state(b);
                }
            }
            FilterState::Ground => {}
        }
        i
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

    fn step_esc_state(&mut self, b: u8) {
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
        let mut iter = params.split(|&b| b == b';').peekable();
        while let Some(tok) = iter.next() {
            if tok.contains(&b':') {
                // Colon sub-parameters (e.g. `38:5:8`, `4:0`) are skipped as one token.
                continue;
            }
            let code = if tok.is_empty() {
                0
            } else {
                let Some(n) = parse_ascii_u32(tok) else {
                    continue;
                };
                n
            };
            match code {
                0 | 28 => self.sgr8_active = false,
                8 => self.sgr8_active = true,
                38 | 48 | 58 => {
                    if let Some(&kind_tok) = iter.peek()
                        && !kind_tok.is_empty()
                        && !kind_tok.contains(&b':')
                    {
                        match parse_ascii_u32(kind_tok) {
                            Some(5) => {
                                let _ = iter.next();
                                let _ = iter.next();
                            }
                            Some(2) => {
                                let _ = iter.next();
                                let _ = iter.next();
                                let _ = iter.next();
                                let _ = iter.next();
                            }
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
        }
    }
}

fn parse_ascii_u32(tok: &[u8]) -> Option<u32> {
    let mut n = 0u32;
    for &b in tok {
        n = n.checked_mul(10)?.checked_add(u32::from(b - b'0'))?;
    }
    Some(n)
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

    #[test]
    fn sgr8_stream_filter_cow_fast_paths_edge_cases_and_concealed_lines() {
        let mut f = Sgr8StreamFilter::new();

        // Plain text and styled text without SGR 8 borrow zero-copy.
        let plain = b"ordinary ascii text without any escapes\r\n";
        assert!(matches!(f.filter_cow(plain), Cow::Borrowed(b) if b == plain));

        let styled = b"\x1b[1;38;5;8;48;2;8;28;0;58;5;8;38:5:8mstyled\x1b]0;title\x07\x1b[0m";
        assert!(matches!(f.filter_cow(styled), Cow::Borrowed(b) if b == styled));
        assert!(!f.is_sgr8_active());

        // Malformed extended color `38;8` and empty middle param `38;;8` still activate SGR 8
        // (matching parser semantics where `8` is not consumed as a 5/2 sub-mode).
        f.reset();
        let malformed = b"\x1b[38;8mhidden\x1b[28m visible \x1b[38;;8mhidden2\x1b[m";
        assert_eq!(
            String::from_utf8(f.filter_cow(malformed).into_owned()).unwrap(),
            "\x1b[38;8m      \x1b[28m visible \x1b[38;;8m       \x1b[m"
        );
        assert!(!f.is_sgr8_active());

        // After exiting SGR 8, subsequent plain chunks borrow zero-copy again.
        assert!(matches!(f.filter_cow(plain), Cow::Borrowed(b) if b == plain));

        // Chunked equivalence across 1-byte, 3-byte, and whole-buffer feeds.
        let complex = b"head \x1b[38;5;8mok\x1b[8msec\xc3\xa9ret\x1b]2;osc\x1b\\more\x1b[28m tail \x1b[8mxyz\x1bcplain";
        f.reset();
        let whole = f.filter(complex);
        for step in [1usize, 2, 3, 7] {
            f.reset();
            let mut chunked = Vec::new();
            for c in complex.chunks(step) {
                chunked.extend_from_slice(&f.filter_cow(c));
            }
            assert_eq!(chunked, whole, "mismatch at chunk size {step}");
        }

        // EscIntermediate, CtrlString aborts, CSI aborts, and u32-overflowing SGR params:
        // verify zero-copy fast path when unconcealed, exact masking when concealed, and
        // chunked equivalence across 1/2/3/7-byte slices.
        f.reset();
        let esc_and_aborts_unconcealed =
            b"ok\x1b(Bplain\x1b]0;osc\x18after-can\x1b]0;osc2\x1aafter-sub\x1b[8\x18not-sgr8\x1b[8\x1astill-vis\x1b[99999999999999;32mgreen\x1b[0m";
        assert!(matches!(
            f.filter_cow(esc_and_aborts_unconcealed),
            Cow::Borrowed(b) if b == esc_and_aborts_unconcealed
        ));
        assert!(!f.is_sgr8_active());

        let edge_cases: &[(&str, &[u8], &str)] = &[
            (
                "esc_intermediate_normal",
                b"a\x1b(Bb\x1b[8msec\x1b[28mc",
                "a\x1b(Bb\x1b[8m   \x1b[28mc",
            ),
            (
                "esc_intermediate_reenter_esc",
                b"a\x1b(\x1b[8mhidden\x1b[28mb",
                "a\x1b(\x1b[8m      \x1b[28mb",
            ),
            (
                "ctrl_string_abort_can_sub_and_esc_without_st",
                b"\x1b]0;t1\x18vis1\x1b]0;t2\x1avis2\x1b]0;t3\x1b[8msec\x1b[0mend",
                "\x1b]0;t1\x18vis1\x1b]0;t2\x1avis2\x1b]0;t3\x1b[8m   \x1b[0mend",
            ),
            (
                "csi_aborts_can_sub_esc",
                b"\x1b[8\x18vis1\x1b[8\x1avis2\x1b[31;\x1b[8msec\x1b[28mend",
                "\x1b[8\x18vis1\x1b[8\x1avis2\x1b[31;\x1b[8m   \x1b[28mend",
            ),
            (
                "u32_overflow_sgr_param",
                b"pre\x1b[99999999999999;8mhidden\x1b[99999999999999;28mpost",
                "pre\x1b[99999999999999;8m      \x1b[99999999999999;28mpost",
            ),
        ];
        for &(name, input, expected) in edge_cases {
            f.reset();
            let whole = f.filter_cow(input).into_owned();
            assert_eq!(
                String::from_utf8(whole.clone()).unwrap(),
                expected,
                "whole-buffer mismatch for {name}"
            );
            assert!(!f.is_sgr8_active(), "sgr8 leaked for {name}");
            for step in [1usize, 2, 3, 7] {
                f.reset();
                let mut chunked = Vec::new();
                for c in input.chunks(step) {
                    chunked.extend_from_slice(&f.filter_cow(c));
                }
                assert_eq!(chunked, whole, "chunked mismatch for {name} at step {step}");
                assert!(!f.is_sgr8_active(), "chunked sgr8 leaked for {name} at step {step}");
            }
        }

        // concealed_lines is stateless, returns None when nothing is concealed, and returns a
        // mask whose trailing unconcealed lines may be omitted (implicitly false).
        assert!(Sgr8StreamFilter::concealed_lines(b"line0\n\x1b[32mline1\x1b[0m\nline2\n").is_none());
        let mask = Sgr8StreamFilter::concealed_lines(
            b"line0\n\x1b[8msecret1\x1b[28m\nvisible\n\x1b[8msecret3\nsecret4\x1b[0m\nend",
        )
        .expect("expected concealed lines");
        assert_eq!(mask, vec![false, true, false, true, true]);
        assert!(!mask.get(5).copied().unwrap_or(false));
    }

    #[test]
    fn sgr8_stream_filter_ctrl_string_byte_limit_boundaries() {
        let mut f = Sgr8StreamFilter::new();

        // Case 1: Ordinary payload byte at the exact MAX_CTRL_STRING_BYTES limit returns to
        // Ground on that byte, so subsequent concealed text is masked while all control-string
        // bytes are preserved verbatim.
        let mut ordinary = Vec::with_capacity(MAX_CTRL_STRING_BYTES + 32);
        ordinary.extend_from_slice(b"\x1b[8m\x1b]");
        let osc_body_start = ordinary.len();
        ordinary.resize(osc_body_start + MAX_CTRL_STRING_BYTES, b'x');
        ordinary.extend_from_slice(b"SECRET\x1b[28mvis");

        let mut expected_ordinary = Vec::with_capacity(ordinary.len());
        expected_ordinary.extend_from_slice(&ordinary[..osc_body_start + MAX_CTRL_STRING_BYTES]);
        expected_ordinary.extend_from_slice(b"      \x1b[28mvis");

        f.reset();
        let whole_ordinary = f.filter_cow(&ordinary).into_owned();
        assert_eq!(whole_ordinary, expected_ordinary);
        assert!(!f.is_sgr8_active());

        let limit_idx = osc_body_start + MAX_CTRL_STRING_BYTES;
        for split in [limit_idx - 2, limit_idx - 1, limit_idx, limit_idx + 1] {
            f.reset();
            let mut out = Vec::new();
            out.extend_from_slice(&f.filter_cow(&ordinary[..split]));
            out.extend_from_slice(&f.filter_cow(&ordinary[split..]));
            assert_eq!(out, expected_ordinary, "ordinary limit split at {split}");
            assert!(!f.is_sgr8_active());
        }

        // Case 2: ESC at the exact MAX_CTRL_STRING_BYTES limit followed by '\\' (ST) closes the
        // control string cleanly (preserving '\\') before resuming concealed masking.
        let mut esc_st = Vec::with_capacity(MAX_CTRL_STRING_BYTES + 32);
        esc_st.extend_from_slice(b"\x1b[8m\x1b]");
        let st_body_start = esc_st.len();
        esc_st.resize(st_body_start + MAX_CTRL_STRING_BYTES - 1, b'x');
        let esc_idx = esc_st.len();
        esc_st.extend_from_slice(b"\x1b\\SECRET\x1b[28mvis");

        let mut expected_esc_st = Vec::with_capacity(esc_st.len());
        expected_esc_st.extend_from_slice(&esc_st[..esc_idx + 2]);
        expected_esc_st.extend_from_slice(b"      \x1b[28mvis");

        f.reset();
        let whole_esc_st = f.filter_cow(&esc_st).into_owned();
        assert_eq!(whole_esc_st, expected_esc_st);
        assert!(!f.is_sgr8_active());

        for split in [esc_idx - 1, esc_idx, esc_idx + 1, esc_idx + 2] {
            f.reset();
            let mut out = Vec::new();
            out.extend_from_slice(&f.filter_cow(&esc_st[..split]));
            out.extend_from_slice(&f.filter_cow(&esc_st[split..]));
            assert_eq!(out, expected_esc_st, "esc+st limit split at {split}");
            assert!(!f.is_sgr8_active());
        }
    }
}
