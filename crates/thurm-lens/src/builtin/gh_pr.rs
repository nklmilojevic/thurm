//! Built-in lens: `gh.pr` (handles `gh pr list`, `gh pr status`, `gh pr view`).

use thurm_proto::ext::{
    BadgeTone, TableAlign, TableColumn, TableRow, TextStyle, WIDGET_MAX_TABLE_ROWS, WidgetNode,
};

use crate::bounds::{clean_short, clean_title};
use crate::command::NormalizedCommand;
use crate::lines::LensLine;

fn is_known_state(token: &str) -> bool {
    matches!(
        token.to_ascii_uppercase().as_str(),
        "OPEN" | "MERGED" | "CLOSED" | "DRAFT"
    )
}

fn split_multi_space(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let bytes = s.as_bytes();
    let mut start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b' ' {
            let mut end = i;
            while end < bytes.len() && bytes[end] == b' ' {
                end += 1;
            }
            if end - i >= 2 {
                let chunk = s[start..i].trim();
                if !chunk.is_empty() {
                    out.push(chunk);
                }
                start = end;
            }
            i = end;
        } else {
            i += 1;
        }
    }
    let tail = s[start..].trim();
    if !tail.is_empty() {
        out.push(tail);
    }
    out
}

fn parse_pr_id_prefix(s: &str) -> Option<(&str, &str)> {
    let rest_after_hash = s.strip_prefix('#')?;
    let digit_len = rest_after_hash
        .bytes()
        .take_while(|b| b.is_ascii_digit())
        .count();
    if digit_len == 0 {
        return None;
    }
    let num = &s[..=digit_len];
    let after = &rest_after_hash[digit_len..];
    Some((num, after))
}

fn is_list_header(line: &str) -> Option<bool> {
    let upper = line.to_ascii_uppercase();
    if (upper.starts_with("ID ") || upper.starts_with("ID\t")) && upper.contains("TITLE") {
        return Some(upper.contains("STATE"));
    }
    None
}

fn parse_pr_list_row(line: &LensLine, has_state_col: bool) -> Option<(&str, &str, &str, &str)> {
    if !line.tab_fields.is_empty() {
        let parts: Vec<&str> = line.tab_fields.iter().map(|s| s.trim()).collect();
        let (num, _) = parse_pr_id_prefix(parts[0])?;
        if parts.len() < 2 {
            return None;
        }
        let title = parts[1];
        let branch = parts.get(2).copied().unwrap_or("");
        let state = parts
            .get(3)
            .copied()
            .filter(|s| !s.is_empty() && is_known_state(s))
            .unwrap_or("UNKNOWN");
        return Some((num, title, branch, state));
    }

    let trimmed = line.text.trim();
    if trimmed.contains('\t') {
        let parts: Vec<&str> = trimmed.split('\t').map(str::trim).collect();
        let (num, _) = parse_pr_id_prefix(parts[0])?;
        if parts.len() < 2 {
            return None;
        }
        let title = parts[1];
        let branch = parts.get(2).copied().unwrap_or("");
        let state = parts
            .get(3)
            .copied()
            .filter(|s| !s.is_empty() && is_known_state(s))
            .unwrap_or("UNKNOWN");
        return Some((num, title, branch, state));
    }

    let (num, after_num) = parse_pr_id_prefix(trimmed)?;
    if !after_num.starts_with(' ') {
        return None;
    }
    let rest = after_num.trim();
    if rest.is_empty() {
        return None;
    }
    let mut parts = split_multi_space(rest);
    if parts.is_empty() {
        return None;
    }
    let mut state = "UNKNOWN";
    if (has_state_col || parts.len() >= 2)
        && let Some(last) = parts.last().copied()
    {
        if is_known_state(last) && parts.len() >= 2 {
            state = last;
            parts.pop();
        } else if let Some((prefix, tail)) = last.rsplit_once(' ')
            && is_known_state(tail)
        {
            state = tail;
            let prefix_trimmed = prefix.trim_end();
            if prefix_trimmed.is_empty() {
                parts.pop();
            } else if let Some(slot) = parts.last_mut() {
                *slot = prefix_trimmed;
            }
        }
    }
    let title = parts.first().copied()?;
    let branch = parts.get(1).copied().unwrap_or("");
    Some((num, title, branch, state))
}

