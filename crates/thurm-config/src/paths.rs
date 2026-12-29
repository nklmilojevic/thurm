use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Command;

/// `~/.config/thurm` (honoring `XDG_CONFIG_HOME` and `THURM_CONFIG_DIR`).
pub fn config_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("THURM_CONFIG_DIR") {
        return PathBuf::from(dir);
    }
    if let Some(dir) = std::env::var_os("XDG_CONFIG_HOME") {
        return PathBuf::from(dir).join("thurm");
    }
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("/"))
        .join(".config")
        .join("thurm")
}

pub fn config_path() -> PathBuf {
    config_dir().join("config.toml")
}

/// Per-user state directory for snapshots
/// (`~/Library/Application Support/Thurm` on macOS and in the iOS app's container,
/// `~/.local/state/thurm` elsewhere).
pub fn state_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("THURM_STATE_DIR") {
        return PathBuf::from(dir);
    }
    #[cfg(target_vendor = "apple")]
    {
        dirs::data_dir()
            .unwrap_or_else(std::env::temp_dir)
            .join("Thurm")
    }
    #[cfg(not(target_vendor = "apple"))]
    {
        dirs::state_dir()
            .or_else(dirs::data_local_dir)
            .unwrap_or_else(std::env::temp_dir)
            .join("thurm")
    }
}

/// The directory plugins are found in: `plugins/` in the config directory.
pub fn plugins_dir() -> PathBuf {
    config_dir().join("plugins")
}

/// The directory custom themes are saved in: `themes/` in the config directory.
pub fn themes_dir() -> PathBuf {
    config_dir().join("themes")
}

/// `<state>-keys`, next to the state directory `state` and never inside it: a trailing
/// separator (`/srv/thurm/state/`) would otherwise make it `<state>/-keys`, which copies of the
/// state directory carry along with the evidence the key signs.
fn keys_beside(state: &Path) -> PathBuf {
    let mut name = state.components().collect::<PathBuf>().into_os_string();
    name.push("-keys");
    PathBuf::from(name)
}

/// Where the daemon keeps the key that digests and seals saved program resume records: outside
/// the state directory, so `session.json` and a copy of it never carry what opens them.
/// `THURM_KEY_DIR` overrides it; with `THURM_STATE_DIR` set it is that directory's `-keys`
/// sibling, else `~/Library/Application Support/Thurm Keys` on macOS and
/// `~/.local/share/thurm/keys` elsewhere (the data directory, not the state or config one).
/// A default that falls inside the state directory (`XDG_DATA_HOME` and `XDG_STATE_HOME` the
/// same directory) gives way to the `-keys` sibling; an override inside it is an error.
pub fn resume_key_dir() -> Result<PathBuf, String> {
    let state = state_dir();
    let over = std::env::var_os("THURM_KEY_DIR").map(PathBuf::from);
    let default = if std::env::var_os("THURM_STATE_DIR").is_some() {
        keys_beside(&state)
    } else {
        default_key_dir()
    };
    key_dir_outside(&state, over, default)
}

#[cfg(target_vendor = "apple")]
fn default_key_dir() -> PathBuf {
    dirs::data_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("Thurm Keys")
}

#[cfg(not(target_vendor = "apple"))]
fn default_key_dir() -> PathBuf {
    dirs::data_dir()
        .or_else(dirs::data_local_dir)
        .unwrap_or_else(std::env::temp_dir)
        .join("thurm")
        .join("keys")
}

/// `over` (or else `default`, or else `state`'s `-keys` sibling) unless it resolves to `state`
/// or a directory in it, symlinks followed as far as the paths exist. What it returns is the
/// resolved path, the one that was checked.
fn key_dir_outside(
    state: &Path,
    over: Option<PathBuf>,
    default: PathBuf,
) -> Result<PathBuf, String> {
    // A path that does not resolve (a dangling symlink on it) counts as inside.
    let outside = {
        let state = resolve_existing(state);
        move |dir: &Path| {
            resolve_existing(dir).filter(|d| state.as_ref().is_some_and(|s| !d.starts_with(s)))
        }
    };
    if let Some(dir) = over {
        return outside(&dir).ok_or_else(|| {
            format!(
                "THURM_KEY_DIR {} is inside the state directory {} or does not resolve",
                dir.display(),
                state.display()
            )
        });
    }
    if let Some(dir) = outside(&default) {
        return Ok(dir);
    }
    outside(&keys_beside(state)).ok_or_else(|| {
        format!(
            "no key directory outside the state directory {}",
            state.display()
        )
    })
}

/// `path` made absolute and resolved component by component the way the system does: each
/// symlink is followed before a `..` after it applies, and the part that does not exist yet is
/// appended as named. `None` when a dangling symlink is on it (where it leads is not known).
fn resolve_existing(path: &Path) -> Option<PathBuf> {
    use std::path::Component;
    let mut abs = std::env::current_dir().unwrap_or_default();
    abs.push(path);
    let mut out = PathBuf::new();
    for c in abs.components() {
        match c {
            Component::CurDir => continue,
            Component::ParentDir => {
                out.pop();
            }
            c => out.push(c),
        }
        match std::fs::canonicalize(&out) {
            Ok(real) => out = real,
            // Missing, not a dangling symlink: the rest is made as named.
            Err(_) if std::fs::symlink_metadata(&out).is_err() => {}
            Err(_) => return None,
        }
    }
    Some(out)
}

/// Where the app keeps its end of each remote tunnel (`<name>.sock`) and the tunnel's state
/// (`<name>.state`, read by `thurm --remote`): `~/Library/Caches/Thurm/remote` on macOS,
/// `$XDG_CACHE_HOME/thurm/remote` elsewhere. `THURM_REMOTE_DIR` overrides it.
pub fn remote_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("THURM_REMOTE_DIR") {
        return PathBuf::from(dir);
    }
    #[cfg(target_vendor = "apple")]
    let base = dirs::cache_dir().map(|d| d.join("Thurm"));
    #[cfg(not(target_vendor = "apple"))]
    let base = dirs::cache_dir().map(|d| d.join("thurm"));
    base.unwrap_or_else(std::env::temp_dir).join("remote")
}

