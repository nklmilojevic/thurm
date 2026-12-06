//! Program Resume Protocol (OSC 7577) configuration, trust rules, flag rewriting,
//! and allowlisted environment variable filtering.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

/// Maximum number of entries in `drop_flags`, `drop_value_flags`, `keep_flags`, `resume_args`,
/// or `replace_flags` on one rule.
pub const MAX_RESUME_FLAG_LIST: usize = 128;

/// Maximum number of tokens in a single `replace_flags` replacement list.
pub const MAX_REPLACEMENT_TOKENS: usize = 8;

/// Maximum number of entries in `env_allowlist` on one rule.
pub const MAX_ENV_ALLOWLIST: usize = 64;

/// Maximum byte length of an environment variable name or pattern.
pub const MAX_ENV_NAME_LEN: usize = 128;

/// Maximum number of restored environment variables captured per resume record.
pub const MAX_ENV_VARS: usize = 32;

/// Maximum byte length of a single restored environment variable value.
pub const MAX_ENV_VALUE_BYTES: usize = 4096;

/// Maximum total bytes across all restored environment variables in one resume record.
pub const MAX_ENV_TOTAL_BYTES: usize = 16_384;

/// Maximum length of a rewritten resume `argv`.
pub const MAX_RESUME_ARGV: usize = 128;

/// Hard-denied environment variable names (exact) that MUST NEVER be restored even if listed.
const HARD_DENIED_ENV_EXACT: &[&str] = &[
    "OSC7577_TOKEN",
    "IFS",
    "BASH_ENV",
    "ENV",
    "ZDOTDIR",
    "PS4",
    "CDPATH",
    "GLOBIGNORE",
    "SHELLOPTS",
    "BASHOPTS",
    "PERL5OPT",
    "PERL5LIB",
    "PERLLIB",
    "PERL5DB",
    "PYTHONSTARTUP",
    "PYTHONPATH",
    "PYTHONHOME",
    "PYTHONUSERBASE",
    "RUBYOPT",
    "RUBYLIB",
    "RUBYPATH",
    "NODE_OPTIONS",
    "NODE_PATH",
    "NODE_EXTRA_CA_CERTS",
    "PATH",
    "HOME",
    "SHELL",
    "USER",
    "LOGNAME",
    "TMPDIR",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_STATE_HOME",
    "XDG_CACHE_HOME",
    "GIT_SSH",
    "GIT_SSH_COMMAND",
    "GIT_EXEC_PATH",
    "GIT_EXTERNAL_DIFF",
    "GIT_ASKPASS",
    "GIT_CONFIG_GLOBAL",
    "GIT_CONFIG_SYSTEM",
    "GIT_CONFIG_PARAMETERS",
    "GIT_EDITOR",
    "SSH_ASKPASS",
    "SUDO_ASKPASS",
    "FPATH",
    "PROMPT_COMMAND",
    "EDITOR",
    "VISUAL",
    "PAGER",
    "GCONV_PATH",
    "LOCPATH",
    "GLIBC_TUNABLES",
    "OPENSSL_CONF",
    "OPENSSL_ENGINES",
    "SSLKEYLOGFILE",
    "JAVA_TOOL_OPTIONS",
    "_JAVA_OPTIONS",
    "RUSTC_WRAPPER",
    "VIMINIT",
    "EXINIT",
    "MYVIMRC",
    "NVIM_APPNAME",
];

/// Hard-denied environment variable prefixes that MUST NEVER be restored even if listed.
const HARD_DENIED_ENV_PREFIXES: &[&str] = &["THURM_", "OSC7577_", "LD_", "DYLD_", "BASH_FUNC_"];

/// Secret prefixes (uppercase) that wildcard `env_allowlist` patterns (`FOO_*`) must never match.
const SECRET_WILDCARD_PREFIXES: &[&str] = &[
    "AWS_",
    "GITHUB_",
    "GH_",
    "ANTHROPIC_",
    "OPENAI_",
    "AZURE_",
    "GCP_",
    "GOOGLE_API",
    "SSH_",
];

/// Secret substrings (uppercase, matched case-insensitively) that wildcard `env_allowlist`
/// patterns must never match.
const SECRET_WILDCARD_SUBSTRINGS: &[&str] = &[
    "KEY",
    "SECRET",
    "TOKEN",
    "PASSWORD",
    "PASSWD",
    "CREDENTIAL",
    "PRIVATE",
    "COOKIE",
    "AUTH",
];

/// Whether and how Thurm resumes programs that reported a resume command via OSC 7577.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum ResumeProgramsMode {
    /// Never resume OSC 7577 reports.
    Off,
    /// Resume only commands allowed by a trust rule (built-in or `[[session.resume_rules]]`).
    #[default]
    Rules,
    /// Resume any verified OSC 7577 report from an unwrapped process of the same user.
    All,
}

/// How many values an allowed flag accepts after the matched command prefix.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum FlagArity {
    /// Takes no value (e.g. `--verbose`).
    #[default]
    None,
    /// Takes exactly one value, even if it starts with `-` (e.g. `--model opus`).
    One,
    /// Takes one value if the next argument does not start with `-`.
    Optional,
    /// Takes every following argument up to the next one that starts with `-`.
    Many,
}

/// A trust rule allowing an OSC 7577 resume command (`[[session.resume_rules]]`).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(default)]
pub struct ResumeRule {
    /// Rule name (e.g. `"claude"`, `"nvim"`, `"lazygit"`). Matching a built-in rule's name
    /// overrides or disables (`enabled = false`) it.
    pub name: String,
    /// Set to `false` to disable a built-in rule with the same `name`.
    pub enabled: bool,
    /// Expected start of `argv`. The first element is a bare program name or an absolute path.
    /// Later elements match literals or placeholders:
    /// - `"<uuid>"`: a canonical UUID
    /// - `"<id>"`: 1..=128 ASCII letters/digits/underscores/hyphens starting with alphanumeric
    /// - `"<under:DIR>"`: an absolute path strictly inside `DIR` (`~` expanded)
    /// - `"<oneof:a|b>"`: any one of the `|`-separated literals
    pub command: Vec<String>,
    /// Directories under which the program may be resumed (`~` expanded). Empty allows any.
    pub dirs: Vec<String>,
    /// Extra flags allowed after `command`. When present, each reported flag must also appear
    /// with the same values on the owning process's launch command line.
    pub flags: BTreeMap<String, FlagArity>,
    /// Restricting flags that must survive a resume: every launch occurrence of one of these
    /// flags must be reported again with the same values, and the report may not add any. Also
    /// allowed in reports (no need to repeat them in `flags`).
    pub preserve_flags: BTreeMap<String, FlagArity>,
    /// Flags among these whose value names a file (Claude's `--settings`): a relative path is
    /// only the same file in the directory the program was launched in, which cannot be
    /// known, so a report with one is not trusted; an absolute path, exactly as given, is.
    pub path_flags: Vec<String>,
    /// Those of `path_flags` that also take the content itself as inline JSON (an object or an
    /// array), which means the same wherever the program starts.
    pub json_flags: Vec<String>,
    /// Require the owning OS process to match `command[0]` (default: `true`).
    pub match_process: bool,
    /// Flags stripped on resume (`--flag` and `--flag=value`, or `--flag value` when declared
    /// value-taking in `flags`/`drop_value_flags` or written as `--flag=*`).
    pub drop_flags: Vec<String>,
    /// Value-taking flags stripped along with their value (`--flag value` or `--flag=value`).
    pub drop_value_flags: Vec<String>,
    /// Argument prefixes dropped before `--` (e.g. `["+", "--remote"]` for `nvim`/`vim`).
    pub drop_prefixes: Vec<String>,
    /// Flag-value prefixes (matched case-insensitively) that cause the flag and its value to be
    /// dropped on resume (e.g. `{"-o": ["proxycommand=", "localcommand=", "permitlocalcommand="]}`).
    pub drop_value_prefixes: BTreeMap<String, Vec<String>>,
    /// Optional allowlist of extra flags to keep on resume. When non-empty, only listed flags
    /// (plus `preserve_flags`) are retained; unknown/unlisted flags are dropped.
    pub keep_flags: Vec<String>,
    /// Optional per-flag replacement tokens applied on resume (cannot override `preserve_flags`).
    pub replace_flags: BTreeMap<String, Vec<String>>,
    /// Environment variable names or safe prefixes (`LC_*`) allowed to be captured and restored
    /// on resume. Hard-denied execution-hijack vars are never allowed.
    #[serde(alias = "env")]
    pub env_allowlist: Vec<String>,
    /// Allow resuming this program by inspecting its live foreground process `argv` even when it
    /// did not emit OSC 7577 (default: `false`).
    pub detect: bool,
    /// Extra arguments injected right after `command[0]` when synthesizing a resume command
    /// from a detected foreground process (e.g. `["--continue"]` or `["resume", "--last"]`).
    pub resume_args: Vec<String>,
}

/// Action to take for a matched flag during rewriting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FlagAction<'a> {
    Keep,
    Drop,
    Replace(&'a [String]),
}

/// One parsed flag piece produced by [`tokenize_flag_arg`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FlagPiece<'a> {
    pub flag: String,
    pub inline_val: Option<&'a str>,
    pub arity: FlagArity,
}

/// Splits a flag token into `(flag, inline_value)`: `--flag=value`, `-x=value`, or a short
/// option glued to its value (`-sread-only`) when `arities` lists the short option with a
/// non-`None` arity.
pub fn split_flag_token<'t>(
    tok: &'t str,
    arities: &BTreeMap<String, FlagArity>,
) -> (&'t str, Option<&'t str>) {
    if tok.starts_with("--") {
        if let Some((k, v)) = tok.split_once('=') {
            return (k, Some(v));
        }
        return (tok, None);
    }
    if tok.len() > 2 && !arities.contains_key(tok) {
        if tok.as_bytes().get(2) == Some(&b'=')
            && let Some(short) = tok.get(..2)
        {
            return (short, Some(&tok[3..]));
        }
        if let Some(short) = tok.get(..2)
            && arities.get(short).is_some_and(|&a| a != FlagArity::None)
        {
            return (short, Some(&tok[2..]));
        }
    }
    (tok, None)
}

