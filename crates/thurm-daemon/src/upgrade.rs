//! In-place upgrade: on SIGUSR2 the daemon replaces its own image with the new `thurmd` (named
//! in `<socket>.upgrade`, else the executable it was started from, which an app update has
//! replaced). Nothing a pane runs notices:
//!
//! * `exec` keeps the pid, so every shell stays our child (`waitpid` still works);
//! * the PTY masters and the listening socket are inherited (their `FD_CLOEXEC` is cleared
//!   first), so the programs keep their terminals and clients reconnect to the same socket;
//! * each terminal's complete state ([`Terminal::serialize_state`]) goes through a hand-off
//!   file, and the new image rebuilds the terminals from it before accepting clients. The file
//!   holds every pane's scrollback, so it is sealed (AES-256-GCM) under a key that never
//!   touches the disk: the new image reads it from an inherited pipe (`--handoff-key-fd`).
//!
//! Before exec'ing, the old image asks the new binary (`--handoff-check`) which hand-off
//! versions it reads; a binary that can't answer, or reads only plain hand-offs (version 1), is
//! never exec'd, and the daemon keeps running.

use std::os::fd::RawFd;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use base64::Engine;
use serde::{Deserialize, Serialize};
use thurm_proto::PaneId;

use crate::daemon::Daemon;
use crate::persist::PaneSizeSnap;
use crate::pty;

/// Bumped when [`Handoff`] changes incompatibly. A new daemon reads every version up to its own.
/// 2: the file is sealed. An image that reads only 1 (a downgrade) is not exec'd: it would need
/// the scrollback in a plain file. Plain files from older images are still read.
/// 3: carries optional isolated Iroh helper sockets (`Handoff::iroh`). Targets reporting version 2
/// still receive sealed pane + Tailscale handoffs without inheriting Iroh helper descriptors.
/// 4: preserves `direct_launcher` provenance so launcher panes never replay argv or guess
/// last-conversation resumes after upgrade/rollback. In-place handoffs carrying live
/// `direct_launcher` panes are refused for targets below version 4.
pub const HANDOFF_VERSION: u32 = 4;

/// The first version that is sealed, the oldest a target must read.
const SEALED_VERSION: u32 = 2;

/// The first version whose target knows how to adopt (and close) inherited Iroh helper FDs.
const IROH_HANDOFF_VERSION: u32 = 3;

/// The first version whose target preserves `direct_launcher` provenance (never guessing
/// last-conversation resumes on save after adopting a launcher pane).
const LAUNCHER_HANDOFF_VERSION: u32 = 4;

/// What a sealed hand-off file starts with, followed by the nonce and the ciphertext.
const SEALED_MAGIC: &[u8] = b"THURMSEAL1";
const KEY_LEN: usize = 32;
const NONCE_LEN: usize = 12;

/// How long the old image waits for a reader to stop, or for a parser that makes no progress.
const QUIESCE_STALL: std::time::Duration = std::time::Duration::from_secs(3);
/// The most it waits for its parsers to catch up (a debug build parses slowly).
const QUIESCE_LIMIT: std::time::Duration = std::time::Duration::from_secs(30);

#[derive(Serialize, Deserialize, Debug)]
pub struct Handoff {
    pub version: u32,
    pub listener_fd: RawFd,
    /// The single-instance lock (`<socket>.lock`), held across the exec.
    #[serde(default)]
    pub lock_fd: Option<RawFd>,
    /// The old image logged to the state dir's log file (it was daemonized), not stderr.
    pub log_to_file: bool,
    pub layout: Option<String>,
    /// Monotonic layout revision carried across in-place upgrades so stale CAS writes fail.
    #[serde(default)]
    pub layout_rev: u64,
    pub next_pane_id: PaneId,
    pub restored: bool,
    pub panes: Vec<PaneHandoff>,
    /// The Tailscale helper's pid and control socket, which stay open across the exec.
    #[serde(default)]
    pub tailnet: Option<(i32, RawFd)>,
    /// The isolated Iroh helper's pid and inherited control/stream sockets across the exec.
    #[serde(default)]
    pub iroh: Option<crate::iroh_helper::IrohHandoff>,
    /// Panes whose program was still waiting to resume: not handed over (see
    /// `Daemon::handoff`), only noted as skipped in the pane.
    #[serde(default)]
    pub resumes_skipped: Vec<PaneId>,
}

