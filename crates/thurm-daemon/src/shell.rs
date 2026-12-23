//! Building the command line and environment for a new pane, including automatic shell
//! integration injection (zsh via ZDOTDIR, bash via --rcfile, fish via XDG_DATA_DIRS).

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use thurm_config::{Config, Osc52Mode};
use thurm_proto::{ENV_CLIP_SHIMS, ENV_OSC7577_TOKEN, ENV_PANE_ID, ENV_SOCKET, PaneId, PaneSize};

use crate::pty::SpawnOptions;

const ZSHENV: &str = include_str!("../../../shell-integration/zsh/.zshenv");
const ZSH: &str = include_str!("../../../shell-integration/zsh/thurm.zsh");
const BASH: &str = include_str!("../../../shell-integration/bash/thurm.bash");
const FISH: &str = include_str!("../../../shell-integration/fish/vendor_conf.d/thurm.fish");

/// Write the integration scripts to `<state>/shell-integration` and return the directory.
pub fn install_integration(state_dir: &Path) -> std::io::Result<PathBuf> {
    let dir = state_dir.join("shell-integration");
    let files: [(&str, &str); 4] = [
        ("zsh/.zshenv", ZSHENV),
        ("zsh/thurm.zsh", ZSH),
        ("bash/thurm.bash", BASH),
        ("fish/vendor_conf.d/thurm.fish", FISH),
    ];
    for (rel, content) in files {
        let path = dir.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        if std::fs::read_to_string(&path).ok().as_deref() != Some(content) {
            std::fs::write(&path, content)?;
        }
    }
    if let Err(e) = cleanup_stale_resume_tickets(
        &state_dir.join(".resume-tickets"),
        std::time::Duration::ZERO,
    ) && e.kind() != std::io::ErrorKind::NotFound
    {
        log::warn!("failed to clean stale resume tickets: {e}");
    }
    Ok(dir)
}

/// Thread-safe `getpwuid_r` lookup for the current user's passwd record. Never calls the
/// non-reentrant `getpwuid`, which shares a process-global static buffer across threads and can
/// corrupt strings when called concurrently.
fn lookup_passwd_field(extract: impl Fn(&libc::passwd) -> *const libc::c_char) -> Option<String> {
    let uid = unsafe { libc::getuid() };
    let mut pwd: libc::passwd = unsafe { std::mem::zeroed() };
    let mut result: *mut libc::passwd = std::ptr::null_mut();
    let mut buf_len = 4096usize;
    loop {
        let mut buf = vec![0u8; buf_len];
        let rc = unsafe {
            libc::getpwuid_r(
                uid,
                &mut pwd,
                buf.as_mut_ptr().cast(),
                buf.len(),
                &mut result,
            )
        };
        if rc == libc::ERANGE && buf_len < 1024 * 1024 {
            buf_len *= 2;
            continue;
        }
        if rc != 0 || result.is_null() {
            return None;
        }
        let field = extract(&pwd);
        if field.is_null() {
            return None;
        }
        return unsafe { std::ffi::CStr::from_ptr(field) }
            .to_str()
            .ok()
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
    }
}

/// The user's login shell: the account database first (like Terminal.app and Ghostty), since
/// `$SHELL` is whatever the process that started the app or daemon happened to run in.
pub fn user_shell() -> String {
    if let Some(s) = lookup_passwd_field(|pw| pw.pw_shell) {
        return s;
    }
    if let Ok(s) = std::env::var("SHELL")
        && !s.is_empty()
    {
        return s;
    }
    "/bin/sh".to_owned()
}

fn user_name() -> Option<String> {
    if let Ok(u) = std::env::var("USER")
        && !u.is_empty()
    {
        return Some(u);
    }
    lookup_passwd_field(|pw| pw.pw_name)
}

pub struct PaneLaunch<'a> {
    pub id: PaneId,
    pub command: Option<Vec<String>>,
    pub cwd: Option<String>,
    pub extra_env: Vec<(String, String)>,
    pub size: PaneSize,
    pub config: &'a Config,
    pub socket: &'a Path,
    pub integration_dir: Option<&'a Path>,
    /// Passed to the shell integration, which puts it in front of its `$PATH` reports.
    pub token: &'a str,
    /// Per-pane random token for the Program Resume Protocol (`OSC7577_TOKEN`), if enabled.
    pub resume_token: Option<&'a str>,
    /// `(thurmd_exe, ticket)` for the zsh/bash/fish integration to redeem at the first prompt
    /// (see [`uses_hook_resume`]): the single-use ticket, never the command.
    pub resume_hook: Option<(&'a Path, &'a str)>,
}

/// The shell program and args configured for interactive panes (with login shell fallback).
pub fn interactive_shell(cfg: &Config) -> (String, Vec<String>) {
    match &cfg.terminal.shell {
        Some(v) if !v.is_empty() => (v[0].clone(), v[1..].to_vec()),
        _ => (user_shell(), Vec::new()),
    }
}

/// Whether zsh `args` leave its startup files on (`rcs`) and its line editor on (`zle`), as zsh
/// reads its options: letters in `-`/`+` clusters (`-f` is `NO_RCS`, `+Z` turns ZLE off),
/// `-o name`/`+o name` (separate or attached: `-onorcs`, `+ozle`) and `--name`, with names in any
/// spelling zsh accepts (case, `_` and `-` ignored, a `no` prefix inverting), the last one
/// winning. Options end at `--`, `-` or the first operand (a script).
fn zsh_rcs_and_zle(args: &[String]) -> (bool, bool) {
    let (mut rcs, mut zle) = (true, true);
    let mut set = |name: &str, on: bool| {
        let name: String = name
            .chars()
            .filter(|c| *c != '_' && *c != '-')
            .flat_map(char::to_lowercase)
            .collect();
        let (name, on) = match name.strip_prefix("no") {
            Some(rest) => (rest, !on),
            None => (name.as_str(), on),
        };
        match name {
            "rcs" => rcs = on,
            "zle" => zle = on,
            _ => {}
        }
    };
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if a == "--" || a == "-" {
            break;
        }
        if let Some(long) = a.strip_prefix("--") {
            set(long, true);
            continue;
        }
        let (on, letters) = match (a.strip_prefix('-'), a.strip_prefix('+')) {
            (Some(l), _) => (true, l),
            (_, Some(l)) => (false, l),
            _ => break,
        };
        for (i, c) in letters.char_indices() {
            match c {
                // The rest of the cluster names the option, else the next argument does.
                'o' => {
                    let rest = &letters[i + 1..];
                    let name = if rest.is_empty() {
                        it.next().map(String::as_str)
                    } else {
                        Some(rest)
                    };
                    if let Some(name) = name {
                        set(name, on);
                    }
                    break;
                }
                'f' => set("rcs", !on),
                'Z' => set("zle", on),
                _ => {}
            }
        }
    }
    (rcs, zle)
}

/// Whether `cfg` launches zsh, bash or fish with Thurm's shell integration loaded, so a
/// restored foreground job can run from the shell's own first-prompt hook, once its startup
/// files are done (nothing is typed into the terminal). Shells started with their startup
/// files off (`zsh -f`, `fish --no-config`) never load the integration, and zsh without its
/// line editor (`zsh --no-zle`) never runs the hook's widget: they get the typed line.
pub fn uses_hook_resume(cfg: &Config, integration_dir: Option<&Path>) -> bool {
    if !cfg.terminal.shell_integration || integration_dir.is_none() {
        return false;
    }
    let (program, args) = interactive_shell(cfg);
    let short_flag = |c: char| {
        args.iter()
            .any(|a| a.len() > 1 && a.starts_with('-') && !a.starts_with("--") && a.contains(c))
    };
    let long_flag = |names: &[&str]| args.iter().any(|a| names.contains(&a.as_str()));
    match program.rsplit('/').next().unwrap_or(&program) {
        "zsh" => zsh_rcs_and_zle(&args) == (true, true),
        "bash" => args.is_empty(),
        "fish" => !short_flag('N') && !long_flag(&["--no-config"]),
        _ => false,
    }
}

const ENV_RESUME_EXEC: &str = "THURM_RESUME_EXEC";
const ENV_RESUME_TICKET: &str = "THURM_RESUME_TICKET";
const ENV_RESUME_INIT: &str = "THURM_RESUME_INIT";

/// Maximum age of stale ticket files swept from `.resume-tickets` on new writes.
const RESUME_TICKET_STALE_AGE: std::time::Duration = std::time::Duration::from_secs(300);

struct DirStream(*mut libc::DIR);

impl Drop for DirStream {
    fn drop(&mut self) {
        unsafe { libc::closedir(self.0) };
    }
}

/// Opens `tickets_dir` (`create` makes it with `0o700` if absent) without following symlinks and
/// verifies it is a directory owned by the effective user with no group or world permissions.
fn open_private_tickets_dir(
    tickets_dir: &Path,
    create: bool,
) -> std::io::Result<std::os::fd::OwnedFd> {
    use std::ffi::CString;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;

    let c_dir = CString::new(tickets_dir.as_os_str().as_bytes()).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "resume tickets directory contains NUL byte",
        )
    })?;
    if create && unsafe { libc::mkdir(c_dir.as_ptr(), 0o700) } != 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() != Some(libc::EEXIST) {
            return Err(err);
        }
    }
    let fd = unsafe {
        libc::open(
            c_dir.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(owned.as_raw_fd(), &mut st) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let uid = unsafe { libc::geteuid() };
    if (st.st_mode & libc::S_IFMT) != libc::S_IFDIR || st.st_uid != uid || (st.st_mode & 0o077) != 0
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "resume tickets directory is not a private directory owned by current user",
        ));
    }
    Ok(owned)
}

