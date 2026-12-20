//! PTY creation and child process management.

use std::ffi::{CString, OsString};
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::{Mutex};
use thurm_proto::PaneSize;

pub struct SpawnOptions {
    pub program: String,
    pub args: Vec<String>,
    /// argv[0] override (e.g. "-zsh" for a login shell).
    pub argv0: Option<String>,
    pub cwd: Option<PathBuf>,
    pub env: Vec<(String, String)>,
    /// Optional native `OsString` `PATH` override (preserves non-UTF-8 entries on direct launches).
    pub native_path: Option<OsString>,
    /// When `true`, `chdir` failures in the child abort launch and return an error instead of
    /// falling back to the daemon's working directory.
    pub strict_cwd: bool,
    /// When `true`, launch via `execve` directly so `ENOEXEC` returns an error instead of falling
    /// back to `/bin/sh` as glibc `execvp` does.
    pub strict_direct_exec: bool,
    pub size: PaneSize,
}

#[derive(Debug)]
struct ChildState {
    reaped: bool,
    exited: Option<Option<i32>>,
    escalating: bool,
    birth: Option<u64>,
}

pub struct Pty {
    master: File,
    pid: libc::pid_t,
    child: Arc<Mutex<ChildState>>,
    /// Device number (`st_rdev`) of the PTY slave, for verifying controlling terminals.
    slave_rdev: Option<u64>,
}

/// Handle returned by [`Pty::begin_terminate_sync`] so callers can reap many PTYs
/// concurrently without holding `pane.state` locks.
pub struct TerminateHandle {
    pid: libc::pid_t,
    child: Arc<Mutex<ChildState>>,
}

fn winsize(size: PaneSize) -> libc::winsize {
    libc::winsize {
        ws_row: size.rows,
        ws_col: size.cols,
        ws_xpixel: size.cols.saturating_mul(size.cell_width),
        ws_ypixel: size.rows.saturating_mul(size.cell_height),
    }
}

/// Held while a PTY's descriptors are not close-on-exec yet (between `openpty` and `fcntl`),
/// and by every other place that starts a process (including `thurm-config`'s login-shell PATH
/// probe): a process started in that window would inherit another caller's descriptor and block
/// EOF detection.
pub use thurm_config::SPAWN_LOCK;

/// Starts `cmd` under [`SPAWN_LOCK`] (held only for the start, not while it runs).
pub fn spawn_locked(cmd: &mut Command) -> io::Result<std::process::Child> {
    let _guard = SPAWN_LOCK.lock();
    #[allow(clippy::disallowed_methods)]
    cmd.spawn()
}

/// Like `Command::output`, starting the process under [`SPAWN_LOCK`].
pub fn output_locked(cmd: &mut Command) -> io::Result<std::process::Output> {
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    spawn_locked(cmd)?.wait_with_output()
}

/// Like `Command::status`, starting the process under [`SPAWN_LOCK`].
#[cfg(test)]
pub fn status_locked(cmd: &mut Command) -> io::Result<std::process::ExitStatus> {
    spawn_locked(cmd)?.wait()
}

/// SSH session variables `sshd` sets on the session that started `thurmd`. Panes are not
/// SSH sessions — inheriting them causes prompts and tools to treat local or tailnet panes
/// as SSH sessions. `SSH_AUTH_SOCK` is intentionally preserved so agent forwarding keeps working.
const STRIPPED_SSH_ENV: &[&str] = &[
    "SSH_CONNECTION",
    "SSH_CLIENT",
    "SSH_TTY",
    "SSH_ORIGINAL_COMMAND",
];

/// Terminal multiplexer markers that must not leak from the daemon's own launch environment into
/// native Thurm panes (a nested multiplexer started inside a pane sets its own markers).
const STRIPPED_MULTIPLEXER_ENV: &[&str] = &["TMUX", "STY"];

/// Backoff schedule (ms) when `openpty` fails transiently under concurrent `/dev/ptmx` churn.
const OPENPTY_BACKOFF_MS: [u64; 7] = [1, 2, 3, 4, 5, 5, 5];

fn should_retry_openpty_error(err: &io::Error) -> bool {
    matches!(err.raw_os_error(), Some(-6) | Some(libc::ENXIO))
}

fn format_openpty_error(err: io::Error) -> io::Error {
    if err.raw_os_error() == Some(-6) {
        io::Error::other("openpty failed: transient ptmx allocation failure (errno -6)")
    } else {
        err
    }
}

/// Allocates a PTY `(master, slave)` pair with `FD_CLOEXEC` set under [`SPAWN_LOCK`], retrying
/// transient `/dev/ptmx` contention (`-6` on macOS, `ENXIO`) with `SPAWN_LOCK` dropped between
/// attempts.
pub(crate) fn open_pty_pair(mut ws: Option<&mut libc::winsize>) -> io::Result<(OwnedFd, OwnedFd)> {
    let mut delays = OPENPTY_BACKOFF_MS.iter().copied();
    loop {
        let mut master: RawFd = -1;
        let mut slave: RawFd = -1;
        let ws_ptr = ws
            .as_deref_mut()
            .map_or(std::ptr::null_mut(), |w| w as *mut libc::winsize);
        let guard = SPAWN_LOCK.lock();
        let rc = unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                // `*const` on macOS, `*mut` on Linux.
                std::ptr::null_mut::<libc::termios>() as _,
                ws_ptr as _,
            )
        };
        if rc == 0 {
            let master = unsafe { OwnedFd::from_raw_fd(master) };
            let slave = unsafe { OwnedFd::from_raw_fd(slave) };
            unsafe {
                libc::fcntl(master.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC);
                libc::fcntl(slave.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC);
            }
            drop(guard);
            return Ok((master, slave));
        }
        let err = io::Error::last_os_error();
        drop(guard);
        if should_retry_openpty_error(&err)
            && let Some(ms) = delays.next()
        {
            std::thread::sleep(Duration::from_millis(ms));
            continue;
        }
        return Err(format_openpty_error(err));
    }
}

