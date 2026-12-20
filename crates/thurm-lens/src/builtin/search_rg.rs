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

fn parse_heading_context_line_no(line: &str) -> Option<u64> {
    let (num, _rest) = line.split_once('-')?;
    if !num.is_empty() && num.bytes().all(|b| b.is_ascii_digit()) {
        num.parse::<u64>().ok()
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

fn heading_group_has_match(lines: &[LensLine], start_idx: usize, has_any_context: bool) -> bool {
    for line in &lines[start_idx..] {
        let t = line.text.trim_end();
        if t.is_empty() || t == "--" {
            return false;
        }
        if parse_heading_match_line(t).is_some() {
            return true;
        }
        if has_any_context && is_heading_context_line(t) {
            continue;
        }
        return false;
    }
    false
}

fn has_colon_digits_colon(s: &str) -> bool {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b':' {
            let start = i + 1;
            let mut j = start;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
            if j > start && j < bytes.len() && bytes[j] == b':' {
                return true;
            }
            i = j;
        } else {
            i += 1;
        }
    }
    false
}

fn flat_context_text<'a>(line: &'a str, single_path: Option<&str>) -> Option<&'a str> {
    for (idx, b) in line.bytes().enumerate() {
        if b != b'-' || idx == 0 {
            continue;
        }
        let file = &line[..idx];
        if file.contains(':') {
            break;
        }
        let rest = &line[idx + 1..];
        let Some((num, text)) = rest.split_once('-') else {
            break;
        };
        if !num.is_empty()
            && num.bytes().all(|d| d.is_ascii_digit())
            && single_path.is_none_or(|p| is_under_single_path(file, p))
        {
            return Some(text);
        }
    }
    None
}

enum FlatLineResult {
    Match(SearchMatch),
    Skip,
    Invalid,
}

fn parse_flat_line(
    t: &str,
    has_any_context: bool,
    has_group_separator: bool,
    flat_single_path: Option<&str>,
) -> FlatLineResult {
    if t == "--" {
        return if has_group_separator {
            FlatLineResult::Skip
        } else {
            FlatLineResult::Invalid
        };
    }
    let parsed = parse_match_line(t);
    let context_text = if has_any_context {
        flat_context_text(t, flat_single_path)
    } else {
        None
    };
    match (parsed, context_text) {
        // Ambiguous when both `<file>:<digits>:<text>` and `<file>-<digits>-<text>` match
        // (e.g. `src/a.rs-1-let ts = "12:34:56";` or `src/a-1-b.rs:5:needle` with context active).
        (Some(_), Some(_)) => FlatLineResult::Invalid,
        (Some(m), None) => {
            if let Some(path) = flat_single_path
                && !is_under_single_path(&m.file, path)
            {
                return FlatLineResult::Invalid;
            }
            FlatLineResult::Match(m)
        }
        (None, Some(text)) => {
            // Reject context candidates whose text contains `:<digits>:` (e.g. a match line in a
            // filename like `src/a-1-b:c.rs:7:needle` or a timestamp context line).
            if has_colon_digits_colon(text) {
                FlatLineResult::Invalid
            } else {
                FlatLineResult::Skip
            }
        }
        (None, None) => FlatLineResult::Invalid,
    }
}

