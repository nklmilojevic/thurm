//! Compact, secret-free cross-agent handoff prompt builder shared by CLI and macOS UI.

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

fn truncate_chars(s: &str, max_chars: usize, truncated: &mut bool) -> String {
    let clean = sanitize_text(s);
    for (count, (idx, _)) in clean.char_indices().enumerate() {
        if count == max_chars {
            *truncated = true;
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
        let (tx_sec, tx_trunc) =
            format_transcript(&input.transcript_items, TRANSCRIPT_BUDGET_BYTES);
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

fn format_transcript_item(item: &AgentItem, truncated: &mut bool) -> Option<String> {
    match &item.kind {
        AgentItemKind::Thinking { .. } => None,
        AgentItemKind::User { text } => {
            let clean = truncate_chars(text.trim(), 1500, truncated);
            (!clean.trim().is_empty()).then(|| format!("User: {clean}"))
        }
        AgentItemKind::Assistant { text } => {
            let clean = truncate_chars(text.trim(), 1500, truncated);
            (!clean.trim().is_empty()).then(|| format!("Assistant: {clean}"))
        }
        AgentItemKind::ToolCall { name, summary, .. } => {
            let n = truncate_chars(name.trim(), TOOL_OUTPUT_MAX_CHARS, truncated);
            let s = truncate_chars(summary.trim(), TOOL_OUTPUT_MAX_CHARS, truncated);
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
                .map(|n| truncate_chars(n.trim(), TOOL_OUTPUT_MAX_CHARS, truncated))
                .filter(|n| !n.is_empty())
                .unwrap_or_else(|| "tool".to_owned());
            let preview = truncate_chars(output.trim(), TOOL_OUTPUT_MAX_CHARS, truncated);
            Some(format!("ToolError[{label}]: {preview}"))
        }
        AgentItemKind::Notice { text, is_error } => {
            let clean = truncate_chars(text.trim(), TOOL_OUTPUT_MAX_CHARS, truncated);
            if clean.is_empty() {
                None
            } else if *is_error {
                Some(format!("ErrorNotice: {clean}"))
            } else {
                Some(format!("Notice: {clean}"))
            }
        }
        AgentItemKind::Other { label, text } => {
            let clean = truncate_chars(text.trim(), TOOL_OUTPUT_MAX_CHARS, truncated);
            (!clean.is_empty()).then(|| {
                format!(
                    "{}: {clean}",
                    truncate_chars(label.trim(), TOOL_OUTPUT_MAX_CHARS, truncated)
                )
            })
        }
    }
}

fn format_transcript(items: &[AgentItem], budget: usize) -> (String, bool) {
    const HEADER: &str = "## Agent Transcript Summary";
    const OMITTED: &str = "\n...(earlier transcript items omitted)";

    let first = items.iter().enumerate().find_map(|(idx, item)| {
        let AgentItemKind::User { text } = &item.kind else {
            return None;
        };
        let clean = sanitize_text(text.trim());
        (!clean.trim().is_empty()).then(|| (idx, format!("User: {clean}")))
    });
    let mut truncated = false;
    let mut remaining = budget.saturating_sub(HEADER.len());
    if let Some((_, request)) = &first {
        let preview = request
            .char_indices()
            .nth("User: ".len() + 1500)
            .map_or(request.len(), |(end, _)| end + 3);
        let reserve = preview
            .min(request.len())
            .min(remaining.saturating_sub(1) / 2);
        remaining = remaining.saturating_sub(1 + reserve);
    }

    let mut omitted = false;
    let mut tail: Vec<String> = Vec::new();
    for (idx, item) in items.iter().enumerate().rev() {
        if first.as_ref().is_some_and(|(i, _)| *i == idx) {
            continue;
        }
        let Some(line) = format_transcript_item(item, &mut truncated) else {
            continue;
        };
        if line.len() + 1 > remaining {
            truncated = true;
            while remaining < OMITTED.len() {
                let Some(oldest) = tail.pop() else { break };
                remaining += oldest.len() + 1;
            }
            if remaining >= OMITTED.len() {
                omitted = true;
            }
            break;
        }
        remaining -= line.len() + 1;
        tail.push(line);
    }
    if first.is_none() && tail.is_empty() && !omitted {
        return (String::new(), truncated);
    }
    let mut out = String::from(HEADER);
    if let Some((_, request)) = &first {
        // Grow the opening preview only after protecting the recent suffix.
        let suffix = tail.iter().map(|line| line.len() + 1).sum::<usize>()
            + if omitted { OMITTED.len() } else { 0 };
        let limit = budget.saturating_sub(HEADER.len() + 1 + suffix);
        out.push('\n');
        if request.len() > limit {
            let end = request.floor_char_boundary(limit.saturating_sub(3));
            out.push_str(&request[..end]);
            out.push_str("...");
            truncated = true;
        } else {
            out.push_str(request);
        }
    }
    if omitted {
        out.push_str(OMITTED);
    }
    for line in tail.iter().rev() {
        out.push('\n');
        out.push_str(line);
    }
    out.truncate(out.floor_char_boundary(budget));
    (out, truncated)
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

    fn item(kind: AgentItemKind) -> AgentItem {
        AgentItem {
            seq: 1,
            timestamp_ms: None,
            kind,
        }
    }

    #[test]
    fn transcript_omission_marker_does_not_displace_newest_turn() {
        let items = [
            item(AgentItemKind::User {
                text: "original".into(),
            }),
            item(AgentItemKind::Thinking {
                text: "private".into(),
            }),
            item(AgentItemKind::Assistant {
                text: "old".repeat(50),
            }),
            item(AgentItemKind::Assistant {
                text: "middle".repeat(8),
            }),
            item(AgentItemKind::User {
                text: "follow up".into(),
            }),
            item(AgentItemKind::Assistant {
                text: "latest 🦀".into(),
            }),
        ];
        let expected = "## Agent Transcript Summary\nUser: original\n...(earlier transcript items omitted)\nUser: follow up\nAssistant: latest 🦀";
        let budget = expected.len() + 26;
        let (text, truncated) = format_transcript(&items, budget);
        assert!(truncated);
        assert_eq!(text, expected);
        let (full, truncated) = format_transcript(&items, TRANSCRIPT_BUDGET_BYTES);
        assert!(!truncated);
        assert!(!full.contains("private"));
        assert_eq!(format_transcript(&items, full.len()), (full.clone(), false));
        for limit in 0..full.len() {
            let (text, truncated) = format_transcript(&items, limit);
            assert!(truncated);
            assert!(text.len() <= limit);
        }
    }

    #[test]
    fn opening_preview_grows_only_after_recent_turns_fit() {
        let items = [
            item(AgentItemKind::User {
                text: "x".repeat(8000),
            }),
            item(AgentItemKind::User {
                text: "follow up".into(),
            }),
            item(AgentItemKind::Assistant {
                text: "🦀".repeat(1500),
            }),
            item(AgentItemKind::Assistant {
                text: "🌍".repeat(1500),
            }),
        ];
        let (text, truncated) = format_transcript(&items, TRANSCRIPT_BUDGET_BYTES);
        assert!(truncated);
        assert_eq!(text.len(), TRANSCRIPT_BUDGET_BYTES);
        assert!(text.contains(&"x".repeat(1501)));
        assert!(text.ends_with(&format!(
            "...\nUser: follow up\nAssistant: {}\nAssistant: {}",
            "🦀".repeat(1500),
            "🌍".repeat(1500)
        )));
    }

    #[test]
    fn clipping_only_a_tool_label_marks_the_bundle_truncated() {
        let out = build_handoff_bundle(&HandoffBundleInput {
            transcript_items: vec![
                item(AgentItemKind::User {
                    text: "check".into(),
                }),
                item(AgentItemKind::ToolCall {
                    call_id: "1".into(),
                    name: "x".repeat(TOOL_OUTPUT_MAX_CHARS + 1),
                    summary: "ok".into(),
                    detail: None,
                    is_diff: false,
                }),
            ],
            ..Default::default()
        });
        assert!(out.truncated);
        assert!(out.prompt.ends_with(&format!(
            "ToolCall[{}...]: ok",
            "x".repeat(TOOL_OUTPUT_MAX_CHARS)
        )));
    }

    #[test]
    fn oversized_utf8_request_and_tool_name_leave_room_for_recent_turns() {
        let out = build_handoff_bundle(&HandoffBundleInput {
            transcript_items: vec![
                item(AgentItemKind::User {
                    text: "\x00".into(),
                }),
                item(AgentItemKind::User {
                    text: format!("original\n{}", "🦀".repeat(5000)),
                }),
                item(AgentItemKind::Thinking {
                    text: "private".into(),
                }),
                item(AgentItemKind::User {
                    text: "follow up".into(),
                }),
                item(AgentItemKind::Assistant {
                    text: "界".repeat(1500),
                }),
                item(AgentItemKind::ToolCall {
                    call_id: "1".into(),
                    name: "🦀".repeat(5000),
                    summary: "latest".into(),
                    detail: None,
                    is_diff: false,
                }),
            ],
            ..Default::default()
        });
        let (_, transcript) = out.prompt.split_once("\n\n").unwrap();
        assert!(out.truncated);
        assert_eq!(out.byte_len, out.prompt.len());
        assert!(transcript.len() <= TRANSCRIPT_BUDGET_BYTES);
        assert_eq!(transcript.matches("User: original").count(), 1);
        assert!(transcript.contains("🦀...\nUser: follow up\nAssistant: 界"));
        assert!(transcript.ends_with("...]: latest"));
        assert!(!transcript.contains("private"));
    }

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
        assert!(
            !out.prompt
                .chars()
                .any(|c| c.is_control() && c != '\n' && c != '\t')
        );
    }
}
