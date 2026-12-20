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
    if file.is_empty() {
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

fn parse_heading_match_line(line: &str) -> Option<(&str, &str)> {
    let (num, rest) = line.split_once(':')?;
    if !num.is_empty() && num.bytes().all(|b| b.is_ascii_digit()) {
        Some((num, rest.trim()))
    } else {
        None
    }
}

fn is_heading_context_line(line: &str) -> bool {
    let Some((num, _rest)) = line.split_once('-') else {
        return false;
    };
    !num.is_empty() && num.bytes().all(|b| b.is_ascii_digit())
}

fn heading_group_has_match(lines: &[LensLine], start_idx: usize) -> bool {
    for line in &lines[start_idx..] {
        let t = line.text.trim_end();
        if t.is_empty() || t == "--" {
            return false;
        }
        if parse_heading_match_line(t).is_some() {
            return true;
        }
        if is_heading_context_line(t) {
            continue;
        }
        return false;
    }
    false
}

/// Returns true when `rg` was invoked with explicit `--heading` and filenames are known to be
/// emitted (explicit `-H`/`--with-filename`, or default behavior with 0 or 2+ path arguments —
/// never assumed for a single explicit input, where ripgrep omits filenames for a file).
fn explicit_heading_with_filenames(cmd: &NormalizedCommand) -> bool {
    if cmd.program != "rg" {
        return false;
    }
    let mut heading = false;
    let mut with_filename: Option<bool> = None;
    let mut has_explicit_pattern = false;
    let mut positionals = 0usize;
    let mut skip_value = false;
    let mut after_dashdash = false;
    for arg in &cmd.args {
        if skip_value {
            skip_value = false;
            continue;
        }
        if after_dashdash {
            positionals += 1;
            continue;
        }
        if arg == "--" {
            after_dashdash = true;
            continue;
        }
        match arg.as_str() {
            "--heading" => heading = true,
            "--no-heading" => heading = false,
            "-H" | "--with-filename" => with_filename = Some(true),
            "-I" | "--no-filename" => with_filename = Some(false),
            "-e" | "-f" | "--regexp" | "--file" => {
                has_explicit_pattern = true;
                skip_value = true;
            }
            s if s.starts_with("--regexp=") || s.starts_with("--file=") => {
                has_explicit_pattern = true;
            }
            "-g" | "-t" | "-T" | "-m" | "-A" | "-B" | "-C" | "-M" | "-j" | "-r"
            | "--glob" | "--iglob" | "--type" | "--type-not"
            | "--max-count" | "--after-context" | "--before-context" | "--context"
            | "--max-columns" | "--threads" | "--replace" | "--color" | "--colors"
            | "--encoding" | "--max-depth" | "--max-filesize" | "--sort" | "--sortr"
            | "--context-separator" | "--field-context-separator" | "--field-match-separator"
            | "--path-separator" => skip_value = true,
            s if s.starts_with('-') && !s.starts_with("--") && s.len() > 1 => {
                // Grouped short flags (e.g. `-nI`, `-nH`, `-nB1`, `-nB 1`, `-efoo`).
                // Flags taking a value consume the rest of this arg, or the next arg if empty.
                let tail = &s[1..];
                for (idx, ch) in tail.char_indices() {
                    let has_inline_rest = idx + ch.len_utf8() < tail.len();
                    match ch {
                        'H' => with_filename = Some(true),
                        'I' => with_filename = Some(false),
                        'e' | 'f' => {
                            has_explicit_pattern = true;
                            if !has_inline_rest {
                                skip_value = true;
                            }
                            break;
                        }
                        'g' | 't' | 'T' | 'm' | 'A' | 'B' | 'C' | 'M' | 'j' | 'r' => {
                            if !has_inline_rest {
                                skip_value = true;
                            }
                            break;
                        }
                        _ => {}
                    }
                }
            }
            s if s.starts_with("--") => {}
            _ => positionals += 1,
        }
    }
    if !heading {
        return false;
    }
    match with_filename {
        Some(explicit) => explicit,
        None => {
            let path_count = if has_explicit_pattern {
                positionals
            } else {
                positionals.saturating_sub(1)
            };
            path_count != 1
        }
    }
}

pub fn parse(
    cmd: &NormalizedCommand,
    lines: &[LensLine],
    _exit_code: Option<i32>,
) -> Option<Vec<WidgetNode>> {
    if lines.is_empty() {
        return None;
    }

    let explicit_heading = explicit_heading_with_filenames(cmd);
    let mut matches = Vec::new();
    let mut files = BTreeSet::new();
    let mut current_file: Option<String> = None;
    let mut expect_heading = true;

    for (idx, line) in lines.iter().enumerate() {
        let t = line.text.trim_end();
        if t.is_empty() {
            current_file = None;
            expect_heading = true;
            continue;
        }
        if t == "--" {
            continue;
        }
        if expect_heading
            && parse_match_line(t).is_none()
            && parse_heading_match_line(t).is_none()
            && (explicit_heading || !is_heading_context_line(t))
            && heading_group_has_match(lines, idx + 1)
        {
            current_file = Some(t.to_owned());
            expect_heading = false;
            continue;
        }
        if let Some(ref f) = current_file
            && let Some((num, text)) = parse_heading_match_line(t)
        {
            files.insert(f.clone());
            matches.push(SearchMatch {
                file: f.clone(),
                line_no: num.to_owned(),
                text: text.to_owned(),
            });
            continue;
        }
        if let Some(m) = parse_match_line(t) {
            files.insert(m.file.clone());
            matches.push(m);
            expect_heading = false;
            continue;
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
