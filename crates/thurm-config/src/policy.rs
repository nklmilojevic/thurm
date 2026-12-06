//! Declarative agent permission policy configuration (`[agents.policy]`).
//!
//! This module stays strictly `wasm32-unknown-unknown`-pure (syntax and bounds validation only;
//! runtime evaluation and filesystem path/git checks live in `thurm-daemon`).

use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};

/// Maximum number of rules permitted in `[agents.policy]`.
pub const MAX_POLICY_RULES: usize = 256;

/// Minimum allowed value for `agents.policy.audit_max_entries`.
pub const MIN_POLICY_AUDIT_ENTRIES: usize = 10;

/// Maximum allowed value for `agents.policy.audit_max_entries`.
pub const MAX_POLICY_AUDIT_ENTRIES: usize = 10_000;

/// Default retention limit for `agents.policy.audit_max_entries`.
pub const DEFAULT_POLICY_AUDIT_ENTRIES: usize = 1000;

/// Maximum byte length of a rule `name` and of entries in `agents` / `tools`.
pub const MAX_POLICY_NAME_LEN: usize = 128;

/// Maximum number of entries in `agents` or `tools` on a single rule.
pub const MAX_POLICY_SELECTOR_LIST_LEN: usize = 128;

/// Maximum byte length of `command_glob`, `command_regex`, `path_glob`, `workspace`, or `repo`.
pub const MAX_POLICY_PATTERN_LEN: usize = 512;

/// Compiled NFA and DFA size cap (`256 KiB`) for `RegexBuilder` to bound memory/ReDoS risk.
pub const POLICY_REGEX_SIZE_LIMIT: usize = 256 * 1024;

const MAX_GLOB_BRACE_DEPTH: usize = 8;

/// Fallback action when no rule in `[agents.policy.rules]` matches.
///
/// Ordered from least to most restrictive (`Ask < Escalate < Deny`) so overlay merges can enforce
/// a non-relaxable floor via `std::cmp::max`. Global `Allow` is intentionally excluded.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum PolicyDefault {
    #[default]
    Ask,
    Escalate,
    Deny,
}

impl PolicyDefault {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ask => "ask",
            Self::Escalate => "escalate",
            Self::Deny => "deny",
        }
    }
}

/// Action taken when a [`AgentPolicyRule`] matches a permission prompt.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PolicyAction {
    Allow,
    Deny,
    Escalate,
    Ask,
}

impl PolicyAction {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Allow => "allow",
            Self::Deny => "deny",
            Self::Escalate => "escalate",
            Self::Ask => "ask",
        }
    }
}

fn default_audit_enabled() -> bool {
    true
}

fn default_audit_max_entries() -> usize {
    DEFAULT_POLICY_AUDIT_ENTRIES
}

/// Declarative permission policy (`[agents.policy]`).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct AgentPolicyConfig {
    pub default: PolicyDefault,
    #[serde(default = "default_audit_enabled")]
    pub audit_enabled: bool,
    #[serde(default = "default_audit_max_entries")]
    pub audit_max_entries: usize,
    #[serde(default)]
    pub rules: Vec<AgentPolicyRule>,
}

// Manual Default impl required so `AgentPolicyConfig::default()` satisfies `validate()`
// (`audit_enabled = true`, `audit_max_entries = 1000`, `default = Ask`, `rules = []`).
impl Default for AgentPolicyConfig {
    fn default() -> Self {
        Self {
            default: PolicyDefault::Ask,
            audit_enabled: default_audit_enabled(),
            audit_max_entries: default_audit_max_entries(),
            rules: Vec::new(),
        }
    }
}

/// One ordered first-match permission policy rule (`[[agents.policy.rules]]`).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct AgentPolicyRule {
    #[serde(default)]
    pub name: String,
    pub action: PolicyAction,
    #[serde(default)]
    pub agents: Vec<String>,
    #[serde(default)]
    pub tools: Vec<String>,
    #[serde(default)]
    pub command_glob: Option<String>,
    #[serde(default)]
    pub command_regex: Option<String>,
    #[serde(default)]
    pub path_glob: Option<String>,
    #[serde(default)]
    pub workspace: Option<String>,
    #[serde(default)]
    pub repo: Option<String>,
    #[serde(default)]
    pub within_repo: Option<bool>,
    #[serde(default)]
    pub allow_outside_repo: bool,
    #[serde(default)]
    pub allow_shell_operators: bool,
    #[serde(default)]
    pub allow_destructive: bool,
}

