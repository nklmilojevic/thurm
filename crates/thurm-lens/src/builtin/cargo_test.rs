//! Built-in lens: `cargo.test` (handles `cargo test` and `cargo nextest`).

use std::collections::HashSet;

use thurm_proto::ext::{
    BadgeTone, ListItem, StatItem, TextStyle, WIDGET_MAX_CODE_BYTES, WIDGET_MAX_LIST_ITEMS,
    WidgetNode,
};

use crate::bounds::{clean_short, clean_text, truncate_utf8};
use crate::command::NormalizedCommand;
use crate::lines::LensLine;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LibtestSection {
    None,
    Output,
    Names,
}

fn parse_libtest_field(field: &str, suffix: &str) -> Option<usize> {
    field.trim().strip_suffix(suffix)?.parse::<usize>().ok()
}

/// Parses an unindented libtest summary line such as:
/// `test result: ok. 12 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out; finished in 0.01s`
/// Returns `(passed, failed, ignored)` and rejects indented or prose lines.
fn parse_libtest_summary(line: &str) -> Option<(usize, usize, usize)> {
    let after_prefix = line.trim_end().strip_prefix("test result: ")?;
    let rest = after_prefix
        .strip_prefix("ok. ")
        .or_else(|| after_prefix.strip_prefix("FAILED. "))?;
    let mut fields = rest.split(';');
    let passed = parse_libtest_field(fields.next()?, " passed")?;
    let failed = parse_libtest_field(fields.next()?, " failed")?;
    let ignored = parse_libtest_field(fields.next()?, " ignored")?;
    for extra in fields {
        let f = extra.trim();
        let valid = parse_libtest_field(f, " measured").is_some()
            || parse_libtest_field(f, " filtered out").is_some()
            || f.strip_prefix("finished in ").is_some_and(|dur| {
                let Some(num) = dur.strip_suffix('s') else {
                    return false;
                };
                !num.is_empty() && num.bytes().all(|b| b.is_ascii_digit() || b == b'.')
            });
        if !valid {
            return None;
        }
    }
    Some((passed, failed, ignored))
}

/// Removes top-level parenthetical breakdowns from nextest summary stats, e.g.
/// `2 failed (1 leaky), 1 exec failed, 1 timed out` -> `2 failed , 1 exec failed, 1 timed out`.
fn strip_parens(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut depth = 0usize;
    for ch in s.chars() {
        match ch {
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            _ if depth == 0 => out.push(ch),
            _ => {}
        }
    }
    out
}

/// Parses a single nextest summary field like `"2 passed"`, `"1 exec failed"`, `"1 timed out"`,
/// `"0 skipped"`. Returns `(count, label)`.
fn parse_nextest_field(field: &str) -> Option<(usize, &str)> {
    let trimmed = field.trim();
    let num_len = trimmed.bytes().take_while(|b| b.is_ascii_digit()).count();
    if num_len == 0 {
        return None;
    }
    let count = trimmed[..num_len].parse::<usize>().ok()?;
    let label = trimmed[num_len..].trim();
    if label.is_empty() {
        return None;
    }
    Some((count, label))
}

/// Strips an optional nextest `--show-progress=counter` prefix `(  9/100) ` right after `]`.
fn strip_nextest_counter(raw: &str) -> &str {
    let s = raw.trim_start();
    let Some(rest) = s.strip_prefix('(') else {
        return s.trim();
    };
    let Some((inside, after)) = rest.split_once(')') else {
        return s.trim();
    };
    let Some((cur, total)) = inside.split_once('/') else {
        return s.trim();
    };
    let is_num = |p: &str| {
        let t = p.trim();
        !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit())
    };
    if is_num(cur) && is_num(total) {
        after.trim()
    } else {
        s.trim()
    }
}