#[derive(Serialize, Deserialize, Debug)]
pub struct PaneHandoff {
    pub id: PaneId,
    /// Non-reused per-pane session identifier preserved across in-place daemon upgrades.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uid: Option<String>,
    pub fd: RawFd,
    pub pid: u32,
    pub size: PaneSizeSnap,
    pub title: String,
    pub cwd: Option<String>,
    pub command: Option<Vec<String>>,
    pub hold: bool,
    pub restored: bool,
    /// `Some(code)` once the process has exited (a held pane).
    pub exited: Option<Option<i32>>,
    pub osc_cwd: Option<String>,
    pub shell_integration_seen: bool,
    /// Base64 of the terminal's serialized state.
    pub state: String,
    /// Base64 of the unterminated end of the output the old image parsed, fed to the new
    /// terminal after `state` (empty from images that didn't write it).
    #[serde(default)]
    pub pending: String,
    /// The token the shell integration sends with `$PATH` (from images that wrote it).
    #[serde(default)]
    pub shell_token: Option<String>,
    /// The `$PATH` the shell reported (it only reports it again when it changes).
    #[serde(default)]
    pub shell_path: Option<String>,
    /// Ordered public reporting state for agent processes that remain alive.
    #[serde(default)]
    pub agent_report: Option<crate::agents::reporting::ReportHandoff>,
    /// A submitted prompt that has not started a turn.
    #[serde(default)]
    pub agent_prompt: Option<crate::agents::prompt_handoff::PendingPromptHandoff>,
    /// The hooked agent and its session id (from images that wrote it).
    #[serde(default)]
    pub agent_hook: Option<crate::agents::hook_handoff::HookHandoff>,
    /// Restore this size because exec closes the attached terminal connection.
    #[serde(default)]
    pub terminal_size_after_detach: Option<PaneSizeSnap>,
    /// What programs reported about themselves (OSC 7501).
    #[serde(default)]
    pub programs: Vec<thurm_proto::ProgramRecord>,
    /// The process group the program records were reported in (see `PaneState::programs_pgrp`).
    #[serde(default)]
    pub programs_pgrp: Option<u32>,
    /// A named task can have a different writer. Older images didn't
    /// record the root owner, so leave it unknown on adoption.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub program_root_pgrp: Option<u32>,
    /// Device number (`st_rdev`) of the PTY slave.
    #[serde(default)]
    pub slave_rdev: Option<u64>,
    /// Per-pane `OSC7577_TOKEN` (sealed inside the encrypted hand-off file).
    #[serde(default)]
    pub resume_token: Option<String>,
    /// Accepted Program Resume Protocol (OSC 7577) state for this pane.
    #[serde(default)]
    pub resume_state: Option<crate::program_resume::ResumeHandoff>,
    /// A client typed or pasted into the pane.
    #[serde(default)]
    pub typed: bool,
    /// The terminal was discarding an oversized OSC 7577 (see
    /// `StreamFilter::osc_7577_discard`): its start is not in `pending`, the rest still comes.
    #[serde(default)]
    pub osc_7577_discard: u8,
    /// Started by `Request::LaunchAgentPane` direct exec; never saved as `PaneSnapshot.command`
    /// and never sent in the legacy `command` field so older daemons cannot adopt or replay argv.
    #[serde(default)]
    pub direct_launcher: bool,
    /// Provider kind resolved at `Request::LaunchAgentPane` creation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direct_launcher_agent: Option<String>,
    /// True when started in `AgentLaunchMode::FullAccess`.
    #[serde(default)]
    pub direct_launcher_full_access: bool,
    /// Direct-launcher argv preserved only for newer adopters (ignored by older daemons).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launcher_command: Option<Vec<String>>,
}

impl PaneHandoff {
    pub fn state_bytes(&self) -> Vec<u8> {
        base64::engine::general_purpose::STANDARD
            .decode(&self.state)
            .unwrap_or_default()
    }

    pub fn pending_bytes(&self) -> Vec<u8> {
        base64::engine::general_purpose::STANDARD
            .decode(&self.pending)
            .unwrap_or_default()
    }

    pub fn encode_state(bytes: &[u8]) -> String {
        base64::engine::general_purpose::STANDARD.encode(bytes)
    }
}

/// `<socket>.upgrade`: the path of the `thurmd` to become, written by whoever sends SIGUSR2.
pub fn request_path(socket: &Path) -> PathBuf {
    let mut p = socket.as_os_str().to_owned();
    p.push(".upgrade");
    p.into()
}

fn handoff_path(state_dir: &Path) -> PathBuf {
    state_dir.join(format!("handoff-{}.json", std::process::id()))
}