/// Parses a `gh pr status` row like:
///   `#42 Subject [branch] - Merged`
///   `#42 Subject [branch]`
fn parse_pr_status_row(line: &str) -> Option<(&str, &str, &str, &str)> {
    let trimmed = line.trim();
    let (num, after_num) = parse_pr_id_prefix(trimmed)?;
    if !after_num.starts_with(' ') {
        return None;
    }
    let mut rest = after_num.trim();
    let mut state = "UNKNOWN";
    if let Some((before, after)) = rest.rsplit_once(" - ") {
        let candidate = after.trim();
        if is_known_state(candidate) {
            state = candidate;
            rest = before.trim_end();
        }
    }
    if let Some(open_bracket) = rest.rfind('[')
        && rest.ends_with(']')
        && open_bracket < rest.len() - 1
    {
        let title = rest[..open_bracket].trim_end();
        let branch = rest[open_bracket + 1..rest.len() - 1].trim();
        if !title.is_empty() {
            return Some((num, title, branch, state));
        }
    }
    if rest.is_empty() {
        return None;
    }
    Some((num, rest, "", state))
}

fn state_tone(state: &str) -> BadgeTone {
    let upper = state.to_ascii_uppercase();
    if upper.contains("MERGED") {
        BadgeTone::Accent
    } else if upper.contains("OPEN") {
        BadgeTone::Success
    } else if upper.contains("CLOSED") {
        BadgeTone::Danger
    } else if upper.contains("DRAFT") {
        BadgeTone::Warning
    } else {
        BadgeTone::Neutral
    }
}

fn parse_pr_view(lines: &[LensLine]) -> Option<Vec<WidgetNode>> {
    let mut nodes = Vec::new();
    let mut state_badge: Option<String> = None;
    let mut saw_raw_kv = false;

    let first_non_empty = lines.iter().position(|l| !l.text.trim().is_empty())?;
    let first_line = &lines[first_non_empty];
    let is_raw_kv = |l: &LensLine| -> bool {
        if let Some((k, v)) = l.text.trim().split_once(':') {
            !v.trim().is_empty()
                && matches!(
                    k.trim(),
                    "title"
                        | "state"
                        | "author"
                        | "labels"
                        | "assignees"
                        | "reviewers"
                        | "number"
                        | "url"
                        | "head"
                        | "base"
                )
        } else {
            false
        }
    };

    if is_raw_kv(first_line) {
        // Raw `gh pr view` format: key: value header terminated by `--`.
        for line in &lines[first_non_empty..] {
            let t = line.text.trim();
            if t == "--" {
                break;
            }
            if t.is_empty() {
                continue;
            }
            let Some((key, val)) = t.split_once(':') else {
                break;
            };
            let k = key.trim();
            let v = val.trim();
            if matches!(
                k,
                "title"
                    | "state"
                    | "author"
                    | "labels"
                    | "assignees"
                    | "reviewers"
                    | "number"
                    | "url"
                    | "head"
                    | "base"
            ) && !v.is_empty()
            {
                saw_raw_kv = true;
                if k == "state" {
                    state_badge = Some(v.to_owned());
                }
                nodes.push(WidgetNode::KeyValue {
                    key: clean_title(k),
                    value: clean_short(v),
                    tone: if k == "state" {
                        state_tone(v)
                    } else {
                        BadgeTone::Neutral
                    },
                    monospace: matches!(k, "number" | "url" | "head" | "base"),
                });
            }
        }
        if !saw_raw_kv {
            return None;
        }
    } else {
        // TTY `gh pr view` format: title line, state/author bullet line, optional metadata lines,
        // ended by the first blank line before the PR description body.
        let second = lines.get(first_non_empty + 1)?.text.trim();
        let state_word = second
            .split(|c: char| c.is_whitespace() || c == '•' || c == '·')
            .next()
            .unwrap_or("");
        if !is_known_state(state_word) {
            return None;
        }
        let state_upper = state_word.to_ascii_uppercase();
        state_badge = Some(state_upper.clone());
        nodes.push(WidgetNode::KeyValue {
            key: "title".into(),
            value: clean_short(first_line.text.trim()),
            tone: BadgeTone::Neutral,
            monospace: false,
        });
        nodes.push(WidgetNode::KeyValue {
            key: "state".into(),
            value: clean_title(&state_upper),
            tone: state_tone(&state_upper),
            monospace: false,
        });
        for line in &lines[first_non_empty + 2..] {
            let t = line.text.trim();
            if t.is_empty() {
                break;
            }
            if let Some((key, val)) = t.split_once(':') {
                let k = key.trim().to_ascii_lowercase();
                let v = val.trim();
                if matches!(
                    k.as_str(),
                    "labels" | "assignees" | "reviewers" | "milestone" | "projects" | "author"
                ) && !v.is_empty()
                {
                    nodes.push(WidgetNode::KeyValue {
                        key: clean_title(&k),
                        value: clean_short(v),
                        tone: BadgeTone::Neutral,
                        monospace: false,
                    });
                }
            }
        }
    }

    if let Some(st) = state_badge {
        nodes.insert(
            0,
            WidgetNode::Badge {
                text: clean_title(&st),
                tone: state_tone(&st),
                icon: Some("git-pull-request".into()),
            },
        );
    }
    Some(nodes)
}

