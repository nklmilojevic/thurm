//! Built-in lens: `git.diff` (also matches `git show`).

use thurm_proto::ext::{BadgeTone, StatItem, TextStyle, WIDGET_MAX_DIFF_BYTES, WidgetNode};

use crate::bounds::{clean_short, clean_text};
use crate::command::NormalizedCommand;
use crate::lines::LensLine;

pub fn parse(
    _cmd: &NormalizedCommand,
    lines: &[LensLine],
    _exit_code: Option<i32>,
) -> Option<Vec<WidgetNode>> {
    if lines.is_empty() {
        return None;
    }

    let mut files = 0usize;
    let mut additions = 0usize;
    let mut deletions = 0usize;
    let mut first_path: Option<String> = None;
    let mut saw_diff_marker = false;
    let mut raw_diff = String::new();
    let mut truncated = false;

    for line in lines {
        let t = line.text.as_str();
        if let Some(rest) = t.strip_prefix("diff --git ") {
            saw_diff_marker = true;
            files += 1;
            if first_path.is_none()
                && let Some((_, b)) = rest.split_once(" b/")
            {
                first_path = Some(clean_short(b));
            }
        } else if t.starts_with("@@ ") {
            saw_diff_marker = true;
        } else if t.starts_with('+') && !t.starts_with("+++ ") {
            additions += 1;
        } else if t.starts_with('-') && !t.starts_with("--- ") {
            deletions += 1;
        }

        if !truncated {
            let needed = t.len() + usize::from(!raw_diff.is_empty());
            if raw_diff.len() + needed <= WIDGET_MAX_DIFF_BYTES {
                if !raw_diff.is_empty() {
                    raw_diff.push('\n');
                }
                raw_diff.push_str(t);
            } else {
                truncated = true;
            }
        }
    }

    if !saw_diff_marker {
        return None;
    }

    let sanitized = clean_text(&raw_diff, WIDGET_MAX_DIFF_BYTES, true);
    let mut nodes = vec![
        WidgetNode::Stats {
            items: vec![
                StatItem {
                    label: "Files".into(),
                    value: files.max(1).to_string(),
                    tone: BadgeTone::Accent,
                    ..Default::default()
                },
                StatItem {
                    label: "Added".into(),
                    value: format!("+{additions}"),
                    tone: BadgeTone::Success,
                    ..Default::default()
                },
                StatItem {
                    label: "Removed".into(),
                    value: format!("-{deletions}"),
                    tone: BadgeTone::Danger,
                    ..Default::default()
                },
            ],
        },
        WidgetNode::Diff {
            text: sanitized,
            path: first_path,
        },
    ];

    if truncated {
        nodes.push(WidgetNode::Text {
            text: "Diff truncated to fit lens display limit".into(),
            tone: BadgeTone::Neutral,
            style: TextStyle::Caption,
            multiline: false,
        });
    }

    Some(nodes)
}