/// Output of `thurmd --handoff-check`: the newest hand-off version this binary reads.
pub fn print_check() {
    println!(
        "handoff {HANDOFF_VERSION} protocol {}",
        thurm_proto::PROTOCOL_VERSION
    );
}

/// Strips a Linux procfs `" (deleted)"` suffix when the executable on disk has been
/// replaced while running, verifying that a regular file now exists at the replacement path.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn resolve_deleted_exe(path: PathBuf) -> Result<PathBuf, String> {
    use std::os::unix::ffi::OsStrExt;
    let bytes = path.as_os_str().as_bytes();
    let Some(stripped) = bytes.strip_suffix(b" (deleted)") else {
        return Ok(path);
    };
    if stripped.is_empty() {
        return Err("running executable was deleted and has no path".into());
    }
    let candidate = PathBuf::from(std::ffi::OsStr::from_bytes(stripped));
    match std::fs::metadata(&candidate) {
        Ok(m) if m.is_file() => Ok(candidate),
        Ok(_) => Err(format!(
            "deleted executable replacement {} is not a regular file",
            candidate.display()
        )),
        Err(e) => Err(format!(
            "running executable was deleted and {} is unavailable: {e}",
            candidate.display()
        )),
    }
}

/// The binary to become: the requested one, else our own path (updated in place by the app).
fn target(socket: &Path) -> Result<PathBuf, String> {
    let req = request_path(socket);
    let named = std::fs::read_to_string(&req)
        .ok()
        .map(|s| PathBuf::from(s.trim()))
        .filter(|p| !p.as_os_str().is_empty());
    let _ = std::fs::remove_file(&req);
    if let Some(path) = named {
        return Ok(path);
    }
    let exe = std::env::current_exe()
        .map_err(|e| format!("cannot locate running thurmd executable: {e}"))?;
    #[cfg(target_os = "linux")]
    {
        resolve_deleted_exe(exe)
    }
    #[cfg(not(target_os = "linux"))]
    {
        Ok(exe)
    }
}

/// Asks `exe` which hand-off versions it reads: the newest, or an error when it can't take a
/// sealed one.
fn check(exe: &Path) -> Result<u32, String> {
    // A binary that hangs must not hold up the daemon (the upgrade runs on its main thread).
    let mut child = crate::pty::spawn_locked(
        std::process::Command::new(exe)
            .arg("--handoff-check")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null()),
    )
    .map_err(|e| format!("cannot run {}: {e}", exe.display()))?;
    // Its output is read on a thread: a process it left behind could keep the pipe open.
    let (tx, rx) = std::sync::mpsc::channel();
    if let Some(mut stdout) = child.stdout.take() {
        std::thread::spawn(move || {
            use std::io::Read;
            let mut out = Vec::new();
            let _ = (&mut stdout).take(64 * 1024).read_to_end(&mut out);
            let _ = tx.send(out);
        });
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let status = loop {
        if let Some(status) = child.try_wait().map_err(|e| e.to_string())? {
            break status;
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("{} --handoff-check did not answer", exe.display()));
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    };
    let stdout = rx
        .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
        .map_err(|_| format!("{} --handoff-check did not answer", exe.display()))?;
    let out = std::process::Output {
        status,
        stdout,
        stderr: Vec::new(),
    };
    let text = String::from_utf8_lossy(&out.stdout);
    let theirs = text
        .split_whitespace()
        .skip_while(|w| *w != "handoff")
        .nth(1)
        .and_then(|v| v.parse::<u32>().ok());
    match theirs {
        _ if !out.status.success() => Err(format!("{} --handoff-check failed", exe.display())),
        Some(v) if v >= SEALED_VERSION => Ok(v),
        Some(v) => Err(format!(
            "{} reads hand-off version {v}, which would put the scrollback on disk unsealed; \
             restart the daemon to switch to it",
            exe.display()
        )),
        None => Err(format!(
            "{} does not support in-place upgrades",
            exe.display()
        )),
    }
}

