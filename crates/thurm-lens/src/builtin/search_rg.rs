//! Built-in lens: `search.rg` (handles `rg`, `grep`, `git grep`).

use std::collections::BTreeSet;

use thurm_proto::ext::{
    BadgeTone, StatItem, TableAlign, TableColumn, TableRow, TextStyle, WIDGET_MAX_TABLE_ROWS,
    WidgetNode,
};

use crate::bounds::{clean_short, clean_title};
use crate::command::NormalizedCommand;
use crate::lines::LensLine;

struct SearchMatch {
    file: String,
    line_no: String,
    text: String,
}

fn parse_match_line(line: &str) -> Option<SearchMatch> {
    let mut parts = line.splitn(3, ':');
    let file = parts.next()?.trim();
    if file.is_empty() || file.contains(' ') {
        return None;
    }
    let second = parts.next()?;
    if let Some(third) = parts.next()
        && !second.is_empty()
        && second.bytes().all(|b| b.is_ascii_digit())
    {
        return Some(SearchMatch {
            file: file.to_owned(),
            line_no: second.to_owned(),
            text: third.trim().to_owned(),
        });
    }
    None
}

pub fn parse(
    _cmd: &NormalizedCommand,
    lines: &[LensLine],
    _exit_code: Option<i32>,
) -> Option<Vec<WidgetNode>> {
    if lines.is_empty() {
        return None;
    }

    let mut matches = Vec::new();
    let mut files = BTreeSet::new();
    let mut current_file: Option<String> = None;

    for line in lines {
        let t = line.text.trim_end();
        if t.is_empty() || t == "--" {
            continue;
        }
        if let Some(m) = parse_match_line(t) {
            files.insert(m.file.clone());
            matches.push(m);
            continue;
        }
        // Ripgrep heading format: file header line followed by `<line>:<content>`.
        if let Some((num, rest)) = t.split_once(':')
            && !num.is_empty()
            && num.bytes().all(|b| b.is_ascii_digit())
            && let Some(ref f) = current_file
        {
            files.insert(f.clone());
            matches.push(SearchMatch {
                file: f.clone(),
                line_no: num.to_owned(),
                text: rest.trim().to_owned(),
            });
            continue;
        }
        if !t.contains(' ') && (t.contains('/') || t.contains('.')) {
            current_file = Some(t.to_owned());
        }
    }

    if matches.is_empty() {
        return None;
    }

    let total = matches.len();
    let file_count = files.len();
    let rows: Vec<TableRow> = matches
        .into_iter()
        .take(WIDGET_MAX_TABLE_ROWS)
        .enumerate()
        .map(|(i, m)| TableRow {
            id: Some(format!("m{i}")),
            cells: vec![
                clean_short(&m.file),
                clean_title(&m.line_no),
                clean_short(&m.text),
            ],
            tone: BadgeTone::Neutral,
        })
        .collect();

    let mut nodes = vec![
        WidgetNode::Stats {
            items: vec![
                StatItem {
                    label: "Matches".into(),
                    value: total.to_string(),
                    tone: BadgeTone::Accent,
                    ..Default::default()
                },
                StatItem {
                    label: "Files".into(),
                    value: file_count.to_string(),
                    tone: BadgeTone::Neutral,
                    ..Default::default()
                },
            ],
        },
        WidgetNode::Table {
            id: None,
            columns: vec![
                TableColumn {
                    id: "file".into(),
                    label: "File".into(),
                    align: TableAlign::Left,
                    width_weight: Some(2.4),
                },
                TableColumn {
                    id: "line".into(),
                    label: "Line".into(),
                    align: TableAlign::Right,
                    width_weight: Some(0.8),
                },
                TableColumn {
                    id: "match".into(),
                    label: "Match".into(),
                    align: TableAlign::Left,
                    width_weight: Some(4.0),
                },
            ],
            rows,
            empty_text: Some("No matches".into()),
            selectable: false,
            selected_row: None,
        },
    ];

    if total > WIDGET_MAX_TABLE_ROWS {
        nodes.push(WidgetNode::Text {
            text: clean_short(&format!(
                "Showing {WIDGET_MAX_TABLE_ROWS} of {total} matches"
            )),
            tone: BadgeTone::Neutral,
            style: TextStyle::Caption,
            multiline: false,
        });
    }

    Some(nodes)
}
