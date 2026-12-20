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

enum HeadingMode<'a> {
    /// Output format is incompatible with the `(File, Line, Match)` lens (`--vimgrep`, `--column`,
    /// effective `-I` / `--no-filename`, or `--no-heading` when filenames are not guaranteed).
    Unsupported,
    /// Explicit `--no-heading` with filenames guaranteed (explicit `-H`, or 2+ explicit paths
    /// with no unknown flag or stdin ambiguity; skip heading probe entirely).
    Flat,
    /// Explicit `--no-heading` with a single explicit path and no `-H`. Skip the heading probe,
    /// and accept flat output only when every parsed match row's file path is rooted under this
    /// path (so directory searches keep the Native view while single-file output stays Raw).
    FlatSinglePath(&'a str),
    /// Headings with filenames are NOT known to be emitted (no `--heading`).
    Disabled,
    /// Filenames are guaranteed to be emitted (explicit `-H`, or 0 / 2+ explicit paths with no
    /// unknown flag ambiguity).
    Always,
    /// A single explicit input path was given without `-H`; ripgrep emits headings only when that
    /// path is a directory, in which case heading lines are rooted under `<dir>/`. When leading
    /// context is possible, a path-prefixed line like `9-notes.txt/example` cannot be told apart
    /// from context line 9 solely by its prefix.
    SinglePath {
        path: &'a str,
        has_leading_context: bool,
    },
    /// `--heading` was explicit without `-H`, and an unrecognized flag or input-list flag made the
    /// path count ambiguous. Do not force digit-dash lines as headings.
    Ambiguous,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PendingValue {
    None,
    Other,
    ContextCount,
}

fn is_nonzero_or_unparsed_context_count(value: &str) -> bool {
    !matches!(value.parse::<usize>(), Ok(0))
}

fn is_under_single_path(candidate: &str, single_path: &str) -> bool {
    if single_path.is_empty() {
        return false;
    }
    if single_path == "." {
        return candidate.contains('/');
    }
    let trimmed = single_path.trim_end_matches('/');
    let prefix = if trimmed.is_empty() { "/" } else { trimmed };
    if prefix == "/" {
        candidate.starts_with('/') && candidate.len() > 1
    } else {
        candidate
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.starts_with('/') && rest.len() > 1)
    }
}

fn is_known_rg_bool_long_flag(flag: &str) -> bool {
    matches!(
        flag,
        "--auto-hybrid-regex"
            | "--binary"
            | "--block-buffered"
            | "--byte-offset"
            | "--case-sensitive"
            | "--column"
            | "--count"
            | "--count-matches"
            | "--crlf"
            | "--debug"
            | "--files"
            | "--files-with-matches"
            | "--files-without-match"
            | "--fixed-strings"
            | "--follow"
            | "--glob-case-insensitive"
            | "--help"
            | "--hidden"
            | "--ignore"
            | "--ignore-case"
            | "--ignore-dot"
            | "--ignore-exclude"
            | "--ignore-file-case-insensitive"
            | "--ignore-files"
            | "--ignore-global"
            | "--ignore-messages"
            | "--ignore-parent"
            | "--ignore-vcs"
            | "--include-zero"
            | "--invert-match"
            | "--json"
            | "--line-buffered"
            | "--line-number"
            | "--line-regexp"
            | "--max-columns-preview"
            | "--messages"
            | "--mmap"
            | "--multiline"
            | "--multiline-dotall"
            | "--no-auto-hybrid-regex"
            | "--no-binary"
            | "--no-block-buffered"
            | "--no-byte-offset"
            | "--no-column"
            | "--no-config"
            | "--no-context-separator"
            | "--no-crlf"
            | "--no-encoding"
            | "--no-fixed-strings"
            | "--no-follow"
            | "--no-glob-case-insensitive"
            | "--no-hidden"
            | "--no-ignore"
            | "--no-ignore-dot"
            | "--no-ignore-exclude"
            | "--no-ignore-file-case-insensitive"
            | "--no-ignore-files"
            | "--no-ignore-global"
            | "--no-ignore-messages"
            | "--no-ignore-parent"
            | "--no-ignore-vcs"
            | "--no-include-zero"
            | "--no-invert-match"
            | "--no-json"
            | "--no-line-buffered"
            | "--no-line-number"
            | "--no-max-columns-preview"
            | "--no-messages"
            | "--no-mmap"
            | "--no-multiline"
            | "--no-multiline-dotall"
            | "--no-one-file-system"
            | "--no-pcre2"
            | "--no-pcre2-unicode"
            | "--no-pre"
            | "--no-require-git"
            | "--no-search-zip"
            | "--no-sort-files"
            | "--no-stats"
            | "--no-text"
            | "--no-trim"
            | "--no-unicode"
            | "--null"
            | "--null-data"
            | "--one-file-system"
            | "--only-matching"
            | "--passthrough"
            | "--passthru"
            | "--pcre2"
            | "--pcre2-unicode"
            | "--pcre2-version"
            | "--pretty"
            | "--print0"
            | "--quiet"
            | "--require-git"
            | "--search-zip"
            | "--smart-case"
            | "--sort-files"
            | "--stats"
            | "--stop-on-nonmatch"
            | "--text"
            | "--trace"
            | "--trim"
            | "--type-list"
            | "--unicode"
            | "--unrestricted"
            | "--version"
            | "--vimgrep"
            | "--word-regexp"
    )
}

