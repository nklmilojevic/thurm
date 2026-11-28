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
const TIMEOUT: Duration = Duration::from_secs(3);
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

use thurm_proto::{GitDiff, GitDiffFile, GitFileStatus, GitInfo};

/// Repository status of `cwd`, or `None` when it isn't inside a work tree (or git is missing).
pub fn probe(cwd: &str) -> Option<GitInfo> {
    if !Path::new(cwd).is_dir() {
        return None;
    }
    let head = git(
        cwd,
        &["rev-parse", "--show-toplevel", "--abbrev-ref", "HEAD"],
    )?;
    let mut lines = head.lines();
    let root = lines.next()?.trim().to_owned();
    let mut branch = lines.next().unwrap_or("").trim().to_owned();
    if branch == "HEAD" {
        // Detached: show the short commit instead.
        branch = git(cwd, &["rev-parse", "--short", "HEAD"])
            .map(|s| s.trim().to_owned())
            .unwrap_or_default();
    }
    let (mut added, mut removed) = (0u32, 0u32);
    // Diffing the work tree runs the clean filter of files whose attributes name one; a
    // repository that defines its own filter drivers gets no counts. Reading config runs
    // nothing.
    // Anything but a clear "none" (exit status 1) counts as having them.
    let own_filters = !matches!(
        run_git(
            &root,
            &[
                "config",
                "--local",
                "--get-regexp",
                r"^filter\..*\.(clean|smudge|process)$",
            ],
        ),
        Some((Some(1), _))
    );
    // `HEAD` fails in a repository without commits; then everything is untracked anyway.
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
    Some(GitInfo {
        root,
        branch,
        added,
        removed,
    })
}