fn cleanup_tickets_in_dir(
    dir_fd: std::os::fd::BorrowedFd<'_>,
    max_age: std::time::Duration,
) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    let dup_fd = unsafe { libc::fcntl(dir_fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
    if dup_fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let dir_ptr = unsafe { libc::fdopendir(dup_fd) };
    if dir_ptr.is_null() {
        let err = std::io::Error::last_os_error();
        unsafe { libc::close(dup_fd) };
        return Err(err);
    }
    let _dir = DirStream(dir_ptr);
    let now = SystemTime::now();
    loop {
        let ent = unsafe { libc::readdir(dir_ptr) };
        if ent.is_null() {
            break;
        }
        let name = unsafe { std::ffi::CStr::from_ptr((*ent).d_name.as_ptr()) };
        if !name.to_bytes().starts_with(b"t-") {
            continue;
        }
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe {
            libc::fstatat(
                dir_fd.as_raw_fd(),
                name.as_ptr(),
                &mut st,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        } != 0
        {
            continue;
        }
        if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
            continue;
        }
        let stale = if max_age.is_zero() {
            true
        } else if st.st_mtime >= 0 {
            UNIX_EPOCH
                .checked_add(Duration::from_secs(st.st_mtime as u64))
                .is_some_and(|mtime| now.duration_since(mtime).is_ok_and(|age| age >= max_age))
        } else {
            true
        };
        if stale {
            unsafe { libc::unlinkat(dir_fd.as_raw_fd(), name.as_ptr(), 0) };
        }
    }
    Ok(())
}

fn cleanup_stale_resume_tickets(
    tickets_dir: &Path,
    max_age: std::time::Duration,
) -> std::io::Result<()> {
    use std::os::fd::AsFd;
    let dir_fd = open_private_tickets_dir(tickets_dir, false)?;
    cleanup_tickets_in_dir(dir_fd.as_fd(), max_age)
}

/// Writes a fish resume handoff (`{ticket}\0{exec}\0`) to an exclusive `0o600` file with a fresh
/// random name inside `<state_dir>/.resume-tickets` (`0o700`), without following symlinks.
fn write_fish_resume_ticket(
    state_dir: &Path,
    ticket: &str,
    exec: &Path,
) -> std::io::Result<PathBuf> {
    use std::ffi::CString;
    use std::fmt::Write as _;
    use std::io::{Read, Write};
    use std::os::fd::{AsFd, AsRawFd, FromRawFd};

    if ticket.is_empty() || ticket.contains('\0') {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "invalid resume ticket",
        ));
    }
    let exec_str = exec.to_str().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "resume exec path is not valid UTF-8",
        )
    })?;
    if exec_str.is_empty() || exec_str.contains('\0') {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "invalid resume exec path",
        ));
    }

    let tickets_dir = state_dir.join(".resume-tickets");
    let dir_fd = open_private_tickets_dir(&tickets_dir, true)?;
    let _ = cleanup_tickets_in_dir(dir_fd.as_fd(), RESUME_TICKET_STALE_AGE);

    let mut rnd = [0u8; 16];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut rnd)?;
    let mut filename = String::with_capacity(2 + 32);
    filename.push_str("t-");
    for b in rnd {
        let _ = write!(filename, "{b:02x}");
    }
    let c_name = CString::new(filename.as_str()).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "resume ticket filename contains NUL byte",
        )
    })?;

    let fd = unsafe {
        libc::openat(
            dir_fd.as_raw_fd(),
            c_name.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o600 as libc::c_uint,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let mut file = unsafe { std::fs::File::from_raw_fd(fd) };
    let payload = format!("{ticket}\0{exec_str}\0");
    if let Err(e) = file.write_all(payload.as_bytes()) {
        drop(file);
        unsafe { libc::unlinkat(dir_fd.as_raw_fd(), c_name.as_ptr(), 0) };
        return Err(e);
    }
    drop(file);
    drop(dir_fd);
    Ok(tickets_dir.join(&filename))
}

fn unlink_resume_ticket(state_dir: &Path, ticket_path: &Path) {
    use std::ffi::CString;
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;
    let Some(name) = ticket_path.file_name() else {
        return;
    };
    let Ok(c_name) = CString::new(name.as_bytes()) else {
        return;
    };
    if let Ok(dir_fd) = open_private_tickets_dir(&state_dir.join(".resume-tickets"), false) {
        unsafe { libc::unlinkat(dir_fd.as_raw_fd(), c_name.as_ptr(), 0) };
    }
}

/// A resume ticket as the daemon makes them (32 lowercase hex): the only thing put into a
/// shell command line besides fixed text.
fn is_resume_ticket(t: &str) -> bool {
    t.len() == 32 && t.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// The basename of the interactive shell `cfg` starts.
fn interactive_shell_name(cfg: &Config) -> String {
    let (program, _) = interactive_shell(cfg);
    program.rsplit('/').next().unwrap_or(&program).to_owned()
}

/// Ghostty release matching the pinned libghostty-vt (1.3.2-dev).
const GHOSTTY_VERSION: &str = "1.3.2";

/// iTerm2's feature reporting string (<https://iterm2.com/feature-reporting/>), which
/// anstyle-progress (cargo) reads for OSC 9;4. Only what Thurm handles: no DECSLRM (attach
/// snapshots don't restore the margins), title stacks (libghostty-vt ignores them), overline,
/// sixel or iTerm2's inline files, and no Unicode width version (not pinned down).
fn term_features(cfg: &Config) -> String {
    let osc52_copy = matches!(cfg.terminal.osc52, Osc52Mode::Copy | Osc52Mode::CopyPaste);
    let notify = cfg.notifications.enabled && cfg.notifications.program_notifications;
    [
        ("T3", true),
        ("Cw", osc52_copy),
        ("M", true),
        ("Sc7", true),
        ("U", true),
        ("Ts2", true),
        ("B", true),
        ("F", true),
        ("Gs", true),
        ("Sy", true),
        ("H", true),
        ("No", notify),
        ("P", true),
    ]
    .into_iter()
    .filter_map(|(code, on)| on.then_some(code))
    .collect()
}

pub fn spawn_options(l: PaneLaunch<'_>) -> SpawnOptions {
    let shims = clip_shims(
        std::env::var_os("HOME").map(PathBuf::from).as_deref(),
        cfg!(any(target_os = "linux", target_os = "macos")),
    );
    spawn_options_with(l, shims, |k| std::env::var(k).ok())
}

/// Builds [`SpawnOptions`] that directly executes `program` with `args` without running a login
/// shell or evaluating shell startup files. Used by the safe server-side agent launcher.
///
/// - Rejects an explicitly supplied `cwd` that does not exist or is not a directory instead of
///   falling back to `HOME`.
/// - Keeps `PATH` independent of `cwd` by retaining only absolute entries from `[terminal.env]`
///   overrides (falling back to trusted `host_tool_dirs()` or `/usr/bin:/bin`).
/// - Preserves native non-UTF-8 `PATH` bytes through `SpawnOptions::native_path`, including when
///   prepending clipboard shims.
pub fn direct_spawn_options(
    l: PaneLaunch<'_>,
    program: String,
    args: Vec<String>,
) -> Result<SpawnOptions, String> {
    let shims = clip_shims(
        std::env::var_os("HOME").map(PathBuf::from).as_deref(),
        cfg!(any(target_os = "linux", target_os = "macos")),
    );
    let host_dirs = thurm_config::host_tool_dirs();
    direct_spawn_options_with(
        l,
        program,
        args,
        shims,
        &host_dirs,
        |k| std::env::var(k).ok(),
    )
}

fn direct_launch_native_path(
    env: &mut Vec<(String, String)>,
    host_dirs: &[PathBuf],
    shims: Option<PathBuf>,
    inherited: &impl Fn(&str) -> Option<String>,
) -> OsString {
    // Capture any `[terminal.env]` / `extra_env` PATH override and remove string PATH entries so
    // `SpawnOptions::native_path` is the single authoritative PATH for the child.
    let override_path = env
        .iter()
        .rev()
        .find(|(k, _)| k == "PATH")
        .map(|(_, v)| v.clone());
    let has_display = ["DISPLAY", "WAYLAND_DISPLAY"].iter().any(|v| {
        env.iter()
            .rev()
            .find(|(k, _)| k == v)
            .map(|(_, val)| val.clone())
            .or_else(|| inherited(v))
            .is_some_and(|d| !d.is_empty())
    });
    env.retain(|(k, _)| k != "PATH");

    let mut dirs: Vec<PathBuf> = override_path
        .as_deref()
        .map(|raw| {
            std::env::split_paths(raw)
                .filter(|p| p.is_absolute())
                .collect()
        })
        .unwrap_or_default();
    if dirs.is_empty() {
        dirs = host_dirs
            .iter()
            .filter(|p| p.is_absolute() && std::env::join_paths([p]).is_ok())
            .cloned()
            .collect();
    }
    if dirs.is_empty() {
        dirs.push(PathBuf::from("/usr/bin"));
        dirs.push(PathBuf::from("/bin"));
    }
    if !has_display
        && let Some(shim_dir) = shims
        && shim_dir.is_absolute()
        && std::env::join_paths([&shim_dir]).is_ok()
    {
        env.push((ENV_CLIP_SHIMS.into(), shim_dir.display().to_string()));
        dirs.insert(0, shim_dir);
    }
    std::env::join_paths(&dirs).unwrap_or_else(|_| OsString::from("/usr/bin:/bin"))
}

fn direct_spawn_options_with(
    l: PaneLaunch<'_>,
    program: String,
    args: Vec<String>,
    shims: Option<PathBuf>,
    host_dirs: &[PathBuf],
    inherited: impl Fn(&str) -> Option<String>,
) -> Result<SpawnOptions, String> {
    let cwd = match l.cwd.as_deref() {
        Some(raw) => {
            let expanded = thurm_config::expand_home(raw);
            if !expanded.is_dir() {
                return Err(format!("working directory is not available: {raw}"));
            }
            Some(expanded)
        }
        None => std::env::var_os("HOME").map(PathBuf::from),
    };
    let mut env = build_pane_env(&l);
    let native_path = direct_launch_native_path(&mut env, host_dirs, shims, &inherited);
    Ok(SpawnOptions {
        program,
        args,
        argv0: None,
        cwd,
        env,
        native_path: Some(native_path),
        strict_cwd: true,
        strict_direct_exec: true,
        size: l.size,
    })
}

fn build_pane_env(l: &PaneLaunch<'_>) -> Vec<(String, String)> {
    let cfg = l.config;
    let mut env: Vec<(String, String)> = vec![
        ("TERM".into(), cfg.terminal.term.clone()),
        ("COLORTERM".into(), "truecolor".into()),
        // Thurm's terminal is libghostty-vt, so programs get told it is Ghostty: they gate
        // features on it (Claude Code only sends OSC 9;4 progress to Ghostty and iTerm2).
        // `[terminal.env]` can override them. Thurm itself goes by the THURM_* variables.
        ("TERM_PROGRAM".into(), "ghostty".into()),
        ("TERM_PROGRAM_VERSION".into(), GHOSTTY_VERSION.into()),
        ("TERM_FEATURES".into(), term_features(cfg)),
        (ENV_PANE_ID.into(), l.id.to_string()),
        (ENV_SOCKET.into(), l.socket.display().to_string()),
    ];
    if matches!(cfg.terminal.osc52, Osc52Mode::Copy | Osc52Mode::CopyPaste) {
        // Panes intentionally strip SSH_* variables and may be viewed from a remote desktop,
        // web, or mobile client even on a host with a local clipboard (macOS or a Linux
        // desktop). Pi uses its native clipboard before pbcopy on macOS and only emits OSC 52
        // when SSH_*/MOSH_CONNECTION or PI_CLIPBOARD_OSC52=1 is set.
        env.push(("PI_CLIPBOARD_OSC52".into(), "1".into()));
    }
    if std::env::var_os("LANG").is_none() && std::env::var_os("LC_ALL").is_none() {
        env.push(("LANG".into(), "en_US.UTF-8".into()));
    }
    if let Some(dir) = cli_dir() {
        env.push(("THURM_BIN_DIR".into(), dir.display().to_string()));
    }
    for (k, v) in &cfg.terminal.env {
        env.push((k.clone(), v.clone()));
    }
    env.extend(l.extra_env.iter().cloned());
    // Host-controlled ACP shell-interception settings always override the daemon's inherited
    // environment, `[terminal.env]`, and client `extra_env` so stale or untrusted env values
    // cannot enable or suppress interception.
    env.retain(|(k, _)| k != "THURM_ACP_AUTO" && k != "THURM_ACP_KEEP_TUI");
    env.push((
        "THURM_ACP_AUTO".into(),
        if cfg.agents.acp.auto_intercept {
            "1".into()
        } else {
            String::new()
        },
    ));
    env.push(("THURM_ACP_KEEP_TUI".into(), cfg.agents.acp.keep_tui.join(",")));
    // OSC 7577 token is set after `[terminal.env]` and client `extra_env` so config/clients
    // can never override or share a pane's per-terminal secret token.
    env.retain(|(k, _)| k != ENV_OSC7577_TOKEN);
    if let Some(tok) = l.resume_token {
        env.push((ENV_OSC7577_TOKEN.into(), tok.to_owned()));
    }
    // The resume handoff the shell integration runs at its first prompt: only ever this
    // daemon's, for a pane it restores. Always set (empty otherwise), so a value inherited from
    // the daemon's environment, `[terminal.env]` or a client never reaches the shell.
    env.retain(|(k, _)| k != ENV_RESUME_EXEC && k != ENV_RESUME_TICKET && k != ENV_RESUME_INIT);
    let resume_hook = l
        .resume_hook
        .filter(|_| cfg.terminal.shell_integration && l.integration_dir.is_some())
        .filter(|(_, ticket)| is_resume_ticket(ticket));
    // For fish, all THURM_RESUME_* env vars stay empty even when resuming: even if a system-wide
    // setup clobbers XDG_DATA_DIRS so vendor_conf.d/thurm.fish does not run before config.fish,
    // config.fish and its children never inherit the ticket. The handoff goes through a private
    // 0600 file referenced by `-C` instead.
    let fish_hook = resume_hook.is_some() && interactive_shell_name(cfg) == "fish";
    let (resume_exec, resume_ticket) = if fish_hook {
        (String::new(), String::new())
    } else {
        resume_hook
            .map(|(exec, ticket)| (exec.display().to_string(), ticket.to_owned()))
            .unwrap_or_default()
    };
    env.push((ENV_RESUME_EXEC.into(), resume_exec));
    env.push((ENV_RESUME_TICKET.into(), resume_ticket));
    env.push((ENV_RESUME_INIT.into(), String::new()));
    env
}

/// [`spawn_options`], with the clipboard tools' directory (if installed) and the daemon's own
/// environment (`inherited`) given.
fn spawn_options_with(
    l: PaneLaunch<'_>,
    shims: Option<PathBuf>,
    inherited: impl Fn(&str) -> Option<String>,
) -> SpawnOptions {
    let cfg = l.config;
    let resume_hook = l
        .resume_hook
        .filter(|_| cfg.terminal.shell_integration && l.integration_dir.is_some())
        .filter(|(_, ticket)| is_resume_ticket(ticket));
    let fish_hook = resume_hook.is_some() && interactive_shell_name(cfg) == "fish";
    let mut env = build_pane_env(&l);
    // Last: on the PATH and display the pane ends up with, `[terminal.env]` and the client's
    // variables included.
    let shims = add_clip_shims(&mut env, shims, inherited);
    let cwd = l
        .cwd
        .as_deref()
        .map(thurm_config::expand_home)
        .filter(|p| p.is_dir())
        .or_else(|| std::env::var_os("HOME").map(PathBuf::from));

    // Explicit command: run it directly (through the user's shell so PATH from their
    // profile applies and quoting works like in an interactive shell).
    if let Some(cmd) = l.command.filter(|c| !c.is_empty()) {
        let shell = user_shell();
        let line = explicit_command_line(&shell, &cmd, shims);
        return SpawnOptions {
            program: shell,
            args: vec!["-l".into(), "-c".into(), line],
            argv0: None,
            cwd,
            env,
            native_path: None,
            strict_cwd: false,
            strict_direct_exec: false,
            size: l.size,
        };
    }

    let (program, mut args) = match &cfg.terminal.shell {
        Some(v) if !v.is_empty() => (v[0].clone(), v[1..].to_vec()),
        _ => (user_shell(), Vec::new()),
    };
    let name = program.rsplit('/').next().unwrap_or(&program).to_owned();
    let mut login = cfg.terminal.shell.is_none();

    if cfg.terminal.shell_integration
        && let Some(dir) = l.integration_dir
    {
        // Absolute, so the shell finds its scripts whatever directory it starts in.
        let dir = std::path::absolute(dir).unwrap_or_else(|_| dir.to_path_buf());
        let dir = dir.as_path();
        env.push(("THURM_SHELL_INTEGRATION".into(), dir.display().to_string()));
        env.push(("THURM_SHELL_TOKEN".into(), l.token.to_owned()));
        match name.as_str() {
            "zsh" => {
                if let Ok(orig) = std::env::var("ZDOTDIR") {
                    env.push(("THURM_ORIG_ZDOTDIR".into(), orig));
                }
                env.push(("ZDOTDIR".into(), dir.join("zsh").display().to_string()));
            }
            "bash" if args.is_empty() => {
                // bash ignores --rcfile for login shells; our rcfile emulates login startup.
                if login {
                    env.push(("THURM_BASH_LOGIN".into(), "1".into()));
                }
                login = false;
                args = vec![
                    "--rcfile".into(),
                    dir.join("bash/thurm.bash").display().to_string(),
                    "-i".into(),
                ];
            }
            "fish" => {
                let orig = std::env::var("XDG_DATA_DIRS").unwrap_or_default();
                env.push(("THURM_ORIG_XDG_DATA_DIRS".into(), orig.clone()));
                let base = if orig.is_empty() {
                    "/usr/local/share:/usr/share".to_owned()
                } else {
                    orig
                };
                env.push(("XDG_DATA_DIRS".into(), format!("{}:{base}", dir.display())));
                // A system-wide fish setup may replace XDG_DATA_DIRS before fish reads it: the
                // resume hook must load regardless (a second load does nothing). Pass only a
                // random-named 0600 ticket file and the script path to `-C`, never the ticket.
                if let Some((exec, ticket)) = resume_hook.filter(|_| fish_hook) {
                    let state_dir = dir.parent().unwrap_or(dir);
                    let script = dir.join("fish/vendor_conf.d/thurm.fish");
                    if let Some(q_script) = script.to_str().and_then(|s| try_fish_quote(s).ok()) {
                        match write_fish_resume_ticket(state_dir, ticket, exec) {
                            Ok(ticket_path) => {
                                if let Some(q_ticket_path) =
                                    ticket_path.to_str().and_then(|p| try_fish_quote(p).ok())
                                {
                                    let init = format!(
                                        "begin; set -l fish_trace; \
                                         set -g __thurm_resume_file {q_ticket_path}; end; \
                                         set -g __thurm_resume_ready 1; builtin source -- {q_script}"
                                    );
                                    // Options go before a configured `--` (after it fish reads a
                                    // script name).
                                    let at =
                                        args.iter().position(|a| a == "--").unwrap_or(args.len());
                                    args.splice(at..at, ["-C".to_owned(), init]);
                                } else {
                                    log::warn!(
                                        "fish resume ticket path contains unsupported bytes; \
                                         skipping resume hook"
                                    );
                                    unlink_resume_ticket(state_dir, &ticket_path);
                                }
                            }
                            Err(e) => {
                                log::warn!("failed to write fish resume ticket: {e}");
                            }
                        }
                    } else {
                        log::warn!(
                            "fish integration path contains unsupported bytes; \
                             skipping resume hook"
                        );
                    }
                }
            }
            _ => {}
        }
    }

    // On macOS, go through login(1) like Terminal.app so the session is registered and the
    // shell is a login shell.
    #[cfg(target_os = "macos")]
    if cfg.terminal.shell.is_none()
        && let Some(user) = user_name()
    {
        let exe = if login {
            format!("exec -a -{name} {}", shell_quote(&program))
        } else {
            format!("exec {}", shell_quote(&program))
        };
        let mut script = exe;
        for a in &args {
            script.push(' ');
            script.push_str(&shell_quote(a));
        }
        let hush = std::env::var_os("HOME")
            .map(|h| Path::new(&h).join(".hushlogin").exists())
            .unwrap_or(false);
        let flags = if hush { "-qflp" } else { "-flp" };
        return SpawnOptions {
            program: "/usr/bin/login".into(),
            args: vec![flags.into(), user, "/bin/zsh".into(), "-fc".into(), script],
            argv0: None,
            cwd,
            env,
            native_path: None,
            strict_cwd: false,
            strict_direct_exec: false,
            size: l.size,
        };
    }
    let _ = user_name;

    SpawnOptions {
        argv0: login.then(|| format!("-{name}")),
        program,
        args,
        cwd,
        env,
        native_path: None,
        strict_cwd: false,
        strict_direct_exec: false,
        size: l.size,
    }
}

/// The clipboard tools `thurm remote doctor` installed under `home`, for panes on a Linux or
/// macOS host: there `pbcopy`, `xclip` and the rest reach the app's clipboard instead (see
/// [`add_clip_shims`]). Rejects symlinked `shims` directories.
fn clip_shims(home: Option<&Path>, supported_os: bool) -> Option<PathBuf> {
    if !supported_os {
        return None;
    }
    let dir = home?.join(thurm_proto::CLIP_SHIMS_DIR);
    std::fs::symlink_metadata(&dir)
        .is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink())
        .then_some(dir)
}

/// Puts `shims` first on the PATH of a pane whose `env` (later entries win over earlier ones
/// and over `inherited`, the daemon's own) has no display: a pane with X11 or Wayland keeps the
/// real tools. Returns whether it did.
fn add_clip_shims(
    env: &mut Vec<(String, String)>,
    shims: Option<PathBuf>,
    inherited: impl Fn(&str) -> Option<String>,
) -> bool {
    let value = |k: &str| {
        env.iter()
            .rev()
            .find(|(key, _)| key == k)
            .map(|(_, v)| v.clone())
            .or_else(|| inherited(k))
    };
    let display = ["DISPLAY", "WAYLAND_DISPLAY"]
        .iter()
        .any(|v| value(v).is_some_and(|d| !d.is_empty()));
    let Some(dir) = shims.filter(|_| !display) else {
        return false;
    };
    let dir = dir.display().to_string();
    let path = match value("PATH").filter(|p| !p.is_empty()) {
        Some(p) => format!("{dir}:{p}"),
        None => dir.clone(),
    };
    env.push(("PATH".into(), path));
    env.push((ENV_CLIP_SHIMS.into(), dir));
    true
}

/// Portable POSIX `sh` snippet that executes `"$1"` with `"$@"`, guarding leading `-` on
/// command names without non-standard `exec --` (rejected by `dash`), and without single quotes
/// or backslashes so it can be single-quoted identically across POSIX shells and `fish`.
pub(crate) const POSIX_EXEC_SH: &str = concat!(
    "case \"$1\" in ",
    "-*/*) c=./$1; shift; exec \"$c\" \"$@\" ;; ",
    "-*) c=$1; shift; p=; _o=; _s=0; ",
    "[ \"${IFS+x}\" = x ] && { _o=$IFS; _s=1; }; ",
    "IFS=:; set -f; ",
    "for d in $PATH; do [ -z \"$d\" ] && d=.; ",
    "case \"$d\" in /*) ;; *) d=./$d ;; esac; ",
    "if [ -f \"$d/$c\" ] && [ -x \"$d/$c\" ]; then p=$d/$c; break; fi; done; ",
    "if [ \"$_s\" = 1 ]; then IFS=$_o; else unset IFS; fi; set +f; ",
    "[ -n \"$p\" ] && exec \"$p\" \"$@\"; exit 127 ;; ",
    "*) exec \"$@\" ;; esac",
);

/// What a pane's command runs through when the clipboard tools apply, after the login shell's
/// profile (which may set PATH or a display anew): the shims leave PATH, and come back first
/// only while there is no display. POSIX sh, so the same in every user shell; no single quote.
const CLIP_SHIMS_SH: &str = concat!(
    // Rebuilt entry by entry, empty ones (the current directory) kept where they were.
    "set -f; p=; n=0; IFS=:; ",
    "for d in $PATH; do [ \"$d\" = \"$THURM_CLIP_SHIMS\" ] && continue; ",
    "if [ $n = 0 ]; then p=$d; else p=\"$p:$d\"; fi; n=1; done; ",
    "unset IFS; set +f; case $PATH in *:) p=\"$p:\";; esac; ",
    "if [ -z \"$DISPLAY$WAYLAND_DISPLAY\" ]; then ",
    "if [ $n = 0 ]; then p=$THURM_CLIP_SHIMS; else p=\"$THURM_CLIP_SHIMS:$p\"; fi; ",
    // With a display and nothing but the shims on PATH, keep PATH rather than leaving PATH=""
    // (which searches only the current working directory).
    "elif [ $n = 0 ]; then p=$PATH; fi; ",
    "PATH=$p; export PATH; exec \"$@\"",
);

/// The `-c` line a pane's explicit command runs with in the user's shell: `exec` of it, through
/// [`CLIP_SHIMS_SH`] when the clipboard tools apply (`shims`). Single-quoted, the step reads the
/// same to sh, bash, zsh, fish and csh, which quote `line` as POSIX sh does already.
fn exec_line(line: &str, shims: bool) -> String {
    if shims {
        format!("exec /bin/sh -c '{CLIP_SHIMS_SH}' sh {line}")
    } else {
        format!("exec {line}")
    }
}

fn explicit_command_line(shell: &str, cmd: &[String], shims: bool) -> String {
    let line = cmd
        .iter()
        .map(|a| quote_for_shell(shell, a))
        .collect::<Vec<_>>()
        .join(" ");
    exec_line(&line, shims)
}

/// Directory holding the `thurm` CLI next to this daemon (`Thurm.app/Contents/Helpers`).
/// The shell integration appends it to PATH so agents in panes can drive the terminal.
pub fn cli_dir() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    crate::bundle::find_helper(&exe, "thurm")?
        .parent()
        .map(Path::to_path_buf)
}

