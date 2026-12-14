//! Untrusted repository git safety, bounded subprocess execution, and `O_NOFOLLOW` filesystem
//! primitives shared across [`crate::handoff`] and [`crate::task`].

use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

pub const MAX_GIT_META_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_GIT_DIFF_BYTES: usize = 16 * 1024 * 1024;
pub const GIT_PROBE_TIMEOUT: Duration = Duration::from_secs(5);
pub const GIT_OP_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug, Clone)]
pub struct BoundedOutput {
    pub code: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub stdout_capped: bool,
    pub stderr_capped: bool,
    pub timed_out: bool,
}

impl BoundedOutput {
    pub fn success(&self) -> bool {
        self.code == Some(0) && !self.stdout_capped && !self.stderr_capped && !self.timed_out
    }

    pub fn stdout_lossy(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }

    pub fn stderr_lossy(&self) -> String {
        String::from_utf8_lossy(&self.stderr).into_owned()
    }
}

/// Constructs a hardened `git` command that disables fsmonitor, untrackedCache, path quoting,
/// repository hooks, automatic GPG signing, untrusted SSH/proxy/ext transport overrides,
/// interactive prompts, pagers, and editors.
pub fn hardened_git(repo: &Path) -> Command {
    let mut cmd = thurm_config::command_with_user_path("git");
    cmd.arg("-C").arg(repo).args([
        "-c",
        "core.fsmonitor=false",
        "-c",
        "core.untrackedCache=false",
        "-c",
        "core.quotepath=false",
        "-c",
        "core.hooksPath=/dev/null",
        "-c",
        "commit.gpgsign=false",
        "-c",
        "tag.gpgsign=false",
        "-c",
        "protocol.ext.allow=never",
        "-c",
        "core.sshCommand=false",
        "-c",
        "core.gitProxy=none",
    ]);
    cmd.env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_PAGER", "cat")
        .env("GIT_EDITOR", "true");
    cmd
}

/// Runs `cmd` with `process_group(0)`, concurrent bounded stdout/stderr draining, and
/// process-group `SIGTERM` -> `2s` -> `SIGKILL` termination on cap or timeout.
pub fn run_cmd_bounded(
    cmd: Command,
    timeout: Duration,
    max_stdout: usize,
    max_stderr: usize,
) -> Result<BoundedOutput, String> {
    run_cmd_bounded_with_input(cmd, None, timeout, max_stdout, max_stderr)
}

#[derive(Default)]
struct PipeWaitState {
    stdout: Option<Vec<u8>>,
    stderr: Option<Vec<u8>>,
    stdin_done: bool,
}

impl PipeWaitState {
    fn pipes_done(&self) -> bool {
        self.stdout.is_some() && self.stderr.is_some()
    }
}

/// Like [`run_cmd_bounded`], optionally feeding `input` to stdin on a background writer thread
/// before closing stdin.
pub fn run_cmd_bounded_with_input(
    mut cmd: Command,
    input: Option<&[u8]>,
    timeout: Duration,
    max_stdout: usize,
    max_stderr: usize,
) -> Result<BoundedOutput, String> {
    if input.is_some() {
        cmd.stdin(Stdio::piped());
    } else {
        cmd.stdin(Stdio::null());
    }
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed to spawn command: {e}"))?;
    let pid = child.id();

    let wait_state = Arc::new((
        Mutex::new(PipeWaitState {
            stdout: None,
            stderr: None,
            stdin_done: input.is_none(),
        }),
        Condvar::new(),
    ));

    let stdin_writer = if let Some(bytes) = input {
        let mut stdin_pipe = child
            .stdin
            .take()
            .ok_or_else(|| "missing child stdin pipe".to_owned())?;
        let data = bytes.to_vec();
        let ws = wait_state.clone();
        Some(
            std::thread::Builder::new()
                .name("thurm-cmd-stdin".into())
                .spawn(move || {
                    use std::io::Write;
                    let _ = stdin_pipe.write_all(&data);
                    drop(stdin_pipe);
                    let mut g = ws.0.lock().unwrap_or_else(|e| e.into_inner());
                    g.stdin_done = true;
                    ws.1.notify_all();
                })
                .map_err(|e| format!("failed to spawn stdin writer: {e}"))?,
        )
    } else {
        None
    };
    let stdout_pipe = child
        .stdout
        .take()
        .ok_or_else(|| "missing child stdout pipe".to_owned())?;
    let stderr_pipe = child
        .stderr
        .take()
        .ok_or_else(|| "missing child stderr pipe".to_owned())?;

    let hit_stdout_cap = Arc::new(AtomicBool::new(false));
    let hit_stderr_cap = Arc::new(AtomicBool::new(false));

    let out_flag = hit_stdout_cap.clone();
    let out_ws = wait_state.clone();
    let out_reader = std::thread::Builder::new()
        .name("thurm-cmd-stdout".into())
        .spawn(move || {
            let buf = read_bounded(stdout_pipe, max_stdout, out_flag);
            let mut g = out_ws.0.lock().unwrap_or_else(|e| e.into_inner());
            g.stdout = Some(buf);
            out_ws.1.notify_all();
        })
        .map_err(|e| format!("failed to spawn stdout reader: {e}"))?;

    let err_flag = hit_stderr_cap.clone();
    let err_ws = wait_state.clone();
    let err_reader = std::thread::Builder::new()
        .name("thurm-cmd-stderr".into())
        .spawn(move || {
            let buf = read_bounded(stderr_pipe, max_stderr, err_flag);
            let mut g = err_ws.0.lock().unwrap_or_else(|e| e.into_inner());
            g.stderr = Some(buf);
            err_ws.1.notify_all();
        })
        .map_err(|e| format!("failed to spawn stderr reader: {e}"))?;

    let deadline = Instant::now() + timeout;
    let mut timed_out = false;
    let mut child_status: Option<std::process::ExitStatus> = None;

    loop {
        if child_status.is_none() {
            match child.try_wait() {
                Ok(Some(st)) => child_status = Some(st),
                Ok(None) => {}
                Err(e) => {
                    let _ = terminate_process_group_and_drain(
                        &mut child,
                        pid,
                        false,
                        timeout,
                        &wait_state,
                    );
                    return Err(format!("wait error: {e}"));
                }
            }
        }

        let (pipes_done, stdin_done) = {
            let g = wait_state.0.lock().unwrap_or_else(|e| e.into_inner());
            (g.pipes_done(), g.stdin_done)
        };

        if child_status.is_some() && pipes_done && stdin_done {
            break;
        }

        if hit_stdout_cap.load(Ordering::Acquire) || hit_stderr_cap.load(Ordering::Acquire) {
            let term_status = terminate_process_group_and_drain(
                &mut child,
                pid,
                child_status.is_some(),
                timeout,
                &wait_state,
            );
            if child_status.is_none() {
                child_status = term_status;
            }
            break;
        }

        let now = Instant::now();
        if now >= deadline {
            timed_out = true;
            let term_status = terminate_process_group_and_drain(
                &mut child,
                pid,
                child_status.is_some(),
                timeout,
                &wait_state,
            );
            if child_status.is_none() {
                child_status = term_status;
            }
            break;
        }

        let remaining = deadline.saturating_duration_since(now);
        if child_status.is_none() {
            std::thread::sleep(remaining.min(Duration::from_millis(10)));
        } else {
            let g = wait_state.0.lock().unwrap_or_else(|e| e.into_inner());
            if !(g.pipes_done() && g.stdin_done) {
                let _ = wait_state.1.wait_timeout(g, remaining);
            }
        }
    }

    let (stdout, stderr, stdin_done, stdout_ready, stderr_ready) = {
        let mut g = wait_state.0.lock().unwrap_or_else(|e| e.into_inner());
        let out = g.stdout.take();
        let err = g.stderr.take();
        (
            out.is_some(),
            err.is_some(),
            g.stdin_done,
            out.unwrap_or_default(),
            err.unwrap_or_default(),
        )
    };
    if stdin_done && let Some(w) = stdin_writer {
        let _ = w.join();
    }
    if stdout {
        let _ = out_reader.join();
    }
    if stderr {
        let _ = err_reader.join();
    }
    Ok(BoundedOutput {
        code: child_status.and_then(|s| s.code()),
        stdout: stdout_ready,
        stderr: stderr_ready,
        stdout_capped: hit_stdout_cap.load(Ordering::Acquire),
        stderr_capped: hit_stderr_cap.load(Ordering::Acquire),
        timed_out,
    })
}

