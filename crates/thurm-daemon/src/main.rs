//! `thurmd` — the Thurm session daemon.
//!
//! Owns every PTY and terminal state so shells survive the GUI quitting or crashing, and
//! snapshots layout + scrollback to disk so sessions come back after a reboot.

mod agent_prompt;
mod agent_stream;
mod agents;
mod ai;
mod bundle;
mod complete;
mod daemon;
mod git;
mod host_book;
mod iroh;
mod iroh_helper;
mod path_search;
mod persist;
mod policy;
mod policy_audit;
mod ports;
mod procinfo;
mod program_resume;
mod pty;
mod push;
mod replay;
mod sealfile;
mod server;
mod shell;
mod streams;
mod tailnet;
mod transcript;
mod transfer;
mod upgrade;
mod user_exec;
mod wireguard;
mod worker_pool;

use std::io::Write;
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use thurm_config::Config;

const MAX_LOG_BYTES: u64 = 10 * 1024 * 1024;

struct Args {
    daemonize: bool,
    /// Started in its own session by whoever spawned it (`--detached`): daemonize without forking.
    detached: bool,
    foreground: bool,
    socket: Option<PathBuf>,
    no_restore: bool,
    /// Hand-off file from the image we replace (see `upgrade.rs`).
    adopt: Option<PathBuf>,
    /// The pipe holding the key that hand-off is sealed with.
    handoff_key_fd: Option<std::os::fd::RawFd>,
}

fn parse_args() -> Args {
    let mut args = Args {
        daemonize: false,
        detached: false,
        foreground: false,
        socket: None,
        no_restore: false,
        adopt: None,
        handoff_key_fd: None,
    };
    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        match a.as_str() {
            "--daemonize" | "-d" => args.daemonize = true,
            "--detached" => {
                args.daemonize = true;
                args.detached = true;
            }
            "--foreground" | "-f" => {
                args.daemonize = false;
                args.foreground = true;
            }
            "--adopt" => args.adopt = it.next().map(PathBuf::from),
            "--handoff-key-fd" => args.handoff_key_fd = it.next().and_then(|n| n.parse().ok()),
            "--iroh-helper" => {
                let mut ctl_fd: Option<RawFd> = None;
                let mut stream_fd: Option<RawFd> = None;
                while let Some(flag) = it.next() {
                    match flag.as_str() {
                        "--ctl-fd" => ctl_fd = it.next().and_then(|n| n.parse().ok()),
                        "--stream-fd" => stream_fd = it.next().and_then(|n| n.parse().ok()),
                        other => {
                            eprintln!("thurmd --iroh-helper: unknown argument {other:?}");
                            std::process::exit(2);
                        }
                    }
                }
                match (ctl_fd, stream_fd) {
                    (Some(c), Some(s)) => iroh_helper::run_helper(c, s),
                    _ => {
                        eprintln!("thurmd --iroh-helper requires --ctl-fd <fd> --stream-fd <fd>");
                        std::process::exit(2);
                    }
                }
            }
            "--handoff-check" => {
                upgrade::print_check();
                std::process::exit(0);
            }
            "--exec-resume" => {
                let Some(ticket) = it.next() else {
                    eprintln!("thurmd: --exec-resume requires a ticket");
                    std::process::exit(2);
                };
                // `--or-shell PROGRAM [ARGS...]` (the rest of the arguments): what to start
                // when the resume fails, for a pane whose only process this is (it would close,
                // with the reason, otherwise).
                let fallback: Vec<String> = if it.next().as_deref() == Some("--or-shell") {
                    it.collect()
                } else {
                    Vec::new()
                };
                program_resume::exec_resume(&ticket, &fallback);
            }
            "--socket" => args.socket = it.next().map(PathBuf::from),
            "--no-restore" => args.no_restore = true,
            "--version" | "-V" => {
                println!("thurmd {}", env!("CARGO_PKG_VERSION"));
                std::process::exit(0);
            }
            "--help" | "-h" => {
                println!(
                    "thurmd {}\n\nUSAGE: thurmd [--daemonize] [--socket PATH] [--no-restore]\n\n\
                     Normally started automatically by Thurm.app or the thurm CLI.\n\
                     SIGUSR2 replaces the running daemon with the thurmd named in\n\
                     <socket>.upgrade (else its own path) without stopping any pane.",
                    env!("CARGO_PKG_VERSION")
                );
                std::process::exit(0);
            }
            other => {
                eprintln!("thurmd: unknown argument {other:?}");
                std::process::exit(2);
            }
        }
    }
    args
}

