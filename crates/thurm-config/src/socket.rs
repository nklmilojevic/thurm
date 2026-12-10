#[cfg(unix)]
use std::path::{Path, PathBuf};

/// The dial socket's file name, beside the daemon's socket.
pub const TAILNET_DIAL_SOCKET: &str = "tailnet-dial.sock";

/// Where this machine's processes dial tailnet peers through the daemon's embedded node
/// (served by its `thurm-tailnet` helper while the daemon runs one).
#[cfg(unix)]
pub fn tailnet_dial_socket_path() -> PathBuf {
    socket_path().with_file_name(TAILNET_DIAL_SOCKET)
}

/// Unix socket of the daemon. Short enough for `sun_path` (104 bytes on macOS).
///
/// In `$XDG_RUNTIME_DIR` when set; else on macOS in the per-user temporary directory, which no
/// other user can create or enter, on Linux in `/run/user/<uid>` when it exists (sessions
/// without logind, such as Tailscale SSH's, do not set the variable but must find the same
/// daemon), and elsewhere in `/tmp/thurm-<uid>` (checked by [`private_dir_ok`] before use). A
/// daemon started by an earlier Thurm keeps answering on the old `/tmp` socket until it exits,
/// and is used there meanwhile.
#[cfg(unix)]
pub fn socket_path() -> PathBuf {
    if let Some(p) = std::env::var_os("THURM_SOCKET") {
        return PathBuf::from(p);
    }
    let xdg = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from);
    let preferred = socket_dir_for(xdg.as_deref(), &run_user_dir()).join("thurmd.sock");
    match xdg {
        Some(_) => preferred,
        None => live_socket(preferred, legacy_socket_dir().join("thurmd.sock")),
    }
}

/// `preferred`, unless only `legacy` (in a private directory) has a daemon of ours answering.
#[cfg(unix)]
fn live_socket(preferred: PathBuf, legacy: PathBuf) -> PathBuf {
    if legacy != preferred
        && !socket_answers(&preferred)
        && legacy.parent().is_some_and(private_dir_ok)
        && socket_answers(&legacy)
    {
        legacy
    } else {
        preferred
    }
}

/// The directory of the default daemon socket (see [`socket_path`]).
#[cfg(unix)]
pub fn default_socket_dir() -> PathBuf {
    let xdg = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from);
    socket_dir_for(xdg.as_deref(), &run_user_dir())
}

/// [`default_socket_dir`] for a session's `$XDG_RUNTIME_DIR` and the user's `/run/user/<uid>`.
#[cfg(unix)]
#[cfg_attr(not(target_os = "linux"), allow(unused_variables))]
fn socket_dir_for(xdg_runtime_dir: Option<&Path>, run_user: &Path) -> PathBuf {
    if let Some(dir) = xdg_runtime_dir {
        return dir.join(format!("thurm-{}", uid()));
    }
    #[cfg(target_os = "macos")]
    if let Some(tmp) = darwin_user_temp_dir() {
        return tmp.join("thurm");
    }
    #[cfg(target_os = "linux")]
    if private_dir_ok(run_user) {
        return run_user.join(format!("thurm-{}", uid()));
    }
    legacy_socket_dir()
}

/// Where systemd-logind keeps the user's runtime directory (`$XDG_RUNTIME_DIR` in its sessions).
#[cfg(unix)]
fn run_user_dir() -> PathBuf {
    PathBuf::from(format!("/run/user/{}", uid()))
}

#[cfg(unix)]
fn legacy_socket_dir() -> PathBuf {
    PathBuf::from(format!("/tmp/thurm-{}", uid()))
}

/// `confstr(_CS_DARWIN_USER_TEMP_DIR)`: `/var/folders/…/T/`, private to the user.
#[cfg(target_os = "macos")]
fn darwin_user_temp_dir() -> Option<PathBuf> {
    use std::os::unix::ffi::OsStringExt;
    let mut buf = vec![0u8; 1024];
    let n = unsafe {
        libc::confstr(
            libc::_CS_DARWIN_USER_TEMP_DIR,
            buf.as_mut_ptr().cast(),
            buf.len(),
        )
    };
    if n == 0 || n > buf.len() {
        return None;
    }
    buf.truncate(n - 1);
    let dir = PathBuf::from(std::ffi::OsString::from_vec(buf));
    dir.is_absolute().then_some(dir)
}

/// Whether a daemon of this user answers on `socket`.
#[cfg(unix)]
fn socket_answers(socket: &Path) -> bool {
    std::os::unix::net::UnixStream::connect(socket).is_ok_and(|s| peer_is_same_user(&s))
}

/// Whether `dir` is a real directory (not a symlink) owned by this user that nobody else can
/// enter: where the daemon socket may live.
#[cfg(unix)]
pub fn private_dir_ok(dir: &Path) -> bool {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    std::fs::symlink_metadata(dir).is_ok_and(|m| {
        m.file_type().is_dir() && m.uid() == uid() && m.permissions().mode() & 0o077 == 0
    })
}