/// Inspects `rg` arguments to determine whether heading lines with filenames are emitted.
fn inspect_rg_heading(cmd: &NormalizedCommand) -> HeadingMode<'_> {
    if cmd.program != "rg" {
        return HeadingMode::Disabled;
    }
    let mut heading: Option<bool> = None;
    let mut vimgrep = false;
    let mut column: Option<bool> = None;
    let mut with_filename: Option<bool> = None;
    let mut has_explicit_pattern = false;
    let mut has_leading_context = false;
    let mut has_stdin_path = false;
    let mut ambiguous_args = false;
    let mut positionals = 0usize;
    let mut first_pos: Option<&str> = None;
    let mut second_pos: Option<&str> = None;
    let mut pending_value = PendingValue::None;
    let mut after_dashdash = false;
    for arg in &cmd.args {
        match pending_value {
            PendingValue::ContextCount => {
                has_leading_context |= is_nonzero_or_unparsed_context_count(arg);
                pending_value = PendingValue::None;
                continue;
            }
            PendingValue::Other => {
                pending_value = PendingValue::None;
                continue;
            }
            PendingValue::None => {}
        }
        if after_dashdash {
            if (has_explicit_pattern || positionals > 0) && arg == "-" {
                has_stdin_path = true;
            }
            match positionals {
                0 => first_pos = Some(arg.as_str()),
                1 => second_pos = Some(arg.as_str()),
                _ => {}
            }
            positionals += 1;
            continue;
        }
        if arg == "--" {
            after_dashdash = true;
            continue;
        }
        match arg.as_str() {
            "--heading" => heading = Some(true),
            "--no-heading" => heading = Some(false),
            "--vimgrep" => vimgrep = true,
            "--column" => column = Some(true),
            "--no-column" => column = Some(false),
            "-H" | "--with-filename" => with_filename = Some(true),
            "-I" | "--no-filename" => with_filename = Some(false),
            "--passthru" | "--passthrough" => has_leading_context = true,
            "-B" | "-C" | "--before-context" | "--context" => {
                pending_value = PendingValue::ContextCount;
            }
            s if s.starts_with("--before-context=") => {
                has_leading_context |=
                    is_nonzero_or_unparsed_context_count(&s["--before-context=".len()..]);
            }
            s if s.starts_with("--context=") => {
                has_leading_context |= is_nonzero_or_unparsed_context_count(&s["--context=".len()..]);
            }
            "--in" | "--in0" => {
                ambiguous_args = true;
                pending_value = PendingValue::Other;
            }
            s if s.starts_with("--in=") || s.starts_with("--in0=") => {
                ambiguous_args = true;
            }
            "-e" | "-f" | "--regexp" | "--file" => {
                has_explicit_pattern = true;
                pending_value = PendingValue::Other;
            }
            s if s.starts_with("--regexp=") || s.starts_with("--file=") => {
                has_explicit_pattern = true;
            }
            "-g" | "-G" | "-t" | "-T" | "-m" | "-A" | "-M" | "-j" | "-r" | "-d" | "-E"
            | "--glob" | "--glob-not" | "--iglob" | "--ignore-file" | "--type" | "--type-not"
            | "--type-add" | "--type-clear" | "--max-count" | "--max-bytes" | "--after-context"
            | "--max-columns" | "--threads" | "--replace" | "--color" | "--colors"
            | "--encoding" | "--max-depth" | "--maxdepth" | "--max-filesize" | "--sort"
            | "--sortr" | "--context-separator" | "--field-context-separator"
            | "--field-match-separator" | "--path-separator" | "--pre" | "--pre-glob"
            | "--engine" | "--dfa-size-limit" | "--regex-size-limit" | "--hostname-bin"
            | "--hyperlink-format" | "--generate" => pending_value = PendingValue::Other,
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
                                pending_value = PendingValue::Other;
                            }
                            break;
                        }
                        'B' | 'C' => {
                            if has_inline_rest {
                                let rest = &tail[idx + ch.len_utf8()..];
                                has_leading_context |= is_nonzero_or_unparsed_context_count(rest);
                            } else {
                                pending_value = PendingValue::ContextCount;
                            }
                            break;
                        }
                        'g' | 'G' | 't' | 'T' | 'm' | 'A' | 'M' | 'j' | 'r' | 'd' | 'E' => {
                            if !has_inline_rest {
                                pending_value = PendingValue::Other;
                            }
                            break;
                        }
                        '0' | 'a' | 'b' | 'c' | 'F' | 'h' | 'i' | 'L' | 'l' | 'n' | 'N'
                        | 'o' | 'p' | 'P' | 'q' | 's' | 'S' | 'u' | 'U' | 'v' | 'V' | 'w'
                        | 'x' | 'z' | '.' => {}
                        _ => {
                            ambiguous_args = true;
                            break;
                        }
                    }
                }
            }
            s if s.starts_with("--") => {
                if !s.contains('=') && !is_known_rg_bool_long_flag(s) {
                    ambiguous_args = true;
                }
            }
            _ => {
                if (has_explicit_pattern || positionals > 0) && arg == "-" {
                    has_stdin_path = true;
                }
                match positionals {
                    0 => first_pos = Some(arg.as_str()),
                    1 => second_pos = Some(arg.as_str()),
                    _ => {}
                }
                positionals += 1;
            }
        }
    }
    if vimgrep || column == Some(true) || with_filename == Some(false) {
        return HeadingMode::Unsupported;
    }
    let path_count = if has_explicit_pattern {
        positionals
    } else {
        positionals.saturating_sub(1)
    };
    let single_path = if has_explicit_pattern {
        (positionals == 1).then_some(first_pos).flatten()
    } else {
        (path_count == 1).then_some(second_pos).flatten()
    };
    if heading == Some(false) {
        return match with_filename {
            Some(true) => HeadingMode::Flat,
            Some(false) => HeadingMode::Unsupported,
            None if ambiguous_args || has_stdin_path => HeadingMode::Unsupported,
            None if path_count >= 2 => HeadingMode::Flat,
            None if path_count == 1 => match single_path {
                Some(path) if path != "-" => HeadingMode::FlatSinglePath(path),
                _ => HeadingMode::Unsupported,
            },
            None => HeadingMode::Unsupported,
        };
    }
    if heading != Some(true) {
        return HeadingMode::Disabled;
    }
    match with_filename {
        Some(true) => HeadingMode::Always,
        Some(false) => HeadingMode::Unsupported,
        None => {
            if ambiguous_args {
                return HeadingMode::Ambiguous;
            }
            if path_count == 1 {
                match single_path {
                    Some(path) => HeadingMode::SinglePath {
                        path,
                        has_leading_context,
                    },
                    None => HeadingMode::Ambiguous,
                }
            } else {
                HeadingMode::Always
            }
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

    let heading_mode = inspect_rg_heading(cmd);
    if matches!(heading_mode, HeadingMode::Unsupported) {
        return None;
    }
    let is_flat = matches!(
        heading_mode,
        HeadingMode::Flat | HeadingMode::FlatSinglePath(_)
    );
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
        let is_digit_dash_heading = is_heading_context_line(t);
        let can_accept_digit_dash_heading = match heading_mode {
            HeadingMode::Always => true,
            HeadingMode::SinglePath {
                path,
                has_leading_context,
            } => !has_leading_context && is_under_single_path(t, path),
            HeadingMode::Unsupported
            | HeadingMode::Flat
            | HeadingMode::FlatSinglePath(_)
            | HeadingMode::Disabled
            | HeadingMode::Ambiguous => false,
        };
        if !is_flat
            && expect_heading
            && parse_match_line(t).is_none()
            && parse_heading_match_line(t).is_none()
            && heading_group_has_match(lines, idx + 1)
        {
            if !is_digit_dash_heading || can_accept_digit_dash_heading {
                current_file = Some(t.to_owned());
                expect_heading = false;
                continue;
            }
            current_file.as_ref()?;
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
            if let HeadingMode::FlatSinglePath(path) = heading_mode
                && !is_under_single_path(&m.file, path)
            {
                return None;
            }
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
