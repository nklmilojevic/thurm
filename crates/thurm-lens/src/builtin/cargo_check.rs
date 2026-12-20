//! Built-in lens: `cargo.check` (handles `cargo check`, `cargo clippy`, `cargo build`).

use thurm_proto::ext::{
    BadgeTone, ListItem, StatItem, TextStyle, WIDGET_MAX_LIST_ITEMS, WidgetNode,
};

use crate::bounds::clean_short;
use crate::command::NormalizedCommand;
use crate::lines::LensLine;

struct Diagnostic {
    severity: &'static str,
    tone: BadgeTone,
    message: String,
    location: Option<String>,
}

fn is_generated_warning_footer(trimmed: &str) -> bool {
    // Matches Cargo's aggregate footer:
    //   `foo` (lib) generated 2 warnings
    //   `foo` (lib test) generated 1 warning (run `cargo fix ...` to apply 1 suggestion)
    let Some(rest) = trimmed.strip_prefix('`') else {
        return false;
    };
    let Some((_, after_crate)) = rest.split_once('`') else {
        return false;
    };
    let after_target = after_crate.trim_start();
    let after_paren = if let Some(p) = after_target.strip_prefix('(') {
        let Some((_, tail)) = p.split_once(')') else {
            return false;
        };
        tail.trim_start()
    } else {
        after_target
    };
    let Some(after_gen) = after_paren.strip_prefix("generated ") else {
        return false;
    };
    let mut parts = after_gen.split_whitespace();
    let Some(count) = parts.next() else {
        return false;
    };
    if count.is_empty() || !count.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    matches!(parts.next(), Some("warning" | "warnings"))
        && match parts.next() {
            None => true,
            Some(next) => next.starts_with('('),
        }
}

pub fn parse(
    _cmd: &NormalizedCommand,
    lines: &[LensLine],
    exit_code: Option<i32>,
) -> Option<Vec<WidgetNode>> {
    if lines.is_empty() {
        return None;
    }

    let mut diags: Vec<Diagnostic> = Vec::new();
    let mut errors = 0usize;
    let mut warnings = 0usize;
    let mut saw_cargo = false;

    for line in lines {
        let t = line.text.trim();
        if t.starts_with("Finished `")
            || t.starts_with("Checking ")
            || t.starts_with("Compiling ")
            || t.starts_with("could not compile `")
        {
            saw_cargo = true;
            continue;
        }
        if let Some(msg) = t.strip_prefix("error:") {
            if msg.trim().starts_with("could not compile") {
                saw_cargo = true;
                continue;
            }
            errors += 1;
            diags.push(Diagnostic {
                severity: "error",
                tone: BadgeTone::Danger,
                message: clean_short(msg.trim()),
                location: None,
            });
            continue;
        }
        if let Some(rest) = t.strip_prefix("error[")
            && let Some((code, msg)) = rest.split_once("]:")
        {
            errors += 1;
            diags.push(Diagnostic {
                severity: "error",
                tone: BadgeTone::Danger,
                message: clean_short(&format!("[{code}] {}", msg.trim())),
                location: None,
            });
            continue;
        }
        if let Some(msg) = t.strip_prefix("warning:") {
            let trimmed = msg.trim();
            if is_generated_warning_footer(trimmed) {
                saw_cargo = true;
                continue;
            }
            warnings += 1;
            diags.push(Diagnostic {
                severity: "warning",
                tone: BadgeTone::Warning,
                message: clean_short(trimmed),
                location: None,
            });
            continue;
        }
        if let Some(loc) = t.strip_prefix("--> ")
            && let Some(last) = diags.last_mut()
            && last.location.is_none()
        {
            last.location = Some(clean_short(loc.trim()));
        }
    }

    if !saw_cargo && diags.is_empty() {
        return None;
    }

    let ok = errors == 0 && exit_code.unwrap_or(0) == 0;
    let mut nodes = vec![WidgetNode::Stats {
        items: vec![
            StatItem {
                label: "Status".into(),
                value: if ok { "OK" } else { "ERROR" }.into(),
                tone: if ok {
                    BadgeTone::Success
                } else {
                    BadgeTone::Danger
                },
                ..Default::default()
            },
            StatItem {
                label: "Errors".into(),
                value: errors.to_string(),
                tone: if errors > 0 {
                    BadgeTone::Danger
                } else {
                    BadgeTone::Neutral
                },
                ..Default::default()
            },
            StatItem {
                label: "Warnings".into(),
                value: warnings.to_string(),
                tone: if warnings > 0 {
                    BadgeTone::Warning
                } else {
                    BadgeTone::Neutral
                },
                ..Default::default()
            },
        ],
    }];

    if !diags.is_empty() {
        let total = diags.len();
        let items: Vec<ListItem> = diags
            .into_iter()
            .take(WIDGET_MAX_LIST_ITEMS)
            .enumerate()
            .map(|(i, d)| ListItem {
                id: Some(format!("d{i}")),
                title: d.message,
                subtitle: d.location,
                badge: Some(d.severity.to_owned()),
                icon: Some(if d.severity == "error" {
                    "xmark.circle".into()
                } else {
                    "exclamationmark.triangle".into()
                }),
                tone: d.tone,
            })
            .collect();
        nodes.push(WidgetNode::List {
            title: Some("Diagnostics".into()),
            items,
            empty_text: None,
        });
        if total > WIDGET_MAX_LIST_ITEMS {
            nodes.push(WidgetNode::Text {
                text: clean_short(&format!(
                    "Showing {WIDGET_MAX_LIST_ITEMS} of {total} diagnostics"
                )),
                tone: BadgeTone::Neutral,
                style: TextStyle::Caption,
                multiline: false,
            });
        }
    }

    Some(nodes)
}
