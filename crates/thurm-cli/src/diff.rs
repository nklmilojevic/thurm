//! `thurm diff` and `thurm commits`: scoped git diff and commit history inspection.

use std::io::IsTerminal;
use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

use clap::{ArgGroup, Args};
use thurm_client::Client;
use thurm_proto::{
    CAP_GIT_DIFF, CAP_GIT_DIFF_SCOPES, GitCommitInfo, GitDiff, GitDiffFile, GitDiffScope,
    GitFileStatus, PaneId, Request, Response,
};

#[derive(Args, Debug)]
#[command(group(
    ArgGroup::new("scope")
        .args(["working", "staged", "unstaged", "commit"])
        .multiple(false)
))]
pub struct DiffArgs {
    /// Target pane (defaults to `$THURM_PANE_ID`, or required with `--remote`).
    #[arg(short, long)]
    pub pane: Option<PaneId>,

    /// Working tree + staged changes vs HEAD + untracked files (default).
    #[arg(long)]
    pub working: bool,

    /// Staged changes only (`git diff --cached`).
    #[arg(long)]
    pub staged: bool,

    /// Unstaged working tree changes + untracked files.
    #[arg(long)]
    pub unstaged: bool,

    /// Changes introduced by commit REV (defaults to HEAD when REV is omitted).
    #[arg(long, num_args = 0..=1, default_missing_value = "HEAD", value_name = "REV")]
    pub commit: Option<String>,

    /// Show file summary (`+/-` counts) without unified patch output in human mode.
    #[arg(long)]
    pub stat: bool,
}

#[derive(Args, Debug)]
pub struct CommitsArgs {
    /// Target pane (defaults to `$THURM_PANE_ID`, or required with `--remote`).
    #[arg(short, long)]
    pub pane: Option<PaneId>,

    /// Maximum number of commits to return (1..=50).
    #[arg(short = 'n', long, default_value_t = 20, value_parser = clap::value_parser!(u32).range(1..=50))]
    pub limit: u32,
}

pub fn validate_commit_ref(rev: Option<&str>) -> Result<Option<String>, String> {
    let Some(target) = rev.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    if target.len() > 256
        || target.starts_with('-')
        || target.contains("..")
        || target.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return Err("Invalid commit reference.".into());
    }
    Ok(Some(target.to_owned()))
}

impl DiffArgs {
    pub fn scope(&self) -> Result<GitDiffScope, String> {
        if self.staged {
            Ok(GitDiffScope::Staged)
        } else if self.unstaged {
            Ok(GitDiffScope::Unstaged)
        } else if let Some(ref rev) = self.commit {
            Ok(GitDiffScope::Commit {
                rev: validate_commit_ref(Some(rev.as_str()))?,
            })
        } else {
            Ok(GitDiffScope::Working)
        }
    }
}

pub fn build_diff_request(
    pane: PaneId,
    scope: GitDiffScope,
    supports_diff: bool,
    supports_scopes: bool,
) -> Result<Request, String> {
    match scope {
        GitDiffScope::Working if !supports_scopes => {
            if supports_diff {
                Ok(Request::GitDiff { pane })
            } else {
                Err("the daemon does not support git diff".into())
            }
        }
        GitDiffScope::Working => Ok(Request::GitDiffScoped {
            pane,
            scope: GitDiffScope::Working,
        }),
        scope => {
            if !supports_scopes {
                return Err(
                    "the daemon is older than thurm-cli and does not support scoped git diffs"
                        .into(),
                );
            }
            Ok(Request::GitDiffScoped { pane, scope })
        }
    }
}

pub fn build_commits_request(
    pane: PaneId,
    limit: u32,
    supports_scopes: bool,
) -> Result<Request, String> {
    if !supports_scopes {
        return Err(
            "the daemon is older than thurm-cli and does not support git commit history".into(),
        );
    }
    Ok(Request::GitCommits {
        pane,
        limit: Some(limit.clamp(1, 50)),
    })
}

pub fn run_diff(c: &Client, args: DiffArgs, json: bool) -> crate::R {
    let pane = crate::current_pane(args.pane)?;
    let scope = args.scope()?;
    let req = build_diff_request(
        pane,
        scope,
        c.has_capability(CAP_GIT_DIFF),
        c.has_capability(CAP_GIT_DIFF_SCOPES),
    )?;
    let Response::GitDiff(diff) = c.request(req)? else {
        return Err("unexpected daemon response".into());
    };
    if json {
        println!("{}", serde_json::to_string_pretty(&diff)?);
    } else {
        let color = use_ansi_color();
        print!("{}", format_diff_human(&diff, args.stat, color));
    }
    Ok(ExitCode::SUCCESS)
}