fn read_bounded<R: Read>(mut reader: R, max_bytes: usize, hit_cap: Arc<AtomicBool>) -> Vec<u8> {
    let mut out = Vec::new();
    let limit = (max_bytes as u64).saturating_add(1);
    let _ = (&mut reader).take(limit).read_to_end(&mut out);
    if out.len() > max_bytes {
        out.truncate(max_bytes);
        hit_cap.store(true, Ordering::Release);
    }
    out
}

fn terminate_process_group_and_drain(
    child: &mut std::process::Child,
    pid: u32,
    child_already_exited: bool,
    timeout: Duration,
    wait_state: &Arc<(Mutex<PipeWaitState>, Condvar)>,
) -> Option<std::process::ExitStatus> {
    let mut status = None;
    let mut child_done = child_already_exited;
    #[cfg(unix)]
    {
        if pid > 0 && pid <= i32::MAX as u32 {
            let pgid = -(pid as libc::pid_t);
            unsafe { libc::kill(pgid, libc::SIGTERM) };
            let grace = timeout.clamp(Duration::from_millis(50), Duration::from_secs(2));
            let grace_deadline = Instant::now() + grace;
            loop {
                if !child_done {
                    match child.try_wait() {
                        Ok(Some(st)) => {
                            status = Some(st);
                            child_done = true;
                        }
                        Ok(None) => {}
                        Err(_) => child_done = true,
                    }
                }
                let pipes_done = {
                    let g = wait_state.0.lock().unwrap_or_else(|e| e.into_inner());
                    g.pipes_done() && g.stdin_done
                };
                if child_done && pipes_done {
                    return status;
                }
                let now = Instant::now();
                if now >= grace_deadline {
                    break;
                }
                let remaining = grace_deadline.saturating_duration_since(now);
                if !child_done {
                    std::thread::sleep(remaining.min(Duration::from_millis(20)));
                } else {
                    let g = wait_state.0.lock().unwrap_or_else(|e| e.into_inner());
                    if !(g.pipes_done() && g.stdin_done) {
                        let _ = wait_state.1.wait_timeout(g, remaining);
                    }
                }
            }
            unsafe { libc::kill(pgid, libc::SIGKILL) };
        }
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        let _ = timeout;
        if !child_done {
            let _ = child.kill();
        }
    }
    if !child_done {
        status = child.wait().ok();
    }
    // Brief bounded drain after SIGKILL so pipe readers finish before returning (while avoiding
    // hanging indefinitely if an escaped `setsid()` grandchild still holds stdio open).
    let post_kill_deadline = Instant::now() + Duration::from_millis(200);
    loop {
        let now = Instant::now();
        let g = wait_state.0.lock().unwrap_or_else(|e| e.into_inner());
        if (g.pipes_done() && g.stdin_done) || now >= post_kill_deadline {
            break;
        }
        let _ = wait_state
            .1
            .wait_timeout(g, post_kill_deadline.saturating_duration_since(now));
    }
    status
}

/// Runs a hardened git command in `repo` with `GIT_OP_TIMEOUT` and `MAX_GIT_META_BYTES`,
/// returning trimmed stdout on exit code 0 or an error string otherwise.
pub fn run_git_checked(repo: &Path, args: &[&str]) -> Result<String, String> {
    let mut cmd = hardened_git(repo);
    cmd.args(args);
    run_git_cmd_checked(cmd, GIT_OP_TIMEOUT, MAX_GIT_META_BYTES)
}

/// Runs a hardened git command whose stdout is a single filesystem path (such as
/// `rev-parse --show-toplevel`), stripping only Git's single trailing `\n` output delimiter so
/// trailing spaces or control characters in directory names are preserved verbatim.
pub fn run_git_path_checked(repo: &Path, args: &[&str]) -> Result<String, String> {
    let mut cmd = hardened_git(repo);
    cmd.args(args);
    let out = run_cmd_bounded(cmd, GIT_OP_TIMEOUT, MAX_GIT_META_BYTES, MAX_GIT_META_BYTES)?;
    if out.timed_out {
        return Err("git command timed out".into());
    }
    if out.stdout_capped || out.stderr_capped {
        return Err("git command output exceeded size limit".into());
    }
    if out.code == Some(0) {
        let stdout = out.stdout_lossy();
        Ok(stdout.strip_suffix('\n').unwrap_or(&stdout).to_owned())
    } else {
        let err = out.stderr_lossy();
        let trimmed = err.trim();
        if trimmed.is_empty() {
            Err(format!("git exited with status {:?}", out.code))
        } else {
            Err(trimmed.to_owned())
        }
    }
}

