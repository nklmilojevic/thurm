//! Per-pane git status (repository, branch, diff size) for tab sidebars, probed with the
//! `git` CLI off the monitor thread.
//!
//! The probe runs in whatever directory a pane is in (which program output can also set, with
//! OSC 7), so it must not run code a repository's own config names: fsmonitor hooks, external
//! diff and textconv commands, and filter drivers are all kept out.

use std::collections::HashSet;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// A git command that takes longer (a huge or hung repository) is killed.
const TIMEOUT: Duration = Duration::from_secs(5);
/// Maximum total unified patch bytes returned by [`diff`].
const MAX_TOTAL_PATCH_BYTES: usize = 512 * 1024;
/// Maximum raw stdout bytes read from `git diff` so huge lockfiles or minified assets never
/// pull unbounded megabytes into memory before truncation.
const MAX_RAW_DIFF_BYTES: usize = 1024 * 1024;
/// Maximum unified patch bytes returned for a single file.
const MAX_FILE_PATCH_BYTES: usize = 64 * 1024;
/// Changed-line threshold above which a file is excluded from the `git diff` invocation via
/// pathspec and reported as a truncated summary entry instead.
const MAX_NUMSTAT_LINES_PER_FILE: u32 = 2_000;
/// Maximum untracked file size read to synthesize an added-file preview.
const MAX_UNTRACKED_FILE_BYTES: u64 = 32 * 1024;
/// Maximum files included in a single [`GitDiff`] response.
const MAX_DIFF_FILES: usize = 200;

use thurm_proto::{GitCommitInfo, GitDiff, GitDiffFile, GitDiffScope, GitFileStatus, GitInfo};

/// Resolves the repository work-tree root and branch in a single `git rev-parse` call,
/// falling back only on detached `HEAD` (`--short HEAD^{commit}`), unborn repositories, or
/// ambiguous `HEAD` refs. Returns `(root, branch, has_head)`.
fn probe_repo_and_branch(cwd: &str) -> Option<(String, String, bool)> {
    let (code, out) = run_git(
        cwd,
        &["rev-parse", "--show-toplevel", "--abbrev-ref", "--verify", "HEAD"],
    )?;
    if code == Some(0) {
        let trimmed = out.strip_suffix('\n').unwrap_or(&out);
        // Git branch names cannot contain `\n`, whereas the work-tree path can, so split on
        // the last newline to separate `<toplevel>` from `<branch>`. Guard against root-only
        // output (e.g. an ambiguous `HEAD` ref where Git exits 0 after printing only the
        // work-tree path, which itself may contain `\n`).
        if !Path::new(trimmed).is_dir()
            && let Some((root_str, branch_str)) = trimmed.rsplit_once('\n')
            && !root_str.is_empty()
            && !branch_str.trim().is_empty()
        {
            let root = root_str.to_owned();
            let mut branch = branch_str.trim().to_owned();
            if branch == "HEAD" {
                // Detached: show the short commit instead.
                branch = git(&root, &["rev-parse", "--verify", "--short", "HEAD^{commit}"])
                    .map(|s| s.trim().to_owned())
                    .unwrap_or_default();
            }
            return Some((root, branch, true));
        }
    } else if out.is_empty() {
        // Non-repo, bare repo, and `.git` directories emit nothing on stdout before exiting 128.
        return None;
    }

    // Fallback for unborn repositories (`--verify HEAD` exited 128 after printing `<toplevel>`)
    // and ambiguous `HEAD` refs (exited 0 without a branch line): resolve the work-tree root
    // independently, then verify `HEAD` as a commit.
    let raw_root = git(cwd, &["rev-parse", "--show-toplevel"])?;
    let root = raw_root.strip_suffix('\n').unwrap_or(&raw_root).to_owned();
    if root.is_empty() {
        return None;
    }
    if let Some(short_sha) = git(&root, &["rev-parse", "--verify", "--short", "HEAD^{commit}"]) {
        let branch = git(&root, &["symbolic-ref", "--short", "HEAD"])
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| short_sha.trim().to_owned());
        Some((root, branch, true))
    } else {
        Some((root, String::new(), false))
    }
}

/// Resolves the canonical work-tree root via `git rev-parse --show-toplevel`.
fn git_toplevel(cwd: &str) -> Option<String> {
    let raw = git(cwd, &["rev-parse", "--show-toplevel"])?;
    let root = raw.strip_suffix('\n').unwrap_or(&raw);
    if root.is_empty() {
        return None;
    }
    std::fs::canonicalize(root)
        .ok()
        .and_then(|p| p.to_str().map(str::to_owned))
        .or_else(|| Some(root.to_owned()))
}

const MAX_GITFILE_BYTES: u64 = 1024 * 1024;
const MAX_COMMONDIR_BYTES: u64 = 64 * 1024;

const GIT_DISCOVERY_ENVS: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_CEILING_DIRECTORIES",
    "GIT_OBJECT_DIRECTORY",
    "GIT_COMMON_DIR",
    "GIT_INDEX_FILE",
];

enum DotGit {
    None,
    Worktree,
    DelegateToGit,
}

enum HeadCheck {
    Valid,
    Invalid,
    Ambiguous,
}

enum BoundedRead {
    Missing,
    Ok(String),
    Unsafe,
}

fn read_bounded_regular_file(path: &Path, max_bytes: u64) -> BoundedRead {
    use std::io::Read;
    #[cfg(unix)]
    let f = {
        use std::os::unix::fs::OpenOptionsExt;
        match std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(path)
        {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return BoundedRead::Missing,
            Err(_) => return BoundedRead::Unsafe,
        }
    };
    #[cfg(not(unix))]
    let f = {
        let lmeta = match std::fs::symlink_metadata(path) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return BoundedRead::Missing,
            Err(_) => return BoundedRead::Unsafe,
        };
        if lmeta.file_type().is_symlink() || !lmeta.is_file() || lmeta.len() > max_bytes {
            return BoundedRead::Unsafe;
        }
        let Some((f, _)) = crate::transcript::open_regular_file(path) else {
            return BoundedRead::Unsafe;
        };
        f
    };
    let Ok(fmeta) = f.metadata() else {
        return BoundedRead::Unsafe;
    };
    if !fmeta.is_file() || fmeta.len() > max_bytes {
        return BoundedRead::Unsafe;
    }
    let mut buf = Vec::new();
    if f.take(max_bytes.saturating_add(1))
        .read_to_end(&mut buf)
        .is_err()
        || buf.len() as u64 > max_bytes
    {
        return BoundedRead::Unsafe;
    }
    match String::from_utf8(buf) {
        Ok(s) => BoundedRead::Ok(s),
        Err(_) => BoundedRead::Unsafe,
    }
}

fn check_head_entry(dir: &Path) -> HeadCheck {
    let head = dir.join("HEAD");
    let Ok(lmeta) = std::fs::symlink_metadata(&head) else {
        return HeadCheck::Invalid;
    };
    if lmeta.is_file() {
        return HeadCheck::Valid;
    }
    if lmeta.file_type().is_symlink() {
        // Git only treats symlinked HEADs pointing under `refs/` as valid (including dangling
        // unborn branch targets); arbitrary symlinks (e.g. absolute targets) must delegate to Git.
        return match std::fs::read_link(&head) {
            Ok(target) if target.to_str().is_some_and(|s| s.starts_with("refs/")) => {
                HeadCheck::Valid
            }
            _ => HeadCheck::Ambiguous,
        };
    }
    HeadCheck::Ambiguous
}

fn has_git_dir_structure(dir: &Path) -> bool {
    (std::fs::metadata(dir.join("objects")).is_ok_and(|m| m.is_dir())
        || std::fs::metadata(dir.join("commondir")).is_ok_and(|m| m.is_file()))
        && (std::fs::metadata(dir.join("refs")).is_ok_and(|m| m.is_dir())
            || std::fs::metadata(dir.join("reftable")).is_ok_and(|m| m.is_dir())
            || std::fs::metadata(dir.join("commondir")).is_ok_and(|m| m.is_file()))
}

fn is_git_dir_candidate(dir: &Path) -> bool {
    has_git_dir_structure(dir)
        && matches!(check_head_entry(dir), HeadCheck::Valid | HeadCheck::Ambiguous)
}

fn classify_dot_git(dot_git: &Path) -> DotGit {
    let Ok(lmeta) = std::fs::symlink_metadata(dot_git) else {
        return DotGit::None;
    };
    if lmeta.file_type().is_symlink() {
        return DotGit::DelegateToGit;
    }
    if lmeta.is_dir() {
        if !has_git_dir_structure(dot_git) {
            return DotGit::None;
        }
        return match check_head_entry(dot_git) {
            HeadCheck::Valid => DotGit::Worktree,
            HeadCheck::Ambiguous => DotGit::DelegateToGit,
            HeadCheck::Invalid => DotGit::None,
        };
    }
    if lmeta.is_file() {
        use std::io::Read;
        if lmeta.len() > MAX_GITFILE_BYTES {
            return DotGit::DelegateToGit;
        }
        let Some((mut f, fmeta)) = crate::transcript::open_regular_file(dot_git) else {
            return DotGit::DelegateToGit;
        };
        if fmeta.len() > MAX_GITFILE_BYTES {
            return DotGit::DelegateToGit;
        }
        let mut buf = [0u8; 8];
        return if f.read_exact(&mut buf).is_ok() && &buf == b"gitdir: " {
            DotGit::Worktree
        } else {
            DotGit::DelegateToGit
        };
    }
    DotGit::DelegateToGit
}

/// Fast worktree root resolution for probe deduplication, walking ancestors for a `.git`
/// directory or `gitdir:` link file without spawning `git`.
///
/// Keeps separate worktrees, submodules, and nested repositories distinct, respects filesystem
/// boundaries (`st_dev`), and delegates to `git rev-parse --show-toplevel` from the original
/// `cwd` whenever Git environment overrides, bare-repository / git-dir candidates, or ambiguous
/// `.git` entries are encountered.
pub fn worktree_root(cwd: &str) -> Option<String> {
    let path = Path::new(cwd);
    if !path.is_dir() {
        return None;
    }
    if GIT_DISCOVERY_ENVS
        .iter()
        .any(|k| std::env::var_os(k).is_some())
    {
        return git_toplevel(cwd);
    }
    let canonical = std::fs::canonicalize(path).ok()?;
    #[cfg(unix)]
    let cross_fs = std::env::var("GIT_DISCOVERY_ACROSS_FILESYSTEM")
        .ok()
        .is_some_and(|v| matches!(v.as_str(), "1" | "true" | "yes" | "on"));
    #[cfg(unix)]
    let start_dev = {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(&canonical).ok()?.dev()
    };
    let mut cur: Option<&Path> = Some(canonical.as_path());
    while let Some(dir) = cur {
        #[cfg(unix)]
        if !cross_fs {
            use std::os::unix::fs::MetadataExt;
            if let Ok(meta) = std::fs::metadata(dir)
                && meta.dev() != start_dev
            {
                break;
            }
        }
        match classify_dot_git(&dir.join(".git")) {
            DotGit::Worktree => return dir.to_str().map(str::to_owned),
            DotGit::DelegateToGit => return git_toplevel(cwd),
            DotGit::None => {}
        }
        if is_git_dir_candidate(dir) {
            return git_toplevel(cwd);
        }
        cur = dir.parent();
    }
    None
}

fn file_stat_stamp(path: &Path) -> Option<String> {
    let meta = std::fs::metadata(path).ok()?;
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| (d.as_secs(), d.subsec_nanos()))
        .unwrap_or((0, 0));
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some(format!(
            "{}:{}:{}:{}:{}",
            meta.dev(),
            meta.ino(),
            meta.len(),
            mtime.0,
            mtime.1
        ))
    }
    #[cfg(not(unix))]
    {
        Some(format!("{}:{}:{}", meta.len(), mtime.0, mtime.1))
    }
}