/// How long a requested upgrade waits for restored programs to resume before cancelling the
/// rest (well within the 15 s `thurm daemon upgrade` waits for the new daemon).
const UPGRADE_RESUME_WAIT: Duration = Duration::from_secs(5);

fn main() {
    let args = parse_args();
    let (config, config_warnings) = Config::load_with_warnings().unwrap_or_else(|e| {
        eprintln!("thurmd: config error, using defaults: {e}");
        // The broken file may be the one that turned program resume (or a rule) off: the
        // defaults must not run a saved command the user meant to stop.
        let mut config = Config::default();
        config.session.resume_programs = thurm_config::ResumeProgramsMode::Off;
        (config, Vec::new())
    });
    let args_socket_default = args.socket.is_none() && std::env::var_os("THURM_SOCKET").is_none();
    let socket = args.socket.unwrap_or_else(thurm_config::socket_path);
    let state_dir = thurm_config::state_dir();
    let _ = ensure_private_state_dir(&state_dir);

    // Before binding: a SIGTERM that arrives once clients can find us must save the session,
    // not kill us with the default action.
    let term = Arc::new(AtomicBool::new(false));
    for sig in [signal_hook::consts::SIGTERM, signal_hook::consts::SIGINT] {
        let _ = signal_hook::flag::register(sig, term.clone());
    }

    let upgrade_requested = Arc::new(AtomicBool::new(false));
    let _ = signal_hook::flag::register(signal_hook::consts::SIGUSR2, upgrade_requested.clone());

    let log_path = state_dir.join("thurmd.log");
    let handoff = args
        .adopt
        .as_deref()
        .map(|path| upgrade::load(path, args.handoff_key_fd));
    let lock_fd: Option<std::os::fd::RawFd>;
    let (listener, handoff, log_to_file, socket_id) = match handoff {
        // Replacing ourselves: already daemonized, and the socket never stopped listening.
        Some(Ok(mut h)) => {
            let listener = unsafe { UnixListener::from_raw_fd(h.listener_fd) };
            let _ = pty::set_cloexec(listener.as_raw_fd(), true);
            // Restore FD_CLOEXEC on inherited Iroh helper sockets immediately, before any child
            // process (Tailscale, panes, plugins) can be spawned. Discard a broken Iroh handoff
            // cleanly without abandoning valid PTY adoption.
            if let Some(ih) = h.iroh {
                let valid_nums = ih.pid > 0
                    && ih.ctl_fd >= 3
                    && ih.stream_fd >= 3
                    && ih.ctl_fd != ih.stream_fd;
                if !valid_nums
                    || pty::set_cloexec(ih.ctl_fd, true).is_err()
                    || pty::set_cloexec(ih.stream_fd, true).is_err()
                {
                    eprintln!(
                        "thurmd: discarding invalid inherited iroh helper handoff ({ih:?})"
                    );
                    iroh_helper::close_handoff_fds(ih);
                    h.iroh = None;
                }
            }
            let socket_id = socket_identity(&socket);
            let log_to_file = h.log_to_file;
            if log_to_file && rotate_log_if_oversized(&log_path) {
                redirect_stdio_to_log(&log_path);
            }
            init_logging(&log_path, log_to_file);
            // The instance lock came along (an image that held none: take it now).
            match h.lock_fd.filter(|&fd| pty::set_cloexec(fd, true).is_ok()) {
                Some(fd) => lock_fd = Some(fd),
                None => lock_fd = lock_instance(&socket).ok(),
            }
            (listener, Some(h), log_to_file, socket_id)
        }
        adopt => {
            if let Some(Err(e)) = &adopt {
                // The panes' fds are lost with the file; the snapshot saved before the
                // upgrade brings the session back. Close the inherited PTY masters (which
                // hangs up the shells running invisibly behind them) and the old listener,
                // then skip the single-instance check and bind afresh.
                eprintln!("thurmd: cannot adopt the previous daemon's panes: {e}");
                pty::close_inherited_fds();
            }
            // Single instance: one daemon holds the lock for as long as it runs (through
            // in-place upgrades too), taken before anything touches the socket.
            match lock_instance(&socket) {
                Ok(fd) => lock_fd = Some(fd),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    eprintln!("thurmd: already running on {}", socket.display());
                    return;
                }
                Err(e) => {
                    eprintln!("thurmd: cannot lock {}: {e}", lock_path(&socket).display());
                    std::process::exit(1);
                }
            }
            // A daemon of an earlier version (without the lock) answering on the socket.
            if adopt.is_none() && UnixStream::connect(&socket).is_ok() {
                eprintln!("thurmd: already running on {}", socket.display());
                return;
            }
            // Only the default location is ours to create and check; a directory given with
            // --socket is left as it is.
            // The client passes the default path with --socket when it starts us.
            let managed = args_socket_default
                || (std::env::var_os("THURM_SOCKET").is_none()
                    && socket == thurm_config::default_socket_dir().join("thurmd.sock"));
            let listener = match bind(&socket, managed) {
                Ok(l) => l,
                Err(e) => {
                    eprintln!("thurmd: cannot bind {}: {e}", socket.display());
                    std::process::exit(1);
                }
            };
            let socket_id = socket_identity(&socket);
            let log_to_file = args.daemonize || (adopt.is_some() && !args.foreground);
            if log_to_file {
                rotate_log_if_oversized(&log_path);
            }
            if args.daemonize {
                let mut keep = vec![listener.as_raw_fd()];
                if let Some(fd) = lock_fd {
                    keep.push(fd);
                }
                daemonize(&log_path, args.detached, &keep);
            }
            init_logging(&log_path, log_to_file);
            (listener, None, log_to_file, socket_id)
        }
    };
    let listener_fd = listener.as_raw_fd();
    // After daemonizing: this is the process that owns the socket (clients stop us through it).
    let pid_path = thurm_client_pid_path(&socket);
    let _ = std::fs::write(&pid_path, format!("{}\n", std::process::id()));
    log::info!(
        "thurmd {} ({}) listening on {}",
        env!("CARGO_PKG_VERSION"),
        thurm_proto::BUILD,
        socket.display()
    );
    for w in config_warnings {
        log::warn!("config: {w}");
    }

    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
        libc::signal(libc::SIGHUP, libc::SIG_IGN);
    }
    let daemon = daemon::Daemon::new(config, socket.clone(), state_dir.clone(), term.clone());
    let mut tailnet = None;
    let mut iroh_handoff = None;
    if let Some(h) = handoff {
        tailnet = h.tailnet;
        iroh_handoff = h.iroh;
        daemon.adopt(h);
    } else if !args.no_restore {
        daemon.restore_session();
    }
    daemon.prune_orphan_pane_todos();
    // Raise the soft FD limit BEFORE launching helpers so child processes (Tailscale, Iroh)
    // inherit the raised limit.
    transfer::raise_fd_limit();
    daemon.start_tailnet(tailnet);
    {
        let wg_cfg = daemon.config.read().wireguard_listen.clone();
        if let Err(e) = daemon.wireguard.configure(&wg_cfg) {
            log::warn!("wireguard listener failed to start: {e}");
        }
    }
    // Run Iroh adoption + initial configure in one ordered background worker so an unresponsive
    // inherited helper can never block starting the local socket accept thread.
    {
        let d = daemon.clone();
        let iroh_cfg = daemon.config.read().iroh_listen.clone();
        if let Err(e) = std::thread::Builder::new()
            .name("iroh-startup".into())
            .spawn(move || {
                if let Some(ih) = iroh_handoff {
                    d.iroh.adopt(ih);
                }
                if let Err(e) = d.iroh.configure(&iroh_cfg) {
                    log::warn!("iroh listener failed to start: {e}");
                }
            })
        {
            log::warn!("failed to spawn iroh-startup thread: {e}");
            if let Some(ih) = iroh_handoff {
                iroh_helper::close_handoff_fds(ih);
            }
        }
    }
    daemon.start_plugins();
    daemon.schedule_host_book_sync();
    transfer::start_pruning(&daemon);

    {
        // A few, so one slow repository doesn't hold up every pane's status.
        for i in 0..3 {
            let d = daemon.clone();
            std::thread::Builder::new()
                .name(format!("git-{i}"))
                .spawn(move || d.git_worker())
                .expect("thread");
        }
        let d = daemon.clone();
        std::thread::Builder::new()
            .name("ai".into())
            .spawn(move || d.ai_worker())
            .expect("thread");
        let d = daemon.clone();
        std::thread::Builder::new()
            .name("monitor".into())
            .spawn(move || d.monitor())
            .expect("thread");
        let d = daemon.clone();
        std::thread::Builder::new()
            .name("accept".into())
            .spawn(move || server::serve(d, listener))
            .expect("thread");
    }

    // Main thread: wait for a shutdown request or a signal.
    let mut upgrade_waiting: Option<Instant> = None;
    loop {
        std::thread::sleep(Duration::from_millis(100));
        if term.load(Ordering::Relaxed) {
            log::info!("signal received, saving session");
            let _ = daemon.save_session_for_shutdown();
            break;
        }
        if daemon.shutdown.load(Ordering::Acquire) {
            // The reply to the shutdown request is still on its way to the client.
            daemon.wait_clients_flushed(Duration::from_millis(500));
            break;
        }
        // A restored program still waiting to resume gets a moment to (its shell starting);
        // what is left then is cancelled by the upgrade.
        let resumes_wait = upgrade_requested.load(Ordering::Relaxed)
            && daemon.resumes_pending()
            && *upgrade_waiting.get_or_insert_with(Instant::now) + UPGRADE_RESUME_WAIT
                > Instant::now();
        if !resumes_wait && upgrade_requested.swap(false, Ordering::Relaxed) {
            upgrade_waiting = None;
            // Returns only when the upgrade could not happen; we carry on as before.
            upgrade::perform(
                &daemon,
                listener_fd,
                lock_fd,
                &socket,
                &state_dir,
                log_to_file,
            );
        }
        // Socket file deleted or replaced: another daemon took over or the user cleaned up.
        let socket_lost = match socket_id {
            Some(id) => socket_identity(&socket) != Some(id),
            None => !socket.exists(),
        };
        if socket_lost {
            log::warn!("socket removed or replaced, exiting");
            let _ = daemon.save_session_for_shutdown();
            break;
        }
    }
    daemon.notify_shutdown();
    daemon.stop_plugins();
    cleanup_socket_if_ours(&socket, &pid_path, socket_id);
    log::info!("bye");
    // Dropping panes hangs up the shells; exit without waiting for client threads.
    std::process::exit(0);
}