pub fn run_commits(c: &Client, args: CommitsArgs, json: bool) -> crate::R {
    let pane = crate::current_pane(args.pane)?;
    let req = build_commits_request(pane, args.limit, c.has_capability(CAP_GIT_DIFF_SCOPES))?;
    let Response::GitCommits(commits) = c.request(req)? else {
        return Err("unexpected daemon response".into());
    };
    if json {
        println!("{}", serde_json::to_string_pretty(&commits)?);
    } else {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        print!("{}", format_commits_human(&commits, now));
    }
    Ok(ExitCode::SUCCESS)
}

fn use_ansi_color() -> bool {
    std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none()
}

fn status_badge(status: GitFileStatus) -> &'static str {
    match status {
        GitFileStatus::Modified => "M",
        GitFileStatus::Added => "A",
        GitFileStatus::Deleted => "D",
        GitFileStatus::Renamed => "R",
        GitFileStatus::Untracked => "?",
        GitFileStatus::Unmerged => "U",
        GitFileStatus::Copied => "C",
        GitFileStatus::TypeChanged => "T",
        GitFileStatus::Other => "·",
    }
}

fn format_file_path(file: &GitDiffFile) -> String {
    match file.old_path.as_deref() {
        Some(old) if !old.is_empty() && old != file.path => format!("{old} -> {}", file.path),
        _ => file.path.clone(),
    }
}

fn format_diff_human(diff: &GitDiff, stat_only: bool, color: bool) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    let total_added: u64 = diff.files.iter().map(|f| u64::from(f.added)).sum();
    let total_removed: u64 = diff.files.iter().map(|f| u64::from(f.removed)).sum();
    let branch = if diff.branch.is_empty() {
        "HEAD"
    } else {
        diff.branch.as_str()
    };
    let file_word = if diff.files.len() == 1 {
        "file"
    } else {
        "files"
    };
    let trunc_tag = if diff.truncated { " [truncated]" } else { "" };
    let _ = writeln!(
        out,
        "{branch} ({}) · {} {file_word} (+{total_added} -{total_removed}){trunc_tag}",
        diff.root,
        diff.files.len()
    );

    if diff.files.is_empty() {
        if diff.truncated {
            let _ = writeln!(
                out,
                "No diff shown (output truncated or disabled by repository filter configuration)."
            );
        } else {
            let _ = writeln!(out, "No changes.");
        }
        return out;
    }

    for file in &diff.files {
        let badge = status_badge(file.status);
        let path = format_file_path(file);
        let stats = if file.binary {
            "BIN".to_owned()
        } else {
            format!("+{} -{}", file.added, file.removed)
        };
        if color {
            let _ = writeln!(out, "\x1b[1m{badge} {path}\x1b[0m  \x1b[2m{stats}\x1b[0m");
        } else {
            let _ = writeln!(out, "{badge} {path}  {stats}");
        }
        if stat_only {
            continue;
        }
        if file.binary {
            let _ = writeln!(out, "  Binary file changed.");
            continue;
        }
        if file.patch.is_empty() {
            if file.truncated {
                let _ = writeln!(out, "  Diff omitted (file too large).");
            }
            continue;
        }
        let mut in_hunk = false;
        for line in file.patch.lines() {
            if line.starts_with("diff --git ") {
                in_hunk = false;
            }
            if color {
                if line.starts_with("@@") {
                    in_hunk = true;
                    let _ = writeln!(out, "\x1b[36m{line}\x1b[0m");
                } else if in_hunk && line.starts_with('+') {
                    let _ = writeln!(out, "\x1b[32m{line}\x1b[0m");
                } else if in_hunk && line.starts_with('-') {
                    let _ = writeln!(out, "\x1b[31m{line}\x1b[0m");
                } else {
                    let _ = writeln!(out, "{line}");
                }
            } else {
                let _ = writeln!(out, "{line}");
            }
        }
        if file.truncated {
            let _ = writeln!(out, "  ... [file patch truncated]");
        }
    }
    out
}

fn format_timestamp(ts: u64, now_secs: u64) -> String {
    if ts == 0 {
        return "unknown".into();
    }
    if now_secs >= ts {
        let delta = now_secs - ts;
        if delta < 60 {
            return "just now".into();
        }
        if delta < 3600 {
            return format!("{}m ago", delta / 60);
        }
        if delta < 86_400 {
            return format!("{}h ago", delta / 3600);
        }
        if delta < 30 * 86_400 {
            return format!("{}d ago", delta / 86_400);
        }
    }
    // ISO-8601 UTC date/time via civil-from-days.
    let days = (ts / 86_400) as i64;
    let secs_of_day = ts % 86_400;
    let hour = secs_of_day / 3600;
    let minute = (secs_of_day % 3600) / 60;
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}Z")
}

/// Howard Hinnant's civil-from-days algorithm (days since 1970-01-01).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + if m <= 2 { 1 } else { 0 };
    (year, m as u32, d as u32)
}

