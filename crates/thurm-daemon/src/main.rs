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
mod path_search;
mod persist;
mod ports;
mod procinfo;
mod program_resume;
mod pty;
mod push;
mod server;
mod shell;
mod streams;
mod tailnet;
mod transcript;
mod transfer;
mod upgrade;
mod user_exec;

use std::io::Write;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use thurm_config::Config;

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
    let _ = std::fs::create_dir_all(&state_dir);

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
    let (listener, handoff, log_to_file) = match handoff {
        // Replacing ourselves: already daemonized, and the socket never stopped listening.
        Some(Ok(h)) => {
            let listener = unsafe { UnixListener::from_raw_fd(h.listener_fd) };
            let _ = pty::set_cloexec(listener.as_raw_fd(), true);
            let log_to_file = h.log_to_file;
            init_logging(&log_path, log_to_file);
            // The instance lock came along (an image that held none: take it now).
            match h.lock_fd.filter(|&fd| pty::set_cloexec(fd, true).is_ok()) {
                Some(fd) => lock_fd = Some(fd),
                None => lock_fd = lock_instance(&socket).ok(),
            }
            (listener, Some(h), log_to_file)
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
            if args.daemonize {
                daemonize(&log_path, args.detached);
            }
            let log_to_file = args.daemonize || (adopt.is_some() && !args.foreground);
            init_logging(&log_path, log_to_file);
            (listener, None, log_to_file)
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
    if let Some(h) = handoff {
        tailnet = h.tailnet;
        daemon.adopt(h);
    } else if !args.no_restore {
        daemon.restore_session();
    }
    daemon.start_tailnet(tailnet);
    daemon.start_plugins();
    transfer::raise_fd_limit();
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
            let _ = daemon.save_session();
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
        if !socket.exists() {
            log::warn!("socket removed, exiting");
            let _ = daemon.save_session();
            break;
        }
    }
    daemon.shutdown.store(true, Ordering::Relaxed);
    daemon.stop_plugins();
    let _ = std::fs::remove_file(&socket);
    let _ = std::fs::remove_file(&pid_path);
    log::info!("bye");
    // Dropping panes hangs up the shells; exit without waiting for client threads.
    std::process::exit(0);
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
fn daemonize(log_path: &Path, detached: bool) {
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
        // Only 0-2 stay open: every shell would inherit the originals.
        let devnull = libc::open(c"/dev/null".as_ptr(), libc::O_RDWR | libc::O_CLOEXEC);
        if devnull >= 0 {
            libc::dup2(devnull, 0);
            if devnull > 2 {
                libc::close(devnull);
            }
        }
        if let Ok(f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(log_path)
        {
            use std::os::fd::AsRawFd;
            libc::dup2(f.as_raw_fd(), 1);
            libc::dup2(f.as_raw_fd(), 2);
        }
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
    if to_file
        && let Ok(f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(log_path)
    {
        b.target(env_logger::Target::Pipe(Box::new(f)));
    }
    let _ = b.try_init();
}
