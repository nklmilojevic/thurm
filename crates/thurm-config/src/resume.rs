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
    "PYTHONSTARTUP",
    "RUBYOPT",
    "NODE_OPTIONS",
];

/// Hard-denied environment variable prefixes that MUST NEVER be restored even if listed.
const HARD_DENIED_ENV_PREFIXES: &[&str] = &["THURM_", "LD_", "DYLD_", "BASH_FUNC_"];

/// Secret prefixes that wildcard `env_allowlist` patterns (`FOO_*`) must never match.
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

/// Secret substrings (case-sensitive, uppercase convention) that wildcard `env_allowlist`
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

/// Splits a flag token into `(flag, inline_value)`: `--flag=value`, or a short option glued to
/// its value (`-sread-only`) when `arities` lists the short option with a non-`None` arity.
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
    if tok.len() > 2
        && !arities.contains_key(tok)
        && let Some(short) = tok.get(..2)
        && arities.get(short).is_some_and(|&a| a != FlagArity::None)
    {
        return (short, Some(&tok[2..]));
    }
    (tok, None)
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
    SECRET_WILDCARD_PREFIXES
        .iter()
        .any(|prefix| name.starts_with(prefix))
        || SECRET_WILDCARD_SUBSTRINGS
            .iter()
            .any(|sub| name.contains(sub))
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
        if is_hard_denied_env(prefix) || is_secret_wildcard_env(prefix) {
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
        for flag in &self.keep_flags {
            if !flag.starts_with('-') || flag == "-" || flag == "--" {
                return Some(format!("invalid flag {flag:?} in keep_flags"));
            }
            if drops.contains(flag.as_str()) {
                return Some(format!("flag {flag:?} is in both keep_flags and drop_flags"));
            }
        }
        for (flag, repl) in &self.replace_flags {
            if !flag.starts_with('-') || flag == "-" || flag == "--" {
                return Some(format!("invalid flag {flag:?} in replace_flags"));
            }
            if self.preserve_flags.contains_key(flag) {
                return Some(format!(
                    "flag {flag:?} is in both preserve_flags and replace_flags"
                ));
            }
            if repl.len() > MAX_REPLACEMENT_TOKENS {
                return Some(format!(
                    "replace_flags for {flag:?} exceeds {MAX_REPLACEMENT_TOKENS} tokens"
                ));
            }
            if repl.iter().any(|t| has_control_char(t)) {
                return Some(format!(
                    "replace_flags for {flag:?} contains control characters"
                ));
            }
        }
        None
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
        let keep_set: BTreeSet<String> = self.keep_flags.iter().cloned().collect();
        (arities, drop_set, keep_set)
    }

    /// Rewrites an argument slice (after `command` prefix or after `argv[0]`) according to
    /// `preserve_flags`, `drop_flags`, `drop_value_flags`, `keep_flags`, and optionally
    /// `replace_flags`. Preserves `--` and all positional arguments after `--`.
    pub fn rewrite_args(&self, args: &[String], apply_replacements: bool) -> Vec<String> {
        let (arities, drop_set, keep_set) = self.rewrite_tables();
        let allowlist_mode = !keep_set.is_empty();
        let action_for = |flag: &str| -> FlagAction<'_> {
            if self.preserve_flags.contains_key(flag) {
                FlagAction::Keep
            } else if apply_replacements
                && let Some(repl) = self.replace_flags.get(flag)
            {
                FlagAction::Replace(repl.as_slice())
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

        let mut out = Vec::with_capacity(args.len());
        let mut i = 0;
        while i < args.len() {
            let tok = &args[i];
            if tok == "--" {
                out.extend(args[i..].iter().cloned());
                break;
            }
            if tok == "-" || !tok.starts_with('-') {
                out.push(tok.clone());
                i += 1;
                continue;
            }

            // Single long flag or known/value-taking short flag.
            let is_known_single = tok.starts_with("--")
                || tok.len() <= 2
                || arities.contains_key(tok)
                || drop_set.contains(tok)
                || keep_set.contains(tok)
                || self.replace_flags.contains_key(tok)
                || tok
                    .get(..2)
                    .is_some_and(|s| arities.get(s).is_some_and(|&a| a != FlagArity::None));

            if is_known_single {
                let (flag, inline_val) = split_flag_token(tok, &arities);
                let arity = arities.get(flag).copied().unwrap_or(FlagArity::None);
                let action = action_for(flag);
                let start = i;
                i += 1;
                if inline_val.is_none() {
                    match arity {
                        FlagArity::None => {}
                        FlagArity::One => {
                            if i < args.len() {
                                i += 1;
                            }
                        }
                        FlagArity::Optional => {
                            if let Some(v) = args.get(i)
                                && !v.starts_with('-')
                            {
                                i += 1;
                            }
                        }
                        FlagArity::Many => {
                            while let Some(v) = args.get(i) {
                                if v.starts_with('-') {
                                    break;
                                }
                                i += 1;
                            }
                        }
                    }
                }
                match action {
                    FlagAction::Keep => out.extend(args[start..i].iter().cloned()),
                    FlagAction::Drop => {}
                    FlagAction::Replace(repl) => out.extend(repl.iter().cloned()),
                }
                continue;
            }

            // Bundled short flags (e.g. `-yq`, `-la`): process character by character.
            let mut kept_bundle = String::new();
            let mut tail_action: Option<(FlagArity, FlagAction<'_>)> = None;
            let mut inline_suffix: Option<&str> = None;
            for (pos, c) in tok.char_indices().skip(1) {
                let mut buf = [0u8; 4];
                let short = format!("-{}", c.encode_utf8(&mut buf));
                let arity = arities.get(&short).copied().unwrap_or(FlagArity::None);
                let action = action_for(&short);
                if arity != FlagArity::None {
                    let rest = &tok[pos + c.len_utf8()..];
                    if !rest.is_empty() {
                        inline_suffix = Some(rest);
                    }
                    tail_action = Some((arity, action));
                    if matches!(action, FlagAction::Keep) {
                        kept_bundle.push(c);
                        if let Some(r) = inline_suffix {
                            kept_bundle.push_str(r);
                        }
                    }
                    break;
                }
                if matches!(action, FlagAction::Keep) {
                    kept_bundle.push(c);
                } else if let FlagAction::Replace(repl) = action {
                    out.extend(repl.iter().cloned());
                }
            }
            i += 1;
            let mut extra_vals: &[String] = &[];
            if let Some((arity, action)) = tail_action {
                let val_start = i;
                if inline_suffix.is_none() {
                    match arity {
                        FlagArity::None => {}
                        FlagArity::One => {
                            if i < args.len() {
                                i += 1;
                            }
                        }
                        FlagArity::Optional => {
                            if let Some(v) = args.get(i)
                                && !v.starts_with('-')
                            {
                                i += 1;
                            }
                        }
                        FlagArity::Many => {
                            while let Some(v) = args.get(i) {
                                if v.starts_with('-') {
                                    break;
                                }
                                i += 1;
                            }
                        }
                    }
                }
                match action {
                    FlagAction::Keep => extra_vals = &args[val_start..i],
                    FlagAction::Drop => {}
                    FlagAction::Replace(repl) => out.extend(repl.iter().cloned()),
                }
            }
            if !kept_bundle.is_empty() {
                out.push(format!("-{kept_bundle}"));
                out.extend(extra_vals.iter().cloned());
            }
        }
        out.truncate(MAX_RESUME_ARGV);
        out
    }

    /// Rewrites an OSC 7577 `argv` that matched `self.command`, keeping `self.command.len()`
    /// prefix tokens intact and rewriting the trailing flags.
    pub fn rewrite_osc_argv(&self, argv: &[String], apply_replacements: bool) -> Vec<String> {
        let prefix_len = self.command.len().min(argv.len());
        let mut out = argv[..prefix_len].to_vec();
        let rewritten = self.rewrite_args(&argv[prefix_len..], apply_replacements);
        let remaining = MAX_RESUME_ARGV.saturating_sub(out.len());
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
        let mut out = vec![prog.clone()];
        let rewritten = self.rewrite_args(args_after_prog, apply_replacements);
        let already_resuming = !self.resume_args.is_empty()
            && (rewritten.starts_with(&self.resume_args)
                || (!self.resume_args[0].starts_with('-')
                    && rewritten.first() == Some(&self.resume_args[0])));
        if !already_resuming {
            for arg in &self.resume_args {
                if out.len() >= MAX_RESUME_ARGV {
                    break;
                }
                out.push(arg.clone());
            }
        }
        let remaining = MAX_RESUME_ARGV.saturating_sub(out.len());
        out.extend(rewritten.into_iter().take(remaining));
        out
    }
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
            drop_value_flags: s(&["-c", "--cmd", "-S", "-u", "--startuptime", "-W", "-w"]),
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
            drop_value_flags: s(&["-c", "--cmd", "-S", "-u", "--startuptime", "-W", "-w"]),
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
            drop_flags: s(&["-f"]),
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
                // Keep built-in safety drops unless the replacement explicitly lists the flag in
                // keep_flags.
                for flag in &rules[idx].drop_flags {
                    let (name, _) = parse_drop_entry(flag);
                    if !replacement.keep_flags.iter().any(|k| k == name)
                        && !replacement.drop_flags.contains(flag)
                    {
                        replacement.drop_flags.push(flag.clone());
                    }
                }
                for flag in &rules[idx].drop_value_flags {
                    if !replacement.keep_flags.contains(flag)
                        && !replacement.drop_value_flags.contains(flag)
                    {
                        replacement.drop_value_flags.push(flag.clone());
                    }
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
}