fn socket_identity(socket: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    std::fs::symlink_metadata(socket)
        .ok()
        .map(|m| (m.dev(), m.ino()))
}

fn cleanup_socket_if_ours(socket: &Path, pid_path: &Path, expected: Option<(u64, u64)>) {
    if let Some(expected_id) = expected
        && socket_identity(socket) == Some(expected_id)
    {
        let _ = std::fs::remove_file(socket);
        let _ = std::fs::remove_file(pid_path);
    }
}

fn ensure_private_state_dir(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    match std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
    {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    if let Ok(m) = std::fs::symlink_metadata(dir)
        && m.is_dir()
        && m.uid() == unsafe { libc::geteuid() }
        && m.permissions().mode() & 0o077 != 0
    {
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

fn open_log_file(log_path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(log_path)?;
    if let Ok(m) = file.metadata()
        && m.uid() == unsafe { libc::geteuid() }
        && m.permissions().mode() & 0o077 != 0
    {
        let _ = file.set_permissions(std::fs::Permissions::from_mode(0o600));
    }
    Ok(file)
}

fn rotate_log_if_oversized(log_path: &Path) -> bool {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let Ok(meta) = std::fs::symlink_metadata(log_path) else {
        return false;
    };
    if !meta.is_file() || meta.len() <= MAX_LOG_BYTES {
        return false;
    }
    if meta.uid() == unsafe { libc::geteuid() } && meta.permissions().mode() & 0o077 != 0 {
        let _ = std::fs::set_permissions(log_path, std::fs::Permissions::from_mode(0o600));
    }
    let mut old = log_path.as_os_str().to_owned();
    old.push(".old");
    let old_path = PathBuf::from(old);
    let _ = std::fs::remove_file(&old_path);
    if std::fs::rename(log_path, &old_path).is_err() {
        let _ = std::fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(log_path);
    }
    true
}

fn redirect_stdio_to_log(log_path: &Path) {
    if let Ok(f) = open_log_file(log_path) {
        use std::os::fd::IntoRawFd;
        let log_fd = f.into_raw_fd();
        unsafe {
            libc::dup2(log_fd, 1);
            libc::dup2(log_fd, 2);
            if log_fd > 2 {
                libc::close(log_fd);
            } else {
                let _ = pty::set_cloexec(log_fd, false);
            }
        }
    }
}

/// `<socket>.pid`, read by `thurm_client::terminate_daemon`.
fn thurm_client_pid_path(socket: &Path) -> std::path::PathBuf {
    let mut p = socket.as_os_str().to_owned();
    p.push(".pid");
    p.into()
}

/// `managed`: the default socket directory, created private and checked (see
/// `thurm_config::ensure_private_dir`); any other directory is only created if missing.
fn bind(socket: &Path, managed: bool) -> std::io::Result<UnixListener> {
    if let Some(dir) = socket.parent() {
        if managed {
            thurm_config::ensure_private_dir(dir)?;
        } else {
            // Directories it has to create are private; existing ones are left alone.
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)?;
        }
    }
    let _ = std::fs::remove_file(socket);
    let l = UnixListener::bind(socket)?;
    std::fs::set_permissions(socket, std::fs::Permissions::from_mode(0o600))?;
    Ok(l)
}

fn lock_path(socket: &Path) -> std::path::PathBuf {
    let mut p = socket.as_os_str().to_owned();
    p.push(".lock");
    p.into()
}

/// Takes the single-instance lock next to `socket` (`flock`, held until the process ends; the
/// fd is close-on-exec, and an in-place upgrade hands it over like the listener).
/// `WouldBlock` when another daemon holds it.
fn lock_instance(socket: &Path) -> std::io::Result<std::os::fd::RawFd> {
    use std::os::fd::IntoRawFd;
    use std::os::unix::fs::OpenOptionsExt;
    if let Some(dir) = socket.parent() {
        // Missing directories are created private (the default one is checked by `bind`).
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)?;
    }
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_CLOEXEC)
        .open(lock_path(socket))?;
    use std::os::fd::AsRawFd;
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(file.into_raw_fd())
}