/// The local end of `name`'s tunnel.
pub fn remote_socket_path(name: &str) -> PathBuf {
    remote_dir().join(format!("{name}.sock"))
}

/// Left by adding `name` (`thurm remote add`, Add Host…): the app opens a first workspace on
/// the host when it connects with no panes, and removes the file once it has connected.
pub fn remote_added_path(name: &str) -> PathBuf {
    remote_dir().join(format!("{name}.added"))
}

/// Marks `name` as just added (see [`remote_added_path`]).
pub fn mark_remote_added(name: &str) -> std::io::Result<()> {
    let path = remote_added_path(name);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(path, b"")
}

/// Whether `name` was just added, keeping the mark.
pub fn remote_added(name: &str) -> bool {
    remote_added_path(name).exists()
}

/// Whether `name` was just added, forgetting it: true once.
pub fn take_remote_added(name: &str) -> bool {
    std::fs::remove_file(remote_added_path(name)).is_ok()
}

/// This user's daemon identifier (`daemon-id` in [`state_dir`]): made up once, then the same
/// for every daemon and `thurm` of the user on this machine, across restarts and upgrades.
pub fn daemon_id() -> std::io::Result<String> {
    daemon_id_in(&state_dir())
}

fn daemon_id_in(dir: &Path) -> std::io::Result<String> {
    use std::io::{Read, Write};
    let path = dir.join("daemon-id");
    let read = |p: &Path| -> std::io::Result<Option<String>> {
        let id = std::fs::read_to_string(p)?.trim().to_owned();
        Ok((!id.is_empty()).then_some(id))
    };
    if let Ok(Some(id)) = read(&path) {
        return Ok(id);
    }
    std::fs::create_dir_all(dir)?;
    let mut bytes = [0u8; 16];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    let id: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    // Written beside it and linked into place: of two first runs at once, one id wins and
    // both return it.
    let tmp = dir.join(format!("daemon-id.{id}"));
    {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(id.as_bytes())?;
        f.write_all(b"\n")?;
    }
    let linked = std::fs::hard_link(&tmp, &path);
    let _ = std::fs::remove_file(&tmp);
    match linked {
        Ok(()) => Ok(id),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => read(&path)?
            .ok_or_else(|| std::io::Error::other(format!("{} is empty", path.display()))),
        Err(e) => Err(e),
    }
}

/// The tunnel state the app writes for `name` (JSON, see `thurm-remote`).
pub fn remote_state_path(name: &str) -> PathBuf {
    remote_dir().join(format!("{name}.state"))
}

pub fn expand_home(path: &str) -> PathBuf {
    if let Some(rest) = path.strip_prefix("~/")
        && let Some(home) = dirs::home_dir()
    {
        return home.join(rest);
    }
    PathBuf::from(path)
}

const EXTRA_USER_BIN_DIRS: &[&str] = &[
    "/opt/homebrew/bin",
    "/usr/local/bin",
    "~/.nix-profile/bin",
    "/run/current-system/sw/bin",
    "/nix/var/nix/profiles/default/bin",
    "~/.local/bin",
    "~/.npm-global/bin",
    "~/.bun/bin",
    "~/.cargo/bin",
];

fn is_valid_path_entry(entry: &str) -> bool {
    !entry.is_empty()
        && entry.starts_with('/')
        && !entry.contains('\0')
        && !entry
            .chars()
            .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
}

fn is_valid_path_buf(path: &Path) -> bool {
    path.is_absolute() && path.to_str().is_some_and(is_valid_path_entry)
}

fn is_executable_file(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path)
            .is_ok_and(|m| m.is_file() && (m.permissions().mode() & 0o111 != 0))
    }
    #[cfg(not(unix))]
    {
        path.is_file()
    }
}

/// Parses the stdout of a login-shell `PATH` probe delimited by `__THURM_PATH_START__` and
/// `__THURM_PATH_END__`, extracting the last complete marker pair and rejecting malformed entries.
#[cfg(any(
    test,
    all(
        unix,
        not(any(
            target_os = "ios",
            target_os = "watchos",
            target_os = "tvos",
            target_os = "visionos"
        ))
    )
))]
fn parse_login_shell_path_output(raw: &str) -> Vec<PathBuf> {
    const START_MARKER: &str = "__THURM_PATH_START__";
    const END_MARKER: &str = "__THURM_PATH_END__";

    let Some(end_idx) = raw.rfind(END_MARKER) else {
        return Vec::new();
    };
    let Some(start_idx) = raw[..end_idx].rfind(START_MARKER) else {
        return Vec::new();
    };
    let payload = raw[start_idx + START_MARKER.len()..end_idx].trim_matches(['\r', '\n']);
    if payload.is_empty() {
        return Vec::new();
    }
    payload
        .split(':')
        .filter(|entry| is_valid_path_entry(entry))
        .map(PathBuf::from)
        .collect()
}

fn is_minimal_system_dir(dir: &Path) -> bool {
    let Some(raw) = dir.to_str() else {
        return false;
    };
    let s = raw.trim_end_matches('/');
    matches!(s, "/usr/bin" | "/bin" | "/usr/sbin" | "/sbin")
        || s.starts_with("/Library/")
        || s.starts_with("/System/")
        || s == "/var/run/com.apple.security.cryptexd"
        || s.starts_with("/var/run/com.apple.security.cryptexd/")
}

fn is_minimal_gui_path(inherited: &[PathBuf]) -> bool {
    inherited.is_empty() || inherited.iter().all(|d| is_minimal_system_dir(d))
}

