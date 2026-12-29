//! Program Resume Protocol (OSC 7577): verification, record lifecycle, trust evaluation,
//! and shell-safe execution on session restore.
//!
//! <https://www.superlogical.com/rex/docs/build/program-resume>

use std::io::Read;
use std::sync::OnceLock;
use std::time::Instant;

use base64::Engine;
use sha2::{Digest, Sha256};

/// Maximum full OSC 7577 sequence length accepted (including `ESC ]`, `7577;`, body, BEL/ST).
/// The spec requires supporting at least 2048 bytes.
pub const MAX_REPORT_BYTES: usize = 65_536;

/// Maximum number of `argv` elements accepted. The spec requires supporting at least 64.
pub const MAX_ARGV: usize = 128;

/// Maximum concurrent resume records kept per pane.
pub const MAX_RECORDS_PER_PANE: usize = 64;

/// Allowed clock skew between the report's `time` and the terminal's clock (spec SHOULD: 60 s).
pub const TIME_WINDOW_SECS: u64 = 60;

/// How long a record survives after its owning process exits, so logout/shutdown races where
/// the program exits just before the daemon do not drop it (spec SHOULD: a second or two).
pub const EXIT_GRACE_MS: u64 = 2_000;

mod detect;
mod parse;
mod restore;
#[cfg(test)]
mod tests;
mod trust;

#[allow(unused_imports)]
pub use detect::{
    OwnerSnapshot, PaneContext, PreparedReport, ProgramResumeState, ReportSnapshot,
    ResumeHandoff, ResumeRecord, detect_foreground_process, filter_record_env,
    has_detect_candidate, inspect_owner, sanitize_record_argv,
};
#[allow(unused_imports)]
pub use parse::{ParseOutcome, ParsedReport, ReportKind, parse_report};
#[allow(unused_imports)]
pub use restore::{
    ResumeExecSpec, TICKET_TTL, dir_identity, exec_resume, generate_ticket, is_ticket, pin_dirs,
    saved_pin_dirs, shell_supports_job_resume, ticket_eq, validate_exec_env,
};
#[allow(unused_imports)]
pub use trust::{
    Launch, TrustSubject, TrustVerdict, digest_value, evaluate_trust,
    evaluate_trust_with_options, evidence_key, launch_evidence, matching_rule,
};

use parse::{has_control_char, has_control_char_char, is_invisible_format};

/// Whether the daemon runs as root (real or effective UID 0).
/// Per spec: a terminal running as root SHOULD NOT accept reports or resume programs.
pub fn is_root() -> bool {
    unsafe { libc::geteuid() == 0 || libc::getuid() == 0 }
}

/// Milliseconds on a monotonic clock local to this daemon process (for the exit grace period,
/// which a wall-clock step must not stretch or cut short).
pub fn monotonic_ms() -> u64 {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    EPOCH
        .get_or_init(Instant::now)
        .elapsed()
        .as_millis()
        .min(u64::MAX as u128) as u64
}

/// Cryptographically random per-pane `OSC7577_TOKEN`: 32 random bytes from `/dev/urandom`
/// encoded as 43 URL-safe base64 characters (`[A-Za-z0-9_-]`, within the spec's 22..=64 range).
pub fn generate_token() -> anyhow::Result<String> {
    let mut bytes = [0u8; 32];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .map_err(|e| anyhow::anyhow!("no random source for OSC7577_TOKEN: {e}"))?;
    Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes))
}

/// Computes `SHA-256(prefix || ":" || token)`.
pub fn compute_mac(prefix: &[u8], token: &str) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(prefix);
    h.update(b":");
    h.update(token.as_bytes());
    h.finalize().into()
}

pub(super) fn ct_eq(a: &[u8; 32], b: &[u8; 32]) -> bool {
    let mut diff = 0u8;
    for i in 0..32 {
        diff |= a[i] ^ b[i];
    }
    diff == 0
}

/// Validates `argv[0]`: must be either a bare command name (non-empty, no `/`, does not start
/// with `-`, not `.` or `..`) or an absolute path (starts with `/`, length > 1, no trailing `/`).
pub fn is_valid_program(arg0: &str) -> bool {
    if arg0.is_empty() || has_control_char(arg0) {
        return false;
    }
    if arg0.starts_with('/') {
        arg0.len() > 1 && !arg0.ends_with('/')
    } else {
        !arg0.contains('/') && !arg0.starts_with('-') && arg0 != "." && arg0 != ".."
    }
}

/// Validates a full `argv` vector per the OSC 7577 rules.
pub fn validate_argv(argv: &[String]) -> bool {
    if argv.is_empty() || argv.len() > MAX_ARGV {
        return false;
    }
    if !is_valid_program(&argv[0]) {
        return false;
    }
    argv.iter().skip(1).all(|a| !has_control_char(a))
}

/// Validates a `cwd` path per the OSC 7577 rules (non-empty absolute path, no control chars).
pub fn is_valid_cwd(cwd: &str) -> bool {
    cwd.starts_with('/') && !has_control_char(cwd)
}

/// Escapes control characters and invisible/bidirectional formatting characters before showing
/// a resume command or path to the user (per spec).
pub fn escape_display(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if has_control_char_char(c) || is_invisible_format(c) {
            out.push_str(&format!("\\u{{{:04X}}}", c as u32));
        } else {
            out.push(c);
        }
    }
    out
}