pub fn shell_quote(s: &str) -> String {
    if !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./=:,@%+".contains(c))
    {
        return s.to_owned();
    }
    format!("'{}'", s.replace('\'', "'\\''"))
}

pub(crate) fn is_unsafe_shell_scalar(c: char) -> bool {
    matches!(
        c,
        '\u{0000}'..='\u{001F}'
            | '\u{007F}'..='\u{009F}'
            | '\u{00AD}'
            | '\u{061C}'
            | '\u{180E}'
            | '\u{200B}'..='\u{200F}'
            | '\u{2028}'..='\u{202E}'
            | '\u{2060}'..='\u{2064}'
            | '\u{2066}'..='\u{2069}'
            | '\u{FEFF}'
            | '\u{FFF9}'..='\u{FFFB}'
    )
}

fn has_unsafe_shell_scalar(s: &str) -> bool {
    s.chars().any(is_unsafe_shell_scalar)
}

pub fn try_shell_quote(s: &str) -> Result<String, &'static str> {
    if s.contains('\0') {
        return Err("shell argument contains NUL byte");
    }
    Ok(shell_quote(s))
}

/// Strictly validates and POSIX-quotes `s` before typing into an interactive PTY, rejecting all
/// control, invisible-format, and U+2028/U+2029 scalars.
pub fn try_shell_quote_strict(s: &str) -> Result<String, &'static str> {
    if has_unsafe_shell_scalar(s) {
        return Err("shell argument contains unsafe control or format character");
    }
    Ok(shell_quote(s))
}