fn extra_path_dirs() -> Vec<PathBuf> {
    EXTRA_USER_BIN_DIRS
        .iter()
        .map(|p| expand_home(p))
        .filter(|p| is_valid_path_buf(p))
        .collect()
}

fn push_unique(out: &mut Vec<PathBuf>, seen: &mut HashSet<PathBuf>, dirs: Vec<PathBuf>) {
    for dir in dirs {
        if is_valid_path_buf(&dir) && seen.insert(dir.clone()) {
            out.push(dir);
        }
    }
}

fn build_effective_path_dirs(
    inherited: Vec<PathBuf>,
    login_shell: Vec<PathBuf>,
    extra: Vec<PathBuf>,
) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    if is_minimal_gui_path(&inherited) {
        let (login_user, login_sys): (Vec<PathBuf>, Vec<PathBuf>) =
            login_shell.into_iter().partition(|d| !is_minimal_system_dir(d));
        push_unique(&mut out, &mut seen, login_user);
        push_unique(&mut out, &mut seen, extra);
        push_unique(&mut out, &mut seen, login_sys);
        push_unique(&mut out, &mut seen, inherited);
    } else {
        push_unique(&mut out, &mut seen, inherited);
        push_unique(&mut out, &mut seen, login_shell);
        push_unique(&mut out, &mut seen, extra);
    }
    out
}

#[cfg(all(
    unix,
    not(any(
        target_os = "ios",
        target_os = "watchos",
        target_os = "tvos",
        target_os = "visionos"
    ))
))]
mod desktop_login_shell {
    use super::*;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::process::CommandExt;
    use std::process::Stdio;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Condvar, Mutex, OnceLock};
    use std::time::{Duration, Instant};

    const LOGIN_SHELL_TIMEOUT: Duration = Duration::from_secs(2);
    const MAX_LOGIN_SHELL_STDOUT_BYTES: usize = 64 * 1024;
    const POSIX_PATH_PROBE: &str = "printf '__THURM_PATH_START__%s__THURM_PATH_END__\\n' \"$PATH\"";
    const FISH_PATH_PROBE: &str =
        "begin; printf '__THURM_PATH_START__'; string join ':' $PATH; printf '__THURM_PATH_END__\\n'; end";

    static LOGIN_SHELL_PATH: OnceLock<Vec<PathBuf>> = OnceLock::new();

    pub(super) fn cached_login_shell_path_dirs() -> Vec<PathBuf> {
        LOGIN_SHELL_PATH
            .get_or_init(|| {
                let shell_env = std::env::var_os("SHELL");
                let Some(shell) = resolve_login_shell_from(shell_env.as_deref()) else {
                    return Vec::new();
                };
                probe_login_shell_path_with(&shell, LOGIN_SHELL_TIMEOUT)
            })
            .clone()
    }

    pub(super) fn default_login_shell() -> &'static Path {
        if cfg!(target_os = "macos") {
            Path::new("/bin/zsh")
        } else {
            Path::new("/bin/sh")
        }
    }

    pub(super) fn validate_login_shell(raw: &OsStr) -> Option<PathBuf> {
        let bytes = raw.as_bytes();
        if bytes.is_empty()
            || bytes.contains(&0)
            || bytes.iter().any(|&b| b < 0x20 || b == 0x7f)
        {
            return None;
        }
        let path = Path::new(raw);
        if !path.is_absolute() || !is_executable_file(path) {
            return None;
        }
        Some(path.to_path_buf())
    }

    pub(super) fn resolve_login_shell_from(shell_env: Option<&OsStr>) -> Option<PathBuf> {
        match shell_env {
            Some(raw) if !raw.is_empty() => validate_login_shell(raw),
            _ => validate_login_shell(default_login_shell().as_os_str()),
        }
    }

    pub(super) fn is_fish_shell(shell: &Path) -> bool {
        if shell.file_name().is_some_and(|name| name == "fish") {
            return true;
        }
        std::fs::canonicalize(shell)
            .ok()
            .is_some_and(|canon| canon.file_name().is_some_and(|name| name == "fish"))
    }

    pub(super) fn login_shell_probe_script(shell: &Path) -> &'static str {
        if is_fish_shell(shell) {
            FISH_PATH_PROBE
        } else {
            POSIX_PATH_PROBE
        }
    }

    fn kill_and_reap_process_group(child: &mut std::process::Child, pid: u32) {
        if pid > 0 && pid <= i32::MAX as u32 {
            let pgid = -(pid as libc::pid_t);
            unsafe { libc::kill(pgid, libc::SIGKILL) };
        }
        let _ = child.kill();
        let _ = child.wait();
    }

    pub(super) fn probe_login_shell_path_with(shell: &Path, timeout: Duration) -> Vec<PathBuf> {
        let Some(shell_ok) = validate_login_shell(shell.as_os_str()) else {
            return Vec::new();
        };
        let script = login_shell_probe_script(&shell_ok);
        let mut cmd = Command::new(&shell_ok);
        cmd.args(["-l", "-c", script])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .process_group(0);

        // Hold the shared process-spawn gate ONLY around `spawn()`, never while waiting for the
        // login shell to finish.
        let spawned = {
            let _spawning = crate::SPAWN_LOCK.lock();
            cmd.spawn()
        };
        let Ok(mut child) = spawned else {
            return Vec::new();
        };
        let pid = child.id();
        let Some(stdout) = child.stdout.take() else {
            kill_and_reap_process_group(&mut child, pid);
            return Vec::new();
        };

        let pair = Arc::new((Mutex::new(None::<Vec<u8>>), Condvar::new()));
        let hit_cap = Arc::new(AtomicBool::new(false));
        let pair_reader = Arc::clone(&pair);
        let cap_reader = Arc::clone(&hit_cap);
        let Ok(reader) = std::thread::Builder::new()
            .name("thurm-login-path".into())
            .spawn(move || {
                use std::io::Read;
                let mut buf = Vec::new();
                let limit = (MAX_LOGIN_SHELL_STDOUT_BYTES as u64).saturating_add(1);
                let _ = stdout.take(limit).read_to_end(&mut buf);
                if buf.len() > MAX_LOGIN_SHELL_STDOUT_BYTES {
                    buf.truncate(MAX_LOGIN_SHELL_STDOUT_BYTES);
                    cap_reader.store(true, Ordering::Release);
                }
                let mut g = pair_reader.0.lock().unwrap_or_else(|e| e.into_inner());
                *g = Some(buf);
                pair_reader.1.notify_all();
            })
        else {
            kill_and_reap_process_group(&mut child, pid);
            return Vec::new();
        };

        let deadline = Instant::now() + timeout;
        let status = loop {
            match child.try_wait() {
                Ok(Some(st)) => break Some(st),
                Ok(None) => {
                    if hit_cap.load(Ordering::Acquire) || Instant::now() >= deadline {
                        kill_and_reap_process_group(&mut child, pid);
                        break None;
                    }
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    std::thread::sleep(remaining.min(Duration::from_millis(10)));
                }
                Err(_) => {
                    kill_and_reap_process_group(&mut child, pid);
                    break None;
                }
            }
        };

        let Some(st) = status else {
            // Drain briefly in case reader already saw EOF, without blocking on escaped children.
            let drain_deadline = Instant::now() + Duration::from_millis(200);
            let mut g = pair.0.lock().unwrap_or_else(|e| e.into_inner());
            while g.is_none() {
                let now = Instant::now();
                if now >= drain_deadline {
                    break;
                }
                let (next_g, _) = pair
                    .1
                    .wait_timeout(g, drain_deadline.saturating_duration_since(now))
                    .unwrap_or_else(|e| e.into_inner());
                g = next_g;
            }
            if g.is_some() {
                drop(g);
                let _ = reader.join();
            }
            return Vec::new();
        };

        // Wait up to remaining deadline (at least a brief grace) for pipe reader to see EOF.
        let pipe_deadline = deadline.max(Instant::now() + Duration::from_millis(200));
        let buf = {
            let mut g = pair.0.lock().unwrap_or_else(|e| e.into_inner());
            while g.is_none() {
                let now = Instant::now();
                if now >= pipe_deadline {
                    break;
                }
                let (next_g, _) = pair
                    .1
                    .wait_timeout(g, pipe_deadline.saturating_duration_since(now))
                    .unwrap_or_else(|e| e.into_inner());
                g = next_g;
            }
            g.take()
        };
        let Some(buf) = buf else {
            // An escaped background descendant kept stdout open after shell exit.
            return Vec::new();
        };
        let _ = reader.join();
        if !st.success() || hit_cap.load(Ordering::Acquire) {
            return Vec::new();
        }
        let text = String::from_utf8_lossy(&buf);
        parse_login_shell_path_output(&text)
    }
}