/// Runs a pre-built git `Command` with bounded output and returns trimmed stdout on success.
pub fn run_git_cmd_checked(
    cmd: Command,
    timeout: Duration,
    max_stdout: usize,
) -> Result<String, String> {
    let out = run_cmd_bounded(cmd, timeout, max_stdout, MAX_GIT_META_BYTES)?;
    if out.timed_out {
        return Err("git command timed out".into());
    }
    if out.stdout_capped || out.stderr_capped {
        return Err("git command output exceeded size limit".into());
    }
    if out.code == Some(0) {
        Ok(out.stdout_lossy().trim().to_owned())
    } else {
        let err = out.stderr_lossy();
        let trimmed = err.trim();
        if trimmed.is_empty() {
            Err(format!("git exited with status {:?}", out.code))
        } else {
            Err(trimmed.to_owned())
        }
    }
}

fn filter_probe_command(git_bin: &std::ffi::OsStr, repo: &Path) -> Command {
    let mut cmd = Command::new(git_bin);
    thurm_config::configure_command_path(&mut cmd);
    cmd.arg("-C")
        .arg(repo)
        .args([
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.untrackedCache=false",
            "-c",
            "core.quotepath=false",
            "config",
            "--includes",
            "--show-scope",
            "-z",
            "--get-regexp",
            r"^(filter\..*\.(clean|smudge|process)|include\..*|includeif\..*|extensions\.worktreeconfig|core\.attributesfile|core\.hookspath|core\.sshcommand|core\.gitproxy|core\.askpass|core\.alternaterefscommand|merge\.default|merge\..*\.driver|diff\.external|diff\..*\.(command|textconv)|commit\.gpgsign|tag\.gpgsign|gpg\.program|gpg\..*\.program|remote\..*\.(uploadpack|receivepack|proxy)|uploadpack\.packobjectshook|credential\.(.*\.)?helper|protocol\.ext\.allow)$",
        ])
        .env_remove("GIT_CONFIG")
        .env_remove("GIT_CONFIG_SYSTEM")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .env_remove("GIT_CONFIG_COUNT")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_PAGER", "cat")
        .env("GIT_EDITOR", "true");
    cmd
}

fn repo_has_unsafe_filters_with_git(git_bin: &std::ffi::OsStr, repo: &Path) -> bool {
    let cmd = filter_probe_command(git_bin, repo);
    let Ok(out) = run_cmd_bounded(
        cmd,
        GIT_PROBE_TIMEOUT,
        MAX_GIT_META_BYTES,
        MAX_GIT_META_BYTES,
    ) else {
        return true;
    };
    if out.timed_out || out.stdout_capped || out.stderr_capped {
        return true;
    }
    let text = out.stdout_lossy();
    config_output_is_unsafe(out.code, &text)
}

/// Returns `true` when `repo`'s local/worktree/submodule config defines unsafe execution or
/// transport overrides (filter/merge/diff drivers, includes, `worktreeConfig`, `attributesFile`,
/// `hooksPath`, GPG signing programs, SSH/proxy/askpass/remote uploadpack/receivepack overrides,
/// credential helpers, or `protocol.ext.allow`), or when inspecting config fails (fail closed).
pub fn repo_has_unsafe_filters(repo: &Path) -> bool {
    repo_has_unsafe_filters_with_git(thurm_config::resolved_git().as_os_str(), repo)
}