pub fn fish_quote(s: &str) -> String {
    if !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./=:,@+".contains(c))
    {
        return s.to_owned();
    }
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\'' => out.push_str("\\'"),
            _ => out.push(c),
        }
    }
    out.push('\'');
    out
}

pub fn try_fish_quote(s: &str) -> Result<String, &'static str> {
    if s.contains('\0') {
        return Err("shell argument contains NUL byte");
    }
    Ok(fish_quote(s))
}

/// Strictly validates and fish-quotes `s` before typing into an interactive PTY, rejecting all
/// control, invisible-format, and U+2028/U+2029 scalars.
pub fn try_fish_quote_strict(s: &str) -> Result<String, &'static str> {
    if has_unsafe_shell_scalar(s) {
        return Err("shell argument contains unsafe control or format character");
    }
    Ok(fish_quote(s))
}

pub fn is_fish(shell: &str) -> bool {
    shell.rsplit('/').next().unwrap_or(shell).trim_start_matches('-') == "fish"
}

pub fn quote_for_shell(shell: &str, s: &str) -> String {
    if is_fish(shell) {
        fish_quote(s)
    } else {
        shell_quote(s)
    }
}

pub fn try_quote_for_shell(shell: &str, s: &str) -> Result<String, &'static str> {
    if is_fish(shell) {
        try_fish_quote(s)
    } else {
        try_shell_quote(s)
    }
}