fn format_commits_human(commits: &[GitCommitInfo], now_secs: u64) -> String {
    use std::fmt::Write;
    if commits.is_empty() {
        return "No commits.\n".to_owned();
    }
    let mut out = String::new();
    for c in commits {
        let when = format_timestamp(c.timestamp, now_secs);
        let _ = writeln!(out, "{}  {}  ({}, {when})", c.short_oid, c.summary, c.author);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Cli, Cmd};
    use clap::Parser;

    #[test]
    fn cli_parses_diff_and_commits_flags_and_remote() {
        let c = Cli::try_parse_from(["thurm", "diff"]).unwrap();
        match c.cmd {
            Cmd::Diff(d) => {
                assert_eq!(d.pane, None);
                assert!(!d.stat);
                assert_eq!(d.scope().unwrap(), GitDiffScope::Working);
            }
            _ => panic!("expected Diff"),
        }

        let c = Cli::try_parse_from(["thurm", "diff", "--staged"]).unwrap();
        match c.cmd {
            Cmd::Diff(d) => assert_eq!(d.scope().unwrap(), GitDiffScope::Staged),
            _ => panic!("expected Diff"),
        }

        let c = Cli::try_parse_from(["thurm", "diff", "--unstaged"]).unwrap();
        match c.cmd {
            Cmd::Diff(d) => assert_eq!(d.scope().unwrap(), GitDiffScope::Unstaged),
            _ => panic!("expected Diff"),
        }

        let c = Cli::try_parse_from(["thurm", "diff", "--commit"]).unwrap();
        match c.cmd {
            Cmd::Diff(d) => {
                assert_eq!(d.commit.as_deref(), Some("HEAD"));
                assert_eq!(
                    d.scope().unwrap(),
                    GitDiffScope::Commit {
                        rev: Some("HEAD".into())
                    }
                );
            }
            _ => panic!("expected Diff"),
        }

        let c = Cli::try_parse_from(["thurm", "diff", "--commit", "abc1234"]).unwrap();
        match c.cmd {
            Cmd::Diff(d) => assert_eq!(
                d.scope().unwrap(),
                GitDiffScope::Commit {
                    rev: Some("abc1234".into())
                }
            ),
            _ => panic!("expected Diff"),
        }

        let c = Cli::try_parse_from(["thurm", "diff", "--stat", "--pane", "4"]).unwrap();
        match c.cmd {
            Cmd::Diff(d) => {
                assert!(d.stat);
                assert_eq!(d.pane, Some(4));
            }
            _ => panic!("expected Diff"),
        }

        let c = Cli::try_parse_from(["thurm", "--remote", "devbox", "diff", "--staged", "--pane", "9"])
            .unwrap();
        assert_eq!(c.remote.as_deref(), Some("devbox"));
        match c.cmd {
            Cmd::Diff(d) => {
                assert_eq!(d.pane, Some(9));
                assert_eq!(d.scope().unwrap(), GitDiffScope::Staged);
            }
            _ => panic!("expected Diff"),
        }

        // Mutually exclusive scope flags must conflict.
        assert!(Cli::try_parse_from(["thurm", "diff", "--staged", "--unstaged"]).is_err());
        assert!(Cli::try_parse_from(["thurm", "diff", "--working", "--commit"]).is_err());

        // `thurm commits` parsing and limit bounds.
        let c = Cli::try_parse_from(["thurm", "commits", "-n", "10"]).unwrap();
        match c.cmd {
            Cmd::Commits(cm) => {
                assert_eq!(cm.limit, 10);
                assert_eq!(cm.pane, None);
            }
            _ => panic!("expected Commits"),
        }
        let c = Cli::try_parse_from(["thurm", "--remote", "devbox", "commits", "-p", "7", "--json"])
            .unwrap();
        assert_eq!(c.remote.as_deref(), Some("devbox"));
        assert!(c.json);
        match c.cmd {
            Cmd::Commits(cm) => {
                assert_eq!(cm.pane, Some(7));
                assert_eq!(cm.limit, 20);
            }
            _ => panic!("expected Commits"),
        }
        assert!(Cli::try_parse_from(["thurm", "commits", "--limit", "0"]).is_err());
        assert!(Cli::try_parse_from(["thurm", "commits", "--limit", "51"]).is_err());
    }

    #[test]
    fn commit_ref_validation_and_capability_gating() {
        assert_eq!(validate_commit_ref(Some("  HEAD~1  ")).unwrap(), Some("HEAD~1".into()));
        assert_eq!(validate_commit_ref(Some("   ")).unwrap(), None);
        assert!(validate_commit_ref(Some("--output=/tmp/pwn")).is_err());
        assert!(validate_commit_ref(Some("main..feat")).is_err());
        assert!(validate_commit_ref(Some("HEAD\nfoo")).is_err());
        assert!(validate_commit_ref(Some(&"a".repeat(257))).is_err());

        // Legacy daemon with only CAP_GIT_DIFF: Working -> Request::GitDiff, scoped/commits fail.
        assert!(matches!(
            build_diff_request(4, GitDiffScope::Working, true, false),
            Ok(Request::GitDiff { pane: 4 })
        ));
        assert!(build_diff_request(4, GitDiffScope::Staged, true, false).is_err());
        assert!(build_diff_request(4, GitDiffScope::Unstaged, true, false).is_err());
        assert!(
            build_diff_request(4, GitDiffScope::Commit { rev: None }, true, false).is_err()
        );
        assert!(build_commits_request(4, 20, false).is_err());

        // No git-diff at all fails closed.
        assert!(build_diff_request(4, GitDiffScope::Working, false, false).is_err());

        // Modern daemon sends GitDiffScoped and GitCommits.
        assert!(matches!(
            build_diff_request(4, GitDiffScope::Staged, true, true),
            Ok(Request::GitDiffScoped {
                pane: 4,
                scope: GitDiffScope::Staged,
            })
        ));
        assert!(matches!(
            build_commits_request(4, 15, true),
            Ok(Request::GitCommits {
                pane: 4,
                limit: Some(15),
            })
        ));
    }

    #[test]
    fn human_formatting_handles_empty_stat_and_commits() {
        let empty = GitDiff {
            root: "/repo".into(),
            branch: "main".into(),
            files: vec![],
            truncated: false,
        };
        let rendered = format_diff_human(&empty, false, false);
        assert!(rendered.contains("main (/repo) · 0 files (+0 -0)"), "{rendered}");
        assert!(rendered.contains("No changes."), "{rendered}");

        let filtered = GitDiff {
            root: "/repo".into(),
            branch: "main".into(),
            files: vec![],
            truncated: true,
        };
        let rendered = format_diff_human(&filtered, false, false);
        assert!(rendered.contains("[truncated]"), "{rendered}");
        assert!(rendered.contains("filter"), "{rendered}");

        let with_file = GitDiff {
            root: "/repo".into(),
            branch: "feat".into(),
            files: vec![GitDiffFile {
                path: "src/new.rs".into(),
                old_path: Some("src/old.rs".into()),
                status: GitFileStatus::Renamed,
                added: 3,
                removed: 1,
                patch: "@@ -1 +1 @@\n-old\n+new\n".into(),
                binary: false,
                truncated: false,
            }],
            truncated: false,
        };
        let full = format_diff_human(&with_file, false, false);
        assert!(full.contains("R src/old.rs -> src/new.rs  +3 -1"), "{full}");
        assert!(full.contains("@@ -1 +1 @@"), "{full}");
        let stat = format_diff_human(&with_file, true, false);
        assert!(stat.contains("R src/old.rs -> src/new.rs  +3 -1"), "{stat}");
        assert!(!stat.contains("@@ -1 +1 @@"), "{stat}");

        assert_eq!(format_commits_human(&[], 1_700_000_000), "No commits.\n");
        let commits_out = format_commits_human(
            &[GitCommitInfo {
                oid: "abcdef123456".into(),
                short_oid: "abcdef1".into(),
                summary: "fix: thing".into(),
                author: "Alice".into(),
                timestamp: 1_700_000_000 - 120,
            }],
            1_700_000_000,
        );
        assert_eq!(commits_out, "abcdef1  fix: thing  (Alice, 2m ago)\n");
        assert_eq!(format_timestamp(1_700_000_000, 1_705_000_000), "2023-11-14 22:13Z");
    }

    #[test]
    fn ansi_coloring_skips_file_headers_but_colors_triple_plus_minus_hunk_lines() {
        let diff = GitDiff {
            root: "/repo".into(),
            branch: "main".into(),
            files: vec![GitDiffFile {
                path: "doc.md".into(),
                old_path: None,
                status: GitFileStatus::Modified,
                added: 1,
                removed: 1,
                patch: "--- a/doc.md\n+++ b/doc.md\n@@ -1,3 +1,3 @@\n line1\n----\n+++x;\n line3\n"
                    .into(),
                binary: false,
                truncated: false,
            }],
            truncated: false,
        };
        let colored = format_diff_human(&diff, false, true);
        assert!(colored.contains("\n--- a/doc.md\n"), "{colored}");
        assert!(colored.contains("\n+++ b/doc.md\n"), "{colored}");
        assert!(colored.contains("\x1b[36m@@ -1,3 +1,3 @@\x1b[0m"), "{colored}");
        assert!(colored.contains("\x1b[31m----\x1b[0m"), "{colored}");
        assert!(colored.contains("\x1b[32m+++x;\x1b[0m"), "{colored}");
    }
}
