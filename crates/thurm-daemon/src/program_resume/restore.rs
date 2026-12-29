//! Single-use resume tickets, directory/executable pinning, and `--exec-resume` execution.

use std::ffi::CString;
use std::io::Read;
use std::path::Path;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::persist::SavedLaunchEvidence;
use crate::procinfo;

use super::trust::others_can_change_file;
use super::*;

// ---------------------------------------------------------------------------------------------
// Single-use resume ticket & shell-safe executor (`thurmd --exec-resume <ticket>`)
// ---------------------------------------------------------------------------------------------

/// What a restored pane runs, held by the daemon until `thurmd --exec-resume` redeems the
/// pane's ticket ([`thurm_proto::Request::TakeResume`]): never written to disk.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct ResumeExecSpec {
    pub argv: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default)]
    pub require_cwd: bool,
    /// The `(device, inode)` `cwd` had when restore checked it: the helper enters the directory
    /// only if it still is that one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd_id: Option<(u64, u64)>,
    /// Canonical directories the program must resolve into (the rule that trusted it matched
    /// the owner's executable): the helper runs only a program found there. Empty: any.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exe_dirs: Vec<String>,
    /// Allowlisted environment variables to restore for this program (never persisted in plain
    /// text or typed into a shell).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub env: Vec<(String, String)>,
}

/// Validates restored environment variables against count/byte caps, syntax, duplicates, and
/// hard denylist.
pub fn validate_exec_env(env: &[(String, String)]) -> Result<(), &'static str> {
    if env.len() > thurm_config::MAX_ENV_VARS {
        return Err("too many resume environment variables");
    }
    let mut seen = std::collections::HashSet::with_capacity(env.len());
    let mut total = 0usize;
    for (k, v) in env {
        if !thurm_config::is_valid_env_name(k) || thurm_config::is_hard_denied_env(k) {
            return Err("invalid or denied resume environment variable name");
        }
        if !seen.insert(k.as_str()) {
            return Err("duplicate resume environment variable name");
        }
        if !thurm_config::is_valid_env_value(v) {
            return Err("invalid or oversized resume environment variable value");
        }
        total = total.saturating_add(k.len() + v.len());
        if total > thurm_config::MAX_ENV_TOTAL_BYTES {
            return Err("resume environment exceeds size limit");
        }
    }
    Ok(())
}

/// How long a restored pane's ticket waits for its shell to redeem it.
pub const TICKET_TTL: Duration = Duration::from_secs(600);

/// A fresh single-use ticket: 32 lowercase hex characters from the OS random source.
pub fn generate_ticket() -> std::io::Result<String> {
    let mut rnd = [0u8; 16];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut rnd)?;
    Ok(rnd.iter().map(|b| format!("{b:02x}")).collect())
}

/// Whether `s` has the shape [`generate_ticket`] makes.
pub fn is_ticket(s: &str) -> bool {
    s.len() == 32 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Compares two tickets in constant time.
pub fn ticket_eq(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes()
            .zip(b.bytes())
            .fold(0u8, |acc, (x, y)| acc | (x ^ y))
            == 0
}

/// The `(device, inode)` of the directory at `path`, following symlinks.
pub fn dir_identity(path: &str) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::metadata(path).ok()?;
    meta.is_dir().then(|| (meta.dev(), meta.ino()))
}

/// The directories a program a rule trusted by the owner's executable must still be found in
/// on restore (see [`pin_dirs`]), from what was saved: the script's directory is the one its
/// launcher resolved to when the report was accepted, never followed again. Empty (no pin can
/// hold) when an interpreter's script was saved without that target.
pub fn saved_pin_dirs(process_exe: &str, launch: Option<&SavedLaunchEvidence>) -> Vec<String> {
    let script = launch.and_then(|l| l.script.as_ref());
    let target = launch.and_then(|l| l.script_target.as_deref());
    if script.is_some() && target.is_none() {
        return Vec::new();
    }
    pin_dirs(process_exe, target)
}