/// Parses `git config --includes --show-scope -z --get-regexp` output and fails closed on any
/// non-global/non-system scope, malformed NUL record, or unexpected exit status.
pub fn config_output_is_unsafe(code: Option<i32>, out: &str) -> bool {
    match code {
        Some(1) => false,
        Some(0) => {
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

/// Fails closed when `repo` defines unsafe local/worktree filters, drivers, hooks, includes,
/// signing/SSH/proxy/remote overrides, `worktreeConfig`, or `attributesFile`.
pub fn ensure_repo_safe(repo: &Path) -> Result<(), String> {
    if repo_has_unsafe_filters(repo) {
        return Err(
            "refusing git operation: repository config defines unsafe local/worktree drivers, hooks, includes, signing/ssh/remote overrides, worktreeConfig, or attributesFile"
                .into(),
        );
    }
    Ok(())
}

#[cfg(unix)]
pub mod unix_fs {
    use std::ffi::CString;
    use std::io::{Read, Write};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum CowMethod {
        Clonefile,
        Ficlone,
        Copy,
    }

    fn clear_nonblock(fd: RawFd) {
        let fl = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if fl >= 0 && (fl & libc::O_NONBLOCK) != 0 {
            let _ = unsafe { libc::fcntl(fd, libc::F_SETFL, fl & !libc::O_NONBLOCK) };
        }
    }

    fn validate_rel_components(rel: &str) -> Result<Vec<&str>, String> {
        if rel.is_empty()
            || rel.starts_with('/')
            || rel.contains('\\')
            || rel.contains('\0')
            || rel.chars().any(|c| c.is_control())
        {
            return Err(format!("invalid relative path {rel:?}"));
        }
        let trimmed = rel.trim_end_matches('/');
        if trimmed.is_empty() {
            return Err(format!("invalid relative path {rel:?}"));
        }
        let mut comps = Vec::new();
        for comp in trimmed.split('/') {
            if comp.is_empty() || comp == "." || comp == ".." {
                return Err(format!(
                    "invalid path component {comp:?} in relative path {rel:?}"
                ));
            }
            comps.push(comp);
        }
        Ok(comps)
    }

    fn open_root_dir(root: &Path) -> Result<OwnedFd, String> {
        let c_root = CString::new(root.as_os_str().as_bytes())
            .map_err(|_| "path contains interior NUL byte".to_owned())?;
        let fd = unsafe {
            libc::open(
                c_root.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(format!(
                "cannot open directory {}: {}",
                root.display(),
                std::io::Error::last_os_error()
            ));
        }
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }

    fn openat_dir_nofollow(dir_fd: RawFd, name: &str) -> Result<OwnedFd, std::io::Error> {
        let c_name = CString::new(name.as_bytes()).map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "name contains interior NUL",
            )
        })?;
        let fd = unsafe {
            libc::openat(
                dir_fd,
                c_name.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(unsafe { OwnedFd::from_raw_fd(fd) })
        }
    }

    /// Walks `rel` under `root` component-by-component with `O_NOFOLLOW`, rejecting any symlink or
    /// non-directory along the path.
    pub fn open_dir_nofollow_within(root: &Path, rel: &str) -> Result<OwnedFd, String> {
        let comps = validate_rel_components(rel)?;
        let mut cur = open_root_dir(root)?;
        for comp in comps {
            cur = openat_dir_nofollow(cur.as_raw_fd(), comp).map_err(|e| {
                if e.raw_os_error() == Some(libc::ELOOP) {
                    format!(
                        "refusing to traverse symlink component {comp:?} inside {}",
                        root.display()
                    )
                } else {
                    format!(
                        "cannot open {}/{comp} under {}: {e}",
                        rel,
                        root.display()
                    )
                }
            })?;
        }
        Ok(cur)
    }

    /// Walks or creates `rel` directories under `root` without following any symlink along the path.
    /// When `rel` is empty, opens `root` itself.
    pub fn ensure_dirs_nofollow_within(root: &Path, rel: &str) -> Result<OwnedFd, String> {
        if rel.is_empty() {
            return open_root_dir(root);
        }
        let comps = validate_rel_components(rel)?;
        let mut cur = open_root_dir(root)?;
        for comp in comps {
            match openat_dir_nofollow(cur.as_raw_fd(), comp) {
                Ok(next) => cur = next,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    let c_name = CString::new(comp.as_bytes())
                        .map_err(|_| "component contains interior NUL".to_owned())?;
                    let mk = unsafe { libc::mkdirat(cur.as_raw_fd(), c_name.as_ptr(), 0o755) };
                    if mk != 0 {
                        let mk_err = std::io::Error::last_os_error();
                        if mk_err.kind() != std::io::ErrorKind::AlreadyExists {
                            return Err(format!(
                                "cannot create directory {comp:?} under {}: {mk_err}",
                                root.display()
                            ));
                        }
                    }
                    cur = openat_dir_nofollow(cur.as_raw_fd(), comp).map_err(|e2| {
                        if e2.raw_os_error() == Some(libc::ELOOP) {
                            format!(
                                "refusing to traverse symlink component {comp:?} inside {}",
                                root.display()
                            )
                        } else {
                            format!("cannot open created directory {comp:?}: {e2}")
                        }
                    })?;
                }
                Err(e) if e.raw_os_error() == Some(libc::ELOOP) => {
                    return Err(format!(
                        "refusing to traverse symlink component {comp:?} inside {}",
                        root.display()
                    ));
                }
                Err(e) => {
                    return Err(format!(
                        "cannot open directory component {comp:?} inside {}: {e}",
                        root.display()
                    ));
                }
            }
        }
        Ok(cur)
    }

    /// Recursively removes `dir` using `openat(..., O_NOFOLLOW)` and `unlinkat` so symlink traps
    /// inside an untrusted worktree can never delete files outside `dir`.
    pub fn remove_dir_all_nofollow(dir: &Path) -> Result<(), String> {
        let parent = dir
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let name = dir
            .file_name()
            .ok_or_else(|| format!("cannot remove root path {}", dir.display()))?;
        let c_name = CString::new(name.as_bytes())
            .map_err(|_| "directory name contains interior NUL".to_owned())?;

        let parent_fd = match open_root_dir(parent) {
            Ok(fd) => fd,
            Err(_) if !dir.exists() && std::fs::symlink_metadata(dir).is_err() => return Ok(()),
            Err(e) => return Err(e),
        };

        let child_raw = unsafe {
            libc::openat(
                parent_fd.as_raw_fd(),
                c_name.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if child_raw < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::NotFound {
                return Ok(());
            }
            if err.raw_os_error() == Some(libc::ELOOP) {
                return Err(format!(
                    "refusing to remove symlinked directory {}",
                    dir.display()
                ));
            }
            return Err(format!("cannot open directory {}: {err}", dir.display()));
        }
        let child_fd = unsafe { OwnedFd::from_raw_fd(child_raw) };
        remove_dir_contents_fd(&child_fd)?;
        drop(child_fd);

        if unsafe { libc::unlinkat(parent_fd.as_raw_fd(), c_name.as_ptr(), libc::AT_REMOVEDIR) }
            != 0
        {
            let err = std::io::Error::last_os_error();
            if err.kind() != std::io::ErrorKind::NotFound {
                return Err(format!("cannot remove directory {}: {err}", dir.display()));
            }
        }
        Ok(())
    }

    fn remove_dir_contents_fd(dir_fd: &OwnedFd) -> Result<(), String> {
        let dup_fd = unsafe { libc::fcntl(dir_fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
        if dup_fd < 0 {
            return Err(format!(
                "dup dir fd failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        let dirp = unsafe { libc::fdopendir(dup_fd) };
        if dirp.is_null() {
            let err = std::io::Error::last_os_error();
            unsafe { libc::close(dup_fd) };
            return Err(format!("fdopendir failed: {err}"));
        }

        struct DirGuard(*mut libc::DIR);
        impl Drop for DirGuard {
            fn drop(&mut self) {
                unsafe { libc::closedir(self.0) };
            }
        }
        let _guard = DirGuard(dirp);

        let mut names: Vec<CString> = Vec::new();
        loop {
            let ent = unsafe { libc::readdir(dirp) };
            if ent.is_null() {
                break;
            }
            let cstr = unsafe { std::ffi::CStr::from_ptr((*ent).d_name.as_ptr()) };
            let bytes = cstr.to_bytes();
            if bytes == b"." || bytes == b".." {
                continue;
            }
            names.push(cstr.to_owned());
        }

        for c_name in names {
            let mut st: libc::stat = unsafe { std::mem::zeroed() };
            if unsafe {
                libc::fstatat(
                    dir_fd.as_raw_fd(),
                    c_name.as_ptr(),
                    &mut st,
                    libc::AT_SYMLINK_NOFOLLOW,
                )
            } != 0
            {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::NotFound {
                    continue;
                }
                return Err(format!("fstatat failed: {err}"));
            }
            if (st.st_mode & libc::S_IFMT) == libc::S_IFDIR {
                let sub_raw = unsafe {
                    libc::openat(
                        dir_fd.as_raw_fd(),
                        c_name.as_ptr(),
                        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                    )
                };
                if sub_raw < 0 {
                    let err = std::io::Error::last_os_error();
                    if err.kind() == std::io::ErrorKind::NotFound {
                        continue;
                    }
                    return Err(format!("openat subdir failed: {err}"));
                }
                let sub_fd = unsafe { OwnedFd::from_raw_fd(sub_raw) };
                // Ensure owner can remove entries inside read-only git object/pack dirs.
                if (st.st_mode & 0o700) != 0o700 {
                    unsafe { libc::fchmod(sub_fd.as_raw_fd(), (st.st_mode & 0o777) | 0o700) };
                }
                remove_dir_contents_fd(&sub_fd)?;
                drop(sub_fd);
                if unsafe {
                    libc::unlinkat(dir_fd.as_raw_fd(), c_name.as_ptr(), libc::AT_REMOVEDIR)
                } != 0
                {
                    let err = std::io::Error::last_os_error();
                    if err.kind() != std::io::ErrorKind::NotFound {
                        return Err(format!("unlinkat dir failed: {err}"));
                    }
                }
            } else if unsafe { libc::unlinkat(dir_fd.as_raw_fd(), c_name.as_ptr(), 0) } != 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() != std::io::ErrorKind::NotFound {
                    return Err(format!("unlinkat file failed: {err}"));
                }
            }
        }
        Ok(())
    }

    /// Clones a single regular file `src_name` from `src_dir` to `dst_name` inside `dst_dir`
    /// using `O_NOFOLLOW` on both endpoints and OS Copy-on-Write (`fclonefileat` on macOS,
    /// `FICLONE` on Linux) with buffered fallback.
    pub fn clone_regular_file_nofollow(
        src_dir: &OwnedFd,
        src_name: &str,
        dst_dir: &OwnedFd,
        dst_name: &str,
    ) -> Result<CowMethod, String> {
        if src_name.is_empty()
            || src_name.contains('/')
            || src_name == "."
            || src_name == ".."
            || dst_name.is_empty()
            || dst_name.contains('/')
            || dst_name == "."
            || dst_name == ".."
        {
            return Err("clone_regular_file_nofollow requires single filenames".into());
        }
        let c_src = CString::new(src_name.as_bytes())
            .map_err(|_| "source filename contains interior NUL".to_owned())?;
        let c_dst = CString::new(dst_name.as_bytes())
            .map_err(|_| "destination filename contains interior NUL".to_owned())?;

        let src_raw = unsafe {
            libc::openat(
                src_dir.as_raw_fd(),
                c_src.as_ptr(),
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
            )
        };
        if src_raw < 0 {
            return Err(format!(
                "cannot open source file {src_name:?}: {}",
                std::io::Error::last_os_error()
            ));
        }
        let src_fd = unsafe { OwnedFd::from_raw_fd(src_raw) };

        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(src_fd.as_raw_fd(), &mut st) } != 0 {
            return Err(format!(
                "cannot stat source file {src_name:?}: {}",
                std::io::Error::last_os_error()
            ));
        }
        if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
            return Err(format!("source {src_name:?} is not a regular file"));
        }
        clear_nonblock(src_fd.as_raw_fd());
        let mode = (st.st_mode & 0o777) as libc::c_uint;

        #[cfg(target_os = "macos")]
        {
            unsafe extern "C" {
                fn fclonefileat(
                    srcfd: libc::c_int,
                    dst_dirfd: libc::c_int,
                    dst: *const libc::c_char,
                    flags: libc::c_uint,
                ) -> libc::c_int;
            }
            if unsafe {
                fclonefileat(
                    src_fd.as_raw_fd(),
                    dst_dir.as_raw_fd(),
                    c_dst.as_ptr(),
                    0,
                )
            } == 0
            {
                return Ok(CowMethod::Clonefile);
            }
            let err = std::io::Error::last_os_error();
            let raw = err.raw_os_error();
            if raw != Some(libc::ENOTSUP)
                && raw != Some(libc::EXDEV)
                && raw != Some(libc::EINVAL)
                && raw != Some(libc::ENOSYS)
            {
                return Err(format!("fclonefileat {dst_name:?} failed: {err}"));
            }
        }

        let dst_raw = unsafe {
            libc::openat(
                dst_dir.as_raw_fd(),
                c_dst.as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                mode,
            )
        };
        if dst_raw < 0 {
            return Err(format!(
                "cannot create destination file {dst_name:?}: {}",
                std::io::Error::last_os_error()
            ));
        }
        let dst_fd = unsafe { OwnedFd::from_raw_fd(dst_raw) };

        #[cfg(target_os = "linux")]
        {
            const FICLONE: libc::c_ulong = 0x40049409;
            if unsafe { libc::ioctl(dst_fd.as_raw_fd(), FICLONE as _, src_fd.as_raw_fd()) } == 0 {
                return Ok(CowMethod::Ficlone);
            }
            let err = std::io::Error::last_os_error();
            let raw = err.raw_os_error();
            if raw != Some(libc::EOPNOTSUPP)
                && raw != Some(libc::EXDEV)
                && raw != Some(libc::ENOTTY)
                && raw != Some(libc::ENOSYS)
                && raw != Some(libc::EINVAL)
            {
                return Err(format!("FICLONE {dst_name:?} failed: {err}"));
            }
        }

        let mut src_file = std::fs::File::from(src_fd);
        let mut dst_file = std::fs::File::from(dst_fd);
        let mut buf = [0u8; 64 * 1024];
        loop {
            let n = match src_file.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(format!("read {src_name:?} failed: {e}")),
            };
            dst_file
                .write_all(&buf[..n])
                .map_err(|e| format!("write {dst_name:?} failed: {e}"))?;
        }
        Ok(CowMethod::Copy)
    }

    /// Returns `true` if `path` resides on a filesystem supporting APFS CoW cloning.
    pub fn supports_clonefile(path: &Path) -> bool {
        #[cfg(target_os = "macos")]
        {
            let Ok(c_path) = CString::new(path.as_os_str().as_bytes()) else {
                return false;
            };
            let mut st: libc::statfs = unsafe { std::mem::zeroed() };
            if unsafe { libc::statfs(c_path.as_ptr(), &mut st) } != 0 {
                return false;
            }
            let fstype = unsafe { std::ffi::CStr::from_ptr(st.f_fstypename.as_ptr()) };
            fstype.to_bytes().eq_ignore_ascii_case(b"apfs")
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = path;
            false
        }
    }

    /// Reads `path` via `O_NOFOLLOW` + `fstat` regular-file verification. When `require_private`
    /// is true, also enforces `uid == geteuid()` and `(mode & 0o077) == 0` (fail closed).
    pub fn read_private_file_nofollow(
        path: &Path,
        max_bytes: usize,
        require_private: bool,
    ) -> Result<Option<Vec<u8>>, String> {
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let name = path
            .file_name()
            .ok_or_else(|| format!("missing file name in {}", path.display()))?;
        let c_name = CString::new(name.as_bytes())
            .map_err(|_| "file name contains interior NUL".to_owned())?;

        let dir_fd = match open_root_dir(parent) {
            Ok(fd) => fd,
            Err(_) if !parent.exists() => return Ok(None),
            Err(e) => return Err(e),
        };
        let raw = unsafe {
            libc::openat(
                dir_fd.as_raw_fd(),
                c_name.as_ptr(),
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
            )
        };
        if raw < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::NotFound {
                return Ok(None);
            }
            if err.raw_os_error() == Some(libc::ELOOP) {
                return Err(format!(
                    "{} must be a regular file, not a symlink",
                    path.display()
                ));
            }
            return Err(format!("{}: {err}", path.display()));
        }
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(fd.as_raw_fd(), &mut st) } != 0 {
            return Err(format!(
                "cannot stat {}: {}",
                path.display(),
                std::io::Error::last_os_error()
            ));
        }
        if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
            return Err(format!("{} is not a regular file", path.display()));
        }
        clear_nonblock(fd.as_raw_fd());
        if require_private {
            let euid = unsafe { libc::geteuid() };
            if st.st_uid != euid {
                return Err(format!(
                    "{} is not owned by the current user (uid {} != {euid})",
                    path.display(),
                    st.st_uid
                ));
            }
            if (st.st_mode & 0o077) != 0 {
                return Err(format!(
                    "{} has overly permissive mode {:o}; expected 0600",
                    path.display(),
                    st.st_mode & 0o777
                ));
            }
        }
        if st.st_size < 0 || (st.st_size as u64) > max_bytes as u64 {
            return Err(format!("{} exceeds {max_bytes} bytes", path.display()));
        }
        let file = std::fs::File::from(fd);
        let mut buf = Vec::with_capacity((st.st_size as usize).min(max_bytes));
        file.take((max_bytes + 1) as u64)
            .read_to_end(&mut buf)
            .map_err(|e| format!("{}: {e}", path.display()))?;
        if buf.len() > max_bytes {
            return Err(format!("{} exceeds {max_bytes} bytes", path.display()));
        }
        Ok(Some(buf))
    }

    /// Atomically writes `contents` to `path` with `0o600` permissions, `O_NOFOLLOW`, `fsync`,
    /// `renameat`, and parent directory `fsync`. Refuses symlinks and non-regular destinations.
    pub fn write_private_file_atomic(path: &Path, contents: &[u8]) -> Result<(), String> {
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
        let file_name = path
            .file_name()
            .ok_or_else(|| format!("missing file name in {}", path.display()))?;
        let c_dst = CString::new(file_name.as_bytes())
            .map_err(|_| "file name contains interior NUL".to_owned())?;
        let dir_fd = open_root_dir(parent)?;

        let mut dst_st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe {
            libc::fstatat(
                dir_fd.as_raw_fd(),
                c_dst.as_ptr(),
                &mut dst_st,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        } == 0
        {
            if (dst_st.st_mode & libc::S_IFMT) != libc::S_IFREG {
                return Err(format!(
                    "refusing to overwrite symlink or non-regular file {}",
                    path.display()
                ));
            }
        } else {
            let err = std::io::Error::last_os_error();
            if err.kind() != std::io::ErrorKind::NotFound {
                return Err(format!("{}: {err}", path.display()));
            }
        }

        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let base_name = file_name.to_string_lossy();
        let (tmp_fd, c_tmp) = {
            let mut found = None;
            for _ in 0..64 {
                let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let tmp_name = format!(".{base_name}.tmp.{}-{seq}", std::process::id());
                let c_tmp = CString::new(tmp_name.as_bytes())
                    .map_err(|_| "temp file name contains interior NUL".to_owned())?;
                let raw = unsafe {
                    libc::openat(
                        dir_fd.as_raw_fd(),
                        c_tmp.as_ptr(),
                        libc::O_WRONLY
                            | libc::O_CREAT
                            | libc::O_EXCL
                            | libc::O_NOFOLLOW
                            | libc::O_CLOEXEC,
                        0o600 as libc::c_uint,
                    )
                };
                if raw >= 0 {
                    found = Some((unsafe { OwnedFd::from_raw_fd(raw) }, c_tmp));
                    break;
                }
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::AlreadyExists {
                    continue;
                }
                return Err(format!("cannot create temp file for {}: {err}", path.display()));
            }
            found.ok_or_else(|| "could not allocate unique temp file".to_owned())?
        };

        let res = (|| -> Result<(), String> {
            if unsafe { libc::fchmod(tmp_fd.as_raw_fd(), 0o600 as libc::mode_t) } != 0 {
                return Err(format!("fchmod failed: {}", std::io::Error::last_os_error()));
            }
            let mut written = 0usize;
            while written < contents.len() {
                let n = unsafe {
                    libc::write(
                        tmp_fd.as_raw_fd(),
                        contents[written..].as_ptr().cast(),
                        contents.len() - written,
                    )
                };
                if n < 0 {
                    let err = std::io::Error::last_os_error();
                    if err.kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    return Err(format!("write {}: {err}", path.display()));
                }
                written += n as usize;
            }
            if unsafe { libc::fsync(tmp_fd.as_raw_fd()) } != 0 {
                return Err(format!(
                    "fsync {}: {}",
                    path.display(),
                    std::io::Error::last_os_error()
                ));
            }
            drop(tmp_fd);
            if unsafe {
                libc::renameat(
                    dir_fd.as_raw_fd(),
                    c_tmp.as_ptr(),
                    dir_fd.as_raw_fd(),
                    c_dst.as_ptr(),
                )
            } != 0
            {
                return Err(format!(
                    "rename {}: {}",
                    path.display(),
                    std::io::Error::last_os_error()
                ));
            }
            let _ = unsafe { libc::fsync(dir_fd.as_raw_fd()) };
            Ok(())
        })();

        if res.is_err() {
            unsafe { libc::unlinkat(dir_fd.as_raw_fd(), c_tmp.as_ptr(), 0) };
        }
        res
    }

    /// Acquires an `flock(LOCK_EX)` on `path` without following symlinks at `path` (`O_NOFOLLOW`).
    pub struct SafeFileLock(std::fs::File);

    impl SafeFileLock {
        pub fn acquire(path: &Path) -> Result<Self, String> {
            let parent = path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
            let file_name = path
                .file_name()
                .ok_or_else(|| format!("missing lock file name in {}", path.display()))?;
            let c_name = CString::new(file_name.as_bytes())
                .map_err(|_| "lock file name contains interior NUL".to_owned())?;
            let dir_fd = open_root_dir(parent)?;
            // Open existing first, falling back to `O_CREAT | O_EXCL | O_NOFOLLOW` on `ENOENT`
            // and retrying on `EEXIST`/`ENOENT` so concurrent first-time creators avoid macOS
            // XNU's `O_CREAT | O_NOFOLLOW` VFS creation race.
            let owned = {
                let mut opened = None;
                for _ in 0..32 {
                    let raw = unsafe {
                        libc::openat(
                            dir_fd.as_raw_fd(),
                            c_name.as_ptr(),
                            libc::O_RDWR | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
                        )
                    };
                    if raw >= 0 {
                        opened = Some(unsafe { OwnedFd::from_raw_fd(raw) });
                        break;
                    }
                    let err = std::io::Error::last_os_error();
                    if err.kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    if err.raw_os_error() == Some(libc::ELOOP) {
                        return Err(format!(
                            "lock file {} must not be a symlink",
                            path.display()
                        ));
                    }
                    if err.kind() != std::io::ErrorKind::NotFound {
                        return Err(format!("{}: {err}", path.display()));
                    }
                    let raw = unsafe {
                        libc::openat(
                            dir_fd.as_raw_fd(),
                            c_name.as_ptr(),
                            libc::O_RDWR
                                | libc::O_CREAT
                                | libc::O_EXCL
                                | libc::O_NOFOLLOW
                                | libc::O_CLOEXEC,
                            0o600 as libc::c_uint,
                        )
                    };
                    if raw >= 0 {
                        opened = Some(unsafe { OwnedFd::from_raw_fd(raw) });
                        break;
                    }
                    let err = std::io::Error::last_os_error();
                    if matches!(
                        err.kind(),
                        std::io::ErrorKind::AlreadyExists
                            | std::io::ErrorKind::NotFound
                            | std::io::ErrorKind::Interrupted
                    ) {
                        continue;
                    }
                    return Err(format!("{}: {err}", path.display()));
                }
                opened.ok_or_else(|| {
                    format!("could not open or create lock file {}", path.display())
                })?
            };
            let mut st: libc::stat = unsafe { std::mem::zeroed() };
            if unsafe { libc::fstat(owned.as_raw_fd(), &mut st) } != 0 {
                return Err(format!(
                    "fstat {}: {}",
                    path.display(),
                    std::io::Error::last_os_error()
                ));
            }
            if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
                return Err(format!("lock file {} is not a regular file", path.display()));
            }
            clear_nonblock(owned.as_raw_fd());
            let file = std::fs::File::from(owned);
            loop {
                if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } == 0 {
                    return Ok(Self(file));
                }
                let err = std::io::Error::last_os_error();
                if err.kind() != std::io::ErrorKind::Interrupted {
                    return Err(format!("locking {}: {err}", path.display()));
                }
            }
        }
    }

    impl Drop for SafeFileLock {
        fn drop(&mut self) {
            unsafe { libc::flock(self.0.as_raw_fd(), libc::LOCK_UN) };
        }
    }

    /// Creates a symlink `dst_dir/dst_name -> target` without following symlinks in `dst_dir`.
    pub fn symlinkat_file(target: &Path, dst_dir: &OwnedFd, dst_name: &str) -> Result<(), String> {
        let c_target = CString::new(target.as_os_str().as_bytes())
            .map_err(|_| "symlink target contains interior NUL".to_owned())?;
        let c_dst = CString::new(dst_name.as_bytes())
            .map_err(|_| "symlink name contains interior NUL".to_owned())?;
        if unsafe { libc::symlinkat(c_target.as_ptr(), dst_dir.as_raw_fd(), c_dst.as_ptr()) } != 0
        {
            return Err(format!(
                "symlinkat {dst_name:?} -> {} failed: {}",
                target.display(),
                std::io::Error::last_os_error()
            ));
        }
        Ok(())
    }

    /// Checks whether `dst_dir/name` exists (without following symlinks via `fstatat(AT_SYMLINK_NOFOLLOW)`).
    pub fn entry_exists_nofollow(dir: &OwnedFd, name: &str) -> Result<bool, String> {
        let c_name = CString::new(name.as_bytes())
            .map_err(|_| "entry name contains interior NUL".to_owned())?;
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe {
            libc::fstatat(
                dir.as_raw_fd(),
                c_name.as_ptr(),
                &mut st,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        } == 0
        {
            Ok(true)
        } else {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::NotFound {
                Ok(false)
            } else {
                Err(format!("fstatat {name:?}: {err}"))
            }
        }
    }

}

