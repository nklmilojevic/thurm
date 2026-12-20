//! Built-in lens: `files.ls` (long-format `ls -l` / `eza -l`; returns `None` for plain listings).

use thurm_proto::ext::{
    BadgeTone, TableAlign, TableColumn, TableRow, TextStyle, WIDGET_MAX_TABLE_ROWS, WidgetNode,
};

use crate::bounds::{clean_short, clean_title};
use crate::command::NormalizedCommand;
use crate::lines::LensLine;

fn is_mode_string(tok: &str) -> bool {
    if tok.len() < 10 {
        return false;
    }
    let bytes = tok.as_bytes();
    matches!(bytes[0], b'-' | b'.' | b'd' | b'l' | b'c' | b'b' | b'p' | b's')
        && bytes[1..10]
            .iter()
            .all(|b| matches!(b, b'r' | b'w' | b'x' | b'-' | b's' | b'S' | b't' | b'T'))
}

fn entry_tone(mode: &str) -> BadgeTone {
    match mode.as_bytes().first() {
        Some(b'd') => BadgeTone::Accent,
        Some(b'l') => BadgeTone::Warning,
        _ if mode.contains('x') => BadgeTone::Success,
        _ => BadgeTone::Neutral,
    }
}

fn split_token_spans(s: &str) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    let mut in_tok = false;
    let mut start = 0usize;
    for (idx, ch) in s.char_indices() {
        if ch.is_whitespace() {
            if in_tok {
                spans.push((start, idx));
                in_tok = false;
            }
        } else if !in_tok {
            start = idx;
            in_tok = true;
        }
    }
    if in_tok {
        spans.push((start, s.len()));
    }
    spans
}

pub fn parse(
    cmd: &NormalizedCommand,
    lines: &[LensLine],
    _exit_code: Option<i32>,
) -> Option<Vec<WidgetNode>> {
    let is_eza = cmd.program == "eza";
    let mut entries = Vec::new();
    for line in lines {
        let t = line.text.trim();
        if t.is_empty() || t.starts_with("total ") {
            continue;
        }
        let spans = split_token_spans(t);
        if spans.is_empty() {
            continue;
        }
        let tok = |idx: usize| -> &str {
            let (s, e) = spans[idx];
            &t[s..e]
        };
        if is_eza {
            // `eza -l`: mode size owner day month time name... (7+ columns)
            if spans.len() >= 7 && is_mode_string(tok(0)) {
                let mode = tok(0);
                let size = tok(1);
                let owner = tok(2);
                let modified = format!("{} {} {}", tok(3), tok(4), tok(5));
                let name = &t[spans[6].0..];
                entries.push((
                    clean_title(mode),
                    clean_title(owner),
                    clean_title(size),
                    clean_short(&modified),
                    clean_short(name),
                    entry_tone(mode),
                ));
            }
        } else {
            // Standard `ls -l`: mode links owner group size month day time/year name...
            if spans.len() >= 9 && is_mode_string(tok(0)) {
                let mode = tok(0);
                let owner = tok(2);
                let size = tok(4);
                let modified = format!("{} {} {}", tok(5), tok(6), tok(7));
                let name = &t[spans[8].0..];
                entries.push((
                    clean_title(mode),
                    clean_title(owner),
                    clean_title(size),
                    clean_short(&modified),
                    clean_short(name),
                    entry_tone(mode),
                ));
            }
        }
    }

    // Keep plain/single-column `ls` output raw.
    if entries.is_empty() {
        return None;
    }

    let total = entries.len();
    let rows: Vec<TableRow> = entries
        .into_iter()
        .take(WIDGET_MAX_TABLE_ROWS)
        .enumerate()
        .map(|(i, (mode, owner, size, modified, name, tone))| TableRow {
            id: Some(format!("e{i}")),
            cells: vec![name, size, modified, mode, owner],
            tone,
        })
        .collect();

    let mut nodes = vec![WidgetNode::Table {
        id: None,
        columns: vec![
            TableColumn {
                id: "name".into(),
                label: "Name".into(),
                align: TableAlign::Left,
                width_weight: Some(3.0),
            },
            TableColumn {
                id: "size".into(),
                label: "Size".into(),
                align: TableAlign::Right,
                width_weight: Some(1.0),
            },
            TableColumn {
                id: "modified".into(),
                label: "Modified".into(),
                align: TableAlign::Left,
                width_weight: Some(1.6),
            },
            TableColumn {
                id: "mode".into(),
                label: "Mode".into(),
                align: TableAlign::Left,
                width_weight: Some(1.2),
            },
            TableColumn {
                id: "owner".into(),
                label: "Owner".into(),
                align: TableAlign::Left,
                width_weight: Some(1.0),
            },
        ],
        rows,
        empty_text: Some("Empty directory".into()),
        selectable: false,
        selected_row: None,
    }];

    if total > WIDGET_MAX_TABLE_ROWS {
        nodes.push(WidgetNode::Text {
            text: clean_short(&format!(
                "Showing {WIDGET_MAX_TABLE_ROWS} of {total} entries"
            )),
            tone: BadgeTone::Neutral,
            style: TextStyle::Caption,
            multiline: false,
        });
    }

    Some(nodes)
}