/// Creates `dir` (mode 0700) if missing, and checks it with [`private_dir_ok`]: a directory
/// another user created first (in `/tmp`) must not hold our socket.
#[cfg(unix)]
pub fn ensure_private_dir(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    match std::fs::DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    if private_dir_ok(dir) {
        Ok(())
    } else {
        Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!(
                "{} is not a private directory owned by you (0700, not a symlink)",
                dir.display()
            ),
        ))
    }
}

/// Whether the process at the other end of `stream` runs as this user.
#[cfg(unix)]
pub fn peer_is_same_user(stream: &std::os::unix::net::UnixStream) -> bool {
    peer_uid(stream).is_some_and(|u| u == uid())
}

/// Whether the process at the other end of `stream` may use this user's daemon: this user, or
/// root, which can act as this user anyway. Tailscale SSH dials a forwarded socket from
/// `tailscaled`, which runs as root.
#[cfg(unix)]
pub fn peer_may_use_daemon(stream: &std::os::unix::net::UnixStream) -> bool {
    peer_uid(stream).is_some_and(|u| u == uid() || u == 0)
}

#[cfg(unix)]
pub fn peer_uid(stream: &std::os::unix::net::UnixStream) -> Option<u32> {
    use std::os::fd::AsRawFd;
    let fd = stream.as_raw_fd();
    #[cfg(target_os = "linux")]
    unsafe {
        let mut cred: libc::ucred = std::mem::zeroed();
        let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        (libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast(),
            &mut len,
        ) == 0)
            .then_some(cred.uid)
    }
    #[cfg(not(target_os = "linux"))]
    unsafe {
        let mut uid: libc::uid_t = 0;
        let mut gid: libc::gid_t = 0;
        (libc::getpeereid(fd, &mut uid, &mut gid) == 0).then_some(uid)
    }
}

/// The pid of the process at the other end of `stream`, where the system says it (Linux's
/// `SO_PEERCRED`, Apple's `LOCAL_PEERPID`).
#[cfg(unix)]
pub fn peer_pid(stream: &std::os::unix::net::UnixStream) -> Option<u32> {
    use std::os::fd::AsRawFd;
    let fd = stream.as_raw_fd();
    #[cfg(target_os = "linux")]
    unsafe {
        let mut cred: libc::ucred = std::mem::zeroed();
        let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        (libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast(),
            &mut len,
        ) == 0
            && cred.pid > 0)
            .then_some(cred.pid as u32)
    }
    #[cfg(target_vendor = "apple")]
    unsafe {
        let mut pid: libc::pid_t = 0;
        let mut len = std::mem::size_of::<libc::pid_t>() as libc::socklen_t;
        (libc::getsockopt(
            fd,
            libc::SOL_LOCAL,
            libc::LOCAL_PEERPID,
            (&mut pid as *mut libc::pid_t).cast(),
            &mut len,
        ) == 0
            && pid > 0)
            .then_some(pid as u32)
    }
    #[cfg(not(any(target_os = "linux", target_vendor = "apple")))]
    {
        let _ = fd;
        None
    }
}

#[cfg(unix)]
fn uid() -> u32 {
    unsafe { libc::getuid() }
}

/// Creates an unnamed connected Unix stream socket pair.
///
/// On Apple platforms, sets `SO_NOSIGPIPE` on both ends so writes after the peer closes return
/// `EPIPE` instead of delivering `SIGPIPE` (unlike `UnixStream::connect`, `UnixStream::pair` does
/// not set `SO_NOSIGPIPE`).
#[cfg(unix)]
pub fn unix_socket_pair()
-> std::io::Result<(std::os::unix::net::UnixStream, std::os::unix::net::UnixStream)> {
    let (a, b) = std::os::unix::net::UnixStream::pair()?;
    #[cfg(target_vendor = "apple")]
    {
        set_nosigpipe(&a)?;
        set_nosigpipe(&b)?;
    }
    Ok((a, b))
}