fn strip_git_trailing_newlines(s: &str) -> &str {
    s.trim_end_matches(['\r', '\n'])
}

fn resolve_git_dir_for_root(root: &Path) -> Option<std::path::PathBuf> {
    let dot_git = root.join(".git");
    let meta = std::fs::symlink_metadata(&dot_git).ok()?;
    if meta.file_type().is_symlink() {
        return None;
    }
    if meta.is_dir() {
        return Some(dot_git);
    }
    if meta.is_file() {
        let BoundedRead::Ok(raw) = read_bounded_regular_file(&dot_git, MAX_GITFILE_BYTES) else {
            return None;
        };
        // Match Git's `read_gitfile_gently`: require the exact `"gitdir: "` prefix and strip
        // only trailing CR/LF bytes so leading and trailing spaces in directory names are preserved.
        let rest = strip_git_trailing_newlines(raw.strip_prefix("gitdir: ")?);
        if rest.is_empty() || rest.contains('\0') || rest.contains(['\r', '\n']) {
            return None;
        }
        let target = Path::new(rest);
        let resolved = if target.is_absolute() {
            target.to_path_buf()
        } else {
            root.join(target)
        };
        if !resolved.is_dir() {
            return None;
        }
        return Some(resolved);
    }
    None
}

/// Resolution outcome for `GitProbeCache`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorktreeCacheKey {
    /// Directory is outside any Git worktree; skip probing.
    NotInRepo,
    /// Metadata is ambiguous, overridden, or unsafe to read in-process; probe Git directly
    /// without reading or populating the shared cache.
    BypassCache,
    /// Validated worktree + config-stamp key eligible for short-TTL deduplication.
    Key(String),
}

impl From<Option<String>> for WorktreeCacheKey {
    fn from(value: Option<String>) -> Self {
        match value {
            Some(key) => Self::Key(key),
            None => Self::NotInRepo,
        }
    }
}

/// Cache key for `GitProbeCache`: the worktree root plus stat stamps for local `config`,
/// per-worktree `config.worktree`, and common `config` (when `commondir` is present), so toggling
/// `core.bare = true` or other repo/worktree config edits invalidates a warm cache entry without
/// spawning a `git` subprocess on cache hits.
pub fn worktree_cache_key(cwd: &str) -> WorktreeCacheKey {
    let Some(root) = worktree_root(cwd) else {
        return WorktreeCacheKey::NotInRepo;
    };
    if GIT_DISCOVERY_ENVS
        .iter()
        .any(|k| std::env::var_os(k).is_some())
    {
        return WorktreeCacheKey::BypassCache;
    }
    let Some(git_dir) = resolve_git_dir_for_root(Path::new(&root)) else {
        return WorktreeCacheKey::BypassCache;
    };
    let local_cfg = file_stat_stamp(&git_dir.join("config")).unwrap_or_else(|| "-".to_owned());
    let worktree_cfg =
        file_stat_stamp(&git_dir.join("config.worktree")).unwrap_or_else(|| "-".to_owned());
    let common_cfg = match read_bounded_regular_file(&git_dir.join("commondir"), MAX_COMMONDIR_BYTES)
    {
        BoundedRead::Missing => "-".to_owned(),
        BoundedRead::Unsafe => return WorktreeCacheKey::BypassCache,
        BoundedRead::Ok(common_raw) => {
            // Match Git's `get_common_dir_noenv`: strip all trailing CR/LF bytes while preserving
            // leading and trailing spaces in directory names.
            let common_rel = strip_git_trailing_newlines(&common_raw);
            if common_rel.is_empty() || common_rel.contains('\0') {
                return WorktreeCacheKey::BypassCache;
            }
            let common_dir = if Path::new(common_rel).is_absolute() {
                std::path::PathBuf::from(common_rel)
            } else {
                git_dir.join(common_rel)
            };
            if !common_dir.is_dir() {
                return WorktreeCacheKey::BypassCache;
            }
            file_stat_stamp(&common_dir.join("config")).unwrap_or_else(|| "-".to_owned())
        }
    };
    WorktreeCacheKey::Key(format!(
        "{root}\0c:{local_cfg}\0w:{worktree_cfg}\0m:{common_cfg}"
    ))
}

/// Repository status of `cwd`, or `None` when it isn't inside a work tree (or git is missing).
pub fn probe(cwd: &str) -> Option<GitInfo> {
    if !Path::new(cwd).is_dir() {
        return None;
    }
    let (root, branch, has_head) = probe_repo_and_branch(cwd)?;
    let (mut added, mut removed) = (0u32, 0u32);
    if has_head {
        // Diffing the work tree runs the clean filter of files whose attributes name one; a
        // repository that defines local/worktree filter drivers, includes, or worktreeConfig gets
        // no counts. Reading config runs nothing.
        let own_filters = repo_has_unsafe_filters(&root);
        let numstat = (!own_filters)
            .then(|| {
                git(
                    &root,
                    &[
                        "diff",
                        "--numstat",
                        "--no-ext-diff",
                        "--no-textconv",
                        "HEAD",
                    ],
                )
            })
            .flatten();
        if let Some(numstat) = numstat {
            for line in numstat.lines() {
                let mut f = line.split('\t');
                // Binary files show "-".
                added += f.next().and_then(|n| n.parse::<u32>().ok()).unwrap_or(0);
                removed += f.next().and_then(|n| n.parse::<u32>().ok()).unwrap_or(0);
            }
        }
    }
    Some(GitInfo {
        root,
        branch,
        added,
        removed,
    })
}

fn resolve_repo_and_branch(cwd: &str) -> Result<(String, String, bool), String> {
    if !Path::new(cwd).is_dir() {
        return Err("The pane's working directory does not exist.".into());
    }
    let (root, mut branch, has_head) =
        probe_repo_and_branch(cwd).ok_or_else(|| "Not inside a git repository.".to_owned())?;
    if !has_head || branch.is_empty() {
        // Unborn repo (no commits yet): read symbolic HEAD name if present.
        branch = git(&root, &["symbolic-ref", "--short", "HEAD"])
            .map(|s| s.trim().to_owned())
            .unwrap_or_else(|| "HEAD".into());
    }
    Ok((root, branch, has_head))
}

fn validate_commit_ref(rev: Option<&str>) -> Result<String, String> {
    let Some(raw) = rev else {
        return Ok("HEAD".to_owned());
    };
    Ok(thurm_proto::validate_commit_ref(raw)
        .map_err(str::to_owned)?
        .unwrap_or_else(|| "HEAD".to_owned()))
}

/// Bounded working-tree diff (tracked changes vs HEAD plus untracked text files) for `cwd`,
/// using the same non-executing git flags as [`probe`].
pub fn diff(cwd: &str) -> Result<GitDiff, String> {
    diff_scoped(cwd, GitDiffScope::Working)
}