/// Classic double fork so the daemon outlives whoever launched it.
/// `detached`: the spawner already put us in a session of our own (macOS clients do, so that
/// this process, not a launcher that exits, is the one macOS holds responsible for the shells).
fn daemonize(log_path: &Path, detached: bool, keep: &[RawFd]) {
    unsafe {
        if !detached {
            match libc::fork() {
                -1 => {
                    eprintln!("thurmd: fork failed");
                    std::process::exit(1);
                }
                0 => {}
                _ => std::process::exit(0),
            }
            libc::setsid();
            match libc::fork() {
                -1 => std::process::exit(1),
                0 => {}
                _ => libc::_exit(0),
            }
        }
        let _ = libc::chdir(c"/".as_ptr());
        // Only 0-2 and `keep` stay open: every shell would inherit the originals.
        let devnull = libc::open(c"/dev/null".as_ptr(), libc::O_RDWR | libc::O_CLOEXEC);
        if devnull >= 0 {
            libc::dup2(devnull, 0);
            if devnull > 2 {
                libc::close(devnull);
            } else {
                let _ = pty::set_cloexec(devnull, false);
            }
        }
        redirect_stdio_to_log(log_path);
        pty::close_fds_from(3, keep);
    }
}

fn init_logging(log_path: &Path, to_file: bool) {
    let mut b =
        env_logger::Builder::from_env(env_logger::Env::new().filter_or("THURM_LOG", "info"));
    b.format(|buf, rec| {
        writeln!(
            buf,
            "{} {:5} {}",
            persist::now_secs(),
            rec.level(),
            rec.args()
        )
    });
    if to_file && let Ok(f) = open_log_file(log_path) {
        b.target(env_logger::Target::Pipe(Box::new(f)));
    }
    let _ = b.try_init();
}

