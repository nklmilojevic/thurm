//! Built-in lens: `git.log`.

use thurm_proto::ext::{
    BadgeTone, TableAlign, TableColumn, TableRow, TextStyle, WIDGET_MAX_TABLE_ROWS, WidgetNode,
};

use crate::bounds::{clean_short, clean_title};
use crate::command::NormalizedCommand;
use crate::lines::LensLine;

struct CommitRow {
    hash: String,
    meta: String,
    subject: String,
}

fn is_hex_hash(token: &str) -> bool {
    (7..=64).contains(&token.len()) && token.bytes().all(|b| b.is_ascii_hexdigit())
}

pub fn parse(
    _cmd: &NormalizedCommand,
    lines: &[LensLine],
    _exit_code: Option<i32>,
) -> Option<Vec<WidgetNode>> {
    if lines.is_empty() {
        return None;
    }

    let mut commits: Vec<CommitRow> = Vec::new();
    let mut cur_hash: Option<String> = None;
    let mut cur_author: Option<String> = None;
    let mut cur_date: Option<String> = None;

    let flush_commit = |hash: &mut Option<String>,
                        author: &mut Option<String>,
                        date: &mut Option<String>,
                        subject: Option<String>,
                        out: &mut Vec<CommitRow>| {
        if let Some(h) = hash.take() {
            let meta = match (author.take(), date.take()) {
                (Some(a), Some(d)) => format!("{a} · {d}"),
                (Some(a), None) => a,
                (None, Some(d)) => d,
                (None, None) => String::new(),
            };
            out.push(CommitRow {
                hash: h,
                meta: clean_short(&meta),
                subject: clean_short(&subject.unwrap_or_default()),
            });
        }
    };

    let saw_full_header = lines.iter().any(|l| l.text.starts_with("commit "));
    if saw_full_header {
        for line in lines {
            let t = line.text.as_str();
            if let Some(rest) = t.strip_prefix("commit ") {
                flush_commit(
                    &mut cur_hash,
                    &mut cur_author,
                    &mut cur_date,
                    None,
                    &mut commits,
                );
                let hash = rest.split_whitespace().next().unwrap_or("");
                if is_hex_hash(hash) {
                    cur_hash = Some(clean_title(&hash[..hash.len().min(10)]));
                }
            } else if let Some(rest) = t.strip_prefix("Author:") {
                let author = rest.split('<').next().unwrap_or(rest).trim();
                cur_author = Some(author.to_owned());
            } else if let Some(rest) = t.strip_prefix("Date:") {
                cur_date = Some(rest.trim().to_owned());
            } else if cur_hash.is_some()
                && (t.starts_with("    ") || t.starts_with('\t'))
                && !t.trim().is_empty()
            {
                flush_commit(
                    &mut cur_hash,
                    &mut cur_author,
                    &mut cur_date,
                    Some(t.trim().to_owned()),
                    &mut commits,
                );
            }
        }
        flush_commit(
            &mut cur_hash,
            &mut cur_author,
            &mut cur_date,
            None,
            &mut commits,
        );
    } else {
        // `--oneline` / compact format: `<hash> <subject>`
        for line in lines {
            let t = line.text.trim();
            if t.is_empty() {
                continue;
            }
            let Some((hash, rest)) = t.split_once(' ') else {
                continue;
            };
            if !is_hex_hash(hash) {
                continue;
            }
            commits.push(CommitRow {
                hash: clean_title(&hash[..hash.len().min(10)]),
                meta: String::new(),
                subject: clean_short(rest.trim()),
            });
        }
    }

    if commits.is_empty() {
        return None;
    }

    let total = commits.len();
    let has_meta = commits.iter().any(|c| !c.meta.is_empty());
    let columns = if has_meta {
        vec![
            TableColumn {
                id: "hash".into(),
                label: "Commit".into(),
                align: TableAlign::Left,
                width_weight: Some(1.0),
            },
            TableColumn {
                id: "author".into(),
                label: "Author / Date".into(),
                align: TableAlign::Left,
                width_weight: Some(2.2),
            },
            TableColumn {
                id: "subject".into(),
                label: "Subject".into(),
                align: TableAlign::Left,
                width_weight: Some(4.0),
            },
        ]
    } else {
        vec![
            TableColumn {
                id: "hash".into(),
                label: "Commit".into(),
                align: TableAlign::Left,
                width_weight: Some(1.0),
            },
            TableColumn {
                id: "subject".into(),
                label: "Subject".into(),
                align: TableAlign::Left,
                width_weight: Some(5.0),
            },
        ]
    };

    let rows: Vec<TableRow> = commits
        .into_iter()
        .take(WIDGET_MAX_TABLE_ROWS)
        .enumerate()
        .map(|(idx, c)| TableRow {
            id: Some(format!("c{idx}")),
            cells: if has_meta {
                vec![c.hash, c.meta, c.subject]
            } else {
                vec![c.hash, c.subject]
            },
            tone: BadgeTone::Neutral,
        })
        .collect();

    let mut nodes = vec![WidgetNode::Table {
        id: None,
        columns,
        rows,
        empty_text: Some("No commits".into()),
        selectable: false,
        selected_row: None,
    }];

    if total > WIDGET_MAX_TABLE_ROWS {
        nodes.push(WidgetNode::Text {
            text: clean_short(&format!(
                "Showing {WIDGET_MAX_TABLE_ROWS} of {total} commits"
            )),
            tone: BadgeTone::Neutral,
            style: TextStyle::Caption,
            multiline: false,
        });
    }

    Some(nodes)
}