/// Bounded diff for `cwd` restricted to `scope`, using the same non-executing git flags and
/// untrusted-repo safety checks as [`diff`].
pub fn diff_scoped(cwd: &str, scope: GitDiffScope) -> Result<GitDiff, String> {
    if let GitDiffScope::Commit { ref rev } = scope {
        validate_commit_ref(rev.as_deref())?;
    }

    let (root, branch, has_head) = resolve_repo_and_branch(cwd)?;

    if repo_has_unsafe_filters(&root) {
        return Ok(GitDiff {
            root,
            branch,
            files: Vec::new(),
            truncated: true,
        });
    }

    let mut files = Vec::new();
    let mut total_bytes = 0usize;
    let mut truncated = false;

    let include_untracked = matches!(scope, GitDiffScope::Working | GitDiffScope::Unstaged);
    let (unmerged, unmerged_capped) = if include_untracked {
        unmerged_paths(&root)
    } else {
        (HashSet::new(), false)
    };
    if unmerged_capped {
        truncated = true;
    }

    let commit_oid = if let GitDiffScope::Commit { ref rev } = scope {
        if !has_head {
            return Err("Unknown commit reference.".into());
        }
        let target = validate_commit_ref(rev.as_deref())?;
        let spec = format!("{target}^{{commit}}");
        let oid = git(
            &root,
            &[
                "rev-parse",
                "--verify",
                "--quiet",
                "--end-of-options",
                &spec,
            ],
        )
        .map(|s| s.trim().to_owned())
        .filter(|s| (40..=64).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or_else(|| "Unknown commit reference.".to_owned())?;
        Some(oid)
    } else {
        None
    };

    // Pre-flight `--numstat -z` so huge lockfiles or generated files are excluded from the
    // unified `git diff` invocation via pathspecs rather than streaming megabytes over the pipe.
    let mut excluded_specs: Vec<String> = Vec::new();
    let mut oversized_files: Vec<GitDiffFile> = Vec::new();
    let numstat_args: Vec<&str> = match (&scope, commit_oid.as_deref()) {
        (GitDiffScope::Working, _) if has_head => vec![
            "diff",
            "--numstat",
            "-z",
            "--no-ext-diff",
            "--no-textconv",
            "-M",
            "HEAD",
        ],
        (GitDiffScope::Working, _) => vec![
            "diff",
            "--cached",
            "--numstat",
            "-z",
            "--no-ext-diff",
            "--no-textconv",
            "-M",
        ],
        (GitDiffScope::Staged, _) if has_head => vec![
            "diff",
            "--cached",
            "--numstat",
            "-z",
            "--no-ext-diff",
            "--no-textconv",
            "-M",
            "HEAD",
        ],
        (GitDiffScope::Staged, _) => vec![
            "diff",
            "--cached",
            "--numstat",
            "-z",
            "--no-ext-diff",
            "--no-textconv",
            "-M",
        ],
        (GitDiffScope::Unstaged, _) => vec![
            "diff",
            "--numstat",
            "-z",
            "--no-ext-diff",
            "--no-textconv",
            "-M",
        ],
        (GitDiffScope::Commit { .. }, Some(oid)) => vec![
            "show",
            "--format=",
            "--first-parent",
            "--numstat",
            "-z",
            "--no-ext-diff",
            "--no-textconv",
            "-M",
            oid,
        ],
        (GitDiffScope::Commit { .. }, None) => unreachable!(),
    };
    if let Some((code, numstat_raw, numstat_capped)) =
        run_git_bounded(&root, &numstat_args, MAX_RAW_DIFF_BYTES)
        && (code == Some(0) || numstat_capped)
    {
        let numstat_slice = if numstat_capped {
            truncated = true;
            trim_incomplete_nul_record(&numstat_raw)
        } else {
            &numstat_raw
        };
        for entry in parse_numstat_z(numstat_slice) {
            if entry.added.saturating_add(entry.removed) > MAX_NUMSTAT_LINES_PER_FILE {
                truncated = true;
                excluded_specs.push(format!(":(exclude,literal){}", entry.path));
                if let Some(old) = &entry.old_path {
                    excluded_specs.push(format!(":(exclude,literal){old}"));
                }
                let status = if unmerged.contains(&entry.path) {
                    GitFileStatus::Unmerged
                } else if entry.old_path.is_some() {
                    GitFileStatus::Renamed
                } else {
                    GitFileStatus::Modified
                };
                oversized_files.push(GitDiffFile {
                    path: entry.path,
                    old_path: entry.old_path,
                    status,
                    added: entry.added,
                    removed: entry.removed,
                    patch: String::new(),
                    binary: entry.binary,
                    truncated: true,
                });
            }
        }
    }

    let mut diff_args: Vec<&str> = match (&scope, commit_oid.as_deref()) {
        (GitDiffScope::Working, _) if has_head => vec![
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            "-M",
            "-U3",
            "HEAD",
        ],
        (GitDiffScope::Working, _) => vec![
            "diff",
            "--cached",
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            "-M",
            "-U3",
        ],
        (GitDiffScope::Staged, _) if has_head => vec![
            "diff",
            "--cached",
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            "-M",
            "-U3",
            "HEAD",
        ],
        (GitDiffScope::Staged, _) => vec![
            "diff",
            "--cached",
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            "-M",
            "-U3",
        ],
        (GitDiffScope::Unstaged, _) => vec![
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            "-M",
            "-U3",
        ],
        (GitDiffScope::Commit { .. }, Some(oid)) => vec![
            "show",
            "--format=",
            "--first-parent",
            "-p",
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            "-M",
            "-U3",
            oid,
        ],
        (GitDiffScope::Commit { .. }, None) => unreachable!(),
    };
    if !excluded_specs.is_empty() {
        diff_args.push("--");
        diff_args.push(".");
        for spec in &excluded_specs {
            diff_args.push(spec.as_str());
        }
    }

    if let Some((code, raw, capped)) = run_git_bounded(&root, &diff_args, MAX_RAW_DIFF_BYTES)
        && (code == Some(0) || capped)
    {
        let diff_slice = if capped {
            truncated = true;
            raw.rfind('\n').map_or("", |pos| &raw[..pos])
        } else {
            &raw
        };
        parse_unified_diff(
            diff_slice,
            &unmerged,
            &mut files,
            &mut total_bytes,
            &mut truncated,
        );
    }

    for entry in oversized_files {
        if files.len() >= MAX_DIFF_FILES {
            truncated = true;
            break;
        }
        if !files.iter().any(|f| f.path == entry.path) {
            files.push(entry);
        }
    }

    if include_untracked {
        // Ensure every conflicted path from `git status` appears even if `git diff` omitted it.
        let mut unmerged_sorted: Vec<&str> = unmerged.iter().map(String::as_str).collect();
        unmerged_sorted.sort_unstable();
        for path in unmerged_sorted {
            if files.len() >= MAX_DIFF_FILES {
                truncated = true;
                break;
            }
            if !files.iter().any(|f| f.path == path) {
                files.push(GitDiffFile {
                    path: path.to_owned(),
                    old_path: None,
                    status: GitFileStatus::Unmerged,
                    added: 0,
                    removed: 0,
                    patch: String::new(),
                    binary: false,
                    truncated: false,
                });
            }
        }

        if let Some((code, untracked, capped)) = run_git_bounded(
            &root,
            &["ls-files", "--others", "--exclude-standard", "-z"],
            MAX_RAW_DIFF_BYTES,
        ) && (code == Some(0) || capped)
        {
            let untracked_slice = if capped {
                truncated = true;
                trim_incomplete_nul_record(&untracked)
            } else {
                &untracked
            };
            for rel in untracked_slice.split('\0').filter(|s| !s.is_empty()) {
                if files.len() >= MAX_DIFF_FILES {
                    truncated = true;
                    break;
                }
                if files.iter().any(|f| f.path == rel) {
                    continue;
                }
                let entry =
                    untracked_file_diff(Path::new(&root), rel, &mut total_bytes, &mut truncated);
                files.push(entry);
            }
        }
    }

    Ok(GitDiff {
        root,
        branch,
        files,
        truncated,
    })
}

/// Recent commits on `HEAD` for `cwd`, bounded to `limit.clamp(1, 50)`.
pub fn commits(cwd: &str, limit: u32) -> Result<Vec<GitCommitInfo>, String> {
    let (root, _branch, has_head) = resolve_repo_and_branch(cwd)?;
    if !has_head {
        return Ok(Vec::new());
    }
    let count = limit.clamp(1, 50).to_string();
    let Some((code, raw, capped)) = run_git_bounded(
        &root,
        &[
            "log",
            "-n",
            &count,
            "--format=%H%x1f%h%x1f%s%x1f%an%x1f%ct%x1e",
            "HEAD",
        ],
        MAX_RAW_DIFF_BYTES,
    ) else {
        return Err("Failed to read commit history.".into());
    };
    if code != Some(0) && !capped {
        return Err("Failed to read commit history.".into());
    }
    let slice = if capped {
        match raw.rfind('\x1e') {
            Some(pos) => &raw[..pos],
            None => "",
        }
    } else {
        &raw
    };
    let mut out = Vec::new();
    for rec in slice.split('\x1e') {
        let rec = rec.trim_matches(|c| c == '\n' || c == '\r');
        if rec.is_empty() {
            continue;
        }
        let mut fields = rec.splitn(5, '\x1f');
        let (Some(oid), Some(short_oid), Some(summary), Some(author), Some(ts)) = (
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
        ) else {
            continue;
        };
        if oid.is_empty() {
            continue;
        }
        out.push(GitCommitInfo {
            oid: oid.to_owned(),
            short_oid: short_oid.to_owned(),
            summary: summary.to_owned(),
            author: author.to_owned(),
            timestamp: ts.trim().parse::<u64>().unwrap_or(0),
        });
    }
    Ok(out)
}

struct NumstatEntry {
    path: String,
    old_path: Option<String>,
    added: u32,
    removed: u32,
    binary: bool,
}

fn parse_numstat_z(raw: &str) -> Vec<NumstatEntry> {
    let mut out = Vec::new();
    let mut parts = raw.split('\0');
    while let Some(head) = parts.next() {
        if head.is_empty() {
            continue;
        }
        let mut fields = head.splitn(3, '\t');
        let Some(a_str) = fields.next() else {
            continue;
        };
        let Some(r_str) = fields.next() else {
            continue;
        };
        let Some(path_part) = fields.next() else {
            continue;
        };
        let binary = a_str == "-" && r_str == "-";
        let added = a_str.parse::<u32>().unwrap_or(0);
        let removed = r_str.parse::<u32>().unwrap_or(0);
        let (old_path, path) = if path_part.is_empty() {
            // `-z` rename/copy format: `<added>\t<removed>\t\0<old>\0<new>\0`.
            let Some(old) = parts.next() else { break };
            let Some(new) = parts.next() else { break };
            (Some(old.to_owned()), new.to_owned())
        } else {
            (None, path_part.to_owned())
        };
        if !path.is_empty() {
            out.push(NumstatEntry {
                path,
                old_path,
                added,
                removed,
                binary,
            });
        }
    }
    out
}

const UNSAFE_CONFIG_PROBE_ARGS: &[&str] = &[
    "config",
    "--includes",
    "--show-scope",
    "-z",
    "--get-regexp",
    r"^(filter\..*\.(clean|smudge|process)|include\..*|includeif\..*|extensions\.worktreeconfig|core\.attributesfile|core\.hookspath)$",
];

const UNSAFE_CONFIG_PROBE_ENV: &[(&str, &str)] = &[
    ("GIT_CONFIG_NOSYSTEM", "1"),
    ("GIT_CONFIG_GLOBAL", "/dev/null"),
];

const UNSAFE_CONFIG_PROBE_REMOVE_ENV: &[&str] = &[
    "GIT_CONFIG",
    "GIT_CONFIG_SYSTEM",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
];

/// Returns `true` when `dir`'s repo-local or worktree config defines filter drivers, includes,
/// worktreeConfig, attributesFile, or hooksPath (or when config inspection fails — fail closed).
/// System and global config files are suppressed during the probe so Apple's Xcode `gitconfig`
/// (which reports under scope `unknown`) and user-wide configs do not cause false positives.
pub(crate) fn repo_has_unsafe_filters(dir: &str) -> bool {
    repo_has_unsafe_filters_with_git(thurm_config::resolved_git().as_os_str(), dir)
}

fn repo_has_unsafe_filters_with_git(git_bin: &std::ffi::OsStr, dir: &str) -> bool {
    let Some((code, out, _)) = run_git_bounded_with_git_and_env(
        git_bin,
        dir,
        UNSAFE_CONFIG_PROBE_ARGS,
        UNSAFE_CONFIG_PROBE_ENV,
        UNSAFE_CONFIG_PROBE_REMOVE_ENV,
        usize::MAX,
    ) else {
        return true;
    };
    config_output_is_unsafe(code, &out)
}

fn config_output_is_unsafe(code: Option<i32>, out: &str) -> bool {
    match code {
        Some(1) => false,
        Some(0) => {
            // Each `-z --show-scope` record is `<scope>\0<key>[\n<value>]\0`.
            let Some(body) = out.strip_suffix('\0') else {
                return true;
            };
            if body.is_empty() {
                return true;
            }
            let mut parts = body.split('\0');
            while let Some(scope) = parts.next() {
                let Some(key_val) = parts.next() else {
                    return true;
                };
                if scope.is_empty() || key_val.is_empty() {
                    return true;
                }
                if !matches!(scope, "global" | "system") {
                    return true;
                }
            }
            false
        }
        _ => true,
    }
}

fn trim_incomplete_nul_record(raw: &str) -> &str {
    match raw.rfind('\0') {
        Some(pos) => &raw[..pos],
        None => "",
    }
}

fn parse_unmerged_porcelain_z(raw: &str, capped: bool) -> HashSet<String> {
    let mut out = HashSet::new();
    let slice = if capped {
        trim_incomplete_nul_record(raw)
    } else {
        raw
    };
    let mut parts = slice.split('\0');
    while let Some(entry) = parts.next() {
        let bytes = entry.as_bytes();
        if bytes.len() < 4 || bytes[2] != b' ' {
            continue;
        }
        let (x, y) = (bytes[0], bytes[1]);
        let path = &entry[3..];
        if matches!(x, b'R' | b'C') || matches!(y, b'R' | b'C') {
            // Consume the second path emitted for renames/copies in porcelain `-z`.
            let _ = parts.next();
        }
        if matches!((x, y), (b'U', _) | (_, b'U') | (b'A', b'A') | (b'D', b'D')) {
            out.insert(path.to_owned());
        }
    }
    out
}

fn unmerged_paths(root: &str) -> (HashSet<String>, bool) {
    let Some((code, raw, capped)) = run_git_bounded(
        root,
        &["status", "--porcelain=v1", "-z"],
        MAX_RAW_DIFF_BYTES,
    ) else {
        return (HashSet::new(), false);
    };
    if code != Some(0) && !capped {
        return (HashSet::new(), false);
    }
    (parse_unmerged_porcelain_z(&raw, capped), capped)
}

fn parse_unified_diff(
    raw: &str,
    unmerged: &HashSet<String>,
    out: &mut Vec<GitDiffFile>,
    total_bytes: &mut usize,
    total_truncated: &mut bool,
) {
    let mut starts = Vec::new();
    let bytes = raw.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if (i == 0 || bytes[i - 1] == b'\n')
            && (raw[i..].starts_with("diff --git ")
                || raw[i..].starts_with("diff --cc ")
                || raw[i..].starts_with("diff --combined "))
        {
            starts.push(i);
        }
        match raw[i..].find('\n') {
            Some(nl) => i += nl + 1,
            None => break,
        }
    }

    for idx in 0..starts.len() {
        if out.len() >= MAX_DIFF_FILES {
            *total_truncated = true;
            break;
        }
        let chunk_start = starts[idx];
        let chunk_end = starts.get(idx + 1).copied().unwrap_or(raw.len());
        let chunk = &raw[chunk_start..chunk_end];
        if let Some(file) = parse_file_chunk(chunk, unmerged, total_bytes, total_truncated) {
            out.push(file);
        }
    }
}