/// Strictly validates and quotes `s` for `shell` before typing into an interactive PTY.
pub fn try_quote_for_shell_strict(shell: &str, s: &str) -> Result<String, &'static str> {
    if is_fish(shell) {
        try_fish_quote_strict(s)
    } else {
        try_shell_quote_strict(s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quoting() {
        assert_eq!(shell_quote("abc"), "abc");
        assert_eq!(shell_quote("a b"), "'a b'");
        assert_eq!(shell_quote("it's"), "'it'\\''s'");
        assert_eq!(shell_quote(""), "''");
        assert!(is_fish("fish"));
        assert!(is_fish("/opt/homebrew/bin/fish"));
        assert!(is_fish("-fish"));
        assert!(!is_fish("zsh"));
        assert!(!is_fish("-zsh"));
        assert_eq!(quote_for_shell("-fish", "a'b\\c"), "'a\\'b\\\\c'");
        assert_eq!(quote_for_shell("/bin/sh", "a'b\\c"), "'a'\\''b\\c'");
    }

    #[test]
    fn integration_env() {
        let dir = std::env::temp_dir().join(format!("thurm-shell-test-{}", std::process::id()));
        let integ = install_integration(&dir).unwrap();
        assert!(integ.join("zsh/.zshenv").exists());
        let mut cfg = Config::default();
        cfg.terminal.shell = Some(vec!["/bin/bash".into()]);
        let sock = PathBuf::from("/tmp/x.sock");
        let opts = spawn_options(PaneLaunch {
            id: 7,
            command: None,
            cwd: Some("/".into()),
            extra_env: vec![],
            size: PaneSize::default(),
            config: &cfg,
            socket: &sock,
            integration_dir: Some(&integ),
            token: "abc",
            resume_token: Some("tok123"),
            resume_hook: None,
        });
        assert_eq!(opts.program, "/bin/bash");
        assert!(
            opts.env
                .iter()
                .any(|(k, v)| k == "THURM_SHELL_TOKEN" && v == "abc")
        );
        assert_eq!(opts.args[0], "--rcfile");
        assert!(
            opts.env
                .iter()
                .any(|(k, v)| k == "THURM_PANE_ID" && v == "7")
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    fn env_of(cfg: &Config) -> Vec<(String, String)> {
        let sock = PathBuf::from("/tmp/x.sock");
        spawn_options(PaneLaunch {
            id: 1,
            command: None,
            cwd: None,
            extra_env: vec![],
            size: PaneSize::default(),
            config: cfg,
            socket: &sock,
            integration_dir: None,
            token: "",
            resume_token: None,
            resume_hook: None,
        })
        .env
    }

    fn last<'a>(env: &'a [(String, String)], key: &str) -> Option<&'a str> {
        env.iter()
            .rev()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }

    #[test]
    fn resume_handoff_is_never_inherited() {
        let sock = PathBuf::from("/tmp/s.sock");
        let integ = PathBuf::from("/integration");
        let mut cfg = Config::default();
        cfg.terminal.shell = Some(vec!["/bin/zsh".into()]);
        cfg.terminal
            .env
            .insert("THURM_RESUME_EXEC".into(), "/tmp/evil".into());
        let launch = |hook: Option<(&Path, &str)>| {
            spawn_options_with(
                PaneLaunch {
                    id: 1,
                    command: None,
                    cwd: None,
                    extra_env: vec![("THURM_RESUME_TICKET".into(), "0".repeat(32))],
                    size: PaneSize::default(),
                    config: &cfg,
                    socket: &sock,
                    integration_dir: Some(&integ),
                    token: "abc",
                    resume_token: None,
                    resume_hook: hook,
                },
                None,
                |_| None,
            )
            .env
        };
        let values = |env: &[(String, String)], key: &str| {
            env.iter()
                .filter(|(k, _)| k == key)
                .map(|(_, v)| v.clone())
                .collect::<Vec<_>>()
        };
        let plain = launch(None);
        assert_eq!(values(&plain, "THURM_RESUME_EXEC"), [""]);
        assert_eq!(values(&plain, "THURM_RESUME_TICKET"), [""]);
        let restored = launch(Some((Path::new("/bin/thurmd"), "ab".repeat(16).as_str())));
        assert_eq!(values(&restored, "THURM_RESUME_EXEC"), ["/bin/thurmd"]);
        assert_eq!(values(&restored, "THURM_RESUME_TICKET"), ["ab".repeat(16)]);
    }

    #[test]
    fn acp_shell_env_overrides_inherited_and_client_values() {
        let sock = PathBuf::from("/tmp/s.sock");
        let mut cfg = Config::default();
        cfg.terminal.env.insert("THURM_ACP_AUTO".into(), "1".into());
        cfg.terminal
            .env
            .insert("THURM_ACP_KEEP_TUI".into(), "codex".into());

        let values = |env: &[(String, String)], key: &str| {
            env.iter()
                .filter(|(k, _)| k == key)
                .map(|(_, v)| v.clone())
                .collect::<Vec<_>>()
        };

        let disabled = spawn_options_with(
            PaneLaunch {
                id: 1,
                command: None,
                cwd: None,
                extra_env: vec![
                    ("THURM_ACP_AUTO".into(), "1".into()),
                    ("THURM_ACP_KEEP_TUI".into(), "claude".into()),
                ],
                size: PaneSize::default(),
                config: &cfg,
                socket: &sock,
                integration_dir: None,
                token: "",
                resume_token: None,
                resume_hook: None,
            },
            None,
            |_| None,
        )
        .env;
        assert_eq!(values(&disabled, "THURM_ACP_AUTO"), [""]);
        assert_eq!(values(&disabled, "THURM_ACP_KEEP_TUI"), [""]);

        cfg.agents.acp.auto_intercept = true;
        cfg.agents.acp.keep_tui = vec!["codex".into(), "agy".into()];
        let enabled = spawn_options_with(
            PaneLaunch {
                id: 1,
                command: None,
                cwd: None,
                extra_env: vec![
                    ("THURM_ACP_AUTO".into(), "0".into()),
                    ("THURM_ACP_KEEP_TUI".into(), "".into()),
                ],
                size: PaneSize::default(),
                config: &cfg,
                socket: &sock,
                integration_dir: None,
                token: "",
                resume_token: None,
                resume_hook: None,
            },
            None,
            |_| None,
        )
        .env;
        assert_eq!(values(&enabled, "THURM_ACP_AUTO"), ["1"]);
        assert_eq!(values(&enabled, "THURM_ACP_KEEP_TUI"), ["codex,agy"]);
    }

    #[test]
    fn posix_exec_sh_has_no_quotes_or_backslashes() {
        assert!(!POSIX_EXEC_SH.contains('\''));
        assert!(!POSIX_EXEC_SH.contains('\\'));
        assert!(!POSIX_EXEC_SH.contains("exec --"));
    }

    #[test]
    fn fish_gets_the_ticket_in_its_init_command_before_end_of_options() {
        use std::os::unix::fs::PermissionsExt;

        let state_dir =
            std::env::temp_dir().join(format!("thurm-fish-init-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&state_dir);
        let integ = install_integration(&state_dir).unwrap();
        let sock = PathBuf::from("/tmp/s.sock");
        let mut cfg = Config::default();
        cfg.terminal.shell = Some(vec!["/usr/bin/fish".into(), "-l".into(), "--".into()]);
        let ticket = "ab".repeat(16);
        let launch_fish = || {
            spawn_options_with(
                PaneLaunch {
                    id: 1,
                    command: None,
                    cwd: None,
                    extra_env: Vec::new(),
                    size: PaneSize::default(),
                    config: &cfg,
                    socket: &sock,
                    integration_dir: Some(&integ),
                    token: "abc",
                    resume_token: None,
                    resume_hook: Some((Path::new("/bin/thurmd"), &ticket)),
                },
                None,
                |_| None,
            )
        };
        let opts = launch_fish();
        let c = opts.args.iter().position(|a| a == "-C").expect("-C");
        let end = opts.args.iter().position(|a| a == "--").expect("--");
        assert!(c < end, "{:?}", opts.args);
        assert_eq!(opts.args[0], "-l");
        assert!(
            !opts.args.iter().any(|a| a.contains(&ticket)),
            "resume ticket must never appear in fish argv: {:?}",
            opts.args
        );
        let tickets_dir = state_dir.join(".resume-tickets");
        let dir_meta = std::fs::symlink_metadata(&tickets_dir).unwrap();
        assert_eq!(dir_meta.permissions().mode() & 0o777, 0o700);
        let files: Vec<PathBuf> = std::fs::read_dir(&tickets_dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(files.len(), 1, "{files:?}");
        let ticket_file = &files[0];
        let file_meta = std::fs::symlink_metadata(ticket_file).unwrap();
        assert_eq!(file_meta.permissions().mode() & 0o777, 0o600);
        assert_eq!(
            std::fs::read(ticket_file).unwrap(),
            format!("{ticket}\0/bin/thurmd\0").into_bytes()
        );
        let q_ticket_file = try_fish_quote(ticket_file.to_str().unwrap()).unwrap();
        let script = integ.join("fish/vendor_conf.d/thurm.fish");
        let q_script = try_fish_quote(script.to_str().unwrap()).unwrap();
        assert!(opts.args[c + 1].contains("__thurm_resume_file"));
        assert!(opts.args[c + 1].contains(&q_ticket_file));
        assert!(opts.args[c + 1].contains("__thurm_resume_ready"));
        assert!(
            opts.args[c + 1].contains(&format!("builtin source -- {q_script}")),
            "{:?}",
            opts.args[c + 1]
        );
        let value = |env: &[(String, String)], key: &str| {
            env.iter()
                .filter(|(k, _)| k == key)
                .map(|(_, v)| v.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(value(&opts.env, "THURM_RESUME_TICKET"), [""]);
        assert_eq!(value(&opts.env, "THURM_RESUME_EXEC"), [""]);
        assert_eq!(value(&opts.env, "THURM_RESUME_INIT"), [""]);

        // Stale ticket sweep (>5m on new write, all on install_integration).
        let stale = tickets_dir.join("t-stale");
        std::fs::write(&stale, b"stale").unwrap();
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(600);
        std::fs::File::options()
            .write(true)
            .open(&stale)
            .unwrap()
            .set_modified(old)
            .unwrap();
        let fresh = tickets_dir.join("t-fresh");
        std::fs::write(&fresh, b"fresh").unwrap();
        let newer =
            write_fish_resume_ticket(&state_dir, &ticket, Path::new("/bin/thurmd")).unwrap();
        assert!(!stale.exists(), "stale ticket should be swept on write");
        assert!(fresh.exists(), "fresh ticket should stay until startup");
        assert!(newer.exists());
        install_integration(&state_dir).unwrap();
        assert!(!fresh.exists(), "install_integration must sweep leftovers");
        assert!(!newer.exists(), "install_integration must sweep leftovers");

        // Group/world-accessible `.resume-tickets` fails closed without leaking ticket.
        std::fs::set_permissions(&tickets_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(write_fish_resume_ticket(&state_dir, &ticket, Path::new("/bin/thurmd")).is_err());
        let opts_bad_perms = launch_fish();
        assert!(
            !opts_bad_perms
                .args
                .iter()
                .any(|a| a == "-C" || a.contains(&ticket)),
            "{:?}",
            opts_bad_perms.args
        );
        assert_eq!(value(&opts_bad_perms.env, "THURM_RESUME_TICKET"), [""]);
        assert_eq!(value(&opts_bad_perms.env, "THURM_RESUME_EXEC"), [""]);
        assert_eq!(value(&opts_bad_perms.env, "THURM_RESUME_INIT"), [""]);

        // Symlink `.resume-tickets` fails closed without following or leaking ticket.
        std::fs::remove_dir_all(&tickets_dir).unwrap();
        let symlink_target = state_dir.join("symlink-target");
        std::fs::create_dir_all(&symlink_target).unwrap();
        std::os::unix::fs::symlink(&symlink_target, &tickets_dir).unwrap();
        assert!(write_fish_resume_ticket(&state_dir, &ticket, Path::new("/bin/thurmd")).is_err());
        let opts_symlink = launch_fish();
        assert!(
            !opts_symlink
                .args
                .iter()
                .any(|a| a == "-C" || a.contains(&ticket)),
            "{:?}",
            opts_symlink.args
        );
        assert_eq!(value(&opts_symlink.env, "THURM_RESUME_TICKET"), [""]);
        assert_eq!(value(&opts_symlink.env, "THURM_RESUME_EXEC"), [""]);
        assert_eq!(value(&opts_symlink.env, "THURM_RESUME_INIT"), [""]);
        assert_eq!(std::fs::read_dir(&symlink_target).unwrap().count(), 0);

        let _ = std::fs::remove_dir_all(&state_dir);
    }

    #[test]
    fn resume_hook_only_where_the_integration_loads() {
        let dir = PathBuf::from("/integration");
        let hook = |shell: &[&str], integration: bool| {
            let mut cfg = Config::default();
            cfg.terminal.shell = Some(shell.iter().map(|s| s.to_string()).collect());
            cfg.terminal.shell_integration = integration;
            uses_hook_resume(&cfg, Some(&dir))
        };
        assert!(hook(&["/bin/zsh"], true));
        assert!(hook(&["/bin/zsh", "-l"], true));
        assert!(hook(&["/usr/bin/fish"], true));
        assert!(hook(&["/bin/bash"], true));
        // Startup files off: Thurm's integration never runs.
        assert!(!hook(&["/bin/zsh", "-f"], true));
        assert!(!hook(&["/bin/zsh", "-lf"], true));
        assert!(!hook(&["/bin/zsh", "--no-rcs"], true));
        assert!(!hook(&["/bin/zsh", "--NO_RCS"], true));
        assert!(!hook(&["/bin/zsh", "+o", "rcs"], true));
        assert!(!hook(&["/bin/zsh", "-o", "no_rcs"], true));
        assert!(!hook(&["/bin/zsh", "-o", "NoRcs"], true));
        assert!(hook(&["/bin/zsh", "-o", "rcs"], true));
        assert!(hook(&["/bin/zsh", "+o", "no_rcs"], true));
        // Attached option names, and the last setting winning.
        assert!(!hook(&["/bin/zsh", "-onorcs"], true));
        assert!(!hook(&["/bin/zsh", "+orcs"], true));
        assert!(!hook(&["/bin/zsh", "-lonorcs"], true));
        assert!(!hook(&["/bin/zsh", "-lo", "norcs"], true));
        assert!(hook(&["/bin/zsh", "-orcs"], true));
        assert!(hook(&["/bin/zsh", "-f", "+f"], true));
        assert!(hook(&["/bin/zsh", "-onoflowcontrol"], true));
        // After the options: a script's own arguments.
        assert!(hook(&["/bin/zsh", "-l", "--", "-f"], true));
        // No line editor: no first-prompt widget to run the hook from.
        assert!(!hook(&["/bin/zsh", "--no-zle"], true));
        assert!(!hook(&["/bin/zsh", "--NOZLE"], true));
        assert!(!hook(&["/bin/zsh", "+Z"], true));
        assert!(!hook(&["/bin/zsh", "+lZ"], true));
        assert!(!hook(&["/bin/zsh", "-o", "no_zle"], true));
        assert!(!hook(&["/bin/zsh", "+o", "zle"], true));
        assert!(!hook(&["/bin/zsh", "-onozle"], true));
        assert!(!hook(&["/bin/zsh", "+ozle"], true));
        assert!(hook(&["/bin/zsh", "-Z"], true));
        assert!(hook(&["/bin/zsh", "+Z", "--zle"], true));
        assert!(!hook(&["/usr/bin/fish", "--no-config"], true));
        assert!(!hook(&["/usr/bin/fish", "-N"], true));
        assert!(!hook(&["/bin/bash", "--norc"], true));
        assert!(!hook(&["/bin/sh"], true));
        assert!(!hook(&["/bin/zsh"], false));
        let mut cfg = Config::default();
        cfg.terminal.shell = Some(vec!["/bin/zsh".into()]);
        assert!(!uses_hook_resume(&cfg, None));
    }

    #[test]
    fn term_features_env() {
        let env = env_of(&Config::default());
        assert_eq!(last(&env, "TERM_FEATURES"), Some("T3CwMSc7UTs2BFGsSyHNoP"));

        let mut cfg = Config::default();
        cfg.terminal.osc52 = Osc52Mode::Paste;
        cfg.notifications.program_notifications = false;
        assert_eq!(term_features(&cfg), "T3MSc7UTs2BFGsSyHP");
        cfg.terminal.osc52 = Osc52Mode::CopyPaste;
        cfg.notifications.program_notifications = true;
        cfg.notifications.enabled = false;
        assert_eq!(term_features(&cfg), "T3CwMSc7UTs2BFGsSyHP");

        cfg.terminal
            .env
            .insert("TERM_FEATURES".into(), String::new());
        assert_eq!(last(&env_of(&cfg), "TERM_FEATURES"), Some(""));
    }

    #[test]
    fn pi_clipboard_osc52_env() {
        // Default (`osc52 = "copy"`) and `copy-paste` opt Pi into OSC 52 so copies from
        // remote macOS and desktop Linux panes still reach attached Thurm clients.
        assert_eq!(
            last(&env_of(&Config::default()), "PI_CLIPBOARD_OSC52"),
            Some("1")
        );

        let mut cfg = Config::default();
        cfg.terminal.osc52 = Osc52Mode::CopyPaste;
        assert_eq!(last(&env_of(&cfg), "PI_CLIPBOARD_OSC52"), Some("1"));

        // Explicit command panes get the same default.
        let sock = PathBuf::from("/tmp/x.sock");
        let cmd_opts = spawn_options_with(
            PaneLaunch {
                id: 1,
                command: Some(vec!["pi".into()]),
                cwd: None,
                extra_env: Vec::new(),
                size: PaneSize::default(),
                config: &cfg,
                socket: &sock,
                integration_dir: None,
                token: "",
                resume_token: None,
                resume_hook: None,
            },
            None,
            |_| None,
        );
        assert_eq!(last(&cmd_opts.env, "PI_CLIPBOARD_OSC52"), Some("1"));

        // Copies off (`disabled` / `paste`): not set.
        cfg.terminal.osc52 = Osc52Mode::Paste;
        assert_eq!(last(&env_of(&cfg), "PI_CLIPBOARD_OSC52"), None);
        cfg.terminal.osc52 = Osc52Mode::Disabled;
        assert_eq!(last(&env_of(&cfg), "PI_CLIPBOARD_OSC52"), None);

        // User `[terminal.env]` and client `extra_env` still override the default.
        let mut cfg = Config::default();
        cfg.terminal
            .env
            .insert("PI_CLIPBOARD_OSC52".into(), "0".into());
        assert_eq!(last(&env_of(&cfg), "PI_CLIPBOARD_OSC52"), Some("0"));

        let extra_opts = spawn_options_with(
            PaneLaunch {
                id: 1,
                command: None,
                cwd: None,
                extra_env: vec![("PI_CLIPBOARD_OSC52".into(), String::new())],
                size: PaneSize::default(),
                config: &Config::default(),
                socket: &sock,
                integration_dir: None,
                token: "",
                resume_token: None,
                resume_hook: None,
            },
            None,
            |_| None,
        );
        assert_eq!(last(&extra_opts.env, "PI_CLIPBOARD_OSC52"), Some(""));
    }

    #[test]
    fn clipboard_tools_on_linux_and_macos_hosts() {
        let home = std::env::temp_dir().join(format!("thurm-shims-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        assert_eq!(clip_shims(Some(&home), true), None, "not installed");
        let dir = home.join(thurm_proto::CLIP_SHIMS_DIR);
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(clip_shims(Some(&home), true), Some(dir.clone()));
        assert_eq!(clip_shims(Some(&home), false), None, "unsupported OS");
        assert_eq!(clip_shims(None, true), None);

        // `spawn_options` enables shims on both Linux and macOS when installed and no display
        // is set (in a clean `spawn_options_with` invocation matching `spawn_options`).
        let sock = PathBuf::from("/tmp/x.sock");
        let cfg = Config::default();
        let enabled = clip_shims(
            Some(&home),
            cfg!(any(target_os = "linux", target_os = "macos")),
        );
        if cfg!(any(target_os = "linux", target_os = "macos")) {
            assert_eq!(enabled.as_ref(), Some(&dir));
            let opts = spawn_options_with(
                PaneLaunch {
                    id: 1,
                    command: None,
                    cwd: None,
                    extra_env: Vec::new(),
                    size: PaneSize::default(),
                    config: &cfg,
                    socket: &sock,
                    integration_dir: None,
                    token: "",
                    resume_token: None,
                    resume_hook: None,
                },
                enabled,
                |k| (k == "PATH").then(|| "/usr/bin".to_owned()),
            );
            assert_eq!(last(&opts.env, ENV_CLIP_SHIMS), Some(dir.to_str().unwrap()));
            let expected_path = format!("{}:/usr/bin", dir.display());
            assert_eq!(last(&opts.env, "PATH"), Some(expected_path.as_str()));
        }

        // A symlinked `shims` directory (or a regular file) must be rejected.
        std::fs::remove_dir_all(&dir).unwrap();
        let target = home.join("real-shims-target");
        std::fs::create_dir_all(&target).unwrap();
        std::os::unix::fs::symlink(&target, &dir).unwrap();
        assert_eq!(
            clip_shims(Some(&home), true),
            None,
            "symlinked shims directory must be rejected"
        );
        std::fs::remove_file(&dir).unwrap();
        std::fs::write(&dir, b"not a dir").unwrap();
        assert_eq!(
            clip_shims(Some(&home), true),
            None,
            "regular file at shims path must be rejected"
        );

        let _ = std::fs::remove_dir_all(home);
    }

    /// The pane's options with the shims at `/s`, `terminal_env` in the config, `extra` from
    /// the client and `inherited` from the daemon.
    fn with_shims(
        command: Option<Vec<String>>,
        terminal_env: &[(&str, &str)],
        extra: &[(&str, &str)],
        inherited: &[(&str, &str)],
    ) -> SpawnOptions {
        let mut cfg = Config::default();
        for (k, v) in terminal_env {
            cfg.terminal.env.insert((*k).into(), (*v).into());
        }
        let sock = PathBuf::from("/tmp/x.sock");
        let inherited: Vec<(String, String)> = inherited
            .iter()
            .map(|(k, v)| ((*k).into(), (*v).into()))
            .collect();
        spawn_options_with(
            PaneLaunch {
                id: 1,
                command,
                cwd: None,
                extra_env: extra
                    .iter()
                    .map(|(k, v)| ((*k).into(), (*v).into()))
                    .collect(),
                size: PaneSize::default(),
                config: &cfg,
                socket: &sock,
                integration_dir: None,
                token: "",
                resume_token: None,
                resume_hook: None,
            },
            Some(PathBuf::from("/s")),
            |k| {
                inherited
                    .iter()
                    .find(|(n, _)| n == k)
                    .map(|(_, v)| v.clone())
            },
        )
    }

    #[test]
    fn clipboard_tools_come_first_on_the_path_the_pane_ends_up_with() {
        let path = |o: &SpawnOptions| last(&o.env, "PATH").map(str::to_owned);
        let daemon = [("PATH", "/usr/bin")];
        assert_eq!(
            path(&with_shims(None, &[], &[], &daemon)).as_deref(),
            Some("/s:/usr/bin")
        );
        // `[terminal.env]` and the client's variables set PATH after the daemon's.
        let o = with_shims(None, &[("PATH", "/conf/bin")], &[], &daemon);
        assert_eq!(path(&o).as_deref(), Some("/s:/conf/bin"));
        let o = with_shims(
            None,
            &[("PATH", "/conf/bin")],
            &[("PATH", "/client/bin")],
            &daemon,
        );
        assert_eq!(path(&o).as_deref(), Some("/s:/client/bin"));
        assert_eq!(last(&o.env, ENV_CLIP_SHIMS), Some("/s"));
        assert_eq!(
            path(&with_shims(None, &[], &[], &[])).as_deref(),
            Some("/s")
        );
        // A display, wherever it comes from, keeps the real tools; an empty one is none.
        for (conf, client, daemon) in [
            (&[("DISPLAY", ":0")][..], &[][..], &[][..]),
            (&[], &[("WAYLAND_DISPLAY", "wayland-0")], &[]),
            (&[], &[], &[("DISPLAY", ":1")]),
        ] {
            let o = with_shims(None, conf, client, daemon);
            assert_eq!(
                last(&o.env, ENV_CLIP_SHIMS),
                None,
                "{conf:?} {client:?} {daemon:?}"
            );
            assert_eq!(last(&o.env, "PATH"), None);
        }
        let o = with_shims(None, &[("DISPLAY", "")], &[], &[("DISPLAY", ":1")]);
        assert_eq!(
            last(&o.env, ENV_CLIP_SHIMS),
            Some("/s"),
            "DISPLAY emptied in the config"
        );
    }

    /// With a display and nothing but the shims on PATH, the step leaves PATH as it was: an
    /// empty one would find no command at all.
    #[test]
    fn the_step_never_leaves_path_empty() {
        let line = exec_line(
            &["/bin/sh", "-c", "printf %s \"$PATH\""]
                .map(shell_quote)
                .join(" "),
            true,
        );
        for (path, display, expected) in [
            ("/s", ":0", "/s"),
            ("/s:/s", "", "/s"),
            ("/s:/a", ":0", "/a"),
            ("/s", "", "/s"),
        ] {
            let out = crate::pty::output_locked(
                std::process::Command::new("/bin/sh")
                    .args(["-c", &line])
                    .env_clear()
                    .env("PATH", path)
                    .env("DISPLAY", display)
                    .env("THURM_CLIP_SHIMS", "/s"),
            )
            .unwrap();
            assert_eq!(
                String::from_utf8_lossy(&out.stdout),
                expected,
                "{path} {display:?}"
            );
        }
    }

    #[test]
    fn an_explicit_command_puts_the_tools_first_after_the_profile() {
        let o = with_shims(Some(vec!["xclip".into(), "-o".into()]), &[], &[], &[]);
        assert!(o.args[2].ends_with("' sh xclip -o"), "{:?}", o.args);
        assert_eq!(exec_line("x", false), "exec x");
        assert!(!CLIP_SHIMS_SH.contains('\''), "single-quoted as a whole");
        // Run by each shell there is, with another xclip first on PATH, the shims twice in it,
        // and with and without a display the profile would have set.
        let dir = std::env::temp_dir().join(format!("thurm-exec-line-{}", std::process::id()));
        let (shims, real) = (dir.join("shi*ms"), dir.join("real"));
        for d in [&shims, &real] {
            std::fs::create_dir_all(d).unwrap();
            let tool = d.join("xclip");
            std::fs::write(&tool, "#!/bin/sh\n").unwrap();
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let path = format!(
            ":{r}:{s}:{s}:/usr/bin:/bin",
            r = real.display(),
            s = shims.display()
        );
        let line = exec_line(
            &["/bin/sh", "-c", "command -v xclip; echo \"$PATH\""]
                .map(shell_quote)
                .join(" "),
            true,
        );
        let mut ran = 0;
        for shell in ["sh", "bash", "zsh", "dash", "fish", "tcsh", "csh"]
            .iter()
            .filter_map(|n| {
                std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
                    .chain([PathBuf::from("/bin")])
                    .map(|d| d.join(n))
                    .find(|p| p.is_file())
            })
        {
            for display in [
                None,
                Some(("DISPLAY", ":9")),
                Some(("WAYLAND_DISPLAY", "w-0")),
            ] {
                let mut cmd = std::process::Command::new(&shell);
                cmd.args(["-c", &line])
                    .env_clear()
                    .env("PATH", &path)
                    .env("THURM_CLIP_SHIMS", &shims)
                    .env("HOME", &dir)
                    .env("ZDOTDIR", &dir)
                    // As under a login shell that set up a NixOS or nix-darwin environment:
                    // their system files otherwise set PATH anew for every shell.
                    .env("__NIX_DARWIN_SET_ENVIRONMENT_DONE", "1")
                    .env("__NIXOS_SET_ENVIRONMENT_DONE", "1");
                if let Some((k, v)) = display {
                    cmd.env(k, v);
                }
                let out = crate::pty::output_locked(&mut cmd).unwrap();
                let out = String::from_utf8_lossy(&out.stdout).into_owned();
                let mut lines = out.lines();
                let (found, new_path) = (lines.next().unwrap_or(""), lines.next().unwrap_or(""));
                let s = shims.display().to_string();
                let entries = new_path.split(':').filter(|e| *e == s).count();
                // fish spells it `.` when it reads PATH: the same directory.
                assert_eq!(
                    new_path
                        .split(':')
                        .filter(|e| e.is_empty() || *e == ".")
                        .count(),
                    1,
                    "{shell:?}: the empty entry kept: {new_path}"
                );
                if display.is_none() {
                    assert_eq!(
                        found,
                        shims.join("xclip").display().to_string(),
                        "{shell:?}"
                    );
                    assert_eq!(entries, 1, "{shell:?}: once on PATH: {new_path}");
                } else {
                    assert_eq!(
                        found,
                        real.join("xclip").display().to_string(),
                        "{shell:?} {display:?}"
                    );
                    assert_eq!(entries, 0, "{shell:?} {display:?}: off PATH: {new_path}");
                }
            }
            ran += 1;
        }
        assert!(ran > 0, "no shell to run the line with");
        let _ = std::fs::remove_dir_all(dir);
    }

    fn find_bin(name: &str) -> Option<PathBuf> {
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
            .chain([PathBuf::from("/bin"), PathBuf::from("/usr/bin")])
            .map(|d| d.join(name))
            .find(|p| p.is_file())
    }

    #[test]
    fn fish_and_posix_quoting_prevent_injection() {
        assert!(!CLIP_SHIMS_SH.contains('\''));
        assert!(!CLIP_SHIMS_SH.contains('\\'));
        assert!(is_fish("/usr/bin/fish"));
        assert!(is_fish("fish"));
        assert!(!is_fish("/bin/zsh"));
        assert!(!is_fish("/bin/bash"));

        // `%` must be quoted in fish so `%self` does not expand to fish's PID.
        assert_eq!(fish_quote("%self"), "'%self'");
        assert_eq!(fish_quote("a\\b'c"), "'a\\\\b\\'c'");
        assert_eq!(fish_quote("foo\\"), "'foo\\\\'");
        assert_eq!(fish_quote(""), "''");
        assert_eq!(fish_quote("a\0b"), "'a\0b'");
        assert!(try_fish_quote("a\0b").is_err());
        assert!(try_shell_quote("a\0b").is_err());
        assert!(try_quote_for_shell("/usr/bin/fish", "a\0b").is_err());
        assert!(try_quote_for_shell("/bin/sh", "a\0b").is_err());
        for ok in [
            "line1\nline2",
            "👨\u{200D}👩\u{200D}👧",
            "می\u{200C}خواهم",
        ] {
            assert!(try_fish_quote(ok).is_ok(), "{ok:?}");
            assert!(try_shell_quote(ok).is_ok(), "{ok:?}");
            assert!(try_quote_for_shell("/usr/bin/fish", ok).is_ok(), "{ok:?}");
            assert!(try_quote_for_shell("/bin/sh", ok).is_ok(), "{ok:?}");
        }
        for bad in [
            "a\0b",
            "a\nb",
            "a\rb",
            "a\u{202E}b",
            "a\u{2028}b",
            "a\u{2029}b",
            "a\u{200B}b",
        ] {
            assert!(try_fish_quote_strict(bad).is_err(), "{bad:?}");
            assert!(try_shell_quote_strict(bad).is_err(), "{bad:?}");
            assert!(
                try_quote_for_shell_strict("/usr/bin/fish", bad).is_err(),
                "{bad:?}"
            );
            assert!(try_quote_for_shell_strict("/bin/sh", bad).is_err(), "{bad:?}");
        }
        assert_eq!(quote_for_shell("/usr/bin/fish", "%self"), "'%self'");
        assert_eq!(quote_for_shell("/bin/sh", "%self"), "%self");

        let dir = std::env::temp_dir().join(format!("thurm-shell-inj-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let marker = dir.join("pwned");
        let out_file = dir.join("out");

        let payloads = [
            format!("foo\\' ; touch {} ; echo '", marker.display()),
            "foo\\".to_owned(),
            "a\\\\b".to_owned(),
            "%self".to_owned(),
            format!("$(touch {})", marker.display()),
            String::new(),
            "it's $HOME `uname`".to_owned(),
        ];

        let mut shells = vec![PathBuf::from("/bin/sh")];
        if let Some(fish) = find_bin("fish") {
            shells.push(fish);
        }

        for shell in &shells {
            let shell_str = shell.to_str().unwrap();
            for shims in [false, true] {
                for payload in &payloads {
                    let cmd = vec![
                        "/bin/sh".to_owned(),
                        "-c".to_owned(),
                        "printf '%s' \"$1\" > \"$2\"".to_owned(),
                        "sh".to_owned(),
                        payload.clone(),
                        out_file.display().to_string(),
                    ];
                    let line = explicit_command_line(shell_str, &cmd, shims);
                    let status = crate::pty::status_locked(
                        std::process::Command::new(shell)
                            .args(["-c", &line])
                            .env("THURM_CLIP_SHIMS", "/nonexistent")
                            .env("HOME", &dir),
                    )
                    .unwrap();
                    assert!(status.success(), "{shell_str} shims={shims} failed: {line}");
                    assert!(
                        !marker.exists(),
                        "{shell_str} executed injection for {payload:?}"
                    );
                    assert_eq!(std::fs::read_to_string(&out_file).unwrap(), *payload);
                }
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn thurm_bash_syntax_urlencode_and_xtrace() {
        let bash_script =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../shell-integration/bash/thurm.bash");
        let mut bashes = vec![PathBuf::from("/bin/bash")];
        if let Some(b) = find_bin("bash")
            && b != Path::new("/bin/bash")
        {
            bashes.push(b);
        }

        let dir = std::env::temp_dir().join(format!("thurm-bash-sec-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let weird_dir = dir.join("café #?% 'dir'");
        std::fs::create_dir_all(&weird_dir).unwrap();
        let home = dir.join("home");
        std::fs::create_dir_all(&home).unwrap();

        let ticket = "0123456789abcdef0123456789abcdef";

        for bash in &bashes {
            let syn = crate::pty::status_locked(
                std::process::Command::new(bash).arg("-n").arg(&bash_script),
            )
            .unwrap();
            assert!(syn.success(), "{bash:?} -n failed");

            // 1. OSC 7 percent-encoding via `_thurm_urlencode` and `_thurm_prompt_end`.
            let probe_script = r#"
                source "$1"
                _thurm_encoded=""
                _thurm_urlencode "$2"
                printf 'RAW=%s\n' "$_thurm_encoded"
                cd "$3"
                HOSTNAME="testhost"
                _thurm_prompt_end
            "#;
            let out = crate::pty::output_locked(
                std::process::Command::new(bash)
                    .args([
                        "-c",
                        probe_script,
                        "bash",
                        bash_script.to_str().unwrap(),
                        "/tmp/a b%c#d?e'f\"g\\h\x07\x1b/café",
                        weird_dir.to_str().unwrap(),
                    ])
                    .env_clear()
                    .env("PATH", "/bin:/usr/bin")
                    .env("HOME", &home)
                    .env("LC_ALL", "en_US.UTF-8"),
            )
            .unwrap();
            assert!(out.status.success(), "{bash:?}: {:?}", out);
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(
                stdout.contains("RAW=/tmp/a%20b%25c%23d%3Fe%27f%22g%5Ch%07%1B/caf%C3%A9\n"),
                "{bash:?} stdout: {stdout:?}"
            );
            let expected_osc7_tail = "/caf%C3%A9%20%23%3F%25%20%27dir%27\x07";
            assert!(
                stdout.contains(expected_osc7_tail),
                "{bash:?} missing encoded OSC 7 in {stdout:?}"
            );

            // 2. xtrace suppression (`bash -x` and `SHELLOPTS=xtrace`) + unconditional unset.
            for mode in ["flag_x", "shellopts_x"] {
                let mut cmd = std::process::Command::new(bash);
                if mode == "flag_x" {
                    cmd.arg("-x");
                } else {
                    cmd.env("SHELLOPTS", "xtrace");
                }
                let out = crate::pty::output_locked(
                    cmd.args([
                        "-c",
                        r#"source "$1"; was_x=0; [[ $- == *x* ]] && was_x=1; { builtin set +x; } 2>/dev/null; printf 'X=%s|T=%s|E=%s|ENV=%s:%s:%s\n' "$was_x" "${_thurm_resume_ticket-}" "${_thurm_resume_exec-}" "${THURM_RESUME_TICKET+set}" "${THURM_RESUME_EXEC+set}" "${THURM_RESUME_INIT+set}""#,
                        "bash",
                        bash_script.to_str().unwrap(),
                    ])
                    .env("HOME", &home)
                    .env("THURM_RESUME_TICKET", ticket)
                    .env("THURM_RESUME_EXEC", "/bin/true")
                    .env("THURM_RESUME_INIT", "/tmp/unused"),
                )
                .unwrap();
                assert!(out.status.success());
                let stdout = String::from_utf8_lossy(&out.stdout);
                let stderr = String::from_utf8_lossy(&out.stderr);
                assert!(
                    stdout
                        .trim()
                        .ends_with(&format!("X=1|T={ticket}|E=/bin/true|ENV=::")),
                    "{bash:?} {mode} stdout: {stdout:?}"
                );
                assert!(
                    !stderr.contains(ticket),
                    "{bash:?} {mode} leaked ticket in xtrace:\n{stderr}"
                );
            }

            // 3. Partial or empty env vars are still unconditionally unset.
            for (rt, re, ri) in [(ticket, "", ""), ("", "/bin/true", "/tmp/x"), ("", "", "")] {
                let out = crate::pty::output_locked(
                    std::process::Command::new(bash)
                        .args([
                            "-c",
                            r#"source "$1"; printf 'T=%s|E=%s|ENV=%s:%s:%s\n' "${_thurm_resume_ticket-}" "${_thurm_resume_exec-}" "${THURM_RESUME_TICKET+set}" "${THURM_RESUME_EXEC+set}" "${THURM_RESUME_INIT+set}""#,
                            "bash",
                            bash_script.to_str().unwrap(),
                        ])
                        .env("HOME", &home)
                        .env("THURM_RESUME_TICKET", rt)
                        .env("THURM_RESUME_EXEC", re)
                        .env("THURM_RESUME_INIT", ri),
                )
                .unwrap();
                assert!(out.status.success());
                let stdout = String::from_utf8_lossy(&out.stdout);
                assert!(
                    stdout.trim().ends_with("T=|E=|ENV=::"),
                    "{bash:?} stdout: {stdout:?}"
                );
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn thurm_fish_captures_unsets_and_resumes_without_trace_leak() {
        let Some(fish) = find_bin("fish") else {
            return;
        };
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("thurm-fish-sec-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let state_dir = dir.join("state");
        let integ = install_integration(&state_dir).unwrap();
        let fish_script = integ.join("fish/vendor_conf.d/thurm.fish");
        let tickets_dir = state_dir.join(".resume-tickets");
        let home = dir.join("home");
        std::fs::create_dir_all(home.join(".config/fish")).unwrap();
        let config_env = dir.join("config-env");
        let config_full_env = dir.join("config-full-env");
        let resumed_out = dir.join("resumed-out");
        let helper_dir = dir.join("helper dir with spaces");
        std::fs::create_dir_all(&helper_dir).unwrap();
        let helper = helper_dir.join("resume helper");
        std::fs::write(
            &helper,
            format!(
                "#!/bin/sh\nprintf '%s' \"$*\" > '{}'\n",
                resumed_out.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o755)).unwrap();

        std::fs::write(
            home.join(".config/fish/config.fish"),
            format!(
                "set -g IFS :\n\
                 command env > '{}'\n\
                 printf 'T=%s|E=%s|I=%s\\n' \"$THURM_RESUME_TICKET\" \"$THURM_RESUME_EXEC\" \"$THURM_RESUME_INIT\" > '{}'\n",
                config_full_env.display(),
                config_env.display()
            ),
        )
        .unwrap();

        let ticket = "fedcba9876543210fedcba9876543210";
        let sock = dir.join("s.sock");
        let mut cfg = Config::default();
        cfg.terminal.shell = Some(vec![fish.to_string_lossy().into(), "-i".into()]);
        let launch_fish = || {
            spawn_options_with(
                PaneLaunch {
                    id: 1,
                    command: None,
                    cwd: None,
                    extra_env: Vec::new(),
                    size: PaneSize::default(),
                    config: &cfg,
                    socket: &sock,
                    integration_dir: Some(&integ),
                    token: "abc",
                    resume_token: None,
                    resume_hook: Some((&helper, ticket)),
                },
                None,
                |_| None,
            )
        };
        let only_ticket_file = || {
            let entries: Vec<PathBuf> = std::fs::read_dir(&tickets_dir)
                .unwrap()
                .map(|e| e.unwrap().path())
                .collect();
            assert_eq!(entries.len(), 1, "{entries:?}");
            entries.into_iter().next().unwrap()
        };

        // 1. Normal XDG_DATA_DIRS load + fish_trace=all + `set -g IFS :` + helper with spaces:
        // config.fish sees no ticket/exec/init, helper runs with `--exec-resume <ticket>`,
        // trace never prints the ticket, and the 0600 ticket file is unlinked afterwards.
        let opts1 = launch_fish();
        let ticket_file1 = only_ticket_file();
        let out = crate::pty::output_locked(
            std::process::Command::new(&fish)
                .args(&opts1.args)
                .stdin(std::process::Stdio::null())
                .env_clear()
                .envs(opts1.env.iter().cloned())
                .env("PATH", "/bin:/usr/bin")
                .env("HOME", &home)
                .env("XDG_CONFIG_HOME", home.join(".config"))
                .env("XDG_DATA_HOME", dir.join("xdg-data"))
                .env("fish_trace", "all")
                .env("__NIX_DARWIN_SET_ENVIRONMENT_DONE", "1")
                .env("__NIXOS_SET_ENVIRONMENT_DONE", "1"),
        )
        .unwrap();
        assert!(out.status.success(), "{out:?}");
        assert_eq!(
            std::fs::read_to_string(&config_env).unwrap().trim(),
            "T=|E=|I="
        );
        let dumped1 = std::fs::read_to_string(&config_full_env).unwrap();
        assert!(!dumped1.contains(ticket), "env leaked ticket:\n{dumped1}");
        assert!(
            !dumped1.contains(&helper.display().to_string()),
            "env leaked helper path:\n{dumped1}"
        );
        assert_eq!(
            std::fs::read_to_string(&resumed_out).unwrap(),
            format!("--exec-resume {ticket}")
        );
        assert!(
            !ticket_file1.exists(),
            "ticket file was not unlinked: {}",
            ticket_file1.display()
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            !stderr.contains(ticket) && !stdout.contains(ticket),
            "fish_trace leaked ticket!\nstdout: {stdout}\nstderr: {stderr}"
        );

        // 2. Clobbered XDG_DATA_DIRS="/nonexistent": vendor_conf.d/thurm.fish does not run before
        // config.fish, yet config.fish's full `env` still NEVER contains the ticket or helper path,
        // `-C` still loads thurm.fish, resumes the helper, and unlinks the ticket file.
        let _ = std::fs::remove_file(&resumed_out);
        let _ = std::fs::remove_file(&config_full_env);
        let opts2 = launch_fish();
        let ticket_file2 = only_ticket_file();
        let out2 = crate::pty::output_locked(
            std::process::Command::new(&fish)
                .args(&opts2.args)
                .stdin(std::process::Stdio::null())
                .env_clear()
                .envs(opts2.env.iter().cloned())
                .env("PATH", "/bin:/usr/bin")
                .env("HOME", &home)
                .env("XDG_CONFIG_HOME", home.join(".config"))
                .env("XDG_DATA_HOME", dir.join("xdg-data"))
                .env("XDG_DATA_DIRS", "/nonexistent")
                .env("__NIX_DARWIN_SET_ENVIRONMENT_DONE", "1")
                .env("__NIXOS_SET_ENVIRONMENT_DONE", "1"),
        )
        .unwrap();
        assert!(out2.status.success(), "{out2:?}");
        let dumped2 = std::fs::read_to_string(&config_full_env).unwrap();
        assert!(!dumped2.contains(ticket), "env leaked ticket:\n{dumped2}");
        assert!(
            !dumped2.contains(&helper.display().to_string()),
            "env leaked helper path:\n{dumped2}"
        );
        assert_eq!(
            std::fs::read_to_string(&config_env).unwrap().trim(),
            "T=|E=|I="
        );
        assert_eq!(
            std::fs::read_to_string(&resumed_out).unwrap(),
            format!("--exec-resume {ticket}")
        );
        assert!(
            !ticket_file2.exists(),
            "ticket file was not unlinked: {}",
            ticket_file2.display()
        );

        // 3. Non-resume pane: empty THURM_RESUME_* vars are all unset before config.fish.
        std::fs::write(
            home.join(".config/fish/config.fish"),
            format!(
                "for v in THURM_RESUME_TICKET THURM_RESUME_EXEC THURM_RESUME_INIT; \
                 if set -q $v; echo $v; end; end > '{}'\n",
                config_env.display()
            ),
        )
        .unwrap();
        let out3 = crate::pty::output_locked(
            std::process::Command::new(&fish)
                .args(["-i"])
                .stdin(std::process::Stdio::null())
                .env_clear()
                .env("PATH", "/bin:/usr/bin")
                .env("HOME", &home)
                .env("XDG_CONFIG_HOME", home.join(".config"))
                .env("XDG_DATA_HOME", dir.join("xdg-data"))
                .env("XDG_DATA_DIRS", format!("{}:/usr/share", integ.display()))
                .env("THURM_RESUME_TICKET", "")
                .env("THURM_RESUME_EXEC", "")
                .env("THURM_RESUME_INIT", "")
                .env("__NIX_DARWIN_SET_ENVIRONMENT_DONE", "1")
                .env("__NIXOS_SET_ENVIRONMENT_DONE", "1"),
        )
        .unwrap();
        assert!(out3.status.success(), "{out3:?}");
        assert_eq!(std::fs::read_to_string(&config_env).unwrap().trim(), "");

        // 4. Symlink `__thurm_resume_file` is never followed or unlinked by thurm.fish.
        let _ = std::fs::remove_file(&resumed_out);
        let real_ticket = dir.join("real-ticket");
        std::fs::write(
            &real_ticket,
            format!("{ticket}\0{}\0", helper.display()).as_bytes(),
        )
        .unwrap();
        let sym_ticket = dir.join("sym-ticket");
        std::os::unix::fs::symlink(&real_ticket, &sym_ticket).unwrap();
        let q_sym = try_fish_quote(sym_ticket.to_str().unwrap()).unwrap();
        let q_script = try_fish_quote(fish_script.to_str().unwrap()).unwrap();
        let sym_init = format!(
            "set -g __thurm_resume_file {q_sym}; set -g __thurm_resume_ready 1; \
             builtin source -- {q_script}"
        );
        let out4 = crate::pty::output_locked(
            std::process::Command::new(&fish)
                .args(["-i", "-C", &sym_init])
                .stdin(std::process::Stdio::null())
                .env_clear()
                .env("PATH", "/bin:/usr/bin")
                .env("HOME", &home)
                .env("XDG_CONFIG_HOME", home.join(".config"))
                .env("XDG_DATA_HOME", dir.join("xdg-data"))
                .env("XDG_DATA_DIRS", "/nonexistent")
                .env("__NIX_DARWIN_SET_ENVIRONMENT_DONE", "1")
                .env("__NIXOS_SET_ENVIRONMENT_DONE", "1"),
        )
        .unwrap();
        assert!(out4.status.success(), "{out4:?}");
        assert!(!resumed_out.exists(), "thurm.fish followed symlink ticket");
        assert!(real_ticket.exists());

        // 5. `install_integration` sweeps leftover `t-*` files in `.resume-tickets`.
        let leftover = tickets_dir.join("t-leftover");
        std::fs::write(&leftover, b"leftover").unwrap();
        install_integration(&state_dir).unwrap();
        assert!(!leftover.exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_user_shell_and_name_lookups_never_corrupt() {
        let expected_shell = user_shell();
        let expected_name = lookup_passwd_field(|pw| pw.pw_name);
        let handles: Vec<_> = (0..16)
            .map(|_| {
                let expected_shell = expected_shell.clone();
                let expected_name = expected_name.clone();
                std::thread::spawn(move || {
                    for _ in 0..50 {
                        let sh = user_shell();
                        assert_eq!(sh, expected_shell);
                        assert!(!sh.contains('\0'));
                        let name = lookup_passwd_field(|pw| pw.pw_name);
                        assert_eq!(name, expected_name);
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    fn direct_spawn_options_preserves_native_path_filters_relative_and_rejects_missing_cwd() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        let dir = std::env::temp_dir().join(format!("thurm-shell-direct-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let non_utf8_dir = PathBuf::from(OsStr::from_bytes(b"/opt/tools-\xff/bin"));
        let host_dirs = vec![non_utf8_dir.clone(), PathBuf::from("/usr/bin")];
        let shim_dir = PathBuf::from("/opt/thurm-shims");

        // 1. Mixed UTF-8 + non-UTF-8 host dirs preserved verbatim with shims prepended when no DISPLAY.
        let cfg = Config::default();
        let opts = direct_spawn_options_with(
            PaneLaunch {
                id: 1,
                command: None,
                cwd: Some(dir.display().to_string()),
                extra_env: Vec::new(),
                size: PaneSize::default(),
                config: &cfg,
                socket: Path::new("/tmp/s.sock"),
                integration_dir: None,
                token: "tok",
                resume_token: None,
                resume_hook: None,
            },
            "/usr/bin/true".into(),
            Vec::new(),
            Some(shim_dir.clone()),
            &host_dirs,
            |_| None,
        )
        .unwrap();
        assert!(opts.strict_cwd);
        assert!(opts.strict_direct_exec);
        assert!(!opts.env.iter().any(|(k, _)| k == "PATH"));
        assert_eq!(
            opts.native_path.as_deref().unwrap().as_bytes(),
            b"/opt/thurm-shims:/opt/tools-\xff/bin:/usr/bin"
        );

        // 2. DISPLAY set suppresses clipboard shims while preserving native PATH.
        let opts_disp = direct_spawn_options_with(
            PaneLaunch {
                id: 1,
                command: None,
                cwd: Some(dir.display().to_string()),
                extra_env: Vec::new(),
                size: PaneSize::default(),
                config: &cfg,
                socket: Path::new("/tmp/s.sock"),
                integration_dir: None,
                token: "tok",
                resume_token: None,
                resume_hook: None,
            },
            "/usr/bin/true".into(),
            Vec::new(),
            Some(shim_dir.clone()),
            &host_dirs,
            |k| (k == "DISPLAY").then(|| ":0".into()),
        )
        .unwrap();
        assert_eq!(
            opts_disp.native_path.as_deref().unwrap().as_bytes(),
            b"/opt/tools-\xff/bin:/usr/bin"
        );

        // 3. `[terminal.env]` PATH override strips relative and empty components; all-relative falls back to host_dirs.
        let mut cfg_rel = Config::default();
        cfg_rel
            .terminal
            .env
            .insert("PATH".into(), ".:./bin::relative:/opt/custom/bin".into());
        let opts_rel = direct_spawn_options_with(
            PaneLaunch {
                id: 1,
                command: None,
                cwd: Some(dir.display().to_string()),
                extra_env: Vec::new(),
                size: PaneSize::default(),
                config: &cfg_rel,
                socket: Path::new("/tmp/s.sock"),
                integration_dir: None,
                token: "tok",
                resume_token: None,
                resume_hook: None,
            },
            "/usr/bin/true".into(),
            Vec::new(),
            None,
            &host_dirs,
            |_| None,
        )
        .unwrap();
        assert_eq!(
            opts_rel.native_path.as_deref().unwrap().as_bytes(),
            b"/opt/custom/bin"
        );

        let mut cfg_only_rel = Config::default();
        cfg_only_rel
            .terminal
            .env
            .insert("PATH".into(), ".:relative:".into());
        let opts_fb = direct_spawn_options_with(
            PaneLaunch {
                id: 1,
                command: None,
                cwd: Some(dir.display().to_string()),
                extra_env: Vec::new(),
                size: PaneSize::default(),
                config: &cfg_only_rel,
                socket: Path::new("/tmp/s.sock"),
                integration_dir: None,
                token: "tok",
                resume_token: None,
                resume_hook: None,
            },
            "/usr/bin/true".into(),
            Vec::new(),
            None,
            &host_dirs,
            |_| None,
        )
        .unwrap();
        assert_eq!(
            opts_fb.native_path.as_deref().unwrap().as_bytes(),
            b"/opt/tools-\xff/bin:/usr/bin"
        );

        // 4. Explicit missing cwd returns an error instead of falling back to HOME.
        let missing = dir.join("missing");
        let err = direct_spawn_options_with(
            PaneLaunch {
                id: 1,
                command: None,
                cwd: Some(missing.display().to_string()),
                extra_env: Vec::new(),
                size: PaneSize::default(),
                config: &cfg,
                socket: Path::new("/tmp/s.sock"),
                integration_dir: None,
                token: "tok",
                resume_token: None,
                resume_hook: None,
            },
            "/usr/bin/true".into(),
            Vec::new(),
            None,
            &host_dirs,
            |_| None,
        )
        .err()
        .expect("missing explicit cwd must fail");
        assert!(err.contains("working directory is not available"), "{err}");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
