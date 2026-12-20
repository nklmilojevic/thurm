//! Built-in lens: `cargo.test` (handles `cargo test` and `cargo nextest`).

use thurm_proto::ext::{
    BadgeTone, ListItem, StatItem, TextStyle, WIDGET_MAX_CODE_BYTES, WIDGET_MAX_LIST_ITEMS,
    WidgetNode,
};

use crate::bounds::{clean_short, clean_text};
use crate::command::NormalizedCommand;
use crate::lines::LensLine;

fn parse_count_before(line: &str, keyword: &str) -> Option<usize> {
    let idx = line.find(keyword)?;
    let prefix = line[..idx].trim_end();
    prefix.rsplit(|c: char| !c.is_ascii_digit()).next()?.parse().ok()
}

pub fn parse(
    _cmd: &NormalizedCommand,
    lines: &[LensLine],
    exit_code: Option<i32>,
) -> Option<Vec<WidgetNode>> {
    if lines.is_empty() {
        return None;
    }

    let mut passed = 0usize;
    let mut failed = 0usize;
    let mut ignored = 0usize;
    let mut saw_summary = false;
    let mut failures: Vec<String> = Vec::new();
    let mut in_failures_list = false;
    let mut failure_output = String::new();
    let mut in_failure_output = false;

    for line in lines {
        let t = line.text.trim();
        // Standard `cargo test` summary:
        // `test result: ok. 12 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out`
        if let Some(rest) = t.strip_prefix("test result:") {
            saw_summary = true;
            in_failures_list = false;
            in_failure_output = false;
            passed += parse_count_before(rest, " passed").unwrap_or(0);
            failed += parse_count_before(rest, " failed").unwrap_or(0);
            ignored += parse_count_before(rest, " ignored").unwrap_or(0);
            continue;
        }
        // `cargo nextest` summary:
        // `Summary [   0.42s] 15 tests run: 14 passed, 1 failed, 2 skipped`
        if t.starts_with("Summary [") && t.contains("tests run:") {
            saw_summary = true;
            passed += parse_count_before(t, " passed").unwrap_or(0);
            failed += parse_count_before(t, " failed").unwrap_or(0);
            ignored += parse_count_before(t, " skipped").unwrap_or(0);
            continue;
        }
        // Individual `cargo test` failure line: `test foo::bar ... FAILED`
        if t.starts_with("test ") && t.ends_with("... FAILED") {
            let name = t
                .strip_prefix("test ")
                .and_then(|s| s.strip_suffix("... FAILED"))
                .map(str::trim)
                .unwrap_or("");
            if !name.is_empty() && !failures.iter().any(|f| f == name) {
                failures.push(name.to_owned());
            }
            continue;
        }
        // Individual `cargo nextest` failure line: `FAIL [ 0.01s] pkg::bin test_name`
        if t.starts_with("FAIL [") {
            if let Some((_, rest)) = t.split_once(']') {
                let name = rest.trim();
                if !name.is_empty() && !failures.iter().any(|f| f == name) {
                    failures.push(name.to_owned());
                }
            }
            continue;
        }
        if t == "failures:" {
            if !in_failure_output {
                in_failure_output = true;
                in_failures_list = false;
            }
            continue;
        }
        if in_failure_output && line.text.starts_with("    ") && !t.is_empty() && !t.contains(' ') {
            in_failures_list = true;
            if !failures.iter().any(|f| f == t) {
                failures.push(t.to_owned());
            }
            continue;
        }
        if in_failure_output && !in_failures_list && !t.is_empty() {
            let needed = line.text.len() + usize::from(!failure_output.is_empty());
            if failure_output.len() + needed <= WIDGET_MAX_CODE_BYTES {
                if !failure_output.is_empty() {
                    failure_output.push('\n');
                }
                failure_output.push_str(&line.text);
            }
        }
    }

    if !saw_summary && failures.is_empty() {
        return None;
    }

    let ok = failed == 0 && failures.is_empty() && exit_code.unwrap_or(0) == 0;
    let mut nodes = vec![WidgetNode::Stats {
        items: vec![
            StatItem {
                label: "Status".into(),
                value: if ok { "PASS" } else { "FAIL" }.into(),
                tone: if ok {
                    BadgeTone::Success
                } else {
                    BadgeTone::Danger
                },
                ..Default::default()
            },
            StatItem {
                label: "Passed".into(),
                value: passed.to_string(),
                tone: if passed > 0 {
                    BadgeTone::Success
                } else {
                    BadgeTone::Neutral
                },
                ..Default::default()
            },
            StatItem {
                label: "Failed".into(),
                value: failed.max(failures.len()).to_string(),
                tone: if failed > 0 || !failures.is_empty() {
                    BadgeTone::Danger
                } else {
                    BadgeTone::Neutral
                },
                ..Default::default()
            },
            StatItem {
                label: "Ignored".into(),
                value: ignored.to_string(),
                tone: if ignored > 0 {
                    BadgeTone::Warning
                } else {
                    BadgeTone::Neutral
                },
                ..Default::default()
            },
        ],
    }];

    if !failures.is_empty() {
        let total = failures.len();
        let items: Vec<ListItem> = failures
            .into_iter()
            .take(WIDGET_MAX_LIST_ITEMS)
            .enumerate()
            .map(|(i, name)| ListItem {
                id: Some(format!("fail_{i}")),
                title: clean_short(&name),
                subtitle: None,
                badge: Some("FAILED".into()),
                icon: Some("xmark.circle".into()),
                tone: BadgeTone::Danger,
            })
            .collect();
        nodes.push(WidgetNode::List {
            title: Some("Failed Tests".into()),
            items,
            empty_text: None,
        });
        if total > WIDGET_MAX_LIST_ITEMS {
            nodes.push(WidgetNode::Text {
                text: clean_short(&format!(
                    "Showing {WIDGET_MAX_LIST_ITEMS} of {total} failed tests"
                )),
                tone: BadgeTone::Neutral,
                style: TextStyle::Caption,
                multiline: false,
            });
        }
    }

    if !failure_output.trim().is_empty() {
        nodes.push(WidgetNode::Code {
            text: clean_text(&failure_output, WIDGET_MAX_CODE_BYTES, true),
            lang: Some("text".into()),
            start_line: None,
        });
    }

    Some(nodes)
}