/// Tokenizes an option argument `tok` (where `tok.starts_with('-') && tok != "-" && tok != "--"`)
/// into `(is_bundle, pieces)` using `arities` and `extra_single` (for known multi-char
/// single-dash flags not in `arities`). In bundle mode, every piece except possibly the last has
/// `FlagArity::None` and `inline_val: None`.
pub fn tokenize_flag_arg<'t>(
    tok: &'t str,
    arities: &BTreeMap<String, FlagArity>,
    extra_single: impl Fn(&str) -> bool,
) -> (bool, Vec<FlagPiece<'t>>) {
    if tok.starts_with("--") {
        let (flag, inline_val) = split_flag_token(tok, arities);
        let arity = arities.get(flag).copied().unwrap_or(FlagArity::None);
        return (
            false,
            vec![FlagPiece {
                flag: flag.to_owned(),
                inline_val,
                arity,
            }],
        );
    }
    if tok.len() <= 2 || arities.contains_key(tok) || extra_single(tok) {
        let arity = arities.get(tok).copied().unwrap_or(FlagArity::None);
        return (
            false,
            vec![FlagPiece {
                flag: tok.to_owned(),
                inline_val: None,
                arity,
            }],
        );
    }
    if tok.as_bytes().get(2) == Some(&b'=')
        && let Some(short) = tok.get(..2)
    {
        let arity = arities.get(short).copied().unwrap_or(FlagArity::None);
        return (
            false,
            vec![FlagPiece {
                flag: short.to_owned(),
                inline_val: Some(&tok[3..]),
                arity,
            }],
        );
    }
    if let Some(short) = tok.get(..2)
        && let Some(&arity) = arities.get(short)
        && arity != FlagArity::None
    {
        return (
            false,
            vec![FlagPiece {
                flag: short.to_owned(),
                inline_val: Some(&tok[2..]),
                arity,
            }],
        );
    }

    let mut pieces = Vec::new();
    for (pos, c) in tok.char_indices().skip(1) {
        let mut buf = [0u8; 4];
        let short = format!("-{}", c.encode_utf8(&mut buf));
        let arity = arities.get(&short).copied().unwrap_or(FlagArity::None);
        if arity != FlagArity::None {
            let rest = &tok[pos + c.len_utf8()..];
            let inline_val = if rest.is_empty() {
                None
            } else {
                Some(rest.strip_prefix('=').unwrap_or(rest))
            };
            pieces.push(FlagPiece {
                flag: short,
                inline_val,
                arity,
            });
            break;
        }
        pieces.push(FlagPiece {
            flag: short,
            inline_val: None,
            arity: FlagArity::None,
        });
    }
    (true, pieces)
}

fn consume_arity_values<'a>(
    args: &'a [String],
    i: &mut usize,
    arity: FlagArity,
    inline_val: Option<&'a str>,
) -> &'a [String] {
    if inline_val.is_some() {
        return &[];
    }
    let val_start = *i;
    match arity {
        FlagArity::None => {}
        FlagArity::One => {
            if *i < args.len() {
                *i += 1;
            }
        }
        FlagArity::Optional => {
            if let Some(v) = args.get(*i)
                && !v.starts_with('-')
            {
                *i += 1;
            }
        }
        FlagArity::Many => {
            while let Some(v) = args.get(*i) {
                if v.starts_with('-') {
                    break;
                }
                *i += 1;
            }
        }
    }
    &args[val_start..*i]
}

fn has_control_char(s: &str) -> bool {
    s.chars()
        .any(|c| matches!(c, '\u{0000}'..='\u{001F}' | '\u{007F}'..='\u{009F}'))
}

/// Whether `name` is a syntactically valid POSIX environment variable name (`^[A-Za-z_][A-Za-z0-9_]*$`).
pub fn is_valid_env_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= MAX_ENV_NAME_LEN
        && (bytes[0].is_ascii_alphabetic() || bytes[0] == b'_')
        && bytes[1..]
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || b == b'_')
}

/// Whether `name` is hard-denied from environment restoration (linker injection, shell hijack,
/// or Thurm internal tokens/tickets).
pub fn is_hard_denied_env(name: &str) -> bool {
    HARD_DENIED_ENV_EXACT.contains(&name)
        || HARD_DENIED_ENV_PREFIXES
            .iter()
            .any(|prefix| name.starts_with(prefix))
}

fn is_secret_wildcard_env(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    SECRET_WILDCARD_PREFIXES
        .iter()
        .any(|prefix| upper.starts_with(prefix))
        || SECRET_WILDCARD_SUBSTRINGS
            .iter()
            .any(|sub| upper.contains(sub))
}

fn overlaps_hard_denied_prefix(prefix: &str) -> bool {
    let upper = prefix.to_ascii_uppercase();
    HARD_DENIED_ENV_EXACT
        .iter()
        .any(|denied| denied.starts_with(prefix) || denied.starts_with(&upper))
        || HARD_DENIED_ENV_PREFIXES.iter().any(|dp| {
            dp.starts_with(prefix)
                || prefix.starts_with(dp)
                || dp.starts_with(&upper)
                || upper.starts_with(dp)
        })
        || SECRET_WILDCARD_PREFIXES
            .iter()
            .any(|sp| sp.starts_with(&upper))
}

/// Validates an `env_allowlist` pattern (exact name or `PREFIX_*` wildcard).
pub fn validate_env_pattern(pattern: &str) -> Result<(), &'static str> {
    if pattern.is_empty() || pattern.len() > MAX_ENV_NAME_LEN {
        return Err("invalid env pattern length");
    }
    if let Some(prefix) = pattern.strip_suffix('*') {
        if !prefix.ends_with('_') || prefix.len() < 3 || !is_valid_env_name(prefix) {
            return Err("wildcard env pattern must have form PREFIX_* with >= 2 chars before _*");
        }
        if is_hard_denied_env(prefix)
            || overlaps_hard_denied_prefix(prefix)
            || is_secret_wildcard_env(prefix)
        {
            return Err("wildcard env pattern matches denied or secret prefix");
        }
        return Ok(());
    }
    if !is_valid_env_name(pattern) {
        return Err("invalid env variable name");
    }
    if is_hard_denied_env(pattern) {
        return Err("env variable is hard-denied");
    }
    Ok(())
}

/// Validates an environment variable value (bounded size, no NUL/newline/control chars).
pub fn is_valid_env_value(val: &str) -> bool {
    val.len() <= MAX_ENV_VALUE_BYTES && !has_control_char(val)
}

/// Whether `name` is permitted by `allowlist` (and valid & not hard-denied).
pub fn is_env_allowed(allowlist: &[String], name: &str) -> bool {
    if allowlist.is_empty() || !is_valid_env_name(name) || is_hard_denied_env(name) {
        return false;
    }
    // Exact matches first (allows explicitly opting into a specific variable like SSH_AUTH_SOCK).
    for pat in allowlist.iter().take(MAX_ENV_ALLOWLIST) {
        if !pat.ends_with('*') && validate_env_pattern(pat).is_ok() && pat == name {
            return true;
        }
    }
    // Wildcard prefix matches never capture secret-looking variable names.
    if is_secret_wildcard_env(name) {
        return false;
    }
    allowlist.iter().take(MAX_ENV_ALLOWLIST).any(|pat| {
        pat.strip_suffix('*')
            .filter(|_| validate_env_pattern(pat).is_ok())
            .is_some_and(|prefix| name.starts_with(prefix))
    })
}

/// Filters `(name, value)` pairs against `allowlist`, enforcing strict name/value validation
/// and size/count caps. First occurrence of a key wins (matching POSIX `getenv`), and output is
/// deterministically sorted by key.
pub fn filter_allowed_env<I, K, V>(allowlist: &[String], vars: I) -> Vec<(String, String)>
where
    I: IntoIterator<Item = (K, V)>,
    K: AsRef<str>,
    V: AsRef<str>,
{
    if allowlist.is_empty() {
        return Vec::new();
    }
    let mut kept: BTreeMap<String, String> = BTreeMap::new();
    let mut total_bytes = 0usize;
    for (k, v) in vars {
        let key = k.as_ref();
        let val = v.as_ref();
        if kept.contains_key(key) {
            continue;
        }
        if !is_env_allowed(allowlist, key) || !is_valid_env_value(val) {
            continue;
        }
        if kept.len() >= MAX_ENV_VARS {
            break;
        }
        let entry_bytes = key.len() + val.len();
        if total_bytes.saturating_add(entry_bytes) > MAX_ENV_TOTAL_BYTES {
            continue;
        }
        total_bytes += entry_bytes;
        kept.insert(key.to_owned(), val.to_owned());
    }
    kept.into_iter().collect()
}

fn parse_drop_entry(entry: &str) -> (&str, bool) {
    if let Some(flag) = entry.strip_suffix("=*") {
        (flag, true)
    } else {
        (entry, false)
    }
}

impl ResumeRule {
    /// All flags referenced by either `flags` or `preserve_flags`. A flag in both takes its
    /// `preserve_flags` arity: a looser `flags` entry must not shorten a restriction (a `One`
    /// entry would check only the first value of a preserved `Many` list).
    pub fn all_checked_flags(&self) -> BTreeMap<String, FlagArity> {
        let mut all = self.flags.clone();
        for (k, &v) in &self.preserve_flags {
            all.insert(k.clone(), v);
        }
        all
    }

    /// A flag listed in both `flags` and `preserve_flags` with different arities: the rule is
    /// ambiguous about how many values the restriction holds, so it is not used.
    pub fn conflicting_flag(&self) -> Option<&str> {
        self.preserve_flags
            .iter()
            .find(|(k, v)| self.flags.get(*k).is_some_and(|f| f != *v))
            .map(|(k, _)| k.as_str())
    }