fn login_shell_path_dirs() -> Vec<PathBuf> {
    #[cfg(all(
        unix,
        not(any(
            target_os = "ios",
            target_os = "watchos",
            target_os = "tvos",
            target_os = "visionos"
        ))
    ))]
    {
        desktop_login_shell::cached_login_shell_path_dirs()
    }
    #[cfg(not(all(
        unix,
        not(any(
            target_os = "ios",
            target_os = "watchos",
            target_os = "tvos",
            target_os = "visionos"
        ))
    )))]
    {
        Vec::new()
    }
}

fn inherited_path_dirs(path_var: Option<&OsStr>) -> Vec<PathBuf> {
    path_var
        .map(|p| {
            std::env::split_paths(p)
                .filter(|d| is_valid_path_buf(d))
                .collect()
        })
        .unwrap_or_default()
}

/// Host tools under launchd need common installation directories, without
/// evaluating login shell startup files on behalf of remote clients.
pub fn host_tool_dirs() -> Vec<PathBuf> {
    host_tool_dirs_from(
        &std::env::var_os("PATH").unwrap_or_default(),
        extra_path_dirs,
    )
}

fn host_tool_dirs_from(path: &OsStr, extras: impl FnOnce() -> Vec<PathBuf>) -> Vec<PathBuf> {
    let mut dirs: Vec<_> = std::env::split_paths(path)
        .filter(|p| p.is_absolute())
        .collect();
    if is_minimal_gui_path(&dirs) {
        dirs.extend(
            extras()
                .into_iter()
                .filter(|p| std::env::join_paths([p]).is_ok()),
        );
    }
    dirs
}

fn resolved_path_dirs() -> Vec<PathBuf> {
    let inherited_raw = std::env::var_os("PATH");
    let inherited = inherited_path_dirs(inherited_raw.as_deref());
    build_effective_path_dirs(inherited, login_shell_path_dirs(), extra_path_dirs())
}

/// Effective `PATH` string combining the process `PATH`, cached login-shell `PATH`, and common
/// Nix/Homebrew/local bin directories. Under minimal GUI `PATH` (e.g. macOS launchd), user and
/// package-manager directories are placed ahead of minimal system directories.
pub fn resolved_path_env() -> Option<OsString> {
    let dirs = resolved_path_dirs();
    if dirs.is_empty() {
        return None;
    }
    std::env::join_paths(dirs).ok()
}

/// Locate an executable on the effective user `PATH` (including login-shell, Nix, Homebrew, and
/// user-local install locations that GUI apps launched by `launchd` miss).
pub fn which(exe: &str) -> Option<PathBuf> {
    if exe.is_empty() || exe.contains('\0') {
        return None;
    }
    if exe.contains('/') {
        let p = expand_home(exe);
        return is_executable_file(&p).then_some(p);
    }
    resolved_path_dirs()
        .into_iter()
        .map(|d| d.join(exe))
        .find(|p| is_executable_file(p))
}