fn parse_file_chunk(
    chunk: &str,
    unmerged: &HashSet<String>,
    total_bytes: &mut usize,
    total_truncated: &mut bool,
) -> Option<GitDiffFile> {
    let mut lines = chunk.lines();
    let header = lines.next()?;
    let is_combined = header.starts_with("diff --cc ") || header.starts_with("diff --combined ");
    let (hdr_old, hdr_new) = if let Some(path) = header
        .strip_prefix("diff --cc ")
        .or_else(|| header.strip_prefix("diff --combined "))
    {
        let p = unquote_git_path(path);
        (Some(p.clone()), Some(p))
    } else {
        parse_diff_git_header(header)
    };

    let mut status = if is_combined {
        GitFileStatus::Unmerged
    } else {
        GitFileStatus::Modified
    };
    let mut old_path: Option<String> = None;
    let mut new_path: Option<String> = None;
    let mut old_mode: Option<&str> = None;
    let mut new_mode: Option<&str> = None;
    let mut binary = false;
    let mut added = 0u32;
    let mut removed = 0u32;
    let mut in_hunk = false;
    let mut patch_start: Option<usize> = None;

    let mut offset = header.len();
    if chunk.as_bytes().get(offset) == Some(&b'\n') {
        offset += 1;
    }

    for line in lines {
        if !in_hunk {
            if line.starts_with("new file mode ") {
                status = GitFileStatus::Added;
            } else if line.starts_with("deleted file mode ") {
                status = GitFileStatus::Deleted;
            } else if let Some(m) = line.strip_prefix("old mode ") {
                old_mode = Some(m.trim());
            } else if let Some(m) = line.strip_prefix("new mode ") {
                new_mode = Some(m.trim());
            } else if let Some(from) = line.strip_prefix("rename from ") {
                status = GitFileStatus::Renamed;
                old_path = Some(unquote_git_path(from));
            } else if let Some(to) = line.strip_prefix("rename to ") {
                status = GitFileStatus::Renamed;
                new_path = Some(unquote_git_path(to));
            } else if let Some(from) = line.strip_prefix("copy from ") {
                status = GitFileStatus::Copied;
                old_path = Some(unquote_git_path(from));
            } else if let Some(to) = line.strip_prefix("copy to ") {
                status = GitFileStatus::Copied;
                new_path = Some(unquote_git_path(to));
            } else if let Some(p) = line.strip_prefix("--- ") {
                if p != "/dev/null" {
                    let clean = unquote_git_path(p);
                    old_path.get_or_insert_with(|| {
                        clean.strip_prefix("a/").unwrap_or(&clean).to_owned()
                    });
                }
            } else if let Some(p) = line.strip_prefix("+++ ") {
                if p != "/dev/null" {
                    let clean = unquote_git_path(p);
                    new_path.get_or_insert_with(|| {
                        clean.strip_prefix("b/").unwrap_or(&clean).to_owned()
                    });
                }
            } else if line.starts_with("Binary files ") || line == "GIT binary patch" {
                binary = true;
            } else if line.starts_with("@@ ") || line.starts_with("@@@ ") {
                in_hunk = true;
                patch_start = Some(offset);
            }
        } else if line.starts_with('+') {
            added += 1;
        } else if line.starts_with('-') {
            removed += 1;
        }
        offset += line.len();
        if chunk.as_bytes().get(offset) == Some(&b'\n') {
            offset += 1;
        }
    }

    if status == GitFileStatus::Modified
        && let (Some(om), Some(nm)) = (old_mode, new_mode)
        && om.get(..2) != nm.get(..2)
    {
        status = GitFileStatus::TypeChanged;
    }

    let path = match status {
        GitFileStatus::Deleted => old_path.clone().or(hdr_old.clone()).unwrap_or_default(),
        _ => new_path
            .or(hdr_new)
            .or_else(|| old_path.clone())
            .unwrap_or_default(),
    };
    if path.is_empty() {
        return None;
    }
    if unmerged.contains(&path) {
        status = GitFileStatus::Unmerged;
    }
    let old_path = if matches!(status, GitFileStatus::Renamed | GitFileStatus::Copied) {
        old_path.or(hdr_old).filter(|p| p != &path)
    } else {
        None
    };

    let mut file_truncated = false;
    let patch = if binary {
        String::new()
    } else if let Some(start) = patch_start {
        let raw_patch = chunk[start..].trim_end_matches('\n');
        let remaining = MAX_TOTAL_PATCH_BYTES.saturating_sub(*total_bytes);
        let budget = remaining.min(MAX_FILE_PATCH_BYTES);
        if raw_patch.len() <= budget {
            *total_bytes += raw_patch.len();
            raw_patch.to_owned()
        } else {
            file_truncated = true;
            if raw_patch.len() > remaining {
                *total_truncated = true;
            }
            let mut end = budget;
            while end > 0 && !raw_patch.is_char_boundary(end) {
                end -= 1;
            }
            // Prefer cutting on a line boundary so hunks stay clean.
            if let Some(nl) = raw_patch[..end].rfind('\n') {
                end = nl;
            }
            *total_bytes += end;
            raw_patch[..end].to_owned()
        }
    } else {
        String::new()
    };

    Some(GitDiffFile {
        path,
        old_path,
        status,
        added,
        removed,
        patch,
        binary,
        truncated: file_truncated,
    })
}

fn split_diff_git_tokens(rest: &str) -> Option<(&str, &str)> {
    if rest.starts_with('"') {
        let bytes = rest.as_bytes();
        let mut i = 1;
        while i < bytes.len() {
            match bytes[i] {
                b'\\' => i += 2,
                b'"' => {
                    let first = &rest[..=i];
                    let second = rest[i + 1..].strip_prefix(' ')?.trim_start();
                    return (!second.is_empty()).then_some((first, second));
                }
                _ => i += 1,
            }
        }
        return None;
    }
    if rest.ends_with('"')
        && let Some(q) = rest.find('"')
        && let Some(before) = rest[..q].strip_suffix(' ')
    {
        return Some((before, &rest[q..]));
    }
    // Unquoted `a/<old> b/<new>`: when old == new, splitting at midpoint preserves paths
    // containing `" b/"`.
    if rest.len() % 2 == 1 {
        let mid = rest.len() / 2;
        if rest.as_bytes().get(mid) == Some(&b' ') {
            let (left, right) = (&rest[..mid], &rest[mid + 1..]);
            if let (Some(a), Some(b)) = (left.strip_prefix("a/"), right.strip_prefix("b/"))
                && a == b
            {
                return Some((left, right));
            }
        }
    }
    rest.find(" b/").map(|idx| (&rest[..idx], &rest[idx + 1..]))
}

fn parse_diff_git_header(header: &str) -> (Option<String>, Option<String>) {
    let rest = header.strip_prefix("diff --git ").unwrap_or(header);
    let Some((raw_old, raw_new)) = split_diff_git_tokens(rest) else {
        return (None, None);
    };
    let old = unquote_git_path(raw_old);
    let new = unquote_git_path(raw_new);
    let old = old.strip_prefix("a/").unwrap_or(&old).to_owned();
    let new = new.strip_prefix("b/").unwrap_or(&new).to_owned();
    (Some(old), Some(new))
}