/// The canonical directories holding the owner's executable and, for an interpreter, its
/// script: a program a rule trusted by its executable must still be found in one of them
/// (an update that replaces the file, or adds a version beside it, stays there).
/// `process_exe` and `script_target` are canonical as the OS and the daemon resolved them when
/// the report was accepted, and are not resolved again: a directory on the way replaced by a
/// symlink since would move the pin with it. Such an executable directory, one that no longer
/// resolves to itself, pins nothing (the program is not resumed).
pub fn pin_dirs(process_exe: &str, script_target: Option<&str>) -> Vec<String> {
    let exe_dir = Path::new(process_exe)
        .parent()
        .filter(|_| process_exe.starts_with('/'))
        .filter(|d| std::fs::canonicalize(d).is_ok_and(|c| c == *d))
        .map(Path::to_path_buf);
    let script_dir = script_target
        .filter(|s| s.starts_with('/'))
        .and_then(|f| Path::new(f).parent().map(Path::to_path_buf));
    let mut out: Vec<String> = Vec::new();
    for dir in exe_dir.into_iter().chain(script_dir) {
        let dir = dir.display().to_string();
        if !out.contains(&dir) {
            out.push(dir);
        }
    }
    out
}

/// Asks the daemon for the command behind `ticket`; it answers once.
fn take_resume(ticket: &str) -> Result<ResumeExecSpec, String> {
    use thurm_proto::{Request, Response};
    if !is_ticket(ticket) {
        return Err("invalid resume ticket".into());
    }
    let client = thurm_client::Client::connect(
        thurm_client::ConnectOptions {
            client_name: "thurmd-resume",
            ..Default::default()
        },
        |_| {},
        || {},
    )
    .map_err(|e| format!("cannot reach the daemon: {e}"))?;
    let answer = client.request(Request::TakeResume {
        ticket: ticket.to_owned(),
    });
    drop(client);
    let json = match answer {
        Ok(Response::Text(json)) => json,
        Ok(_) => return Err("unexpected answer from the daemon".into()),
        Err(e) => return Err(e.to_string()),
    };
    let spec: ResumeExecSpec =
        serde_json::from_str(&json).map_err(|e| format!("invalid resume command: {e}"))?;
    if !validate_argv(&spec.argv) {
        return Err("invalid resume argv".into());
    }
    if let Some(dir) = &spec.cwd
        && !is_valid_cwd(dir)
    {
        return Err("invalid resume cwd".into());
    }
    if let Err(e) = validate_exec_env(&spec.env) {
        return Err(e.into());
    }
    Ok(spec)
}

/// Enters `dir`; with `id`, only if it still is the directory restore checked, through the
/// handle that was verified.
pub(super) fn enter_dir(dir: &str, id: Option<(u64, u64)>) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    let Some((dev, ino)) = id else {
        return std::env::set_current_dir(dir);
    };
    let fd = open_dir_for_search(dir)?;
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd.as_raw_fd(), &mut st) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    if st.st_dev as u64 != dev || st.st_ino as u64 != ino {
        return Err(std::io::Error::other("it changed since it was checked"));
    }
    if unsafe { libc::fchdir(fd.as_raw_fd()) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// A handle on the directory `dir` good for `fstat` and `fchdir`, needing only the permission
/// to search it (as `chdir` does), not to list it.
pub(super) fn open_dir_for_search(dir: &str) -> std::io::Result<std::os::fd::OwnedFd> {
    use std::os::fd::{FromRawFd, OwnedFd};
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let flags = libc::O_PATH | libc::O_DIRECTORY;
    #[cfg(target_os = "macos")]
    let flags = libc::O_SEARCH;
    #[cfg(not(any(target_os = "linux", target_os = "android", target_os = "macos")))]
    let flags = libc::O_RDONLY | libc::O_DIRECTORY;
    let c = CString::new(dir).map_err(std::io::Error::other)?;
    let mut fd = unsafe { libc::open(c.as_ptr(), flags | libc::O_CLOEXEC) };
    // A kernel without search-only opens refuses the flag: open it for reading instead.
    if fd < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINVAL) {
        let read = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC;
        fd = unsafe { libc::open(c.as_ptr(), read) };
    }
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// The program to run when it must be found in `exe_dirs`: the first `program` on the absolute
/// entries of `PATH` (or `program` itself when it holds a `/`), canonical, and only if it is
/// in one of `exe_dirs`. Like a shell's lookup, an entry holding no executable file by that
/// name (a directory, a dangling symlink, a file without execute permission) is passed over;
/// a same-named executable found first elsewhere is refused, never skipped.
pub(super) fn pinned_program(
    program: &str,
    path: Option<&std::ffi::OsStr>,
    exe_dirs: &[String],
) -> Result<String, String> {
    use std::os::unix::ffi::OsStrExt;
    let check = |candidate: &Path| -> Result<String, String> {
        let canon = std::fs::canonicalize(candidate).map_err(|e| e.to_string())?;
        // Compared and returned exactly: a path that isn't UTF-8 is not one of `exe_dirs`.
        let canon = canon.to_str();
        let dir = canon.and_then(|c| Path::new(c).parent()?.to_str());
        if let (Some(canon), Some(dir)) = (canon, dir)
            && exe_dirs.iter().any(|d| d == dir)
        {
            // The trusted directory is not enough in a shared installation: nobody else may
            // change the program or swap it on the way from `/`.
            if others_can_change_file(Path::new(canon)) {
                return Err(format!(
                    "{} can be changed by another user",
                    escape_display(canon)
                ));
            }
            Ok(canon.to_owned())
        } else {
            Err(format!(
                "{} is not the program that was trusted",
                escape_display(&candidate.display().to_string())
            ))
        }
    };
    if program.contains('/') {
        return check(Path::new(program));
    }
    let path = path.map_or(&b"/usr/bin:/bin"[..], |p| p.as_bytes());
    for dir in path.split(|&b| b == b':') {
        // A relative entry would resolve against the directory just entered.
        if !dir.starts_with(b"/") {
            continue;
        }
        let candidate = Path::new(std::ffi::OsStr::from_bytes(dir)).join(program);
        if is_executable_file(&candidate) {
            return check(&candidate);
        }
    }
    Err("not found".into())
}

/// Whether `path` is (or links to) a regular file this process may execute.
fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    std::fs::metadata(path).is_ok_and(|m| m.is_file())
        && CString::new(path.as_os_str().as_bytes())
            .is_ok_and(|c| unsafe { libc::access(c.as_ptr(), libc::X_OK) } == 0)
}