    /// Validates all fields of this rule. Returns a human-readable reason if the rule is
    /// ambiguous, inconsistent, or unsafe (causing `resolve_resume_rules` to drop it).
    pub fn rule_error(&self) -> Option<String> {
        if let Some(flag) = self.conflicting_flag() {
            return Some(format!(
                "flag {flag:?} has different arities in flags and preserve_flags"
            ));
        }
        for (label, list) in [
            ("drop_flags", &self.drop_flags),
            ("drop_value_flags", &self.drop_value_flags),
            ("drop_prefixes", &self.drop_prefixes),
            ("keep_flags", &self.keep_flags),
            ("resume_args", &self.resume_args),
        ] {
            if list.len() > MAX_RESUME_FLAG_LIST {
                return Some(format!("{label} exceeds {MAX_RESUME_FLAG_LIST} entries"));
            }
            if list.iter().any(|s| s.is_empty() || has_control_char(s)) {
                return Some(format!("{label} contains empty or control-character entry"));
            }
        }
        if self.drop_value_prefixes.len() > MAX_RESUME_FLAG_LIST {
            return Some(format!(
                "drop_value_prefixes exceeds {MAX_RESUME_FLAG_LIST} entries"
            ));
        }
        if self.replace_flags.len() > MAX_RESUME_FLAG_LIST {
            return Some(format!(
                "replace_flags exceeds {MAX_RESUME_FLAG_LIST} entries"
            ));
        }
        if self.env_allowlist.len() > MAX_ENV_ALLOWLIST {
            return Some(format!(
                "env_allowlist exceeds {MAX_ENV_ALLOWLIST} entries"
            ));
        }
        for pat in &self.env_allowlist {
            if let Err(e) = validate_env_pattern(pat) {
                return Some(format!("invalid env_allowlist entry {pat:?}: {e}"));
            }
        }
        let mut drops: BTreeSet<&str> = BTreeSet::new();
        for entry in &self.drop_flags {
            let (flag, _) = parse_drop_entry(entry);
            if !flag.starts_with('-') || flag == "-" || flag == "--" {
                return Some(format!("invalid flag {entry:?} in drop_flags"));
            }
            if self.preserve_flags.contains_key(flag) {
                return Some(format!(
                    "flag {flag:?} is in both preserve_flags and drop_flags"
                ));
            }
            drops.insert(flag);
        }
        for flag in &self.drop_value_flags {
            if !flag.starts_with('-') || flag == "-" || flag == "--" {
                return Some(format!("invalid flag {flag:?} in drop_value_flags"));
            }
            if self.preserve_flags.contains_key(flag) {
                return Some(format!(
                    "flag {flag:?} is in both preserve_flags and drop_value_flags"
                ));
            }
            if self.flags.get(flag).is_some_and(|&a| a == FlagArity::None) {
                return Some(format!(
                    "flag {flag:?} has arity none in flags but is listed in drop_value_flags"
                ));
            }
            drops.insert(flag);
        }
        for (flag, prefixes) in &self.drop_value_prefixes {
            if !flag.starts_with('-') || flag == "-" || flag == "--" {
                return Some(format!("invalid flag {flag:?} in drop_value_prefixes"));
            }
            if self.preserve_flags.contains_key(flag) {
                return Some(format!(
                    "flag {flag:?} is in both preserve_flags and drop_value_prefixes"
                ));
            }
            if prefixes.len() > MAX_RESUME_FLAG_LIST {
                return Some(format!(
                    "drop_value_prefixes for {flag:?} exceeds {MAX_RESUME_FLAG_LIST} entries"
                ));
            }
            if prefixes.iter().any(|p| p.is_empty() || has_control_char(p)) {
                return Some(format!(
                    "drop_value_prefixes for {flag:?} contains empty or control-character entry"
                ));
            }
        }
        for flag in &self.keep_flags {
            if !flag.starts_with('-') || flag == "-" || flag == "--" {
                return Some(format!("invalid flag {flag:?} in keep_flags"));
            }
            if drops.contains(flag.as_str()) {
                return Some(format!("flag {flag:?} is in both keep_flags and drop_flags"));
            }
            if self.drop_prefixes.iter().any(|p| flag.starts_with(p)) {
                return Some(format!(
                    "flag {flag:?} is in keep_flags and matches drop_prefixes"
                ));
            }
        }
        let arities = self.all_checked_flags();
        for (flag, repl) in &self.replace_flags {
            if !flag.starts_with('-') || flag == "-" || flag == "--" {
                return Some(format!("invalid flag {flag:?} in replace_flags"));
            }
            if self.preserve_flags.contains_key(flag) {
                return Some(format!(
                    "flag {flag:?} is in both preserve_flags and replace_flags"
                ));
            }
            if drops.contains(flag.as_str()) {
                return Some(format!(
                    "flag {flag:?} is in both replace_flags and drop_flags"
                ));
            }
            if repl.len() > MAX_REPLACEMENT_TOKENS {
                return Some(format!(
                    "replace_flags for {flag:?} exceeds {MAX_REPLACEMENT_TOKENS} tokens"
                ));
            }
            for tok in repl {
                if tok.is_empty() || has_control_char(tok) {
                    return Some(format!(
                        "replace_flags for {flag:?} contains empty or control-character token"
                    ));
                }
                if tok.starts_with('-') && tok != "-" && tok != "--" {
                    let (_, pieces) = tokenize_flag_arg(tok, &arities, |f| {
                        drops.contains(f) || self.preserve_flags.contains_key(f)
                    });
                    for piece in pieces {
                        if self.preserve_flags.contains_key(&piece.flag)
                            || drops.contains(piece.flag.as_str())
                        {
                            return Some(format!(
                                "replace_flags for {flag:?} emits preserved or dropped flag {:?}",
                                piece.flag
                            ));
                        }
                    }
                }
            }
        }
        None
    }