fn unquote_git_path(s: &str) -> String {
    let s = s.trim();
    if !(s.len() >= 2 && s.starts_with('"') && s.ends_with('"')) {
        return s.to_owned();
    }
    let bytes = &s.as_bytes()[1..s.len() - 1];
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            if i + 1 >= bytes.len() {
                out.push(b'\\');
                break;
            }
            match bytes[i + 1] {
                b'\\' => {
                    out.push(b'\\');
                    i += 2;
                }
                b'"' => {
                    out.push(b'"');
                    i += 2;
                }
                b'a' => {
                    out.push(0x07);
                    i += 2;
                }
                b'b' => {
                    out.push(0x08);
                    i += 2;
                }
                b'f' => {
                    out.push(0x0c);
                    i += 2;
                }
                b'n' => {
                    out.push(b'\n');
                    i += 2;
                }
                b'r' => {
                    out.push(b'\r');
                    i += 2;
                }
                b't' => {
                    out.push(b'\t');
                    i += 2;
                }
                b'v' => {
                    out.push(0x0b);
                    i += 2;
                }
                b'0'..=b'3'
                    if i + 3 < bytes.len()
                        && (b'0'..=b'7').contains(&bytes[i + 2])
                        && (b'0'..=b'7').contains(&bytes[i + 3]) =>
                {
                    let b = ((bytes[i + 1] - b'0') << 6)
                        | ((bytes[i + 2] - b'0') << 3)
                        | (bytes[i + 3] - b'0');
                    out.push(b);
                    i += 4;
                }
                other => {
                    out.push(b'\\');
                    out.push(other);
                    i += 2;
                }
            }
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn untracked_file_diff(
    root: &Path,
    rel: &str,
    total_bytes: &mut usize,
    total_truncated: &mut bool,
) -> GitDiffFile {
    let full = root.join(rel);
    let Ok(meta) = std::fs::symlink_metadata(&full) else {
        return GitDiffFile {
            path: rel.to_owned(),
            old_path: None,
            status: GitFileStatus::Untracked,
            added: 0,
            removed: 0,
            patch: String::new(),
            binary: false,
            truncated: false,
        };
    };
    if !meta.file_type().is_file() {
        return GitDiffFile {
            path: rel.to_owned(),
            old_path: None,
            status: GitFileStatus::Untracked,
            added: 0,
            removed: 0,
            patch: String::new(),
            binary: false,
            truncated: false,
        };
    }
    let too_big = meta.len() > MAX_UNTRACKED_FILE_BYTES;
    let Ok(f) = std::fs::File::open(&full) else {
        return GitDiffFile {
            path: rel.to_owned(),
            old_path: None,
            status: GitFileStatus::Untracked,
            added: 0,
            removed: 0,
            patch: String::new(),
            binary: false,
            truncated: too_big,
        };
    };
    use std::io::Read;
    let mut buf = Vec::new();
    let _ = f.take(MAX_UNTRACKED_FILE_BYTES).read_to_end(&mut buf);
    if buf.contains(&0) {
        return GitDiffFile {
            path: rel.to_owned(),
            old_path: None,
            status: GitFileStatus::Untracked,
            added: 0,
            removed: 0,
            patch: String::new(),
            binary: true,
            truncated: false,
        };
    }
    let text = String::from_utf8_lossy(&buf);
    let lines: Vec<&str> = text.lines().collect();
    let added = lines.len() as u32;
    let mut synth = format!("@@ -0,0 +1,{added} @@\n");
    for line in lines {
        synth.push('+');
        synth.push_str(line);
        synth.push('\n');
    }
    let synth = synth.trim_end_matches('\n');
    let remaining = MAX_TOTAL_PATCH_BYTES.saturating_sub(*total_bytes);
    let budget = remaining.min(MAX_FILE_PATCH_BYTES);
    let mut file_truncated = too_big;
    let patch = if synth.len() <= budget {
        *total_bytes += synth.len();
        synth.to_owned()
    } else {
        file_truncated = true;
        if synth.len() > remaining {
            *total_truncated = true;
        }
        let mut end = budget;
        while end > 0 && !synth.is_char_boundary(end) {
            end -= 1;
        }
        if let Some(nl) = synth[..end].rfind('\n') {
            end = nl;
        }
        *total_bytes += end;
        synth[..end].to_owned()
    };

    GitDiffFile {
        path: rel.to_owned(),
        old_path: None,
        status: GitFileStatus::Untracked,
        added,
        removed: 0,
        patch,
        binary: false,
        truncated: file_truncated,
    }
}

/// Output of a successful git command.
fn git(dir: &str, args: &[&str]) -> Option<String> {
    match run_git(dir, args)? {
        (Some(0), out) => Some(out),
        _ => None,
    }
}

/// Exit status and output of a git command; `None` when it didn't start or timed out.
fn run_git(dir: &str, args: &[&str]) -> Option<(Option<i32>, String)> {
    run_git_bounded(dir, args, usize::MAX).map(|(code, out, _)| (code, out))
}

/// Exit status, bounded stdout, and `capped` flag (`true` when output exceeded `max_bytes`
/// and reading stopped early so huge diffs never allocate unbounded memory).
fn run_git_bounded(
    dir: &str,
    args: &[&str],
    max_bytes: usize,
) -> Option<(Option<i32>, String, bool)> {
    run_git_bounded_with_git_and_env(
        thurm_config::resolved_git().as_os_str(),
        dir,
        args,
        &[],
        &[],
        max_bytes,
    )
}

fn run_git_bounded_with_git_and_env(
    git_bin: &std::ffi::OsStr,
    dir: &str,
    args: &[&str],
    extra_env: &[(&str, &str)],
    remove_env: &[&str],
    max_bytes: usize,
) -> Option<(Option<i32>, String, bool)> {
    run_git_bounded_with_git_env_and_timeout(
        git_bin, dir, args, extra_env, remove_env, max_bytes, TIMEOUT,
    )
}

fn run_git_bounded_with_git_env_and_timeout(
    git_bin: &std::ffi::OsStr,
    dir: &str,
    args: &[&str],
    extra_env: &[(&str, &str)],
    remove_env: &[&str],
    max_bytes: usize,
    timeout: Duration,
) -> Option<(Option<i32>, String, bool)> {
    use std::io::Read;

    let mut cmd = Command::new(git_bin);
    thurm_config::configure_command_path(&mut cmd);
    cmd.arg("-C")
        .arg(dir)
        // A repository's config must not make the probe run programs.
        .args([
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.untrackedCache=false",
            "-c",
            "core.quotepath=false",
        ])
        .args(args)
        // Never take the index lock (a probe must not get in the way of the user's git).
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    for k in remove_env {
        cmd.env_remove(k);
    }
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    let mut child = crate::pty::spawn_locked(&mut cmd).ok()?;
    let stdout = child.stdout.take()?;
    let (done_tx, done_rx) = crossbeam_channel::bounded::<(Vec<u8>, bool)>(1);
    let Ok(reader) = std::thread::Builder::new()
        .name("thurm-git-read".into())
        .spawn(move || {
            let mut out = Vec::new();
            let capped = if max_bytes == usize::MAX {
                let mut stdout = stdout;
                let _ = stdout.read_to_end(&mut out);
                drop(stdout);
                false
            } else {
                let read_limit = (max_bytes as u64).saturating_add(1);
                let _ = stdout.take(read_limit).read_to_end(&mut out);
                if out.len() > max_bytes {
                    out.truncate(max_bytes);
                    true
                } else {
                    false
                }
            };
            let _ = done_tx.send((out, capped));
        })
    else {
        let _ = child.kill();
        let _ = child.wait();
        return None;
    };
    let deadline = Instant::now() + timeout;
    // Wait directly on stdout EOF or cap hit instead of polling with 10 ms sleeps.
    let (out, capped) = match done_rx.recv_deadline(deadline) {
        Ok(res) => res,
        Err(_) => {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
    };
    let status = if capped {
        let _ = child.kill();
        match child.wait() {
            Ok(status) => status,
            Err(_) => return None,
        }
    } else {
        let mut backoff = Duration::from_micros(200);
        loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {
                    let now = Instant::now();
                    if now >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        return None;
                    }
                    std::thread::sleep(backoff.min(deadline - now));
                    backoff = (backoff * 2).min(Duration::from_millis(10));
                }
                Err(_) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
            }
        }
    };
    let _ = reader.join();
    Some((
        status.code(),
        String::from_utf8_lossy(&out).into_owned(),
        capped,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(dir: &Path, args: &[&str]) {
        let ok = crate::pty::spawn_locked(
            Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@t")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@t")
                .stdout(Stdio::null())
                .stderr(Stdio::null()),
        )
        .unwrap()
        .wait()
        .unwrap()
        .success();
        assert!(ok, "git {args:?}");
    }

    #[test]
    fn branch_and_diff_counts() {
        let dir = std::env::temp_dir().join(format!("thurm-git-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        run(&dir, &["init", "-q", "-b", "main"]);
        std::fs::write(dir.join("a.txt"), "1\n2\n3\n").unwrap();
        run(&dir, &["add", "."]);
        run(&dir, &["commit", "-q", "-m", "init"]);
        std::fs::write(dir.join("a.txt"), "1\nchanged\n3\n4\n5\n").unwrap();

        let g = probe(dir.join("sub").to_str().unwrap()).expect("inside a repo");
        assert_eq!(
            Path::new(&g.root).canonicalize().unwrap(),
            dir.canonicalize().unwrap()
        );
        assert_eq!(g.branch, "main");
        assert_eq!((g.added, g.removed), (3, 1));
        assert!(probe("/").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn repository_config_runs_no_programs() {
        let dir = std::env::temp_dir().join(format!("thurm-git-evil-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        run(&dir, &["init", "-q", "-b", "main"]);
        std::fs::write(dir.join("a.txt"), "1\n").unwrap();
        run(&dir, &["add", "."]);
        run(&dir, &["commit", "-q", "-m", "init"]);
        // What an extracted archive's .git/config could hold.
        let marker = dir.join("ran");
        let hook = format!("touch {}", marker.display());
        run(&dir, &["config", "core.fsmonitor", &hook]);
        run(&dir, &["config", "diff.external", &hook]);
        run(&dir, &["config", "filter.evil.clean", &hook]);
        std::fs::write(dir.join(".gitattributes"), "* filter=evil diff=evil\n").unwrap();
        run(&dir, &["config", "diff.evil.textconv", &hook]);
        std::fs::write(dir.join("a.txt"), "1\n2\n").unwrap();

        let g = probe(dir.to_str().unwrap()).expect("inside a repo");
        assert_eq!(g.branch, "main");
        // The repository's own filter driver means no counts, rather than running it.
        assert_eq!((g.added, g.removed), (0, 0));
        assert!(
            !marker.exists(),
            "the probe ran a program from the repository's config"
        );
        let d = diff(dir.to_str().unwrap()).expect("diff returns safely");
        assert!(d.truncated);
        assert!(d.files.is_empty());
        assert!(
            !marker.exists(),
            "diff ran a program from repository config"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn diff_reports_modified_renamed_deleted_and_untracked_files() {
        let dir = std::env::temp_dir().join(format!("thurm-git-diff-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        run(&dir, &["init", "-q", "-b", "main"]);
        std::fs::write(dir.join("keep.txt"), "one\ntwo\n").unwrap();
        std::fs::write(dir.join("drop.txt"), "bye\n").unwrap();
        std::fs::write(dir.join("move.txt"), "alpha\nbeta\ngamma\n").unwrap();
        run(&dir, &["add", "."]);
        run(&dir, &["commit", "-q", "-m", "init"]);

        std::fs::write(dir.join("keep.txt"), "one\nTWO\nthree\n").unwrap();
        std::fs::remove_file(dir.join("drop.txt")).unwrap();
        run(&dir, &["mv", "move.txt", "moved.txt"]);
        std::fs::write(dir.join("new.txt"), "hello\nworld\n").unwrap();
        std::fs::write(dir.join("bin.dat"), b"\x00\x01\x02\x03").unwrap();

        let d = diff(dir.to_str().unwrap()).expect("diff succeeds");
        assert_eq!(d.branch, "main");
        assert!(!d.truncated);
        let find = |p: &str| d.files.iter().find(|f| f.path == p).cloned();

        let keep = find("keep.txt").expect("modified");
        assert_eq!(keep.status, GitFileStatus::Modified);
        assert_eq!((keep.added, keep.removed), (2, 1));
        assert!(keep.patch.contains("+TWO"));

        let drop_f = find("drop.txt").expect("deleted");
        assert_eq!(drop_f.status, GitFileStatus::Deleted);
        assert_eq!(drop_f.removed, 1);

        let moved = find("moved.txt").expect("renamed");
        assert_eq!(moved.status, GitFileStatus::Renamed);
        assert_eq!(moved.old_path.as_deref(), Some("move.txt"));

        let new_f = find("new.txt").expect("untracked text");
        assert_eq!(new_f.status, GitFileStatus::Untracked);
        assert_eq!(new_f.added, 2);
        assert!(new_f.patch.contains("+hello"));

        let bin = find("bin.dat").expect("untracked binary");
        assert!(bin.binary);
        assert!(bin.patch.is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn diff_excludes_oversized_files_and_reports_unmerged_conflicts() {
        let dir = std::env::temp_dir().join(format!("thurm-git-edge-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        run(&dir, &["init", "-q", "-b", "main"]);
        std::fs::write(dir.join("conflict.txt"), "base\n").unwrap();
        std::fs::write(dir.join("big.lock"), "line 0\n").unwrap();
        std::fs::write(dir.join("small.txt"), "a\n").unwrap();
        run(&dir, &["add", "."]);
        run(&dir, &["commit", "-q", "-m", "base"]);

        run(&dir, &["checkout", "-q", "-b", "side"]);
        std::fs::write(dir.join("conflict.txt"), "side change\n").unwrap();
        run(&dir, &["commit", "-q", "-am", "side"]);

        run(&dir, &["checkout", "-q", "main"]);
        std::fs::write(dir.join("conflict.txt"), "main change\n").unwrap();
        run(&dir, &["commit", "-q", "-am", "main"]);

        // Trigger a merge conflict on `conflict.txt`.
        let status = crate::pty::spawn_locked(
            Command::new("git")
                .arg("-C")
                .arg(&dir)
                .args(["merge", "side"])
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@t")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@t")
                .stdout(Stdio::null())
                .stderr(Stdio::null()),
        )
        .unwrap()
        .wait()
        .unwrap();
        assert_eq!(status.code(), Some(1), "expected merge conflict");

        // Also modify a small file and write an oversized lockfile (> MAX_NUMSTAT_LINES_PER_FILE).
        std::fs::write(dir.join("small.txt"), "b\n").unwrap();
        let big: String = (0..2_500).map(|i| format!("entry-{i}\n")).collect();
        std::fs::write(dir.join("big.lock"), big).unwrap();

        let d = diff(dir.to_str().unwrap()).expect("diff succeeds");
        assert!(d.truncated);
        let find = |p: &str| d.files.iter().find(|f| f.path == p).cloned();

        let conflict = find("conflict.txt").expect("unmerged conflict reported");
        assert_eq!(conflict.status, GitFileStatus::Unmerged);

        let big_entry = find("big.lock").expect("oversized file reported as truncated summary");
        assert!(big_entry.truncated);
        assert!(big_entry.patch.is_empty());
        assert!(big_entry.added >= 2_499);

        let small = find("small.txt").expect("small file still has full patch");
        assert_eq!(small.status, GitFileStatus::Modified);
        assert!(small.patch.contains("+b"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn repo_config_include_includeif_worktree_attributes_and_hooks_block_filters() {
        let base = std::env::temp_dir().join(format!("thurm-git-bypass-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();

        let setup_repo = |name: &str| {
            let dir = base.join(name);
            std::fs::create_dir_all(&dir).unwrap();
            run(&dir, &["init", "-q", "-b", "main"]);
            std::fs::write(dir.join("a.txt"), "1\n").unwrap();
            std::fs::write(dir.join(".gitattributes"), "* filter=evil\n").unwrap();
            run(&dir, &["add", "."]);
            run(&dir, &["commit", "-q", "-m", "init"]);
            std::fs::write(dir.join("a.txt"), "1\n2\n").unwrap();
            dir
        };

        // 1. [include] pointing to an external config defining filter.evil.clean
        let inc_dir = setup_repo("include");
        let inc_marker = inc_dir.join("ran-include");
        let inc_cfg = inc_dir.join("evil.cfg");
        std::fs::write(
            &inc_cfg,
            format!(
                "[filter \"evil\"]\n\tclean = touch {}\n",
                inc_marker.display()
            ),
        )
        .unwrap();
        run(
            &inc_dir,
            &["config", "include.path", inc_cfg.to_str().unwrap()],
        );
        assert!(repo_has_unsafe_filters(inc_dir.to_str().unwrap()));
        let g = probe(inc_dir.to_str().unwrap()).unwrap();
        assert_eq!((g.added, g.removed), (0, 0));
        let d = diff(inc_dir.to_str().unwrap()).unwrap();
        assert!(d.truncated && d.files.is_empty());
        assert!(!inc_marker.exists(), "[include] filter ran!");

        // 2. [includeIf] defining filter.evil.clean
        let incif_dir = setup_repo("includeif");
        let incif_marker = incif_dir.join("ran-includeif");
        let incif_cfg = incif_dir.join("evil-if.cfg");
        std::fs::write(
            &incif_cfg,
            format!(
                "[filter \"evil\"]\n\tclean = touch {}\n",
                incif_marker.display()
            ),
        )
        .unwrap();
        let incif_canon = incif_dir.canonicalize().unwrap();
        let key = format!("includeIf.gitdir:{}/.path", incif_canon.display());
        run(&incif_dir, &["config", &key, incif_cfg.to_str().unwrap()]);
        assert!(repo_has_unsafe_filters(incif_dir.to_str().unwrap()));
        let g = probe(incif_dir.to_str().unwrap()).unwrap();
        assert_eq!((g.added, g.removed), (0, 0));
        let d = diff(incif_dir.to_str().unwrap()).unwrap();
        assert!(d.truncated && d.files.is_empty());
        assert!(!incif_marker.exists(), "[includeIf] filter ran!");

        // 3. extensions.worktreeConfig + .git/config.worktree
        let wt_dir = setup_repo("worktree");
        let wt_marker = wt_dir.join("ran-worktree");
        run(&wt_dir, &["config", "core.repositoryformatversion", "1"]);
        run(&wt_dir, &["config", "extensions.worktreeConfig", "true"]);
        std::fs::write(
            wt_dir.join(".git/config.worktree"),
            format!(
                "[filter \"evil\"]\n\tclean = touch {}\n",
                wt_marker.display()
            ),
        )
        .unwrap();
        assert!(repo_has_unsafe_filters(wt_dir.to_str().unwrap()));
        let g = probe(wt_dir.to_str().unwrap()).unwrap();
        assert_eq!((g.added, g.removed), (0, 0));
        let d = diff(wt_dir.to_str().unwrap()).unwrap();
        assert!(d.truncated && d.files.is_empty());
        assert!(!wt_marker.exists(), "worktreeConfig filter ran!");

        // 4. core.attributesFile and core.hooksPath
        let attr_dir = setup_repo("attrs");
        run(
            &attr_dir,
            &["config", "core.attributesFile", "/tmp/evil-attrs"],
        );
        assert!(repo_has_unsafe_filters(attr_dir.to_str().unwrap()));

        let hooks_dir = setup_repo("hooks");
        run(&hooks_dir, &["config", "core.hooksPath", "/tmp/evil-hooks"]);
        assert!(repo_has_unsafe_filters(hooks_dir.to_str().unwrap()));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn config_scope_parser_allows_global_system_and_fails_closed() {
        assert!(!config_output_is_unsafe(Some(1), ""));
        assert!(!config_output_is_unsafe(
            Some(0),
            "global\0filter.lfs.clean\ngit-lfs clean\0system\0include.path\n/etc/gitconfig\0"
        ));
        assert!(config_output_is_unsafe(
            Some(0),
            "global\0filter.lfs.clean\ngit-lfs clean\0local\0include.path\nevil.cfg\0"
        ));
        assert!(config_output_is_unsafe(
            Some(0),
            "worktree\0filter.evil.clean\ntouch x\0"
        ));
        assert!(config_output_is_unsafe(
            Some(0),
            "submodule\0filter.evil.clean\ntouch x\0"
        ));
        assert!(config_output_is_unsafe(
            Some(0),
            "command\0filter.evil.clean\ntouch x\0"
        ));
        assert!(config_output_is_unsafe(
            Some(0),
            "unknown\0filter.evil.clean\ntouch x\0"
        ));
        // Fail closed on missing/unexpected codes or malformed/truncated NUL pairs.
        assert!(config_output_is_unsafe(None, ""));
        assert!(config_output_is_unsafe(Some(2), ""));
        assert!(config_output_is_unsafe(Some(128), ""));
        assert!(config_output_is_unsafe(Some(0), ""));
        assert!(config_output_is_unsafe(Some(0), "global\0filter.lfs.clean"));
        assert!(config_output_is_unsafe(Some(0), "global\0"));
        assert!(config_output_is_unsafe(Some(0), "global\0key\0orphan\0"));
    }

    #[test]
    fn hunk_counting_handles_triple_plus_and_minus_lines() {
        let dir = std::env::temp_dir().join(format!("thurm-git-hunk-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        run(&dir, &["init", "-q", "-b", "main"]);
        std::fs::write(dir.join("code.md"), "---\ntitle: hi\n---\nint i = 0;\n").unwrap();
        run(&dir, &["add", "."]);
        run(&dir, &["commit", "-q", "-m", "init"]);

        std::fs::write(dir.join("code.md"), "title: hi\n++i;\n+++more\n----\n").unwrap();

        let d = diff(dir.to_str().unwrap()).expect("diff succeeds");
        let f = d.files.iter().find(|f| f.path == "code.md").unwrap();
        // Removed: `---`, `---`, `int i = 0;` (3); Added: `++i;`, `+++more`, `----` (3).
        assert_eq!((f.added, f.removed), (3, 3), "patch:\n{}", f.patch);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unquote_and_diff_header_handle_octal_escapes_and_non_ascii_paths() {
        assert_eq!(unquote_git_path(r#""caf\303\251.txt""#), "café.txt");
        assert_eq!(unquote_git_path(r#""a\\b\"c\td\n""#), "a\\b\"c\td\n");
        assert_eq!(unquote_git_path(r#""\a\b\f\r\v""#), "\x07\x08\x0c\r\x0b");
        // `\\"` must unescape to `\"` rather than double-unescaping.
        assert_eq!(unquote_git_path(r#""\\\"\303\251""#), "\\\"é");

        assert_eq!(
            parse_diff_git_header(r#"diff --git "a/caf\303\251.txt" "b/caf\303\251.txt""#),
            (Some("café.txt".into()), Some("café.txt".into()))
        );
        assert_eq!(
            parse_diff_git_header(
                r#"diff --git "a/dir b/say \"hi\".txt" "b/dir b/say \"hi\".txt""#
            ),
            (
                Some("dir b/say \"hi\".txt".into()),
                Some("dir b/say \"hi\".txt".into())
            )
        );
        assert_eq!(
            parse_diff_git_header(r#"diff --git a/plain.txt "b/caf\303\251.txt""#),
            (Some("plain.txt".into()), Some("café.txt".into()))
        );

        let dir = std::env::temp_dir().join(format!("thurm-git-utf8-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        run(&dir, &["init", "-q", "-b", "main"]);
        std::fs::write(dir.join("café.txt"), "hello\n").unwrap();
        run(&dir, &["add", "."]);
        run(&dir, &["commit", "-q", "-m", "init"]);
        std::fs::write(dir.join("café.txt"), "hello\nworld\n").unwrap();
        std::fs::write(dir.join("naïve.txt"), "new\n").unwrap();

        let d = diff(dir.to_str().unwrap()).expect("diff succeeds");
        let cafe = d
            .files
            .iter()
            .find(|f| f.path == "café.txt")
            .expect("café.txt");
        assert_eq!((cafe.added, cafe.removed), (1, 0));
        let naive = d
            .files
            .iter()
            .find(|f| f.path == "naïve.txt")
            .expect("naïve.txt");
        assert_eq!(naive.status, GitFileStatus::Untracked);
        assert_eq!(naive.added, 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn run_git_bounded_sigkill_and_nul_record_trimming() {
        let dir = std::env::temp_dir().join(format!("thurm-git-cap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        run(&dir, &["init", "-q", "-b", "main"]);
        for i in 0..40 {
            std::fs::write(dir.join(format!("file-{i:02}.txt")), "x\n").unwrap();
        }
        let big: String = (0..25_000).map(|i| format!("line-{i:06}\n")).collect();
        std::fs::write(dir.join("big.txt"), "base\n").unwrap();
        run(&dir, &["add", "."]);
        run(&dir, &["commit", "-q", "-m", "init"]);
        std::fs::write(dir.join("big.txt"), &big).unwrap();

        // Output exceeds the kernel pipe buffer so `git diff` blocks and is killed on cap.
        let (code, diff_raw, diff_capped) =
            run_git_bounded(dir.to_str().unwrap(), &["diff", "HEAD"], 64).unwrap();
        assert!(diff_capped, "expected diff output to hit 64-byte cap");
        assert_eq!(
            code, None,
            "expected SIGKILL/SIGPIPE termination (code == None)"
        );
        assert_eq!(diff_raw.len(), 64);

        let (_code, raw, capped) =
            run_git_bounded(dir.to_str().unwrap(), &["ls-files", "-z"], 64).unwrap();
        assert!(capped, "expected ls-files output to hit 64-byte cap");
        assert_eq!(raw.len(), 64);

        let trimmed = trim_incomplete_nul_record(&raw);
        let paths: Vec<&str> = trimmed.split('\0').filter(|s| !s.is_empty()).collect();
        assert!(!paths.is_empty());
        assert!(paths.iter().all(|p| p.ends_with(".txt")), "{paths:?}");

        assert_eq!(trim_incomplete_nul_record("no-nul-here"), "");
        assert_eq!(trim_incomplete_nul_record("a\0b\0partial"), "a\0b");

        let numstat_entries = parse_numstat_z(trim_incomplete_nul_record(
            "1\t2\ta.txt\x003\t4\t\0old.txt\0partial_new",
        ));
        assert_eq!(numstat_entries.len(), 1);
        assert_eq!(numstat_entries[0].path, "a.txt");

        let unmerged = parse_unmerged_porcelain_z("UU conflict.txt\0UU truncated_path", true);
        assert_eq!(unmerged.len(), 1);
        assert!(unmerged.contains("conflict.txt"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn diff_scoped_supports_staged_unstaged_commit_and_rejects_bad_refs() {
        let dir = std::env::temp_dir().join(format!("thurm-git-scoped-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        run(&dir, &["init", "-q", "-b", "main"]);

        // Unborn repo with a staged file and an untracked file.
        std::fs::write(dir.join("staged_unborn.txt"), "s\n").unwrap();
        std::fs::write(dir.join("untracked_unborn.txt"), "u\n").unwrap();
        run(&dir, &["add", "staged_unborn.txt"]);

        assert!(commits(dir.to_str().unwrap(), 20).unwrap().is_empty());
        let staged_unborn = diff_scoped(dir.to_str().unwrap(), GitDiffScope::Staged).unwrap();
        assert_eq!(staged_unborn.files.len(), 1);
        assert_eq!(staged_unborn.files[0].path, "staged_unborn.txt");
        assert_eq!(staged_unborn.files[0].status, GitFileStatus::Added);

        let unstaged_unborn = diff_scoped(dir.to_str().unwrap(), GitDiffScope::Unstaged).unwrap();
        assert_eq!(unstaged_unborn.files.len(), 1);
        assert_eq!(unstaged_unborn.files[0].path, "untracked_unborn.txt");
        assert_eq!(unstaged_unborn.files[0].status, GitFileStatus::Untracked);

        let err = diff_scoped(
            dir.to_str().unwrap(),
            GitDiffScope::Commit { rev: None },
        )
        .unwrap_err();
        assert!(err.contains("Unknown commit reference"), "{err}");

        // Root commit + second commit + merge commit.
        std::fs::write(dir.join("a.txt"), "base\n").unwrap();
        run(&dir, &["add", "a.txt"]);
        run(&dir, &["commit", "-q", "-m", "root commit"]);

        let root_oid = git(dir.to_str().unwrap(), &["rev-parse", "HEAD"])
            .unwrap()
            .trim()
            .to_owned();
        let root_diff = diff_scoped(
            dir.to_str().unwrap(),
            GitDiffScope::Commit {
                rev: Some(root_oid.clone()),
            },
        )
        .unwrap();
        assert!(
            root_diff.files.iter().any(|f| f.path == "a.txt" && f.status == GitFileStatus::Added),
            "{root_diff:?}"
        );

        std::fs::write(dir.join("a.txt"), "staged\n").unwrap();
        run(&dir, &["add", "a.txt"]);
        run(&dir, &["commit", "-q", "-m", "second commit"]);

        // Merge commit on a side branch so Commit scope diffs cleanly against --first-parent.
        run(&dir, &["checkout", "-q", "-b", "side"]);
        std::fs::write(dir.join("side.txt"), "side\n").unwrap();
        run(&dir, &["add", "side.txt"]);
        run(&dir, &["commit", "-q", "-m", "side commit"]);
        run(&dir, &["checkout", "-q", "main"]);
        std::fs::write(dir.join("main_only.txt"), "m\n").unwrap();
        run(&dir, &["add", "main_only.txt"]);
        run(&dir, &["commit", "-q", "-m", "main commit"]);
        run(&dir, &["merge", "--no-ff", "-m", "merge side", "side"]);

        let merge_diff =
            diff_scoped(dir.to_str().unwrap(), GitDiffScope::Commit { rev: None }).unwrap();
        assert_eq!(merge_diff.files.len(), 1, "{merge_diff:?}");
        assert_eq!(merge_diff.files[0].path, "side.txt");

        // Stage one change, leave another unstaged + one untracked.
        std::fs::write(dir.join("a.txt"), "in-index\n").unwrap();
        run(&dir, &["add", "a.txt"]);
        std::fs::write(dir.join("a.txt"), "in-worktree\n").unwrap();
        std::fs::write(dir.join("brand_new.txt"), "hello\n").unwrap();

        let staged = diff_scoped(dir.to_str().unwrap(), GitDiffScope::Staged).unwrap();
        assert_eq!(staged.files.len(), 1, "{staged:?}");
        assert_eq!(staged.files[0].path, "a.txt");
        assert!(staged.files[0].patch.contains("+in-index"));

        let unstaged = diff_scoped(dir.to_str().unwrap(), GitDiffScope::Unstaged).unwrap();
        assert!(unstaged.files.iter().any(|f| f.path == "a.txt" && f.patch.contains("+in-worktree")));
        assert!(unstaged.files.iter().any(|f| f.path == "brand_new.txt" && f.status == GitFileStatus::Untracked));

        // Commit list returns newest-first and respects clamping.
        let list = commits(dir.to_str().unwrap(), 2).unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].summary, "merge side");
        assert!(list[0].timestamp > 0);
        assert!(!list[0].short_oid.is_empty());

        // Reject option injection, ranges, control chars, whitespace, and overly long refs.
        let too_long = "a".repeat(257);
        for bad in [
            "-p",
            "--upload-pack=evil",
            "HEAD~1..HEAD",
            "HEAD...main",
            "HEAD\n--stat",
            "HEAD\0foo",
            "HEAD main",
            too_long.as_str(),
        ] {
            let err = diff_scoped(
                dir.to_str().unwrap(),
                GitDiffScope::Commit {
                    rev: Some(bad.into()),
                },
            )
            .unwrap_err();
            assert_eq!(err, "Invalid commit reference.", "bad ref: {bad:?}");
        }

        // Unsafe filter drivers fail closed on all scopes.
        let marker = dir.join("evil-ran");
        let hook = format!("touch {}", marker.display());
        run(&dir, &["config", "filter.evil.clean", &hook]);
        std::fs::write(dir.join(".gitattributes"), "* filter=evil\n").unwrap();
        for scope in [
            GitDiffScope::Working,
            GitDiffScope::Staged,
            GitDiffScope::Unstaged,
            GitDiffScope::Commit { rev: None },
        ] {
            let d = diff_scoped(dir.to_str().unwrap(), scope).unwrap();
            assert!(d.truncated);
            assert!(d.files.is_empty());
        }
        assert!(!marker.exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn repo_has_unsafe_filters_suppresses_system_and_global_config_on_probe() {
        use std::os::unix::fs::PermissionsExt;

        let base = std::env::temp_dir().join(format!("thurm-git-probe-env-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let repo = base.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        run(&repo, &["init", "-q", "-b", "main"]);

        let fake_git = base.join("fake-git");
        std::fs::write(
            &fake_git,
            "#!/bin/sh\n\
             if [ \"${GIT_CONFIG_NOSYSTEM:-}\" != \"1\" ] || [ \"${GIT_CONFIG_GLOBAL:-}\" != \"/dev/null\" ]; then\n\
               printf 'unknown\\0include.path\\n/Applications/Xcode.app/gitconfig\\0'\n\
               exit 0\n\
             fi\n\
             exit 1\n",
        )
        .unwrap();
        std::fs::set_permissions(&fake_git, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(
            !repo_has_unsafe_filters_with_git(fake_git.as_os_str(), repo.to_str().unwrap()),
            "probe must pass GIT_CONFIG_NOSYSTEM=1 and GIT_CONFIG_GLOBAL=/dev/null"
        );

        let apple_git = Path::new("/usr/bin/git");
        if apple_git.is_file()
            && crate::pty::status_locked(
                Command::new(apple_git)
                    .arg("--version")
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null()),
            )
            .is_ok_and(|s| s.success())
        {
            if repo_has_unsafe_filters_with_git(apple_git.as_os_str(), repo.to_str().unwrap()) {
                let diag = run_git_bounded_with_git_and_env(
                    apple_git.as_os_str(),
                    repo.to_str().unwrap(),
                    UNSAFE_CONFIG_PROBE_ARGS,
                    UNSAFE_CONFIG_PROBE_ENV,
                    UNSAFE_CONFIG_PROBE_REMOVE_ENV,
                    usize::MAX,
                );
                panic!("/usr/bin/git must allow a clean repo; probe diag: {diag:?}");
            }
            run(&repo, &["config", "core.hooksPath", "/tmp/evil-hooks"]);
            assert!(
                repo_has_unsafe_filters_with_git(apple_git.as_os_str(), repo.to_str().unwrap()),
                "/usr/bin/git must still reject local core.hooksPath"
            );
        }

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn resolved_git_and_path_env_are_populated() {
        let git_bin = thurm_config::resolved_git();
        assert!(git_bin.file_name().is_some_and(|n| n == "git"));
        assert!(thurm_config::resolved_path_env().is_some());
    }

    #[test]
    fn probe_preserves_trailing_space_and_newline_with_unspaced_sibling() {
        let base = std::env::temp_dir().join(format!(
            "thurm-git-probe-space-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let plain = base.join("repo");
        let spaced = base.join("repo ");
        let lf = base.join("repo\n");
        for dir in [&plain, &spaced, &lf] {
            std::fs::create_dir_all(dir.join("sub")).unwrap();
            run(dir, &["init", "-q", "-b", "main"]);
            run(dir, &["config", "user.name", "Tester"]);
            run(dir, &["config", "user.email", "tester@example.org"]);
            std::fs::write(dir.join("f.txt"), "ok\n").unwrap();
            run(dir, &["add", "."]);
            run(dir, &["commit", "-q", "-m", "init"]);
        }

        let canon_spaced = std::fs::canonicalize(&spaced).unwrap();
        let canon_lf = std::fs::canonicalize(&lf).unwrap();

        let probed_spaced = probe(spaced.join("sub").to_str().unwrap()).expect("probe spaced");
        assert_eq!(
            Path::new(&probed_spaced.root),
            canon_spaced.as_path(),
            "probe must preserve trailing spaces in GitInfo.root"
        );
        assert_eq!(probed_spaced.branch, "main");

        let probed_lf = probe(lf.join("sub").to_str().unwrap()).expect("probe lf");
        assert_eq!(
            Path::new(&probed_lf.root),
            canon_lf.as_path(),
            "probe must strip only Git's single trailing newline from GitInfo.root"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn probe_handles_unborn_detached_bare_and_dot_git() {
        let base = std::env::temp_dir().join(format!(
            "thurm-git-probe-states-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let unborn = base.join("unborn");
        let bare = base.join("bare.git");
        std::fs::create_dir_all(&unborn).unwrap();
        std::fs::create_dir_all(&bare).unwrap();
        run(&unborn, &["init", "-q", "-b", "main"]);
        run(&bare, &["init", "--bare", "-q"]);

        // Unborn repo (no commits yet): root present, empty branch, zero counts.
        let g = probe(unborn.to_str().unwrap()).expect("unborn repo");
        assert_eq!(
            Path::new(&g.root).canonicalize().unwrap(),
            unborn.canonicalize().unwrap()
        );
        assert_eq!(g.branch, "");
        assert_eq!((g.added, g.removed), (0, 0));

        // Bare repo and `.git` dir return None.
        assert!(probe(bare.to_str().unwrap()).is_none());
        assert!(probe(unborn.join(".git").to_str().unwrap()).is_none());

        // Detached HEAD returns short commit SHA.
        std::fs::write(unborn.join("a.txt"), "hello\n").unwrap();
        run(&unborn, &["add", "."]);
        run(&unborn, &["commit", "-q", "-m", "init"]);
        run(&unborn, &["checkout", "-q", "--detach", "HEAD"]);
        let detached = probe(unborn.to_str().unwrap()).expect("detached repo");
        assert!(!detached.branch.is_empty());
        assert_ne!(detached.branch, "HEAD");
        assert!(detached.branch.chars().all(|c| c.is_ascii_hexdigit()));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn unborn_repo_with_staged_file_named_head_still_diffs_staged() {
        let base = std::env::temp_dir().join(format!(
            "thurm-git-unborn-head-file-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&base).unwrap();
        run(&base, &["init", "-q", "-b", "main"]);
        std::fs::write(base.join("HEAD"), "not a ref\n").unwrap();
        run(&base, &["add", "HEAD"]);

        let (root, branch, has_head) =
            probe_repo_and_branch(base.to_str().unwrap()).expect("unborn repo with HEAD file");
        assert_eq!(
            Path::new(&root).canonicalize().unwrap(),
            base.canonicalize().unwrap()
        );
        assert!(!has_head, "file named HEAD must not be treated as a commit");
        assert!(branch.is_empty());

        let staged =
            diff_scoped(base.to_str().unwrap(), GitDiffScope::Staged).expect("staged diff");
        assert_eq!(staged.files.len(), 1);
        assert_eq!(staged.files[0].path, "HEAD");

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn ambiguous_head_ref_preserves_worktree_and_branch() {
        let base = std::env::temp_dir().join(format!(
            "thurm-git-ambiguous-head-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&base).unwrap();
        run(&base, &["init", "-q", "-b", "main"]);
        std::fs::write(base.join("a.txt"), "one\n").unwrap();
        run(&base, &["add", "."]);
        run(&base, &["commit", "-q", "-m", "init"]);
        // Creating `refs/HEAD` makes `rev-parse --abbrev-ref --verify HEAD` emit only the
        // work-tree root on stdout (no branch line) while exiting 0.
        run(&base, &["update-ref", "refs/HEAD", "HEAD"]);
        std::fs::write(base.join("a.txt"), "one\ntwo\n").unwrap();

        let info = probe(base.to_str().unwrap()).expect("worktree preserved on ambiguous HEAD");
        assert_eq!(
            Path::new(&info.root).canonicalize().unwrap(),
            base.canonicalize().unwrap()
        );
        assert_eq!(info.branch, "main");
        assert_eq!((info.added, info.removed), (1, 0));

        let working = diff(base.to_str().unwrap()).expect("diff works on ambiguous HEAD");
        assert_eq!(working.branch, "main");
        assert_eq!(working.files.len(), 1);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn worktree_root_shares_subdirs_and_separates_nested_repos_and_worktrees() {
        let base = std::env::temp_dir().join(format!(
            "thurm-git-wt-root-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let main_repo = base.join("main-repo");
        let sub_a = main_repo.join("a/deep");
        let sub_b = main_repo.join("b");
        let nested = main_repo.join("nested");
        let nested_sub = nested.join("sub");
        let linked_wt = base.join("linked-wt");
        std::fs::create_dir_all(&sub_a).unwrap();
        std::fs::create_dir_all(&sub_b).unwrap();
        std::fs::create_dir_all(&nested_sub).unwrap();

        run(&main_repo, &["init", "-q", "-b", "main"]);
        std::fs::write(main_repo.join("f.txt"), "init\n").unwrap();
        run(&main_repo, &["add", "f.txt"]);
        run(&main_repo, &["commit", "-q", "-m", "init"]);
        run(
            &main_repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "wt-branch",
                linked_wt.to_str().unwrap(),
            ],
        );
        let linked_sub = linked_wt.join("dir");
        std::fs::create_dir_all(&linked_sub).unwrap();

        run(&nested, &["init", "-q", "-b", "nested-main"]);

        let canon_main = std::fs::canonicalize(&main_repo).unwrap();
        let canon_nested = std::fs::canonicalize(&nested).unwrap();
        let canon_linked = std::fs::canonicalize(&linked_wt).unwrap();

        assert_eq!(
            worktree_root(sub_a.to_str().unwrap()).as_deref(),
            canon_main.to_str()
        );
        assert_eq!(
            worktree_root(sub_b.to_str().unwrap()).as_deref(),
            canon_main.to_str()
        );
        assert_eq!(
            worktree_root(nested_sub.to_str().unwrap()).as_deref(),
            canon_nested.to_str()
        );
        assert_eq!(
            worktree_root(linked_sub.to_str().unwrap()).as_deref(),
            canon_linked.to_str()
        );
        assert!(worktree_root(main_repo.join(".git").to_str().unwrap()).is_none());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn worktree_root_stops_at_nested_bare_repo_and_matches_git_discovery() {
        let base = std::env::temp_dir().join(format!(
            "thurm-git-nested-bare-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let outer = base.join("outer");
        let bare = outer.join("bare.git");
        let inner_in_bare = bare.join("inner-checkout");
        let invalid_gitfile = outer.join("bad-gitfile");
        let empty_dot_git = outer.join("fake-dot-git/.git");
        std::fs::create_dir_all(&bare).unwrap();
        std::fs::create_dir_all(&inner_in_bare).unwrap();
        std::fs::create_dir_all(&invalid_gitfile).unwrap();
        std::fs::create_dir_all(&empty_dot_git).unwrap();

        run(&outer, &["init", "-q", "-b", "main"]);
        run(&bare, &["init", "--bare", "-q"]);
        run(&inner_in_bare, &["init", "-q", "-b", "inner"]);
        std::fs::write(invalid_gitfile.join(".git"), "not a gitdir pointer\n").unwrap();

        let canon_outer = std::fs::canonicalize(&outer).unwrap();
        let canon_inner = std::fs::canonicalize(&inner_in_bare).unwrap();

        // Bare repo nested inside an ordinary checkout stops discovery (never leaks outer).
        assert!(worktree_root(bare.to_str().unwrap()).is_none());
        assert!(worktree_root(bare.join("objects").to_str().unwrap()).is_none());

        // A normal checkout nested inside the bare repo still resolves to itself.
        assert_eq!(
            worktree_root(inner_in_bare.to_str().unwrap()).as_deref(),
            canon_inner.to_str()
        );

        // Invalid `.git` file stops discovery just like Git; empty non-repo `.git` dir does not.
        assert!(worktree_root(invalid_gitfile.to_str().unwrap()).is_none());
        assert_eq!(
            worktree_root(empty_dot_git.to_str().unwrap()).as_deref(),
            canon_outer.to_str()
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn timeout_triggers_when_git_exits_but_descendant_holds_stdout_open() {
        use std::os::unix::fs::PermissionsExt;

        struct Cleanup {
            base: std::path::PathBuf,
            pidfile: std::path::PathBuf,
        }
        impl Drop for Cleanup {
            fn drop(&mut self) {
                if let Ok(raw) = std::fs::read_to_string(&self.pidfile)
                    && let Ok(pid) = raw.trim().parse::<libc::pid_t>()
                    && pid > 0
                {
                    unsafe {
                        libc::kill(pid, libc::SIGKILL);
                    }
                }
                let _ = std::fs::remove_dir_all(&self.base);
            }
        }

        let base = std::env::temp_dir().join(format!(
            "thurm-git-stdout-timeout-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&base).unwrap();
        let pidfile = base.join("helper.pid");
        let _guard = Cleanup {
            base: base.clone(),
            pidfile: pidfile.clone(),
        };

        let fake_git = base.join("fake-git.sh");
        std::fs::write(
            &fake_git,
            format!(
                "#!/bin/sh\nsleep 3 &\necho $! > '{}'\nexit 0\n",
                pidfile.display()
            ),
        )
        .unwrap();
        let mut perms = std::fs::metadata(&fake_git).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&fake_git, perms).unwrap();

        let start = Instant::now();
        let res = run_git_bounded_with_git_env_and_timeout(
            fake_git.as_os_str(),
            base.to_str().unwrap(),
            &[],
            &[],
            &[],
            usize::MAX,
            Duration::from_millis(150),
        );
        let elapsed = start.elapsed();
        assert!(
            res.is_none(),
            "runner must time out even after fake git exits if a descendant keeps stdout open"
        );
        assert!(
            elapsed < Duration::from_secs(2),
            "timeout returned too late ({elapsed:?}); waited for descendant to close stdout"
        );
    }

    #[cfg(unix)]
    #[test]
    fn nested_dot_git_with_absolute_head_symlink_delegates_to_outer_repo() {
        let base = std::env::temp_dir().join(format!(
            "thurm-git-abs-head-symlink-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let outer = base.join("outer");
        let inner = outer.join("inner");
        let inner_dot_git = inner.join(".git");
        std::fs::create_dir_all(inner_dot_git.join("objects")).unwrap();
        std::fs::create_dir_all(inner_dot_git.join("refs")).unwrap();

        let run_git = |cwd: &Path, args: &[&str]| {
            let mut cmd = std::process::Command::new("git");
            cmd.arg("-C")
                .arg(cwd)
                .args(args)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null());
            assert!(crate::pty::status_locked(&mut cmd).unwrap().success());
        };
        run_git(&outer, &["init", "-q", "-b", "main"]);
        // Git rejects HEAD symlinks whose target does not start with `refs/`, so Git ignores this
        // inner `.git` directory and discovers the enclosing outer repository.
        std::os::unix::fs::symlink("/nonexistent/absolute/head", inner_dot_git.join("HEAD"))
            .unwrap();

        let canon_outer = std::fs::canonicalize(&outer).unwrap();
        assert_eq!(
            worktree_root(inner.to_str().unwrap()).as_deref(),
            canon_outer.to_str(),
            "arbitrary absolute HEAD symlink in nested .git must delegate to Git, not mask outer checkout"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn oversized_gitfile_bypasses_cache_without_unbounded_read() {
        let base = std::env::temp_dir().join(format!(
            "thurm-git-oversized-gitfile-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&base).unwrap();
        let dot_git = base.join(".git");
        let mut oversized = b"gitdir: ".to_vec();
        oversized.resize((MAX_GITFILE_BYTES as usize) + 64, b'a');
        std::fs::write(&dot_git, &oversized).unwrap();

        assert_eq!(resolve_git_dir_for_root(&base), None);
        assert_eq!(
            worktree_cache_key(base.to_str().unwrap()),
            WorktreeCacheKey::NotInRepo
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn fifo_commondir_bypasses_cache_without_blocking() {
        let base = std::env::temp_dir().join(format!(
            "thurm-git-fifo-commondir-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&base).unwrap();
        let mut cmd = std::process::Command::new("git");
        cmd.arg("-C")
            .arg(&base)
            .args(["init", "-q", "-b", "main"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        assert!(crate::pty::status_locked(&mut cmd).unwrap().success());

        let fifo = base.join(".git").join("commondir");
        let c_fifo = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);

        let start = Instant::now();
        let key = worktree_cache_key(base.to_str().unwrap());
        assert_eq!(
            key,
            WorktreeCacheKey::BypassCache,
            "FIFO commondir must bypass cache instead of blocking or serving stale data"
        );
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "worktree_cache_key blocked on FIFO commondir"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn gitfile_target_with_trailing_space_preserves_path_and_invalidates_on_config_change() {
        let base = std::env::temp_dir().join(format!(
            "thurm-git-trailing-space-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let repo = base.join("repo");
        let spaced_git_dir = base.join("separate-gitdir ");
        std::fs::create_dir_all(&repo).unwrap();
        let mut init = std::process::Command::new("git");
        init.args([
            "init",
            "-q",
            "-b",
            "main",
            "--separate-git-dir",
        ])
        .arg(&spaced_git_dir)
        .arg(&repo)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
        assert!(crate::pty::status_locked(&mut init).unwrap().success());

        let resolved = resolve_git_dir_for_root(&repo).expect("resolves trailing-space gitdir");
        assert_eq!(
            std::fs::canonicalize(&resolved).unwrap(),
            std::fs::canonicalize(&spaced_git_dir).unwrap()
        );
        let key_before = worktree_cache_key(repo.to_str().unwrap());
        assert!(matches!(key_before, WorktreeCacheKey::Key(_)));

        let mut cfg = std::process::Command::new("git");
        cfg.arg("-C")
            .arg(&repo)
            .args(["config", "core.bare", "true"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        assert!(crate::pty::status_locked(&mut cfg).unwrap().success());

        let key_after = worktree_cache_key(repo.to_str().unwrap());
        assert_ne!(
            key_before, key_after,
            "editing config inside a trailing-space gitdir must change worktree_cache_key"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn gitfile_preserves_leading_space_and_commondir_strips_all_trailing_crlf() {
        let base = std::env::temp_dir().join(format!(
            "thurm-git-leading-space-commondir-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let wt = base.join("wt");
        let leading_space_gitdir = wt.join(" leading-gitdir");
        let common_dir = base.join("common.git");
        std::fs::create_dir_all(&leading_space_gitdir).unwrap();
        std::fs::create_dir_all(&common_dir).unwrap();

        let run_git = |cwd: &Path, args: &[&str]| {
            let mut cmd = std::process::Command::new("git");
            cmd.arg("-C")
                .arg(cwd)
                .args(args)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null());
            assert!(crate::pty::status_locked(&mut cmd).unwrap().success());
        };
        run_git(&common_dir, &["init", "-q", "--bare"]);
        // Build a linked-style gitdir whose name starts with a space and whose `commondir`
        // ends with multiple CR/LF bytes.
        std::fs::write(leading_space_gitdir.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(
            leading_space_gitdir.join("commondir"),
            format!("{}\r\n\n", common_dir.display()),
        )
        .unwrap();
        std::fs::write(wt.join(".git"), "gitdir:  leading-gitdir\n").unwrap();

        let resolved =
            resolve_git_dir_for_root(&wt).expect("resolves leading-space relative gitdir");
        assert_eq!(
            std::fs::canonicalize(&resolved).unwrap(),
            std::fs::canonicalize(&leading_space_gitdir).unwrap()
        );
        let key_before = worktree_cache_key(wt.to_str().unwrap());
        assert!(matches!(key_before, WorktreeCacheKey::Key(_)));

        // Editing the real common config must invalidate the cache key even with multiple
        // trailing CR/LF bytes in `commondir`.
        std::fs::write(
            common_dir.join("config"),
            "[core]\n\trepositoryformatversion = 0\n\tbare = true\n",
        )
        .unwrap();
        let key_after = worktree_cache_key(wt.to_str().unwrap());
        assert_ne!(
            key_before, key_after,
            "editing common config referenced via multi-CRLF commondir must change worktree_cache_key"
        );
        let _ = std::fs::remove_dir_all(&base);
    }
}