/// Runs the command behind a restored pane's ticket (never returns on success).
///
/// Zero shell parsing: `argv` elements are passed verbatim to `execv`, bypassing shell aliases,
/// functions, and builtins, while inheriting the shell's full environment (`PATH`, `direnv`,
/// etc.). A bare program name is looked up on `PATH` like `execvp` does, but a file the kernel
/// cannot execute (no `#!` line) is refused instead of being run by `/bin/sh`.
///
/// `fallback_shell` (the configured shell's program and arguments, empty for none) starts
/// instead when the resume fails.
pub fn exec_resume(ticket: &str, fallback_shell: &[String]) -> ! {
    let fail = |code: i32| -> ! { resume_failed(code, fallback_shell) };
    let spec = match take_resume(ticket) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("thurm: resume failed: {e}");
            fail(1);
        }
    };
    if let Some(dir) = &spec.cwd
        && let Err(e) = enter_dir(dir, spec.cwd_id)
        && spec.require_cwd
    {
        eprintln!(
            "thurm: cannot resume {}: directory {} unavailable: {e}",
            escape_display(&spec.argv[0]),
            escape_display(dir)
        );
        fail(1);
    }
    let mut cstrings = Vec::with_capacity(spec.argv.len());
    for arg in &spec.argv {
        match CString::new(arg.as_bytes()) {
            Ok(c) => cstrings.push(c),
            Err(_) => {
                eprintln!("thurm: resume argument contains NUL byte");
                fail(1);
            }
        }
    }
    let mut ptrs: Vec<*const libc::c_char> = cstrings.iter().map(|c| c.as_ptr()).collect();
    ptrs.push(std::ptr::null());
    // Rust's runtime ignores SIGPIPE, and `execv` keeps ignored signals: the program gets the
    // default action, as a program the shell starts does. The rest come as the shell set them.
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) };
    let path = std::env::var_os("PATH");
    let program = if spec.exe_dirs.is_empty() {
        spec.argv[0].clone()
    } else {
        match pinned_program(&spec.argv[0], path.as_deref(), &spec.exe_dirs) {
            Ok(p) => p,
            Err(e) => {
                eprintln!(
                    "thurm: cannot resume {}: {e}",
                    escape_display(&spec.argv[0])
                );
                fail(127);
            }
        }
    };
    let err = if spec.env.is_empty() {
        exec_no_shell_fallback(&program, path.as_deref(), |prog| {
            unsafe { libc::execv(prog.as_ptr(), ptrs.as_ptr()) };
            std::io::Error::last_os_error()
        })
    } else {
        let Some(env_cstrings) = build_exec_envp(&spec.env) else {
            eprintln!("thurm: resume environment contains invalid bytes");
            fail(1);
        };
        let mut env_ptrs: Vec<*const libc::c_char> =
            env_cstrings.iter().map(|c| c.as_ptr()).collect();
        env_ptrs.push(std::ptr::null());
        exec_no_shell_fallback(&program, path.as_deref(), |prog| {
            unsafe { libc::execve(prog.as_ptr(), ptrs.as_ptr(), env_ptrs.as_ptr()) };
            std::io::Error::last_os_error()
        })
    };
    let code = match err.raw_os_error() {
        Some(libc::EACCES | libc::ENOEXEC) => 126,
        _ => 127,
    };
    let err = if err.raw_os_error() == Some(libc::ENOEXEC) {
        "not an executable or a script with a #! line".to_owned()
    } else {
        err.to_string()
    };
    eprintln!(
        "thurm: cannot resume {}: {}",
        escape_display(&spec.argv[0]),
        err
    );
    fail(code);
}