/// Validates that a target daemon reporting `target_version` can safely adopt this daemon's
/// panes. Refuses rollback to targets below [`LAUNCHER_HANDOFF_VERSION`] while any live
/// `direct_launcher` pane exists so older daemons cannot drop launcher provenance and guess a
/// last-conversation resume on their next save.
pub(crate) fn validate_handoff_target(
    exe: &Path,
    target_version: u32,
    has_direct_launcher_panes: bool,
) -> Result<u32, String> {
    let negotiated = target_version.min(HANDOFF_VERSION);
    if has_direct_launcher_panes && negotiated < LAUNCHER_HANDOFF_VERSION {
        return Err(format!(
            "{} reads hand-off version {target_version}, which does not preserve direct-launcher \
             provenance (requires >= {LAUNCHER_HANDOFF_VERSION}); close launcher panes or restart \
             the daemon to switch to it",
            exe.display()
        ));
    }
    Ok(negotiated)
}

/// Validates that a target daemon reporting `target_version` can safely adopt the actual captured
/// `handoff` snapshot (catching any launcher pane registered right before `daemon.handoff()`).
pub(crate) fn validate_handoff_for_target(
    exe: &Path,
    target_version: u32,
    handoff: &Handoff,
) -> Result<u32, String> {
    let has_launcher = handoff.panes.iter().any(|pane| pane.direct_launcher);
    validate_handoff_target(exe, target_version, has_launcher)
}

/// Replaces this process with the new daemon. Returns only when that was not possible, with
/// everything restored as it was.
pub fn perform(
    daemon: &Arc<Daemon>,
    listener_fd: RawFd,
    lock_fd: Option<RawFd>,
    socket: &Path,
    state_dir: &Path,
    log_to_file: bool,
) {
    let exe = match target(socket) {
        Ok(exe) => exe,
        Err(e) => {
            log::warn!("upgrade refused: {e}");
            return;
        }
    };
    let target_version = match check(&exe) {
        Ok(v) => v,
        Err(e) => {
            log::warn!("upgrade refused: {e}");
            return;
        }
    };
    let version = match validate_handoff_target(
        &exe,
        target_version,
        daemon.has_direct_launcher_panes(),
    ) {
        Ok(v) => v,
        Err(e) => {
            log::warn!("upgrade refused: {e}");
            return;
        }
    };
    // Stop reading the PTYs and parse what was read: the terminals are then serialized with
    // nothing lost, and the output that follows stays in the kernel for the new image. Readers
    // resume and any listener reload deferred during handoff is replayed if we return (the
    // upgrade didn't happen).
    let _resume = begin_handoff_abort_guard(daemon);
    if !daemon.quiesce_readers(QUIESCE_STALL, QUIESCE_LIMIT) {
        // Going on would drop what they read; the next upgrade request can try again.
        log::warn!("upgrade aborted: pane readers did not stop in time");
        return;
    }
    // Re-check after quiescing in case a direct-launcher pane was created between `check(&exe)`
    // and quiesce; abort before saving/mutating handoff state if the target cannot preserve it.
    if let Err(e) =
        validate_handoff_target(&exe, target_version, daemon.has_direct_launcher_panes())
    {
        log::warn!("upgrade aborted: {e}");
        return;
    }
    // If the new image dies before adopting the panes, their shells are gone, but the session
    // (layout, cwd) comes back from this snapshot on the next start.
    if let Err(e) = daemon.save_session() {
        // The handoff carries the panes; the snapshot is only the fallback after a crash.
        log::warn!("upgrade: session snapshot not saved: {e}");
    }
    // From here nothing pending resumes in this image (the next one doesn't take it over).
    daemon.set_handing_over(true);
    daemon.wake_all_suspended_panes();
    // Pin owned CLOEXEC duplicates of the isolated Iroh helper sockets (and pause parent stream
    // reception so queued SCM_RIGHTS handoffs stay intact) BEFORE building the handoff snapshot.
    // Only carry Iroh helper sockets to targets advertising version >= IROH_HANDOFF_VERSION.
    let carry_iroh_helper = version >= IROH_HANDOFF_VERSION;
    let owned_iroh_handoff = daemon.iroh.begin_upgrade_handoff(carry_iroh_helper);
    let _restore_iroh = RestoreIrohOnAbort(daemon);
    let iroh_wire = owned_iroh_handoff.as_ref().map(|h| h.wire());
    let mut handoff = daemon.handoff(listener_fd, log_to_file, iroh_wire);
    // Final authoritative check against the captured handoff panes (a launcher pane could still
    // have been registered after `quiesce_readers()` and before `daemon.handoff()`).
    if let Err(e) = validate_handoff_for_target(&exe, target_version, &handoff) {
        log::warn!("upgrade aborted: {e}");
        return;
    }
    handoff.version = version;
    handoff.lock_fd = lock_fd;
    let path = handoff_path(state_dir);
    let key = match random::<KEY_LEN>() {
        Ok(k) => k,
        Err(e) => {
            log::warn!("upgrade aborted: {e}");
            return;
        }
    };
    let written = serde_json::to_vec(&handoff)
        .map_err(std::io::Error::other)
        .and_then(|json| seal(&key, &json))
        .and_then(|data| write_private(&path, &data));
    if let Err(e) = written {
        log::warn!("upgrade aborted: cannot write {}: {e}", path.display());
        return;
    }
    daemon.drain_and_reap_undo_quarantine_for_upgrade();
    let _restore_wg = stop_wireguard_with_abort_guard(daemon);
    // In in-process mode (tests), stop the local Iroh listener only after sealing succeeds.
    if !daemon.iroh.is_isolated() {
        daemon.iroh.suspend_for_upgrade();
    }
    // From here to the exec no process may start: it would inherit the fds made inheritable
    // below, the key's among them.
    let _spawning = pty::SPAWN_LOCK.lock();
    let key_fd = match key_pipe(&key) {
        Ok(fd) => fd,
        Err(e) => {
            log::warn!("upgrade aborted: key pipe: {e}");
            let _ = std::fs::remove_file(&path);
            return;
        }
    };
    let close_key = || unsafe {
        libc::close(key_fd);
    };
    let fds: Vec<RawFd> = std::iter::once(listener_fd)
        .chain(lock_fd)
        .chain(handoff.tailnet.map(|(_, fd)| fd))
        .chain(
            handoff
                .iroh
                .into_iter()
                .flat_map(|ih| [ih.ctl_fd, ih.stream_fd]),
        )
        .chain(handoff.panes.iter().map(|p| p.fd))
        .chain(std::iter::once(key_fd))
        .collect();
    for &fd in &fds {
        if let Err(e) = pty::set_cloexec(fd, false) {
            log::warn!("upgrade aborted: fd {fd}: {e}");
            restore_cloexec(&fds);
            close_key();
            let _ = std::fs::remove_file(&path);
            return;
        }
    }
    log::info!(
        "upgrading in place to {} ({} panes)",
        exe.display(),
        handoff.panes.len()
    );
    let mut args = vec![
        "--adopt".to_owned(),
        path.display().to_string(),
        "--socket".to_owned(),
        socket.display().to_string(),
    ];
    if !log_to_file {
        args.push("--foreground".to_owned());
    }
    args.push("--handoff-key-fd".to_owned());
    args.push(key_fd.to_string());
    let err = exec(&exe, &args);
    log::warn!("upgrade failed: exec {}: {err}", exe.display());
    restore_cloexec(&fds);
    drop(owned_iroh_handoff);
    close_key();
    let _ = std::fs::remove_file(&path);
}

