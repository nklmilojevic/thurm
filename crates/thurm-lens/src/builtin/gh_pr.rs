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

fn parse_pr_row(line: &str) -> Option<(&str, &str, &str, &str)> {
    let rest_after_hash = line.strip_prefix('#')?;
    let digit_len = rest_after_hash
        .bytes()
        .take_while(|b| b.is_ascii_digit())
        .count();
    if digit_len == 0 {
        return None;
    }
    let num = &line[..=digit_len];
    let after_num = &rest_after_hash[digit_len..];
    if after_num.is_empty() {
        return None;
    }
    if line.contains('\t') {
        let parts: Vec<&str> = line.split('\t').map(str::trim).collect();
        if parts.len() < 2 {
            return None;
        }
        let title = parts[1];
        let branch = parts.get(2).copied().unwrap_or("");
        let state = parts
            .get(3)
            .copied()
            .filter(|s| !s.is_empty())
            .unwrap_or("OPEN");
        return Some((parts[0], title, branch, state));
    }
    // Space-expanded output: `#<digits>` must be followed by at least one space.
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
    let mut state = "OPEN";
    if let Some(last) = parts.last().copied() {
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

pub fn parse(
    cmd: &NormalizedCommand,
    lines: &[LensLine],
    _exit_code: Option<i32>,
) -> Option<Vec<WidgetNode>> {
    let non_empty: Vec<&str> = lines
        .iter()
        .map(|l| l.text.trim())
        .filter(|s| !s.is_empty())
        .collect();
    if non_empty.is_empty() {
        return None;
    }

    // `gh pr view`: key/value header lines (`title:\t...`, `state:\tOPEN`, `author:\t...`).
    if cmd.line.starts_with("gh pr view") {
        let mut nodes = Vec::new();
        let mut state_badge: Option<String> = None;
        for line in &non_empty {
            if let Some((key, val)) = line.split_once(':') {
                let k = key.trim();
                let v = val.trim();
                if matches!(
                    k,
                    "title" | "state" | "author" | "labels" | "assignees" | "reviewers" | "number" | "url" | "head" | "base"
                ) && !v.is_empty()
                {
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
        }
        if nodes.is_empty() {
            return None;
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
        return Some(nodes);
    }

    // `gh pr list` / `gh pr status`: tab-separated or space-expanded columns starting with `#<digits>`.
    let mut rows = Vec::new();
    for line in &non_empty {
        let Some((num_raw, title_raw, branch_raw, state_raw)) = parse_pr_row(line) else {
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