pub fn parse(
    cmd: &NormalizedCommand,
    lines: &[LensLine],
    _exit_code: Option<i32>,
) -> Option<Vec<WidgetNode>> {
    if lines.iter().all(|l| l.text.trim().is_empty()) {
        return None;
    }

    if cmd.line.starts_with("gh pr view") {
        return parse_pr_view(lines);
    }

    let is_status = cmd.line.starts_with("gh pr status");
    let mut has_state_col = false;
    let mut rows = Vec::new();
    for line in lines {
        let trimmed = line.text.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !is_status
            && let Some(has_state) = is_list_header(trimmed)
        {
            has_state_col = has_state;
            continue;
        }
        let parsed = if is_status {
            parse_pr_status_row(trimmed)
        } else {
            parse_pr_list_row(line, has_state_col)
        };
        let Some((num_raw, title_raw, branch_raw, state_raw)) = parsed else {
            continue;
        };
        let num = clean_title(num_raw);
        let title = clean_short(title_raw);
        let branch = clean_short(branch_raw);
        let state = clean_title(state_raw);
        rows.push(TableRow {
            id: Some(format!("pr_{}", rows.len())),
            cells: vec![num, title, branch, state.clone()],
            tone: state_tone(&state),
        });
    }

    if rows.is_empty() {
        return None;
    }

    let total = rows.len();
    rows.truncate(WIDGET_MAX_TABLE_ROWS);
    let mut nodes = vec![WidgetNode::Table {
        id: None,
        columns: vec![
            TableColumn {
                id: "number".into(),
                label: "PR".into(),
                align: TableAlign::Left,
                width_weight: Some(0.9),
            },
            TableColumn {
                id: "title".into(),
                label: "Title".into(),
                align: TableAlign::Left,
                width_weight: Some(3.5),
            },
            TableColumn {
                id: "branch".into(),
                label: "Branch".into(),
                align: TableAlign::Left,
                width_weight: Some(2.0),
            },
            TableColumn {
                id: "state".into(),
                label: "State".into(),
                align: TableAlign::Left,
                width_weight: Some(1.1),
            },
        ],
        rows,
        empty_text: Some("No pull requests".into()),
        selectable: false,
        selected_row: None,
    }];

    if total > WIDGET_MAX_TABLE_ROWS {
        nodes.push(WidgetNode::Text {
            text: clean_short(&format!(
                "Showing {WIDGET_MAX_TABLE_ROWS} of {total} pull requests"
            )),
            tone: BadgeTone::Neutral,
            style: TextStyle::Caption,
            multiline: false,
        });
    }

    Some(nodes)
}
