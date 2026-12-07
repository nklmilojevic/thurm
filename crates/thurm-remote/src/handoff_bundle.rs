//! Compact, secret-free cross-agent handoff prompt builder shared by CLI and macOS UI.

use std::collections::HashSet;
use std::fmt::Write;

use serde::{Deserialize, Serialize};
use thurm_config::project::is_secret_path;
use thurm_proto::{AgentItem, AgentItemKind, GitCommitInfo, GitDiff, GitFileStatus, TodoList};

pub const HANDOFF_BUNDLE_MAX_BYTES: usize = 48 * 1024;

const HEADER_BUDGET_BYTES: usize = 1024;
const TODO_BUDGET_BYTES: usize = 4 * 1024;
const COMMITS_BUDGET_BYTES: usize = 2 * 1024;
const TRANSCRIPT_BUDGET_BYTES: usize = 16 * 1024;
const DIFF_BUDGET_BYTES: usize = 24 * 1024;
const TOOL_OUTPUT_MAX_CHARS: usize = 240;
const MAX_RECENT_COMMITS: usize = 5;

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum HandoffMode {
    Review,
    #[default]
    Continue,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct HandoffBundleInput {
    #[serde(default)]
    pub mode: HandoffMode,
    pub source_agent: Option<String>,
    pub target_agent: String,
    pub pane_title: Option<String>,
    pub cwd: Option<String>,
    pub branch: Option<String>,
    pub instruction: Option<String>,
    #[serde(default)]
    pub transcript_items: Vec<AgentItem>,
    #[serde(default)]
    pub todo: Option<TodoList>,
    #[serde(default)]
    pub diff: Option<GitDiff>,
    #[serde(default)]
    pub commits: Vec<GitCommitInfo>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct HandoffBundleOutput {
    pub prompt: String,
    pub byte_len: usize,
    pub omitted_secret_files: usize,
    pub truncated: bool,
}

/// Sanitizes untrusted text by normalizing `\r\n`/`\r` to `\n` and removing all ASCII/Unicode
/// control characters except `\n` and `\t` (and Unicode line/paragraph separators).
pub fn sanitize_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                out.push('\n');
            }
            '\n' | '\t' => out.push(c),
            '\u{2028}' | '\u{2029}' => out.push('\n'),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

fn truncate_utf8_at_line_or_char(s: &str, max_bytes: usize) -> (&str, bool) {
    if s.len() <= max_bytes {
        return (s, false);
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    if let Some(nl) = s[..end].rfind('\n')
        && nl > 0
    {
        end = nl;
    }
    (&s[..end], true)
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let clean = sanitize_text(s);
    for (count, (idx, _)) in clean.char_indices().enumerate() {
        if count == max_chars {
            return format!("{}...", &clean[..idx]);
        }
    }
    clean
}

/// Builds a bounded, secret-free cross-agent handoff prompt within [`HANDOFF_BUNDLE_MAX_BYTES`].
pub fn build_handoff_bundle(input: &HandoffBundleInput) -> HandoffBundleOutput {
    let mut truncated = false;
    let mut sections: Vec<String> = Vec::new();

    // 1. Header + Mode Directive (~1 KiB)
    let mut header = String::new();
    let directive = match input.mode {
        HandoffMode::Review => {
            "Please review the following changes and report any bugs, security issues, regressions, or missing tests."
        }
        HandoffMode::Continue => "Please continue this task from the context below.",
    };
    let _ = writeln!(header, "{directive}");
    let _ = writeln!(header);
    if !input.target_agent.trim().is_empty() {
        let _ = writeln!(
            header,
            "- Target agent: {}",
            sanitize_text(input.target_agent.trim())
        );
    }
    if let Some(ref src) = input.source_agent
        && !src.trim().is_empty()
    {
        let _ = writeln!(header, "- Source agent: {}", sanitize_text(src.trim()));
    }
    if let Some(ref title) = input.pane_title
        && !title.trim().is_empty()
    {
        let _ = writeln!(header, "- Pane: {}", sanitize_text(title.trim()));
    }
    if let Some(ref cwd) = input.cwd
        && !cwd.trim().is_empty()
    {
        let _ = writeln!(header, "- Directory: {}", sanitize_text(cwd.trim()));
    }
    if let Some(ref branch) = input.branch
        && !branch.trim().is_empty()
    {
        let _ = writeln!(header, "- Branch: {}", sanitize_text(branch.trim()));
    }
    if let Some(ref instr) = input.instruction
        && !instr.trim().is_empty()
    {
        let _ = writeln!(header, "\nInstruction:\n{}", sanitize_text(instr.trim()));
    }
    let (h_slice, h_trunc) = truncate_utf8_at_line_or_char(header.trim_end(), HEADER_BUDGET_BYTES);
    truncated |= h_trunc;
    sections.push(h_slice.to_owned());

    // 2. Todo Checklist (up to 4 KiB)
    if let Some(ref todo) = input.todo
        && !todo.is_empty()
    {
        let md = sanitize_text(&todo.to_markdown(false));
        let md_trimmed = md.trim();
        if !md_trimmed.is_empty() {
            let mut sec = format!("## Todo Checklist\n{md_trimmed}");
            if sec.len() > TODO_BUDGET_BYTES {
                let (s, _) = truncate_utf8_at_line_or_char(&sec, TODO_BUDGET_BYTES - 16);
                sec = format!("{s}\n...(truncated)");
                truncated = true;
            }
            sections.push(sec);
        }
    }

    // 3. Recent Commits (up to 2 KiB)
    if !input.commits.is_empty() {
        let mut sec = String::from("## Recent Commits\n");
        for c in input.commits.iter().take(MAX_RECENT_COMMITS) {
            let line = format!(
                "- {} {}\n",
                sanitize_text(&c.short_oid),
                sanitize_text(&c.summary)
            );
            if sec.len() + line.len() > COMMITS_BUDGET_BYTES {
                truncated = true;
                break;
            }
            sec.push_str(&line);
        }
        if input.commits.len() > MAX_RECENT_COMMITS {
            truncated = true;
        }
        sections.push(sec.trim_end().to_owned());
    }

    // 4. Agent Transcript Summary (up to 16 KiB)
    if !input.transcript_items.is_empty() {
        let (tx_sec, tx_trunc) = format_transcript(&input.transcript_items, TRANSCRIPT_BUDGET_BYTES);
        truncated |= tx_trunc;
        if !tx_sec.is_empty() {
            sections.push(tx_sec);
        }
    }

    // 5. Scoped Working-Tree Diff (up to 24 KiB)
    let mut omitted_secret_files = 0usize;
    if let Some(ref diff) = input.diff {
        let (diff_sec, omitted, diff_trunc) = format_diff(diff, DIFF_BUDGET_BYTES);
        omitted_secret_files = omitted;
        truncated |= diff_trunc || diff.truncated;
        if !diff_sec.is_empty() {
            sections.push(diff_sec);
        }
    }

    let joined = sanitize_text(&sections.join("\n\n"));
    let (final_slice, final_trunc) =
        truncate_utf8_at_line_or_char(&joined, HANDOFF_BUNDLE_MAX_BYTES);
    truncated |= final_trunc;
    let prompt = final_slice.to_owned();
    let byte_len = prompt.len();

    HandoffBundleOutput {
        prompt,
        byte_len,
        omitted_secret_files,
        truncated,
    }
}

fn format_transcript_item(item: &AgentItem) -> Option<String> {
    match &item.kind {
        AgentItemKind::Thinking { .. } => None,
        AgentItemKind::User { text } => {
            let clean = sanitize_text(text.trim());
            (!clean.is_empty()).then(|| format!("User: {}", truncate_chars(&clean, 1500)))
        }
        AgentItemKind::Assistant { text } => {
            let clean = sanitize_text(text.trim());
            (!clean.is_empty()).then(|| format!("Assistant: {}", truncate_chars(&clean, 1500)))
        }
        AgentItemKind::ToolCall { name, summary, .. } => {
            let n = sanitize_text(name.trim());
            let s = truncate_chars(summary.trim(), TOOL_OUTPUT_MAX_CHARS);
            Some(format!("ToolCall[{n}]: {s}"))
        }
        AgentItemKind::ToolResult {
            name,
            output,
            is_error,
            ..
        } => {
            if !*is_error {
                return None;
            }
            let label = name
                .as_deref()
                .map(|n| sanitize_text(n.trim()))
                .filter(|n| !n.is_empty())
                .unwrap_or_else(|| "tool".to_owned());
            let preview = truncate_chars(output.trim(), TOOL_OUTPUT_MAX_CHARS);
            Some(format!("ToolError[{label}]: {preview}"))
        }
        AgentItemKind::Notice { text, is_error } => {
            let clean = truncate_chars(text.trim(), TOOL_OUTPUT_MAX_CHARS);
            if clean.is_empty() {
                None
            } else if *is_error {
                Some(format!("ErrorNotice: {clean}"))
            } else {
                Some(format!("Notice: {clean}"))
            }
        }
        AgentItemKind::Other { label, text } => {
            let clean = truncate_chars(text.trim(), TOOL_OUTPUT_MAX_CHARS);
            (!clean.is_empty()).then(|| format!("{}: {clean}", sanitize_text(label.trim())))
        }
    }
}

fn format_transcript(items: &[AgentItem], budget: usize) -> (String, bool) {
    let header = "## Agent Transcript Summary\n";
    let mut first_user: Option<(usize, String)> = None;
    let mut rendered: Vec<(usize, String)> = Vec::new();
    for (idx, item) in items.iter().enumerate() {
        if let Some(line) = format_transcript_item(item) {
            if first_user.is_none() && matches!(item.kind, AgentItemKind::User { .. }) {
                first_user = Some((idx, line.clone()));
            }
            rendered.push((idx, line));
        }
    }
    if rendered.is_empty() {
        return (String::new(), false);
    }

    let mut used = header.len();
    let mut selected_tail: Vec<(usize, String)> = Vec::new();
    let mut truncated = false;

    let first_reserve = first_user
        .as_ref()
        .map(|(_, s)| s.len() + 2)
        .unwrap_or(0)
        .min(budget.saturating_sub(header.len()));

    for (idx, line) in rendered.into_iter().rev() {
        if first_user.as_ref().is_some_and(|(fi, _)| *fi == idx) {
            continue;
        }
        let cost = line.len() + 2;
        if used + first_reserve + cost > budget {
            truncated = true;
            break;
        }
        used += cost;
        selected_tail.push((idx, line));
    }
    selected_tail.reverse();

    let mut out = String::from(header);
    let mut seen_indices = HashSet::new();
    if let Some((fi, line)) = first_user {
        let (slice, t) = truncate_utf8_at_line_or_char(&line, budget.saturating_sub(out.len()));
        truncated |= t;
        out.push_str(slice);
        out.push('\n');
        seen_indices.insert(fi);
    }
    if truncated && !selected_tail.is_empty() {
        out.push_str("...(earlier transcript items omitted)\n");
    }
    for (idx, line) in selected_tail {
        if seen_indices.insert(idx) {
            if out.len() + line.len() + 1 > budget {
                truncated = true;
                break;
            }
            out.push_str(&line);
            out.push('\n');
        }
    }

    (out.trim_end().to_owned(), truncated)
}

fn status_label(s: GitFileStatus) -> &'static str {
    match s {
        GitFileStatus::Modified => "M",
        GitFileStatus::Added => "A",
        GitFileStatus::Deleted => "D",
        GitFileStatus::Renamed => "R",
        GitFileStatus::Untracked => "?",
        GitFileStatus::Unmerged => "U",
        GitFileStatus::Copied => "C",
        GitFileStatus::TypeChanged => "T",
        GitFileStatus::Other => "~",
    }
}

fn format_diff(diff: &GitDiff, budget: usize) -> (String, usize, bool) {
    let mut omitted_secrets = 0usize;
    let mut safe_files = Vec::new();
    for f in &diff.files {
        let path_secret = is_secret_path(&f.path);
        let old_secret = f.old_path.as_deref().is_some_and(is_secret_path);
        if path_secret || old_secret {
            omitted_secrets += 1;
        } else {
            safe_files.push(f);
        }
    }

    if safe_files.is_empty() && omitted_secrets == 0 {
        return (String::new(), 0, false);
    }

    let mut out = String::from("## Working-Tree Diff\n");
    if !diff.branch.trim().is_empty() {
        let _ = writeln!(out, "Branch: {}", sanitize_text(diff.branch.trim()));
    }
    if omitted_secrets > 0 {
        let _ = writeln!(
            out,
            "Note: {omitted_secrets} secret file(s) omitted from handoff bundle."
        );
    }

    let mut truncated = false;
    if !safe_files.is_empty() {
        out.push_str("\nFiles:\n");
        for f in &safe_files {
            let path = sanitize_text(&f.path);
            let line = if let Some(ref old) = f.old_path {
                format!(
                    "- {} {} -> {} (+{}/-{})\n",
                    status_label(f.status),
                    sanitize_text(old),
                    path,
                    f.added,
                    f.removed
                )
            } else {
                format!(
                    "- {} {} (+{}/-{})\n",
                    status_label(f.status),
                    path,
                    f.added,
                    f.removed
                )
            };
            if out.len() + line.len() > budget {
                truncated = true;
                break;
            }
            out.push_str(&line);
        }

        for f in &safe_files {
            if f.patch.is_empty() {
                continue;
            }
            let path = sanitize_text(&f.path);
            let patch = sanitize_text(&f.patch);
            let block = format!("\n### {path}\n```diff\n{patch}\n```\n");
            let remaining = budget.saturating_sub(out.len());
            if remaining < 64 {
                truncated = true;
                break;
            }
            if block.len() <= remaining {
                out.push_str(&block);
            } else {
                let avail = remaining.saturating_sub(32);
                let (slice, _) = truncate_utf8_at_line_or_char(&block, avail);
                out.push_str(slice);
                out.push_str("\n```\n...(diff truncated)\n");
                truncated = true;
                break;
            }
        }
    }

    let (final_slice, t) = truncate_utf8_at_line_or_char(out.trim_end(), budget);
    truncated |= t;
    (final_slice.to_owned(), omitted_secrets, truncated)
}

#[cfg(test)]
mod tests {
    use super::*;
    use thurm_proto::{GitDiffFile, TodoGroup, TodoItem, TodoListKey, TodoStatus};

    #[test]
    fn bundle_excludes_secrets_strips_controls_and_stays_under_budget() {
        let mut diff = GitDiff {
            root: "/repo".into(),
            branch: "main".into(),
            files: vec![
                GitDiffFile {
                    path: "src/lib.rs".into(),
                    old_path: None,
                    status: GitFileStatus::Modified,
                    added: 1,
                    removed: 1,
                    patch: "@@ -1 +1 @@\n-old\n+new\x00\x1b[31m".into(),
                    binary: false,
                    truncated: false,
                },
                GitDiffFile {
                    path: ".env.local".into(),
                    old_path: None,
                    status: GitFileStatus::Untracked,
                    added: 1,
                    removed: 0,
                    patch: "+API_KEY=supersecret".into(),
                    binary: false,
                    truncated: false,
                },
                GitDiffFile {
                    path: "certs/server.PEM".into(),
                    old_path: None,
                    status: GitFileStatus::Added,
                    added: 1,
                    removed: 0,
                    patch: "+PRIVATE KEY MATERIAL".into(),
                    binary: false,
                    truncated: false,
                },
                GitDiffFile {
                    path: ".env.example".into(),
                    old_path: None,
                    status: GitFileStatus::Added,
                    added: 1,
                    removed: 0,
                    patch: "+PORT=8080".into(),
                    binary: false,
                    truncated: false,
                },
            ],
            truncated: false,
        };
        diff.files.push(GitDiffFile {
            path: "renamed.txt".into(),
            old_path: Some("secrets.yaml".into()),
            status: GitFileStatus::Renamed,
            added: 0,
            removed: 0,
            patch: String::new(),
            binary: false,
            truncated: false,
        });

        let out = build_handoff_bundle(&HandoffBundleInput {
            mode: HandoffMode::Review,
            source_agent: Some("claude".into()),
            target_agent: "codex".into(),
            pane_title: Some("auth\x07fix".into()),
            cwd: Some("/repo".into()),
            branch: Some("agent/auth".into()),
            instruction: Some("Check\r\nfor bugs".into()),
            transcript_items: vec![
                AgentItem {
                    seq: 1,
                    timestamp_ms: None,
                    kind: AgentItemKind::User {
                        text: "Implement auth".into(),
                    },
                },
                AgentItem {
                    seq: 2,
                    timestamp_ms: None,
                    kind: AgentItemKind::Thinking {
                        text: "verbose hidden reasoning".into(),
                    },
                },
                AgentItem {
                    seq: 3,
                    timestamp_ms: None,
                    kind: AgentItemKind::ToolResult {
                        call_id: "1".into(),
                        name: Some("cargo".into()),
                        output: "x".repeat(500),
                        is_error: true,
                        truncated: false,
                    },
                },
            ],
            todo: Some(TodoList {
                list: TodoListKey::Pane(1),
                groups: vec![TodoGroup {
                    title: "Work".into(),
                    progress: None,
                    items: vec![TodoItem {
                        id: 1,
                        text: "Finish tests".into(),
                        status: TodoStatus::Active,
                    }],
                }],
                next_id: 2,
                rev: 1,
                updated_at_ms: 0,
            }),
            diff: Some(diff),
            commits: vec![GitCommitInfo {
                oid: "abcdef123456".into(),
                short_oid: "abcdef1".into(),
                summary: "wip auth".into(),
                author: "Dev".into(),
                timestamp: 1,
            }],
        });

        assert_eq!(out.omitted_secret_files, 3);
        assert!(out.byte_len <= HANDOFF_BUNDLE_MAX_BYTES);
        assert!(!out.prompt.contains("supersecret"));
        assert!(!out.prompt.contains("PRIVATE KEY MATERIAL"));
        assert!(!out.prompt.contains(".env.local"));
        assert!(!out.prompt.contains("server.PEM"));
        assert!(!out.prompt.contains("secrets.yaml"));
        assert!(out.prompt.contains(".env.example"));
        assert!(out.prompt.contains("PORT=8080"));
        assert!(!out.prompt.contains("verbose hidden reasoning"));
        assert!(out.prompt.contains("Implement auth"));
        assert!(out.prompt.contains("ToolError[cargo]:"));
        assert!(!out.prompt.chars().any(|c| c.is_control() && c != '\n' && c != '\t'));
    }
}