enum HeadingMode<'a> {
    /// Output format is incompatible with the `(File, Line, Match)` lens (`--vimgrep`, `--column`,
    /// effective `-N` / `--no-line-number`, effective `-b` / `--byte-offset`, effective `-I` /
    /// `--no-filename`, non-match formats such as `--json`/`--count`/`--files`/`--stats`/`-0`/
    /// `--null-data`/`-q`, custom field/context/path separators, stdin without `-H`, or
    /// `--no-heading` when filenames are not guaranteed).
    Unsupported,
    /// Explicit `--no-heading` (or flat-only tool such as `grep`) with filenames guaranteed.
    Flat,
    /// Explicit `--no-heading` (or `grep`) with a single explicit path and no `-H`.
    /// Accept flat output only when every parsed match row's file path is rooted under this path.
    FlatSinglePath(&'a str),
    /// Neither `--heading` nor `--no-heading` was passed (`rg` default). A single `rg` run emits
    /// either all-heading or all-flat, never a mix. `single_path` enforces rooting when a single
    /// explicit path was passed without `-H`.
    Auto { single_path: Option<&'a str> },
    /// Explicit heading mode with filenames guaranteed (explicit `-H`, or 0 paths without stdin
    /// redirect / 2+ explicit paths with no unknown flag ambiguity).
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
    LeadingContextCount,
    AfterContextCount,
    FieldMatchSep,
    FieldContextSep,
    ContextSep,
    PathSep,
    GrepDirectoryMode,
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

struct RgArgs<'a> {
    heading_mode: HeadingMode<'a>,
    has_any_context: bool,
    has_group_separator: bool,
    allow_adjacent_headings: bool,
}

fn apply_grep_directory_mode(value: &str, recursive: &mut bool, ambiguous_args: &mut bool) {
    match value {
        "recurse" => *recursive = true,
        "read" | "skip" => *recursive = false,
        _ => *ambiguous_args = true,
    }
}

/// Inspects `grep` arguments. Unlike `rg`, `grep` does not emit line numbers by default, so `-n`
/// / `--line-number` must be explicitly active.
fn inspect_grep_args(cmd: &NormalizedCommand) -> RgArgs<'_> {
    let mut line_number = false;
    let mut byte_offset = false;
    let mut recursive = false;
    let mut with_filename: Option<bool> = None;
    let mut has_explicit_pattern = false;
    let mut has_context_flag = false;
    let mut has_any_context = false;
    let mut no_group_separator = false;
    let mut bad_group_sep = false;
    let mut has_stdin_path = false;
    let mut unsupported_format = false;
    let mut ambiguous_args = false;
    let mut positionals = 0usize;
    let mut first_pos: Option<&str> = None;
    let mut second_pos: Option<&str> = None;
    let mut pending_value = PendingValue::None;
    let mut after_dashdash = false;

    for arg in &cmd.args {
        match pending_value {
            PendingValue::LeadingContextCount | PendingValue::AfterContextCount => {
                has_context_flag = true;
                has_any_context |= is_nonzero_or_unparsed_context_count(arg);
                pending_value = PendingValue::None;
                continue;
            }
            PendingValue::ContextSep => {
                bad_group_sep = arg != "--";
                no_group_separator = false;
                pending_value = PendingValue::None;
                continue;
            }
            PendingValue::GrepDirectoryMode => {
                apply_grep_directory_mode(arg, &mut recursive, &mut ambiguous_args);
                pending_value = PendingValue::None;
                continue;
            }
            PendingValue::Other => {
                pending_value = PendingValue::None;
                continue;
            }
            PendingValue::FieldMatchSep | PendingValue::FieldContextSep | PendingValue::PathSep => {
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
            "-n" | "--line-number" => line_number = true,
            "-b" | "--byte-offset" => byte_offset = true,
            "-H" | "--with-filename" => with_filename = Some(true),
            "-h" | "--no-filename" => with_filename = Some(false),
            "-r" | "-R" | "--recursive" | "--dereference-recursive" => recursive = true,
            "-d" | "--directories" => pending_value = PendingValue::GrepDirectoryMode,
            s if s.starts_with("--directories=") => {
                apply_grep_directory_mode(
                    &s["--directories=".len()..],
                    &mut recursive,
                    &mut ambiguous_args,
                );
            }
            "-c" | "--count" | "-l" | "--files-with-matches" | "-L" | "--files-without-match"
            | "-q" | "--quiet" | "--silent" | "-Z" | "--null" | "-z" | "--null-data" => {
                unsupported_format = true;
            }
            "-e" | "-f" | "--regexp" | "--file" => {
                has_explicit_pattern = true;
                pending_value = PendingValue::Other;
            }
            s if s.starts_with("--regexp=") || s.starts_with("--file=") => {
                has_explicit_pattern = true;
            }
            "-A" | "--after-context" | "-B" | "--before-context" | "-C" | "--context" => {
                has_context_flag = true;
                pending_value = PendingValue::AfterContextCount;
            }
            s if s.starts_with("--after-context=") => {
                has_context_flag = true;
                has_any_context |=
                    is_nonzero_or_unparsed_context_count(&s["--after-context=".len()..]);
            }
            s if s.starts_with("--before-context=") => {
                has_context_flag = true;
                has_any_context |=
                    is_nonzero_or_unparsed_context_count(&s["--before-context=".len()..]);
            }
            s if s.starts_with("--context=") => {
                has_context_flag = true;
                has_any_context |= is_nonzero_or_unparsed_context_count(&s["--context=".len()..]);
            }
            "--group-separator" => {
                pending_value = PendingValue::ContextSep;
            }
            s if s.starts_with("--group-separator=") => {
                bad_group_sep = &s["--group-separator=".len()..] != "--";
                no_group_separator = false;
            }
            "--no-group-separator" => {
                no_group_separator = true;
                bad_group_sep = false;
            }
            "-m" | "--max-count" | "-D" | "--devices" | "--include" | "--exclude"
            | "--exclude-dir" | "--exclude-from" | "--label" | "--binary-files" => {
                pending_value = PendingValue::Other;
            }
            "--color" | "--colour" => {}
            s if s.starts_with("--color=")
                || s.starts_with("--colour=")
                || s.starts_with("--max-count=")
                || s.starts_with("--devices=")
                || s.starts_with("--include=")
                || s.starts_with("--exclude=")
                || s.starts_with("--exclude-dir=")
                || s.starts_with("--exclude-from=")
                || s.starts_with("--label=")
                || s.starts_with("--binary-files=") => {}
            s if s.starts_with('-') && !s.starts_with("--") && s.len() > 1 => {
                let tail = &s[1..];
                for (idx, ch) in tail.char_indices() {
                    let has_inline_rest = idx + ch.len_utf8() < tail.len();
                    match ch {
                        'n' => line_number = true,
                        'b' => byte_offset = true,
                        'H' => with_filename = Some(true),
                        'h' => with_filename = Some(false),
                        'r' | 'R' => recursive = true,
                        'd' => {
                            if has_inline_rest {
                                let rest = &tail[idx + ch.len_utf8()..];
                                apply_grep_directory_mode(rest, &mut recursive, &mut ambiguous_args);
                            } else {
                                pending_value = PendingValue::GrepDirectoryMode;
                            }
                            break;
                        }
                        'c' | 'l' | 'L' | 'q' | 'Z' | 'z' => unsupported_format = true,
                        '1'..='9' => {
                            has_context_flag = true;
                            has_any_context = true;
                        }
                        '0' => {
                            has_context_flag = true;
                        }
                        'e' | 'f' => {
                            has_explicit_pattern = true;
                            if !has_inline_rest {
                                pending_value = PendingValue::Other;
                            }
                            break;
                        }
                        'A' | 'B' | 'C' => {
                            has_context_flag = true;
                            if has_inline_rest {
                                let rest = &tail[idx + ch.len_utf8()..];
                                has_any_context |= is_nonzero_or_unparsed_context_count(rest);
                            } else {
                                pending_value = PendingValue::AfterContextCount;
                            }
                            break;
                        }
                        'm' | 'D' => {
                            if !has_inline_rest {
                                pending_value = PendingValue::Other;
                            }
                            break;
                        }
                        'a' | 'E' | 'F' | 'G' | 'i' | 'I' | 'o' | 'P' | 's' | 'U' | 'v' | 'V'
                        | 'w' | 'x' => {}
                        _ => {
                            ambiguous_args = true;
                            break;
                        }
                    }
                }
            }
            s if s.starts_with("--")
                && !matches!(
                    s,
                    "--extended-regexp"
                        | "--fixed-strings"
                        | "--basic-regexp"
                        | "--perl-regexp"
                        | "--ignore-case"
                        | "--no-ignore-case"
                        | "--word-regexp"
                        | "--line-regexp"
                        | "--invert-match"
                        | "--only-matching"
                        | "--no-messages"
                        | "--text"
                        | "--line-buffered"
                        | "--help"
                        | "--version"
                ) =>
            {
                ambiguous_args = true;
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

    let has_stdin_path = has_stdin_path || (has_explicit_pattern && first_pos == Some("-"));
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

    let heading_mode = if !line_number
        || byte_offset
        || unsupported_format
        || bad_group_sep
        || with_filename == Some(false)
        || ambiguous_args
        || (has_stdin_path && with_filename != Some(true))
        || (cmd.has_stdin_redirect && path_count == 0 && !recursive && with_filename != Some(true))
    {
        HeadingMode::Unsupported
    } else if with_filename == Some(true) || (recursive && path_count != 1) || path_count >= 2 {
        HeadingMode::Flat
    } else if path_count == 1 {
        match single_path {
            Some(path) if path != "-" => HeadingMode::FlatSinglePath(path),
            _ => HeadingMode::Unsupported,
        }
    } else {
        HeadingMode::Unsupported
    };

    RgArgs {
        heading_mode,
        has_any_context,
        has_group_separator: has_context_flag && !no_group_separator,
        allow_adjacent_headings: false,
    }
}

/// Inspects `git grep` arguments. Unlike `rg`, `git grep` does not emit line numbers by default,
/// so `-n` / `--line-number` must be explicitly active.
fn inspect_git_grep_args(cmd: &NormalizedCommand) -> RgArgs<'_> {
    let args = cmd.args.get(1..).unwrap_or(&[]);
    let mut line_number: Option<bool> = None;
    let mut column: Option<bool> = None;
    let mut heading: Option<bool> = None;
    let mut has_break = false;
    let mut with_filename: Option<bool> = None;
    let mut has_any_context = false;
    let mut unsupported_format = false;
    let mut ambiguous_args = false;
    let mut pending_value = PendingValue::None;

    for arg in args {
        match pending_value {
            PendingValue::LeadingContextCount | PendingValue::AfterContextCount => {
                has_any_context |= is_nonzero_or_unparsed_context_count(arg);
                pending_value = PendingValue::None;
                continue;
            }
            PendingValue::Other => {
                pending_value = PendingValue::None;
                continue;
            }
            PendingValue::FieldMatchSep
            | PendingValue::FieldContextSep
            | PendingValue::ContextSep
            | PendingValue::PathSep
            | PendingValue::GrepDirectoryMode => {
                pending_value = PendingValue::None;
                continue;
            }
            PendingValue::None => {}
        }
        if arg == "--" {
            break;
        }
        match arg.as_str() {
            "-n" | "--line-number" => line_number = Some(true),
            "--no-line-number" => line_number = Some(false),
            "--column" => column = Some(true),
            "--no-column" => column = Some(false),
            "--heading" => heading = Some(true),
            "--no-heading" => heading = Some(false),
            "--break" => has_break = true,
            "--no-break" => has_break = false,
            "-H" => with_filename = Some(true),
            "-h" => with_filename = Some(false),
            "-c" | "--count" | "-l" | "--files-with-matches" | "--name-only" | "-L"
            | "--files-without-match" | "-q" | "--quiet" | "-z" | "--null" | "-O"
            | "--open-files-in-pager" | "-p" | "--show-function" | "-W" | "--function-context" => {
                unsupported_format = true;
            }
            "-e" | "-f" | "-m" | "--max-count" | "--threads" | "--max-depth" => {
                pending_value = PendingValue::Other;
            }
            "--color" | "--no-color" => {}
            s if s.starts_with("--color=")
                || s.starts_with("--max-count=")
                || s.starts_with("--threads=")
                || s.starts_with("--max-depth=") => {}
            s if s.starts_with("--open-files-in-pager=") => {
                unsupported_format = true;
            }
            "-A" | "--after-context" | "-B" | "--before-context" | "-C" | "--context" => {
                pending_value = PendingValue::AfterContextCount;
            }
            s if s.starts_with("--after-context=") => {
                has_any_context |=
                    is_nonzero_or_unparsed_context_count(&s["--after-context=".len()..]);
            }
            s if s.starts_with("--before-context=") => {
                has_any_context |=
                    is_nonzero_or_unparsed_context_count(&s["--before-context=".len()..]);
            }
            s if s.starts_with("--context=") => {
                has_any_context |= is_nonzero_or_unparsed_context_count(&s["--context=".len()..]);
            }
            s if s.starts_with('-') && !s.starts_with("--") && s.len() > 1 => {
                let tail = &s[1..];
                for (idx, ch) in tail.char_indices() {
                    let has_inline_rest = idx + ch.len_utf8() < tail.len();
                    match ch {
                        'n' => line_number = Some(true),
                        'H' => with_filename = Some(true),
                        'h' => with_filename = Some(false),
                        'c' | 'l' | 'L' | 'q' | 'z' | 'O' | 'p' | 'W' => {
                            unsupported_format = true;
                            if ch == 'O' {
                                break;
                            }
                        }
                        '1'..='9' => has_any_context = true,
                        '0' => {}
                        'e' | 'f' | 'm' => {
                            if !has_inline_rest {
                                pending_value = PendingValue::Other;
                            }
                            break;
                        }
                        'A' | 'B' | 'C' => {
                            if has_inline_rest {
                                let rest = &tail[idx + ch.len_utf8()..];
                                has_any_context |= is_nonzero_or_unparsed_context_count(rest);
                            } else {
                                pending_value = PendingValue::AfterContextCount;
                            }
                            break;
                        }
                        'a' | 'E' | 'F' | 'G' | 'i' | 'I' | 'o' | 'P' | 'r' | 'v' | 'w' => {}
                        _ => {
                            ambiguous_args = true;
                            break;
                        }
                    }
                }
            }
            s if s.starts_with("--")
                && !matches!(
                    s,
                    "--cached"
                        | "--no-cached"
                        | "--no-index"
                        | "--index"
                        | "--untracked"
                        | "--no-untracked"
                        | "--exclude-standard"
                        | "--no-exclude-standard"
                        | "--recurse-submodules"
                        | "--no-recurse-submodules"
                        | "--invert-match"
                        | "--no-invert-match"
                        | "--ignore-case"
                        | "--no-ignore-case"
                        | "--word-regexp"
                        | "--no-word-regexp"
                        | "--text"
                        | "--no-text"
                        | "--textconv"
                        | "--no-textconv"
                        | "--recursive"
                        | "--no-recursive"
                        | "--extended-regexp"
                        | "--no-extended-regexp"
                        | "--basic-regexp"
                        | "--no-basic-regexp"
                        | "--fixed-strings"
                        | "--no-fixed-strings"
                        | "--perl-regexp"
                        | "--no-perl-regexp"
                        | "--full-name"
                        | "--no-full-name"
                        | "--only-matching"
                        | "--no-only-matching"
                        | "--all-match"
                        | "--no-all-match"
                        | "--ext-grep"
                        | "--no-ext-grep"
                        | "--no-context"
                        | "--no-max-count"
                        | "--no-threads"
                        | "--no-show-function"
                        | "--no-function-context"
                        | "--no-quiet"
                        | "--no-count"
                        | "--no-null"
                        | "--no-files-with-matches"
                        | "--no-name-only"
                        | "--no-files-without-match"
                        | "--and"
                        | "--or"
                        | "--not"
                ) =>
            {
                ambiguous_args = true;
            }
            _ => {}
        }
    }

    let heading_mode = if line_number != Some(true)
        || column == Some(true)
        || unsupported_format
        || ambiguous_args
        || with_filename == Some(false)
        || (heading == Some(true) && !has_break && has_any_context)
    {
        HeadingMode::Unsupported
    } else if heading == Some(true) {
        HeadingMode::Always
    } else {
        HeadingMode::Flat
    };

    RgArgs {
        heading_mode,
        has_any_context,
        has_group_separator: has_any_context,
        allow_adjacent_headings: heading == Some(true) && !has_break && !has_any_context,
    }
}

/// Inspects `rg`, `grep`, or `git grep` arguments to determine heading mode, format compatibility,
/// and context flags.
fn inspect_rg_args(cmd: &NormalizedCommand) -> RgArgs<'_> {
    if cmd.program == "grep" {
        return inspect_grep_args(cmd);
    }
    if cmd.program == "git" {
        return inspect_git_grep_args(cmd);
    }
    if cmd.program != "rg" {
        return RgArgs {
            heading_mode: HeadingMode::Unsupported,
            has_any_context: false,
            has_group_separator: false,
            allow_adjacent_headings: false,
        };
    }
    let mut heading: Option<bool> = None;
    let mut line_number: Option<bool> = None;
    let mut byte_offset: Option<bool> = None;
    let mut vimgrep = false;
    let mut column: Option<bool> = None;
    let mut json: Option<bool> = None;
    let mut stats: Option<bool> = None;
    let mut unsupported_format = false;
    let mut bad_field_match_sep = false;
    let mut bad_field_context_sep = false;
    let mut bad_context_sep = false;
    let mut no_context_separator = false;
    let mut bad_path_sep = false;
    let mut with_filename: Option<bool> = None;
    let mut has_explicit_pattern = false;
    let mut has_leading_context = false;
    let mut has_any_context = false;
    let mut has_stdin_path = false;
    let mut ambiguous_args = false;
    let mut positionals = 0usize;
    let mut first_pos: Option<&str> = None;
    let mut second_pos: Option<&str> = None;
    let mut pending_value = PendingValue::None;
    let mut after_dashdash = false;
    for arg in &cmd.args {
        match pending_value {
            PendingValue::LeadingContextCount => {
                let nonzero = is_nonzero_or_unparsed_context_count(arg);
                has_leading_context |= nonzero;
                has_any_context |= nonzero;
                pending_value = PendingValue::None;
                continue;
            }
            PendingValue::AfterContextCount => {
                has_any_context |= is_nonzero_or_unparsed_context_count(arg);
                pending_value = PendingValue::None;
                continue;
            }
            PendingValue::FieldMatchSep => {
                bad_field_match_sep = arg != ":";
                pending_value = PendingValue::None;
                continue;
            }
            PendingValue::FieldContextSep => {
                bad_field_context_sep = arg != "-";
                pending_value = PendingValue::None;
                continue;
            }
            PendingValue::ContextSep => {
                bad_context_sep = arg != "--";
                no_context_separator = false;
                pending_value = PendingValue::None;
                continue;
            }
            PendingValue::PathSep => {
                bad_path_sep = !(arg.is_empty() || arg == "/");
                pending_value = PendingValue::None;
                continue;
            }
            PendingValue::Other | PendingValue::GrepDirectoryMode => {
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
            "-n" | "--line-number" => line_number = Some(true),
            "-N" | "--no-line-number" => line_number = Some(false),
            "-p" | "--pretty" => {
                heading = Some(true);
                line_number = Some(true);
            }
            "-b" | "--byte-offset" => byte_offset = Some(true),
            "--no-byte-offset" => byte_offset = Some(false),
            "--vimgrep" => vimgrep = true,
            "--column" => column = Some(true),
            "--no-column" => column = Some(false),
            "--json" => json = Some(true),
            "--no-json" => json = Some(false),
            "--stats" => stats = Some(true),
            "--no-stats" => stats = Some(false),
            "--no-context-separator" => {
                bad_context_sep = false;
                no_context_separator = true;
            }
            "-0" | "--null" | "--print0" | "--null-data" | "-c" | "--count" | "--count-matches"
            | "-l" | "--files" | "--files-with-matches" | "--files-without-match" | "-q"
            | "--quiet" => unsupported_format = true,
            "-H" | "--with-filename" => with_filename = Some(true),
            "-I" | "--no-filename" => with_filename = Some(false),
            "--passthru" | "--passthrough" => {
                has_leading_context = true;
                has_any_context = true;
            }
            "-A" | "--after-context" => {
                pending_value = PendingValue::AfterContextCount;
            }
            s if s.starts_with("--after-context=") => {
                has_any_context |=
                    is_nonzero_or_unparsed_context_count(&s["--after-context=".len()..]);
            }
            "-B" | "-C" | "--before-context" | "--context" => {
                pending_value = PendingValue::LeadingContextCount;
            }
            s if s.starts_with("--before-context=") => {
                let nonzero =
                    is_nonzero_or_unparsed_context_count(&s["--before-context=".len()..]);
                has_leading_context |= nonzero;
                has_any_context |= nonzero;
            }
            s if s.starts_with("--context=") => {
                let nonzero = is_nonzero_or_unparsed_context_count(&s["--context=".len()..]);
                has_leading_context |= nonzero;
                has_any_context |= nonzero;
            }
            "--field-match-separator" => pending_value = PendingValue::FieldMatchSep,
            s if s.starts_with("--field-match-separator=") => {
                bad_field_match_sep = &s["--field-match-separator=".len()..] != ":";
            }
            "--field-context-separator" => pending_value = PendingValue::FieldContextSep,
            s if s.starts_with("--field-context-separator=") => {
                bad_field_context_sep = &s["--field-context-separator=".len()..] != "-";
            }
            "--context-separator" => pending_value = PendingValue::ContextSep,
            s if s.starts_with("--context-separator=") => {
                bad_context_sep = &s["--context-separator=".len()..] != "--";
                no_context_separator = false;
            }
            "--path-separator" => pending_value = PendingValue::PathSep,
            s if s.starts_with("--path-separator=") => {
                let val = &s["--path-separator=".len()..];
                bad_path_sep = !(val.is_empty() || val == "/");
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
            "-g" | "-G" | "-t" | "-T" | "-m" | "-M" | "-j" | "-r" | "-d" | "-E" | "--glob"
            | "--glob-not" | "--iglob" | "--ignore-file" | "--type" | "--type-not"
            | "--type-add" | "--type-clear" | "--max-count" | "--max-bytes" | "--max-columns"
            | "--threads" | "--replace" | "--color" | "--colors" | "--encoding" | "--max-depth"
            | "--maxdepth" | "--max-filesize" | "--sort" | "--sortr" | "--pre" | "--pre-glob"
            | "--engine" | "--dfa-size-limit" | "--regex-size-limit" | "--hostname-bin"
            | "--hyperlink-format" | "--generate" => pending_value = PendingValue::Other,
            s if s.starts_with('-') && !s.starts_with("--") && s.len() > 1 => {
                // Grouped short flags (e.g. `-nI`, `-nH`, `-iN`, `-nb`, `-nB1`, `-nB 1`, `-efoo`).
                // Flags taking a value consume the rest of this arg, or the next arg if empty.
                let tail = &s[1..];
                for (idx, ch) in tail.char_indices() {
                    let has_inline_rest = idx + ch.len_utf8() < tail.len();
                    match ch {
                        'H' => with_filename = Some(true),
                        'I' => with_filename = Some(false),
                        'n' => line_number = Some(true),
                        'N' => line_number = Some(false),
                        'p' => {
                            heading = Some(true);
                            line_number = Some(true);
                        }
                        'b' => byte_offset = Some(true),
                        '0' | 'c' | 'l' | 'q' => unsupported_format = true,
                        'e' | 'f' => {
                            has_explicit_pattern = true;
                            if !has_inline_rest {
                                pending_value = PendingValue::Other;
                            }
                            break;
                        }
                        'A' => {
                            if has_inline_rest {
                                let rest = &tail[idx + ch.len_utf8()..];
                                has_any_context |= is_nonzero_or_unparsed_context_count(rest);
                            } else {
                                pending_value = PendingValue::AfterContextCount;
                            }
                            break;
                        }
                        'B' | 'C' => {
                            if has_inline_rest {
                                let rest = &tail[idx + ch.len_utf8()..];
                                let nonzero = is_nonzero_or_unparsed_context_count(rest);
                                has_leading_context |= nonzero;
                                has_any_context |= nonzero;
                            } else {
                                pending_value = PendingValue::LeadingContextCount;
                            }
                            break;
                        }
                        'g' | 'G' | 't' | 'T' | 'm' | 'M' | 'j' | 'r' | 'd' | 'E' => {
                            if !has_inline_rest {
                                pending_value = PendingValue::Other;
                            }
                            break;
                        }
                        'a' | 'F' | 'h' | 'i' | 'L' | 'o' | 'P' | 's' | 'S' | 'u' | 'U' | 'v'
                        | 'V' | 'w' | 'x' | 'z' | '.' => {}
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
    let path_count = if has_explicit_pattern {
        positionals
    } else {
        positionals.saturating_sub(1)
    };
    let has_stdin_path = has_stdin_path
        || (has_explicit_pattern && first_pos == Some("-"))
        || (cmd.has_stdin_redirect && path_count == 0);
    let unsupported = vimgrep
        || column == Some(true)
        || line_number == Some(false)
        || byte_offset == Some(true)
        || json == Some(true)
        || stats == Some(true)
        || unsupported_format
        || bad_field_match_sep
        || bad_field_context_sep
        || bad_context_sep
        || bad_path_sep
        || with_filename == Some(false);
    let heading_mode = if unsupported {
        HeadingMode::Unsupported
    } else {
        let single_path = if has_explicit_pattern {
            (positionals == 1).then_some(first_pos).flatten()
        } else {
            (path_count == 1).then_some(second_pos).flatten()
        };
        if has_stdin_path && with_filename != Some(true) {
            HeadingMode::Unsupported
        } else if heading == Some(false) {
            match with_filename {
                Some(true) => HeadingMode::Flat,
                Some(false) => HeadingMode::Unsupported,
                None if ambiguous_args => HeadingMode::Unsupported,
                None if path_count >= 2 => HeadingMode::Flat,
                None if path_count == 1 => match single_path {
                    Some(path) if path != "-" => HeadingMode::FlatSinglePath(path),
                    _ => HeadingMode::Unsupported,
                },
                None => HeadingMode::Unsupported,
            }
        } else if heading != Some(true) {
            match with_filename {
                Some(true) => HeadingMode::Auto { single_path: None },
                Some(false) => HeadingMode::Unsupported,
                None if ambiguous_args => HeadingMode::Unsupported,
                None if path_count == 1 => match single_path {
                    Some(path) if path != "-" => HeadingMode::Auto {
                        single_path: Some(path),
                    },
                    _ => HeadingMode::Unsupported,
                },
                None => HeadingMode::Auto { single_path: None },
            }
        } else {
            match with_filename {
                Some(true) => HeadingMode::Always,
                Some(false) => HeadingMode::Unsupported,
                None if ambiguous_args => HeadingMode::Ambiguous,
                None if path_count == 1 => match single_path {
                    Some(path) => HeadingMode::SinglePath {
                        path,
                        has_leading_context,
                    },
                    None => HeadingMode::Ambiguous,
                },
                None => HeadingMode::Always,
            }
        }
    };
    RgArgs {
        heading_mode,
        has_any_context,
        has_group_separator: has_any_context && !no_context_separator,
        allow_adjacent_headings: false,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum OutputMode {
    Undecided,
    Flat,
    Heading,
}

pub fn parse(
    cmd: &NormalizedCommand,
    lines: &[LensLine],
    _exit_code: Option<i32>,
) -> Option<Vec<WidgetNode>> {
    if lines.is_empty() {
        return None;
    }

    let rg_args = inspect_rg_args(cmd);
    let heading_mode = rg_args.heading_mode;
    if matches!(heading_mode, HeadingMode::Unsupported) {
        return None;
    }
    let mut output_mode = match heading_mode {
        HeadingMode::Unsupported => return None,
        HeadingMode::Flat | HeadingMode::FlatSinglePath(_) => OutputMode::Flat,
        HeadingMode::Always | HeadingMode::SinglePath { .. } | HeadingMode::Ambiguous => {
            OutputMode::Heading
        }
        HeadingMode::Auto { .. } => OutputMode::Undecided,
    };
    let single_path = match heading_mode {
        HeadingMode::FlatSinglePath(path) => Some(path),
        HeadingMode::Auto { single_path } => single_path,
        _ => None,
    };
    let mut matches = Vec::new();
    let mut files = BTreeSet::new();
    let mut current_file: Option<String> = None;
    let mut current_group_has_match = false;
    let mut last_line_no: Option<u64> = None;

    for (idx, line) in lines.iter().enumerate() {
        let t = line.text.trim_end();
        if t.is_empty() {
            if output_mode == OutputMode::Heading
                && current_file.is_some()
                && !current_group_has_match
            {
                return None;
            }
            current_file = None;
            current_group_has_match = false;
            last_line_no = None;
            continue;
        }
        if output_mode == OutputMode::Undecided {
            if t == "--" || parse_heading_match_line(t).is_some() {
                return None;
            }
            let flat_result = parse_flat_line(
                t,
                rg_args.has_any_context,
                rg_args.has_group_separator,
                single_path,
            );
            let could_be_heading = !is_heading_context_line(t)
                && single_path.is_none_or(|p| is_under_single_path(t, p))
                && heading_group_has_match(lines, idx + 1, rg_args.has_any_context);
            match (flat_result, could_be_heading) {
                // Ambiguous first line could be either flat or heading; fail closed.
                (FlatLineResult::Match(_) | FlatLineResult::Skip, true) => return None,
                (FlatLineResult::Match(m), false) => {
                    output_mode = OutputMode::Flat;
                    files.insert(m.file.clone());
                    matches.push(m);
                }
                (FlatLineResult::Skip, false) => {
                    output_mode = OutputMode::Flat;
                }
                (FlatLineResult::Invalid, true) => {
                    output_mode = OutputMode::Heading;
                    current_file = Some(t.to_owned());
                    current_group_has_match = false;
                    last_line_no = None;
                }
                (FlatLineResult::Invalid, false) => return None,
            }
            continue;
        }
        if output_mode == OutputMode::Flat {
            match parse_flat_line(
                t,
                rg_args.has_any_context,
                rg_args.has_group_separator,
                single_path,
            ) {
                FlatLineResult::Match(m) => {
                    files.insert(m.file.clone());
                    matches.push(m);
                }
                FlatLineResult::Skip => {}
                FlatLineResult::Invalid => return None,
            }
            continue;
        }
        // OutputMode::Heading: never fall through to flat `parse_match_line`.
        if let Some(ref f) = current_file {
            if t == "--" {
                if rg_args.has_group_separator {
                    continue;
                }
                return None;
            }
            if let Some((num, text)) = parse_heading_match_line(t) {
                let line_no = num.parse::<u64>().ok()?;
                if last_line_no.is_some_and(|prev| line_no < prev) {
                    return None;
                }
                last_line_no = Some(line_no);
                files.insert(f.clone());
                matches.push(SearchMatch {
                    file: f.clone(),
                    line_no: num.to_owned(),
                    text: text.to_owned(),
                });
                current_group_has_match = true;
                continue;
            }
            if rg_args.has_any_context
                && let Some(line_no) = parse_heading_context_line_no(t)
            {
                if last_line_no.is_some_and(|prev| line_no < prev) {
                    return None;
                }
                last_line_no = Some(line_no);
                continue;
            }
            if rg_args.allow_adjacent_headings
                && current_group_has_match
                && !is_heading_context_line(t)
                && heading_group_has_match(lines, idx + 1, rg_args.has_any_context)
            {
                current_file = Some(t.to_owned());
                current_group_has_match = false;
                last_line_no = None;
                continue;
            }
            return None;
        }
        if t == "--" || parse_heading_match_line(t).is_some() {
            return None;
        }
        let heading_single_path = match heading_mode {
            HeadingMode::SinglePath { path, .. } => Some(path),
            HeadingMode::Auto { single_path } => single_path,
            _ => None,
        };
        if heading_single_path.is_some_and(|p| !is_under_single_path(t, p)) {
            return None;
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
            | HeadingMode::Auto { .. }
            | HeadingMode::Ambiguous => false,
        };
        if is_digit_dash_heading && !can_accept_digit_dash_heading {
            return None;
        }
        if !heading_group_has_match(lines, idx + 1, rg_args.has_any_context) {
            return None;
        }
        current_file = Some(t.to_owned());
        current_group_has_match = false;
        last_line_no = None;
    }

    if (output_mode == OutputMode::Heading && current_file.is_some() && !current_group_has_match)
        || matches.is_empty()
    {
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