/// Bounded working-tree diff (tracked changes vs HEAD plus untracked text files) for `cwd`,
/// using the same non-executing git flags as [`probe`].
pub fn diff(cwd: &str) -> Result<GitDiff, String> {
    if !Path::new(cwd).is_dir() {
        return Err("The pane's working directory does not exist.".into());
    }
    let root = git(cwd, &["rev-parse", "--show-toplevel"])
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "Not inside a git repository.".to_owned())?;

    let mut branch = git(&root, &["rev-parse", "--abbrev-ref", "HEAD"])
        .map(|s| s.trim().to_owned())
        .unwrap_or_default();
    let has_head = !branch.is_empty();
    if branch == "HEAD" {
        branch = git(&root, &["rev-parse", "--short", "HEAD"])
            .map(|s| s.trim().to_owned())
            .unwrap_or_default();
    }
    if branch.is_empty() {
        // Unborn repo (no commits yet): read symbolic HEAD name if present.
        branch = git(&root, &["symbolic-ref", "--short", "HEAD"])
            .map(|s| s.trim().to_owned())
            .unwrap_or_else(|| "HEAD".into());
    }

    let own_filters = !matches!(
        run_git(
            &root,
            &[
                "config",
                "--local",
                "--get-regexp",
                r"^filter\..*\.(clean|smudge|process)$",
            ],
        ),
        Some((Some(1), _))
    );
    if own_filters {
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

    let unmerged = unmerged_paths(&root);

    // Pre-flight `--numstat -z` so huge lockfiles or generated files are excluded from the
    // unified `git diff` invocation via pathspecs rather than streaming megabytes over the pipe.
    let mut excluded_specs: Vec<String> = Vec::new();
    let mut oversized_files: Vec<GitDiffFile> = Vec::new();
    let numstat_args: &[&str] = if has_head {
        &[
            "diff",
            "--numstat",
            "-z",
            "--no-ext-diff",
            "--no-textconv",
            "-M",
            "HEAD",
        ]
    } else {
        &[
            "diff",
            "--cached",
            "--numstat",
            "-z",
            "--no-ext-diff",
            "--no-textconv",
            "-M",
        ]
    };
    if let Some((Some(0), numstat_raw, numstat_capped)) =
        run_git_bounded(&root, numstat_args, MAX_RAW_DIFF_BYTES)
    {
        if numstat_capped {
            truncated = true;
        }
        for entry in parse_numstat_z(&numstat_raw) {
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

    let mut diff_args: Vec<&str> = if has_head {
        vec![
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            "-M",
            "-U3",
            "HEAD",
        ]
    } else {
        vec![
            "diff",
            "--cached",
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            "-M",
            "-U3",
        ]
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
        if capped {
            truncated = true;
        }
        parse_unified_diff(&raw, &unmerged, &mut files, &mut total_bytes, &mut truncated);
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

    if let Some((Some(0), untracked, capped)) = run_git_bounded(
        &root,
        &["ls-files", "--others", "--exclude-standard", "-z"],
        MAX_RAW_DIFF_BYTES,
    ) {
        if capped {
            truncated = true;
        }
        for rel in untracked.split('\0').filter(|s| !s.is_empty()) {
            if files.len() >= MAX_DIFF_FILES {
                truncated = true;
                break;
            }
            if files.iter().any(|f| f.path == rel) {
                continue;
            }
            let entry = untracked_file_diff(Path::new(&root), rel, &mut total_bytes, &mut truncated);
            files.push(entry);
        }
    }

    Ok(GitDiff {
        root,
        branch,
        files,
        truncated,
    })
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

fn unmerged_paths(root: &str) -> HashSet<String> {
    let mut out = HashSet::new();
    let Some((Some(0), raw, _)) =
        run_git_bounded(root, &["status", "--porcelain=v1", "-z"], MAX_RAW_DIFF_BYTES)
    else {
        return out;
    };
    let mut parts = raw.split('\0');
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
        if matches!(
            (x, y),
            (b'U', _) | (_, b'U') | (b'A', b'A') | (b'D', b'D')
        ) {
            out.insert(path.to_owned());
        }
    }
    out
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
                    old_path.get_or_insert_with(|| clean.strip_prefix("a/").unwrap_or(&clean).to_owned());
                }
            } else if let Some(p) = line.strip_prefix("+++ ") {
                if p != "/dev/null" {
                    let clean = unquote_git_path(p);
                    new_path.get_or_insert_with(|| clean.strip_prefix("b/").unwrap_or(&clean).to_owned());
                }
            } else if line.starts_with("Binary files ") || line == "GIT binary patch" {
                binary = true;
            } else if line.starts_with("@@ ") || line.starts_with("@@@ ") {
                in_hunk = true;
                patch_start = Some(offset);
            }
        } else if line.starts_with('+') && !line.starts_with("+++") {
            added += 1;
        } else if line.starts_with('-') && !line.starts_with("---") {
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
        _ => new_path.or(hdr_new).or_else(|| old_path.clone()).unwrap_or_default(),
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

fn parse_diff_git_header(header: &str) -> (Option<String>, Option<String>) {
    let rest = header.strip_prefix("diff --git ").unwrap_or(header);
    // Common unquoted form: `a/<old> b/<new>`.
    if let Some(idx) = rest.find(" b/") {
        let old = rest[..idx].strip_prefix("a/").unwrap_or(&rest[..idx]);
        let new = &rest[idx + 3..];
        return (Some(unquote_git_path(old)), Some(unquote_git_path(new)));
    }
    (None, None)
}

fn unquote_git_path(s: &str) -> String {
    let s = s.trim();
    if s.len() >= 2 && s.starts_with('"') && s.ends_with('"') {
        s[1..s.len() - 1].replace("\\\"", "\"").replace("\\\\", "\\")
    } else {
        s.to_owned()
    }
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
fn run_git_bounded(dir: &str, args: &[&str], max_bytes: usize) -> Option<(Option<i32>, String, bool)> {
    use std::io::Read;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    let mut child = crate::pty::spawn_locked(
        Command::new("git")
            .arg("-C")
            .arg(dir)
            // A repository's config must not make the probe run programs.
            .args([
                "-c",
                "core.fsmonitor=false",
                "-c",
                "core.untrackedCache=false",
            ])
            .args(args)
            // Never take the index lock (a probe must not get in the way of the user's git).
            .env("GIT_OPTIONAL_LOCKS", "0")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null()),
    )
    .ok()?;
    let stdout = child.stdout.take()?;
    let hit_cap = Arc::new(AtomicBool::new(false));
    let hit_cap_reader = hit_cap.clone();
    let reader = std::thread::spawn(move || {
        let mut out = Vec::new();
        if max_bytes == usize::MAX {
            let mut stdout = stdout;
            let _ = stdout.read_to_end(&mut out);
            return out;
        }
        let read_limit = (max_bytes as u64).saturating_add(1);
        let _ = stdout.take(read_limit).read_to_end(&mut out);
        if out.len() > max_bytes {
            out.truncate(max_bytes);
            hit_cap_reader.store(true, Ordering::Release);
        }
        out
    });
    let deadline = Instant::now() + TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if hit_cap.load(Ordering::Acquire) => {
                let _ = child.kill();
                match child.wait() {
                    Ok(status) => break status,
                    Err(_) => return None,
                }
            }
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    };
    let out = reader.join().ok()?;
    let capped = hit_cap.load(Ordering::Acquire);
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
        assert!(!marker.exists(), "diff ran a program from repository config");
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
}
