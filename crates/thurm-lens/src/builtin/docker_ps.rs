//! Built-in lens: `docker.ps` (handles `docker ps` and `docker images`).

use thurm_proto::ext::{
    BadgeTone, TableAlign, TableColumn, TableRow, TextStyle, WIDGET_MAX_TABLE_COLUMNS,
    WIDGET_MAX_TABLE_ROWS, WidgetNode,
};

use crate::bounds::{clean_short, clean_title};
use crate::builtin::{col_id_from_label, slice_wide_row_bounded, split_wide_columns};
use crate::command::NormalizedCommand;
use crate::lines::LensLine;

fn status_tone(status: &str) -> BadgeTone {
    let lower = status.to_ascii_lowercase();
    if lower.contains("(paused)") || lower.starts_with("paused") || lower.starts_with("restarting")
    {
        BadgeTone::Warning
    } else if lower.starts_with("up ") {
        if lower.contains("unhealthy") {
            BadgeTone::Danger
        } else {
            BadgeTone::Success
        }
    } else if lower.starts_with("exited (0)") {
        BadgeTone::Neutral
    } else if lower.starts_with("exited") || lower.starts_with("dead") {
        BadgeTone::Danger
    } else {
        BadgeTone::Neutral
    }
}

pub fn parse(
    _cmd: &NormalizedCommand,
    lines: &[LensLine],
    _exit_code: Option<i32>,
) -> Option<Vec<WidgetNode>> {
    let non_empty: Vec<&str> = lines
        .iter()
        .map(|l| l.text.as_str())
        .filter(|s| !s.trim().is_empty())
        .collect();
    if non_empty.len() < 2 {
        return None;
    }

    let header = non_empty[0];
    let parsed_cols = split_wide_columns(header);
    if parsed_cols.len() < 2 {
        return None;
    }

    let end_limit = parsed_cols.get(WIDGET_MAX_TABLE_COLUMNS).map(|(_, s)| *s);
    let kept_cols: Vec<(String, usize)> = parsed_cols
        .into_iter()
        .take(WIDGET_MAX_TABLE_COLUMNS)
        .collect();
    let starts: Vec<usize> = kept_cols.iter().map(|(_, s)| *s).collect();
    let status_idx = kept_cols
        .iter()
        .position(|(label, _)| label.eq_ignore_ascii_case("STATUS"));

    let mut seen_ids = std::collections::HashSet::new();
    let columns: Vec<TableColumn> = kept_cols
        .iter()
        .enumerate()
        .map(|(i, (label, _))| {
            let mut id = col_id_from_label(label, i);
            if !seen_ids.insert(id.clone()) {
                let mut suffix = i;
                loop {
                    id = format!("col_{suffix}");
                    if seen_ids.insert(id.clone()) {
                        break;
                    }
                    suffix += 1;
                }
            }
            TableColumn {
                id,
                label: clean_title(label),
                align: TableAlign::Left,
                width_weight: Some(1.0),
            }
        })
        .collect();

    let total = non_empty.len() - 1;
    let rows: Vec<TableRow> = non_empty[1..]
        .iter()
        .take(WIDGET_MAX_TABLE_ROWS)
        .enumerate()
        .map(|(i, line)| {
            let cells: Vec<String> = slice_wide_row_bounded(line, &starts, end_limit)
                .into_iter()
                .map(|c| clean_short(&c))
                .collect();
            let tone = status_idx
                .and_then(|idx| cells.get(idx))
                .map_or(BadgeTone::Neutral, |s| status_tone(s));
            TableRow {
                id: Some(format!("r{i}")),
                cells,
                tone,
            }
        })
        .collect();

    let mut nodes = vec![WidgetNode::Table {
        id: None,
        columns,
        rows,
        empty_text: Some("No entries".into()),
        selectable: false,
        selected_row: None,
    }];

    if total > WIDGET_MAX_TABLE_ROWS {
        nodes.push(WidgetNode::Text {
            text: clean_short(&format!(
                "Showing {WIDGET_MAX_TABLE_ROWS} of {total} rows"
            )),
            tone: BadgeTone::Neutral,
            style: TextStyle::Caption,
            multiline: false,
        });
    }

    Some(nodes)
}