struct ResumeOnAbort<'a>(&'a Daemon);

impl Drop for ResumeOnAbort<'_> {
    fn drop(&mut self) {
        self.0.set_handing_over(false);
        self.0.resume_readers();
        self.0.reapply_deferred_listener_configs();
    }
}

pub(crate) fn begin_handoff_abort_guard(daemon: &Daemon) -> impl Drop + '_ {
    ResumeOnAbort(daemon)
}

struct RestoreWireGuardOnAbort<'a>(&'a Daemon);

impl Drop for RestoreWireGuardOnAbort<'_> {
    fn drop(&mut self) {
        self.0.restore_wireguard_after_upgrade_abort();
    }
}

pub(crate) fn stop_wireguard_with_abort_guard(daemon: &Daemon) -> impl Drop + '_ {
    daemon.wireguard.stop();
    RestoreWireGuardOnAbort(daemon)
}

struct RestoreIrohOnAbort<'a>(&'a Daemon);

impl Drop for RestoreIrohOnAbort<'_> {
    fn drop(&mut self) {
        self.0.restore_iroh_after_upgrade_abort();
    }
}

#[cfg(test)]
pub(crate) fn stop_iroh_with_abort_guard(daemon: &Daemon) -> impl Drop + '_ {
    daemon.iroh.suspend_for_upgrade();
    RestoreIrohOnAbort(daemon)
}

/// `N` random bytes from the system.
fn random<const N: usize>() -> std::io::Result<[u8; N]> {
    use std::io::Read;
    let mut bytes = [0u8; N];
    std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut bytes))?;
    Ok(bytes)
}