/// Creates a close-on-exec pipe `(read, write)` atomically via `pipe2(O_CLOEXEC)` where
/// supported, or via `pipe()` + checked `fcntl(F_SETFD, FD_CLOEXEC)` (caller must hold
/// [`SPAWN_LOCK`] on fallback targets).
fn make_cloexec_pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [-1 as RawFd; 2];
    #[cfg(any(
        target_os = "linux",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "dragonfly",
    ))]
    {
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let r = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        let w = unsafe { OwnedFd::from_raw_fd(fds[1]) };
        Ok((r, w))
    }
    #[cfg(not(any(
        target_os = "linux",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "dragonfly",
    )))]
    {
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let r = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        let w = unsafe { OwnedFd::from_raw_fd(fds[1]) };
        if unsafe { libc::fcntl(r.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) } != 0 {
            return Err(io::Error::last_os_error());
        }
        if unsafe { libc::fcntl(w.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok((r, w))
    }
}

impl Pty {
    pub fn spawn(opts: SpawnOptions) -> io::Result<Pty> {
        let mut ws = winsize(opts.size);
        let (master, slave) = open_pty_pair(Some(&mut ws))?;

        // UTF-8 input processing.
        unsafe {
            let mut t: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(master.as_raw_fd(), &mut t) == 0 {
                t.c_iflag |= libc::IUTF8;
                libc::tcsetattr(master.as_raw_fd(), libc::TCSANOW, &t);
            }
        }

        if opts.strict_direct_exec {
            return Self::spawn_strict_direct_exec(opts, master, slave);
        }

        let mut cmd = Command::new(&opts.program);
        cmd.args(&opts.args);
        if let Some(argv0) = &opts.argv0 {
            cmd.arg0(argv0);
        }
        cmd.stdin(slave.try_clone()?);
        cmd.stdout(slave.try_clone()?);
        cmd.stderr(slave.try_clone()?);
        for var in STRIPPED_SSH_ENV {
            cmd.env_remove(var);
        }
        for var in STRIPPED_MULTIPLEXER_ENV {
            cmd.env_remove(var);
        }
        // Never pass on a parent terminal's OSC 7577 token; each pane sets its own.
        cmd.env_remove(thurm_proto::ENV_OSC7577_TOKEN);
        // Never inherit a parent terminal's PI_CLIPBOARD_OSC52; shell::spawn_options sets it
        // according to this daemon's `terminal.osc52` (and `[terminal.env]` / `extra_env`).
        cmd.env_remove("PI_CLIPBOARD_OSC52");
        for (k, v) in &opts.env {
            cmd.env(k, v);
        }
        if let Some(ref path) = opts.native_path {
            cmd.env("PATH", path);
        }
        let strict_cwd = opts.strict_cwd;
        let cwd = match opts.cwd.as_ref() {
            Some(p) => match CString::new(p.as_os_str().as_encoded_bytes()) {
                Ok(c) => Some(c),
                Err(_) if strict_cwd => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "working directory contains NUL byte",
                    ));
                }
                Err(_) => None,
            },
            None => None,
        };
        let slave_fd = slave.as_raw_fd();
        let master_fd = master.as_raw_fd();
        unsafe {
            cmd.pre_exec(move || {
                if libc::setsid() == -1 {
                    return Err(io::Error::last_os_error());
                }
                if let Some(dir) = cwd.as_ref()
                    && libc::chdir(dir.as_ptr()) != 0
                    && strict_cwd
                {
                    return Err(io::Error::last_os_error());
                }
                #[allow(clippy::useless_conversion)]
                if libc::ioctl(slave_fd, libc::TIOCSCTTY.into(), 0) == -1 {
                    return Err(io::Error::last_os_error());
                }
                libc::close(slave_fd);
                libc::close(master_fd);
                for sig in [
                    libc::SIGCHLD,
                    libc::SIGHUP,
                    libc::SIGINT,
                    libc::SIGQUIT,
                    libc::SIGTERM,
                    libc::SIGALRM,
                    libc::SIGPIPE,
                ] {
                    libc::signal(sig, libc::SIG_DFL);
                }
                // Unblock everything the daemon may have blocked.
                let mut set: libc::sigset_t = std::mem::zeroed();
                libc::sigemptyset(&mut set);
                libc::sigprocmask(libc::SIG_SETMASK, &set, std::ptr::null_mut());
                Ok(())
            });
        }
        let slave_rdev = fd_rdev(slave.as_raw_fd());
        let child = spawn_locked(&mut cmd).map_err(|e| {
            io::Error::new(e.kind(), format!("failed to spawn {:?}: {e}", opts.program))
        })?;
        drop(slave);
        let raw_pid = child.id();
        let valid = raw_pid > 0 && raw_pid <= i32::MAX as u32;
        // Our unreaped child: its pid cannot belong to anything else yet.
        let birth = valid
            .then(|| crate::procinfo::process_birth(raw_pid))
            .flatten();
        Ok(Pty {
            master: File::from(master),
            pid: if valid { raw_pid as libc::pid_t } else { 0 },
            child: Arc::new(Mutex::new(ChildState {
                reaped: false,
                exited: None,
                escalating: false,
                birth,
            })),
            slave_rdev,
        })
    }

    /// Strict direct execution via `fork` + `execve` (no `execvp` / glibc `ENOEXEC` `/bin/sh`
    /// fallback), preserving native `OsString` environment bytes and surfacing `chdir` / `execve`
    /// errors over a close-on-exec pipe.
    fn spawn_strict_direct_exec(
        opts: SpawnOptions,
        master: OwnedFd,
        slave: OwnedFd,
    ) -> io::Result<Pty> {
        if !Path::new(&opts.program).is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "direct exec requires an absolute executable path",
            ));
        }
        let prog_cstr = CString::new(opts.program.as_bytes()).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidInput, "program contains NUL byte")
        })?;
        let mut argv_cstrs = Vec::with_capacity(1 + opts.args.len());
        let arg0 = opts.argv0.as_deref().unwrap_or(&opts.program);
        argv_cstrs.push(CString::new(arg0.as_bytes()).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidInput, "argv[0] contains NUL byte")
        })?);
        for a in &opts.args {
            argv_cstrs.push(CString::new(a.as_bytes()).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidInput, "argument contains NUL byte")
            })?);
        }
        let mut argv_ptrs: Vec<*const libc::c_char> =
            argv_cstrs.iter().map(|c| c.as_ptr()).collect();
        argv_ptrs.push(std::ptr::null());

        let cwd_cstr = match opts.cwd.as_ref() {
            Some(p) => Some(CString::new(p.as_os_str().as_bytes()).map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "working directory contains NUL byte",
                )
            })?),
            None => None,
        };

        // Snapshot inherited environment safely via std::env::vars_os() before fork.
        let mut env_map: std::collections::BTreeMap<OsString, OsString> =
            std::env::vars_os().collect();
        for var in STRIPPED_SSH_ENV {
            env_map.remove(std::ffi::OsStr::new(var));
        }
        for var in STRIPPED_MULTIPLEXER_ENV {
            env_map.remove(std::ffi::OsStr::new(var));
        }
        env_map.remove(std::ffi::OsStr::new(thurm_proto::ENV_OSC7577_TOKEN));
        env_map.remove(std::ffi::OsStr::new("PI_CLIPBOARD_OSC52"));
        for (k, v) in &opts.env {
            env_map.insert(OsString::from(k), OsString::from(v));
        }
        if let Some(ref path) = opts.native_path {
            env_map.insert(OsString::from("PATH"), path.clone());
        }
        let mut env_cstrs = Vec::with_capacity(env_map.len());
        for (k, v) in env_map {
            let kb = k.as_bytes();
            let vb = v.as_bytes();
            if kb.is_empty() || kb.contains(&b'=') || kb.contains(&0) || vb.contains(&0) {
                continue;
            }
            let mut entry = Vec::with_capacity(kb.len() + 1 + vb.len());
            entry.extend_from_slice(kb);
            entry.push(b'=');
            entry.extend_from_slice(vb);
            if let Ok(cs) = CString::new(entry) {
                env_cstrs.push(cs);
            }
        }
        let mut envp_ptrs: Vec<*const libc::c_char> =
            env_cstrs.iter().map(|c| c.as_ptr()).collect();
        envp_ptrs.push(std::ptr::null());

        let slave_rdev = fd_rdev(slave.as_raw_fd());
        let slave_fd = slave.as_raw_fd();
        let master_fd = master.as_raw_fd();
        let strict_cwd = opts.strict_cwd;

        let (err_r, err_w, pid) = {
            let _guard = SPAWN_LOCK.lock();
            let (err_r, err_w) = make_cloexec_pipe()?;
            let err_w_fd = err_w.as_raw_fd();
            let err_r_fd = err_r.as_raw_fd();

            let pid = unsafe { libc::fork() };
            if pid < 0 {
                return Err(io::Error::last_os_error());
            }
            if pid == 0 {
                // Async-signal-safe child path only: zero heap allocations, zero locks.
                unsafe fn child_fail(err_w_fd: RawFd, code: i32) -> ! {
                    let bytes = code.to_ne_bytes();
                    let mut written = 0usize;
                    while written < bytes.len() {
                        let rc = unsafe {
                            libc::write(
                                err_w_fd,
                                bytes[written..].as_ptr().cast::<libc::c_void>(),
                                bytes.len() - written,
                            )
                        };
                        if rc > 0 {
                            written += rc as usize;
                        } else if rc < 0
                            && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted
                        {
                            continue;
                        } else {
                            break;
                        }
                    }
                    unsafe { libc::_exit(127) };
                }

                unsafe {
                    libc::close(err_r_fd);
                    libc::close(master_fd);
                    let mut err_w_fd = err_w_fd;
                    if err_w_fd <= 2 {
                        let moved = libc::fcntl(err_w_fd, libc::F_DUPFD_CLOEXEC, 3);
                        if moved == -1 {
                            child_fail(
                                err_w_fd,
                                io::Error::last_os_error()
                                    .raw_os_error()
                                    .unwrap_or(libc::EIO),
                            );
                        }
                        libc::close(err_w_fd);
                        err_w_fd = moved;
                    }
                    if libc::setsid() == -1 {
                        child_fail(
                            err_w_fd,
                            io::Error::last_os_error()
                                .raw_os_error()
                                .unwrap_or(libc::EIO),
                        );
                    }
                    if let Some(dir) = cwd_cstr.as_ref()
                        && libc::chdir(dir.as_ptr()) != 0
                        && strict_cwd
                    {
                        child_fail(
                            err_w_fd,
                            io::Error::last_os_error()
                                .raw_os_error()
                                .unwrap_or(libc::ENOENT),
                        );
                    }
                    #[allow(clippy::useless_conversion)]
                    if libc::ioctl(slave_fd, libc::TIOCSCTTY.into(), 0) == -1 {
                        child_fail(
                            err_w_fd,
                            io::Error::last_os_error()
                                .raw_os_error()
                                .unwrap_or(libc::EIO),
                        );
                    }
                    for target in [0, 1, 2] {
                        if slave_fd == target {
                            if libc::fcntl(target, libc::F_SETFD, 0) == -1 {
                                child_fail(
                                    err_w_fd,
                                    io::Error::last_os_error()
                                        .raw_os_error()
                                        .unwrap_or(libc::EIO),
                                );
                            }
                        } else if libc::dup2(slave_fd, target) == -1 {
                            child_fail(
                                err_w_fd,
                                io::Error::last_os_error()
                                    .raw_os_error()
                                    .unwrap_or(libc::EIO),
                            );
                        }
                    }
                    if slave_fd > 2 {
                        libc::close(slave_fd);
                    }
                    for sig in [
                        libc::SIGCHLD,
                        libc::SIGHUP,
                        libc::SIGINT,
                        libc::SIGQUIT,
                        libc::SIGTERM,
                        libc::SIGALRM,
                        libc::SIGPIPE,
                    ] {
                        libc::signal(sig, libc::SIG_DFL);
                    }
                    let mut set: libc::sigset_t = std::mem::zeroed();
                    libc::sigemptyset(&mut set);
                    libc::sigprocmask(libc::SIG_SETMASK, &set, std::ptr::null_mut());
                    libc::execve(prog_cstr.as_ptr(), argv_ptrs.as_ptr(), envp_ptrs.as_ptr());
                    child_fail(
                        err_w_fd,
                        io::Error::last_os_error()
                            .raw_os_error()
                            .unwrap_or(libc::ENOEXEC),
                    );
                }
            }
            (err_r, err_w, pid)
        };

        drop(err_w);
        drop(slave);

        let mut err_file = File::from(err_r);
        let mut buf = [0u8; 4];
        let mut read_n = 0usize;
        while read_n < buf.len() {
            match err_file.read(&mut buf[read_n..]) {
                Ok(0) => break,
                Ok(n) => read_n += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        if read_n > 0 {
            let mut status: libc::c_int = 0;
            loop {
                let rc = unsafe { libc::waitpid(pid, &mut status, 0) };
                if rc < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                break;
            }
            let code = if read_n == 4 {
                i32::from_ne_bytes(buf)
            } else {
                libc::EIO
            };
            let os_err = io::Error::from_raw_os_error(code);
            return Err(io::Error::new(
                os_err.kind(),
                format!("failed to spawn {:?}: {os_err}", opts.program),
            ));
        }

        let raw_pid = pid as u32;
        let birth = crate::procinfo::process_birth(raw_pid);
        Ok(Pty {
            master: File::from(master),
            pid,
            child: Arc::new(Mutex::new(ChildState {
                reaped: false,
                exited: None,
                escalating: false,
                birth,
            })),
            slave_rdev,
        })
    }

    /// Takes over a PTY whose master fd and child survived an in-place upgrade (the child is
    /// still ours: exec keeps the pid). `exited` is the status already collected, if any.
    pub fn adopt(
        fd: RawFd,
        pid: u32,
        exited: Option<Option<i32>>,
        slave_rdev: Option<u64>,
    ) -> io::Result<Pty> {
        if unsafe { libc::fcntl(fd, libc::F_GETFD) } < 0 {
            return Err(io::Error::last_os_error());
        }
        set_cloexec(fd, true)?;
        let slave_rdev = slave_rdev.or_else(|| master_slave_rdev(fd));
        let valid = pid > 0 && pid <= i32::MAX as u32;
        // Still our unreaped child (exec keeps it ours) unless the old image collected it.
        let birth = (exited.is_none() && valid)
            .then(|| crate::procinfo::process_birth(pid))
            .flatten();
        Ok(Pty {
            master: unsafe { File::from_raw_fd(fd) },
            pid: if valid { pid as libc::pid_t } else { 0 },
            child: Arc::new(Mutex::new(ChildState {
                reaped: exited.is_some(),
                exited,
                escalating: false,
                birth,
            })),
            slave_rdev,
        })
    }

    pub fn pid(&self) -> u32 {
        self.pid as u32
    }

    pub fn slave_rdev(&self) -> Option<u64> {
        self.slave_rdev
    }

    /// The child's pid while it is verifiably the process the daemon started: not reaped yet
    /// (so its pid cannot have been reused) and with the birth it had at start.
    pub fn live_leader(&self) -> Option<u32> {
        if self.pid <= 0 {
            return None;
        }
        let state = self.child.lock();
        let pid = self.pid as u32;
        (!state.reaped
            && state.exited.is_none()
            && state.birth.is_some()
            && crate::procinfo::process_birth(pid) == state.birth)
            .then_some(pid)
    }

    /// Session of the pane's terminal (Linux reads it through the master).
    pub fn terminal_session(&self) -> Option<u32> {
        crate::procinfo::terminal_session(self.master.as_raw_fd())
    }

    pub fn master_fd(&self) -> RawFd {
        self.master.as_raw_fd()
    }

    /// The exit status collected so far (`Some` once the child is gone).
    pub fn exit_status(&self) -> Option<Option<i32>> {
        self.child.lock().exited
    }

    /// A handle for the reader thread.
    pub fn reader(&self) -> io::Result<File> {
        self.master.try_clone()
    }

    pub fn writer(&self) -> io::Result<File> {
        self.master.try_clone()
    }

    /// Sets the terminal size, then reads it back: a size that did not stick or mismatched is
    /// retried briefly, and reported as an error if it still differs.
    pub fn resize(&self, size: PaneSize) -> io::Result<()> {
        let ws = winsize(size);
        let fd = self.master.as_raw_fd();
        let mut last = io::Error::other("size did not change");
        for attempt in 0..3 {
            let mut set_ok = false;
            loop {
                if unsafe { libc::ioctl(fd, libc::TIOCSWINSZ, &ws as *const libc::winsize) } == 0 {
                    set_ok = true;
                    break;
                }
                let err = io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                last = err;
                break;
            }
            if !set_ok {
                if attempt < 2 {
                    std::thread::sleep(Duration::from_millis(1));
                }
                continue;
            }
            let mut now: libc::winsize = unsafe { std::mem::zeroed() };
            let mut get_ok = false;
            loop {
                if unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, &mut now as *mut libc::winsize) } == 0
                {
                    get_ok = true;
                    break;
                }
                let err = io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                last = err;
                break;
            }
            if !get_ok {
                if attempt < 2 {
                    std::thread::sleep(Duration::from_millis(1));
                }
                continue;
            }
            if (now.ws_row, now.ws_col) == (ws.ws_row, ws.ws_col) {
                return Ok(());
            }
            last = io::Error::other(format!(
                "size is {}x{} after setting {}x{}",
                now.ws_col, now.ws_row, ws.ws_col, ws.ws_row
            ));
            if attempt < 2 {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        Err(last)
    }

    /// Non-blocking check for the child's exit status. `Some(code)` once exited
    /// (code is `None` when killed by a signal).
    pub fn try_wait(&mut self) -> Option<Option<i32>> {
        let mut state = self.child.lock();
        try_wait_locked(&mut state, self.pid)
    }

    /// Foreground process group of the terminal (the running job, or the shell itself), or of
    /// the terminal a PTY proxy runs the shell on (see `procinfo::behind_proxy`).
    pub fn foreground_pgrp(&self) -> Option<u32> {
        self.terminal_pgrp().map(crate::procinfo::behind_proxy)
    }

    /// Foreground process group of the pane's own terminal, a proxy's included.
    pub fn terminal_pgrp(&self) -> Option<u32> {
        foreground_of(&self.master)
    }

    /// Echo disabled with canonical mode on: a password prompt (sudo, ssh, gpg...).
    pub fn password_mode(&self) -> bool {
        unsafe {
            let mut t: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(self.master.as_raw_fd(), &mut t) != 0 {
                return false;
            }
            (t.c_lflag & libc::ECHO) == 0 && (t.c_lflag & libc::ICANON) != 0
        }
    }

    /// Hang up the session: SIGHUP to the process group, SIGKILL later if still alive.
    pub fn hangup(&mut self) {
        self.hangup_with_delay(Duration::from_secs(3));
    }

    /// Phase 1 of synchronous termination: checks liveness/birth under `self.child`, sends
    /// `SIGHUP` to the process group and leader, marks `escalating`, and returns a
    /// [`TerminateHandle`] if the child still needs waiting/SIGKILL/reaping.
    pub fn begin_terminate_sync(&mut self) -> Option<TerminateHandle> {
        let mut state = self.child.lock();
        if state.reaped || try_wait_locked(&mut state, self.pid).is_some() {
            return None;
        }
        if self.pid <= 0 || birth_mismatches(self.pid as u32, state.birth) {
            return None;
        }
        unsafe {
            libc::kill(-self.pid, libc::SIGHUP);
            libc::kill(self.pid, libc::SIGHUP);
        }
        state.escalating = true;
        Some(TerminateHandle {
            pid: self.pid,
            child: Arc::clone(&self.child),
        })
    }

    /// Phase 2 of synchronous termination: waits up to `grace` for all `handles` to exit after
    /// `SIGHUP`, then sends `SIGKILL` to any remaining live processes (re-checking `reaped` and
    /// `try_wait_locked` immediately before `SIGKILL` so PIDs cannot be reused), and reaps them
    /// concurrently within `kill_wait`.
    pub fn reap_handles_sync(
        mut handles: Vec<TerminateHandle>,
        grace: Duration,
        kill_wait: Duration,
    ) {
        if handles.is_empty() {
            return;
        }
        let reap_done = |h: &TerminateHandle| -> bool {
            let mut guard = h.child.lock();
            guard.reaped || try_wait_locked(&mut guard, h.pid).is_some()
        };
        let wait_all = |pending: &mut Vec<TerminateHandle>, deadline: Instant| {
            loop {
                pending.retain(|h| !reap_done(h));
                if pending.is_empty() || Instant::now() >= deadline {
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        let now = Instant::now();
        let grace_deadline = now.checked_add(grace).unwrap_or(now);
        wait_all(&mut handles, grace_deadline);
        if handles.is_empty() {
            return;
        }
        for h in &handles {
            let mut guard = h.child.lock();
            if guard.reaped || try_wait_locked(&mut guard, h.pid).is_some() {
                continue;
            }
            if h.pid <= 0 || birth_mismatches(h.pid as u32, guard.birth) {
                continue;
            }
            unsafe {
                libc::kill(-h.pid, libc::SIGKILL);
                libc::kill(h.pid, libc::SIGKILL);
            }
        }
        let kill_now = Instant::now();
        let kill_deadline = kill_now.checked_add(kill_wait).unwrap_or(kill_now);
        wait_all(&mut handles, kill_deadline);
    }

    fn hangup_with_delay(&mut self, delay: Duration) {
        let mut state = self.child.lock();
        if state.reaped || try_wait_locked(&mut state, self.pid).is_some() {
            return;
        }
        if state.escalating {
            return;
        }
        if self.pid <= 0 {
            return;
        }
        let pid = self.pid;
        if birth_mismatches(pid as u32, state.birth) {
            return;
        }
        unsafe {
            libc::kill(-pid, libc::SIGHUP);
            libc::kill(pid, libc::SIGHUP);
        }
        state.escalating = true;
        let child = Arc::clone(&self.child);
        drop(state);

        if let Err(e) = std::thread::Builder::new()
            .name("pty-hangup".into())
            .spawn(move || {
                std::thread::sleep(delay);
                let mut guard = child.lock();
                if guard.reaped || try_wait_locked(&mut guard, pid).is_some() {
                    return;
                }
                if pid <= 0 || birth_mismatches(pid as u32, guard.birth) {
                    return;
                }
                unsafe {
                    libc::kill(-pid, libc::SIGKILL);
                    libc::kill(pid, libc::SIGKILL);
                }
                drop(guard);

                let deadline = Instant::now() + Duration::from_secs(5);
                loop {
                    {
                        let mut guard = child.lock();
                        if guard.reaped || try_wait_locked(&mut guard, pid).is_some() {
                            break;
                        }
                    }
                    if Instant::now() >= deadline {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
            })
        {
            log::warn!("failed to spawn pty hangup escalation thread for pid {pid}: {e}");
            self.child.lock().escalating = false;
        }
    }
}

/// Returns `true` when `birth` was recorded (`Some(expected)`) and no longer matches `pid`'s
/// current process birth.
///
/// Only called after `try_wait_locked` confirmed `!reaped` under the `child` lock: an unreaped
/// child PID cannot be recycled by the kernel, so `birth == None` (when `process_birth` failed
/// at spawn/adopt) must still permit signaling.
fn birth_mismatches(pid: u32, birth: Option<u64>) -> bool {
    if let Some(expected) = birth {
        crate::procinfo::process_birth(pid) != Some(expected)
    } else {
        false
    }
}

fn try_wait_locked(state: &mut ChildState, pid: libc::pid_t) -> Option<Option<i32>> {
    if state.reaped {
        return state.exited;
    }
    if let Some(e) = state.exited {
        state.reaped = true;
        return Some(e);
    }
    if pid <= 0 {
        state.reaped = true;
        state.exited = Some(None);
        return state.exited;
    }
    let mut status = 0;
    let rc = loop {
        let rc = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
        if rc == -1 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
            continue;
        }
        break rc;
    };
    if rc == pid {
        let code = if libc::WIFEXITED(status) {
            Some(libc::WEXITSTATUS(status))
        } else if libc::WIFSIGNALED(status) {
            Some(128 + libc::WTERMSIG(status))
        } else {
            None
        };
        state.reaped = true;
        state.exited = Some(code);
        return state.exited;
    }
    if rc == -1 && io::Error::last_os_error().raw_os_error() == Some(libc::ECHILD) {
        state.reaped = true;
        state.exited = Some(None);
        return state.exited;
    }
    None
}

impl Drop for Pty {
    fn drop(&mut self) {
        self.hangup();
    }
}

/// Set or clear `FD_CLOEXEC` (cleared on the fds an in-place upgrade hands to the new image).
pub fn set_cloexec(fd: RawFd, on: bool) -> io::Result<()> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    let flags = if on {
        flags | libc::FD_CLOEXEC
    } else {
        flags & !libc::FD_CLOEXEC
    };
    if unsafe { libc::fcntl(fd, libc::F_SETFD, flags) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Empty non-blocking reads tried before sleeping in `poll` (about 0.5 µs each).
///
/// A PTY hands over about 1 KiB per read, and the writer refills it only after we drained it.
/// Sleeping in a blocking read after every chunk costs a wakeup per KiB; retrying for a few
/// microseconds catches the next chunk instead, which drains a busy PTY about 1.7x faster
/// (11 MB: 72 ms blocking, 42 ms spinning on an M3 Max). An idle pane spins once per burst.
const READ_SPINS: u32 = 32;

/// Foreground process group of the terminal `fd` is a master of (see `Pty::foreground_pgrp`).
pub fn foreground_of(fd: &impl AsRawFd) -> Option<u32> {
    let pg = unsafe { libc::tcgetpgrp(fd.as_raw_fd()) };
    (pg > 0).then_some(pg as u32)
}

fn fd_rdev(fd: RawFd) -> Option<u64> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd, &mut st) } != 0 {
        return None;
    }
    Some(st.st_rdev as u64)
}

#[cfg(target_os = "macos")]
fn master_slave_rdev(master_fd: RawFd) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    let mut buf = [0 as libc::c_char; 128];
    #[allow(clippy::useless_conversion)]
    let rc = unsafe { libc::ioctl(master_fd, libc::TIOCPTYGNAME.into(), buf.as_mut_ptr()) };
    if rc != 0 {
        return None;
    }
    let path = unsafe { std::ffi::CStr::from_ptr(buf.as_ptr()) }
        .to_str()
        .ok()?;
    std::fs::metadata(path).ok().map(|m| m.rdev())
}

#[cfg(target_os = "linux")]
fn master_slave_rdev(master_fd: RawFd) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    let mut buf = [0 as libc::c_char; 256];
    let rc = unsafe { libc::ptsname_r(master_fd, buf.as_mut_ptr(), buf.len()) };
    if rc != 0 {
        return None;
    }
    let path = unsafe { std::ffi::CStr::from_ptr(buf.as_ptr()) }
        .to_str()
        .ok()?;
    std::fs::metadata(path).ok().map(|m| m.rdev())
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn master_slave_rdev(_master_fd: RawFd) -> Option<u64> {
    None
}

/// Make the PTY master non-blocking, for [`read_pty`]. The flag belongs to the open file, so
/// the writer's handle is non-blocking too: [`write_all`] waits in `poll` when it's full.
pub fn set_nonblocking(f: &File) -> io::Result<()> {
    let fd = f.as_raw_fd();
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Wait until `f` is ready for `events` (EINTR is retried by the caller's loop).
fn wait_for(f: &File, events: libc::c_short) -> io::Result<()> {
    let mut p = libc::pollfd {
        fd: f.as_raw_fd(),
        events,
        revents: 0,
    };
    if unsafe { libc::poll(&mut p, 1, -1) } < 0 {
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
    Ok(())
}

/// Read from the PTY master, blocking until data (or EOF) arrives. Retries on EINTR and maps
/// EIO (slave closed) to EOF. On a non-blocking handle, spins briefly before sleeping. Returns
/// `None`, without reading, once `wake` is readable (see [`ReaderGate`](crate::daemon)).
pub fn read_pty(f: &mut File, buf: &mut [u8], wake: RawFd) -> io::Result<Option<usize>> {
    let mut empty = 0;
    loop {
        match f.read(buf) {
            Ok(n) => return Ok(Some(n)),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) if e.raw_os_error() == Some(libc::EIO) => return Ok(Some(0)),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                empty += 1;
                if empty >= READ_SPINS {
                    empty = 0;
                    if wait_readable_or_wake(f, wake)? {
                        return Ok(None);
                    }
                }
            }
            Err(e) => return Err(e),
        }
    }
}

/// Readiness outcome for [`wait_readable_or_wake_timeout`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PollReady {
    Readable,
    Wake,
    Timeout,
}

/// Waits until `f` is readable, `wake` is readable, or `timeout_ms` elapses (`-1` = forever).
pub fn wait_readable_or_wake_timeout(
    f: &File,
    wake: RawFd,
    timeout_ms: libc::c_int,
) -> io::Result<PollReady> {
    let mut p = [
        libc::pollfd {
            fd: f.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: wake,
            events: libc::POLLIN,
            revents: 0,
        },
    ];
    loop {
        let rc = unsafe { libc::poll(p.as_mut_ptr(), 2, timeout_ms) };
        if rc > 0 {
            if p[1].revents & libc::POLLIN != 0 {
                return Ok(PollReady::Wake);
            }
            return Ok(PollReady::Readable);
        }
        if rc == 0 {
            return Ok(PollReady::Timeout);
        }
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
}

/// Waits until `f` is readable or `wake` is; true for `wake`.
fn wait_readable_or_wake(f: &File, wake: RawFd) -> io::Result<bool> {
    let mut p = [
        libc::pollfd {
            fd: f.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: wake,
            events: libc::POLLIN,
            revents: 0,
        },
    ];
    if unsafe { libc::poll(p.as_mut_ptr(), 2, -1) } < 0 {
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
        return Ok(false);
    }
    Ok(p[1].revents & libc::POLLIN != 0)
}

/// Closes every file descriptor above stderr. For a daemon that could not adopt its
/// predecessor's panes: their PTY masters (and the old listener) were inherited without a
/// record of which they are; closing them hangs up the orphaned shells, and keeps new shells
/// from inheriting them.
pub fn close_inherited_fds() {
    close_fds_from(3, &[]);
}

/// Closes every open file descriptor `>= min_fd` except those listed in `keep`.
pub fn close_fds_from(min_fd: RawFd, keep: &[RawFd]) {
    let min_fd = min_fd.max(0);
    let mut keep: Vec<RawFd> = keep.iter().copied().filter(|&fd| fd >= min_fd).collect();
    keep.sort_unstable();
    keep.dedup();

    #[cfg(target_os = "linux")]
    if try_close_range(min_fd, &keep) {
        return;
    }

    let dir = if cfg!(target_os = "linux") {
        "/proc/self/fd"
    } else {
        "/dev/fd"
    };
    let fds: Option<Vec<RawFd>> = std::fs::read_dir(dir).ok().map(|entries| {
        entries
            .flatten()
            .filter_map(|e| e.file_name().to_str()?.parse::<RawFd>().ok())
            .filter(|&fd| fd >= min_fd && keep.binary_search(&fd).is_err())
            .collect()
    });
    // The directory's own descriptor is closed when `ReadDir` drops above; closing it again
    // is harmless.
    if let Some(fds) = fds {
        for fd in fds {
            unsafe { libc::close(fd) };
        }
        return;
    }

    close_fds_via_rlimit(min_fd, &keep);
}

#[cfg(target_os = "linux")]
fn try_close_range(min_fd: RawFd, keep: &[RawFd]) -> bool {
    fn sys_close_range(first: u32, last: u32) -> io::Result<()> {
        let rc = unsafe {
            libc::syscall(
                libc::SYS_close_range,
                first as libc::c_ulong,
                last as libc::c_ulong,
                0 as libc::c_ulong,
            )
        };
        if rc == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    let mut start = min_fd as u32;
    for &k in keep {
        let k = k as u32;
        if start < k && sys_close_range(start, k - 1).is_err() {
            return false;
        }
        start = k.saturating_add(1);
    }
    sys_close_range(start, u32::MAX).is_ok()
}

fn close_fds_via_rlimit(min_fd: RawFd, keep: &[RawFd]) {
    const MAX_FD_SCAN: RawFd = 65_536;
    let mut rl: libc::rlimit = unsafe { std::mem::zeroed() };
    let limit = if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut rl) } == 0 {
        if rl.rlim_cur == libc::RLIM_INFINITY {
            MAX_FD_SCAN
        } else {
            rl.rlim_cur.min(MAX_FD_SCAN as libc::rlim_t) as RawFd
        }
    } else {
        MAX_FD_SCAN
    };
    for fd in min_fd..limit {
        if keep.binary_search(&fd).is_err() {
            unsafe { libc::close(fd) };
        }
    }
}

pub fn write_all(f: &mut File, mut data: &[u8]) -> io::Result<()> {
    while !data.is_empty() {
        match f.write(data) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => data = &data[n..],
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => wait_for(f, libc::POLLOUT)?,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;

    fn run_pty_output(program: &str, args: &[&str], env: Vec<(String, String)>) -> String {
        let mut pty = Pty::spawn(SpawnOptions {
            program: program.into(),
            args: args.iter().map(|s| (*s).into()).collect(),
            argv0: None,
            cwd: None,
            env,
            native_path: None,
            strict_cwd: false,
            strict_direct_exec: false,
            size: PaneSize::default(),
        })
        .expect("spawn pty");
        let mut reader = pty.reader().expect("pty reader");
        let mut out = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => out.extend_from_slice(&buf[..n]),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.raw_os_error() == Some(libc::EIO) => break,
                Err(e) => panic!("read pty: {e}"),
            }
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while pty.try_wait().is_none() {
            assert!(Instant::now() < deadline, "pty child did not exit");
            std::thread::sleep(Duration::from_millis(5));
        }
        String::from_utf8_lossy(&out).replace("\r\n", "\n")
    }

    #[test]
    fn spawn_strips_ssh_session_env_and_preserves_auth_sock() {
        const SENTINEL: &str = "THURM_PTY_SSH_ENV_TEST";
        if std::env::var_os(SENTINEL).is_none() {
            let exe = std::env::current_exe().expect("current_exe");
            let test_name = format!(
                "{}::spawn_strips_ssh_session_env_and_preserves_auth_sock",
                module_path!().split_once("::").map_or("", |(_, rest)| rest)
            );
            let output = output_locked(
                Command::new(exe)
                    .args(["--exact", &test_name, "--nocapture"])
                    .env(SENTINEL, "1")
                    .env("SSH_CONNECTION", "10.0.0.1 54321 10.0.0.2 22")
                    .env("SSH_CLIENT", "10.0.0.1 54321 22")
                    .env("SSH_TTY", "/dev/pts/0")
                    .env("SSH_ORIGINAL_COMMAND", "thurmd")
                    .env("SSH_AUTH_SOCK", "/tmp/thurm-test-agent.sock")
                    .env("PI_CLIPBOARD_OSC52", "1"),
            )
            .expect("run subprocess test");
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                output.status.success(),
                "subprocess test failed ({:?})\nstdout:\n{stdout}\nstderr:\n{stderr}",
                output.status
            );
            assert!(
                stdout.contains("1 passed"),
                "expected subprocess to run test {test_name:?}\nstdout:\n{stdout}\nstderr:\n{stderr}"
            );
            return;
        }

        for var in STRIPPED_SSH_ENV {
            assert!(std::env::var_os(var).is_some(), "parent env missing {var}");
        }
        assert_eq!(
            std::env::var("SSH_AUTH_SOCK").ok().as_deref(),
            Some("/tmp/thurm-test-agent.sock")
        );
        assert_eq!(
            std::env::var("PI_CLIPBOARD_OSC52").ok().as_deref(),
            Some("1")
        );

        let script = concat!(
            "printf 'SSH_CONNECTION=%s\\n' \"${SSH_CONNECTION-<unset>}\"; ",
            "printf 'SSH_CLIENT=%s\\n' \"${SSH_CLIENT-<unset>}\"; ",
            "printf 'SSH_TTY=%s\\n' \"${SSH_TTY-<unset>}\"; ",
            "printf 'SSH_ORIGINAL_COMMAND=%s\\n' \"${SSH_ORIGINAL_COMMAND-<unset>}\"; ",
            "printf 'SSH_AUTH_SOCK=%s\\n' \"${SSH_AUTH_SOCK-<unset>}\"; ",
            "printf 'PI_CLIPBOARD_OSC52=%s\\n' \"${PI_CLIPBOARD_OSC52-<unset>}\""
        );

        // Default spawn: strip leaked SSH session vars and inherited PI_CLIPBOARD_OSC52,
        // keep SSH_AUTH_SOCK.
        let out = run_pty_output("/bin/sh", &["-c", script], vec![]);
        assert_eq!(
            out,
            concat!(
                "SSH_CONNECTION=<unset>\n",
                "SSH_CLIENT=<unset>\n",
                "SSH_TTY=<unset>\n",
                "SSH_ORIGINAL_COMMAND=<unset>\n",
                "SSH_AUTH_SOCK=/tmp/thurm-test-agent.sock\n",
                "PI_CLIPBOARD_OSC52=<unset>\n"
            )
        );

        // Explicit opts.env (e.g. `shell::spawn_options`, `[terminal.env]`, or client `extra_env`)
        // overrides removal.
        let out = run_pty_output(
            "/bin/sh",
            &["-c", script],
            vec![
                ("SSH_CONNECTION".into(), "explicit-conn".into()),
                ("SSH_TTY".into(), "/dev/pts/99".into()),
                ("PI_CLIPBOARD_OSC52".into(), "1".into()),
            ],
        );
        assert_eq!(
            out,
            concat!(
                "SSH_CONNECTION=explicit-conn\n",
                "SSH_CLIENT=<unset>\n",
                "SSH_TTY=/dev/pts/99\n",
                "SSH_ORIGINAL_COMMAND=<unset>\n",
                "SSH_AUTH_SOCK=/tmp/thurm-test-agent.sock\n",
                "PI_CLIPBOARD_OSC52=1\n"
            )
        );
    }

    #[test]
    fn spawn_strips_multiplexer_markers_on_both_paths() {
        const SENTINEL: &str = "THURM_PTY_MUX_ENV_TEST";
        if std::env::var_os(SENTINEL).is_none() {
            let exe = std::env::current_exe().expect("current_exe");
            let test_name = format!(
                "{}::spawn_strips_multiplexer_markers_on_both_paths",
                module_path!().split_once("::").map_or("", |(_, rest)| rest)
            );
            let output = output_locked(
                Command::new(exe)
                    .args(["--exact", &test_name, "--nocapture"])
                    .env(SENTINEL, "1")
                    .env("TMUX", "/tmp/tmux-1000/default,1234,0")
                    .env("STY", "1234.pts-0.host"),
            )
            .expect("run subprocess test");
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                output.status.success(),
                "subprocess test failed ({:?})\nstdout:\n{stdout}\nstderr:\n{stderr}",
                output.status
            );
            assert!(
                stdout.contains("1 passed"),
                "expected subprocess to run test {test_name:?}\nstdout:\n{stdout}\nstderr:\n{stderr}"
            );
            return;
        }

        assert!(std::env::var_os("TMUX").is_some());
        assert!(std::env::var_os("STY").is_some());
        let script = concat!(
            "printf 'TMUX=%s\\n' \"${TMUX-<unset>}\"; ",
            "printf 'STY=%s\\n' \"${STY-<unset>}\""
        );

        for strict in [false, true] {
            let mut pty = Pty::spawn(SpawnOptions {
                program: "/bin/sh".into(),
                args: vec!["-c".into(), script.into()],
                argv0: None,
                cwd: None,
                env: Vec::new(),
                native_path: None,
                strict_cwd: false,
                strict_direct_exec: strict,
                size: PaneSize::default(),
            })
            .expect("spawn pty");
            let mut reader = pty.reader().expect("reader");
            let mut buf = Vec::new();
            let _ = reader.read_to_end(&mut buf);
            let _ = pty.try_wait();
            let out = String::from_utf8_lossy(&buf).replace("\r\n", "\n");
            assert_eq!(out, "TMUX=<unset>\nSTY=<unset>\n", "strict={strict}");
        }
    }

    fn spawn_and_wait_ready(script: &str) -> Pty {
        let pty = Pty::spawn(SpawnOptions {
            program: "/bin/sh".into(),
            args: vec!["-c".into(), script.into()],
            argv0: None,
            cwd: None,
            env: Vec::new(),
            native_path: None,
            strict_cwd: false,
            strict_direct_exec: false,
            size: PaneSize::default(),
        })
        .expect("spawn pty");
        let mut reader = pty.reader().expect("pty reader");
        set_nonblocking(&reader).expect("nonblocking reader");
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut out = Vec::new();
        let mut buf = [0u8; 256];
        loop {
            match reader.read(&mut buf) {
                Ok(0) => panic!(
                    "pty closed before READY: {:?}",
                    String::from_utf8_lossy(&out)
                ),
                Ok(n) => {
                    out.extend_from_slice(&buf[..n]);
                    if out.windows(5).any(|w| w == b"READY") {
                        return pty;
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    assert!(
                        Instant::now() < deadline,
                        "timed out waiting for READY: {:?}",
                        String::from_utf8_lossy(&out)
                    );
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(e) => panic!("read ready: {e}"),
            }
        }
    }

    #[test]
    fn hangup_is_idempotent() {
        let mut pty = spawn_and_wait_ready("trap '' HUP; echo READY; read _");
        let pid = pty.pid() as libc::pid_t;
        pty.hangup_with_delay(Duration::from_millis(200));
        assert!(pty.child.lock().escalating);
        // A second hangup with a much shorter delay must be a no-op (no second thread).
        pty.hangup_with_delay(Duration::from_millis(10));
        assert!(pty.child.lock().escalating);
        std::thread::sleep(Duration::from_millis(60));
        assert_eq!(
            unsafe { libc::kill(pid, 0) },
            0,
            "second hangup must not spawn a shorter escalation thread"
        );
        let deadline = Instant::now() + Duration::from_secs(3);
        while !pty.child.lock().reaped {
            assert!(
                Instant::now() < deadline,
                "first escalation did not reap child"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(pty.exit_status(), Some(Some(128 + libc::SIGKILL)));
    }

    #[test]
    fn reaped_child_is_not_sent_sigkill_on_escalation() {
        // Real child exits on SIGHUP and is reaped via try_wait() before escalation fires.
        let mut pty = spawn_and_wait_ready("trap 'exit 0' HUP; echo READY; read _");
        pty.hangup_with_delay(Duration::from_millis(150));
        let deadline = Instant::now() + Duration::from_secs(2);
        let status = loop {
            if let Some(s) = pty.try_wait() {
                break s;
            }
            assert!(Instant::now() < deadline, "child did not exit on SIGHUP");
            std::thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(status, Some(0));
        assert!(pty.child.lock().reaped);
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(pty.exit_status(), Some(Some(0)));

        // Simulated concurrent reap before escalation wakes up: SIGKILL must NOT be sent.
        let mut pty2 = spawn_and_wait_ready("trap '' HUP; echo READY; read _");
        let pid2 = pty2.pid() as libc::pid_t;
        pty2.hangup_with_delay(Duration::from_millis(120));
        {
            let mut state = pty2.child.lock();
            state.reaped = true;
            state.exited = Some(Some(0));
        }
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(
            unsafe { libc::kill(pid2, 0) },
            0,
            "escalation thread must not kill an already-reaped child"
        );
        unsafe {
            libc::kill(-pid2, libc::SIGKILL);
            libc::kill(pid2, libc::SIGKILL);
            let mut st = 0;
            libc::waitpid(pid2, &mut st, 0);
        }
    }

    #[test]
    fn hangup_escalates_sighup_ignoring_child_to_sigkill() {
        let mut pty = spawn_and_wait_ready("trap '' HUP; echo READY; read _");
        let pid = pty.pid() as libc::pid_t;
        pty.hangup_with_delay(Duration::from_millis(60));
        let deadline = Instant::now() + Duration::from_secs(3);
        while !pty.child.lock().reaped {
            assert!(Instant::now() < deadline, "child was not killed and reaped");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(pty.exit_status(), Some(Some(128 + libc::SIGKILL)));
        assert_ne!(unsafe { libc::kill(pid, 0) }, 0);
    }

    #[test]
    fn hangup_skips_signaling_when_birth_mismatches() {
        // Mismatched birth at hangup() time: neither SIGHUP nor escalation fires.
        let mut pty = spawn_and_wait_ready("trap '' HUP; echo READY; read _");
        let pid = pty.pid() as libc::pid_t;
        let real_birth = pty.child.lock().birth;
        pty.child.lock().birth = Some(real_birth.unwrap_or(0).wrapping_add(1));
        pty.hangup_with_delay(Duration::from_millis(40));
        assert!(!pty.child.lock().escalating);
        std::thread::sleep(Duration::from_millis(80));
        assert_eq!(unsafe { libc::kill(pid, 0) }, 0);

        // Restore birth, trigger hangup, then mutate birth before escalation fires: SIGKILL skipped.
        pty.child.lock().birth = real_birth;
        pty.hangup_with_delay(Duration::from_millis(120));
        assert!(pty.child.lock().escalating);
        pty.child.lock().birth = Some(real_birth.unwrap_or(0).wrapping_add(1));
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(
            unsafe { libc::kill(pid, 0) },
            0,
            "escalation thread must not SIGKILL when birth mismatches"
        );
        unsafe {
            libc::kill(-pid, libc::SIGKILL);
            libc::kill(pid, libc::SIGKILL);
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        while pty.try_wait().is_none() {
            assert!(Instant::now() < deadline, "cleanup reap failed");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn hangup_signals_unreaped_child_when_birth_is_none() {
        // When `birth` is `None` and the child is unreaped, `SIGHUP` is still sent.
        let mut pty_hup = spawn_and_wait_ready("trap 'exit 42' HUP; echo READY; read _");
        pty_hup.child.lock().birth = None;
        pty_hup.hangup_with_delay(Duration::from_millis(500));
        assert!(pty_hup.child.lock().escalating);
        let deadline = Instant::now() + Duration::from_secs(2);
        let status = loop {
            if let Some(s) = pty_hup.try_wait() {
                break s;
            }
            assert!(
                Instant::now() < deadline,
                "unreaped child with birth=None did not exit on SIGHUP"
            );
            std::thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(status, Some(42));
        assert!(pty_hup.child.lock().reaped);

        // With `birth == Some(wrong)`, signaling is still skipped; once cleared to `None`,
        // `hangup_with_delay` escalates to `SIGKILL` and reaps the child.
        let mut pty_kill = spawn_and_wait_ready("trap '' HUP; echo READY; read _");
        let pid = pty_kill.pid() as libc::pid_t;
        let wrong_birth = pty_kill.child.lock().birth.unwrap_or(0).wrapping_add(1);
        pty_kill.child.lock().birth = Some(wrong_birth);
        pty_kill.hangup_with_delay(Duration::from_millis(40));
        assert!(!pty_kill.child.lock().escalating);
        std::thread::sleep(Duration::from_millis(60));
        assert_eq!(unsafe { libc::kill(pid, 0) }, 0);

        pty_kill.child.lock().birth = None;
        pty_kill.hangup_with_delay(Duration::from_millis(60));
        assert!(pty_kill.child.lock().escalating);
        let deadline = Instant::now() + Duration::from_secs(3);
        while !pty_kill.child.lock().reaped {
            assert!(
                Instant::now() < deadline,
                "unreaped child with birth=None was not killed and reaped"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(pty_kill.exit_status(), Some(Some(128 + libc::SIGKILL)));
        assert_ne!(unsafe { libc::kill(pid, 0) }, 0);
    }

    #[test]
    fn invalid_pid_is_guarded_in_try_wait_and_hangup() {
        let mut pty = spawn_and_wait_ready("echo READY; read _");
        // Test adopt-like invalid pid handling via ChildState directly on an auxiliary pipe fd.
        let mut fds = [0 as RawFd; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        unsafe { libc::close(fds[1]) };
        let mut invalid = Pty::adopt(fds[0], 0, None, None).unwrap();
        assert_eq!(invalid.pid(), 0);
        assert!(invalid.live_leader().is_none());
        invalid.hangup();
        assert_eq!(invalid.try_wait(), Some(None));
        // Clean up the real pty and wait for its escalation thread to reap the child.
        pty.hangup_with_delay(Duration::from_millis(20));
        let deadline = Instant::now() + Duration::from_secs(3);
        while !pty.child.lock().reaped {
            assert!(
                Instant::now() < deadline,
                "helper pty child was not reaped during cleanup"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn close_fds_from_closes_unkept_fds_and_preserves_keep() {
        const SENTINEL: &str = "THURM_PTY_CLOSE_FDS_TEST";
        if std::env::var_os(SENTINEL).is_none() {
            let exe = std::env::current_exe().expect("current_exe");
            let test_name = format!(
                "{}::close_fds_from_closes_unkept_fds_and_preserves_keep",
                module_path!().split_once("::").map_or("", |(_, rest)| rest)
            );
            let output = output_locked(
                Command::new(exe)
                    .args(["--exact", &test_name, "--nocapture"])
                    .env(SENTINEL, "1"),
            )
            .expect("run subprocess test");
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                output.status.success(),
                "subprocess test failed ({:?})\nstdout:\n{stdout}\nstderr:\n{stderr}",
                output.status
            );
            return;
        }

        let mut keep_pipe = [0 as RawFd; 2];
        let mut drop_pipe = [0 as RawFd; 2];
        assert_eq!(unsafe { libc::pipe(keep_pipe.as_mut_ptr()) }, 0);
        assert_eq!(unsafe { libc::pipe(drop_pipe.as_mut_ptr()) }, 0);
        let min_fd = keep_pipe[0].min(drop_pipe[0]);
        close_fds_from(min_fd, &[keep_pipe[0]]);
        assert_ne!(unsafe { libc::fcntl(keep_pipe[0], libc::F_GETFD) }, -1);
        assert_eq!(unsafe { libc::fcntl(keep_pipe[1], libc::F_GETFD) }, -1);
        assert_eq!(unsafe { libc::fcntl(drop_pipe[0], libc::F_GETFD) }, -1);
        assert_eq!(unsafe { libc::fcntl(drop_pipe[1], libc::F_GETFD) }, -1);
        unsafe { libc::close(keep_pipe[0]) };
    }

    #[test]
    fn should_retry_openpty_error_handles_neg6_and_enxio_only() {
        assert!(should_retry_openpty_error(&io::Error::from_raw_os_error(-6)));
        assert!(should_retry_openpty_error(&io::Error::from_raw_os_error(
            libc::ENXIO
        )));
        assert!(!should_retry_openpty_error(&io::Error::from_raw_os_error(
            libc::EACCES
        )));
        assert!(!should_retry_openpty_error(&io::Error::from_raw_os_error(
            libc::EMFILE
        )));

        let wrapped = format_openpty_error(io::Error::from_raw_os_error(-6));
        assert_eq!(wrapped.kind(), io::ErrorKind::Other);
        assert!(wrapped.raw_os_error().is_none());
        assert!(!wrapped.to_string().contains("Unknown error: -6"));
    }

    #[test]
    fn concurrent_open_pty_pair_never_surfaces_neg6() {
        let handles: Vec<_> = (0..8)
            .map(|_| {
                std::thread::spawn(|| {
                    let mut ws = winsize(PaneSize::default());
                    for _ in 0..50 {
                        let (master, slave) = open_pty_pair(Some(&mut ws)).expect("open_pty_pair");
                        drop(slave);
                        drop(master);
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().expect("worker panicked");
        }
    }

    #[test]
    fn strict_direct_exec_rejects_missing_cwd_and_no_shebang_and_preserves_native_path() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!(
            "thurm-pty-direct-exec-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // 1. Executable text file WITHOUT a shebang fails with ENOEXEC rather than running via /bin/sh.
        let no_shebang = dir.join("no-shebang");
        let marker = dir.join("sh-ran");
        std::fs::write(&no_shebang, format!("touch '{}'\n", marker.display())).unwrap();
        std::fs::set_permissions(&no_shebang, std::fs::Permissions::from_mode(0o755)).unwrap();

        let err = Pty::spawn(SpawnOptions {
            program: no_shebang.display().to_string(),
            args: Vec::new(),
            argv0: None,
            cwd: Some(dir.clone()),
            env: Vec::new(),
            native_path: None,
            strict_cwd: true,
            strict_direct_exec: true,
            size: PaneSize::default(),
        })
        .err()
        .expect("executable text without shebang must fail direct exec");
        assert!(!marker.exists(), "must not fall back to /bin/sh: {err}");

        // 2. Valid shebang script succeeds and receives non-UTF-8 native PATH bytes verbatim.
        let valid_script = dir.join("valid-script");
        let path_dump = dir.join("path.bin");
        std::fs::write(
            &valid_script,
            format!("#!/bin/sh\nprintf '%s' \"$PATH\" > '{}'\n", path_dump.display()),
        )
        .unwrap();
        std::fs::set_permissions(&valid_script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let native_path = OsString::from(std::ffi::OsStr::from_bytes(b"/opt/tools-\xff/bin:/usr/bin:/bin"));
        let mut pty = Pty::spawn(SpawnOptions {
            program: valid_script.display().to_string(),
            args: Vec::new(),
            argv0: None,
            cwd: Some(dir.clone()),
            env: Vec::new(),
            native_path: Some(native_path.clone()),
            strict_cwd: true,
            strict_direct_exec: true,
            size: PaneSize::default(),
        })
        .expect("valid shebang script should spawn");
        let deadline = Instant::now() + Duration::from_secs(5);
        while pty.try_wait().is_none() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        let recorded = std::fs::read(&path_dump).expect("child should write PATH");
        assert_eq!(recorded.as_slice(), native_path.as_bytes());

        // 3. Strict chdir fails when cwd does not exist.
        let missing_dir = dir.join("does-not-exist");
        let err = Pty::spawn(SpawnOptions {
            program: valid_script.display().to_string(),
            args: Vec::new(),
            argv0: None,
            cwd: Some(missing_dir),
            env: Vec::new(),
            native_path: None,
            strict_cwd: true,
            strict_direct_exec: true,
            size: PaneSize::default(),
        })
        .err()
        .expect("missing cwd must fail strict_cwd spawn");
        assert_eq!(err.kind(), io::ErrorKind::NotFound);

        // 4. `make_cloexec_pipe` sets `FD_CLOEXEC` on both ends.
        let (r, w) = make_cloexec_pipe().expect("make_cloexec_pipe");
        let r_flags = unsafe { libc::fcntl(r.as_raw_fd(), libc::F_GETFD) };
        let w_flags = unsafe { libc::fcntl(w.as_raw_fd(), libc::F_GETFD) };
        assert_ne!(r_flags & libc::FD_CLOEXEC, 0, "read end must be CLOEXEC");
        assert_ne!(w_flags & libc::FD_CLOEXEC, 0, "write end must be CLOEXEC");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