impl AgentPolicyConfig {
    /// Validates bounds, syntax, and safety invariants for `[agents.policy]`.
    pub fn validate(&self) -> Result<(), String> {
        if !(MIN_POLICY_AUDIT_ENTRIES..=MAX_POLICY_AUDIT_ENTRIES).contains(&self.audit_max_entries) {
            return Err(format!(
                "agents.policy.audit_max_entries = {} is out of range ({MIN_POLICY_AUDIT_ENTRIES}..={MAX_POLICY_AUDIT_ENTRIES})",
                self.audit_max_entries
            ));
        }
        if self.rules.len() > MAX_POLICY_RULES {
            return Err(format!(
                "agents.policy.rules has {} entries (at most {MAX_POLICY_RULES})",
                self.rules.len()
            ));
        }
        for (idx, rule) in self.rules.iter().enumerate() {
            rule.validate(idx)?;
        }
        Ok(())
    }
}

impl AgentPolicyRule {
    /// Validates a single rule's selectors, bounds, and glob/regex syntax.
    pub fn validate(&self, index: usize) -> Result<(), String> {
        let label = if self.name.is_empty() {
            format!("agents.policy.rules[{index}]")
        } else {
            format!("agents.policy.rules[{index}] ({:?})", self.name)
        };

        if self.name.len() > MAX_POLICY_NAME_LEN {
            return Err(format!(
                "{label}: name exceeds {MAX_POLICY_NAME_LEN} bytes"
            ));
        }
        if self.name.chars().any(char::is_control) {
            return Err(format!(
                "{label}: name must not contain control characters"
            ));
        }

        if self.within_repo == Some(true) && self.allow_outside_repo {
            return Err(format!(
                "{label}: cannot combine within_repo = true with allow_outside_repo = true"
            ));
        }

        let has_selector = !self.agents.is_empty()
            || !self.tools.is_empty()
            || self.command_glob.is_some()
            || self.command_regex.is_some()
            || self.path_glob.is_some()
            || self.workspace.is_some()
            || self.repo.is_some();
        if !has_selector {
            return Err(format!(
                "{label}: rule must specify at least one selector (agents, tools, command_glob, command_regex, path_glob, workspace, or repo); use [agents.policy] default for catch-all behavior"
            ));
        }

        if self.agents.len() > MAX_POLICY_SELECTOR_LIST_LEN {
            return Err(format!(
                "{label}: agents has {} entries (at most {MAX_POLICY_SELECTOR_LIST_LEN})",
                self.agents.len()
            ));
        }
        for agent in &self.agents {
            validate_short_selector(&label, "agents", agent)?;
        }

        if self.tools.len() > MAX_POLICY_SELECTOR_LIST_LEN {
            return Err(format!(
                "{label}: tools has {} entries (at most {MAX_POLICY_SELECTOR_LIST_LEN})",
                self.tools.len()
            ));
        }
        for tool in &self.tools {
            validate_short_selector(&label, "tools", tool)?;
            compile_glob_regex(tool).map_err(|e| format!("{label}: tools {tool:?}: {e}"))?;
        }

        if let Some(glob) = &self.command_glob {
            validate_pattern_field(&label, "command_glob", glob, false)?;
            compile_glob_regex(glob)
                .map_err(|e| format!("{label}: command_glob: {e}"))?;
        }

        if let Some(pat) = &self.command_regex {
            validate_pattern_field(&label, "command_regex", pat, false)?;
            build_policy_regex(pat)
                .map_err(|e| format!("{label}: command_regex: {e}"))?;
        }

        if let Some(glob) = &self.path_glob {
            validate_pattern_field(&label, "path_glob", glob, false)?;
            compile_path_glob_regex(glob)
                .map_err(|e| format!("{label}: path_glob: {e}"))?;
        }

        if let Some(ws) = &self.workspace {
            validate_pattern_field(&label, "workspace", ws, true)?;
            compile_glob_regex(ws).map_err(|e| format!("{label}: workspace: {e}"))?;
        }

        if let Some(repo) = &self.repo {
            validate_pattern_field(&label, "repo", repo, true)?;
            compile_glob_regex(repo).map_err(|e| format!("{label}: repo: {e}"))?;
        }

        Ok(())
    }
}

fn validate_short_selector(label: &str, field: &str, value: &str) -> Result<(), String> {
    if value.is_empty() {
        return Err(format!("{label}: {field} entries must not be empty"));
    }
    if value.len() > MAX_POLICY_NAME_LEN {
        return Err(format!(
            "{label}: {field} entry exceeds {MAX_POLICY_NAME_LEN} bytes"
        ));
    }
    if value.chars().any(char::is_control) {
        return Err(format!(
            "{label}: {field} entry must not contain control characters"
        ));
    }
    Ok(())
}

