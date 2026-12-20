//! Built-in lens: `k8s.get` (handles `kubectl get *`).

use thurm_proto::ext::{
    BadgeTone, TableAlign, TableColumn, TableRow, TextStyle, WIDGET_MAX_TABLE_COLUMNS,
    WIDGET_MAX_TABLE_ROWS, WidgetNode,
};

use crate::bounds::{clean_short, clean_title};
use crate::builtin::{col_id_from_label, slice_wide_row, split_wide_columns};
use crate::command::NormalizedCommand;
use crate::lines::LensLine;

fn k8s_status_tone(status: &str, ready: Option<&str>) -> BadgeTone {
    let lower = status.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "running" | "succeeded" | "completed" | "active" | "bound" | "available"
    ) {
        if let Some(r) = ready
            && let Some((have, want)) = r.split_once('/')
            && have != want
        {
            return BadgeTone::Warning;
        }
        BadgeTone::Success
    } else if lower.contains("pending")
        || lower.contains("creating")
        || lower.contains("terminating")
        || lower.contains("init")
    {
        BadgeTone::Warning
    } else if lower.contains("error")
        || lower.contains("crash")
        || lower.contains("fail")
        || lower.contains("oom")
        || lower.contains("backoff")
    {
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

    let parsed_cols = split_wide_columns(non_empty[0]);
    if parsed_cols.len() < 2 {
        return None;
    }

    let kept_cols: Vec<(String, usize)> = parsed_cols
        .into_iter()
        .take(WIDGET_MAX_TABLE_COLUMNS)
        .collect();
    let starts: Vec<usize> = kept_cols.iter().map(|(_, s)| *s).collect();
    let status_idx = kept_cols
        .iter()
        .position(|(label, _)| label.eq_ignore_ascii_case("STATUS"));
    let ready_idx = kept_cols
        .iter()
        .position(|(label, _)| label.eq_ignore_ascii_case("READY"));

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
            let cells: Vec<String> = slice_wide_row(line, &starts)
                .into_iter()
                .map(|c| clean_short(&c))
                .collect();
            let status = status_idx.and_then(|idx| cells.get(idx)).map(String::as_str);
            let ready = ready_idx.and_then(|idx| cells.get(idx)).map(String::as_str);
            let tone = match status {
                Some(s) => k8s_status_tone(s, ready),
                None => BadgeTone::Neutral,
            };
            TableRow {
                id: Some(format!("k{i}")),
                cells,
                tone,
            }
        })
        .collect();

    let mut nodes = vec![WidgetNode::Table {
        id: None,
        columns,
        rows,
        empty_text: Some("No resources".into()),
        selectable: false,
        selected_row: None,
    }];

    if total > WIDGET_MAX_TABLE_ROWS {
        nodes.push(WidgetNode::Text {
            text: clean_short(&format!(
                "Showing {WIDGET_MAX_TABLE_ROWS} of {total} resources"
            )),
            tone: BadgeTone::Neutral,
            style: TextStyle::Caption,
            multiline: false,
        });
    }

    Some(nodes)
}