    fn matches_drop_value_prefix(&self, flag: &str, vals: &[&str]) -> bool {
        let Some(prefixes) = self.drop_value_prefixes.get(flag) else {
            return false;
        };
        vals.iter().any(|val| {
            let trimmed = val.trim_start().to_ascii_lowercase();
            prefixes.iter().any(|pat| {
                let pat = pat.to_ascii_lowercase();
                if let Some(key) = pat.strip_suffix('=') {
                    trimmed.starts_with(&pat)
                        || trimmed
                            .strip_prefix(key)
                            .is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_whitespace()))
                } else {
                    trimmed.starts_with(&pat)
                }
            })
        })
    }

    fn rewrite_tables(&self) -> (BTreeMap<String, FlagArity>, BTreeSet<String>, BTreeSet<String>) {
        let mut arities = self.all_checked_flags();
        let mut drop_set = BTreeSet::new();
        for entry in &self.drop_flags {
            let (flag, takes_val) = parse_drop_entry(entry);
            drop_set.insert(flag.to_owned());
            if takes_val {
                arities.entry(flag.to_owned()).or_insert(FlagArity::One);
            }
        }
        for flag in &self.drop_value_flags {
            drop_set.insert(flag.clone());
            arities.entry(flag.clone()).or_insert(FlagArity::One);
        }
        for flag in self.drop_value_prefixes.keys() {
            arities.entry(flag.clone()).or_insert(FlagArity::One);
        }
        let keep_set: BTreeSet<String> = self.keep_flags.iter().cloned().collect();
        (arities, drop_set, keep_set)
    }

    /// Rewrites an argument slice (after `command` prefix or after `argv[0]`) according to
    /// `preserve_flags`, `drop_flags`, `drop_value_flags`, `drop_prefixes`, `drop_value_prefixes`,
    /// `keep_flags`, and optionally `replace_flags`. Preserves `--` and all positional arguments
    /// after `--`.
    pub fn rewrite_args(&self, args: &[String], apply_replacements: bool) -> Vec<String> {
        let (arities, drop_set, keep_set) = self.rewrite_tables();
        let allowlist_mode = !keep_set.is_empty();
        let action_for = |flag: &str| -> FlagAction<'_> {
            if self.preserve_flags.contains_key(flag) {
                FlagAction::Keep
            } else if let Some(repl) = self.replace_flags.get(flag) {
                if apply_replacements {
                    FlagAction::Replace(repl.as_slice())
                } else {
                    FlagAction::Keep
                }
            } else if drop_set.contains(flag) {
                FlagAction::Drop
            } else if allowlist_mode {
                if keep_set.contains(flag) {
                    FlagAction::Keep
                } else {
                    FlagAction::Drop
                }
            } else {
                FlagAction::Keep
            }
        };

        let mut out = Vec::with_capacity(args.len().min(MAX_RESUME_ARGV + 1));
        let mut i = 0;
        while i < args.len() {
            let tok = &args[i];
            if tok == "--" {
                out.extend(args[i..].iter().cloned());
                break;
            }
            if !self.preserve_flags.contains_key(tok)
                && self.drop_prefixes.iter().any(|p| tok.starts_with(p))
            {
                // Prefix-matched flags that also take a separate value (`--remote-send`, etc.)
                // consume their value via `arities`/`drop_value_flags`.
                let arity = arities.get(tok).copied().unwrap_or(FlagArity::None);
                i += 1;
                let _ = consume_arity_values(args, &mut i, arity, None);
                continue;
            }
            if tok == "-" || !tok.starts_with('-') {
                out.push(tok.clone());
                i += 1;
                continue;
            }

            let (is_bundle, pieces) = tokenize_flag_arg(tok, &arities, |t| {
                drop_set.contains(t) || keep_set.contains(t) || self.replace_flags.contains_key(t)
            });

            if !is_bundle {
                let piece = &pieces[0];
                let start = i;
                i += 1;
                let consumed =
                    consume_arity_values(args, &mut i, piece.arity, piece.inline_val);
                let mut action = action_for(&piece.flag);
                if matches!(action, FlagAction::Keep) && !self.preserve_flags.contains_key(&piece.flag)
                {
                    let vals: Vec<&str> = match piece.inline_val {
                        Some(v) => vec![v],
                        None => consumed.iter().map(String::as_str).collect(),
                    };
                    if self.matches_drop_value_prefix(&piece.flag, &vals) {
                        action = FlagAction::Drop;
                    }
                }
                match action {
                    FlagAction::Keep => out.extend(args[start..i].iter().cloned()),
                    FlagAction::Drop => {}
                    FlagAction::Replace(repl) => out.extend(repl.iter().cloned()),
                }
                continue;
            }

            // Bundled short flags (e.g. `-yq`, `-ds`, `-fN`).
            i += 1;
            let mut kept_bundle = String::new();
            let mut tail_extra_vals: &[String] = &[];
            let flush_kept = |buf: &mut String, out: &mut Vec<String>| {
                if !buf.is_empty() {
                    out.push(format!("-{buf}"));
                    buf.clear();
                }
            };
            let n_pieces = pieces.len();
            for (idx, piece) in pieces.iter().enumerate() {
                let is_last = idx + 1 == n_pieces;
                let consumed = if is_last {
                    consume_arity_values(args, &mut i, piece.arity, piece.inline_val)
                } else {
                    &[]
                };
                let mut action = action_for(&piece.flag);
                if is_last
                    && matches!(action, FlagAction::Keep)
                    && !self.preserve_flags.contains_key(&piece.flag)
                {
                    let vals: Vec<&str> = match piece.inline_val {
                        Some(v) => vec![v],
                        None => consumed.iter().map(String::as_str).collect(),
                    };
                    if self.matches_drop_value_prefix(&piece.flag, &vals) {
                        action = FlagAction::Drop;
                    }
                }
                match action {
                    FlagAction::Keep => {
                        kept_bundle.push_str(&piece.flag[1..]);
                        if let Some(iv) = piece.inline_val {
                            let eq_suffix = format!("={iv}");
                            if tok.ends_with(&eq_suffix) {
                                kept_bundle.push('=');
                            }
                            kept_bundle.push_str(iv);
                        }
                        if is_last {
                            tail_extra_vals = consumed;
                        }
                    }
                    FlagAction::Drop => {}
                    FlagAction::Replace(repl) => {
                        flush_kept(&mut kept_bundle, &mut out);
                        out.extend(repl.iter().cloned());
                    }
                }
            }
            if !kept_bundle.is_empty() {
                out.push(format!("-{kept_bundle}"));
                out.extend(tail_extra_vals.iter().cloned());
            }
        }
        // Cap at `MAX_RESUME_ARGV + 1` so downstream `validate_argv` fails closed on oversized inputs
        // instead of silently executing truncated arguments.
        out.truncate(MAX_RESUME_ARGV + 1);
        out
    }

    /// Lexically checks whether `argv` starts with `self.command` (using the rule's
    /// placeholder syntax, without filesystem canonicalization).
    pub fn matches_command_lexical(&self, argv: &[String]) -> bool {
        !self.command.is_empty()
            && argv.len() >= self.command.len()
            && self
                .command
                .iter()
                .zip(argv.iter())
                .all(|(pat, val)| match_element_lexical(pat, val))
    }

    /// Rewrites an OSC 7577 `argv`. Only preserves `self.command.len()` prefix tokens when
    /// `argv` lexically matches `self.command`; otherwise keeps only `argv[0]` so trailing flags
    /// on mismatched commands are still sanitized.
    pub fn rewrite_osc_argv(&self, argv: &[String], apply_replacements: bool) -> Vec<String> {
        let prefix_len = if self.matches_command_lexical(argv) {
            self.command.len()
        } else {
            1.min(argv.len())
        };
        let mut out = argv[..prefix_len].to_vec();
        let rewritten = self.rewrite_args(&argv[prefix_len..], apply_replacements);
        let remaining = (MAX_RESUME_ARGV + 1).saturating_sub(out.len());
        out.extend(rewritten.into_iter().take(remaining));
        out
    }

    /// Builds a resume `argv` for a detected foreground process (`detect = true`), using
    /// `self.command[0]` as the executable, injecting `self.resume_args` if not already
    /// present, and rewriting `args_after_prog`.
    pub fn synthesize_detected_argv(
        &self,
        args_after_prog: &[String],
        apply_replacements: bool,
    ) -> Vec<String> {
        let Some(prog) = self.command.first() else {
            return Vec::new();
        };
        let (arities, drop_set, keep_set) = self.rewrite_tables();
        let mut out = vec![prog.clone()];
        let rewritten = self.rewrite_args(args_after_prog, apply_replacements);
        let before_dd = rewritten.split(|a| a == "--").next().unwrap_or(&[]);
        let already_resuming = !self.resume_args.is_empty()
            && has_resume_args_before_dd(
                before_dd,
                &self.resume_args,
                &arities,
                |t| {
                    drop_set.contains(t)
                        || keep_set.contains(t)
                        || self.replace_flags.contains_key(t)
                },
            );
        if !already_resuming {
            for arg in &self.resume_args {
                if out.len() > MAX_RESUME_ARGV {
                    break;
                }
                out.push(arg.clone());
            }
        }
        let remaining = (MAX_RESUME_ARGV + 1).saturating_sub(out.len());
        out.extend(rewritten.into_iter().take(remaining));
        out
    }
}