fn validate_pattern_field(
    label: &str,
    field: &str,
    value: &str,
    reject_all_control: bool,
) -> Result<(), String> {
    if value.is_empty() {
        return Err(format!("{label}: {field} must not be empty"));
    }
    if value.len() > MAX_POLICY_PATTERN_LEN {
        return Err(format!(
            "{label}: {field} exceeds {MAX_POLICY_PATTERN_LEN} bytes"
        ));
    }
    if value.contains('\0') {
        return Err(format!("{label}: {field} must not contain NUL bytes"));
    }
    if reject_all_control && value.chars().any(char::is_control) {
        return Err(format!(
            "{label}: {field} must not contain control characters"
        ));
    }
    Ok(())
}

/// Compiles a regex pattern with bounded NFA/DFA size limits (`256 KiB`) to prevent ReDoS/memory DoS.
pub fn build_policy_regex(pattern: &str) -> Result<Regex, String> {
    if pattern.is_empty() {
        return Err("regex pattern must not be empty".to_owned());
    }
    if pattern.len() > MAX_POLICY_PATTERN_LEN {
        return Err(format!(
            "regex pattern exceeds {MAX_POLICY_PATTERN_LEN} bytes"
        ));
    }
    if pattern.contains('\0') {
        return Err("regex pattern must not contain NUL bytes".to_owned());
    }
    RegexBuilder::new(pattern)
        .size_limit(POLICY_REGEX_SIZE_LIMIT)
        .dfa_size_limit(POLICY_REGEX_SIZE_LIMIT)
        .build()
        .map_err(|e| format!("invalid regex: {e}"))
}

/// Compiles a general glob (`tools`, `command_glob`, `workspace`, `repo`) into an anchored
/// linear-time [`Regex`] where `*` matches any sequence of characters.
pub fn compile_glob_regex(glob: &str) -> Result<Regex, String> {
    compile_glob_inner(glob, false)
}

/// Compiles a path-aware glob (`path_glob`) into an anchored linear-time [`Regex`] where `*`
/// matches within a single `/` segment and `**` matches across segments.
pub fn compile_path_glob_regex(glob: &str) -> Result<Regex, String> {
    compile_glob_inner(glob, true)
}

fn compile_glob_inner(glob: &str, path_aware: bool) -> Result<Regex, String> {
    if glob.is_empty() {
        return Err("glob pattern must not be empty".to_owned());
    }
    if glob.len() > MAX_POLICY_PATTERN_LEN {
        return Err(format!("glob pattern exceeds {MAX_POLICY_PATTERN_LEN} bytes"));
    }
    if glob.contains('\0') {
        return Err("glob pattern must not contain NUL bytes".to_owned());
    }

    let mut body = String::with_capacity(glob.len() * 2 + 8);
    translate_glob(glob, path_aware, 0, &mut body)?;
    let anchored = format!(r"\A(?:{body})\z");
    RegexBuilder::new(&anchored)
        .size_limit(POLICY_REGEX_SIZE_LIMIT)
        .dfa_size_limit(POLICY_REGEX_SIZE_LIMIT)
        .build()
        .map_err(|e| format!("invalid glob: {e}"))
}

fn translate_glob(
    input: &str,
    path_aware: bool,
    depth: usize,
    out: &mut String,
) -> Result<(), String> {
    let bytes = input.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let ch = input[i..].chars().next().expect("valid utf-8 boundary");
        match ch {
            '\\' => {
                i += 1;
                let Some(escaped) = input[i..].chars().next() else {
                    return Err("trailing backslash in glob pattern".to_owned());
                };
                push_regex_literal(escaped, out);
                i += escaped.len_utf8();
            }
            '*' => {
                let mut stars = 0usize;
                while i + stars < bytes.len() && bytes[i + stars] == b'*' {
                    stars += 1;
                }
                if path_aware && stars >= 2 {
                    let prev_slash = i == 0 || bytes[i - 1] == b'/';
                    let next_slash = bytes.get(i + stars) == Some(&b'/');
                    if prev_slash && next_slash {
                        out.push_str("(?:.*/)?");
                        i += stars + 1;
                    } else {
                        out.push_str(".*");
                        i += stars;
                    }
                } else if path_aware {
                    out.push_str("[^/]*");
                    i += stars;
                } else {
                    out.push_str("(?s:.*)");
                    i += stars;
                }
            }
            '?' => {
                if path_aware {
                    out.push_str("[^/]");
                } else {
                    out.push_str("(?s:.)");
                }
                i += 1;
            }
            '[' => {
                let consumed = translate_char_class(&input[i..], path_aware, out)?;
                i += consumed;
            }
            '{' => {
                if depth >= MAX_GLOB_BRACE_DEPTH {
                    return Err(format!(
                        "glob brace nesting exceeds {MAX_GLOB_BRACE_DEPTH} levels"
                    ));
                }
                let (end, branches) = split_brace_group(&input[i..])?;
                if branches.len() == 1 {
                    // Single `{...}` without commas (e.g. `{}`): treat braces as literals.
                    out.push_str(r"\{");
                    translate_glob(branches[0], path_aware, depth + 1, out)?;
                    out.push_str(r"\}");
                } else {
                    out.push_str("(?:");
                    for (idx, branch) in branches.iter().enumerate() {
                        if idx > 0 {
                            out.push('|');
                        }
                        translate_glob(branch, path_aware, depth + 1, out)?;
                    }
                    out.push(')');
                }
                i += end;
            }
            '}' => {
                return Err("unmatched '}' in glob pattern".to_owned());
            }
            other => {
                push_regex_literal(other, out);
                i += other.len_utf8();
            }
        }
    }
    Ok(())
}

