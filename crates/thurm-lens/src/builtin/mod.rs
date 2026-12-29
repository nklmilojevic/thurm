//! Built-in declarative command lens catalog and parsers.

mod cargo_check;
mod cargo_test;
mod docker_ps;
mod files_ls;
mod gh_pr;
mod git_diff;
mod git_log;
mod git_status;
mod k8s_get;
mod search_rg;

use thurm_proto::ext::{BLOCK_MAX_NODES, WidgetNode};

use crate::bounds::finalize_nodes;
use crate::command::{NormalizedCommand, match_glob};
use crate::lines::LensLine;

/// Parser function signature for built-in command lenses.
pub type LensParser = fn(&NormalizedCommand, &[LensLine], Option<i32>) -> Option<Vec<WidgetNode>>;

/// Metadata for a built-in command lens.
pub struct BuiltinLens {
    pub id: &'static str,
    pub title: &'static str,
    pub patterns: &'static [&'static str],
    pub parse: LensParser,
}

/// The 10 built-in command lenses shipped with Thurm.
pub const BUILTIN_LENSES: &[BuiltinLens] = &[
    BuiltinLens {
        id: "git.status",
        title: "Git Status",
        patterns: &["git status", "git status *"],
        parse: git_status::parse,
    },
    BuiltinLens {
        id: "git.diff",
        title: "Git Diff",
        patterns: &["git diff", "git diff *", "git show", "git show *"],
        parse: git_diff::parse,
    },
    BuiltinLens {
        id: "git.log",
        title: "Git Log",
        patterns: &["git log", "git log *"],
        parse: git_log::parse,
    },
    BuiltinLens {
        id: "cargo.test",
        title: "Cargo Test",
        patterns: &["cargo test", "cargo test*", "cargo nextest", "cargo nextest*"],
        parse: cargo_test::parse,
    },
    BuiltinLens {
        id: "cargo.check",
        title: "Cargo Check",
        patterns: &[
            "cargo check",
            "cargo check*",
            "cargo clippy",
            "cargo clippy*",
            "cargo build",
            "cargo build*",
        ],
        parse: cargo_check::parse,
    },
    BuiltinLens {
        id: "gh.pr",
        title: "GitHub Pull Requests",
        patterns: &["gh pr list*", "gh pr status*", "gh pr view*"],
        parse: gh_pr::parse,
    },
    BuiltinLens {
        id: "search.rg",
        title: "Search Matches",
        patterns: &["rg *", "grep *", "git grep *"],
        parse: search_rg::parse,
    },
    BuiltinLens {
        id: "docker.ps",
        title: "Docker",
        patterns: &["docker ps", "docker ps*", "docker images", "docker images*"],
        parse: docker_ps::parse,
    },
    BuiltinLens {
        id: "k8s.get",
        title: "Kubernetes",
        patterns: &["kubectl get *"],
        parse: k8s_get::parse,
    },
    BuiltinLens {
        id: "files.ls",
        title: "Files",
        patterns: &["ls", "ls *", "eza", "eza*"],
        parse: files_ls::parse,
    },
];

/// Returns the first built-in lens whose glob patterns match `cmd.line` and is not disabled.
pub fn match_builtin(
    cmd: &NormalizedCommand,
    disabled: &[String],
) -> Option<&'static BuiltinLens> {
    BUILTIN_LENSES.iter().find(|lens| {
        !disabled.iter().any(|d| d == lens.id)
            && lens.patterns.iter().any(|pat| match_glob(pat, &cmd.line))
    })
}

/// Runs a specific built-in lens parser and guarantees the returned AST fits `BLOCK_MAX_NODES`.
pub fn run_builtin(
    lens: &BuiltinLens,
    cmd: &NormalizedCommand,
    lines: &[LensLine],
    exit_code: Option<i32>,
) -> Option<Vec<WidgetNode>> {
    let nodes = (lens.parse)(cmd, lines, exit_code)?;
    if nodes.is_empty() {
        return None;
    }
    Some(finalize_nodes(nodes, BLOCK_MAX_NODES, None))
}

/// Shared whitespace-column splitter used by `docker ps` and `kubectl get`.
/// Splits header columns separated by 2+ spaces and returns `(label, start_char_col)` pairs.
pub(crate) fn split_wide_columns(header: &str) -> Vec<(String, usize)> {
    let chars: Vec<char> = header.chars().collect();
    let mut cols = Vec::new();
    let mut i = 0usize;
    while i < chars.len() {
        while i < chars.len() && chars[i] == ' ' {
            i += 1;
        }
        if i >= chars.len() {
            break;
        }
        let start = i;
        let mut end = i;
        let mut spaces = 0usize;
        while i < chars.len() {
            if chars[i] == ' ' {
                spaces += 1;
                if spaces >= 2 {
                    break;
                }
            } else {
                spaces = 0;
                end = i + 1;
            }
            i += 1;
        }
        let label: String = chars[start..end].iter().collect();
        let trimmed = label.trim();
        if !trimmed.is_empty() {
            cols.push((trimmed.to_owned(), start));
        }
    }
    cols
}

/// Slices a line using column start indices produced by [`split_wide_columns`], optionally
/// bounding the final visible cell to `end_limit` (the start of the first omitted column).
pub(crate) fn slice_wide_row_bounded(
    line: &str,
    col_starts: &[usize],
    end_limit: Option<usize>,
) -> Vec<String> {
    let chars: Vec<char> = line.chars().collect();
    let max_end = end_limit.unwrap_or(chars.len()).min(chars.len());
    let mut out = Vec::with_capacity(col_starts.len());
    for (idx, &start) in col_starts.iter().enumerate() {
        if start >= max_end {
            out.push(String::new());
            continue;
        }
        let end = col_starts
            .get(idx + 1)
            .copied()
            .unwrap_or(max_end)
            .min(max_end);
        let cell: String = chars[start..end].iter().collect();
        out.push(cell.trim().to_owned());
    }
    out
}

/// Sanitizes a table column ID to ASCII `[a-zA-Z0-9._-]`.
pub(crate) fn col_id_from_label(label: &str, fallback_idx: usize) -> String {
    let mut id = String::new();
    for b in label.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-') {
            id.push((b as char).to_ascii_lowercase());
        } else if b == b' ' && !id.is_empty() && !id.ends_with('_') {
            id.push('_');
        }
        if id.len() >= 32 {
            break;
        }
    }
    let trimmed = id.trim_matches(|c| c == '_' || c == '-' || c == '.');
    if trimmed.is_empty() {
        format!("col_{fallback_idx}")
    } else {
        trimmed.to_owned()
    }
}