#[cfg(target_vendor = "apple")]
fn set_nosigpipe(stream: &std::os::unix::net::UnixStream) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    let one: libc::c_int = 1;
    let rc = unsafe {
        libc::setsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_NOSIGPIPE,
            (&one as *const libc::c_int).cast(),
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn socket_directories_must_be_private() {
        use std::os::unix::fs::PermissionsExt;
        let base = std::env::temp_dir().join(format!("thurm-sockdir-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let fresh = base.join("fresh");
        ensure_private_dir(&fresh).unwrap();
        assert_eq!(
            std::fs::metadata(&fresh).unwrap().permissions().mode() & 0o777,
            0o700
        );
        // Someone else's (here: too open) directory is refused, not chmodded.
        let open = base.join("open");
        std::fs::create_dir(&open).unwrap();
        std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o777)).unwrap();
        assert!(ensure_private_dir(&open).is_err());
        assert_eq!(
            std::fs::metadata(&open).unwrap().permissions().mode() & 0o777,
            0o777
        );
        // A symlink to a private directory is refused too.
        let link = base.join("link");
        std::os::unix::fs::symlink(&fresh, &link).unwrap();
        assert!(!private_dir_ok(&link));
        assert!(ensure_private_dir(&link).is_err());
        let _ = std::fs::remove_dir_all(base);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn sessions_without_xdg_runtime_dir_find_the_same_socket() {
        use std::os::unix::fs::PermissionsExt;
        let base = std::env::temp_dir().join(format!("thurm-rundir-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let run = base.join("run");
        ensure_private_dir(&run).unwrap();
        // A logind session sets XDG_RUNTIME_DIR to /run/user/<uid>; Tailscale SSH may not.
        assert_eq!(socket_dir_for(None, &run), socket_dir_for(Some(&run), &run));
        // No usable runtime directory: the private one in /tmp.
        assert_eq!(
            socket_dir_for(None, &base.join("missing")),
            legacy_socket_dir()
        );
        std::fs::set_permissions(&run, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(socket_dir_for(None, &run), legacy_socket_dir());
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn a_daemon_on_the_legacy_socket_is_used_until_it_exits() {
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::net::UnixListener;
        let base = std::env::temp_dir().join(format!("thurm-live-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let (new_dir, old_dir) = (base.join("n"), base.join("o"));
        ensure_private_dir(&new_dir).unwrap();
        ensure_private_dir(&old_dir).unwrap();
        let (preferred, legacy) = (new_dir.join("d.sock"), old_dir.join("d.sock"));
        // Nothing answers anywhere: the preferred socket, where a daemon will start.
        assert_eq!(live_socket(preferred.clone(), legacy.clone()), preferred);
        let old = UnixListener::bind(&legacy).unwrap();
        assert_eq!(live_socket(preferred.clone(), legacy.clone()), legacy);
        // Not in a private directory: someone else's socket, never used.
        std::fs::set_permissions(&old_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(live_socket(preferred.clone(), legacy.clone()), preferred);
        std::fs::set_permissions(&old_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        // Once a daemon answers on the preferred socket, it wins.
        let _new = UnixListener::bind(&preferred).unwrap();
        assert_eq!(live_socket(preferred.clone(), legacy.clone()), preferred);
        drop(old);
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn default_socket_is_private_and_short() {
        let dir = default_socket_dir();
        assert!(dir.is_absolute());
        // sun_path is 104 bytes on macOS.
        assert!(
            dir.join("thurmd.sock").as_os_str().len() < 100,
            "{}",
            dir.display()
        );
        #[cfg(target_os = "macos")]
        assert!(!dir.starts_with("/tmp"), "{}", dir.display());
    }

    #[cfg(target_vendor = "apple")]
    #[test]
    fn unix_socket_pair_sets_so_nosigpipe_and_survives_sigpipe_default() {
        const SENTINEL: &str = "THURM_CONFIG_SOCKPAIR_SIGPIPE_CHILD";
        if std::env::var_os(SENTINEL).as_deref() != Some(std::ffi::OsStr::new("1")) {
            use std::os::unix::process::ExitStatusExt;
            let exe = std::env::current_exe().expect("current_exe");
            let test_name = format!(
                "{}::unix_socket_pair_sets_so_nosigpipe_and_survives_sigpipe_default",
                module_path!().split_once("::").map_or("", |(_, rest)| rest)
            );
            let output = std::process::Command::new(exe)
                .args(["--exact", &test_name, "--nocapture"])
                .env(SENTINEL, "1")
                .output()
                .expect("run unix_socket_pair SIGPIPE subprocess test");
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                output.status.success() && stdout.contains("1 passed"),
                "unix_socket_pair SIGPIPE test failed (status={:?}, signal={:?})\nstdout:\n{stdout}\nstderr:\n{stderr}",
                output.status,
                output.status.signal()
            );
            return;
        }

        use std::io::Write as _;
        use std::os::fd::AsRawFd;

        unsafe {
            assert_ne!(
                libc::signal(libc::SIGPIPE, libc::SIG_DFL),
                libc::SIG_ERR,
                "reset SIGPIPE to SIG_DFL"
            );
        }

        let check_nosigpipe = |s: &std::os::unix::net::UnixStream| {
            let mut val: libc::c_int = 0;
            let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
            let rc = unsafe {
                libc::getsockopt(
                    s.as_raw_fd(),
                    libc::SOL_SOCKET,
                    libc::SO_NOSIGPIPE,
                    (&mut val as *mut libc::c_int).cast(),
                    &mut len,
                )
            };
            assert_eq!(rc, 0, "getsockopt(SO_NOSIGPIPE) failed");
            assert_ne!(val, 0, "unix_socket_pair must set SO_NOSIGPIPE");
        };

        let (mut a, b) = unix_socket_pair().unwrap();
        check_nosigpipe(&a);
        check_nosigpipe(&b);
        drop(b);
        let err = a.write_all(b"ping").unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::BrokenPipe);

        let (a2, mut b2) = unix_socket_pair().unwrap();
        drop(a2);
        let err = b2.write_all(b"pong").unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::BrokenPipe);
    }
}
