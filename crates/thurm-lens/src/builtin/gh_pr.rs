//! Built-in lens: `gh.pr` (handles `gh pr list`, `gh pr status`, `gh pr view`).

use thurm_proto::ext::{
    BadgeTone, TableAlign, TableColumn, TableRow, TextStyle, WIDGET_MAX_TABLE_ROWS, WidgetNode,
};

use crate::bounds::{clean_short, clean_title};
use crate::command::NormalizedCommand;
use crate::lines::LensLine;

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

    // `gh pr list` / `gh pr status`: tab-separated or multi-space columns starting with `#<num>`.
    let mut rows = Vec::new();
    for line in &non_empty {
        if !line.starts_with('#') {
            continue;
        }
        let parts: Vec<&str> = if line.contains('\t') {
            line.split('\t').map(str::trim).collect()
        } else {
            line.split("  ")
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect()
        };
        if parts.len() < 2 {
            continue;
        }
        let num = clean_title(parts[0]);
        let title = clean_short(parts[1]);
        let branch = parts.get(2).map(|s| clean_short(s)).unwrap_or_default();
        let state = parts
            .get(3)
            .map(|s| clean_title(s))
            .unwrap_or_else(|| "OPEN".into());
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