#[cfg(test)]
mod tests {
    use std::os::unix::net::UnixListener;

    use super::*;

    #[test]
    fn socket_identity_detects_replacement_and_safe_cleanup_preserves_new_socket() {
        let dir = std::env::temp_dir().join(format!("thurm-sock-ino-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("thurmd.sock");
        let pid_path = thurm_client_pid_path(&sock);

        // Removing when our socket is still at the path unlinks both socket and pid file.
        let l1 = UnixListener::bind(&sock).unwrap();
        let id1 = socket_identity(&sock);
        assert!(id1.is_some());
        std::fs::write(&pid_path, "111\n").unwrap();
        cleanup_socket_if_ours(&sock, &pid_path, id1);
        assert!(!sock.exists());
        assert!(!pid_path.exists());
        drop(l1);

        // Replacing the socket changes its identity and prevents stale cleanup from removing it.
        // Keep `l1` open across rebinding and stale cleanup so the old inode stays pinned
        // (mirroring a live old daemon when replaced) instead of being recycled for `l2`.
        let l1 = UnixListener::bind(&sock).unwrap();
        let old_id = socket_identity(&sock).unwrap();
        std::fs::remove_file(&sock).unwrap();
        let l2 = UnixListener::bind(&sock).unwrap();
        let new_id = socket_identity(&sock).unwrap();
        assert_ne!(old_id, new_id);
        std::fs::write(&pid_path, "222\n").unwrap();

        cleanup_socket_if_ours(&sock, &pid_path, Some(old_id));
        drop(l1);
        assert!(sock.exists(), "newer daemon's socket must stay intact");
        assert!(
            pid_path.exists(),
            "newer daemon's pid file must stay intact"
        );

        cleanup_socket_if_ours(&sock, &pid_path, Some(new_id));
        assert!(!sock.exists());
        assert!(!pid_path.exists());
        drop(l2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn state_dir_is_0700_and_log_file_is_0600_with_10mib_rotation() {
        let dir = std::env::temp_dir().join(format!("thurm-state-perms-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let state_dir = dir.join("nested/state");
        ensure_private_state_dir(&state_dir).unwrap();
        assert_eq!(
            std::fs::metadata(&state_dir).unwrap().permissions().mode() & 0o777,
            0o700
        );

        // Looser existing directory owned by us is tightened back to 0700.
        std::fs::set_permissions(&state_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        ensure_private_state_dir(&state_dir).unwrap();
        assert_eq!(
            std::fs::metadata(&state_dir).unwrap().permissions().mode() & 0o777,
            0o700
        );

        let log_path = state_dir.join("thurmd.log");
        {
            let f = open_log_file(&log_path).unwrap();
            assert_eq!(f.metadata().unwrap().permissions().mode() & 0o777, 0o600);
            f.set_len(MAX_LOG_BYTES).unwrap();
        }
        assert!(!rotate_log_if_oversized(&log_path));

        // Exceeding 10 MiB rotates to `.old` (with 0600) and fresh log opens with 0600.
        std::fs::set_permissions(&log_path, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&log_path)
            .unwrap()
            .set_len(MAX_LOG_BYTES + 1)
            .unwrap();
        assert!(rotate_log_if_oversized(&log_path));
        assert!(!log_path.exists());
        let old_path = state_dir.join("thurmd.log.old");
        assert!(old_path.exists());
        assert_eq!(
            std::fs::metadata(&old_path).unwrap().permissions().mode() & 0o777,
            0o600
        );

        let fresh = open_log_file(&log_path).unwrap();
        assert_eq!(
            fresh.metadata().unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(fresh.metadata().unwrap().len(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn open_log_file_refuses_to_follow_symlink() {
        let dir = std::env::temp_dir().join(format!("thurm-log-symlink-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let target = dir.join("target.log");
        std::fs::write(&target, b"untouched\n").unwrap();
        let link = dir.join("thurmd.log");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let err = open_log_file(&link).expect_err("symlink at log_path must be rejected");
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        assert_eq!(err.raw_os_error(), Some(libc::ELOOP));
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        let _ = err;
        assert_eq!(std::fs::read(&target).unwrap(), b"untouched\n");

        // Dangling symlink must also fail without creating the target.
        let _ = std::fs::remove_file(&link);
        let missing = dir.join("missing.log");
        std::os::unix::fs::symlink(&missing, &link).unwrap();
        let err = open_log_file(&link).expect_err("dangling symlink at log_path must be rejected");
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        assert_eq!(err.raw_os_error(), Some(libc::ELOOP));
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        let _ = err;
        assert!(!missing.exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn close_fds_from_keeps_listener_and_lock_fds_and_closes_extras() {
        const SENTINEL: &str = "THURM_MAIN_CLOSE_FDS_TEST";
        if std::env::var_os(SENTINEL).is_none() {
            let exe = std::env::current_exe().expect("current_exe");
            let test_name = format!(
                "{}::close_fds_from_keeps_listener_and_lock_fds_and_closes_extras",
                module_path!().split_once("::").map_or("", |(_, rest)| rest)
            );
            let output = pty::output_locked(
                std::process::Command::new(exe)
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

        let mut keep_fds = [0 as RawFd; 2];
        let mut extra_fds = [0 as RawFd; 2];
        assert_eq!(unsafe { libc::pipe(keep_fds.as_mut_ptr()) }, 0);
        assert_eq!(unsafe { libc::pipe(extra_fds.as_mut_ptr()) }, 0);
        let min_fd = keep_fds[0].min(extra_fds[0]).max(3);
        pty::close_fds_from(min_fd, &keep_fds);
        assert_ne!(unsafe { libc::fcntl(keep_fds[0], libc::F_GETFD) }, -1);
        assert_ne!(unsafe { libc::fcntl(keep_fds[1], libc::F_GETFD) }, -1);
        assert_eq!(unsafe { libc::fcntl(extra_fds[0], libc::F_GETFD) }, -1);
        assert_eq!(unsafe { libc::fcntl(extra_fds[1], libc::F_GETFD) }, -1);
        unsafe {
            libc::close(keep_fds[0]);
            libc::close(keep_fds[1]);
        }
    }
}