/// Builds a null-terminated `envp` `CString` vector by snapshotting `std::env::vars_os()`
/// and overlaying validated `overrides`.
pub(super) fn build_exec_envp(overrides: &[(String, String)]) -> Option<Vec<CString>> {
    use std::collections::BTreeMap;
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;
    validate_exec_env(overrides).ok()?;
    let mut merged: BTreeMap<OsString, OsString> = std::env::vars_os().collect();
    for (k, v) in overrides {
        merged.insert(OsString::from(k), OsString::from(v));
    }
    let mut out = Vec::with_capacity(merged.len());
    for (k, v) in merged {
        let mut entry = k.into_vec();
        entry.push(b'=');
        entry.extend_from_slice(&v.into_vec());
        out.push(CString::new(entry).ok()?);
    }
    Some(out)
}

/// A resume that failed: ends with `code`, or, for a pane whose only process this is
/// (`fallback_shell`: program and arguments), starts that shell instead so the pane and the
/// reason above stay.
fn resume_failed(code: i32, fallback_shell: &[String]) -> ! {
    let argv: Option<Vec<CString>> = fallback_shell
        .iter()
        .map(|a| CString::new(a.as_bytes()).ok())
        .collect();
    if let Some(shell) = fallback_shell.first()
        && let Some(argv) = argv
    {
        eprintln!("thurm: starting {} instead", escape_display(shell));
        let mut ptrs: Vec<*const libc::c_char> = argv.iter().map(|a| a.as_ptr()).collect();
        ptrs.push(std::ptr::null());
        unsafe { libc::execvp(ptrs[0], ptrs.as_ptr()) };
        eprintln!(
            "thurm: cannot start {}: {}",
            escape_display(shell),
            std::io::Error::last_os_error()
        );
    }
    std::process::exit(code);
}

/// `execvp`'s program lookup without its `/bin/sh` fallback for `ENOEXEC`: tries `program`
/// itself when it holds a `/`, else each `PATH` entry (`/usr/bin:/bin` when unset, an empty
/// entry being the current directory). `exec` runs one candidate and returns its error; the
/// error that ends the search is returned.
pub(super) fn exec_no_shell_fallback(
    program: &str,
    path: Option<&std::ffi::OsStr>,
    mut exec: impl FnMut(&CString) -> std::io::Error,
) -> std::io::Error {
    use std::os::unix::ffi::OsStrExt;
    let not_found = || std::io::Error::from_raw_os_error(libc::ENOENT);
    if program.contains('/') {
        return match CString::new(program) {
            Ok(c) => exec(&c),
            Err(_) => not_found(),
        };
    }
    let path = path.map_or(&b"/usr/bin:/bin"[..], |p| p.as_bytes());
    let mut denied = None;
    for dir in path.split(|&b| b == b':') {
        let mut candidate = if dir.is_empty() {
            b".".to_vec()
        } else {
            dir.to_vec()
        };
        candidate.push(b'/');
        candidate.extend_from_slice(program.as_bytes());
        let Ok(c) = CString::new(candidate) else {
            continue;
        };
        let err = exec(&c);
        match err.raw_os_error() {
            // Not here: keep looking (as execvp does).
            Some(libc::ENOENT | libc::ENOTDIR | libc::ENAMETOOLONG | libc::ELOOP) => {}
            Some(libc::EACCES) => denied = Some(err),
            _ => return err,
        }
    }
    denied.unwrap_or_else(not_found)
}

/// Whether `shell` (path or basename) can run a restored foreground job inside an interactive
/// shell: the POSIX-style shells among [`procinfo::is_shell_program`]'s, and fish.
pub fn shell_supports_job_resume(shell: &str) -> bool {
    let name = shell.rsplit('/').next().unwrap_or(shell);
    let name = name.trim_start_matches('-');
    procinfo::is_shell_program(name) && !matches!(name, "tcsh" | "csh" | "nu" | "xonsh" | "elvish")
}
