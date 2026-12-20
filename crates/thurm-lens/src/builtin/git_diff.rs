//! Built-in lens: `git.diff` (also matches `git show`).

use thurm_proto::ext::{BadgeTone, StatItem, TextStyle, WIDGET_MAX_DIFF_BYTES, WidgetNode};

use crate::bounds::{clean_short, clean_text};
use crate::command::NormalizedCommand;
use crate::lines::LensLine;

fn parse_hunk_header(line: &str) -> Option<(usize, usize)> {
    let rest = line.strip_prefix("@@ -")?;
    let (range, _after) = rest.split_once(" @@")?;
    let (old_s, new_s) = range.split_once(" +")?;
    let parse_count = |s: &str| -> Option<usize> {
        match s.split_once(',') {
            Some((_start, count)) => count.parse::<usize>().ok(),
            None => Some(1),
        }
    };
    Some((parse_count(old_s)?, parse_count(new_s)?))
}

fn has_custom_output_indicator(args: &[String]) -> bool {
    const INDICATORS: [&str; 3] = [
        "--output-indicator-new",
        "--output-indicator-old",
        "--output-indicator-context",
    ];
    for arg in args {
        if arg == "--" {
            break;
        }
        let opt = arg.split_once('=').map_or(arg.as_str(), |(name, _)| name);
        if opt.starts_with("--output-indicator-")
            && INDICATORS.iter().any(|full| full.starts_with(opt))
        {
            return true;
        }
    }
    false
}

pub fn parse(
    cmd: &NormalizedCommand,
    lines: &[LensLine],
    _exit_code: Option<i32>,
) -> Option<Vec<WidgetNode>> {
    if lines.is_empty() || has_custom_output_indicator(&cmd.args) {
        return None;
    }

    let mut files = 0usize;
    let mut additions = 0usize;
    let mut deletions = 0usize;
    let mut first_path: Option<String> = None;
    let mut saw_diff_marker = false;
    let mut in_hunk = false;
    let mut old_rem = 0usize;
    let mut new_rem = 0usize;
    let mut raw_diff = String::new();
    let mut truncated = false;

    for line in lines {
        let t = line.text.as_str();
        if !in_hunk {
            if let Some(rest) = t.strip_prefix("diff --git ") {
                saw_diff_marker = true;
                files += 1;
                if first_path.is_none()
                    && let Some((_, b)) = rest.split_once(" b/")
                {
                    first_path = Some(clean_short(b));
                }
            } else if let Some((o, n)) = parse_hunk_header(t) {
                saw_diff_marker = true;
                old_rem = o;
                new_rem = n;
                in_hunk = o > 0 || n > 0;
            }
        } else if t.starts_with('+') {
            additions += 1;
            new_rem = new_rem.saturating_sub(1);
            if old_rem == 0 && new_rem == 0 {
                in_hunk = false;
            }
        } else if t.starts_with('-') {
            deletions += 1;
            old_rem = old_rem.saturating_sub(1);
            if old_rem == 0 && new_rem == 0 {
                in_hunk = false;
            }
        } else if t.starts_with(' ') || t.is_empty() {
            old_rem = old_rem.saturating_sub(1);
            new_rem = new_rem.saturating_sub(1);
            if old_rem == 0 && new_rem == 0 {
                in_hunk = false;
            }
        } else if t.starts_with('\\') {
            // `\ No newline at end of file` keeps hunk state.
        } else if let Some((o, n)) = parse_hunk_header(t) {
            saw_diff_marker = true;
            old_rem = o;
            new_rem = n;
            in_hunk = o > 0 || n > 0;
        } else if let Some(rest) = t.strip_prefix("diff --git ") {
            saw_diff_marker = true;
            files += 1;
            in_hunk = false;
            old_rem = 0;
            new_rem = 0;
            if first_path.is_none()
                && let Some((_, b)) = rest.split_once(" b/")
            {
                first_path = Some(clean_short(b));
            }
        } else {
            in_hunk = false;
            old_rem = 0;
            new_rem = 0;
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