/// `SEALED_MAGIC`, a random nonce, and `data` encrypted and authenticated under `key`.
fn seal(key: &[u8; KEY_LEN], data: &[u8]) -> std::io::Result<Vec<u8>> {
    use aes_gcm::aead::{Aead, KeyInit};
    let nonce = random::<NONCE_LEN>()?;
    let sealed = aes_gcm::Aes256Gcm::new(&(*key).into())
        .encrypt(&nonce.into(), data)
        .map_err(|_| std::io::Error::other("cannot seal the hand-off"))?;
    Ok([SEALED_MAGIC, &nonce, &sealed].concat())
}

/// The plain text of [`seal`]'s output, which must have been sealed under `key`.
fn open(key: &[u8; KEY_LEN], data: &[u8]) -> Result<Vec<u8>, String> {
    use aes_gcm::aead::{Aead, KeyInit};
    let rest = data
        .strip_prefix(SEALED_MAGIC)
        .ok_or("not a sealed hand-off")?;
    if rest.len() < NONCE_LEN {
        return Err("sealed hand-off is truncated".into());
    }
    let (nonce, sealed) = rest.split_at(NONCE_LEN);
    let nonce: [u8; NONCE_LEN] = nonce.try_into().map_err(|_| "bad nonce")?;
    aes_gcm::Aes256Gcm::new(&(*key).into())
        .decrypt(&nonce.into(), sealed)
        .map_err(|_| "sealed hand-off does not open with the key it came with".into())
}

/// The read end of a pipe holding `key`, for the new image: only a process that inherits the
/// fd can read the key. Called under [`pty::SPAWN_LOCK`], so no child inherits either end.
fn key_pipe(key: &[u8; KEY_LEN]) -> std::io::Result<RawFd> {
    let mut fds = [0 as RawFd; 2];
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let [read, write] = fds;
    let written = unsafe { libc::write(write, key.as_ptr().cast(), key.len()) };
    let err = std::io::Error::last_os_error();
    unsafe { libc::close(write) };
    if written != key.len() as isize {
        unsafe { libc::close(read) };
        return Err(if written < 0 {
            err
        } else {
            std::io::Error::other("short write")
        });
    }
    // Inheritable only for the exec (perform clears this with the other fds).
    if let Err(e) = pty::set_cloexec(read, true) {
        unsafe { libc::close(read) };
        return Err(e);
    }
    Ok(read)
}

/// Reads (and closes) the key a previous image left in the pipe `fd`.
fn read_key(fd: RawFd) -> Result<[u8; KEY_LEN], String> {
    use std::io::Read;
    use std::os::fd::FromRawFd;
    let mut key = [0u8; KEY_LEN];
    let mut pipe = unsafe { std::fs::File::from_raw_fd(fd) };
    pipe.read_exact(&mut key)
        .map_err(|e| format!("hand-off key: {e}"))?;
    Ok(key)
}

fn restore_cloexec(fds: &[RawFd]) {
    for &fd in fds {
        let _ = pty::set_cloexec(fd, true);
    }
}

fn exec(exe: &Path, args: &[String]) -> std::io::Error {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let Ok(prog) = CString::new(exe.as_os_str().as_bytes()) else {
        return std::io::Error::other("path contains NUL");
    };
    let mut argv: Vec<CString> = vec![prog.clone()];
    argv.extend(args.iter().filter_map(|a| CString::new(a.as_str()).ok()));
    let mut ptrs: Vec<*const libc::c_char> = argv.iter().map(|a| a.as_ptr()).collect();
    ptrs.push(std::ptr::null());
    unsafe { libc::execv(prog.as_ptr(), ptrs.as_ptr()) };
    std::io::Error::last_os_error()
}

fn write_private(path: &Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    f.write_all(data)
}

/// Reads (and deletes) the hand-off file given to `--adopt`, opening it with the key in
/// `key_fd` (`--handoff-key-fd`) when it is sealed.
/// A plain hand-off (from an image older than sealing) is not authenticated: nothing in it
/// may decide what runs unattended, so the program resume state goes (records and tokens).
/// Pending resumes are never handed over (see `Daemon::handoff`).
fn strip_resume(h: &mut Handoff) {
    for p in &mut h.panes {
        p.resume_token = None;
        p.resume_state = None;
    }
}

