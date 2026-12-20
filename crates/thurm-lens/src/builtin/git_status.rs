//! Built-in lens: `git.status`.

use thurm_proto::ext::{
    BadgeTone, StatItem, TableAlign, TableColumn, TableRow, TextStyle, WIDGET_MAX_TABLE_ROWS,
    WidgetNode,
};

use crate::bounds::{clean_short, clean_title};
use crate::command::NormalizedCommand;
use crate::lines::LensLine;

struct StatusEntry {
    state: &'static str,
    code: String,
    path: String,
    tone: BadgeTone,
    staged: bool,
    unstaged: bool,
    untracked: bool,
    conflict: bool,
}

fn parse_porcelain_code(code: &str) -> (&'static str, BadgeTone, bool, bool, bool, bool) {
    let bytes = code.as_bytes();
    let (x, y) = (bytes[0], bytes[1]);
    if code == "??" {
        return ("untracked", BadgeTone::Warning, false, false, true, false);
    }
    if code == "!!" {
        return ("ignored", BadgeTone::Neutral, false, false, false, false);
    }
    if x == b'U' || y == b'U' || code == "AA" || code == "DD" {
        return ("conflict", BadgeTone::Danger, false, false, false, true);
    }
    let staged = x != b' ';
    let unstaged = y != b' ';
    let (state, tone) = match (x, y) {
        (b'A', b' ') => ("staged", BadgeTone::Success),
        (b'A', _) => ("staged+mod", BadgeTone::Accent),
        (b'D', b' ') => ("staged", BadgeTone::Danger),
        (b'D', _) => ("staged+mod", BadgeTone::Danger),
        (b'R' | b'C', b' ') => ("renamed", BadgeTone::Accent),
        (b'R' | b'C', _) => ("staged+mod", BadgeTone::Accent),
        (b'M' | b'T', b' ') => ("staged", BadgeTone::Success),
        (b'M' | b'T', _) => ("staged+mod", BadgeTone::Accent),
        (b' ', b'D') => ("deleted", BadgeTone::Danger),
        _ => ("modified", BadgeTone::Accent),
    };
    (state, tone, staged, unstaged, false, false)
}