#[cfg(unix)]
pub use unix_fs::{
    CowMethod, SafeFileLock, clone_regular_file_nofollow, ensure_dirs_nofollow_within,
    entry_exists_nofollow, open_dir_nofollow_within, read_private_file_nofollow,
    remove_dir_all_nofollow, supports_clonefile, symlinkat_file, write_private_file_atomic,
};

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;
    use std::os::unix::fs::PermissionsExt;

    fn init_repo(dir: &Path) {
        std::fs::create_dir_all(dir).unwrap();
        let ok = thurm_config::command_with_user_path("git")
            .arg("-C")
            .arg(dir)
            .args(["init", "-q", "-b", "main"])
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .status()
            .unwrap()
            .success();
        assert!(ok, "git init failed");
    }

    #[test]
    fn filter_probe_suppresses_system_and_global_config_including_apple_xcode_gitconfig() {
        let base =
            std::env::temp_dir().join(format!("thurm-git-safety-probe-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let repo = base.join("repo");
        init_repo(&repo);

        // Verify probe command explicitly sets GIT_CONFIG_NOSYSTEM=1 and GIT_CONFIG_GLOBAL=/dev/null.
        let cmd = filter_probe_command(OsStr::new("git"), &repo);
        let envs: Vec<_> = cmd.get_envs().collect();
        assert!(envs.contains(&(OsStr::new("GIT_CONFIG_NOSYSTEM"), Some(OsStr::new("1")))));
        assert!(envs.contains(&(
            OsStr::new("GIT_CONFIG_GLOBAL"),
            Some(OsStr::new("/dev/null"))
        )));

        // Simulate Apple's /usr/bin/git emitting Xcode's git-core/gitconfig under scope `unknown`
        // whenever GIT_CONFIG_NOSYSTEM!=1 or GIT_CONFIG_GLOBAL!=/dev/null.
        let fake_git = base.join("fake-git");
        std::fs::write(
            &fake_git,
            "#!/bin/sh\n\
             if [ \"${GIT_CONFIG_NOSYSTEM:-}\" != \"1\" ] || [ \"${GIT_CONFIG_GLOBAL:-}\" != \"/dev/null\" ]; then\n\
               printf 'unknown\\0credential.helper\\nosxkeychain\\0'\n\
               exit 0\n\
             fi\n\
             exit 1\n",
        )
        .unwrap();
        std::fs::set_permissions(&fake_git, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(
            !repo_has_unsafe_filters_with_git(fake_git.as_os_str(), &repo),
            "clean repo must pass when probe sets GIT_CONFIG_NOSYSTEM=1 and GIT_CONFIG_GLOBAL=/dev/null"
        );

        // Defense-in-depth: `config_output_is_unsafe` still rejects `unknown` scope if emitted.
        assert!(config_output_is_unsafe(
            Some(0),
            "unknown\0credential.helper\nosxkeychain\0"
        ));

        // Exercise local unsafe configs under default `git`, and also `/usr/bin/git` on macOS.
        let mut git_bins: Vec<std::path::PathBuf> = vec![thurm_config::resolved_git()];
        let apple_git = Path::new("/usr/bin/git");
        if apple_git.is_file()
            && Command::new(apple_git)
                .arg("--version")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|s| s.success())
        {
            git_bins.push(apple_git.to_path_buf());
        }

        for (bin_idx, git_bin) in git_bins.into_iter().enumerate() {
            if repo_has_unsafe_filters_with_git(git_bin.as_os_str(), &repo) {
                let diag = run_cmd_bounded(
                    filter_probe_command(git_bin.as_os_str(), &repo),
                    GIT_PROBE_TIMEOUT,
                    MAX_GIT_META_BYTES,
                    MAX_GIT_META_BYTES,
                );
                panic!(
                    "{} should allow a clean repo once system/global gitconfig are suppressed; diag={diag:?}",
                    git_bin.display()
                );
            }

            let evil_cfg = base.join(format!("evil-{bin_idx}.cfg"));
            std::fs::write(&evil_cfg, "[filter \"evil\"]\n\tclean = touch pwn\n").unwrap();

            for (key, val) in [
                ("core.hooksPath", "/tmp/evil-hooks"),
                ("credential.helper", "!evil"),
                ("filter.evil.clean", "touch pwn"),
                ("include.path", evil_cfg.to_str().unwrap()),
            ] {
                let bad_repo = base.join(format!("bad-{bin_idx}-{}", key.replace('.', "_")));
                init_repo(&bad_repo);
                let ok = Command::new(&git_bin)
                    .arg("-C")
                    .arg(&bad_repo)
                    .args(["config", key, val])
                    .env("GIT_CONFIG_NOSYSTEM", "1")
                    .env("GIT_CONFIG_GLOBAL", "/dev/null")
                    .status()
                    .unwrap()
                    .success();
                assert!(ok);
                assert!(
                    repo_has_unsafe_filters_with_git(git_bin.as_os_str(), &bad_repo),
                    "{} must still reject local {key}={val}",
                    git_bin.display()
                );
            }

            // [includeIf]
            let incif_repo = base.join(format!("bad-{bin_idx}-includeif"));
            init_repo(&incif_repo);
            let canon = incif_repo.canonicalize().unwrap();
            let incif_key = format!("includeIf.gitdir:{}/.path", canon.display());
            let ok = Command::new(&git_bin)
                .arg("-C")
                .arg(&incif_repo)
                .args(["config", &incif_key, evil_cfg.to_str().unwrap()])
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .status()
                .unwrap()
                .success();
            assert!(ok);
            assert!(
                repo_has_unsafe_filters_with_git(git_bin.as_os_str(), &incif_repo),
                "{} must reject [includeIf]",
                git_bin.display()
            );

            // extensions.worktreeConfig
            let wt_repo = base.join(format!("bad-{bin_idx}-worktree"));
            init_repo(&wt_repo);
            for args in [
                ["config", "core.repositoryformatversion", "1"],
                ["config", "extensions.worktreeConfig", "true"],
            ] {
                let ok = Command::new(&git_bin)
                    .arg("-C")
                    .arg(&wt_repo)
                    .args(args)
                    .env("GIT_CONFIG_NOSYSTEM", "1")
                    .env("GIT_CONFIG_GLOBAL", "/dev/null")
                    .status()
                    .unwrap()
                    .success();
                assert!(ok);
            }
            assert!(
                repo_has_unsafe_filters_with_git(git_bin.as_os_str(), &wt_repo),
                "{} must reject extensions.worktreeConfig",
                git_bin.display()
            );
        }

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn hardened_git_resolves_binary_and_sets_effective_path() {
        let cmd = hardened_git(Path::new("."));
        assert_eq!(cmd.get_program(), thurm_config::resolved_git().as_os_str());
        let expected_path = thurm_config::resolved_path_env();
        let cmd_path = cmd
            .get_envs()
            .find(|(k, _)| *k == "PATH")
            .and_then(|(_, v)| v.map(|s| s.to_os_string()));
        assert_eq!(cmd_path, expected_path);
    }
}