fn push_unique(name: &str, seen: &mut HashSet<String>, out: &mut Vec<String>) {
    if name.is_empty() {
        return;
    }
    if seen.insert(name.to_owned()) {
        out.push(name.to_owned());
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

    let mut passed = 0usize;
    let mut failed = 0usize;
    let mut ignored = 0usize;
    let mut skipped = 0usize;
    let mut saw_libtest_summary = false;
    let mut saw_nextest_summary = false;
    let mut failures: Vec<String> = Vec::new();
    let mut seen_failures: HashSet<String> = HashSet::new();
    let mut section = LibtestSection::None;
    let mut failure_output = String::new();
    let mut failure_output_truncated = false;

    // Identify the real libtest failed-names `failures:` header(s) structurally from each
    // `test result:` summary line, so a literal `failures:` inside captured stdout stays in
    // `failure_output` instead of switching prematurely to `Names`.
    let mut name_header_indices: HashSet<usize> = HashSet::new();
    for (i, line) in lines.iter().enumerate() {
        if parse_libtest_summary(&line.text).is_none() {
            continue;
        }
        let mut j = i;
        while j > 0 && lines[j - 1].text.trim().is_empty() {
            j -= 1;
        }
        let names_end = j;
        while j > 0 && lines[j - 1].text.starts_with("    ") && !lines[j - 1].text.trim().is_empty() {
            j -= 1;
        }
        if j < names_end && j > 0 && lines[j - 1].text.trim() == "failures:" {
            name_header_indices.insert(j - 1);
        }
    }

    for (idx, line) in lines.iter().enumerate() {
        let t = line.text.trim();
        // Standard `cargo test` summary:
        // `test result: ok. 12 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out`
        if let Some((p, f, ig)) = parse_libtest_summary(&line.text) {
            saw_libtest_summary = true;
            section = LibtestSection::None;
            passed = passed.checked_add(p)?;
            failed = failed.checked_add(f)?;
            ignored = ignored.checked_add(ig)?;
            continue;
        }
        // `cargo nextest` summary:
        // `Summary [   0.42s] 15 tests run: 14 passed, 1 failed, 2 skipped`
        // `Summary [   0.10s] 1 test run: 1 passed, 0 skipped`
        if t.starts_with("Summary [")
            && let Some(stats_raw) = t
                .split_once("tests run:")
                .or_else(|| t.split_once("test run:"))
                .map(|(_, after)| after)
        {
            saw_nextest_summary = true;
            let cleaned = strip_parens(stats_raw);
            for field in cleaned.split(',') {
                let Some((n, label)) = parse_nextest_field(field) else {
                    continue;
                };
                match label {
                    "passed" => passed = passed.checked_add(n)?,
                    "failed" | "exec failed" | "timed out" => {
                        failed = failed.checked_add(n)?;
                    }
                    "skipped" => skipped = skipped.checked_add(n)?,
                    _ => {}
                }
            }
            continue;
        }
        // Individual `cargo test` failure line: `test foo::bar ... FAILED`
        if t.starts_with("test ") && t.ends_with("... FAILED") {
            let name = t
                .strip_prefix("test ")
                .and_then(|s| s.strip_suffix("... FAILED"))
                .map(str::trim)
                .unwrap_or("");
            push_unique(name, &mut seen_failures, &mut failures);
            continue;
        }
        // Individual `cargo nextest` failure line:
        // `FAIL [ 0.01s] pkg::bin test_name` or `FAIL [ 0.01s] (  9/100) pkg::bin test_name`
        if t.starts_with("FAIL [") {
            if let Some((_, rest)) = t.split_once(']') {
                let name = strip_nextest_counter(rest);
                push_unique(name, &mut seen_failures, &mut failures);
            }
            continue;
        }
        if t == "failures:" {
            if name_header_indices.contains(&idx) {
                section = LibtestSection::Names;
                continue;
            }
            if section == LibtestSection::None {
                section = LibtestSection::Output;
                continue;
            }
        }
        match section {
            LibtestSection::Names => {
                if line.text.starts_with("    ") && !t.is_empty() {
                    push_unique(t, &mut seen_failures, &mut failures);
                }
            }
            LibtestSection::Output => {
                if !t.is_empty() && !failure_output_truncated {
                    let sep = usize::from(!failure_output.is_empty());
                    let remaining = WIDGET_MAX_CODE_BYTES.saturating_sub(failure_output.len() + sep);
                    if line.text.len() <= remaining {
                        if sep == 1 {
                            failure_output.push('\n');
                        }
                        failure_output.push_str(&line.text);
                    } else {
                        if remaining > 0 && failure_output.len() + sep < WIDGET_MAX_CODE_BYTES {
                            let prefix = truncate_utf8(&line.text, remaining);
                            if !prefix.is_empty() {
                                if sep == 1 {
                                    failure_output.push('\n');
                                }
                                failure_output.push_str(prefix);
                            }
                        }
                        failure_output_truncated = true;
                    }
                }
            }
            LibtestSection::None => {}
        }
    }

    if !saw_libtest_summary && !saw_nextest_summary && failures.is_empty() {
        return None;
    }

    let ok = failed == 0 && failures.is_empty() && exit_code.unwrap_or(0) == 0;
    let mut stat_items = vec![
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
    ];
    if saw_libtest_summary || ignored > 0 || !saw_nextest_summary {
        stat_items.push(StatItem {
            label: "Ignored".into(),
            value: ignored.to_string(),
            tone: if ignored > 0 {
                BadgeTone::Warning
            } else {
                BadgeTone::Neutral
            },
            ..Default::default()
        });
    }
    if saw_nextest_summary || skipped > 0 {
        stat_items.push(StatItem {
            label: "Skipped".into(),
            value: skipped.to_string(),
            tone: if skipped > 0 {
                BadgeTone::Warning
            } else {
                BadgeTone::Neutral
            },
            ..Default::default()
        });
    }
    let mut nodes = vec![WidgetNode::Stats { items: stat_items }];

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
        if failure_output_truncated {
            nodes.push(WidgetNode::Text {
                text: "Failure output truncated to fit display limit".into(),
                tone: BadgeTone::Neutral,
                style: TextStyle::Caption,
                multiline: false,
            });
        }
    }

    Some(nodes)
}