pub fn parse(
    _cmd: &NormalizedCommand,
    lines: &[LensLine],
    exit_code: Option<i32>,
) -> Option<Vec<WidgetNode>> {
    if lines.is_empty() {
        if exit_code.unwrap_or(0) != 0 {
            return None;
        }
        return Some(vec![WidgetNode::Badge {
            text: "Working tree clean".into(),
            tone: BadgeTone::Success,
            icon: Some("checkmark.circle".into()),
        }]);
    }

    let mut branch: Option<String> = None;
    let mut short_branch = false;
    let mut entries: Vec<StatusEntry> = Vec::new();
    let mut section_state: Option<(&'static str, BadgeTone)> = None;
    let mut clean = false;

    for line in lines {
        let t = line.text.trim_end();
        let trimmed = t.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(rest) = t.strip_prefix("## ") {
            branch = Some(clean_title(rest));
            short_branch = true;
            continue;
        }
        if let Some(rest) = t.strip_prefix("On branch ") {
            branch = Some(clean_title(rest));
            continue;
        }
        if let Some(rest) = t.strip_prefix("HEAD detached at ") {
            branch = Some(clean_title(&format!("detached@{rest}")));
            continue;
        }
        if t == "nothing to commit, working tree clean" {
            clean = true;
            continue;
        }
        if trimmed.starts_with("Changes to be committed:") {
            section_state = Some(("staged", BadgeTone::Success));
            continue;
        }
        if trimmed.starts_with("Changes not staged for commit:") {
            section_state = Some(("unstaged", BadgeTone::Accent));
            continue;
        }
        if trimmed.starts_with("Unmerged paths:") {
            section_state = Some(("conflict", BadgeTone::Danger));
            continue;
        }
        if trimmed.starts_with("Untracked files:") {
            section_state = Some(("untracked", BadgeTone::Warning));
            continue;
        }
        if trimmed.starts_with("(use \"git ") || trimmed.starts_with("no changes added") {
            continue;
        }

        // Porcelain / --short lines: `XY path`
        if t.len() >= 4 && t.as_bytes()[2] == b' ' {
            let b0 = t.as_bytes()[0];
            let b1 = t.as_bytes()[1];
            let valid_xy = |b: u8| matches!(b, b' ' | b'M' | b'T' | b'A' | b'D' | b'R' | b'C' | b'U' | b'?' | b'!');
            if valid_xy(b0) && valid_xy(b1) && (b0 != b' ' || b1 != b' ') {
                let code = &t[..2];
                let path = t[3..].trim();
                let (state, tone, staged, unstaged, untracked, conflict) =
                    parse_porcelain_code(code);
                entries.push(StatusEntry {
                    state,
                    code: code.trim().to_owned(),
                    path: clean_short(path),
                    tone,
                    staged,
                    unstaged,
                    untracked,
                    conflict,
                });
                continue;
            }
        }

        // Long-format lines inside a section.
        if let Some((default_state, default_tone)) = section_state
            && (t.starts_with('\t') || t.starts_with("  "))
        {
            let (staged, unstaged, untracked, conflict) = match default_state {
                "staged" => (true, false, false, false),
                "unstaged" => (false, true, false, false),
                "untracked" => (false, false, true, false),
                "conflict" => (false, false, false, true),
                _ => (false, false, false, false),
            };
            if let Some((kind, path)) = trimmed.split_once(':') {
                let kind_trim = kind.trim();
                let path_trim = path.trim();
                let tone = match kind_trim {
                    "deleted" => BadgeTone::Danger,
                    "both modified" | "both added" | "both deleted" => BadgeTone::Danger,
                    "new file" => BadgeTone::Success,
                    _ => default_tone,
                };
                entries.push(StatusEntry {
                    state: default_state,
                    code: clean_title(kind_trim),
                    path: clean_short(path_trim),
                    tone,
                    staged,
                    unstaged,
                    untracked,
                    conflict,
                });
            } else {
                entries.push(StatusEntry {
                    state: default_state,
                    code: "?".into(),
                    path: clean_short(trimmed),
                    tone: default_tone,
                    staged,
                    unstaged,
                    untracked,
                    conflict,
                });
            }
        }
    }

    if entries.is_empty() && !clean && !short_branch {
        return None;
    }

    let mut staged = 0usize;
    let mut unstaged = 0usize;
    let mut untracked = 0usize;
    let mut conflicts = 0usize;
    for e in &entries {
        if e.staged {
            staged += 1;
        }
        if e.unstaged {
            unstaged += 1;
        }
        if e.untracked {
            untracked += 1;
        }
        if e.conflict {
            conflicts += 1;
        }
    }

    let mut nodes = Vec::new();
    let mut stats = Vec::new();
    if let Some(b) = branch {
        stats.push(StatItem {
            label: "Branch".into(),
            value: b,
            tone: BadgeTone::Accent,
            icon: Some("git-branch".into()),
            ..Default::default()
        });
    }
    stats.push(StatItem {
        label: "Staged".into(),
        value: staged.to_string(),
        tone: if staged > 0 {
            BadgeTone::Success
        } else {
            BadgeTone::Neutral
        },
        ..Default::default()
    });
    stats.push(StatItem {
        label: "Modified".into(),
        value: unstaged.to_string(),
        tone: if unstaged > 0 {
            BadgeTone::Accent
        } else {
            BadgeTone::Neutral
        },
        ..Default::default()
    });
    stats.push(StatItem {
        label: "Untracked".into(),
        value: untracked.to_string(),
        tone: if untracked > 0 {
            BadgeTone::Warning
        } else {
            BadgeTone::Neutral
        },
        ..Default::default()
    });
    if conflicts > 0 {
        stats.push(StatItem {
            label: "Conflicts".into(),
            value: conflicts.to_string(),
            tone: BadgeTone::Danger,
            ..Default::default()
        });
    }
    nodes.push(WidgetNode::Stats { items: stats });

    if entries.is_empty() {
        nodes.push(WidgetNode::Badge {
            text: "Working tree clean".into(),
            tone: BadgeTone::Success,
            icon: Some("checkmark.circle".into()),
        });
        return Some(nodes);
    }

    let total = entries.len();
    let rows: Vec<TableRow> = entries
        .into_iter()
        .take(WIDGET_MAX_TABLE_ROWS)
        .enumerate()
        .map(|(idx, e)| TableRow {
            id: Some(format!("f{idx}")),
            cells: vec![e.code, e.state.to_owned(), e.path],
            tone: e.tone,
        })
        .collect();

    nodes.push(WidgetNode::Table {
        id: None,
        columns: vec![
            TableColumn {
                id: "status".into(),
                label: "Status".into(),
                align: TableAlign::Left,
                width_weight: Some(1.0),
            },
            TableColumn {
                id: "state".into(),
                label: "State".into(),
                align: TableAlign::Left,
                width_weight: Some(1.2),
            },
            TableColumn {
                id: "path".into(),
                label: "Path".into(),
                align: TableAlign::Left,
                width_weight: Some(4.0),
            },
        ],
        rows,
        empty_text: Some("No changes".into()),
        selectable: false,
        selected_row: None,
    });

    if total > WIDGET_MAX_TABLE_ROWS {
        nodes.push(WidgetNode::Text {
            text: clean_short(&format!(
                "Showing {WIDGET_MAX_TABLE_ROWS} of {total} changed files"
            )),
            tone: BadgeTone::Neutral,
            style: TextStyle::Caption,
            multiline: false,
        });
    }

    Some(nodes)
}