fn match_element_lexical(pat: &str, value: &str) -> bool {
    if pat == "<uuid>" {
        let b = value.as_bytes();
        return b.len() == 36
            && b.iter().enumerate().all(|(i, &c)| {
                if matches!(i, 8 | 13 | 18 | 23) {
                    c == b'-'
                } else {
                    c.is_ascii_hexdigit()
                }
            });
    }
    if pat == "<id>" {
        let b = value.as_bytes();
        return !b.is_empty()
            && b.len() <= 128
            && b[0].is_ascii_alphanumeric()
            && b.iter()
                .all(|&c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-');
    }
    if pat.starts_with("<under:") && pat.ends_with('>') {
        return value.starts_with('/') && !value.split('/').any(|seg| seg == "." || seg == "..");
    }
    if let Some(alts) = pat
        .strip_prefix("<oneof:")
        .and_then(|s| s.strip_suffix('>'))
    {
        return alts.split('|').any(|a| a == value);
    }
    pat == value
}

fn has_resume_args_before_dd(
    before_dd: &[String],
    resume_args: &[String],
    arities: &BTreeMap<String, FlagArity>,
    extra_single: impl Fn(&str) -> bool,
) -> bool {
    if before_dd
        .windows(resume_args.len())
        .any(|w| w == resume_args)
    {
        return true;
    }
    let check_continue = resume_args.len() == 1 && resume_args[0] == "--continue";
    let subcmd = (!resume_args[0].starts_with('-')).then_some(resume_args[0].as_str());
    let mut i = 0;
    while i < before_dd.len() {
        let tok = &before_dd[i];
        if tok == "-" || !tok.starts_with('-') {
            if subcmd == Some(tok.as_str()) {
                return true;
            }
            i += 1;
            continue;
        }
        let (_, pieces) = tokenize_flag_arg(tok, arities, &extra_single);
        i += 1;
        let n_pieces = pieces.len();
        for (idx, piece) in pieces.iter().enumerate() {
            if check_continue && (piece.flag == "--continue" || piece.flag == "-c") {
                return true;
            }
            if idx + 1 == n_pieces {
                let _ = consume_arity_values(before_dd, &mut i, piece.arity, piece.inline_val);
            }
        }
    }
    false
}

impl Default for ResumeRule {
    fn default() -> Self {
        Self {
            name: String::new(),
            enabled: true,
            command: Vec::new(),
            dirs: Vec::new(),
            flags: BTreeMap::new(),
            preserve_flags: BTreeMap::new(),
            path_flags: Vec::new(),
            json_flags: Vec::new(),
            match_process: true,
            drop_flags: Vec::new(),
            drop_value_flags: Vec::new(),
            drop_prefixes: Vec::new(),
            drop_value_prefixes: BTreeMap::new(),
            keep_flags: Vec::new(),
            replace_flags: BTreeMap::new(),
            env_allowlist: Vec::new(),
            detect: false,
            resume_args: Vec::new(),
        }
    }
}

fn s(v: &[&str]) -> Vec<String> {
    v.iter().map(|x| (*x).to_owned()).collect()
}

fn flags(entries: &[(&str, FlagArity)]) -> BTreeMap<String, FlagArity> {
    entries.iter().map(|&(k, v)| (k.to_owned(), v)).collect()
}

fn safe_agent_env() -> Vec<String> {
    s(&[
        "VIRTUAL_ENV",
        "CONDA_DEFAULT_ENV",
        "NO_COLOR",
        "CLICOLOR",
        "FORCE_COLOR",
    ])
}

fn safe_tui_env() -> Vec<String> {
    s(&["NO_COLOR", "CLICOLOR", "FORCE_COLOR", "COLORTERM"])
}

/// Built-in trust rules for common agents and TUIs that support OSC 7577 or foreground
/// process resume (`detect = true`).
pub fn builtin_resume_rules() -> Vec<ResumeRule> {
    use FlagArity::*;
    vec![
        ResumeRule {
            name: "claude".into(),
            enabled: true,
            command: s(&["claude", "<oneof:--resume|-r>", "<id>"]),
            dirs: Vec::new(),
            flags: flags(&[
                ("--add-dir", Many),
                ("--agent", One),
                ("--allow-dangerously-skip-permissions", None),
                ("--allowed-tools", Many),
                ("--allowedTools", Many),
                ("--append-system-prompt", One),
                ("--betas", Many),
                ("--brief", None),
                ("--chrome", None),
                ("--continue", None),
                ("-c", None),
                ("--dangerously-skip-permissions", None),
                ("--debug", Optional),
                ("--disallowed-tools", Many),
                ("--disallowedTools", Many),
                ("--effort", One),
                ("--fallback-model", One),
                ("--ide", None),
                ("--max-budget-usd", One),
                ("--max-turns", One),
                ("--mcp-config", Many),
                ("--model", One),
                ("--no-chrome", None),
                ("--no-session-persistence", None),
                ("--permission-mode", One),
                ("--permission-prompt-tool", One),
                ("--plugin-dir", Many),
                ("--print", None),
                ("-p", None),
                ("--setting-sources", One),
                ("--settings", One),
                ("--strict-mcp-config", None),
                ("--system-prompt", One),
                ("--tools", Many),
                ("--verbose", None),
                ("-d", Optional),
                ("-w", Optional),
                ("--worktree", Optional),
            ]),
            // Launch options that restrict what Claude may do: a resume must carry each over.
            preserve_flags: flags(&[
                ("--disallowed-tools", Many),
                ("--disallowedTools", Many),
                ("--mcp-config", Many),
                ("--permission-mode", One),
                ("--restricted", None),
                ("--setting-sources", One),
                ("--settings", One),
                ("--strict-mcp-config", None),
                ("--tools", Many),
            ]),
            path_flags: s(&["--mcp-config", "--settings"]),
            json_flags: s(&["--mcp-config", "--settings"]),
            match_process: true,
            drop_flags: s(&[
                "--dangerously-skip-permissions",
                "--allow-dangerously-skip-permissions",
                "-p",
                "--print",
            ]),
            env_allowlist: safe_agent_env(),
            resume_args: s(&["--continue"]),
            ..Default::default()
        },
        ResumeRule {
            name: "codex".into(),
            enabled: true,
            command: s(&["codex", "resume", "<id>"]),
            dirs: Vec::new(),
            flags: flags(&[
                ("--cd", One),
                ("-C", One),
                ("--dangerously-bypass-approvals-and-sandbox", None),
                ("--full-auto", None),
                ("--model", One),
                ("-m", One),
                ("--oss", None),
                ("--search", None),
                ("--yolo", None),
            ]),
            // Sandbox and approval policy, given directly, through a config override or a
            // profile: a resume must carry each over (short forms too, `-sread-only` included).
            preserve_flags: flags(&[
                ("--ask-for-approval", One),
                ("--config", One),
                ("--profile", One),
                ("--sandbox", One),
                ("-a", One),
                ("-c", One),
                ("-p", One),
                ("-s", One),
            ]),
            path_flags: s(&["--cd", "-C"]),
            json_flags: Vec::new(),
            match_process: true,
            drop_flags: s(&["--dangerously-bypass-approvals-and-sandbox", "--yolo"]),
            env_allowlist: safe_agent_env(),
            resume_args: s(&["resume", "--last"]),
            ..Default::default()
        },
        ResumeRule {
            name: "gemini".into(),
            enabled: true,
            command: s(&["gemini", "<oneof:--resume|-r>", "<id>"]),
            dirs: Vec::new(),
            flags: flags(&[
                ("--allowed-mcp-server-names", Many),
                ("--allowed-tools", Many),
                ("--approval-mode", One),
                ("--debug", None),
                ("-d", None),
                ("--include-directories", Many),
                ("--model", One),
                ("-m", One),
                ("--prompt", One),
                ("-p", One),
                ("--sandbox", None),
                ("-s", None),
                ("--yolo", None),
                ("-y", None),
            ]),
            preserve_flags: flags(&[
                ("--allowed-mcp-server-names", Many),
                ("--allowed-tools", Many),
                ("--approval-mode", One),
                ("--sandbox", None),
                ("-s", None),
            ]),
            drop_flags: s(&["--yolo", "-y"]),
            drop_value_flags: s(&["-p", "--prompt"]),
            env_allowlist: safe_agent_env(),
            ..Default::default()
        },
        ResumeRule {
            name: "opencode".into(),
            enabled: true,
            command: s(&["opencode", "<oneof:--session|-s>", "<id>"]),
            dirs: Vec::new(),
            flags: flags(&[
                ("--agent", One),
                ("--auto-approve", None),
                ("--continue", None),
                ("-c", None),
                ("--model", One),
                ("-m", One),
                ("--yolo", None),
            ]),
            drop_flags: s(&["--auto-approve", "--yolo"]),
            env_allowlist: safe_agent_env(),
            resume_args: s(&["--continue"]),
            ..Default::default()
        },
        ResumeRule {
            name: "aider".into(),
            enabled: true,
            command: s(&["aider"]),
            flags: flags(&[
                ("--auto-commits", None),
                ("--dark-mode", None),
                ("--light-mode", None),
                ("--message", One),
                ("--message-file", One),
                ("-m", One),
                ("--model", One),
                ("--no-auto-commits", None),
                ("--restore-chat-history", None),
                ("--vim", None),
                ("--watch-files", None),
                ("--yes", None),
                ("--yes-always", None),
                ("-y", None),
            ]),
            drop_flags: s(&["--yes-always", "--yes", "-y"]),
            drop_value_flags: s(&["-m", "--message", "--message-file"]),
            env_allowlist: safe_agent_env(),
            resume_args: s(&["--restore-chat-history"]),
            ..Default::default()
        },
        ResumeRule {
            name: "pi".into(),
            enabled: true,
            command: s(&["pi", "--session", "<id>"]),
            flags: flags(&[
                ("--auto-approve", None),
                ("--continue", None),
                ("--model", One),
                ("--yolo", None),
            ]),
            drop_flags: s(&["--auto-approve", "--yolo"]),
            env_allowlist: safe_agent_env(),
            resume_args: s(&["--continue"]),
            ..Default::default()
        },
        ResumeRule {
            name: "agy".into(),
            enabled: true,
            command: s(&["agy", "--conversation", "<id>"]),
            env_allowlist: safe_agent_env(),
            resume_args: s(&["--continue"]),
            ..Default::default()
        },
        ResumeRule {
            name: "nvim".into(),
            enabled: true,
            command: s(&["nvim"]),
            flags: flags(&[
                ("-M", None),
                ("-O", None),
                ("-R", None),
                ("-d", None),
                ("-n", None),
                ("-o", None),
                ("-p", None),
                ("--noplugin", None),
            ]),
            drop_flags: s(&["--headless", "--embed"]),
            drop_value_flags: s(&[
                "-c",
                "--cmd",
                "-S",
                "-u",
                "--startuptime",
                "-W",
                "-w",
                "-l",
                "-s",
                "--remote-send",
                "--remote-expr",
            ]),
            drop_prefixes: s(&["+", "--remote"]),
            env_allowlist: safe_tui_env(),
            ..Default::default()
        },
        ResumeRule {
            name: "vim".into(),
            enabled: true,
            command: s(&["vim"]),
            flags: flags(&[
                ("-M", None),
                ("-O", None),
                ("-R", None),
                ("-d", None),
                ("-n", None),
                ("-o", None),
                ("-p", None),
                ("--noplugin", None),
            ]),
            drop_flags: s(&["--headless", "--embed"]),
            drop_value_flags: s(&[
                "-c",
                "--cmd",
                "-S",
                "-u",
                "--startuptime",
                "-W",
                "-w",
                "-l",
                "-s",
                "--remote-send",
                "--remote-expr",
            ]),
            drop_prefixes: s(&["+", "--remote"]),
            env_allowlist: safe_tui_env(),
            ..Default::default()
        },
        ResumeRule {
            name: "htop".into(),
            enabled: true,
            command: s(&["htop"]),
            flags: flags(&[
                ("-C", None),
                ("--no-color", None),
                ("-d", One),
                ("--delay", One),
                ("-p", One),
                ("--pid", One),
                ("--readonly", None),
                ("-s", One),
                ("--sort-key", One),
                ("-t", None),
                ("--tree", None),
                ("-u", One),
                ("--user", One),
            ]),
            env_allowlist: safe_tui_env(),
            ..Default::default()
        },
        ResumeRule {
            name: "btop".into(),
            enabled: true,
            command: s(&["btop"]),
            flags: flags(&[
                ("--low-color", None),
                ("-p", One),
                ("--preset", One),
                ("--tty_on", None),
                ("-u", One),
                ("--update", One),
                ("--utf-force", None),
            ]),
            env_allowlist: safe_tui_env(),
            ..Default::default()
        },
        ResumeRule {
            name: "lazygit".into(),
            enabled: true,
            command: s(&["lazygit"]),
            flags: flags(&[
                ("-f", One),
                ("--filter", One),
                ("-g", One),
                ("--git-dir", One),
                ("-p", One),
                ("--path", One),
                ("--screen-mode", One),
                ("-sm", One),
                ("-w", One),
                ("--work-tree", One),
            ]),
            path_flags: s(&["-p", "--path", "-w", "--work-tree", "-g", "--git-dir"]),
            env_allowlist: safe_tui_env(),
            ..Default::default()
        },
        ResumeRule {
            name: "ssh".into(),
            enabled: true,
            command: s(&["ssh"]),
            flags: flags(&[
                ("-4", None),
                ("-6", None),
                ("-A", None),
                ("-B", One),
                ("-C", None),
                ("-D", One),
                ("-E", One),
                ("-F", One),
                ("-I", One),
                ("-J", One),
                ("-K", None),
                ("-L", One),
                ("-M", None),
                ("-N", None),
                ("-O", One),
                ("-Q", One),
                ("-R", One),
                ("-S", One),
                ("-T", None),
                ("-V", None),
                ("-W", One),
                ("-X", None),
                ("-Y", None),
                ("-a", None),
                ("-b", One),
                ("-c", One),
                ("-f", None),
                ("-g", None),
                ("-i", One),
                ("-k", None),
                ("-l", One),
                ("-m", One),
                ("-n", None),
                ("-o", One),
                ("-p", One),
                ("-q", None),
                ("-s", None),
                ("-t", None),
                ("-v", None),
                ("-w", One),
                ("-x", None),
                ("-y", None),
            ]),
            path_flags: s(&["-F", "-i", "-S", "-E"]),
            drop_flags: s(&["-f", "-O", "-M"]),
            drop_value_prefixes: BTreeMap::from([(
                "-o".to_owned(),
                s(&[
                    "proxycommand=",
                    "localcommand=",
                    "permitlocalcommand=",
                    "knownhostscommand=",
                    "pkcs11provider=",
                    "securitykeyprovider=",
                    "remotecommand=",
                ]),
            )]),
            env_allowlist: s(&["LANG", "LC_*"]),
            ..Default::default()
        },
    ]
}

fn push_unique(target: &mut Vec<String>, items: &[String]) {
    for item in items {
        if !target.contains(item) {
            target.push(item.clone());
        }
    }
}

/// Effective trust rules: built-ins (when `include_defaults`) merged with user rules.
///
/// A user rule with the same `name` as a built-in rule disables it when `enabled = false`,
/// extends/restricts it when `command`, `flags` and `preserve_flags` are omitted, or replaces
/// it when any of them is provided (keeping the built-in's `command`, `preserve_flags`, and
/// safety drops where the user rule leaves them empty).
fn merge_resume_rules(include_defaults: bool, user: &[ResumeRule]) -> Vec<ResumeRule> {
    let mut rules = if include_defaults {
        builtin_resume_rules()
    } else {
        Vec::new()
    };
    for u in user {
        if !u.name.is_empty()
            && let Some(idx) = rules.iter().position(|r| r.name == u.name)
        {
            if !u.enabled {
                rules.remove(idx);
            } else if u.command.is_empty() && u.flags.is_empty() && u.preserve_flags.is_empty() {
                let existing = &mut rules[idx];
                if !u.dirs.is_empty() {
                    existing.dirs = u.dirs.clone();
                }
                existing.match_process = u.match_process;
                // More flags that name a file: only ever more restrictions. Inline JSON stays
                // as the built-in allows it.
                push_unique(&mut existing.path_flags, &u.path_flags);
                push_unique(&mut existing.drop_flags, &u.drop_flags);
                push_unique(&mut existing.drop_value_flags, &u.drop_value_flags);
                push_unique(&mut existing.drop_prefixes, &u.drop_prefixes);
                for (k, v) in &u.drop_value_prefixes {
                    let entry = existing.drop_value_prefixes.entry(k.clone()).or_default();
                    push_unique(entry, v);
                }
                if !u.keep_flags.is_empty() {
                    existing.keep_flags = u.keep_flags.clone();
                }
                for (k, v) in &u.replace_flags {
                    existing.replace_flags.insert(k.clone(), v.clone());
                }
                push_unique(&mut existing.env_allowlist, &u.env_allowlist);
                if u.detect {
                    existing.detect = true;
                }
                if !u.resume_args.is_empty() {
                    existing.resume_args = u.resume_args.clone();
                }
            } else {
                let mut replacement = u.clone();
                if replacement.command.is_empty() {
                    replacement.command = rules[idx].command.clone();
                }
                if replacement.preserve_flags.is_empty() {
                    replacement.preserve_flags = rules[idx].preserve_flags.clone();
                }
                // Never fewer: what names a file in the built-in still does. Inline JSON only
                // where the built-in takes it (an override can't widen it for those flags).
                push_unique(&mut replacement.path_flags, &rules[idx].path_flags);
                let builtin_json = rules[idx].json_flags.clone();
                let builtin_paths = rules[idx].path_flags.clone();
                replacement
                    .json_flags
                    .retain(|f| !builtin_paths.contains(f) || builtin_json.contains(f));
                push_unique(&mut replacement.json_flags, &builtin_json);
                // Consistently keep built-in safety drops in both extend and replace branches
                // so conflicting `keep_flags` rejects identically in both modes.
                push_unique(&mut replacement.drop_flags, &rules[idx].drop_flags);
                push_unique(
                    &mut replacement.drop_value_flags,
                    &rules[idx].drop_value_flags,
                );
                push_unique(&mut replacement.drop_prefixes, &rules[idx].drop_prefixes);
                for (k, v) in &rules[idx].drop_value_prefixes {
                    let entry = replacement
                        .drop_value_prefixes
                        .entry(k.clone())
                        .or_default();
                    push_unique(entry, v);
                }
                rules[idx] = replacement;
            }
            continue;
        }
        if u.enabled && !u.command.is_empty() {
            rules.push(u.clone());
        }
    }
    rules.retain(|r| r.enabled && !r.command.is_empty());
    rules
}

/// The trust rules in effect: the built-ins (if `include_defaults`) with the user's overrides
/// and additions. Rules with conflicting or invalid settings are left out (see
/// [`resume_rule_warnings`]).
pub fn resolve_resume_rules(include_defaults: bool, user: &[ResumeRule]) -> Vec<ResumeRule> {
    let mut rules = merge_resume_rules(include_defaults, user);
    rules.retain(|r| r.rule_error().is_none());
    rules
}

/// One warning per rule [`resolve_resume_rules`] leaves out because of conflicts or invalid fields.
pub fn resume_rule_warnings(include_defaults: bool, user: &[ResumeRule]) -> Vec<String> {
    merge_resume_rules(include_defaults, user)
        .iter()
        .filter_map(|r| {
            r.rule_error()
                .map(|err| format!("resume rule {:?}: {err}; rule ignored", r.name))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An override that replaces a built-in rule keeps the built-in's file flags: a relative
    /// path in them stays untrusted.
    #[test]
    fn an_override_keeps_the_builtin_file_flags() {
        let user = ResumeRule {
            name: "claude".into(),
            flags: BTreeMap::from([("--model".to_owned(), FlagArity::One)]),
            ..Default::default()
        };
        let rules = merge_resume_rules(true, std::slice::from_ref(&user));
        let claude = rules.iter().find(|r| r.name == "claude").unwrap();
        assert!(claude.path_flags.iter().any(|f| f == "--settings"));
        assert!(claude.path_flags.iter().any(|f| f == "--mcp-config"));
        // Inline JSON stays as the built-in takes it.
        assert!(claude.json_flags.iter().any(|f| f == "--settings"));

        // An override that only adds a file flag adds it, keeping the rest of the built-in.
        let more = ResumeRule {
            name: "claude".into(),
            path_flags: vec!["--plugin-dir".into()],
            ..Default::default()
        };
        let rules = merge_resume_rules(true, std::slice::from_ref(&more));
        let claude = rules.iter().find(|r| r.name == "claude").unwrap();
        assert!(claude.path_flags.iter().any(|f| f == "--plugin-dir"));
        assert!(claude.path_flags.iter().any(|f| f == "--settings"));
        assert!(!claude.flags.is_empty() && !claude.preserve_flags.is_empty());
        assert!(!claude.json_flags.iter().any(|f| f == "--plugin-dir"));
    }

    #[test]
    fn a_flag_with_two_arities_drops_the_rule() {
        let mut both = ResumeRule {
            name: "tool".into(),
            command: vec!["tool".into()],
            ..Default::default()
        };
        both.flags.insert("--deny".into(), FlagArity::One);
        both.preserve_flags.insert("--deny".into(), FlagArity::Many);
        assert_eq!(both.conflicting_flag(), Some("--deny"));
        assert!(resolve_resume_rules(false, std::slice::from_ref(&both)).is_empty());
        let w = resume_rule_warnings(false, std::slice::from_ref(&both));
        assert_eq!(w.len(), 1, "{w:?}");
        assert!(w[0].contains("--deny"));

        // The same arity in both maps is fine.
        both.flags.insert("--deny".into(), FlagArity::Many);
        assert_eq!(
            resolve_resume_rules(false, std::slice::from_ref(&both)).len(),
            1
        );
        assert!(resume_rule_warnings(false, std::slice::from_ref(&both)).is_empty());

        // No built-in rule is ambiguous.
        let builtin = builtin_resume_rules();
        assert!(builtin.iter().all(|r| r.conflicting_flag().is_none()));
        // An override's `flags` against a built-in's inherited `preserve_flags`: Claude keeps
        // `--tools` (`Many`), and an override giving it `One` drops the rule.
        let claude = builtin.iter().find(|r| r.name == "claude").unwrap();
        assert_eq!(claude.preserve_flags.get("--tools"), Some(&FlagArity::Many));
        let mut over = ResumeRule {
            name: "claude".into(),
            ..Default::default()
        };
        over.flags.insert("--tools".into(), FlagArity::One);
        assert!(
            !resolve_resume_rules(true, std::slice::from_ref(&over))
                .iter()
                .any(|r| r.name == "claude")
        );
        let w = resume_rule_warnings(true, &[over]);
        assert_eq!(w.len(), 1, "{w:?}");
        assert!(w[0].contains("claude") && w[0].contains("--tools"), "{w:?}");
    }

    #[test]
    fn resolves_builtin_overrides_and_disables() {
        let user = vec![
            ResumeRule {
                name: "codex".into(),
                enabled: false,
                ..Default::default()
            },
            ResumeRule {
                name: "claude".into(),
                dirs: s(&["~/code"]),
                ..Default::default()
            },
            ResumeRule {
                name: "nvim".into(),
                command: s(&["nvim", "-S", "<under:~/.local/state/nvim/sessions>"]),
                ..Default::default()
            },
        ];
        let rules = resolve_resume_rules(true, &user);
        assert!(!rules.iter().any(|r| r.name == "codex"));
        let claude = rules.iter().find(|r| r.name == "claude").unwrap();
        assert_eq!(claude.dirs, s(&["~/code"]));
        assert!(!claude.command.is_empty());
        assert!(!claude.flags.is_empty());
        let nvim = rules.iter().find(|r| r.name == "nvim").unwrap();
        assert_eq!(
            nvim.command,
            s(&["nvim", "-S", "<under:~/.local/state/nvim/sessions>"])
        );
    }

    #[test]
    fn preserved_arity_wins_over_flags() {
        let rule = ResumeRule {
            command: s(&["x"]),
            flags: flags(&[("--deny", FlagArity::One), ("--model", FlagArity::One)]),
            preserve_flags: flags(&[("--deny", FlagArity::Many)]),
            ..Default::default()
        };
        let all = rule.all_checked_flags();
        assert_eq!(all["--deny"], FlagArity::Many);
        assert_eq!(all["--model"], FlagArity::One);
    }

    #[test]
    fn builtin_rules_preserve_launch_restrictions() {
        let rules = builtin_resume_rules();
        let claude = rules.iter().find(|r| r.name == "claude").unwrap();
        for f in [
            "--tools",
            "--permission-mode",
            "--restricted",
            "--settings",
            "--setting-sources",
        ] {
            assert!(claude.preserve_flags.contains_key(f), "{f}");
        }
        let codex = rules.iter().find(|r| r.name == "codex").unwrap();
        for f in [
            "--sandbox",
            "-s",
            "--ask-for-approval",
            "-a",
            "-c",
            "--config",
        ] {
            assert!(codex.preserve_flags.contains_key(f), "{f}");
        }
    }

    #[test]
    fn defaults_off_leaves_only_full_user_rules() {
        let user = vec![
            ResumeRule {
                name: "claude".into(),
                dirs: s(&["~/code"]),
                ..Default::default()
            },
            ResumeRule {
                name: "lazygit".into(),
                command: s(&["lazygit"]),
                ..Default::default()
            },
        ];
        let rules = resolve_resume_rules(false, &user);
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].name, "lazygit");
    }

    #[test]
    fn builtin_rules_strip_dangerous_bypass_flags() {
        let rules = builtin_resume_rules();
        assert!(rules.iter().all(|r| r.rule_error().is_none()));
        for name in [
            "claude", "codex", "gemini", "opencode", "aider", "pi", "agy", "nvim", "vim", "htop",
            "btop", "lazygit", "ssh",
        ] {
            assert!(rules.iter().any(|r| r.name == name), "missing {name}");
        }

        let claude = rules.iter().find(|r| r.name == "claude").unwrap();
        assert_eq!(
            claude.rewrite_osc_argv(
                &s(&[
                    "claude",
                    "--resume",
                    "sess-1",
                    "--dangerously-skip-permissions",
                    "--allow-dangerously-skip-permissions",
                    "--model",
                    "opus",
                    "--permission-mode",
                    "plan",
                ]),
                true,
            ),
            s(&[
                "claude",
                "--resume",
                "sess-1",
                "--model",
                "opus",
                "--permission-mode",
                "plan"
            ])
        );

        let codex = rules.iter().find(|r| r.name == "codex").unwrap();
        assert_eq!(
            codex.rewrite_osc_argv(
                &s(&[
                    "codex",
                    "resume",
                    "sess-2",
                    "--dangerously-bypass-approvals-and-sandbox",
                    "--yolo",
                    "-sread-only",
                    "--model=o3",
                ]),
                true,
            ),
            s(&["codex", "resume", "sess-2", "-sread-only", "--model=o3"])
        );

        let gemini = rules.iter().find(|r| r.name == "gemini").unwrap();
        assert_eq!(
            gemini.rewrite_osc_argv(
                &s(&["gemini", "-r", "g1", "--yolo", "-y", "--model", "pro"]),
                true,
            ),
            s(&["gemini", "-r", "g1", "--model", "pro"])
        );
    }

    #[test]
    fn flag_rewriting_handles_equals_values_short_bundles_keep_and_double_dash() {
        let rule = ResumeRule {
            name: "tool".into(),
            command: s(&["tool"]),
            flags: flags(&[
                ("--model", FlagArity::One),
                ("--max-turns", FlagArity::One),
                ("--verbose", FlagArity::None),
            ]),
            preserve_flags: flags(&[("--sandbox", FlagArity::One)]),
            drop_flags: s(&["--unsafe", "--token=*", "-y"]),
            drop_value_flags: s(&["--secret"]),
            ..Default::default()
        };

        // Drops `--unsafe`, `--unsafe=1`, `--token val`, `--token=val`, `--secret val`, `-y`,
        // strips `-y` from `-yq` bundle, preserves `--` and positional args after it untouched.
        let rewritten = rule.rewrite_args(
            &s(&[
                "--unsafe",
                "--unsafe=true",
                "--token",
                "tok1",
                "--token=tok2",
                "--secret",
                "pw",
                "-yq",
                "--model",
                "opus",
                "--sandbox",
                "strict",
                "pos1",
                "--",
                "--unsafe",
                "--secret",
                "literal",
            ]),
            false,
        );
        assert_eq!(
            rewritten,
            s(&[
                "-q",
                "--model",
                "opus",
                "--sandbox",
                "strict",
                "pos1",
                "--",
                "--unsafe",
                "--secret",
                "literal",
            ])
        );

        // `keep_flags` allowlist keeps only listed flags + `preserve_flags`, and drops
        // unlisted value-taking flags along with their values.
        let allowlist = ResumeRule {
            keep_flags: s(&["--model"]),
            ..rule.clone()
        };
        assert_eq!(
            allowlist.rewrite_args(
                &s(&[
                    "--verbose",
                    "--max-turns",
                    "10",
                    "--model=sonnet",
                    "--sandbox",
                    "read-only",
                    "pos1",
                    "--",
                    "--verbose",
                ]),
                false,
            ),
            s(&[
                "--model=sonnet",
                "--sandbox",
                "read-only",
                "pos1",
                "--",
                "--verbose"
            ])
        );
    }

    #[test]
    fn synthesize_detected_argv_injects_resume_args_without_duplicating() {
        let rules = builtin_resume_rules();
        let claude = rules.iter().find(|r| r.name == "claude").unwrap();
        assert_eq!(
            claude.synthesize_detected_argv(
                &s(&["--dangerously-skip-permissions", "--model", "opus"]),
                true,
            ),
            s(&["claude", "--continue", "--model", "opus"])
        );
        assert_eq!(
            claude.synthesize_detected_argv(&s(&["--continue", "--model", "opus"]), true),
            s(&["claude", "--continue", "--model", "opus"])
        );

        let codex = rules.iter().find(|r| r.name == "codex").unwrap();
        assert_eq!(
            codex.synthesize_detected_argv(&s(&["--yolo", "-m", "o3"]), true),
            s(&["codex", "resume", "--last", "-m", "o3"])
        );
        assert_eq!(
            codex.synthesize_detected_argv(&s(&["resume", "abc123", "--yolo"]), true),
            s(&["codex", "resume", "abc123"])
        );
    }

    #[test]
    fn invalid_rules_and_conflicts_warn_and_are_dropped() {
        let drop_preserved = ResumeRule {
            name: "bad1".into(),
            command: s(&["x"]),
            preserve_flags: flags(&[("--sandbox", FlagArity::One)]),
            drop_flags: s(&["--sandbox"]),
            ..Default::default()
        };
        assert!(drop_preserved.rule_error().is_some());
        assert!(resolve_resume_rules(false, std::slice::from_ref(&drop_preserved)).is_empty());

        let keep_and_drop = ResumeRule {
            name: "bad2".into(),
            command: s(&["x"]),
            keep_flags: s(&["--model"]),
            drop_flags: s(&["--model"]),
            ..Default::default()
        };
        assert!(keep_and_drop.rule_error().is_some());

        let denied_env = ResumeRule {
            name: "bad3".into(),
            command: s(&["x"]),
            env_allowlist: s(&["LD_PRELOAD"]),
            ..Default::default()
        };
        assert!(denied_env.rule_error().is_some());
        assert!(!resume_rule_warnings(false, &[denied_env]).is_empty());

        let bad_wildcard = ResumeRule {
            name: "bad4".into(),
            command: s(&["x"]),
            env_allowlist: s(&["AWS_*"]),
            ..Default::default()
        };
        assert!(bad_wildcard.rule_error().is_some());
    }

    #[test]
    fn env_allowlist_validates_denylist_wildcards_and_bounds() {
        assert!(validate_env_pattern("LC_*").is_ok());
        assert!(validate_env_pattern("VIRTUAL_ENV").is_ok());
        assert!(validate_env_pattern("SSH_AUTH_SOCK").is_ok()); // explicit exact opt-in allowed
        assert!(validate_env_pattern("*").is_err());
        assert!(validate_env_pattern("A*").is_err());
        assert!(validate_env_pattern("AWS_*").is_err());
        assert!(validate_env_pattern("ANTHROPIC_*").is_err());
        assert!(validate_env_pattern("LD_PRELOAD").is_err());
        assert!(validate_env_pattern("DYLD_INSERT_LIBRARIES").is_err());
        assert!(validate_env_pattern("OSC7577_TOKEN").is_err());
        assert!(validate_env_pattern("THURM_RESUME_TICKET").is_err());
        assert!(validate_env_pattern("BAD=NAME").is_err());
        assert!(validate_env_pattern("123BAD").is_err());

        let allow = s(&["LC_*", "MYAPP_*", "SSH_AUTH_SOCK"]);
        let filtered = filter_allowed_env(
            &allow,
            [
                ("LC_ALL", "en_US.UTF-8"),
                ("MYAPP_ENV", "prod"),
                ("MYAPP_SECRET_KEY", "s3cr3t"),
                ("MYAPP_API_TOKEN", "tok"),
                ("AWS_SECRET_ACCESS_KEY", "aws"),
                ("ANTHROPIC_API_KEY", "ant"),
                ("OPENAI_API_KEY", "oai"),
                ("GITHUB_TOKEN", "gh"),
                ("SSH_AUTH_SOCK", "/tmp/agent.sock"),
                ("LD_PRELOAD", "/tmp/evil.so"),
                ("OSC7577_TOKEN", "secret"),
                ("THURM_RESUME_TICKET", "t"),
                ("BAD_NUL", "a\0b"),
                ("LC_CTYPE", "bad\nline"),
                ("LC_ALL", "duplicate-ignored"),
            ],
        );
        assert_eq!(
            filtered,
            vec![
                ("LC_ALL".into(), "en_US.UTF-8".into()),
                ("MYAPP_ENV".into(), "prod".into()),
                ("SSH_AUTH_SOCK".into(), "/tmp/agent.sock".into()),
            ]
        );
    }

    #[test]
    fn toml_parses_v2_resume_rule_fields_and_env_alias() {
        let cfg = crate::Config::parse(
            r#"
            [session]
            resume_detect_foreground = true
            [[session.resume_rules]]
            name = "ssh"
            detect = true
            env = ["SSH_AUTH_SOCK"]
            drop_flags = ["-X"]
            [[session.resume_rules]]
            name = "claude"
            keep_flags = ["--model"]
            "#,
        )
        .unwrap();
        assert!(cfg.session.resume_detect_foreground);
        let rules = cfg.resume_rules();
        let ssh = rules.iter().find(|r| r.name == "ssh").unwrap();
        assert!(ssh.detect);
        assert!(ssh.env_allowlist.contains(&"SSH_AUTH_SOCK".to_owned()));
        assert!(ssh.env_allowlist.contains(&"LC_*".to_owned()));
        assert!(ssh.drop_flags.contains(&"-f".to_owned()));
        assert!(ssh.drop_flags.contains(&"-X".to_owned()));

        let claude = rules.iter().find(|r| r.name == "claude").unwrap();
        assert_eq!(claude.keep_flags, s(&["--model"]));
        assert!(
            claude
                .drop_flags
                .contains(&"--dangerously-skip-permissions".to_owned())
        );
        assert!(claude.preserve_flags.contains_key("--permission-mode"));
    }

    #[test]
    fn p0_bundled_short_flags_equals_and_bundle_replace_order() {
        let rules = builtin_resume_rules();
        let gemini = rules.iter().find(|r| r.name == "gemini").unwrap();
        assert_eq!(gemini.rewrite_args(&s(&["-ys", "-y=true"]), false), s(&["-s"]));

        let ssh = rules.iter().find(|r| r.name == "ssh").unwrap();
        assert_eq!(ssh.rewrite_args(&s(&["-fN", "-4"]), false), s(&["-N", "-4"]));

        let codex = rules.iter().find(|r| r.name == "codex").unwrap();
        assert_eq!(
            split_flag_token("-s=read-only", &codex.all_checked_flags()),
            ("-s", Some("read-only"))
        );

        let custom = ResumeRule {
            name: "tool".into(),
            command: s(&["tool"]),
            flags: flags(&[("-s", FlagArity::One)]),
            drop_flags: s(&["-y"]),
            replace_flags: BTreeMap::from([("-b".to_owned(), s(&["--beta"]))]),
            ..Default::default()
        };
        assert_eq!(
            custom.rewrite_args(&s(&["-abc"]), true),
            s(&["-a", "--beta", "-c"])
        );
        assert_eq!(
            custom.rewrite_args(&s(&["-absfoo"]), true),
            s(&["-a", "--beta", "-sfoo"])
        );
    }

    #[test]
    fn p0_rewrite_osc_argv_only_skips_prefix_when_command_matches() {
        let rules = builtin_resume_rules();
        let claude = rules.iter().find(|r| r.name == "claude").unwrap();
        assert_eq!(
            claude.rewrite_osc_argv(
                &s(&["claude", "--dangerously-skip-permissions", "--continue"]),
                false
            ),
            s(&["claude", "--continue"])
        );
    }

    #[test]
    fn p1_replace_flags_validation_allowlist_and_merge_consistency() {
        let rule = ResumeRule {
            name: "tool".into(),
            command: s(&["tool"]),
            keep_flags: s(&["--model"]),
            replace_flags: BTreeMap::from([("--old".to_owned(), s(&["--new"]))]),
            ..Default::default()
        };
        assert_eq!(
            rule.rewrite_args(&s(&["--old", "--model=x", "--extra"]), false),
            s(&["--old", "--model=x"])
        );
        assert_eq!(
            rule.rewrite_args(&s(&["--old", "--model=x", "--extra"]), true),
            s(&["--new", "--model=x"])
        );

        let overlap_drop = ResumeRule {
            name: "bad_overlap".into(),
            command: s(&["t"]),
            drop_flags: s(&["--old"]),
            replace_flags: BTreeMap::from([("--old".to_owned(), s(&["--new"]))]),
            ..Default::default()
        };
        assert!(overlap_drop.rule_error().is_some());

        for bad_tok in [s(&[""]), s(&["--danger"]), s(&["--danger=1"]), s(&["-yq"])] {
            let emits_bad = ResumeRule {
                name: "bad_repl".into(),
                command: s(&["t"]),
                preserve_flags: flags(&[("--danger", FlagArity::None)]),
                drop_flags: s(&["-y"]),
                replace_flags: BTreeMap::from([("--old".to_owned(), bad_tok)]),
                ..Default::default()
            };
            assert!(emits_bad.rule_error().is_some());
        }

        // Extend AND replace branches must consistently reject re-allowing built-in safety drops.
        let extend = ResumeRule {
            name: "claude".into(),
            keep_flags: s(&["--dangerously-skip-permissions"]),
            ..Default::default()
        };
        let replace = ResumeRule {
            name: "claude".into(),
            flags: flags(&[("--model", FlagArity::One)]),
            keep_flags: s(&["--dangerously-skip-permissions"]),
            ..Default::default()
        };
        assert!(
            !resolve_resume_rules(true, &[extend])
                .iter()
                .any(|r| r.name == "claude")
        );
        assert!(
            !resolve_resume_rules(true, &[replace])
                .iter()
                .any(|r| r.name == "claude")
        );
    }

    #[test]
    fn p1_env_denylist_wildcards_and_case_insensitivity() {
        for denied in [
            "PATH",
            "HOME",
            "SHELL",
            "PYTHONPATH",
            "GIT_SSH_COMMAND",
            "OSC7577_CUSTOM",
            "SSLKEYLOGFILE",
            "NVIM_APPNAME",
            "VIMINIT",
            "BASH_*",
            "OSC7577_*",
            "GIT_*",
            "XDG_*",
            "SSH_*",
            "aws_*",
        ] {
            assert!(validate_env_pattern(denied).is_err(), "{denied}");
        }
        assert!(validate_env_pattern("LC_*").is_ok());

        let allow = s(&["MYAPP_*", "LC_*"]);
        let filtered = filter_allowed_env(
            &allow,
            [
                ("MYAPP_MODE", "1"),
                ("MYAPP_secret", "leak"),
                ("MYAPP_ApiKey", "leak"),
                ("MYAPP_token", "leak"),
                ("LC_ALL", "C.UTF-8"),
                ("OSC7577_TOKEN", "leak"),
            ],
        );
        assert_eq!(
            filtered,
            vec![
                ("LC_ALL".into(), "C.UTF-8".into()),
                ("MYAPP_MODE".into(), "1".into()),
            ]
        );
    }

    #[test]
    fn p1_builtin_hardening_and_oversized_cap() {
        let rules = builtin_resume_rules();

        let nvim = rules.iter().find(|r| r.name == "nvim").unwrap();
        assert_eq!(
            nvim.rewrite_args(
                &s(&[
                    "+call evil()",
                    "+10",
                    "--headless",
                    "--embed",
                    "-l",
                    "script.lua",
                    "-s",
                    "keys.vim",
                    "--remote",
                    "--remote-send",
                    ":q!",
                    "--remote-expr=1+1",
                    "--noplugin",
                    "src/lib.rs",
                    "--",
                    "+kept.txt",
                ]),
                true,
            ),
            s(&["--noplugin", "src/lib.rs", "--", "+kept.txt"])
        );

        let ssh = rules.iter().find(|r| r.name == "ssh").unwrap();
        assert!(ssh.path_flags.contains(&"-F".to_owned()));
        assert!(ssh.path_flags.contains(&"-i".to_owned()));
        assert_eq!(
            ssh.rewrite_args(
                &s(&[
                    "-f",
                    "-O",
                    "exit",
                    "-M",
                    "-o",
                    "ProxyCommand=nc evil 22",
                    "-oProxyCommand=nc evil 22",
                    "-o",
                    "LocalCommand sh",
                    "-o",
                    "permitlocalcommand=yes",
                    "-o",
                    "KnownHostsCommand=/tmp/kh",
                    "-o",
                    "PKCS11Provider=/tmp/pkcs.so",
                    "-oSecurityKeyProvider=/tmp/sk.so",
                    "-o",
                    "RemoteCommand sh",
                    "-4o",
                    "ProxyCommand=evil",
                    "-o",
                    "ForwardAgent=no",
                    "prod-box",
                ]),
                true,
            ),
            s(&["-4", "-o", "ForwardAgent=no", "prod-box"])
        );

        let claude = rules.iter().find(|r| r.name == "claude").unwrap();
        assert_eq!(
            claude.rewrite_args(&s(&["-p", "--print", "--model", "opus"]), true),
            s(&["--model", "opus"])
        );

        let gemini = rules.iter().find(|r| r.name == "gemini").unwrap();
        assert_eq!(
            gemini.rewrite_args(
                &s(&["-p", "secret prompt", "--prompt=secret", "--model", "pro"]),
                true
            ),
            s(&["--model", "pro"])
        );

        let aider = rules.iter().find(|r| r.name == "aider").unwrap();
        assert_eq!(
            aider.rewrite_args(
                &s(&[
                    "-m",
                    "prompt",
                    "--message=p",
                    "--message-file",
                    "msg.txt",
                    "--model",
                    "gpt-4"
                ]),
                true
            ),
            s(&["--model", "gpt-4"])
        );

        // Oversized input exceeds MAX_RESUME_ARGV rather than silently truncating to MAX_RESUME_ARGV.
        let many: Vec<String> = (0..(MAX_RESUME_ARGV + 10))
            .map(|i| format!("arg{i}"))
            .collect();
        assert_eq!(nvim.rewrite_args(&many, false).len(), MAX_RESUME_ARGV + 1);
    }

    #[test]
    fn p2_synthesize_detected_argv_checks_mid_args_without_flag_value_collision() {
        let rules = builtin_resume_rules();
        let claude = rules.iter().find(|r| r.name == "claude").unwrap();
        assert_eq!(
            claude.synthesize_detected_argv(&s(&["--model", "opus", "--continue"]), true),
            s(&["claude", "--model", "opus", "--continue"])
        );
        assert_eq!(
            claude.synthesize_detected_argv(&s(&["--model", "opus", "-c"]), true),
            s(&["claude", "--model", "opus", "-c"])
        );

        let codex = rules.iter().find(|r| r.name == "codex").unwrap();
        assert_eq!(
            codex.synthesize_detected_argv(&s(&["-m", "o3", "resume", "abc"]), true),
            s(&["codex", "-m", "o3", "resume", "abc"])
        );
        assert_eq!(
            codex.synthesize_detected_argv(&s(&["-m", "resume"]), true),
            s(&["codex", "resume", "--last", "-m", "resume"])
        );
    }
}