fn push_regex_literal(ch: char, out: &mut String) {
    if matches!(
        ch,
        '\\' | '.' | '+' | '*' | '?' | '(' | ')' | '|' | '[' | ']' | '{' | '}' | '^' | '$'
    ) {
        out.push('\\');
    }
    out.push(ch);
}

fn translate_char_class(input: &str, path_aware: bool, out: &mut String) -> Result<usize, String> {
    // `input` starts with '['.
    let mut i = 1usize;
    let bytes = input.as_bytes();
    if i >= bytes.len() {
        return Err("unclosed '[' in glob pattern".to_owned());
    }
    let negated = matches!(bytes[i], b'!' | b'^');
    if negated {
        i += 1;
    }

    let mut content = String::new();
    let mut closed = false;
    let mut first = true;
    while i < bytes.len() {
        let ch = input[i..].chars().next().expect("valid utf-8 boundary");
        if ch == ']' {
            if !first {
                i += 1;
                closed = true;
                break;
            }
            content.push_str(r"\]");
            first = false;
            i += 1;
            continue;
        }
        first = false;
        if ch == '\\' {
            i += 1;
            let Some(esc) = input[i..].chars().next() else {
                return Err("unclosed '[' in glob pattern".to_owned());
            };
            if matches!(esc, '\\' | '[' | ']' | '-' | '^' | '&' | '~') {
                content.push('\\');
            }
            content.push(esc);
            i += esc.len_utf8();
            continue;
        }
        if matches!(ch, '[' | '&' | '~') || (ch == '^' && !content.is_empty()) {
            content.push('\\');
        }
        content.push(ch);
        i += ch.len_utf8();
    }

    if !closed || content.is_empty() {
        return Err("unclosed or empty '[...]' in glob pattern".to_owned());
    }

    out.push('[');
    if negated {
        out.push('^');
        if path_aware {
            out.push('/');
        }
    }
    out.push_str(&content);
    out.push(']');
    Ok(i)
}

fn split_brace_group(input: &str) -> Result<(usize, Vec<&str>), String> {
    // `input` starts with '{'.
    let bytes = input.as_bytes();
    let mut i = 1usize;
    let mut depth = 1usize;
    let mut in_class = false;
    let mut class_first = false;
    let mut start = 1usize;
    let mut branches = Vec::new();

    while i < bytes.len() {
        let ch = input[i..].chars().next().expect("valid utf-8 boundary");
        if ch == '\\' {
            i += 1;
            let Some(esc) = input[i..].chars().next() else {
                return Err("trailing backslash in glob pattern".to_owned());
            };
            class_first = false;
            i += esc.len_utf8();
            continue;
        }
        if in_class {
            if ch == ']' && !class_first {
                in_class = false;
            } else if !(class_first && matches!(ch, '!' | '^')) {
                class_first = false;
            }
            i += ch.len_utf8();
            continue;
        }
        match ch {
            '[' => {
                in_class = true;
                class_first = true;
            }
            '{' => {
                depth += 1;
            }
            '}' => {
                depth -= 1;
                if depth == 0 {
                    branches.push(&input[start..i]);
                    return Ok((i + 1, branches));
                }
            }
            ',' if depth == 1 => {
                branches.push(&input[start..i]);
                start = i + 1;
            }
            _ => {}
        }
        i += ch.len_utf8();
    }

    Err("unclosed '{' in glob pattern".to_owned())
}