pub fn load(path: &Path, key_fd: Option<RawFd>) -> Result<Handoff, String> {
    let data = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()));
    let _ = std::fs::remove_file(path);
    let key = key_fd.map(read_key).transpose()?;
    let mut data = data?;
    let sealed = data.starts_with(SEALED_MAGIC);
    if sealed {
        let key = key.ok_or("the hand-off is sealed, but no key came with it")?;
        data = open(&key, &data)?;
    } else if key.is_some() {
        // The old image seals whenever it passes a key: a plain file now was put there by
        // someone else.
        return Err("the hand-off came with a key but is not sealed".into());
    }
    let mut h: Handoff =
        serde_json::from_slice(&data).map_err(|e| format!("{}: {e}", path.display()))?;
    if !sealed {
        strip_resume(&mut h);
    }
    if h.version > HANDOFF_VERSION {
        return Err(format!(
            "hand-off version {} is newer than {HANDOFF_VERSION}",
            h.version
        ));
    }
    Ok(h)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_hanging_binary_is_refused_in_time() {
        let dir = std::env::temp_dir().join(format!("thurm-upgrade-check-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("thurmd");
        std::fs::write(&exe, "#!/bin/sh\nsleep 30\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        let started = std::time::Instant::now();
        assert!(check(&exe).is_err());
        assert!(started.elapsed() < std::time::Duration::from_secs(10));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn an_older_binary_that_reads_only_plain_handoffs_is_refused() {
        let dir = std::env::temp_dir().join(format!("thurm-upgrade-old-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("thurmd");
        std::fs::write(&exe, "#!/bin/sh\necho 'handoff 1 protocol 17'\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        // It would need the scrollback in a plain file: the daemon keeps running instead.
        let err = check(&exe).unwrap_err();
        assert!(err.contains("restart"), "{err}");
        let _ = std::fs::remove_dir_all(dir);
    }

    fn sample() -> Handoff {
        Handoff {
            version: HANDOFF_VERSION,
            listener_fd: 3,
            lock_fd: None,
            log_to_file: true,
            layout: Some("{}".into()),
            layout_rev: 1,
            next_pane_id: 2,
            restored: false,
            panes: Vec::new(),
            tailnet: None,
            iroh: None,
            resumes_skipped: Vec::new(),
        }
    }

    fn temp(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("thurm-handoff-{name}-{}", std::process::id()))
    }

    #[test]
    fn a_sealed_handoff_opens_only_with_its_key() {
        let key = random::<KEY_LEN>().unwrap();
        let json = serde_json::to_vec(&sample()).unwrap();
        let sealed = seal(&key, &json).unwrap();
        assert!(sealed.starts_with(SEALED_MAGIC));
        // The scrollback inside is not readable on disk.
        assert!(!sealed.windows(6).any(|w| w == b"layout"));
        assert_eq!(open(&key, &sealed).unwrap(), json);
        let other = random::<KEY_LEN>().unwrap();
        assert!(open(&other, &sealed).is_err());
        let mut tampered = sealed.clone();
        *tampered.last_mut().unwrap() ^= 1;
        assert!(open(&key, &tampered).is_err());
        assert!(open(&key, &sealed[..SEALED_MAGIC.len() + 4]).is_err());
    }

    #[test]
    fn load_reads_the_key_from_the_pipe() {
        let key = random::<KEY_LEN>().unwrap();
        let path = temp("sealed");
        let json = serde_json::to_vec(&sample()).unwrap();
        write_private(&path, &seal(&key, &json).unwrap()).unwrap();
        let fd = key_pipe(&key).unwrap();
        let pipe = inode(fd).unwrap();
        let h = load(&path, Some(fd)).unwrap();
        assert_eq!(h.next_pane_id, 2);
        // The file is gone and the pipe closed: its fd is gone, or (tests running alongside
        // may take the number at once) now names something else.
        assert!(!path.exists());
        assert_ne!(inode(fd), Some(pipe));

        // The old image seals whenever it passes a key: a plain file was swapped in. Here,
        // not in a test of its own: another key pipe opened alongside could take the number
        // (and identity) of the one just closed.
        let path = temp("swapped");
        write_private(&path, &serde_json::to_vec(&sample()).unwrap()).unwrap();
        let fd = key_pipe(&key).unwrap();
        let err = load(&path, Some(fd)).unwrap_err();
        assert!(err.contains("not sealed"), "{err}");
        assert!(!path.exists());
    }

    /// What `fd` refers to (device and inode), when it is open.
    fn inode(fd: RawFd) -> Option<(u64, u64)> {
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(fd, &mut st) } != 0 {
            return None;
        }
        Some((st.st_dev as u64, st.st_ino as u64))
    }

    #[test]
    fn a_sealed_handoff_without_its_key_is_refused() {
        let key = random::<KEY_LEN>().unwrap();
        let path = temp("nokey");
        write_private(&path, &seal(&key, b"{}").unwrap()).unwrap();
        let err = load(&path, None).unwrap_err();
        assert!(err.contains("no key"), "{err}");
        assert!(!path.exists());
    }

    #[test]
    fn a_plain_handoff_from_an_older_image_still_loads() {
        let path = temp("plain");
        let mut old = sample();
        old.version = 1;
        // Nothing resume-related survives an unauthenticated file.
        // A pane with a resume token and its accepted records.
        let mut value = serde_json::to_value(&old).unwrap();
        value["panes"] = serde_json::json!([{
            "id": 1, "fd": 9, "pid": 42,
            "size": {"cols": 80, "rows": 24, "cell_width": 0, "cell_height": 0},
            "title": "zsh", "cwd": "/tmp", "command": null, "hold": false, "restored": true,
            "exited": null, "osc_cwd": null, "shell_integration_seen": true, "state": "",
            "resume_token": "cd".repeat(32),
        }]);
        write_private(&path, &serde_json::to_vec(&value).unwrap()).unwrap();
        let h = load(&path, None).unwrap();
        assert_eq!(h.version, 1);
        // The pane stays; its resume state does not.
        assert_eq!(h.panes.len(), 1);
        assert_eq!((h.panes[0].id, h.panes[0].title.as_str()), (1, "zsh"));
        assert!(h.panes[0].resume_token.is_none());
    }

    #[test]
    fn resolve_deleted_exe_handles_normal_valid_missing_and_dir_paths() {
        use std::os::unix::ffi::OsStrExt;
        let dir = std::env::temp_dir().join(format!("thurm-deleted-exe-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let file = dir.join("thurmd");
        std::fs::write(&file, b"binary").unwrap();
        assert_eq!(resolve_deleted_exe(file.clone()), Ok(file.clone()));

        let mut deleted_file_bytes = file.as_os_str().as_bytes().to_vec();
        deleted_file_bytes.extend_from_slice(b" (deleted)");
        let deleted_file = PathBuf::from(std::ffi::OsStr::from_bytes(&deleted_file_bytes));
        assert_eq!(resolve_deleted_exe(deleted_file), Ok(file));

        let missing = dir.join("missing");
        let mut deleted_missing_bytes = missing.as_os_str().as_bytes().to_vec();
        deleted_missing_bytes.extend_from_slice(b" (deleted)");
        let deleted_missing = PathBuf::from(std::ffi::OsStr::from_bytes(&deleted_missing_bytes));
        assert!(resolve_deleted_exe(deleted_missing).is_err());

        let subdir = dir.join("subdir");
        std::fs::create_dir_all(&subdir).unwrap();
        let mut deleted_dir_bytes = subdir.as_os_str().as_bytes().to_vec();
        deleted_dir_bytes.extend_from_slice(b" (deleted)");
        let deleted_dir = PathBuf::from(std::ffi::OsStr::from_bytes(&deleted_dir_bytes));
        assert!(resolve_deleted_exe(deleted_dir).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn abort_guard_resumes_readers_before_waiting_on_listener_config_lock() {
        let dir = std::env::temp_dir().join(format!(
            "thurm-upgrade-abort-order-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let daemon = Daemon::new(
            thurm_config::Config::default(),
            dir.join("d.sock"),
            dir.join("state"),
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );
        assert!(daemon.quiesce_readers(
            std::time::Duration::from_millis(200),
            std::time::Duration::from_secs(1),
        ));
        assert!(daemon.readers_paused());

        // Hold `listener_config_lock` as if `start_iroh_from_startup` is mid-RPC.
        let lock_guard = daemon.lock_listener_config_for_test();

        let d_bg = std::sync::Arc::clone(&daemon);
        let (dropped_tx, dropped_rx) = crossbeam_channel::bounded(1);
        let abort_thread = std::thread::spawn(move || {
            let guard = begin_handoff_abort_guard(&d_bg);
            drop(guard);
            let _ = dropped_tx.send(());
        });

        // Readers MUST be resumed promptly while `listener_config_lock` is STILL held!
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while daemon.readers_paused() {
            assert!(
                std::time::Instant::now() < deadline,
                "ResumeOnAbort must resume PTY readers before waiting on listener_config_lock"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }

        // Release the lock so `reapply_deferred_listener_configs()` finishes cleanly.
        drop(lock_guard);
        dropped_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("abort guard drop should finish after listener_config_lock releases");
        abort_thread.join().unwrap();

        daemon.notify_shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