/// Resolves the `git` binary via [`which`], falling back to `"git"`.
pub fn resolved_git() -> PathBuf {
    which("git").unwrap_or_else(|| PathBuf::from("git"))
}

/// Sets `PATH` on `cmd` to [`resolved_path_env`] when available so spawned tools and their
/// sub-processes/helpers find user, Nix, and Homebrew binaries under GUI apps.
pub fn configure_command_path(cmd: &mut Command) {
    if let Some(path) = resolved_path_env() {
        cmd.env("PATH", path);
    }
}

/// Builds a [`Command`] for `program` resolved via [`which`] (falling back to `program`) and
/// configured with [`configure_command_path`].
pub fn command_with_user_path(program: &str) -> Command {
    let resolved = which(program).unwrap_or_else(|| PathBuf::from(program));
    let mut cmd = Command::new(resolved);
    configure_command_path(&mut cmd);
    cmd
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_key_directory_is_never_inside_the_state_directory() {
        let base = std::env::temp_dir().join(format!("thurm-keydir-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("share/thurm")).unwrap();
        let base = std::fs::canonicalize(base).unwrap();
        let state = base.join("share/thurm");
        // XDG_STATE_HOME and XDG_DATA_HOME the same directory: the default gives way.
        assert_eq!(
            key_dir_outside(&state, None, state.join("keys")).unwrap(),
            base.join("share/thurm-keys")
        );
        // A state directory not made yet, under a symlinked parent: the path that was checked.
        std::os::unix::fs::symlink(base.join("share"), base.join("alias")).unwrap();
        let new_state = base.join("alias/new/state");
        assert_eq!(
            key_dir_outside(&new_state, None, base.join("share/new/state/k")).unwrap(),
            base.join("share/new/state-keys")
        );
        // A symlink into a directory of the state one, then `..`: the system follows the
        // symlink first, and so does the check.
        std::fs::create_dir_all(base.join("share/thurm/subdir")).unwrap();
        std::fs::create_dir_all(base.join("config")).unwrap();
        std::os::unix::fs::symlink(base.join("share/thurm/subdir"), base.join("config/link"))
            .unwrap();
        std::os::unix::fs::symlink("../share/thurm/subdir", base.join("config/rel")).unwrap();
        // A dangling symlink: where it leads is not known.
        std::os::unix::fs::symlink(base.join("nowhere"), base.join("config/dangling")).unwrap();
        // An override inside it, through an alias or `..`, is refused; one beside it is kept.
        for over in [
            "alias/thurm/keys",
            "share/thurm",
            "share/x/../thurm/keys",
            "config/link/../keys",
            "config/link/../../thurm/keys",
            "config/rel/../keys",
            "config/rel/../new/../keys",
            "config/dangling/../keys",
        ] {
            assert!(
                key_dir_outside(&state, Some(base.join(over)), base.join("d")).is_err(),
                "{over}"
            );
        }
        assert_eq!(
            key_dir_outside(&state, Some(base.join("share/thurm-k")), base.join("d")).unwrap(),
            base.join("share/thurm-k")
        );
        assert_eq!(
            key_dir_outside(
                &state,
                Some(base.join("config/link/../../k")),
                base.join("d")
            )
            .unwrap(),
            base.join("share/k")
        );
        assert_eq!(
            key_dir_outside(&state, None, base.join("d")).unwrap(),
            base.join("d")
        );
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn the_key_directory_is_beside_the_state_directory() {
        for state in [
            "/srv/thurm/state",
            "/srv/thurm/state/",
            "/srv/thurm/state//",
            "/srv/thurm/./state/",
        ] {
            assert_eq!(
                keys_beside(Path::new(state)),
                Path::new("/srv/thurm/state-keys"),
                "{state}"
            );
        }
    }

    #[test]
    fn the_daemon_id_is_made_once_and_kept() {
        let dir = std::env::temp_dir().join(format!("thurm-did-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let first = daemon_id_in(&dir).unwrap();
        assert_eq!(first.len(), 32);
        assert!(first.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_eq!(daemon_id_in(&dir).unwrap(), first);
        // Of several made at once, every caller gets the one that was kept.
        let ids: Vec<String> = (0..8)
            .map(|_| {
                let d = dir.join("race");
                std::thread::spawn(move || daemon_id_in(&d).unwrap())
            })
            .collect::<Vec<_>>()
            .into_iter()
            .map(|t| t.join().unwrap())
            .collect();
        assert!(ids.iter().all(|i| *i == ids[0]), "{ids:?}");
        assert_ne!(ids[0], first);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_login_shell_path_extracts_last_complete_pair_and_filters_invalid_entries() {
        // POSIX noisy stdout before & after markers, plus invalid entries.
        let raw = concat!(
            "motd line\n",
            "__THURM_PATH_START__/stale/dir__THURM_PATH_END__\n",
            "__THURM_PATH_START__incomplete",
            "more noise\n",
            "__THURM_PATH_START__/opt/homebrew/bin::relative/dir:/run/current-system/sw/bin:/bad\x00path:/bad\tctrl:/bad\u{2028}sep:/usr/bin__THURM_PATH_END__\n",
            "trailing banner\n",
        );
        assert_eq!(
            parse_login_shell_path_output(raw),
            vec![
                PathBuf::from("/opt/homebrew/bin"),
                PathBuf::from("/run/current-system/sw/bin"),
                PathBuf::from("/usr/bin"),
            ]
        );

        // Fish `string join ':' $PATH` appends a newline before `__THURM_PATH_END__`.
        let fish_raw = "__THURM_PATH_START__/Users/me/.nix-profile/bin:/opt/homebrew/bin:/usr/bin\n__THURM_PATH_END__\n";
        assert_eq!(
            parse_login_shell_path_output(fish_raw),
            vec![
                PathBuf::from("/Users/me/.nix-profile/bin"),
                PathBuf::from("/opt/homebrew/bin"),
                PathBuf::from("/usr/bin"),
            ]
        );

        // Missing, incomplete, reversed, or empty markers return empty.
        for bad in [
            "",
            "/usr/bin:/bin",
            "__THURM_PATH_START__/usr/bin",
            "/usr/bin__THURM_PATH_END__",
            "__THURM_PATH_END__/usr/bin__THURM_PATH_START__",
            "__THURM_PATH_START____THURM_PATH_END__",
            "__THURM_PATH_START__\n__THURM_PATH_END__",
        ] {
            assert!(parse_login_shell_path_output(bad).is_empty(), "for {bad:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn host_tools_keep_native_paths_and_skip_unrepresentable_fallbacks() {
        use std::os::unix::ffi::OsStrExt;
        let native = OsStr::from_bytes(b"/opt/tools-\xff/bin:/usr/bin");
        let paths = host_tool_dirs_from(native, || panic!("explicit path should win"));
        assert_eq!(std::env::join_paths(paths).unwrap(), native);

        let dirs = host_tool_dirs_from(OsStr::new(".:/bin"), || {
            vec![PathBuf::from("/home/a:b/bin"), PathBuf::from("/opt/bin")]
        });
        assert_eq!(std::env::join_paths(dirs).unwrap(), "/bin:/opt/bin");
    }

    #[test]
    fn host_tools_appends_fallbacks_for_minimal_launchd_path() {
        let minimal = OsStr::new("/usr/bin:/bin:/usr/sbin:/sbin");
        let dirs = host_tool_dirs_from(minimal, || {
            vec![
                PathBuf::from("/opt/homebrew/bin"),
                PathBuf::from("/Users/me/.nix-profile/bin"),
            ]
        });
        assert_eq!(
            dirs,
            vec![
                PathBuf::from("/usr/bin"),
                PathBuf::from("/bin"),
                PathBuf::from("/usr/sbin"),
                PathBuf::from("/sbin"),
                PathBuf::from("/opt/homebrew/bin"),
                PathBuf::from("/Users/me/.nix-profile/bin"),
            ]
        );
    }

    #[test]
    fn minimal_gui_path_ordering_vs_terminal_path_ordering() {
        let login = vec![
            PathBuf::from("/Users/me/.nix-profile/bin"),
            PathBuf::from("/opt/homebrew/bin"),
            PathBuf::from("/usr/bin"),
        ];
        let extra = vec![
            PathBuf::from("/opt/homebrew/bin"),
            PathBuf::from("/run/current-system/sw/bin"),
            PathBuf::from("/nix/var/nix/profiles/default/bin"),
        ];

        // 1. Minimal GUI launchd PATH -> login + extra (including Nix) placed AHEAD of /usr/bin.
        let launchd_inherited = vec![
            PathBuf::from("/usr/bin"),
            PathBuf::from("/bin"),
            PathBuf::from("/usr/sbin"),
            PathBuf::from("/sbin"),
            PathBuf::from("/Library/Apple/usr/bin"),
            PathBuf::from("/var/run/com.apple.security.cryptexd/codex.system/bootstrap/usr/bin"),
            PathBuf::from("/System/Cryptexes/App/usr/bin"),
        ];
        assert!(is_minimal_gui_path(&launchd_inherited));
        assert!(is_minimal_gui_path(&[]));

        let gui_eff = build_effective_path_dirs(launchd_inherited, login.clone(), extra.clone());
        assert_eq!(
            gui_eff,
            vec![
                PathBuf::from("/Users/me/.nix-profile/bin"),
                PathBuf::from("/opt/homebrew/bin"),
                PathBuf::from("/run/current-system/sw/bin"),
                PathBuf::from("/nix/var/nix/profiles/default/bin"),
                PathBuf::from("/usr/bin"),
                PathBuf::from("/bin"),
                PathBuf::from("/usr/sbin"),
                PathBuf::from("/sbin"),
                PathBuf::from("/Library/Apple/usr/bin"),
                PathBuf::from("/var/run/com.apple.security.cryptexd/codex.system/bootstrap/usr/bin"),
                PathBuf::from("/System/Cryptexes/App/usr/bin"),
            ]
        );

        // Even when login shell fails under minimal launchd PATH, Nix/Homebrew extra dirs beat /usr/bin.
        let fallback_eff = build_effective_path_dirs(
            vec![PathBuf::from("/usr/bin"), PathBuf::from("/bin")],
            Vec::new(),
            extra.clone(),
        );
        assert_eq!(
            fallback_eff,
            vec![
                PathBuf::from("/opt/homebrew/bin"),
                PathBuf::from("/run/current-system/sw/bin"),
                PathBuf::from("/nix/var/nix/profiles/default/bin"),
                PathBuf::from("/usr/bin"),
                PathBuf::from("/bin"),
            ]
        );

        // 2. Non-minimal inherited PATH (e.g. nix develop or test temp dir) keeps inherited FIRST.
        let dev_inherited = vec![
            PathBuf::from("/nix/store/custom-git/bin"),
            PathBuf::from("/usr/bin"),
            PathBuf::from("/bin"),
        ];
        assert!(!is_minimal_gui_path(&dev_inherited));
        let dev_eff = build_effective_path_dirs(dev_inherited, login, extra);
        assert_eq!(
            dev_eff,
            vec![
                PathBuf::from("/nix/store/custom-git/bin"),
                PathBuf::from("/usr/bin"),
                PathBuf::from("/bin"),
                PathBuf::from("/Users/me/.nix-profile/bin"),
                PathBuf::from("/opt/homebrew/bin"),
                PathBuf::from("/run/current-system/sw/bin"),
                PathBuf::from("/nix/var/nix/profiles/default/bin"),
            ]
        );
    }

    #[test]
    fn extra_path_dirs_include_nix_and_local_bins() {
        let extras = extra_path_dirs();
        assert!(extras.contains(&PathBuf::from("/opt/homebrew/bin")));
        assert!(extras.contains(&PathBuf::from("/usr/local/bin")));
        assert!(extras.contains(&PathBuf::from("/run/current-system/sw/bin")));
        assert!(extras.contains(&PathBuf::from("/nix/var/nix/profiles/default/bin")));
        if let Some(home) = dirs::home_dir() {
            assert!(extras.contains(&home.join(".nix-profile/bin")));
            assert!(extras.contains(&home.join(".local/bin")));
            assert!(extras.contains(&home.join(".npm-global/bin")));
            assert!(extras.contains(&home.join(".bun/bin")));
            assert!(extras.contains(&home.join(".cargo/bin")));
        }
    }

    #[cfg(all(
        unix,
        not(any(
            target_os = "ios",
            target_os = "watchos",
            target_os = "tvos",
            target_os = "visionos"
        ))
    ))]
    #[test]
    fn login_shell_validation_probe_timeout_and_which_permissions() {
        use std::os::unix::fs::PermissionsExt;
        use std::time::{Duration, Instant};

        let dir = std::env::temp_dir().join(format!("thurm-paths-probe-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // Reject relative, missing, NUL, control, and non-executable `$SHELL`.
        assert!(desktop_login_shell::resolve_login_shell_from(Some(OsStr::new("zsh"))).is_none());
        assert!(
            desktop_login_shell::resolve_login_shell_from(Some(OsStr::new("bin/sh"))).is_none()
        );
        assert!(
            desktop_login_shell::resolve_login_shell_from(Some(OsStr::new("/no/such/shell")))
                .is_none()
        );
        assert!(
            desktop_login_shell::resolve_login_shell_from(Some(OsStr::new("/bin/sh\n"))).is_none()
        );

        let nonexec = dir.join("nonexec-sh");
        std::fs::write(&nonexec, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&nonexec, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(desktop_login_shell::resolve_login_shell_from(Some(nonexec.as_os_str())).is_none());
        // `which` with slash must also require executable permission.
        assert!(which(nonexec.to_str().unwrap()).is_none());

        // Empty/unset `$SHELL` falls back to `/bin/zsh` (macOS) or `/bin/sh` (other Unix).
        let fallback = desktop_login_shell::resolve_login_shell_from(None).unwrap();
        assert_eq!(fallback, desktop_login_shell::default_login_shell());
        assert_eq!(
            desktop_login_shell::resolve_login_shell_from(Some(OsStr::new(""))).unwrap(),
            desktop_login_shell::default_login_shell()
        );

        // Mock POSIX shell emitting noisy stdout around markers.
        let mock_sh = dir.join("mock-sh");
        std::fs::write(
            &mock_sh,
            "#!/bin/sh\necho 'noisy login banner'\nprintf '__THURM_PATH_START__/custom/nix/bin:/usr/bin__THURM_PATH_END__\\n'\necho 'trailing noise'\n",
        )
        .unwrap();
        std::fs::set_permissions(&mock_sh, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(which(mock_sh.to_str().unwrap()).is_some());
        assert_eq!(
            desktop_login_shell::probe_login_shell_path_with(&mock_sh, Duration::from_secs(2)),
            vec![PathBuf::from("/custom/nix/bin"), PathBuf::from("/usr/bin")]
        );

        // Mock `fish` shell verifies `-l -c` uses fish `string join` script.
        let mock_fish = dir.join("fish");
        std::fs::write(
            &mock_fish,
            r#"#!/bin/sh
if [ "$1" = "-l" ] && [ "$2" = "-c" ] && printf '%s' "$3" | grep -q "string join ':'"; then
    printf '__THURM_PATH_START__/opt/homebrew/bin:/run/current-system/sw/bin\n__THURM_PATH_END__\n'
    exit 0
fi
exit 1
"#,
        )
        .unwrap();
        std::fs::set_permissions(&mock_fish, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            desktop_login_shell::probe_login_shell_path_with(&mock_fish, Duration::from_secs(2)),
            vec![
                PathBuf::from("/opt/homebrew/bin"),
                PathBuf::from("/run/current-system/sw/bin"),
            ]
        );

        // Stalled shell is killed with SIGKILL and reaped within timeout without wedging.
        let stalled_sh = dir.join("stalled-sh");
        std::fs::write(&stalled_sh, "#!/bin/sh\ntrap '' TERM\nsleep 30\n").unwrap();
        std::fs::set_permissions(&stalled_sh, std::fs::Permissions::from_mode(0o755)).unwrap();
        let start = Instant::now();
        let stalled_res =
            desktop_login_shell::probe_login_shell_path_with(&stalled_sh, Duration::from_millis(150));
        let elapsed = start.elapsed();
        assert!(stalled_res.is_empty());
        assert!(elapsed < Duration::from_secs(1), "stalled probe took {elapsed:?}");

        // `probe_login_shell_path_with` must acquire `SPAWN_LOCK` around `spawn()` and release it
        // immediately so it does not hold the lock while waiting for a slow login shell.
        let slow_sh = dir.join("slow-sh");
        let started_marker = dir.join("slow-started");
        std::fs::write(
            &slow_sh,
            format!(
                "#!/bin/sh\n: > '{}'\nsleep 0.25\nprintf '__THURM_PATH_START__/slow/bin__THURM_PATH_END__\\n'\n",
                started_marker.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&slow_sh, std::fs::Permissions::from_mode(0o755)).unwrap();
        let held = crate::SPAWN_LOCK.lock();
        let slow_sh_bg = slow_sh.clone();
        let probe_thread = std::thread::spawn(move || {
            desktop_login_shell::probe_login_shell_path_with(&slow_sh_bg, Duration::from_secs(2))
        });
        std::thread::sleep(Duration::from_millis(60));
        assert!(
            !started_marker.exists(),
            "login-shell probe must wait for SPAWN_LOCK before spawning"
        );
        drop(held);
        let wait_deadline = Instant::now() + Duration::from_secs(2);
        while !started_marker.exists() && Instant::now() < wait_deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(started_marker.exists(), "slow shell should have started");
        // While the slow login shell is still sleeping, `SPAWN_LOCK` must be free.
        let reacquired = crate::SPAWN_LOCK.lock();
        drop(reacquired);
        assert_eq!(
            probe_thread.join().unwrap(),
            vec![PathBuf::from("/slow/bin")]
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(all(
        unix,
        not(any(
            target_os = "ios",
            target_os = "watchos",
            target_os = "tvos",
            target_os = "visionos"
        ))
    ))]
    #[test]
    fn gui_minimal_path_and_terminal_path_resolution_in_subprocess() {
        use std::os::unix::fs::PermissionsExt;

        const MODE_ENV: &str = "THURM_PATHS_SUBPROCESS_MODE";
        const LOGIN_BIN_ENV: &str = "THURM_PATHS_LOGIN_BIN";
        const CUSTOM_BIN_ENV: &str = "THURM_PATHS_CUSTOM_BIN";

        if let Some(mode) = std::env::var_os(MODE_ENV) {
            let login_bin = PathBuf::from(std::env::var_os(LOGIN_BIN_ENV).unwrap());
            let custom_bin = PathBuf::from(std::env::var_os(CUSTOM_BIN_ENV).unwrap());
            let home_nix_bin = dirs::home_dir().unwrap().join(".nix-profile/bin");

            // Login-shell tool and ~/.nix-profile/bin tool are found via `which`.
            assert_eq!(which("thurm-login-only"), Some(login_bin.join("thurm-login-only")));
            assert_eq!(which("thurm-nix-only"), Some(home_nix_bin.join("thurm-nix-only")));

            let path_env = resolved_path_env().expect("resolved_path_env");
            let dirs: Vec<PathBuf> = std::env::split_paths(&path_env).collect();

            if mode == "gui" {
                // Under minimal launchd PATH (/usr/bin:/bin), login-shell & nix dirs precede /usr/bin.
                assert_eq!(which("git"), Some(login_bin.join("git")));
                assert_eq!(resolved_git(), login_bin.join("git"));
                let login_pos = dirs.iter().position(|d| d == &login_bin).unwrap();
                let nix_pos = dirs.iter().position(|d| d == &home_nix_bin).unwrap();
                let usr_pos = dirs.iter().position(|d| d == Path::new("/usr/bin")).unwrap();
                assert!(login_pos < usr_pos, "{dirs:?}");
                assert!(nix_pos < usr_pos, "{dirs:?}");

                let out = command_with_user_path("git")
                    .arg("--version")
                    .output()
                    .unwrap();
                assert!(out.status.success());
                assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "mock-login-git");
            } else {
                // Non-minimal terminal/dev PATH keeps inherited custom dir FIRST.
                assert_eq!(which("git"), Some(custom_bin.join("git")));
                assert_eq!(resolved_git(), custom_bin.join("git"));
                let custom_pos = dirs.iter().position(|d| d == &custom_bin).unwrap();
                let login_pos = dirs.iter().position(|d| d == &login_bin).unwrap();
                assert!(custom_pos < login_pos, "{dirs:?}");

                let out = command_with_user_path("git")
                    .arg("--version")
                    .output()
                    .unwrap();
                assert!(out.status.success());
                assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "mock-custom-git");
            }
            return;
        }

        let dir = std::env::temp_dir().join(format!("thurm-paths-subproc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let home = dir.join("home");
        let nix_bin = home.join(".nix-profile/bin");
        let login_bin = dir.join("login-bin");
        let custom_bin = dir.join("custom-bin");
        std::fs::create_dir_all(&nix_bin).unwrap();
        std::fs::create_dir_all(&login_bin).unwrap();
        std::fs::create_dir_all(&custom_bin).unwrap();

        let write_exe = |path: &Path, body: &str| {
            std::fs::write(path, body).unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        };

        write_exe(&nix_bin.join("thurm-nix-only"), "#!/bin/sh\nexit 0\n");
        write_exe(&login_bin.join("thurm-login-only"), "#!/bin/sh\nexit 0\n");
        write_exe(&login_bin.join("git"), "#!/bin/sh\necho mock-login-git\n");
        write_exe(&custom_bin.join("git"), "#!/bin/sh\necho mock-custom-git\n");

        let fake_shell = dir.join("fake-zsh");
        write_exe(
            &fake_shell,
            &format!(
                "#!/bin/sh\nprintf '__THURM_PATH_START__%s:/usr/bin__THURM_PATH_END__\\n' '{}'\n",
                login_bin.display()
            ),
        );

        let exe = std::env::current_exe().unwrap();
        let test_name = format!(
            "{}::gui_minimal_path_and_terminal_path_resolution_in_subprocess",
            module_path!().split_once("::").map_or("", |(_, rest)| rest)
        );

        for (mode, path_val) in [
            ("gui", "/usr/bin:/bin".to_owned()),
            ("terminal", format!("{}:/usr/bin:/bin", custom_bin.display())),
        ] {
            let out = Command::new(&exe)
                .args(["--exact", &test_name, "--nocapture"])
                .env(MODE_ENV, mode)
                .env(LOGIN_BIN_ENV, &login_bin)
                .env(CUSTOM_BIN_ENV, &custom_bin)
                .env("HOME", &home)
                .env("SHELL", &fake_shell)
                .env("PATH", &path_val)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "mode={mode} failed:\nstdout:\n{}\nstderr:\n{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}
