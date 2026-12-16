//! Process inspection: name, argv and working directory of a pid.

use thurm_proto::ProcessInfo;

pub fn process_info(pid: u32) -> Option<ProcessInfo> {
    let argv = argv(pid).unwrap_or_default();
    let name = name(pid).or_else(|| argv.first().map(|a| basename(a).to_owned()))?;
    Some(ProcessInfo { pid, name, argv })
}

fn basename(s: &str) -> &str {
    s.rsplit('/').next().unwrap_or(s)
}

/// The executable `p` runs, resolved through symlinks (a `vim` linked to Neovim is `nvim`),
/// which names the program; `name` stays what it was started as on Linux.
#[cfg(target_os = "linux")]
pub fn executable(p: &ProcessInfo) -> String {
    std::fs::read_link(format!("/proc/{}/exe", p.pid))
        .ok()
        .and_then(|e| e.file_name().map(|n| n.to_string_lossy().into_owned()))
        .unwrap_or_else(|| p.name.clone())
}

/// The executable `p` runs: `name` already is (`proc_pidpath` resolves symlinks).
#[cfg(not(target_os = "linux"))]
pub fn executable(p: &ProcessInfo) -> String {
    p.name.clone()
}

#[cfg(target_os = "linux")]
fn name(pid: u32) -> Option<String> {
    let comm = std::fs::read(format!("/proc/{pid}/comm")).ok()?;
    Some(String::from_utf8_lossy(&comm).trim_end().to_owned())
}

#[cfg(target_os = "linux")]
fn argv(pid: u32) -> Option<Vec<String>> {
    let raw = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    Some(
        raw.split(|&b| b == 0)
            .filter(|s| !s.is_empty())
            .map(|s| String::from_utf8_lossy(s).into_owned())
            .collect(),
    )
}

/// `name` in the environment `pid` was started with (not what it changed since).
#[cfg(target_os = "linux")]
pub fn env_var(pid: u32, name: &str) -> Option<String> {
    let raw = read_bounded_environ(pid)?;
    find_var(raw.split(|&b| b == 0), name)
}

/// All `(name, value)` pairs in the environment `pid` was started with (bounded read).
#[cfg(target_os = "linux")]
pub fn env_vars(pid: u32) -> Option<Vec<(String, String)>> {
    let raw = read_bounded_environ(pid)?;
    Some(parse_environ_entries(raw.split(|&b| b == 0)))
}

#[cfg(target_os = "linux")]
fn read_bounded_environ(pid: u32) -> Option<Vec<u8>> {
    use std::io::Read;
    const MAX_ENVIRON_BYTES: usize = 1024 * 1024;
    if pid == 0 || pid > i32::MAX as u32 {
        return None;
    }
    let f = std::fs::File::open(format!("/proc/{pid}/environ")).ok()?;
    let mut raw = Vec::new();
    f.take((MAX_ENVIRON_BYTES + 1) as u64)
        .read_to_end(&mut raw)
        .ok()?;
    if raw.len() > MAX_ENVIRON_BYTES {
        let last_nul = raw[..MAX_ENVIRON_BYTES].iter().rposition(|&b| b == 0)?;
        raw.truncate(last_nul);
    }
    Some(raw)
}

fn parse_environ_entries<'a>(entries: impl Iterator<Item = &'a [u8]>) -> Vec<(String, String)> {
    entries
        .filter_map(|e| {
            let eq = e.iter().position(|&b| b == b'=')?;
            let k = std::str::from_utf8(&e[..eq]).ok()?;
            let v = std::str::from_utf8(&e[eq + 1..]).ok()?;
            Some((k.to_owned(), v.to_owned()))
        })
        .collect()
}

fn find_var<'a>(entries: impl Iterator<Item = &'a [u8]>, name: &str) -> Option<String> {
    entries.into_iter().find_map(|e| {
        let rest = e.strip_prefix(name.as_bytes())?.strip_prefix(b"=")?;
        Some(String::from_utf8_lossy(rest).into_owned())
    })
}

/// Verified live working directory snapshot for upload admission.
///
/// On Linux, opens `/proc/<pid>/cwd` directly as a directory descriptor so callers can verify
/// its `(dev, ino)` identity and refuse mismatches (such as a removed directory whose procfs
/// `readlink` renders ` (deleted)` matching another real directory).
pub struct LiveCwd {
    pub path: std::path::PathBuf,
    pub identity: Option<(std::os::fd::OwnedFd, u64, u64)>,
}

/// Outcome of querying a process's live working directory for upload admission.
pub enum LiveCwdLookup {
    /// Authoritative live working directory (with pinned FD + `(dev, ino)` identity on Linux).
    Resolved(LiveCwd),
    /// The OS supports authoritative live lookup for this PID, but the lookup failed (e.g.
    /// inaccessible `/proc/<pid>/cwd` or exited process). Callers must not fall back to a stale
    /// reported CWD for a new batch.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    Failed,
    /// Live lookup is not available on this platform or for an unknown PID.
    Unavailable,
}

/// Byte-preserving working directory of `pid`. Unlike [`cwd`], returns the exact OS path
/// bytes without lossy UTF-8 replacement so filesystem operations never open a mismatched
/// directory.
#[cfg(target_os = "linux")]
pub fn cwd_path(pid: u32) -> Option<std::path::PathBuf> {
    std::fs::read_link(format!("/proc/{pid}/cwd")).ok()
}

/// Opens `/proc/<pid>/cwd` directly with `O_PATH | O_DIRECTORY` (so read permission on the
/// directory is not required) and returns its pathname together with its open descriptor and
/// `(dev, ino)` identity for upload admission.
#[cfg(target_os = "linux")]
pub fn live_cwd(pid: u32) -> LiveCwdLookup {
    use std::ffi::CString;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

    let link = format!("/proc/{pid}/cwd");
    let Ok(c_link) = CString::new(link.as_bytes()) else {
        return LiveCwdLookup::Failed;
    };
    let fd = unsafe {
        libc::open(
            c_link.as_ptr(),
            libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return LiveCwdLookup::Failed;
    }
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(owned.as_raw_fd(), &mut st) } != 0
        || (st.st_mode & libc::S_IFMT) != libc::S_IFDIR
    {
        return LiveCwdLookup::Failed;
    }
    // Resolve the pathname through `/proc/self/fd/<fd>` so it corresponds to the exact directory
    // descriptor just opened rather than racing a second lookup of `/proc/<pid>/cwd`.
    let Ok(path) = std::fs::read_link(format!("/proc/self/fd/{}", owned.as_raw_fd()))
        .or_else(|_| std::fs::read_link(&link))
    else {
        return LiveCwdLookup::Failed;
    };
    #[allow(clippy::unnecessary_cast)]
    let id = (st.st_dev as u64, st.st_ino as u64);
    LiveCwdLookup::Resolved(LiveCwd {
        path,
        identity: Some((owned, id.0, id.1)),
    })
}

#[cfg(target_os = "linux")]
pub fn cwd(pid: u32) -> Option<String> {
    cwd_path(pid).map(|p| p.display().to_string())
}

#[cfg(target_os = "macos")]
fn name(pid: u32) -> Option<String> {
    let mut buf = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    let n = unsafe { libc::proc_pidpath(pid as i32, buf.as_mut_ptr().cast(), buf.len() as u32) };
    if n <= 0 {
        return None;
    }
    buf.truncate(n as usize);
    let path = String::from_utf8_lossy(&buf).into_owned();
    Some(basename(&path).to_owned())
}

#[cfg(target_os = "macos")]
fn argv(pid: u32) -> Option<Vec<String>> {
    let (argc, strings) = procargs(pid)?;
    Some(
        strings
            .split(|&b| b == 0)
            .take(argc)
            .map(|s| String::from_utf8_lossy(s).into_owned())
            .collect(),
    )
}

/// `name` in the environment `pid` was started with (not what it changed since).
#[cfg(target_os = "macos")]
pub fn env_var(pid: u32, name: &str) -> Option<String> {
    let (argc, strings) = procargs(pid)?;
    find_var(strings.split(|&b| b == 0).skip(argc), name)
}

/// All `(name, value)` pairs in the environment `pid` was started with.
#[cfg(target_os = "macos")]
pub fn env_vars(pid: u32) -> Option<Vec<(String, String)>> {
    let (argc, strings) = procargs(pid)?;
    Some(parse_environ_entries(strings.split(|&b| b == 0).skip(argc)))
}

#[cfg(target_os = "macos")]
const MAX_PROCARGS_BYTES: usize = 16 * 1024 * 1024;

#[cfg(target_os = "macos")]
fn fetch_procargs_with(
    initial_size: usize,
    mut read_once: impl FnMut(&mut [u8]) -> Result<usize, Option<i32>>,
) -> Option<Vec<u8>> {
    let mut cap = initial_size
        .saturating_add(1024)
        .clamp(4096, MAX_PROCARGS_BYTES);
    let mut buf = Vec::new();
    let mut ok = false;
    for _ in 0..4 {
        buf.resize(cap, 0);
        match read_once(&mut buf) {
            Ok(got) if got < cap => {
                buf.truncate(got);
                ok = true;
                break;
            }
            Ok(_) | Err(Some(libc::ENOMEM)) => {
                if cap >= MAX_PROCARGS_BYTES {
                    return None;
                }
                cap = cap.saturating_mul(2).min(MAX_PROCARGS_BYTES);
            }
            Err(_) => return None,
        }
    }
    if !ok || buf.is_empty() {
        return None;
    }
    Some(buf)
}

/// argc, and the NUL-separated argv then environment of `pid`.
#[cfg(target_os = "macos")]
fn procargs(pid: u32) -> Option<(usize, Vec<u8>)> {
    if pid == 0 || pid > i32::MAX as u32 {
        return None;
    }
    // KERN_PROCARGS2: argc (i32), exec path, NUL padding, argv..., env...
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid as libc::c_int];
    let mut size: libc::size_t = 0;
    unsafe {
        if libc::sysctl(
            mib.as_mut_ptr(),
            3,
            std::ptr::null_mut(),
            &mut size,
            std::ptr::null_mut(),
            0,
        ) != 0
        {
            return None;
        }
    }
    let buf = fetch_procargs_with(size, |buf| {
        let mut got = buf.len();
        let rc = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                3,
                buf.as_mut_ptr().cast(),
                &mut got,
                std::ptr::null_mut(),
                0,
            )
        };
        if rc == 0 {
            Ok(got)
        } else {
            Err(std::io::Error::last_os_error().raw_os_error())
        }
    })?;
    if buf.len() < 4 {
        return None;
    }
    let argc = usize::try_from(i32::from_ne_bytes(buf[..4].try_into().ok()?)).ok()?;
    let mut rest = &buf[4..];
    // Skip exec path.
    let end = rest.iter().position(|&b| b == 0)?;
    rest = &rest[end..];
    // Skip NUL padding.
    let start = rest.iter().position(|&b| b != 0)?;
    rest = &rest[start..];
    Some((argc, rest.to_vec()))
}

/// Byte-preserving working directory of `pid`. Unlike [`cwd`], returns the exact OS path
/// bytes without lossy UTF-8 replacement so filesystem operations never open a mismatched
/// directory.
#[cfg(target_os = "macos")]
pub fn cwd_path(pid: u32) -> Option<std::path::PathBuf> {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;

    let mut info: libc::proc_vnodepathinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_vnodepathinfo>() as i32;
    let n = unsafe {
        libc::proc_pidinfo(
            pid as i32,
            libc::PROC_PIDVNODEPATHINFO,
            0,
            (&mut info as *mut libc::proc_vnodepathinfo).cast(),
            size,
        )
    };
    if n != size {
        return None;
    }
    let path = &info.pvi_cdir.vip_path;
    // libc models `char[MAXPATHLEN]` as nested arrays; flatten it.
    let bytes: Vec<u8> = path
        .iter()
        .flatten()
        .take_while(|&&c| c != 0)
        .map(|&c| c as u8)
        .collect();
    if bytes.is_empty() {
        return None;
    }
    Some(std::path::PathBuf::from(OsString::from_vec(bytes)))
}

#[cfg(target_os = "macos")]
pub fn live_cwd(pid: u32) -> LiveCwdLookup {
    match cwd_path(pid) {
        Some(path) => LiveCwdLookup::Resolved(LiveCwd {
            path,
            identity: None,
        }),
        None => LiveCwdLookup::Unavailable,
    }
}

#[cfg(target_os = "macos")]
pub fn cwd(pid: u32) -> Option<String> {
    use std::os::unix::ffi::OsStrExt;
    cwd_path(pid).map(|p| String::from_utf8_lossy(p.as_os_str().as_bytes()).into_owned())
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn name(_pid: u32) -> Option<String> {
    None
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn argv(_pid: u32) -> Option<Vec<String>> {
    None
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn cwd_path(_pid: u32) -> Option<std::path::PathBuf> {
    None
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn live_cwd(_pid: u32) -> LiveCwdLookup {
    LiveCwdLookup::Unavailable
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn cwd(_pid: u32) -> Option<String> {
    None
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn env_var(_pid: u32, _name: &str) -> Option<String> {
    let _ = find_var;
    None
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn env_vars(_pid: u32) -> Option<Vec<(String, String)>> {
    let _ = parse_environ_entries;
    None
}

/// Shells whose presence in the foreground means "nothing is running".
pub fn is_shell(name: &str) -> bool {
    is_shell_program(name) || name.trim_start_matches('-') == "login"
}

/// Shell programs by executable name (`login` is not one): the one list both foreground
/// detection and program resume use.
pub fn is_shell_program(name: &str) -> bool {
    matches!(
        name.trim_start_matches('-'),
        "zsh"
            | "bash"
            | "fish"
            | "sh"
            | "ash"
            | "dash"
            | "ksh"
            | "mksh"
            | "oksh"
            | "pdksh"
            | "yash"
            | "tcsh"
            | "csh"
            | "nu"
            | "xonsh"
            | "elvish"
    )
}

/// A directory made atomically, private to the test (mode 0700), removed when dropped.
#[cfg(test)]
struct PrivateDir(std::path::PathBuf);

#[cfg(test)]
impl PrivateDir {
    fn new() -> Self {
        use std::os::unix::ffi::OsStrExt;
        let template = std::env::temp_dir().join("thurm-test-XXXXXX");
        let mut buf = std::ffi::CString::new(template.as_os_str().as_bytes())
            .unwrap()
            .into_bytes_with_nul();
        let made = unsafe { libc::mkdtemp(buf.as_mut_ptr().cast()) };
        assert!(!made.is_null(), "{}", std::io::Error::last_os_error());
        buf.pop();
        Self(std::path::PathBuf::from(std::ffi::OsString::from(
            std::ffi::OsStr::from_bytes(&buf),
        )))
    }

    fn path(&self) -> &std::path::Path {
        &self.0
    }
}

#[cfg(test)]
impl Drop for PrivateDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn own_process() {
        let me = std::process::id();
        let info = process_info(me).expect("self info");
        assert!(!info.name.is_empty());
        assert!(!info.argv.is_empty());
        assert!(cwd(me).is_some());
        let birth = process_birth(me).expect("self process birth");
        assert_eq!(process_birth(me), Some(birth));
        assert!(process_birth(u32::MAX).is_none());
        assert_eq!(parent(me), Some(unsafe { libc::getppid() } as u32));
        assert!(parent(u32::MAX).is_none());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn process_uids_reads_own_and_root_processes_via_sysctl() {
        let me = std::process::id();
        let expected = unsafe { (libc::getuid(), libc::geteuid()) };
        assert_eq!(process_uids(me), Some(expected));
        // PID 1 (launchd) is root-owned; sysctl(KERN_PROC_PID) succeeds even for unprivileged callers.
        assert_eq!(process_uids(1), Some((0, 0)));
        assert_eq!(process_uids(0), None);
        assert_eq!(process_uids(u32::MAX), None);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn procargs_retries_truncation_and_fails_closed_on_enomem_or_cap() {
        // Headroom: size=4096 starts with 5120 bytes rather than exact 4096.
        let mut caps = Vec::new();
        let out = fetch_procargs_with(4096, |buf| {
            caps.push(buf.len());
            if caps.len() == 1 {
                // Simulate KERN_PROCARGS2 silent truncation (rc == 0, got == cap).
                Ok(buf.len())
            } else {
                buf[..5].copy_from_slice(b"hello");
                Ok(5)
            }
        });
        assert_eq!(caps, vec![5120, 10240]);
        assert_eq!(out.as_deref(), Some(b"hello".as_slice()));

        // Exhausting 4 ENOMEM retries must fail closed (None), not parse a zeroed buffer.
        let mut attempts = 0usize;
        let out = fetch_procargs_with(1024, |buf| {
            attempts += 1;
            buf.fill(0xAA);
            Err(Some(libc::ENOMEM))
        });
        assert_eq!(attempts, 4);
        assert_eq!(out, None);

        // Hitting MAX_PROCARGS_BYTES while still truncated returns None immediately.
        let mut caps = Vec::new();
        let out = fetch_procargs_with(MAX_PROCARGS_BYTES, |buf| {
            caps.push(buf.len());
            Ok(buf.len())
        });
        assert_eq!(caps, vec![MAX_PROCARGS_BYTES]);
        assert_eq!(out, None);

        // Live process procargs succeeds cleanly.
        let (argc, strings) = procargs(std::process::id()).expect("self procargs");
        assert!(argc >= 1);
        assert!(!strings.is_empty());
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn children_and_job() {
        let mut child =
            crate::pty::spawn_locked(std::process::Command::new("sleep").arg("30")).unwrap();
        let kids = children(std::process::id());
        let _ = child.kill();
        let _ = child.wait();
        assert!(kids.contains(&child.id()), "{kids:?}");
        assert!(!kids.contains(&0), "{kids:?}");
        let me = job(std::process::id()).expect("own job");
        assert_eq!(me.pgrp, unsafe { libc::getpgrp() } as u32);
        assert!(job(u32::MAX).is_none());
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn stdin_device() {
        use std::os::unix::fs::MetadataExt;
        let device = |stdin: std::process::Stdio| {
            let mut child = crate::pty::spawn_locked(
                std::process::Command::new("sleep").arg("30").stdin(stdin),
            )
            .unwrap();
            let device = stdin_tty(child.id());
            let _ = child.kill();
            let _ = child.wait();
            device
        };
        let null = std::fs::metadata("/dev/null").unwrap().rdev();
        assert_eq!(device(std::process::Stdio::null()), Some(null));
        // A terminal's, as its own `stat` gives it.
        let (master, slave) = crate::pty::open_pty_pair(None).unwrap();
        let slave = std::fs::File::from(slave);
        let terminal = slave.metadata().unwrap().rdev();
        assert_eq!(device(slave.into()), Some(terminal));
        drop(master);
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn stderr_device() {
        use std::os::unix::fs::MetadataExt;
        let is_tty = |stderr: std::process::Stdio| {
            let mut child = crate::pty::spawn_locked(
                std::process::Command::new("sleep").arg("30").stderr(stderr),
            )
            .unwrap();
            let result = stderr_is_tty(child.id());
            let _ = child.kill();
            let _ = child.wait();
            result
        };
        // `/dev/null` is a character device, not a terminal.
        assert!(!is_tty(std::process::Stdio::null()));
        // A pipe is not a terminal.
        assert!(!is_tty(std::process::Stdio::piped()));
        // A regular file on stderr (created inside a private temp dir) is not a terminal.
        let dir = PrivateDir::new();
        let log_file = std::fs::File::create_new(dir.path().join("stderr.log")).unwrap();
        assert!(!is_tty(log_file.into()));
        // A terminal (including a second PTY different from stdin's PTY) is recognized as a TTY.
        let (master1, slave1) = crate::pty::open_pty_pair(None).unwrap();
        let (master2, slave2) = crate::pty::open_pty_pair(None).unwrap();
        let slave1 = std::fs::File::from(slave1);
        let slave2 = std::fs::File::from(slave2);
        let tty1 = slave1.metadata().unwrap().rdev();
        let tty2 = slave2.metadata().unwrap().rdev();
        assert_ne!(tty1, tty2);
        let mut child = crate::pty::spawn_locked(
            std::process::Command::new("sleep")
                .arg("30")
                .stdin(slave1)
                .stderr(slave2),
        )
        .unwrap();
        let got_stdin = stdin_tty(child.id());
        let got_stderr_tty = stderr_is_tty(child.id());
        let _ = child.kill();
        let _ = child.wait();
        assert_eq!(got_stdin, Some(tty1));
        assert!(got_stderr_tty);
        drop((master1, master2));

        #[cfg(target_os = "macos")]
        {
            assert!(is_macos_tty_path(b"/dev/ttys020"));
            assert!(is_macos_tty_path(b"/dev/tty"));
            assert!(is_macos_tty_path(b"/dev/ttyp0"));
            assert!(is_macos_tty_path(b"/dev/console"));
            assert!(is_macos_tty_path(b"/dev/cu.usbserial-1"));
            assert!(!is_macos_tty_path(b"/dev/null"));
            assert!(!is_macos_tty_path(b"/dev/zero"));
            assert!(!is_macos_tty_path(b"/dev/ptmx"));
            assert!(!is_macos_tty_path(b"/dev/ptyp0"));
            assert!(!is_macos_tty_path(b""));
        }
        #[cfg(target_os = "linux")]
        {
            #[allow(clippy::unnecessary_cast)]
            let mkdev = |maj: libc::c_uint, min: libc::c_uint| libc::makedev(maj, min) as u64;
            assert!(is_linux_tty_device(mkdev(136, 3), Some(b"/dev/pts/3")));
            assert!(is_linux_tty_device(mkdev(5, 0), Some(b"/dev/tty")));
            assert!(is_linux_tty_device(mkdev(5, 1), Some(b"/dev/console")));
            assert!(is_linux_tty_device(mkdev(4, 0), Some(b"/dev/tty0")));
            assert!(is_linux_tty_device(mkdev(229, 0), Some(b"/dev/hvc0")));
            assert!(is_linux_tty_device(mkdev(229, 0), None));
            assert!(is_linux_tty_device(mkdev(188, 0), Some(b"/dev/ttyUSB0")));
            assert!(!is_linux_tty_device(mkdev(1, 3), Some(b"/dev/null")));
            assert!(!is_linux_tty_device(mkdev(1, 5), Some(b"/dev/zero")));
            assert!(!is_linux_tty_device(mkdev(5, 2), Some(b"/dev/ptmx")));
        }
    }

    /// pid, ppid, name, job, stdin.
    type Row = (u32, u32, &'static str, Option<Job>, Option<u64>);

    /// A process table.
    struct Table(Vec<Row>);

    impl Procs for Table {
        fn name(&self, pid: u32) -> Option<String> {
            self.0.iter().find(|p| p.0 == pid).map(|p| p.2.to_owned())
        }
        fn argv(&self, pid: u32) -> Option<Vec<String>> {
            self.name(pid).map(|n| vec![n])
        }
        fn job(&self, pid: u32) -> Option<Job> {
            self.0.iter().find(|p| p.0 == pid)?.3
        }
        fn children(&self, pid: u32) -> Vec<u32> {
            self.0.iter().filter(|p| p.1 == pid).map(|p| p.0).collect()
        }
        fn stdin(&self, pid: u32) -> Option<u64> {
            self.0.iter().find(|p| p.0 == pid)?.4
        }
        fn dev_tty(&self) -> Option<u64> {
            Some(DEV_TTY)
        }
    }

    struct ArgvTable {
        inner: Table,
        argvs: Vec<(u32, Vec<&'static str>)>,
        stderrs: Vec<(u32, Option<u64>)>,
    }

    impl Procs for ArgvTable {
        fn name(&self, pid: u32) -> Option<String> {
            self.inner.name(pid)
        }
        fn argv(&self, pid: u32) -> Option<Vec<String>> {
            if let Some((_, a)) = self.argvs.iter().find(|(p, _)| *p == pid) {
                return Some(a.iter().map(|s| (*s).to_owned()).collect());
            }
            self.inner.argv(pid)
        }
        fn job(&self, pid: u32) -> Option<Job> {
            self.inner.job(pid)
        }
        fn children(&self, pid: u32) -> Vec<u32> {
            self.inner.children(pid)
        }
        fn stdin(&self, pid: u32) -> Option<u64> {
            self.inner.stdin(pid)
        }
        fn stderr_is_tty(&self, pid: u32) -> bool {
            if let Some((_, err)) = self.stderrs.iter().find(|(p, _)| *p == pid) {
                return err.is_some_and(|dev| dev != DEV_NULL);
            }
            self.inner.stderr_is_tty(pid)
        }
        fn dev_tty(&self) -> Option<u64> {
            self.inner.dev_tty()
        }
    }

    /// The pane's terminal, one a proxy (or anything else) opened, `/dev/tty`, and `/dev/null`.
    const PANE: u64 = 6;
    const INNER: u64 = 7;
    const DEV_TTY: u64 = 2;
    const DEV_NULL: u64 = 99;

    fn on(pgrp: u32, tty: u64, tpgid: u32) -> Option<Job> {
        Some(Job {
            pgrp,
            tty: Some(tty),
            tpgid: Some(tpgid),
        })
    }

    #[test]
    fn atuin_behind_login_relays_its_terminal() {
        let table = |front: u32| {
            Table(vec![
                // login(1) runs as root: nothing to read but its name.
                (100, 1, "login", None, None),
                // `exec atuin pty-proxy … </dev/tty`.
                (101, 100, "atuin", on(100, PANE, 100), Some(DEV_TTY)),
                (102, 101, "fish", on(102, INNER, front), Some(INNER)),
                (103, 102, "claude", on(103, INNER, front), Some(INNER)),
            ])
        };
        assert_eq!(behind_proxy_in(100, &table(103)), 103);
        assert_eq!(behind_proxy_in(100, &table(102)), 102);
        // Active CWD resolution follows login + proxy to the inner shell (`fish`),
        // never to the foreground job (`claude`) even when `claude` is in front.
        assert_eq!(cwd_pid_in(Some(100), Some(100), &table(103)), Some(102));
        assert_eq!(cwd_pid_in(Some(100), Some(100), &table(102)), Some(102));
    }

    #[test]
    fn cwd_pid_keeps_shell_over_foreground_job_and_supports_command_panes() {
        // Shell running a foreground job in its own process group keeps the shell PID.
        let shell_with_job = Table(vec![
            (200, 1, "zsh", on(200, PANE, 201), Some(PANE)),
            (201, 200, "python3", on(201, PANE, 201), Some(PANE)),
        ]);
        assert_eq!(
            cwd_pid_in(Some(200), Some(201), &shell_with_job),
            Some(200)
        );

        // Login spawning a user shell that runs a foreground job resolves to the user shell.
        let login_shell_with_job = Table(vec![
            (210, 1, "login", None, None),
            (211, 210, "zsh", on(211, PANE, 212), Some(PANE)),
            (212, 211, "cat", on(212, PANE, 212), Some(PANE)),
        ]);
        assert_eq!(
            cwd_pid_in(Some(210), Some(212), &login_shell_with_job),
            Some(211)
        );

        // Interactive PTY proxy in its own foreground group resolves to the inner shell, not its job.
        let interactive_proxy = Table(vec![
            (220, 1, "zsh", on(220, PANE, 221), Some(PANE)),
            (221, 220, "script", on(221, PANE, 221), Some(PANE)),
            (222, 221, "bash", on(222, INNER, 223), Some(INNER)),
            (223, 222, "vim", on(223, INNER, 223), Some(INNER)),
        ]);
        assert_eq!(
            cwd_pid_in(Some(220), Some(221), &interactive_proxy),
            Some(222)
        );

        // Two nested `script` proxies in distinct foreground groups resolve to the innermost
        // shell even while that shell runs an ordinary foreground job.
        const INNER2: u64 = 8;
        let nested_proxies = Table(vec![
            (240, 1, "zsh", on(240, PANE, 241), Some(PANE)),
            (241, 240, "script", on(241, PANE, 241), Some(PANE)),
            (242, 241, "bash", on(242, INNER, 243), Some(INNER)),
            (243, 242, "script", on(243, INNER, 243), Some(INNER)),
            (244, 243, "fish", on(244, INNER2, 245), Some(INNER2)),
            (245, 244, "vim", on(245, INNER2, 245), Some(INNER2)),
        ]);
        assert_eq!(
            cwd_pid_in(Some(240), Some(241), &nested_proxies),
            Some(244)
        );

        // Nested interactive child shell on the pane TTY supplies its CWD (both at its prompt
        // and while hosting an ordinary foreground job).
        let nested_shell_prompt = Table(vec![
            (250, 1, "zsh", on(250, PANE, 251), Some(PANE)),
            (251, 250, "bash", on(251, PANE, 251), Some(PANE)),
        ]);
        assert_eq!(
            cwd_pid_in(Some(250), Some(251), &nested_shell_prompt),
            Some(251)
        );

        let nested_shell_with_job = Table(vec![
            (260, 1, "zsh", on(260, PANE, 262), Some(PANE)),
            (261, 260, "bash", on(261, PANE, 262), Some(PANE)),
            (262, 261, "vim", on(262, PANE, 262), Some(PANE)),
        ]);
        assert_eq!(
            cwd_pid_in(Some(260), Some(262), &nested_shell_with_job),
            Some(261)
        );

        // Non-interactive foreground shell scripts (`sh script.sh`, `sh -c ...`) and shells
        // without the pane's TTY on stdin do NOT override the outer shell's CWD.
        let noninteractive_script = ArgvTable {
            inner: Table(vec![
                (270, 1, "zsh", on(270, PANE, 271), Some(PANE)),
                (271, 270, "sh", on(271, PANE, 271), Some(PANE)),
            ]),
            argvs: vec![(271, vec!["/bin/sh", "/tmp/fg_job.sh"])],
            stderrs: vec![],
        };
        assert_eq!(
            cwd_pid_in(Some(270), Some(271), &noninteractive_script),
            Some(270)
        );

        let noninteractive_cmd = ArgvTable {
            inner: Table(vec![
                (280, 1, "zsh", on(280, PANE, 281), Some(PANE)),
                (281, 280, "bash", on(281, PANE, 281), Some(PANE)),
            ]),
            argvs: vec![(281, vec!["bash", "-c", "cd /tmp && sleep 10"])],
            stderrs: vec![],
        };
        assert_eq!(
            cwd_pid_in(Some(280), Some(281), &noninteractive_cmd),
            Some(280)
        );

        // Nested `bash -O extglob`, `bash +O extglob`, and clustered `bash -Oi extglob` consume
        // their option-name operand and run interactively on the pane terminal, supplying the CWD.
        let bash_shopt = ArgvTable {
            inner: Table(vec![
                (282, 1, "zsh", on(282, PANE, 283), Some(PANE)),
                (283, 282, "bash", on(283, PANE, 283), Some(PANE)),
            ]),
            argvs: vec![(283, vec!["bash", "-O", "extglob"])],
            stderrs: vec![(283, Some(PANE))],
        };
        assert_eq!(cwd_pid_in(Some(282), Some(283), &bash_shopt), Some(283));

        let bash_clustered_shopt = ArgvTable {
            inner: Table(vec![
                (292, 1, "zsh", on(292, PANE, 293), Some(PANE)),
                (293, 292, "bash", on(293, PANE, 293), Some(PANE)),
            ]),
            argvs: vec![(293, vec!["bash", "-Oi", "extglob"])],
            stderrs: vec![(293, Some(PANE))],
        };
        assert_eq!(
            cwd_pid_in(Some(292), Some(293), &bash_clustered_shopt),
            Some(293)
        );

        // Bash treats `+c` the same as `-c` even when combined with `-s`, so it runs the command
        // string non-interactively and MUST NOT override the outer shell's CWD.
        let bash_plus_c = ArgvTable {
            inner: Table(vec![
                (294, 1, "zsh", on(294, PANE, 295), Some(PANE)),
                (295, 294, "bash", on(295, PANE, 295), Some(PANE)),
            ]),
            argvs: vec![(295, vec!["bash", "-s", "+c", "cd /tmp && sleep 10"])],
            stderrs: vec![(295, Some(PANE))],
        };
        assert_eq!(cwd_pid_in(Some(294), Some(295), &bash_plus_c), Some(294));

        // Nested `bash -s` with stdin and stderr on the pane terminal runs interactively
        // (even with positional operands, which are `$1`, not a script file).
        let bash_dash_s = ArgvTable {
            inner: Table(vec![
                (284, 1, "zsh", on(284, PANE, 285), Some(PANE)),
                (285, 284, "bash", on(285, PANE, 285), Some(PANE)),
            ]),
            argvs: vec![(285, vec!["bash", "-s", "arg1"])],
            stderrs: vec![(285, Some(PANE))],
        };
        assert_eq!(cwd_pid_in(Some(284), Some(285), &bash_dash_s), Some(285));

        // Implicitly interactive Bash with pane stdin and stderr on a DIFFERENT open PTY still
        // starts interactively (`isatty(0) && isatty(2)`) and supplies the active CWD.
        let bash_other_pty_stderr = ArgvTable {
            inner: Table(vec![
                (296, 1, "zsh", on(296, PANE, 297), Some(PANE)),
                (297, 296, "bash", on(297, PANE, 297), Some(PANE)),
            ]),
            argvs: vec![(297, vec!["bash"])],
            stderrs: vec![(297, Some(INNER))],
        };
        assert_eq!(
            cwd_pid_in(Some(296), Some(297), &bash_other_pty_stderr),
            Some(297)
        );

        // Implicitly interactive Bash with pane stdin and `/dev/null` on stderr (a non-terminal
        // character device) starts non-interactively and MUST NOT override the outer shell's CWD.
        let bash_dev_null_stderr = ArgvTable {
            inner: Table(vec![
                (298, 1, "zsh", on(298, PANE, 299), Some(PANE)),
                (299, 298, "bash", on(299, PANE, 299), Some(PANE)),
            ]),
            argvs: vec![(299, vec!["bash"])],
            stderrs: vec![(299, Some(DEV_NULL))],
        };
        assert_eq!(
            cwd_pid_in(Some(298), Some(299), &bash_dev_null_stderr),
            Some(298)
        );

        // Implicitly interactive Bash with pane stdin but redirected file stderr starts
        // non-interactively and MUST NOT override the outer shell's CWD; explicit `-i` still does.
        let bash_redirected_stderr = ArgvTable {
            inner: Table(vec![
                (286, 1, "zsh", on(286, PANE, 287), Some(PANE)),
                (287, 286, "bash", on(287, PANE, 287), Some(PANE)),
            ]),
            argvs: vec![(287, vec!["bash"])],
            stderrs: vec![(287, None)],
        };
        assert_eq!(
            cwd_pid_in(Some(286), Some(287), &bash_redirected_stderr),
            Some(286)
        );

        let bash_explicit_i_redirected_stderr = ArgvTable {
            inner: Table(vec![
                (288, 1, "zsh", on(288, PANE, 289), Some(PANE)),
                (289, 288, "bash", on(289, PANE, 289), Some(PANE)),
            ]),
            argvs: vec![(289, vec!["bash", "-i"])],
            stderrs: vec![(289, None)],
        };
        assert_eq!(
            cwd_pid_in(Some(288), Some(289), &bash_explicit_i_redirected_stderr),
            Some(289)
        );

        let piped_shell = Table(vec![
            (290, 1, "zsh", on(290, PANE, 291), Some(PANE)),
            (291, 290, "bash", on(291, PANE, 291), None),
        ]);
        assert_eq!(cwd_pid_in(Some(290), Some(291), &piped_shell), Some(290));

        // Deliberate non-shell command pane retains its own PID.
        let command_pane = Table(vec![(230, 1, "cat", on(230, PANE, 230), Some(PANE))]);
        assert_eq!(cwd_pid_in(Some(230), Some(230), &command_pane), Some(230));
    }

    #[test]
    fn interactive_shell_argv_distinguishes_prompts_from_scripts() {
        let mk = |items: &[&str]| items.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        assert_eq!(
            classify_shell_argv("bash", &mk(&["bash"])),
            ShellInteractivity::Implicit
        );
        assert_eq!(
            classify_shell_argv("bash", &mk(&["bash", "--norc", "--noprofile", "-i"])),
            ShellInteractivity::Explicit
        );
        assert_eq!(
            classify_shell_argv("zsh", &mk(&["-zsh", "-f"])),
            ShellInteractivity::Implicit
        );
        assert_eq!(
            classify_shell_argv("fish", &mk(&["fish", "-C", "cd /tmp"])),
            ShellInteractivity::Implicit
        );
        assert_eq!(
            classify_shell_argv("bash", &mk(&["bash", "-o", "pipefail"])),
            ShellInteractivity::Implicit
        );
        assert_eq!(
            classify_shell_argv("bash", &mk(&["bash", "-O", "extglob"])),
            ShellInteractivity::Implicit
        );
        assert_eq!(
            classify_shell_argv("bash", &mk(&["bash", "+O", "extglob"])),
            ShellInteractivity::Implicit
        );
        assert_eq!(
            classify_shell_argv("bash", &mk(&["bash", "-Oi", "extglob"])),
            ShellInteractivity::Explicit
        );
        assert_eq!(
            classify_shell_argv("bash", &mk(&["bash", "-Of", "extglob"])),
            ShellInteractivity::Implicit
        );
        assert_eq!(
            classify_shell_argv("bash", &mk(&["bash", "-oO", "pipefail", "extglob"])),
            ShellInteractivity::Implicit
        );
        assert_eq!(
            classify_shell_argv("bash", &mk(&["bash", "-Oi", "extglob", "/tmp/script.sh"])),
            ShellInteractivity::NonInteractive
        );
        // `-O` does not consume a following positional argument for non-Bash shells.
        assert_eq!(
            classify_shell_argv("zsh", &mk(&["zsh", "-O", "/tmp/script.zsh"])),
            ShellInteractivity::NonInteractive
        );
        assert_eq!(
            classify_shell_argv("bash", &mk(&["bash", "-s"])),
            ShellInteractivity::Implicit
        );
        assert_eq!(
            classify_shell_argv("bash", &mk(&["bash", "-s", "arg1", "arg2"])),
            ShellInteractivity::Implicit
        );
        assert_eq!(
            classify_shell_argv("bash", &mk(&["bash", "-s", "--", "arg1"])),
            ShellInteractivity::Implicit
        );
        assert_eq!(
            classify_shell_argv("bash", &mk(&["bash", "-s", "+c", "cd /tmp && sleep 1"])),
            ShellInteractivity::NonInteractive
        );
        assert_eq!(
            classify_shell_argv("bash", &mk(&["bash", "+c", "echo hi"])),
            ShellInteractivity::NonInteractive
        );
        assert_eq!(
            classify_shell_argv("sh", &mk(&["/bin/sh", "/tmp/job.sh"])),
            ShellInteractivity::NonInteractive
        );
        assert_eq!(
            classify_shell_argv("bash", &mk(&["bash", "-c", "cd /tmp && sleep 1"])),
            ShellInteractivity::NonInteractive
        );
        assert_eq!(
            classify_shell_argv("bash", &mk(&["bash", "-ic", "echo hi"])),
            ShellInteractivity::NonInteractive
        );
        assert_eq!(
            classify_shell_argv("fish", &mk(&["fish", "--command", "echo hi"])),
            ShellInteractivity::NonInteractive
        );
        assert_eq!(
            classify_shell_argv("sh", &mk(&["sh", "-s"])),
            ShellInteractivity::NonInteractive
        );
        assert_eq!(
            classify_shell_argv("sh", &mk(&["sh", "-is"])),
            ShellInteractivity::Explicit
        );
        assert_eq!(
            classify_shell_argv("python3", &mk(&["python3"])),
            ShellInteractivity::NonInteractive
        );
    }

    #[test]
    fn a_shell_child_on_its_own_terminal_is_not_in_front() {
        let table = Table(vec![
            (200, 1, "fish", on(200, PANE, 200), Some(PANE)),
            // Started in a session of its own, with a terminal of its own (no proxy).
            (201, 200, "server", on(201, INNER, 201), None),
        ]);
        assert_eq!(behind_proxy_in(200, &table), 200);
    }

    #[test]
    fn a_proxy_without_the_panes_input_is_not_in_front() {
        // A shell without job control, at its prompt, with `script` running in its group.
        let table = |input: Option<u64>| {
            Table(vec![
                (300, 1, "sh", on(300, PANE, 300), Some(PANE)),
                (301, 300, "script", on(300, PANE, 300), input),
                (302, 301, "claude", on(302, INNER, 302), Some(INNER)),
            ])
        };
        // In the background, its input elsewhere (a pipe, /dev/null).
        assert_eq!(behind_proxy_in(300, &table(None)), 300);
        assert_eq!(behind_proxy_in(300, &table(Some(INNER + 1))), 300);
        // Relaying the pane.
        assert_eq!(behind_proxy_in(300, &table(Some(PANE))), 302);
    }

    #[test]
    fn a_program_with_a_terminal_inside_is_in_front() {
        let table = Table(vec![
            (400, 1, "nvim", on(400, PANE, 400), Some(PANE)),
            (401, 400, "fish", on(401, INNER, 401), Some(INNER)),
        ]);
        assert_eq!(behind_proxy_in(400, &table), 400);
    }

    #[test]
    fn inner_foreground_skips_stdin_syscall_for_non_proxy_shell() {
        struct CountingProcs {
            inner: Table,
            stdin_calls: std::cell::Cell<usize>,
        }
        impl Procs for CountingProcs {
            fn name(&self, pid: u32) -> Option<String> {
                self.inner.name(pid)
            }
            fn argv(&self, pid: u32) -> Option<Vec<String>> {
                self.inner.argv(pid)
            }
            fn job(&self, pid: u32) -> Option<Job> {
                self.inner.job(pid)
            }
            fn children(&self, pid: u32) -> Vec<u32> {
                self.inner.children(pid)
            }
            fn stdin(&self, pid: u32) -> Option<u64> {
                self.stdin_calls.set(self.stdin_calls.get() + 1);
                self.inner.stdin(pid)
            }
            fn dev_tty(&self) -> Option<u64> {
                self.inner.dev_tty()
            }
        }
        let procs = CountingProcs {
            inner: Table(vec![
                (500, 1, "zsh", on(500, PANE, 500), Some(PANE)),
                (501, 500, "vim", on(501, PANE, 501), Some(PANE)),
            ]),
            stdin_calls: std::cell::Cell::new(0),
        };
        assert_eq!(behind_proxy_in(500, &procs), 500);
        assert_eq!(
            procs.stdin_calls.get(),
            0,
            "non-proxy shells must not inspect stdin fd"
        );
    }
}

/// (pid, ppid, command line).
pub type ProcRow = (u32, u32, String);

fn is_disallowed_label_char(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{2028}' | '\u{2029}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
        )
}

/// Escape terminal control characters and formatting/line-separator controls in process display
/// labels while leaving printable ASCII and Unicode intact.
pub fn sanitize_process_label(s: &str) -> String {
    if !s.chars().any(is_disallowed_label_char) {
        return s.to_owned();
    }
    use std::fmt::Write;
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if !is_disallowed_label_char(c) {
            out.push(c);
            continue;
        }
        match c {
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) <= 0x7f => {
                let _ = write!(out, "\\x{:02x}", c as u32);
            }
            c => {
                let _ = write!(out, "\\u{{{:04x}}}", c as u32);
            }
        }
    }
    out
}

/// Full command line (`argv` joined by spaces, with terminal control characters escaped) of
/// `pid`, used on macOS to enrich matched rows from [`process_table`] without running
/// `KERN_PROCARGS2` on every unrelated system process.
#[cfg(target_os = "macos")]
pub fn command_line(pid: u32) -> Option<String> {
    let args = argv(pid)?;
    if args.is_empty() {
        return None;
    }
    Some(sanitize_process_label(&args.join(" ")))
}

#[cfg(not(target_os = "macos"))]
pub fn command_line(_pid: u32) -> Option<String> {
    None
}

/// Every process on macOS via `sysctl(CTL_KERN, KERN_PROC, KERN_PROC_ALL)` (one atomic kernel
/// snapshot, no `/bin/ps` subprocess). Populates `(pid, ppid, comm)`; callers that display full
/// command lines enrich only matched PIDs with [`command_line`].
#[cfg(target_os = "macos")]
pub fn process_table() -> Vec<ProcRow> {
    const MAX_PROC_TABLE_BYTES: usize = 64 * 1024 * 1024;
    let mut mib = [libc::CTL_KERN, libc::KERN_PROC, libc::KERN_PROC_ALL];
    let mut size: libc::size_t = 0;
    unsafe {
        if libc::sysctl(
            mib.as_mut_ptr(),
            mib.len() as libc::c_uint,
            std::ptr::null_mut(),
            &mut size,
            std::ptr::null_mut(),
            0,
        ) != 0
            || size == 0
        {
            return Vec::new();
        }
    }
    let entry_size = std::mem::size_of::<KinfoProc>();
    let mut cap = size
        .saturating_add(size / 4)
        .saturating_add(entry_size * 64)
        .min(MAX_PROC_TABLE_BYTES);
    let mut buf: Vec<KinfoProc> = Vec::new();
    let mut got_bytes = 0usize;
    let mut ok = false;
    for _ in 0..4 {
        let cap_entries = (cap / entry_size).max(1);
        buf.resize_with(cap_entries, || unsafe { std::mem::zeroed() });
        let mut got = cap_entries * entry_size;
        let rc = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                mib.len() as libc::c_uint,
                buf.as_mut_ptr().cast(),
                &mut got,
                std::ptr::null_mut(),
                0,
            )
        };
        if rc == 0 {
            got_bytes = got;
            ok = true;
            break;
        }
        if std::io::Error::last_os_error().raw_os_error() == Some(libc::ENOMEM)
            && cap < MAX_PROC_TABLE_BYTES
        {
            cap = cap.saturating_mul(2).min(MAX_PROC_TABLE_BYTES);
            continue;
        }
        return Vec::new();
    }
    if !ok {
        return Vec::new();
    }
    let count = (got_bytes / entry_size).min(buf.len());
    let mut out = Vec::with_capacity(count);
    for kp in &buf[..count] {
        if kp.p_pid <= 0 {
            continue;
        }
        let comm_len = kp
            .p_comm
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(kp.p_comm.len());
        let comm = sanitize_process_label(&String::from_utf8_lossy(&kp.p_comm[..comm_len]));
        out.push((kp.p_pid as u32, kp.e_ppid.max(0) as u32, comm));
    }
    out
}

/// Every process, from `ps`.
#[cfg(not(target_os = "macos"))]
pub fn process_table() -> Vec<ProcRow> {
    let Ok(out) = crate::pty::output_locked(
        std::process::Command::new("/bin/ps").args(["-axo", "pid=,ppid=,args="]),
    ) else {
        return Vec::new();
    };
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| {
            let l = l.trim_start();
            let (pid, rest) = l.split_once(char::is_whitespace)?;
            let rest = rest.trim_start();
            let (ppid, args) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
            Some((
                pid.parse().ok()?,
                ppid.parse().ok()?,
                args.trim().to_owned(),
            ))
        })
        .collect()
}

/// Adjacency index over a [`process_table`] snapshot so descendant queries across many pane
/// roots run in `O(P_total + sum(D))` instead of `O(P_total * sum(D))`.
pub struct ProcessTree<'a> {
    table: &'a [ProcRow],
    by_pid: std::collections::HashMap<u32, Vec<usize>>,
    by_ppid: std::collections::HashMap<u32, Vec<usize>>,
}

impl<'a> ProcessTree<'a> {
    pub fn new(table: &'a [ProcRow]) -> Self {
        let mut by_pid: std::collections::HashMap<u32, Vec<usize>> =
            std::collections::HashMap::with_capacity(table.len());
        let mut by_ppid: std::collections::HashMap<u32, Vec<usize>> =
            std::collections::HashMap::with_capacity(table.len());
        for (idx, &(pid, ppid, _)) in table.iter().enumerate() {
            by_pid.entry(pid).or_default().push(idx);
            if pid != ppid {
                by_ppid.entry(ppid).or_default().push(idx);
            }
        }
        Self {
            table,
            by_pid,
            by_ppid,
        }
    }

    /// `root` and all its descendants, parents before children.
    pub fn descendants(&self, root: u32) -> Vec<ProcRow> {
        let Some(roots) = self.by_pid.get(&root) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for &idx in roots {
            if seen.insert(idx) {
                out.push(self.table[idx].clone());
            }
        }
        let mut i = 0;
        while i < out.len() {
            let pid = out[i].0;
            if let Some(kids) = self.by_ppid.get(&pid) {
                for &idx in kids {
                    if seen.insert(idx) {
                        out.push(self.table[idx].clone());
                    }
                }
            }
            i += 1;
        }
        out
    }
}

/// `root` and all its descendants, parents before children.
#[cfg(test)]
pub fn descendants(table: &[ProcRow], root: u32) -> Vec<ProcRow> {
    ProcessTree::new(table).descendants(root)
}

/// Listening TCP ports per pid (the Processes panel's view): what [`listeners`] finds, so the
/// panel and the forwards never disagree about a pane; none when the look failed.
pub fn listening_ports(pids: &[u32]) -> std::collections::HashMap<u32, Vec<u16>> {
    let Some(found) = listeners(pids) else {
        return Default::default();
    };
    found
        .by_pid
        .into_iter()
        .map(|(pid, ls)| {
            let mut ports: Vec<u16> = Vec::new();
            for l in ls {
                if !ports.contains(&l.port) {
                    ports.push(l.port);
                }
            }
            (pid, ports)
        })
        .collect()
}

/// A listening TCP socket: its port and the address it is bound to.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Listener {
    pub port: u16,
    /// `127.0.0.1`, `::1`, `0.0.0.0`, `::`, or another address, spelled alike on Linux and
    /// macOS.
    pub address: String,
    /// For an IPv6 wildcard (`::`) socket, whether `IPV6_V6ONLY` is enabled (`Some(true)` =
    /// IPv6-only, cannot accept IPv4; `Some(false)` = dual-stack; `None` = unknown or not an
    /// IPv6 wildcard).
    pub v6_only: Option<bool>,
}

/// What [`listeners`] found.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Listening {
    pub by_pid: std::collections::HashMap<u32, Vec<Listener>>,
    /// Pids whose sockets could not be read (another user's, a namespace the daemon can't see):
    /// what they listen on is unknown.
    pub unread: std::collections::HashSet<u32>,
}

/// The TCP sockets each of `pids` listens on, with their addresses; `None` when the look
/// failed as a whole (`lsof` could not run).
#[cfg(target_os = "linux")]
pub fn listeners(pids: &[u32]) -> Option<Listening> {
    Some(listeners_in(pids, &RealProc))
}

/// What [`listeners_in`] reads of a process, from `/proc` ([`RealProc`]) or, in tests, made up.
#[cfg(any(target_os = "linux", test))]
trait ProcFs {
    /// `/proc/<pid>/ns/net`: the network namespace, to read its tables once.
    fn netns(&self, pid: u32) -> Option<std::path::PathBuf>;
    /// `/proc/self/ns/net`: the daemon's own network namespace (for `NETLINK_SOCK_DIAG`).
    fn self_netns(&self) -> Option<std::path::PathBuf> {
        None
    }
    /// `IPV6_V6ONLY` flags by socket inode for `AF_INET6` `LISTEN` sockets in `self_netns`.
    fn v6_only_by_inode(&self) -> Option<std::collections::HashMap<u64, bool>> {
        None
    }
    /// `/proc/<pid>/net/<name>` (`tcp`, `tcp6`).
    fn table(&self, pid: u32, name: &str) -> std::io::Result<String>;
    /// The targets of `/proc/<pid>/fd/*`, each read on its own.
    fn fd_links(&self, pid: u32) -> std::io::Result<Vec<std::io::Result<std::path::PathBuf>>>;
}

#[cfg(target_os = "linux")]
struct RealProc;

#[cfg(target_os = "linux")]
impl ProcFs for RealProc {
    fn netns(&self, pid: u32) -> Option<std::path::PathBuf> {
        std::fs::read_link(format!("/proc/{pid}/ns/net")).ok()
    }

    fn self_netns(&self) -> Option<std::path::PathBuf> {
        std::fs::read_link("/proc/self/ns/net").ok()
    }

    fn v6_only_by_inode(&self) -> Option<std::collections::HashMap<u64, bool>> {
        query_linux_v6_only_by_inode()
    }

    fn table(&self, pid: u32, name: &str) -> std::io::Result<String> {
        std::fs::read_to_string(format!("/proc/{pid}/net/{name}"))
    }

    fn fd_links(&self, pid: u32) -> std::io::Result<Vec<std::io::Result<std::path::PathBuf>>> {
        Ok(std::fs::read_dir(format!("/proc/{pid}/fd"))?
            .map(|fd| fd.and_then(|fd| std::fs::read_link(fd.path())))
            .collect())
    }
}

#[cfg(any(target_os = "linux", test))]
const NLMSG_HDRLEN: usize = 16;
#[cfg(any(target_os = "linux", test))]
const NLMSG_ERROR: u16 = 2;
#[cfg(any(target_os = "linux", test))]
const NLMSG_DONE: u16 = 3;
#[cfg(any(target_os = "linux", test))]
const SOCK_DIAG_BY_FAMILY: u16 = 20;
#[cfg(any(target_os = "linux", test))]
const INET_DIAG_MSG_LEN: usize = 72;
#[cfg(any(target_os = "linux", test))]
const INET_DIAG_INODE_OFFSET: usize = 68;
#[cfg(any(target_os = "linux", test))]
const INET_DIAG_SKV6ONLY: u16 = 11;

/// Parses one `NETLINK_SOCK_DIAG` (`SOCK_DIAG_BY_FAMILY`) datagram, recording
/// `inode -> sk_ipv6only` for every `AF_INET6` listener carrying `INET_DIAG_SKV6ONLY`.
/// Returns `Ok(true)` on `NLMSG_DONE`, `Ok(false)` when more datagrams follow, or `Err(())` on
/// `NLMSG_ERROR` / malformed framing.
#[cfg(any(target_os = "linux", test))]
fn parse_inet_diag_v6only(
    buf: &[u8],
    out: &mut std::collections::HashMap<u64, bool>,
) -> Result<bool, ()> {
    let mut offset = 0usize;
    while offset + NLMSG_HDRLEN <= buf.len() {
        let nlmsg_len =
            u32::from_ne_bytes(buf[offset..offset + 4].try_into().ok().ok_or(())?) as usize;
        let nlmsg_type =
            u16::from_ne_bytes(buf[offset + 4..offset + 6].try_into().ok().ok_or(())?);
        if nlmsg_len < NLMSG_HDRLEN
            || offset.checked_add(nlmsg_len).is_none_or(|end| end > buf.len())
        {
            return Err(());
        }
        if nlmsg_type == NLMSG_DONE {
            return Ok(true);
        }
        if nlmsg_type == NLMSG_ERROR {
            return Err(());
        }
        if nlmsg_type == SOCK_DIAG_BY_FAMILY {
            let payload = &buf[offset + NLMSG_HDRLEN..offset + nlmsg_len];
            if payload.len() >= INET_DIAG_MSG_LEN {
                let inode = u32::from_ne_bytes(
                    payload[INET_DIAG_INODE_OFFSET..INET_DIAG_INODE_OFFSET + 4]
                        .try_into()
                        .ok()
                        .ok_or(())?,
                ) as u64;
                if inode != 0 {
                    let attrs = &payload[INET_DIAG_MSG_LEN..];
                    let mut rta_pos = 0usize;
                    while rta_pos + 4 <= attrs.len() {
                        let rta_len = u16::from_ne_bytes(
                            attrs[rta_pos..rta_pos + 2].try_into().ok().ok_or(())?,
                        ) as usize;
                        let rta_type = u16::from_ne_bytes(
                            attrs[rta_pos + 2..rta_pos + 4].try_into().ok().ok_or(())?,
                        );
                        if rta_len < 4
                            || rta_pos.checked_add(rta_len).is_none_or(|end| end > attrs.len())
                        {
                            break;
                        }
                        if (rta_type & 0x3fff) == INET_DIAG_SKV6ONLY && rta_len >= 5 {
                            out.insert(inode, attrs[rta_pos + 4] != 0);
                            break;
                        }
                        let step = (rta_len + 3) & !3;
                        match rta_pos.checked_add(step) {
                            Some(next) if next > rta_pos => rta_pos = next,
                            _ => break,
                        }
                    }
                }
            }
        }
        let step = (nlmsg_len + 3) & !3;
        match offset.checked_add(step) {
            Some(next) if next > offset => offset = next,
            _ => return Err(()),
        }
    }
    Ok(false)
}

#[cfg(target_os = "linux")]
fn query_linux_v6_only_by_inode() -> Option<std::collections::HashMap<u64, bool>> {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

    const NETLINK_SOCK_DIAG: libc::c_int = 4;
    const NLM_F_REQUEST: u16 = 0x0001;
    const NLM_F_DUMP: u16 = 0x0300;
    const TCP_LISTEN_BIT: u32 = 1 << 10;

    let raw = unsafe {
        libc::socket(
            libc::AF_NETLINK,
            libc::SOCK_DGRAM | libc::SOCK_CLOEXEC,
            NETLINK_SOCK_DIAG,
        )
    };
    if raw < 0 {
        return None;
    }
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    let tv = libc::timeval {
        tv_sec: 0,
        tv_usec: 200_000,
    };
    unsafe {
        libc::setsockopt(
            fd.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_RCVTIMEO,
            (&tv as *const libc::timeval).cast(),
            std::mem::size_of::<libc::timeval>() as libc::socklen_t,
        );
        libc::setsockopt(
            fd.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_SNDTIMEO,
            (&tv as *const libc::timeval).cast(),
            std::mem::size_of::<libc::timeval>() as libc::socklen_t,
        );
    }

    // nlmsghdr (16 bytes) + inet_diag_req_v2 (56 bytes) = 72 bytes.
    let mut req = [0u8; 72];
    req[0..4].copy_from_slice(&72u32.to_ne_bytes());
    req[4..6].copy_from_slice(&SOCK_DIAG_BY_FAMILY.to_ne_bytes());
    req[6..8].copy_from_slice(&(NLM_F_REQUEST | NLM_F_DUMP).to_ne_bytes());
    req[8..12].copy_from_slice(&1u32.to_ne_bytes());
    req[16] = libc::AF_INET6 as u8;
    req[17] = libc::IPPROTO_TCP as u8;
    req[20..24].copy_from_slice(&TCP_LISTEN_BIT.to_ne_bytes());

    let sent = unsafe { libc::send(fd.as_raw_fd(), req.as_ptr().cast(), req.len(), 0) };
    if sent != req.len() as isize {
        return None;
    }

    let mut out = std::collections::HashMap::new();
    let mut buf = vec![0u8; 16 * 1024];
    for _ in 0..256 {
        let n = unsafe { libc::recv(fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len(), 0) };
        if n <= 0 {
            return None;
        }
        match parse_inet_diag_v6only(&buf[..n as usize], &mut out) {
            Ok(true) => return Some(out),
            Ok(false) => continue,
            Err(()) => return None,
        }
    }
    None
}

/// Whether a failed read means the process, or the descriptor, has gone: `ENOENT` (a process
/// that exited; a zombie not reaped yet still has `/proc/<pid>`, but no network tables and no
/// descriptors; or a descriptor closed between listing and reading) or `ESRCH`. Its ports are
/// then none. Any other failure (refused, out of descriptors, an I/O error) leaves what it
/// listens on unknown: the process is unread, and its pane's list incomplete, so a failed look
/// never reads as a port gone.
#[cfg(any(target_os = "linux", test))]
fn gone(e: &std::io::Error) -> bool {
    e.kind() == std::io::ErrorKind::NotFound || e.raw_os_error() == Some(libc::ESRCH)
}

#[cfg(any(target_os = "linux", test))]
fn listeners_in(pids: &[u32], fs: &impl ProcFs) -> Listening {
    use std::collections::HashMap;
    let mut out = Listening::default();
    let mut by_netns: HashMap<std::path::PathBuf, HashMap<u64, Listener>> = HashMap::new();
    let self_netns = fs.self_netns();
    let mut self_v6_only: Option<Option<HashMap<u64, bool>>> = None;
    for &pid in pids {
        let netns = fs.netns(pid);
        let cached = netns.as_ref().and_then(|ns| by_netns.get(ns));
        let own;
        let by_inode = match cached {
            Some(t) => t,
            None => {
                // `tcp` says whether the process is there. A missing `tcp6` beside it is a
                // kernel without IPv6: no sockets there, not a process gone.
                let tables = match fs
                    .table(pid, "tcp")
                    .and_then(|v4| match fs.table(pid, "tcp6") {
                        Ok(v6) => Ok(vec![v4, v6]),
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(vec![v4]),
                        Err(e) => Err(e),
                    }) {
                    Ok(t) => t,
                    Err(e) => {
                        if !gone(&e) {
                            out.unread.insert(pid);
                        }
                        continue;
                    }
                };
                let mut parsed: HashMap<u64, Listener> = tables
                    .iter()
                    .flat_map(|t| listening_sockets_with_address(t))
                    .collect();
                if netns.is_some()
                    && netns == self_netns
                    && parsed.values().any(|l| l.address == "::")
                {
                    let map = self_v6_only.get_or_insert_with(|| fs.v6_only_by_inode());
                    if let Some(v6_map) = map.as_ref() {
                        for (inode, l) in parsed.iter_mut() {
                            if l.address == "::" {
                                l.v6_only = v6_map.get(inode).copied();
                            }
                        }
                    }
                }
                match netns {
                    Some(ns) => &*by_netns.entry(ns).or_insert(parsed),
                    None => {
                        own = parsed;
                        &own
                    }
                }
            }
        };
        // No listening socket in the process's namespace: it listens on none, whatever its
        // descriptors are.
        if by_inode.is_empty() {
            continue;
        }
        let links = match fs.fd_links(pid) {
            Ok(l) => l,
            Err(e) => {
                if !gone(&e) {
                    out.unread.insert(pid);
                }
                continue;
            }
        };
        let (inodes, partial) = socket_inodes(links.into_iter());
        if partial {
            out.unread.insert(pid);
        }
        for l in inodes.iter().filter_map(|i| by_inode.get(i)) {
            let list = out.by_pid.entry(pid).or_default();
            if !list.contains(l) {
                list.push(l.clone());
            }
        }
    }
    out
}

/// The socket inodes among a process's fd links (`/proc/<pid>/fd/*`), and whether one could not
/// be read: then what it listens on is only partly known. A link that has gone (its descriptor
/// closed between listing and reading, or the process exited) is not a partial read ([`gone`]).
#[cfg(any(target_os = "linux", test))]
fn socket_inodes(
    links: impl Iterator<Item = std::io::Result<std::path::PathBuf>>,
) -> (Vec<u64>, bool) {
    let mut inodes = Vec::new();
    let mut partial = false;
    for link in links {
        match link {
            Ok(target) => inodes.extend(
                target
                    .to_str()
                    .and_then(|t| t.strip_prefix("socket:["))
                    .and_then(|t| t.strip_suffix(']'))
                    .and_then(|t| t.parse::<u64>().ok()),
            ),
            Err(e) if gone(&e) => {}
            Err(_) => partial = true,
        }
    }
    (inodes, partial)
}

/// `(inode, listener)` of each LISTEN socket in a `/proc/net/tcp` or `tcp6` table.
#[cfg(any(target_os = "linux", test))]
fn listening_sockets_with_address(table: &str) -> Vec<(u64, Listener)> {
    const LISTEN: &str = "0A";
    table
        .lines()
        .skip(1)
        .filter_map(|line| {
            let f: Vec<&str> = line.split_whitespace().collect();
            if f.len() < 10 || f[3] != LISTEN {
                return None;
            }
            let (addr, port) = f[1].rsplit_once(':')?;
            let port = u16::from_str_radix(port, 16).ok()?;
            let inode = f[9].parse::<u64>().ok()?;
            let address = proc_net_address(addr)?;
            (inode != 0).then_some((
                inode,
                Listener {
                    port,
                    address,
                    v6_only: None,
                },
            ))
        })
        .collect()
}

/// An address as `/proc/net/tcp{,6}` writes it: 32-bit words in host byte order (little-endian
/// on every Linux Thurm runs on), 8 hex digits for IPv4 and 32 for IPv6.
#[cfg(any(target_os = "linux", test))]
fn proc_net_address(hex: &str) -> Option<String> {
    let word = |i: usize| -> Option<[u8; 4]> {
        Some(
            u32::from_str_radix(hex.get(i * 8..i * 8 + 8)?, 16)
                .ok()?
                .to_le_bytes(),
        )
    };
    match hex.len() {
        8 => Some(std::net::Ipv4Addr::from(word(0)?).to_string()),
        32 => {
            let mut b = [0u8; 16];
            for i in 0..4 {
                b[i * 4..i * 4 + 4].copy_from_slice(&word(i)?);
            }
            let v6 = std::net::Ipv6Addr::from(b);
            Some(match v6.to_ipv4_mapped() {
                Some(v4) => v4.to_string(),
                None => v6.to_string(),
            })
        }
        _ => None,
    }
}

/// Subset of macOS `<sys/proc_info.h>` `struct socket_fdinfo` (`sizeof` and field offsets
/// verified against Darwin arm64 and x86_64 SDK headers), which `libc` does not expose.
#[cfg(target_os = "macos")]
#[repr(C)]
struct SocketFdInfo {
    _pad0: [u64; 22],
    soi_type: i32,
    soi_protocol: i32,
    soi_family: i32,
    _pad1: [u32; 17],
    soi_kind: i32,
    _pad2: u32,
    _insi_fport: i32,
    insi_lport: i32,
    _pad3: [u32; 4],
    insi_vflag: u8,
    _pad4: [u8; 23],
    insi_laddr: [u8; 16],
    _pad5: [u32; 4],
    tcpsi_state: i32,
    _pad6: [u32; 111],
}

#[cfg(target_os = "macos")]
const _: () = {
    assert!(std::mem::size_of::<SocketFdInfo>() == 792);
    assert!(std::mem::align_of::<SocketFdInfo>() == 8);
    assert!(std::mem::offset_of!(SocketFdInfo, soi_type) == 176);
    assert!(std::mem::offset_of!(SocketFdInfo, soi_protocol) == 180);
    assert!(std::mem::offset_of!(SocketFdInfo, soi_family) == 184);
    assert!(std::mem::offset_of!(SocketFdInfo, soi_kind) == 256);
    assert!(std::mem::offset_of!(SocketFdInfo, insi_lport) == 268);
    assert!(std::mem::offset_of!(SocketFdInfo, insi_vflag) == 288);
    assert!(std::mem::offset_of!(SocketFdInfo, insi_laddr) == 312);
    assert!(std::mem::offset_of!(SocketFdInfo, tcpsi_state) == 344);
};

#[cfg(target_os = "macos")]
#[repr(C)]
#[derive(Clone, Copy)]
struct ProcFileportInfo {
    proc_fileport: u32,
    proc_fdtype: u32,
}

#[cfg(target_os = "macos")]
const _: () = {
    assert!(std::mem::size_of::<ProcFileportInfo>() == 8);
    assert!(std::mem::offset_of!(ProcFileportInfo, proc_fileport) == 0);
    assert!(std::mem::offset_of!(ProcFileportInfo, proc_fdtype) == 4);
};

#[cfg(target_os = "macos")]
const PROC_PIDLISTFILEPORTS: libc::c_int = 14;
#[cfg(target_os = "macos")]
const PROC_PIDFDSOCKETINFO: libc::c_int = 3;
#[cfg(target_os = "macos")]
const PROC_PIDFILEPORTSOCKETINFO: libc::c_int = 3;
#[cfg(target_os = "macos")]
const PROX_FDTYPE_SOCKET: u32 = 2;
#[cfg(target_os = "macos")]
const SOCKINFO_TCP: i32 = 2;
#[cfg(target_os = "macos")]
const TSI_S_LISTEN: i32 = 1;
#[cfg(target_os = "macos")]
const INI_IPV4: u8 = 0x1;
#[cfg(target_os = "macos")]
const INI_IPV6: u8 = 0x2;

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn proc_pidfileportinfo(
        pid: libc::c_int,
        fileport: u32,
        flavor: libc::c_int,
        buffer: *mut libc::c_void,
        buffersize: libc::c_int,
    ) -> libc::c_int;
}

#[cfg(target_os = "macos")]
fn listener_from_socket_fdinfo(si: &SocketFdInfo) -> Option<Listener> {
    if si.soi_kind != SOCKINFO_TCP || si.tcpsi_state != TSI_S_LISTEN {
        return None;
    }
    let port = u16::from_be(si.insi_lport as u16);
    if port == 0 {
        return None;
    }
    let v4 = || {
        std::net::Ipv4Addr::from([
            si.insi_laddr[12],
            si.insi_laddr[13],
            si.insi_laddr[14],
            si.insi_laddr[15],
        ])
        .to_string()
    };
    let mut v6_only = None;
    let address = match si.soi_family {
        libc::AF_INET if (si.insi_vflag & INI_IPV4) != 0 => v4(),
        libc::AF_INET6 if (si.insi_vflag & INI_IPV6) != 0 => {
            let v6 = std::net::Ipv6Addr::from(si.insi_laddr);
            match v6.to_ipv4_mapped() {
                Some(mapped) => mapped.to_string(),
                None => {
                    if v6.is_unspecified() {
                        v6_only = Some((si.insi_vflag & INI_IPV4) == 0);
                    }
                    v6.to_string()
                }
            }
        }
        libc::AF_INET6 if (si.insi_vflag & INI_IPV4) != 0 => v4(),
        _ => return None,
    };
    Some(Listener {
        port,
        address,
        v6_only,
    })
}

#[cfg(target_os = "macos")]
const MAX_FDS_PER_PID: usize = 262_144;

#[cfg(target_os = "macos")]
struct FdListResult {
    count: usize,
    unread: bool,
}

#[cfg(target_os = "macos")]
fn fetch_pid_items_with<T: Copy>(
    needed_bytes: usize,
    max_items: usize,
    items: &mut Vec<T>,
    mut read_once: impl FnMut(&mut [T]) -> (i32, Option<i32>),
) -> FdListResult {
    let item_size = std::mem::size_of::<T>();
    let mut cap = (needed_bytes / item_size)
        .saturating_add(16)
        .min(max_items)
        .max(1);
    for attempt in 0..3 {
        items.resize(cap, unsafe { std::mem::zeroed() });
        let buf_bytes = cap.saturating_mul(item_size).min(i32::MAX as usize);
        let (got, errno) = read_once(&mut items[..cap]);
        if got <= 0 {
            let benign = matches!(errno, Some(libc::ESRCH))
                || (got == 0 && matches!(errno, Some(0) | None));
            return FdListResult {
                count: 0,
                unread: !benign,
            };
        }
        let truncated = (got as usize) >= buf_bytes;
        if truncated && attempt + 1 < 3 && cap < max_items {
            cap = cap.saturating_mul(2).min(max_items);
            continue;
        }
        let count = ((got as usize) / item_size).min(cap);
        return FdListResult {
            count,
            unread: truncated,
        };
    }
    unreachable!("loop returns on final attempt")
}

#[cfg(target_os = "macos")]
trait MacosSocketSource {
    fn probe_fds_needed(&mut self, pid: u32) -> (i32, Option<i32>);
    fn list_fds(&mut self, pid: u32, buf: &mut [libc::proc_fdinfo]) -> (i32, Option<i32>);
    fn read_fd_socket(&mut self, pid: u32, fd: i32, si: &mut SocketFdInfo) -> (i32, Option<i32>);
    fn probe_fileports_needed(&mut self, pid: u32) -> (i32, Option<i32>);
    fn list_fileports(&mut self, pid: u32, buf: &mut [ProcFileportInfo]) -> (i32, Option<i32>);
    fn read_fileport_socket(
        &mut self,
        pid: u32,
        fileport: u32,
        si: &mut SocketFdInfo,
    ) -> (i32, Option<i32>);
}

#[cfg(target_os = "macos")]
fn listeners_macos_with(
    pids: &[u32],
    max_fds: usize,
    src: &mut impl MacosSocketSource,
) -> Listening {
    let mut out = Listening::default();
    if pids.is_empty() {
        return out;
    }
    let sockinfo_size = std::mem::size_of::<SocketFdInfo>() as i32;
    let mut seen_pids = std::collections::HashSet::with_capacity(pids.len());
    let mut fds: Vec<libc::proc_fdinfo> = Vec::new();
    let mut fileports: Vec<ProcFileportInfo> = Vec::new();
    for &pid in pids {
        if pid == 0 || pid > i32::MAX as u32 || !seen_pids.insert(pid) {
            continue;
        }
        let (needed_fds, fd_errno) = src.probe_fds_needed(pid);
        if needed_fds > 0 {
            let res = fetch_pid_items_with(needed_fds as usize, max_fds, &mut fds, |buf| {
                src.list_fds(pid, buf)
            });
            if res.unread {
                out.unread.insert(pid);
            }
            for fd in &fds[..res.count] {
                if fd.proc_fdtype != PROX_FDTYPE_SOCKET {
                    continue;
                }
                let mut si: SocketFdInfo = unsafe { std::mem::zeroed() };
                let (sz, errno) = src.read_fd_socket(pid, fd.proc_fd, &mut si);
                if sz != sockinfo_size {
                    let benign = sz <= 0
                        && matches!(
                            errno,
                            Some(libc::EBADF | libc::ENOTSOCK | libc::ESRCH | libc::ENOENT)
                        );
                    if !benign {
                        out.unread.insert(pid);
                    }
                    continue;
                }
                if let Some(l) = listener_from_socket_fdinfo(&si) {
                    let list = out.by_pid.entry(pid).or_default();
                    if !list.contains(&l) {
                        list.push(l);
                    }
                }
            }
        } else if matches!(fd_errno, Some(libc::ESRCH)) {
            continue;
        } else if !(needed_fds == 0 && matches!(fd_errno, Some(0) | None)) {
            out.unread.insert(pid);
        }

        // Listening sockets can also be held exclusively through Mach fileports (with no open fd).
        let (needed_fps, fp_errno) = src.probe_fileports_needed(pid);
        if needed_fps > 0 {
            let res =
                fetch_pid_items_with(needed_fps as usize, max_fds, &mut fileports, |buf| {
                    src.list_fileports(pid, buf)
                });
            if res.unread {
                out.unread.insert(pid);
            }
            for fp in &fileports[..res.count] {
                if fp.proc_fdtype != PROX_FDTYPE_SOCKET {
                    continue;
                }
                let mut si: SocketFdInfo = unsafe { std::mem::zeroed() };
                let (sz, errno) = src.read_fileport_socket(pid, fp.proc_fileport, &mut si);
                if sz != sockinfo_size {
                    let benign = sz <= 0
                        && matches!(
                            errno,
                            Some(
                                libc::EBADF
                                    | libc::ENOTSOCK
                                    | libc::ESRCH
                                    | libc::ENOENT
                                    | libc::EINVAL
                            )
                        );
                    if !benign {
                        out.unread.insert(pid);
                    }
                    continue;
                }
                if let Some(l) = listener_from_socket_fdinfo(&si) {
                    let list = out.by_pid.entry(pid).or_default();
                    if !list.contains(&l) {
                        list.push(l);
                    }
                }
            }
        } else {
            let benign = matches!(fp_errno, Some(libc::ESRCH))
                || (needed_fps == 0 && matches!(fp_errno, Some(0) | None));
            if !benign {
                out.unread.insert(pid);
            }
        }
    }
    out
}

/// The TCP sockets each of `pids` listens on, with their addresses, directly via macOS `libproc`
/// (`PROC_PIDLISTFDS`/`PROC_PIDFDSOCKETINFO` and `PROC_PIDLISTFILEPORTS`/
/// `PROC_PIDFILEPORTSOCKETINFO`, no `/usr/sbin/lsof` subprocess).
#[cfg(target_os = "macos")]
pub fn listeners(pids: &[u32]) -> Option<Listening> {
    struct LiveMacosSockets;
    impl MacosSocketSource for LiveMacosSockets {
        fn probe_fds_needed(&mut self, pid: u32) -> (i32, Option<i32>) {
            let needed = unsafe {
                *libc::__error() = 0;
                libc::proc_pidinfo(
                    pid as i32,
                    libc::PROC_PIDLISTFDS,
                    0,
                    std::ptr::null_mut(),
                    0,
                )
            };
            (needed, std::io::Error::last_os_error().raw_os_error())
        }

        fn list_fds(&mut self, pid: u32, buf: &mut [libc::proc_fdinfo]) -> (i32, Option<i32>) {
            let buf_bytes = std::mem::size_of_val(buf).min(i32::MAX as usize) as i32;
            let got = unsafe {
                *libc::__error() = 0;
                libc::proc_pidinfo(
                    pid as i32,
                    libc::PROC_PIDLISTFDS,
                    0,
                    buf.as_mut_ptr().cast(),
                    buf_bytes,
                )
            };
            (got, std::io::Error::last_os_error().raw_os_error())
        }

        fn read_fd_socket(
            &mut self,
            pid: u32,
            fd: i32,
            si: &mut SocketFdInfo,
        ) -> (i32, Option<i32>) {
            let sockinfo_size = std::mem::size_of::<SocketFdInfo>() as i32;
            let sz = unsafe {
                *libc::__error() = 0;
                libc::proc_pidfdinfo(
                    pid as i32,
                    fd,
                    PROC_PIDFDSOCKETINFO,
                    (si as *mut SocketFdInfo).cast(),
                    sockinfo_size,
                )
            };
            (sz, std::io::Error::last_os_error().raw_os_error())
        }

        fn probe_fileports_needed(&mut self, pid: u32) -> (i32, Option<i32>) {
            let needed = unsafe {
                *libc::__error() = 0;
                libc::proc_pidinfo(
                    pid as i32,
                    PROC_PIDLISTFILEPORTS,
                    0,
                    std::ptr::null_mut(),
                    0,
                )
            };
            (needed, std::io::Error::last_os_error().raw_os_error())
        }

        fn list_fileports(
            &mut self,
            pid: u32,
            buf: &mut [ProcFileportInfo],
        ) -> (i32, Option<i32>) {
            let buf_bytes = std::mem::size_of_val(buf).min(i32::MAX as usize) as i32;
            let got = unsafe {
                *libc::__error() = 0;
                libc::proc_pidinfo(
                    pid as i32,
                    PROC_PIDLISTFILEPORTS,
                    0,
                    buf.as_mut_ptr().cast(),
                    buf_bytes,
                )
            };
            (got, std::io::Error::last_os_error().raw_os_error())
        }

        fn read_fileport_socket(
            &mut self,
            pid: u32,
            fileport: u32,
            si: &mut SocketFdInfo,
        ) -> (i32, Option<i32>) {
            let sockinfo_size = std::mem::size_of::<SocketFdInfo>() as i32;
            let sz = unsafe {
                *libc::__error() = 0;
                proc_pidfileportinfo(
                    pid as i32,
                    fileport,
                    PROC_PIDFILEPORTSOCKETINFO,
                    (si as *mut SocketFdInfo).cast(),
                    sockinfo_size,
                )
            };
            (sz, std::io::Error::last_os_error().raw_os_error())
        }
    }
    Some(listeners_macos_with(
        pids,
        MAX_FDS_PER_PID,
        &mut LiveMacosSockets,
    ))
}

/// The TCP sockets each of `pids` listens on, with their addresses (one `lsof` call); `None`
/// when `lsof` could not run.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn listeners(pids: &[u32]) -> Option<Listening> {
    let mut out = Listening::default();
    if pids.is_empty() {
        return Some(out);
    }
    let list = pids
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(",");
    // Exit status 1 is also "nothing listens": only a failure to run counts.
    let res = crate::pty::output_locked(std::process::Command::new("/usr/sbin/lsof").args([
        "-nP",
        "-a",
        "-iTCP",
        "-sTCP:LISTEN",
        "-Fptn",
        "-p",
        &list,
    ]))
    .ok()?;
    out.by_pid = parse_lsof_listeners(&String::from_utf8_lossy(&res.stdout));
    // `lsof` leaves out a process it may not inspect (another user's) without a word, and exits
    // as it does when nothing listens: ask the system which of them it could not have read.
    // Only those it said nothing of: one it listed was read.
    out.unread = pids
        .iter()
        .copied()
        .filter(|pid| !out.by_pid.contains_key(pid))
        .filter(|&pid| fds_access(pid) == FdAccess::Denied)
        .collect();
    Some(out)
}

/// Whether this process may list `pid`'s descriptors.
#[cfg(any(
    not(any(target_os = "linux", target_os = "macos")),
    all(target_os = "macos", test)
))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FdAccess {
    Readable,
    /// Exited: nothing of it to read.
    Gone,
    Denied,
}

#[cfg(all(target_os = "macos", test))]
pub fn fds_access(pid: u32) -> FdAccess {
    // With no buffer, the size the descriptor list needs: what fails `lsof` fails here too.
    let n = unsafe {
        *libc::__error() = 0;
        libc::proc_pidinfo(
            pid as i32,
            libc::PROC_PIDLISTFDS,
            0,
            std::ptr::null_mut(),
            0,
        )
    };
    if n > 0 {
        return FdAccess::Readable;
    }
    match std::io::Error::last_os_error().raw_os_error() {
        Some(libc::ESRCH) => FdAccess::Gone,
        // A process with no descriptors at all answers 0 without an error.
        Some(0) | None => FdAccess::Readable,
        _ => FdAccess::Denied,
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn fds_access(_pid: u32) -> FdAccess {
    FdAccess::Readable
}

/// `lsof -Fpn` output: `p<pid>` lines, each followed by `n<address>:<port>` lines.
#[cfg(any(not(any(target_os = "linux", target_os = "macos")), test))]
fn parse_lsof_listeners(text: &str) -> std::collections::HashMap<u32, Vec<Listener>> {
    let mut map: std::collections::HashMap<u32, Vec<Listener>> = Default::default();
    let mut current = 0u32;
    let mut ipv6 = false;
    for line in text.lines() {
        if let Some(pid) = line.strip_prefix('p') {
            current = pid.parse().unwrap_or(0);
        } else if line.starts_with('f') {
            ipv6 = false;
        } else if let Some(kind) = line.strip_prefix('t') {
            ipv6 = kind == "IPv6";
        } else if let Some(name) = line.strip_prefix('n')
            && let Some((addr, port)) = name.rsplit_once(':')
            && let Ok(port) = port.parse::<u16>()
        {
            let addr = addr.trim_start_matches('[').trim_end_matches(']');
            // Spelled as the Linux tables have it: `*` is the family's any-address, and an
            // IPv4 address mapped into IPv6 is the IPv4 one.
            let address = match addr {
                "*" if ipv6 => "::".to_owned(),
                "*" => "0.0.0.0".to_owned(),
                a => a.strip_prefix("::ffff:").unwrap_or(a).to_owned(),
            };
            let l = Listener {
                port,
                address,
                v6_only: None,
            };
            let list = map.entry(current).or_default();
            if !list.contains(&l) {
                list.push(l);
            }
        }
    }
    map
}

#[cfg(test)]
mod proc_tests {
    use super::*;

    #[test]
    fn shell_programs_are_one_list() {
        for name in ["mksh", "oksh", "pdksh", "yash", "ash", "-zsh", "fish"] {
            assert!(is_shell_program(name), "{name}");
            assert!(is_shell(name), "{name}");
        }
        // login is a shell for foreground detection only.
        assert!(is_shell("login"));
        assert!(!is_shell_program("login"));
        assert!(!is_shell_program("python3"));
    }

    #[test]
    fn zombie_and_dead_states_are_not_live() {
        assert!(stat_state_is_live(Some("S")));
        assert!(stat_state_is_live(Some("R")));
        assert!(!stat_state_is_live(Some("Z")));
        assert!(!stat_state_is_live(Some("X")));
        assert!(!stat_state_is_live(None));
    }

    #[test]
    fn procfs_records_parse_whatever_the_process_name() {
        // A name with non-UTF-8 bytes, spaces and a `)` of its own.
        let stat = b"4242 (we\xffird) n) S 1 4242 4242 34816 4242 4194560 0 0 0 0 0 0 0 0 20 0 1 0 98765 0";
        let f = stat_fields(stat).unwrap();
        assert_eq!(f[0], "S");
        assert_eq!(f[1], "1");
        assert_eq!(f[19], "98765");
        assert_eq!(stat_fields(b"no name"), None);
        let status = b"Name:\tst\xfe\xffrange\nUmask:\t0022\nState:\tS (sleeping)\nUid:\t501\t502\t502\t502\nGid:\t20\n";
        assert_eq!(status_uids(status), Some((501, 502)));
        assert_eq!(status_uids(b"Name:\tx\n"), None);
    }

    /// A program whose executable name is not UTF-8 is still alive, born and owned.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_non_utf8_process_name_is_still_inspected() {
        use std::os::unix::ffi::OsStrExt;
        let dir = PrivateDir::new();
        let exe = dir.path().join(std::ffi::OsStr::from_bytes(b"sl\xffeep"));
        let Ok(sleep) = std::fs::canonicalize("/bin/sleep") else {
            return;
        };
        std::fs::copy(sleep, &exe).unwrap();
        // Another test forking while the copy was open can leave it busy for a moment.
        let mut tries = 0;
        let mut child = loop {
            match crate::pty::spawn_locked(std::process::Command::new(&exe).arg("30")) {
                Err(e) if e.raw_os_error() == Some(libc::ETXTBSY) && tries < 50 => {
                    tries += 1;
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                spawned => break spawned.unwrap(),
            }
        };
        let pid = child.id();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        // Until the exec, the child still has the test's name.
        while std::fs::read(format!("/proc/{pid}/comm")).is_ok_and(|c| !c.contains(&0xff)) {
            assert!(std::time::Instant::now() < deadline, "child never ran");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(live_process_birth(pid).is_some());
        assert!(process_birth(pid).is_some());
        assert_eq!(parent(pid), Some(std::process::id()));
        let me = unsafe { (libc::getuid(), libc::geteuid()) };
        assert_eq!(process_uids(pid), Some(me));
        assert!(job(pid).is_some());
        child.kill().unwrap();
        child.wait().unwrap();
    }

    /// A program whose main thread ended while a worker runs on is alive.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_leader_zombie_with_a_live_worker_is_alive() {
        extern "C" fn worker(_: *mut libc::c_void) -> *mut libc::c_void {
            loop {
                unsafe { libc::pause() };
            }
        }
        let pid = {
            let _spawning = crate::pty::SPAWN_LOCK.lock();
            unsafe { libc::fork() }
        };
        assert!(pid >= 0);
        if pid == 0 {
            // The child's only thread is its leader: close inherited descriptors so this non-exec
            // child cannot hold sibling tests' listeners or PTYs open, then start a worker and end
            // the leader alone (what `pthread_exit` comes to, without unwinding through Rust
            // frames).
            unsafe {
                let _ = libc::syscall(
                    libc::SYS_close_range,
                    3 as libc::c_ulong,
                    u32::MAX as libc::c_ulong,
                    0 as libc::c_ulong,
                );
                let mut t: libc::pthread_t = std::mem::zeroed();
                if libc::pthread_create(&mut t, std::ptr::null(), worker, std::ptr::null_mut()) != 0
                {
                    libc::_exit(1);
                }
                libc::syscall(libc::SYS_exit, 0);
                libc::_exit(1);
            }
        }
        let pid = pid as u32;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while proc_stat(format!("/proc/{pid}/stat"))
            .is_some_and(|f| f.first().map(String::as_str) != Some("Z"))
        {
            assert!(std::time::Instant::now() < deadline, "leader never ended");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let alive = live_process_birth(pid).is_some();
        unsafe { libc::kill(pid as i32, libc::SIGKILL) };
        // With every thread gone, the zombie left is not alive.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut exited = false;
        while std::time::Instant::now() < deadline {
            if live_process_birth(pid).is_none() {
                exited = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        unsafe { libc::waitpid(pid as i32, std::ptr::null_mut(), 0) };
        assert!(alive, "a running worker keeps the process alive");
        assert!(exited, "an exited thread group is not alive");
    }

    #[test]
    fn live_birth_of_self_and_of_a_zombie() {
        assert!(live_process_birth(std::process::id()).is_some());
        // An exited child not reaped yet keeps its birth but is not live.
        let mut child =
            crate::pty::spawn_locked(std::process::Command::new("/bin/sh").args(["-c", "exit 0"]))
                .unwrap();
        let pid = child.id();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while live_process_birth(pid).is_some() {
            assert!(std::time::Instant::now() < deadline, "child never exited");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        // Linux still shows a zombie's start time (macOS answers nothing for one).
        if cfg!(target_os = "linux") {
            assert!(process_birth(pid).is_some(), "zombie keeps its birth");
        }
        child.wait().unwrap();
    }

    #[test]
    fn ancestry_walks_past_64_hops_and_stops_on_cycles() {
        // 1000 <- 999 <- ... <- 900 (pane) ; reporter 1000 is 100 hops below.
        let parent_of = |p: u32| (p > 2).then(|| p - 1);
        let (chain, reached) = ancestors_with(1000, 900, parent_of);
        assert!(reached);
        assert_eq!(chain.len(), 100);
        assert_eq!(chain.last(), Some(&900));
        // A cycle that never reaches the pane is not descent.
        let cyclic = |p: u32| Some(if p == 10 { 11 } else { 10 });
        assert!(!ancestors_with(10, 5, cyclic).1);
        // Reaching pid 1 stops the walk, even where a parent lookup would go on to the pane.
        let parent_through_init = |p: u32| Some(if p == 1 { 900 } else { p - 1 });
        let (chain, reached) = ancestors_with(50, 900, parent_through_init);
        assert_eq!(chain.last(), Some(&1));
        assert!(!reached);
    }

    #[test]
    fn trusted_install_requires_a_chain_nobody_else_can_change() {
        use std::path::Path;
        const ME: u32 = 501;
        const MY_GID: u32 = 20;
        let entry = |uid, gid, mode, is_dir| Ownership {
            uid,
            gid,
            mode,
            is_dir,
            is_file: !is_dir,
        };
        let root_dir = entry(0, 0, 0o40755, true);
        let root_exe = entry(0, 0, 0o100755, false);
        // `exe` is `file`, its parent `dir`, every directory above root's.
        let check = |exe: &str, dir: Ownership, file: Ownership| {
            let exe = Path::new(exe);
            let parent = exe.parent().unwrap().to_path_buf();
            is_trusted_install_with(exe, ME, |p| {
                Some(if p == exe {
                    file
                } else if p == parent {
                    dir
                } else {
                    root_dir
                })
            })
        };
        // Root's all the way: trusted anywhere.
        assert!(check("/bin/zsh", root_dir, root_exe));
        assert!(check("/nix/store/abc-bash/bin/bash", root_dir, root_exe));
        // The user's own file outside a package prefix: not trusted.
        let mine_dir = entry(ME, MY_GID, 0o40755, true);
        let mine_exe = entry(ME, MY_GID, 0o100755, false);
        assert!(!check("/home/me/bin/zsh", mine_dir, mine_exe));
        // A Homebrew tree the user administers (group-writable by `admin` on macOS).
        let admin = if cfg!(target_os = "macos") { 80 } else { 0 };
        let brew_dir = entry(ME, admin, 0o40775, true);
        assert!(check("/opt/homebrew/bin/fish", brew_dir, mine_exe));
        // Nix's store: root's, group-writable by its build users, sticky.
        let store = entry(0, 30000, 0o41775, true);
        assert!(check("/nix/store/fish", store, root_exe));
        // Root's but writable by another group: not without the sticky bit, never a file.
        let unsticky = entry(0, 30000, 0o40775, true);
        assert!(!check("/nix/store/fish", unsticky, root_exe));
        assert!(!check("/usr/local/share/fish", store, root_exe));
        let group_exe = entry(0, 100, 0o100775, false);
        assert!(!check("/nix/store/fish", root_dir, group_exe));
        assert!(!check("/opt/homebrew/bin/fish", root_dir, group_exe));
        // Writable by the user's own group: not trusted, as nobody else being in it can't be
        // shown (macOS's `staff` is every account's).
        let group_exe = entry(ME, MY_GID, 0o100775, false);
        let group_dir = entry(ME, MY_GID, 0o40775, true);
        assert!(!check("/usr/local/bin/fish", mine_dir, group_exe));
        assert!(!check("/usr/local/bin/fish", group_dir, mine_exe));
        assert!(check("/usr/local/bin/fish", mine_dir, mine_exe));
        // Under a package prefix, another account's tree or file is not trusted...
        let theirs_dir = entry(1001, 1001, 0o40755, true);
        let theirs_exe = entry(1001, 1001, 0o100755, false);
        assert!(!check(
            "/home/linuxbrew/.linuxbrew/bin/bash",
            theirs_dir,
            root_exe
        ));
        assert!(!check("/opt/homebrew/bin/atuin", mine_dir, theirs_exe));
        // ...nor one anyone can write, nor one a group of others can.
        let open_dir = entry(ME, MY_GID, 0o40777, true);
        assert!(!check("/opt/homebrew/bin/zsh", open_dir, mine_exe));
        let shared_dir = entry(ME, 100, 0o40775, true);
        assert!(!check("/usr/local/bin/zsh", shared_dir, mine_exe));
        let shared_exe = entry(ME, 100, 0o100775, false);
        assert!(!check("/usr/local/bin/zsh", mine_dir, shared_exe));
        // A higher directory counts too.
        let exe = Path::new("/opt/homebrew/Cellar/fish/4.0/bin/fish");
        assert!(!is_trusted_install_with(exe, ME, |p| {
            Some(if p == exe {
                mine_exe
            } else if p == Path::new("/opt/homebrew/Cellar") {
                open_dir
            } else {
                mine_dir
            })
        }));
        // A relative path and an unreadable file are not installs.
        assert!(!check("bin/sh", root_dir, root_exe));
        assert!(!is_trusted_install_with(Path::new("/bin/sh"), ME, |_| None));
        // On disk: a file in a private directory of the user's, and the system shell.
        let dir = PrivateDir::new();
        let fake = dir.path().join("zsh");
        std::fs::write(&fake, "#!/bin/sh\n").unwrap();
        let canon = std::fs::canonicalize(&fake).unwrap();
        if !PACKAGE_PREFIXES.iter().any(|p| canon.starts_with(p)) && unsafe { libc::geteuid() } != 0
        {
            assert!(!is_trusted_install(&canon));
        }
        // The system shell is root's (skipped where it is not, e.g. a Nix-only system).
        if let Ok(sh) = std::fs::canonicalize("/bin/sh")
            && sh.starts_with("/bin")
        {
            assert!(is_trusted_install(&sh), "{sh:?}");
        }
    }

    #[test]
    fn same_root_and_namespace_for_self() {
        let me = std::process::id();
        assert!(same_root(me, me));
        // The pane leader's own report, from a root that is not the daemon's: refused even
        // though the reporter is its own reference.
        let (daemon, other) = ((1u64, 2u64), (1u64, 99u64));
        assert!(!roots_agree(Some(other), Some(daemon), Some(Some(other))));
        assert!(roots_agree(Some(daemon), Some(daemon), Some(Some(daemon))));
        // An uninspectable reference (macOS login) leaves the daemon's root to compare with.
        assert!(roots_agree(Some(daemon), Some(daemon), None));
        assert!(!roots_agree(Some(other), Some(daemon), None));
        // A reference read but elsewhere, or not resolvable, is not a match.
        assert!(!roots_agree(Some(daemon), Some(daemon), Some(Some(other))));
        assert!(!roots_agree(Some(daemon), Some(daemon), Some(None)));
        // Nothing read proves nothing.
        assert!(!roots_agree(None, Some(daemon), None));
        assert!(!roots_agree(Some(daemon), None, None));
        // The same directory reached through another mount (a bind mount of `/` without the
        // mounts under it) is not the same root.
        let (root, bind) = ((64769u64, 2u64, 1u64), (64769u64, 2u64, 731u64));
        assert!(!roots_agree(Some(bind), Some(root), None));
        assert!(!roots_agree(Some(root), Some(root), Some(Some(bind))));
        assert_eq!(
            fdinfo_mnt_id("pos:\t0\nflags:\t012100000\nmnt_id:\t731\nino:\t2\n"),
            Some(731)
        );
        assert_eq!(fdinfo_mnt_id("pos:\t0\nflags:\t012100000\n"), None);
        assert_eq!(fdinfo_mnt_id("mnt_id:\tx\n"), None);
        #[cfg(target_os = "linux")]
        {
            let own = root_identity("/proc/self/root").expect("own root identity");
            assert_eq!(root_identity(&format!("/proc/{me}/root")), Some(own));
        }
        assert!(same_mount_ns(me));
        assert!(
            !same_root(u32::MAX - 7, me),
            "an unreadable process is not proven"
        );
    }

    #[test]
    fn tree_and_ports_of_a_listener() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let me = std::process::id();
        let table = process_table();
        assert!(table.iter().any(|p| p.0 == me));
        let tree = descendants(&table, me);
        assert_eq!(tree[0].0, me);
        let ports = listening_ports(&[me]);
        assert!(
            ports.get(&me).is_some_and(|p| p.contains(&port)),
            "{ports:?}"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn ports_of_a_listener_in_another_network_namespace() {
        // A new user + network namespace; skipped where that is not allowed.
        let mut child = match crate::pty::spawn_locked(
            std::process::Command::new("unshare")
                .args(["-rn", "python3", "-c"])
                .arg(
                    "import socket,sys,time\n\
                     s=socket.socket(); s.bind(('127.0.0.1',0)); s.listen()\n\
                     print(s.getsockname()[1], flush=True); time.sleep(30)",
                )
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::null()),
        ) {
            Ok(c) => c,
            Err(e) => {
                assert!(
                    std::env::var_os("THURM_REQUIRE_NETNS").is_none(),
                    "cannot run unshare: {e}"
                );
                return;
            }
        };
        let mut line = String::new();
        use std::io::BufRead;
        std::io::BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let Ok(port) = line.trim().parse::<u16>() else {
            let _ = child.kill();
            // CI allows user namespaces (see ci.yml): there, not running this is a failure.
            assert!(
                std::env::var_os("THURM_REQUIRE_NETNS").is_none(),
                "cannot make a network namespace"
            );
            eprintln!("note: cannot make a network namespace here; skipped");
            return;
        };
        let pid = child.id();
        let ports = listening_ports(&[pid]);
        let _ = child.kill();
        let _ = child.wait();
        assert!(
            ports.get(&pid).is_some_and(|p| p.contains(&port)),
            "{ports:?}"
        );
    }

    #[test]
    fn listeners_with_their_addresses() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let v6_listener = std::net::TcpListener::bind("[::1]:0").ok();
        let v6_port = v6_listener.as_ref().map(|l| l.local_addr().unwrap().port());
        let me = std::process::id();
        let found = listeners(&[me, me]).expect("a look");
        let mine = found.by_pid.get(&me).cloned().unwrap_or_default();
        assert!(
            mine.contains(&Listener {
                port,
                address: "127.0.0.1".into(),
                v6_only: None,
            }),
            "{mine:?}"
        );
        if let Some(p6) = v6_port {
            assert!(
                mine.contains(&Listener {
                    port: p6,
                    address: "::1".into(),
                    v6_only: None,
                }),
                "{mine:?}"
            );
        }
        assert!(found.unread.is_empty(), "{:?}", found.unread);
    }

    #[test]
    fn process_tree_descendants_preserves_bfs_order_and_guards_cycles() {
        let table: Vec<ProcRow> = vec![
            (10, 1, "sh".into()),
            (11, 10, "node".into()),
            (12, 10, "python".into()),
            (13, 11, "worker".into()),
            (20, 1, "other".into()),
            // Synthetic cycle that must not loop forever.
            (30, 31, "cycle-a".into()),
            (31, 30, "cycle-b".into()),
        ];
        let tree = ProcessTree::new(&table);
        let d10: Vec<u32> = tree.descendants(10).into_iter().map(|r| r.0).collect();
        assert_eq!(d10, vec![10, 11, 12, 13]);
        assert!(tree.descendants(999).is_empty());

        let cyc: Vec<u32> = tree.descendants(30).into_iter().map(|r| r.0).collect();
        assert_eq!(cyc, vec![30, 31]);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn process_identity_matches_own_process_and_rejects_invalid_pids() {
        let me = std::process::id();
        let id = process_identity(me).expect("own process identity");
        assert_eq!(process_identity(me), Some(id));
        assert_eq!(id.birth, process_birth(me).unwrap());
        assert!(process_identity(0).is_none());
        assert!(process_identity(u32::MAX).is_none());
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn process_identity_returns_none_without_exec_generation() {
        let me = std::process::id();
        assert!(process_identity(me).is_none());
        assert!(process_identity(0).is_none());
        assert!(process_identity(u32::MAX).is_none());
    }

    #[test]
    fn listener_addresses_from_proc_net_tables() {
        let v4 = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 0100007F:1F90 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 41234 1 0000000000000000 100 0 0 10 0
   1: 00000000:1435 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 41236 1 0000000000000000 100 0 0 10 0
   2: 0100007F:A1B2 0100007F:1F90 01 00000000:00000000 00:00000000 00000000  1000        0 41235 1 0000000000000000 20 4 30 10 -1
";
        let l = |port: u16, address: &str| Listener {
            port,
            address: address.into(),
            v6_only: None,
        };
        assert_eq!(
            listening_sockets_with_address(v4),
            vec![(41234, l(8080, "127.0.0.1")), (41236, l(5173, "0.0.0.0"))]
        );
        let v6 = "  sl  local_address                         remote_address                        st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 00000000000000000000000001000000:1435 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 51234 1 0000000000000000 100 0 0 10 0
   1: 00000000000000000000000000000000:0BB8 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 51235 1 0000000000000000 100 0 0 10 0
   2: 0000000000000000FFFF00000100007F:0BB9 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 51236 1 0000000000000000 100 0 0 10 0
";
        assert_eq!(
            listening_sockets_with_address(v6),
            vec![
                (51234, l(5173, "::1")),
                (51235, l(3000, "::")),
                (51236, l(3001, "127.0.0.1"))
            ]
        );
    }

    #[test]
    fn an_unreadable_fd_link_makes_a_partial_read() {
        use std::io::{Error, ErrorKind};
        let link = |t: &str| Ok(std::path::PathBuf::from(t));
        // All read: the sockets, complete.
        let (inodes, partial) = socket_inodes(
            [
                link("socket:[41234]"),
                link("/dev/null"),
                link("socket:[7]"),
            ]
            .into_iter(),
        );
        assert_eq!(inodes, [41234, 7]);
        assert!(!partial);
        // An fd closed between listing and reading: not a failure.
        let (inodes, partial) = socket_inodes(
            [
                link("socket:[41234]"),
                Err(Error::from(ErrorKind::NotFound)),
            ]
            .into_iter(),
        );
        assert_eq!(inodes, [41234]);
        assert!(!partial);
        // A link that may not be read: partial, the sockets found kept.
        let (inodes, partial) = socket_inodes(
            [
                Err(Error::from(ErrorKind::PermissionDenied)),
                link("socket:[41234]"),
            ]
            .into_iter(),
        );
        assert_eq!(inodes, [41234]);
        assert!(partial);
        // Gone with its process (ESRCH): not partial either.
        let (_, partial) = socket_inodes(
            [
                Err(Error::from_raw_os_error(libc::ESRCH)),
                link("socket:[1]"),
            ]
            .into_iter(),
        );
        assert!(!partial);
        // A passing failure (out of descriptors, an I/O error): unknown, so partial.
        for errno in [libc::EMFILE, libc::EIO] {
            let (inodes, partial) = socket_inodes(
                [link("socket:[1]"), Err(Error::from_raw_os_error(errno))].into_iter(),
            );
            assert_eq!(inodes, [1]);
            assert!(partial, "errno {errno}");
        }
    }

    /// A pid's fd links (each a target or its read's error), or the error listing them gives.
    type FakeFds = Result<Vec<Result<&'static str, std::io::Error>>, std::io::ErrorKind>;

    /// A made-up `/proc`: each pid's tables and fd links, or the error reading them gives.
    #[derive(Default)]
    struct FakeProc {
        tables: std::collections::HashMap<u32, Result<String, std::io::ErrorKind>>,
        fds: std::collections::HashMap<u32, FakeFds>,
        /// An OS error (errno) reading the pid's tables, or listing its descriptors.
        raw_tables: std::collections::HashMap<u32, i32>,
        raw_fds: std::collections::HashMap<u32, i32>,
        /// Pids whose kernel has no IPv6: no `tcp6` table.
        no_tcp6: std::collections::HashSet<u32>,
    }

    /// `e` again, its OS error code kept.
    fn again(e: &std::io::Error) -> std::io::Error {
        e.raw_os_error()
            .map(std::io::Error::from_raw_os_error)
            .unwrap_or_else(|| e.kind().into())
    }

    impl ProcFs for FakeProc {
        fn netns(&self, pid: u32) -> Option<std::path::PathBuf> {
            // Each pid in a namespace of its own: every table is read.
            Some(std::path::PathBuf::from(format!("net:[{pid}]")))
        }

        fn table(&self, pid: u32, name: &str) -> std::io::Result<String> {
            if let Some(&errno) = self.raw_tables.get(&pid) {
                return Err(std::io::Error::from_raw_os_error(errno));
            }
            if name == "tcp6" && self.no_tcp6.contains(&pid) {
                return Err(std::io::ErrorKind::NotFound.into());
            }
            match self.tables.get(&pid) {
                Some(Ok(t)) if name == "tcp" => Ok(t.clone()),
                Some(Ok(_)) => Ok(HEADER.into()),
                Some(Err(k)) => Err((*k).into()),
                None => Err(std::io::ErrorKind::NotFound.into()),
            }
        }

        fn fd_links(&self, pid: u32) -> std::io::Result<Vec<std::io::Result<std::path::PathBuf>>> {
            if let Some(&errno) = self.raw_fds.get(&pid) {
                return Err(std::io::Error::from_raw_os_error(errno));
            }
            match self.fds.get(&pid) {
                Some(Ok(links)) => Ok(links
                    .iter()
                    .map(|l| match l {
                        Ok(t) => Ok(std::path::PathBuf::from(t)),
                        Err(e) => Err(again(e)),
                    })
                    .collect()),
                Some(Err(k)) => Err((*k).into()),
                None => Err(std::io::ErrorKind::NotFound.into()),
            }
        }
    }

    const HEADER: &str = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n";

    /// A tcp table with one LISTEN socket on 127.0.0.1:`port`, inode `inode`.
    fn listening(port: u16, inode: u64) -> String {
        format!(
            "{HEADER}   0: 0100007F:{port:04X} 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 {inode} 1 0000000000000000 100 0 0 10 0\n"
        )
    }

    #[test]
    fn only_a_process_gone_is_not_unread() {
        use std::io::ErrorKind::{NotFound, PermissionDenied};
        let esrch = || std::io::Error::from_raw_os_error(3);
        let mut fs = FakeProc::default();
        // 10: listening, all read.
        fs.tables.insert(10, Ok(listening(5173, 100)));
        fs.fds
            .insert(10, Ok(vec![Ok("socket:[100]"), Ok("/dev/null")]));
        // 11: exited and not reaped yet (a zombie): `/proc/11` is there, its tables are not.
        fs.tables.insert(11, Err(NotFound));
        // 12: exits between reading its table and listing its descriptors.
        fs.tables.insert(12, Ok(listening(3000, 200)));
        fs.fds.insert(12, Err(NotFound));
        // 13: a descriptor closed between listing and reading, another gone with the process.
        fs.tables.insert(13, Ok(listening(8080, 300)));
        fs.fds.insert(
            13,
            Ok(vec![
                Ok("socket:[300]"),
                Err(std::io::Error::from(NotFound)),
                Err(esrch()),
            ]),
        );
        // 14, 15, 16: another user's process, refused at the table, the fd directory, a link.
        fs.tables.insert(14, Err(PermissionDenied));
        fs.tables.insert(15, Ok(listening(9000, 500)));
        fs.fds.insert(15, Err(PermissionDenied));
        fs.tables.insert(16, Ok(listening(9100, 600)));
        fs.fds.insert(
            16,
            Ok(vec![
                Ok("socket:[600]"),
                Err(std::io::Error::from(PermissionDenied)),
            ]),
        );
        // 17: no listening socket in its namespace, descriptors refused: it listens on none.
        fs.tables.insert(17, Ok(HEADER.into()));
        fs.fds.insert(17, Err(PermissionDenied));
        // 18, 19, 20: a passing failure (out of descriptors, an I/O error) at the table, the fd
        // directory, a link: unknown, not gone.
        let emfile = || std::io::Error::from_raw_os_error(libc::EMFILE);
        let eio = || std::io::Error::from_raw_os_error(libc::EIO);
        fs.raw_tables.insert(18, libc::EMFILE);
        fs.tables.insert(19, Ok(listening(9200, 700)));
        fs.raw_fds.insert(19, libc::EIO);
        fs.tables.insert(20, Ok(listening(9300, 800)));
        fs.fds
            .insert(20, Ok(vec![Ok("socket:[800]"), Err(emfile()), Err(eio())]));
        // 21: gone between its table and its descriptors (ESRCH).
        fs.tables.insert(21, Ok(listening(9400, 900)));
        fs.raw_fds.insert(21, libc::ESRCH);
        // 22: a kernel without IPv6 (no tcp6 table): its IPv4 listener, complete.
        fs.tables.insert(22, Ok(listening(9500, 1000)));
        fs.no_tcp6.insert(22);
        fs.fds.insert(22, Ok(vec![Ok("socket:[1000]")]));

        let found = listeners_in(&[10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22], &fs);
        let mut unread: Vec<u32> = found.unread.iter().copied().collect();
        unread.sort();
        assert_eq!(unread, [14, 15, 16, 18, 19, 20]);
        let port = |pid| {
            found
                .by_pid
                .get(&pid)
                .map(|l| l.iter().map(|l| l.port).collect::<Vec<_>>())
        };
        assert_eq!(port(10), Some(vec![5173]));
        assert_eq!(
            port(13),
            Some(vec![8080]),
            "the socket read before the others went"
        );
        assert_eq!(
            port(16),
            Some(vec![9100]),
            "a partial read keeps what it found"
        );
        assert_eq!(port(11), None);
        assert_eq!(port(12), None);
        assert_eq!(port(17), None);
        assert_eq!(
            port(22),
            Some(vec![9500]),
            "IPv4 listeners on a kernel without IPv6"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn another_users_process_is_unread_not_empty() {
        let me = std::process::id();
        assert_eq!(fds_access(me), FdAccess::Readable);
        assert_eq!(fds_access(999_999), FdAccess::Gone);
        // launchd is root's: lsof says nothing of it and exits as for "no listeners".
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        assert_eq!(fds_access(1), FdAccess::Denied);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let found = listeners(&[1, me]).expect("a look");
        assert!(found.unread.contains(&1), "{found:?}");
        assert!(!found.unread.contains(&me));
        assert!(found.by_pid[&me].iter().any(|l| l.port == port));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn listener_from_socket_fdinfo_handles_families_flags_and_states() {
        let make_si = |family: i32, kind: i32, state: i32, port: u16, vflag: u8, addr: [u8; 16]| {
            let mut si: SocketFdInfo = unsafe { std::mem::zeroed() };
            si.soi_family = family;
            si.soi_kind = kind;
            si.tcpsi_state = state;
            si.insi_lport = u16::to_be(port) as i32;
            si.insi_vflag = vflag;
            si.insi_laddr = addr;
            si
        };
        let v4_bytes = |a: [u8; 4]| {
            let mut b = [0u8; 16];
            b[12..16].copy_from_slice(&a);
            b
        };

        // IPv4 wildcard 0.0.0.0.
        let si = make_si(
            libc::AF_INET,
            SOCKINFO_TCP,
            TSI_S_LISTEN,
            8080,
            INI_IPV4,
            v4_bytes([0, 0, 0, 0]),
        );
        assert_eq!(
            listener_from_socket_fdinfo(&si),
            Some(Listener {
                port: 8080,
                address: "0.0.0.0".into(),
                v6_only: None,
            })
        );

        // Dual-stack [::] with both INI_IPV6 | INI_IPV4 set.
        let si = make_si(
            libc::AF_INET6,
            SOCKINFO_TCP,
            TSI_S_LISTEN,
            3000,
            INI_IPV6 | INI_IPV4,
            [0u8; 16],
        );
        assert_eq!(
            listener_from_socket_fdinfo(&si),
            Some(Listener {
                port: 3000,
                address: "::".into(),
                v6_only: Some(false),
            })
        );

        // IPv6-only [::] with only INI_IPV6 set (IPV6_V6ONLY = 1).
        let si = make_si(
            libc::AF_INET6,
            SOCKINFO_TCP,
            TSI_S_LISTEN,
            3001,
            INI_IPV6,
            [0u8; 16],
        );
        assert_eq!(
            listener_from_socket_fdinfo(&si),
            Some(Listener {
                port: 3001,
                address: "::".into(),
                v6_only: Some(true),
            })
        );

        // IPv4-mapped ::ffff:127.0.0.1 with AF_INET6 + INI_IPV6.
        let mapped = std::net::Ipv4Addr::new(127, 0, 0, 1)
            .to_ipv6_mapped()
            .octets();
        let si = make_si(
            libc::AF_INET6,
            SOCKINFO_TCP,
            TSI_S_LISTEN,
            5173,
            INI_IPV6,
            mapped,
        );
        assert_eq!(
            listener_from_socket_fdinfo(&si),
            Some(Listener {
                port: 5173,
                address: "127.0.0.1".into(),
                v6_only: None,
            })
        );

        // IPv4-mapped ::ffff:127.0.0.1 on AF_INET6 socket with only INI_IPV4 flag.
        let si = make_si(
            libc::AF_INET6,
            SOCKINFO_TCP,
            TSI_S_LISTEN,
            5174,
            INI_IPV4,
            mapped,
        );
        assert_eq!(
            listener_from_socket_fdinfo(&si),
            Some(Listener {
                port: 5174,
                address: "127.0.0.1".into(),
                v6_only: None,
            })
        );

        // Non-LISTEN (TSI_S_ESTABLISHED = 4).
        let si = make_si(
            libc::AF_INET,
            SOCKINFO_TCP,
            4,
            8080,
            INI_IPV4,
            v4_bytes([127, 0, 0, 1]),
        );
        assert_eq!(listener_from_socket_fdinfo(&si), None);

        // Non-TCP socket (SOCKINFO_IN = 1).
        let si = make_si(
            libc::AF_INET,
            1,
            TSI_S_LISTEN,
            8080,
            INI_IPV4,
            v4_bytes([127, 0, 0, 1]),
        );
        assert_eq!(listener_from_socket_fdinfo(&si), None);

        // Port 0.
        let si = make_si(
            libc::AF_INET,
            SOCKINFO_TCP,
            TSI_S_LISTEN,
            0,
            INI_IPV4,
            v4_bytes([127, 0, 0, 1]),
        );
        assert_eq!(listener_from_socket_fdinfo(&si), None);

        // Missing vflag.
        let si = make_si(
            libc::AF_INET6,
            SOCKINFO_TCP,
            TSI_S_LISTEN,
            8080,
            0,
            [0u8; 16],
        );
        assert_eq!(listener_from_socket_fdinfo(&si), None);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_listeners_marks_unread_on_truncation_cap_and_non_benign_fdinfo_errors() {
        let fdinfo_size = std::mem::size_of::<libc::proc_fdinfo>();
        let fpinfo_size = std::mem::size_of::<ProcFileportInfo>();
        let sockinfo_size = std::mem::size_of::<SocketFdInfo>() as i32;
        let sock_fd = |fd: i32| libc::proc_fdinfo {
            proc_fd: fd,
            proc_fdtype: PROX_FDTYPE_SOCKET,
        };
        let sock_fp = |fp: u32| ProcFileportInfo {
            proc_fileport: fp,
            proc_fdtype: PROX_FDTYPE_SOCKET,
        };
        let fill_listener = |si: &mut SocketFdInfo, port: u16| {
            si.soi_family = libc::AF_INET;
            si.soi_kind = SOCKINFO_TCP;
            si.tcpsi_state = TSI_S_LISTEN;
            si.insi_lport = u16::to_be(port) as i32;
            si.insi_vflag = INI_IPV4;
            si.insi_laddr[12..16].copy_from_slice(&[127, 0, 0, 1]);
        };

        struct MockSockets<F1, F2, F3, F4, F5, F6> {
            probe_fds: F1,
            list_fds: F2,
            read_fd: F3,
            probe_fps: F4,
            list_fps: F5,
            read_fp: F6,
        }
        impl<F1, F2, F3, F4, F5, F6> MacosSocketSource for MockSockets<F1, F2, F3, F4, F5, F6>
        where
            F1: FnMut(u32) -> (i32, Option<i32>),
            F2: FnMut(u32, &mut [libc::proc_fdinfo]) -> (i32, Option<i32>),
            F3: FnMut(u32, i32, &mut SocketFdInfo) -> (i32, Option<i32>),
            F4: FnMut(u32) -> (i32, Option<i32>),
            F5: FnMut(u32, &mut [ProcFileportInfo]) -> (i32, Option<i32>),
            F6: FnMut(u32, u32, &mut SocketFdInfo) -> (i32, Option<i32>),
        {
            fn probe_fds_needed(&mut self, pid: u32) -> (i32, Option<i32>) {
                (self.probe_fds)(pid)
            }
            fn list_fds(&mut self, pid: u32, buf: &mut [libc::proc_fdinfo]) -> (i32, Option<i32>) {
                (self.list_fds)(pid, buf)
            }
            fn read_fd_socket(
                &mut self,
                pid: u32,
                fd: i32,
                si: &mut SocketFdInfo,
            ) -> (i32, Option<i32>) {
                (self.read_fd)(pid, fd, si)
            }
            fn probe_fileports_needed(&mut self, pid: u32) -> (i32, Option<i32>) {
                (self.probe_fps)(pid)
            }
            fn list_fileports(
                &mut self,
                pid: u32,
                buf: &mut [ProcFileportInfo],
            ) -> (i32, Option<i32>) {
                (self.list_fps)(pid, buf)
            }
            fn read_fileport_socket(
                &mut self,
                pid: u32,
                fileport: u32,
                si: &mut SocketFdInfo,
            ) -> (i32, Option<i32>) {
                (self.read_fp)(pid, fileport, si)
            }
        }
        fn make_mock<F1, F2, F3, F4, F5, F6>(
            probe_fds: F1,
            list_fds: F2,
            read_fd: F3,
            probe_fps: F4,
            list_fps: F5,
            read_fp: F6,
        ) -> MockSockets<F1, F2, F3, F4, F5, F6>
        where
            F1: FnMut(u32) -> (i32, Option<i32>),
            F2: FnMut(u32, &mut [libc::proc_fdinfo]) -> (i32, Option<i32>),
            F3: FnMut(u32, i32, &mut SocketFdInfo) -> (i32, Option<i32>),
            F4: FnMut(u32) -> (i32, Option<i32>),
            F5: FnMut(u32, &mut [ProcFileportInfo]) -> (i32, Option<i32>),
            F6: FnMut(u32, u32, &mut SocketFdInfo) -> (i32, Option<i32>),
        {
            MockSockets {
                probe_fds,
                list_fds,
                read_fd,
                probe_fps,
                list_fps,
                read_fp,
            }
        }

        // 1. Retry succeeds on second attempt after truncation: complete, not unread.
        let mut caps = Vec::new();
        let mut fds = Vec::new();
        let res = fetch_pid_items_with(fdinfo_size, 100, &mut fds, |buf| {
            caps.push(buf.len());
            if caps.len() == 1 {
                (std::mem::size_of_val(buf) as i32, Some(0))
            } else {
                buf[0] = sock_fd(3);
                (fdinfo_size as i32, Some(0))
            }
        });
        assert_eq!(caps, vec![17, 34]);
        assert!(!res.unread);
        assert_eq!(res.count, 1);

        // 2. Cap truncation (cap == max_fds still full): marks unread AND still scans partial fds.
        let mut cap_attempts = 0usize;
        let mut src = make_mock(
            |_| ((4 * fdinfo_size) as i32, Some(0)),
            |_, buf| {
                cap_attempts += 1;
                assert_eq!(buf.len(), 4);
                buf[0] = sock_fd(7);
                (std::mem::size_of_val(buf) as i32, Some(0))
            },
            |_, fd, si| {
                if fd == 7 {
                    fill_listener(si, 8001);
                    (sockinfo_size, Some(0))
                } else {
                    (0, Some(libc::EBADF))
                }
            },
            |_| (0, Some(0)),
            |_, _| (0, Some(0)),
            |_, _, _| (0, Some(0)),
        );
        let found = listeners_macos_with(&[10], 4, &mut src);
        assert_eq!(cap_attempts, 1);
        assert!(found.unread.contains(&10));
        assert_eq!(
            found.by_pid.get(&10),
            Some(&vec![Listener {
                port: 8001,
                address: "127.0.0.1".into(),
                v6_only: None,
            }])
        );

        // 3. Retry exhaustion (all 3 attempts fill buffer while cap < max_fds): marks unread AND
        //    still scans partial fds from the final attempt.
        let mut exhausted_caps = Vec::new();
        let mut src = make_mock(
            |_| (fdinfo_size as i32, Some(0)),
            |_, buf| {
                exhausted_caps.push(buf.len());
                buf[0] = sock_fd(9);
                (std::mem::size_of_val(buf) as i32, Some(0))
            },
            |_, fd, si| {
                if fd == 9 {
                    fill_listener(si, 8002);
                    (sockinfo_size, Some(0))
                } else {
                    (0, Some(libc::ENOTSOCK))
                }
            },
            |_| (0, Some(0)),
            |_, _| (0, Some(0)),
            |_, _, _| (0, Some(0)),
        );
        let found = listeners_macos_with(&[20], 200, &mut src);
        assert_eq!(exhausted_caps, vec![17, 34, 68]);
        assert!(found.unread.contains(&20));
        assert_eq!(
            found.by_pid.get(&20),
            Some(&vec![Listener {
                port: 8002,
                address: "127.0.0.1".into(),
                v6_only: None,
            }])
        );

        // 4. Benign proc_pidfdinfo errors (EBADF, ENOTSOCK, ESRCH, ENOENT) do not mark unread.
        let mut src = make_mock(
            |_| ((5 * fdinfo_size) as i32, Some(0)),
            |_, buf| {
                for (i, fd_num) in [10, 11, 12, 13, 14].into_iter().enumerate() {
                    buf[i] = sock_fd(fd_num);
                }
                ((5 * fdinfo_size) as i32, Some(0))
            },
            |_, fd, si| match fd {
                10 => (0, Some(libc::EBADF)),
                11 => (0, Some(libc::ENOTSOCK)),
                12 => (0, Some(libc::ESRCH)),
                13 => (0, Some(libc::ENOENT)),
                14 => {
                    fill_listener(si, 8003);
                    (sockinfo_size, Some(0))
                }
                _ => unreachable!(),
            },
            |_| (0, Some(0)),
            |_, _| (0, Some(0)),
            |_, _, _| (0, Some(0)),
        );
        let found = listeners_macos_with(&[30], 64, &mut src);
        assert!(!found.unread.contains(&30));
        assert_eq!(
            found.by_pid.get(&30),
            Some(&vec![Listener {
                port: 8003,
                address: "127.0.0.1".into(),
                v6_only: None,
            }])
        );

        // 5. Non-benign proc_pidfdinfo errors (EPERM, ENOMEM, unexpected short read, zero with no
        //    errno) fail closed into unread while still keeping listeners from other readable FDs.
        for (pid, err_resp) in [
            (41, (0, Some(libc::EPERM))),
            (42, (0, Some(libc::ENOMEM))),
            (43, (sockinfo_size / 2, Some(0))),
            (44, (0, Some(0))),
        ] {
            let mut src = make_mock(
                |_| ((2 * fdinfo_size) as i32, Some(0)),
                |_, buf| {
                    buf[0] = sock_fd(20);
                    buf[1] = sock_fd(21);
                    ((2 * fdinfo_size) as i32, Some(0))
                },
                |_, fd, si| {
                    if fd == 20 {
                        err_resp
                    } else {
                        fill_listener(si, 8010);
                        (sockinfo_size, Some(0))
                    }
                },
                |_| (0, Some(0)),
                |_, _| (0, Some(0)),
                |_, _, _| (0, Some(0)),
            );
            let found = listeners_macos_with(&[pid], 64, &mut src);
            assert!(
                found.unread.contains(&pid),
                "pid {pid} with response {err_resp:?} must be marked unread"
            );
            assert_eq!(
                found.by_pid.get(&pid),
                Some(&vec![Listener {
                    port: 8010,
                    address: "127.0.0.1".into(),
                    v6_only: None,
                }])
            );
        }

        // 6. Fileports: discovers fileport-only sockets even when process has zero open fds,
        //    deduplicates against fd listeners, tolerates benign EINVAL close race, and marks
        //    unread on non-benign fileport probe/read errors or truncation.
        let mut src = make_mock(
            |_| (fdinfo_size as i32, Some(0)),
            |_, buf| {
                buf[0] = sock_fd(5);
                (fdinfo_size as i32, Some(0))
            },
            |_, _, si| {
                fill_listener(si, 8020);
                (sockinfo_size, Some(0))
            },
            |_| ((3 * fpinfo_size) as i32, Some(0)),
            |_, buf| {
                buf[0] = sock_fp(100);
                buf[1] = sock_fp(101);
                buf[2] = sock_fp(102);
                ((3 * fpinfo_size) as i32, Some(0))
            },
            |_, fp, si| match fp {
                100 => {
                    // Duplicate of fd listener: must deduplicate.
                    fill_listener(si, 8020);
                    (sockinfo_size, Some(0))
                }
                101 => {
                    // Distinct fileport-only listener.
                    fill_listener(si, 8021);
                    (sockinfo_size, Some(0))
                }
                102 => (0, Some(libc::EINVAL)), // benign concurrent deallocation
                _ => unreachable!(),
            },
        );
        let found = listeners_macos_with(&[50], 64, &mut src);
        assert!(!found.unread.contains(&50));
        assert_eq!(
            found.by_pid.get(&50),
            Some(&vec![
                Listener {
                    port: 8020,
                    address: "127.0.0.1".into(),
                    v6_only: None,
                },
                Listener {
                    port: 8021,
                    address: "127.0.0.1".into(),
                    v6_only: None,
                },
            ])
        );

        let mut src = make_mock(
            |_| (0, Some(0)),
            |_, _| (0, Some(0)),
            |_, _, _| (0, Some(0)),
            |_| (fpinfo_size as i32, Some(0)),
            |_, buf| {
                buf[0] = sock_fp(200);
                (fpinfo_size as i32, Some(0))
            },
            |_, _, _| (0, Some(libc::EPERM)),
        );
        let found = listeners_macos_with(&[51], 64, &mut src);
        assert!(
            found.unread.contains(&51),
            "non-benign fileport read failure must mark pid unread"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_listener_held_only_through_fileport_is_discovered() {
        use std::os::fd::AsRawFd;

        unsafe extern "C" {
            fn fileport_makeport(fd: libc::c_int, portout: *mut u32) -> libc::c_int;
            fn mach_task_self() -> u32;
            fn mach_port_deallocate(task: u32, name: u32) -> libc::c_int;
        }

        struct FileportGuard(u32);
        impl Drop for FileportGuard {
            fn drop(&mut self) {
                if self.0 != 0 {
                    unsafe {
                        mach_port_deallocate(mach_task_self(), self.0);
                    }
                }
            }
        }

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let mut fp: u32 = 0;
        let rc = unsafe { fileport_makeport(listener.as_raw_fd(), &mut fp) };
        assert_eq!(rc, 0, "fileport_makeport failed");
        let _guard = FileportGuard(fp);
        // Close the file descriptor so ONLY the Mach fileport retains the listening socket.
        drop(listener);

        let me = std::process::id();
        let found = listeners(&[me]).expect("macos listeners");
        assert!(found.unread.is_empty(), "{:?}", found.unread);
        let mine = found.by_pid.get(&me).cloned().unwrap_or_default();
        assert!(
            mine.contains(&Listener {
                port,
                address: "127.0.0.1".into(),
                v6_only: None,
            }),
            "fileport-only listener on port {port} missing from {mine:?}"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_distinguishes_v6_only_and_dual_stack_wildcard_sockets() {
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

        fn bind_wildcard_v6(v6only: i32) -> Option<(OwnedFd, u16)> {
            let raw = unsafe { libc::socket(libc::AF_INET6, libc::SOCK_STREAM, 0) };
            if raw < 0 {
                return None;
            }
            let fd = unsafe { OwnedFd::from_raw_fd(raw) };
            let rc = unsafe {
                libc::setsockopt(
                    fd.as_raw_fd(),
                    libc::IPPROTO_IPV6,
                    libc::IPV6_V6ONLY,
                    (&v6only as *const i32).cast(),
                    std::mem::size_of::<i32>() as libc::socklen_t,
                )
            };
            assert_eq!(rc, 0, "setsockopt IPV6_V6ONLY={v6only} failed");
            let mut addr: libc::sockaddr_in6 = unsafe { std::mem::zeroed() };
            addr.sin6_len = std::mem::size_of::<libc::sockaddr_in6>() as u8;
            addr.sin6_family = libc::AF_INET6 as u8;
            addr.sin6_port = 0;
            let bound = unsafe {
                libc::bind(
                    fd.as_raw_fd(),
                    (&addr as *const libc::sockaddr_in6).cast(),
                    std::mem::size_of::<libc::sockaddr_in6>() as libc::socklen_t,
                )
            };
            if bound != 0 {
                return None;
            }
            assert_eq!(unsafe { libc::listen(fd.as_raw_fd(), 1) }, 0);
            let mut actual: libc::sockaddr_in6 = unsafe { std::mem::zeroed() };
            let mut len = std::mem::size_of::<libc::sockaddr_in6>() as libc::socklen_t;
            assert_eq!(
                unsafe {
                    libc::getsockname(
                        fd.as_raw_fd(),
                        (&mut actual as *mut libc::sockaddr_in6).cast(),
                        &mut len,
                    )
                },
                0
            );
            Some((fd, u16::from_be(actual.sin6_port)))
        }

        let Some((_dual_fd, dual_port)) = bind_wildcard_v6(0) else {
            return;
        };
        let Some((_v6only_fd, v6only_port)) = bind_wildcard_v6(1) else {
            return;
        };
        let me = std::process::id();
        let found = listeners(&[me]).expect("macos listeners");
        let mine = found.by_pid.get(&me).cloned().unwrap_or_default();
        assert!(
            mine.contains(&Listener {
                port: dual_port,
                address: "::".into(),
                v6_only: Some(false),
            }),
            "dual-stack wildcard missing or wrong v6_only in {mine:?}"
        );
        assert!(
            mine.contains(&Listener {
                port: v6only_port,
                address: "::".into(),
                v6_only: Some(true),
            }),
            "IPv6-only wildcard missing or wrong v6_only in {mine:?}"
        );
    }

    #[test]
    fn parse_inet_diag_v6only_extracts_wildcard_flags_and_handles_netns() {
        fn diag_msg(inode: u32, v6only: Option<u8>) -> Vec<u8> {
            let mut attrs = Vec::new();
            if let Some(val) = v6only {
                // rta_len = 5 (4 header + 1 byte), padded to 8 bytes.
                attrs.extend_from_slice(&5u16.to_ne_bytes());
                attrs.extend_from_slice(&INET_DIAG_SKV6ONLY.to_ne_bytes());
                attrs.push(val);
                attrs.extend_from_slice(&[0u8; 3]);
            }
            let total_len = (NLMSG_HDRLEN + INET_DIAG_MSG_LEN + attrs.len()) as u32;
            let mut msg = vec![0u8; NLMSG_HDRLEN + INET_DIAG_MSG_LEN];
            msg[0..4].copy_from_slice(&total_len.to_ne_bytes());
            msg[4..6].copy_from_slice(&SOCK_DIAG_BY_FAMILY.to_ne_bytes());
            let inode_at = NLMSG_HDRLEN + INET_DIAG_INODE_OFFSET;
            msg[inode_at..inode_at + 4].copy_from_slice(&inode.to_ne_bytes());
            msg.extend_from_slice(&attrs);
            msg
        }
        let mut frame = diag_msg(51235, Some(1));
        frame.extend_from_slice(&diag_msg(51236, Some(0)));
        // Append NLMSG_DONE.
        let mut done = [0u8; NLMSG_HDRLEN];
        done[0..4].copy_from_slice(&(NLMSG_HDRLEN as u32).to_ne_bytes());
        done[4..6].copy_from_slice(&NLMSG_DONE.to_ne_bytes());
        frame.extend_from_slice(&done);

        let mut map = std::collections::HashMap::new();
        assert_eq!(parse_inet_diag_v6only(&frame, &mut map), Ok(true));
        assert_eq!(map.get(&51235), Some(&true));
        assert_eq!(map.get(&51236), Some(&false));

        // NLMSG_ERROR fails cleanly.
        let mut err_frame = [0u8; NLMSG_HDRLEN];
        err_frame[0..4].copy_from_slice(&(NLMSG_HDRLEN as u32).to_ne_bytes());
        err_frame[4..6].copy_from_slice(&NLMSG_ERROR.to_ne_bytes());
        assert_eq!(parse_inet_diag_v6only(&err_frame, &mut map), Err(()));

        // listeners_in enriches `::` listeners in self_netns and leaves foreign netns as None.
        struct FakeProc {
            v6_map: std::collections::HashMap<u64, bool>,
        }
        impl ProcFs for FakeProc {
            fn netns(&self, pid: u32) -> Option<std::path::PathBuf> {
                Some(std::path::PathBuf::from(if pid == 100 {
                    "net:[1]"
                } else {
                    "net:[2]"
                }))
            }
            fn self_netns(&self) -> Option<std::path::PathBuf> {
                Some(std::path::PathBuf::from("net:[1]"))
            }
            fn v6_only_by_inode(&self) -> Option<std::collections::HashMap<u64, bool>> {
                Some(self.v6_map.clone())
            }
            fn table(&self, _pid: u32, name: &str) -> std::io::Result<String> {
                if name == "tcp" {
                    Ok("sl local_address rem_address st tx rx tr tm retrnsmt uid timeout inode\n".into())
                } else {
                    Ok("sl local_address rem_address st tx rx tr tm retrnsmt uid timeout inode\n\
                        0: 00000000000000000000000000000000:0BB8 00000000000000000000000000000000:0000 0A 0:0 0:0 0 1000 0 51235\n\
                        1: 00000000000000000000000000000000:0BB9 00000000000000000000000000000000:0000 0A 0:0 0:0 0 1000 0 51236\n"
                        .into())
                }
            }
            fn fd_links(
                &self,
                _pid: u32,
            ) -> std::io::Result<Vec<std::io::Result<std::path::PathBuf>>> {
                Ok(vec![
                    Ok(std::path::PathBuf::from("socket:[51235]")),
                    Ok(std::path::PathBuf::from("socket:[51236]")),
                ])
            }
        }
        let found = listeners_in(&[100, 200], &FakeProc { v6_map: map });
        assert_eq!(
            found.by_pid[&100],
            vec![
                Listener {
                    port: 3000,
                    address: "::".into(),
                    v6_only: Some(true),
                },
                Listener {
                    port: 3001,
                    address: "::".into(),
                    v6_only: Some(false),
                },
            ]
        );
        // Foreign netns must NOT receive self_netns's v6_only flags.
        assert_eq!(
            found.by_pid[&200],
            vec![
                Listener {
                    port: 3000,
                    address: "::".into(),
                    v6_only: None,
                },
                Listener {
                    port: 3001,
                    address: "::".into(),
                    v6_only: None,
                },
            ]
        );
    }

    #[test]
    fn sanitize_process_label_escapes_controls_and_preserves_unicode() {
        assert_eq!(
            sanitize_process_label("node /tmp/café/app.js --title 🚀日本語"),
            "node /tmp/café/app.js --title 🚀日本語"
        );
        assert_eq!(
            sanitize_process_label("cmd \x1b[31mred\x1b[0m\nline2\r\t\x07\x7f"),
            "cmd \\x1b[31mred\\x1b[0m\\nline2\\r\\t\\x07\\x7f"
        );
        assert_eq!(
            sanitize_process_label("c1\u{009b}31m bidi\u{202e}abc\u{2028}sep"),
            "c1\\u{009b}31m bidi\\u{202e}abc\\u{2028}sep"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_command_line_escapes_control_characters_while_argv_stays_raw() {
        struct ReapGuard(std::process::Child);
        impl Drop for ReapGuard {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }

        let payload = "café\x1b[31m\nnext";
        let mut cmd = std::process::Command::new("/bin/sh");
        cmd.args(["-c", "echo ready; sleep 10", "sh", payload])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null());
        let mut child = ReapGuard(crate::pty::spawn_locked(&mut cmd).unwrap());
        let mut line = String::new();
        use std::io::BufRead;
        std::io::BufReader::new(child.0.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let pid = child.0.id();

        let raw_args = argv(pid).expect("child argv");
        assert!(
            raw_args.iter().any(|a| a == payload),
            "underlying argv API must stay unmodified: {raw_args:?}"
        );
        let display = command_line(pid).expect("child command_line");
        assert!(
            display.contains("café\\x1b[31m\\nnext"),
            "command_line must escape controls while preserving Unicode: {display:?}"
        );
        assert!(!display.chars().any(char::is_control), "{display:?}");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_process_table_reports_live_child_ppid_and_tree_descendant() {
        struct ReapGuard(std::process::Child);
        impl Drop for ReapGuard {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }

        let mut cmd = std::process::Command::new("/bin/sh");
        cmd.args(["-c", "echo ready; sleep 10"])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null());
        let mut child = ReapGuard(crate::pty::spawn_locked(&mut cmd).unwrap());
        let mut line = String::new();
        use std::io::BufRead;
        std::io::BufReader::new(child.0.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();

        let me = std::process::id();
        let child_pid = child.0.id();
        let table = process_table();
        let row = table
            .iter()
            .find(|r| r.0 == child_pid)
            .expect("live child must appear in process_table");
        assert_eq!(row.1, me, "KinfoProc e_ppid must match parent PID");

        let tree = ProcessTree::new(&table);
        let desc = tree.descendants(me);
        assert!(
            desc.iter().any(|r| r.0 == child_pid),
            "ProcessTree must find live child {child_pid} under parent {me}"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_process_identity_changes_exec_gen_across_same_name_exec() {
        struct ReapGuard(std::process::Child);
        impl Drop for ReapGuard {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }

        let mut cmd = std::process::Command::new("/bin/sh");
        cmd.args([
            "-c",
            "echo BEFORE; read _; exec /bin/sh -c 'echo AFTER; sleep 10' sh arg2",
        ])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
        let mut child = ReapGuard(crate::pty::spawn_locked(&mut cmd).unwrap());
        let pid = child.0.id();
        let mut reader = std::io::BufReader::new(child.0.stdout.take().unwrap());
        let mut stdin = child.0.stdin.take().unwrap();
        let mut line = String::new();
        use std::io::{BufRead, Write};
        reader.read_line(&mut line).unwrap();
        assert_eq!(line.trim(), "BEFORE");

        let before = process_identity(pid).expect("identity before exec");

        stdin.write_all(b"go\n").unwrap();
        stdin.flush().unwrap();
        line.clear();
        reader.read_line(&mut line).unwrap();
        assert_eq!(line.trim(), "AFTER");

        let after = process_identity(pid).expect("identity after same-name exec");
        assert_eq!(before.comm, after.comm);
        assert_ne!(
            before.exec_gen, after.exec_gen,
            "same-name exec must advance exec_gen"
        );
        assert_ne!(before, after);
    }

    #[test]
    fn listener_addresses_from_lsof() {
        let out = "p100\nf3\ntIPv4\nn127.0.0.1:5173\nf4\ntIPv6\nn[::1]:5173\n\
                   p200\nf3\ntIPv4\nn*:8080\nf4\ntIPv6\nn*:8080\nf5\ntIPv6\nn[::ffff:127.0.0.1]:9000\n";
        let map = parse_lsof_listeners(out);
        let l = |port: u16, address: &str| Listener {
            port,
            address: address.into(),
            v6_only: None,
        };
        assert_eq!(map[&100], vec![l(5173, "127.0.0.1"), l(5173, "::1")]);
        // As /proc/net/tcp{,6} spell them on Linux.
        assert_eq!(
            map[&200],
            vec![l(8080, "0.0.0.0"), l(8080, "::"), l(9000, "127.0.0.1")]
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn environment_a_process_started_with() {
        // Our own process: other processes' environments may be hidden by the system.
        let pid = std::process::id();
        let home = std::env::var("HOME").unwrap();
        assert_eq!(env_var(pid, "HOME"), Some(home));
        assert_eq!(env_var(pid, "THURM_SURELY_UNSET_VARIABLE"), None);
    }

    #[test]
    fn finds_variables_by_whole_name() {
        let env: [&[u8]; 3] = [b"PATHS=x", b"PATH=/usr/bin:/bin", b"EMPTY="];
        assert_eq!(
            find_var(env.into_iter(), "PATH").as_deref(),
            Some("/usr/bin:/bin")
        );
        assert_eq!(find_var(env.into_iter(), "EMPTY").as_deref(), Some(""));
        assert_eq!(find_var(env.into_iter(), "PAT"), None);
    }
}

/// The pid of `pid`'s parent.
#[cfg(target_os = "linux")]
pub fn parent(pid: u32) -> Option<u32> {
    // The first field after the name is field 3; ppid is field 4.
    proc_stat(format!("/proc/{pid}/stat"))?.get(1)?.parse().ok()
}

/// The fields of a `/proc/<pid>/stat` record after the process name, the state first. The
/// name is whatever bytes the process chose (not necessarily UTF-8, and may hold `)` or
/// spaces), so the record is split after its last `)` before anything is decoded.
#[cfg(target_os = "linux")]
fn proc_stat(path: impl AsRef<std::path::Path>) -> Option<Vec<String>> {
    stat_fields(&std::fs::read(path).ok()?)
}

#[cfg(any(target_os = "linux", test))]
fn stat_fields(stat: &[u8]) -> Option<Vec<String>> {
    let close = stat.iter().rposition(|&b| b == b')')?;
    let rest = std::str::from_utf8(&stat[close + 1..]).ok()?;
    Some(rest.split_ascii_whitespace().map(str::to_owned).collect())
}

/// Real and effective uid from the `Uid:` line of a `/proc/<pid>/status` record, read without
/// decoding the rest (its `Name:` line holds the process name's bytes).
#[cfg(any(target_os = "linux", test))]
fn status_uids(status: &[u8]) -> Option<(u32, u32)> {
    let line = status
        .split(|&b| b == b'\n')
        .find_map(|l| l.strip_prefix(b"Uid:"))?;
    let mut parts = std::str::from_utf8(line).ok()?.split_ascii_whitespace();
    let ruid = parts.next()?.parse().ok()?;
    let euid = parts.next()?.parse().ok()?;
    Some((ruid, euid))
}

#[cfg(target_os = "macos")]
pub fn parent(pid: u32) -> Option<u32> {
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of_val(&info) as i32;
    let n = unsafe {
        libc::proc_pidinfo(
            pid as i32,
            libc::PROC_PIDTBSDINFO,
            0,
            (&mut info as *mut libc::proc_bsdinfo).cast(),
            size,
        )
    };
    (n == size).then_some(info.pbi_ppid)
}

/// Process birth, used to distinguish a reused PID from its previous process.
#[cfg(target_os = "linux")]
pub fn process_birth(pid: u32) -> Option<u64> {
    // The first field after the name is field 3; starttime is field 22.
    proc_stat(format!("/proc/{pid}/stat"))?
        .get(19)?
        .parse()
        .ok()
}

/// Like [`process_birth`], but `None` for a process that has exited and not been reaped yet
/// (a zombie keeps its pid and birth until its parent collects it). A thread-group leader that
/// ended with `pthread_exit` shows as a zombie too while its other threads run on: the process
/// is alive as long as one of them is.
#[cfg(target_os = "linux")]
pub fn live_process_birth(pid: u32) -> Option<u64> {
    let fields = proc_stat(format!("/proc/{pid}/stat"))?;
    if !stat_state_is_live(fields.first().map(String::as_str)) && !other_thread_live(pid) {
        return None;
    }
    fields.get(19)?.parse().ok()
}

/// Whether a thread of `pid` other than its leader is still running. Once the whole thread
/// group has exited, only the (zombie) leader is listed.
#[cfg(target_os = "linux")]
fn other_thread_live(pid: u32) -> bool {
    let Ok(tasks) = std::fs::read_dir(format!("/proc/{pid}/task")) else {
        return false;
    };
    let leader = pid.to_string();
    tasks.flatten().any(|t| {
        t.file_name() != leader.as_str()
            && proc_stat(t.path().join("stat"))
                .is_some_and(|f| stat_state_is_live(f.first().map(String::as_str)))
    })
}

/// Whether the state field (the first after the name) of `/proc/<pid>/stat` is a live one:
/// not a zombie (`Z`) or dead (`X`, `x`).
#[cfg(any(target_os = "linux", test))]
fn stat_state_is_live(state: Option<&str>) -> bool {
    !matches!(state, Some("Z" | "X" | "x") | None)
}

#[cfg(target_os = "macos")]
pub fn live_process_birth(pid: u32) -> Option<u64> {
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of_val(&info) as i32;
    let n = unsafe {
        libc::proc_pidinfo(
            pid as i32,
            libc::PROC_PIDTBSDINFO,
            0,
            (&mut info as *mut libc::proc_bsdinfo).cast(),
            size,
        )
    };
    (n == size && info.pbi_status != libc::SZOMB).then(|| {
        info.pbi_start_tvsec
            .saturating_mul(1_000_000)
            .saturating_add(info.pbi_start_tvusec)
    })
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn live_process_birth(pid: u32) -> Option<u64> {
    process_birth(pid)
}

#[cfg(target_os = "macos")]
pub fn process_birth(pid: u32) -> Option<u64> {
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of_val(&info) as i32;
    let n = unsafe {
        libc::proc_pidinfo(
            pid as i32,
            libc::PROC_PIDTBSDINFO,
            0,
            (&mut info as *mut libc::proc_bsdinfo).cast(),
            size,
        )
    };
    (n == size).then(|| {
        info.pbi_start_tvsec
            .saturating_mul(1_000_000)
            .saturating_add(info.pbi_start_tvusec)
    })
}

/// Programs that run the shell on a terminal of their own and relay it to the pane's
/// (`atuin pty-proxy`, `script`).
const PTY_PROXIES: &[&str] = &["atuin", "script"];

/// Whether `name` is one of the known PTY proxy executables.
pub fn is_pty_proxy(name: &str) -> bool {
    PTY_PROXIES.contains(&name)
}

/// Real and effective user IDs of `pid`.
#[cfg(target_os = "linux")]
pub fn process_uids(pid: u32) -> Option<(u32, u32)> {
    status_uids(&std::fs::read(format!("/proc/{pid}/status")).ok()?)
}

/// Lightweight exec-sensitive process identity used to cache [`process_info`] across monitor
/// ticks without missing PID reuse or same-name `exec()` transitions.
///
/// Only platforms whose kernel exposes a per-exec generation counter (macOS
/// `PROC_PIDT_BSDINFOWITHUNIQID.p_idversion`) return `Some` from [`process_identity`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProcessIdentity {
    pub birth: u64,
    pub comm: [u8; 32],
    /// Monotonic per-exec generation from the OS (macOS `p_idversion`).
    pub exec_gen: u32,
}

#[cfg(target_os = "macos")]
#[repr(C)]
struct ProcUniqIdentifierInfo {
    p_uuid: [u8; 16],
    p_uniqueid: u64,
    p_puniqueid: u64,
    p_idversion: i32,
    p_reserve2: u32,
    p_reserve3: u64,
    p_reserve4: u64,
}

#[cfg(target_os = "macos")]
#[repr(C)]
struct ProcBsdInfoWithUniqId {
    pbsd: libc::proc_bsdinfo,
    p_uniqidentifier: ProcUniqIdentifierInfo,
}

#[cfg(target_os = "macos")]
const _: () = {
    assert!(std::mem::size_of::<ProcUniqIdentifierInfo>() == 56);
    assert!(std::mem::offset_of!(ProcUniqIdentifierInfo, p_idversion) == 32);
    assert!(std::mem::size_of::<ProcBsdInfoWithUniqId>() == 192);
    assert!(std::mem::offset_of!(ProcBsdInfoWithUniqId, pbsd) == 0);
    assert!(std::mem::offset_of!(ProcBsdInfoWithUniqId, p_uniqidentifier) == 136);
};

#[cfg(target_os = "macos")]
const PROC_PIDT_BSDINFOWITHUNIQID: libc::c_int = 18;

#[cfg(target_os = "macos")]
pub fn process_identity(pid: u32) -> Option<ProcessIdentity> {
    if pid == 0 || pid > i32::MAX as u32 {
        return None;
    }
    let mut full: ProcBsdInfoWithUniqId = unsafe { std::mem::zeroed() };
    let full_size = std::mem::size_of_val(&full) as i32;
    let n = unsafe {
        libc::proc_pidinfo(
            pid as i32,
            PROC_PIDT_BSDINFOWITHUNIQID,
            0,
            (&mut full as *mut ProcBsdInfoWithUniqId).cast(),
            full_size,
        )
    };
    if n != full_size {
        return None;
    }
    let info = full.pbsd;
    if info.pbi_status == libc::SZOMB {
        return None;
    }
    let birth = info
        .pbi_start_tvsec
        .saturating_mul(1_000_000)
        .saturating_add(info.pbi_start_tvusec);
    let mut comm = [0u8; 32];
    let src: &[libc::c_char] = if info.pbi_name[0] != 0 {
        &info.pbi_name
    } else {
        &info.pbi_comm
    };
    for (dst, &c) in comm.iter_mut().zip(src.iter()) {
        if c == 0 {
            break;
        }
        *dst = c as u8;
    }
    Some(ProcessIdentity {
        birth,
        comm,
        exec_gen: full.p_uniqidentifier.p_idversion as u32,
    })
}

/// Non-macOS platforms (including Linux, where `/proc/<pid>/stat` keeps PID, birth time, and
/// `comm` unchanged across same-name `execve`) return `None` so callers read fresh `argv` from
/// procfs instead of reusing cached arguments across an `exec`.
#[cfg(not(target_os = "macos"))]
pub fn process_identity(_pid: u32) -> Option<ProcessIdentity> {
    None
}

/// Subset of macOS `<sys/sysctl.h>` `struct kinfo_proc` (`sizeof` and field offsets verified
/// for 64-bit Darwin on both arm64 and x86_64), which `libc` does not expose.
#[cfg(target_os = "macos")]
#[repr(C)]
struct KinfoProc {
    _pad0: [u64; 5],
    p_pid: libc::pid_t,
    _pad1: [u8; 199],
    p_comm: [u8; 17],
    _pad2: [u8; 132],
    p_ruid: libc::uid_t,
    _pad3: [u32; 6],
    cr_uid: libc::uid_t,
    _pad4: [u32; 34],
    e_ppid: libc::pid_t,
    _pad5: [u32; 21],
}

#[cfg(target_os = "macos")]
const _: () = {
    assert!(std::mem::size_of::<KinfoProc>() == 648);
    assert!(std::mem::align_of::<KinfoProc>() == 8);
    assert!(std::mem::offset_of!(KinfoProc, p_pid) == 40);
    assert!(std::mem::offset_of!(KinfoProc, p_comm) == 243);
    assert!(std::mem::offset_of!(KinfoProc, p_ruid) == 392);
    assert!(std::mem::offset_of!(KinfoProc, cr_uid) == 420);
    assert!(std::mem::offset_of!(KinfoProc, e_ppid) == 560);
};

#[cfg(target_os = "macos")]
pub fn process_uids(pid: u32) -> Option<(u32, u32)> {
    if pid == 0 || pid > i32::MAX as u32 {
        return None;
    }
    let mut mib = [
        libc::CTL_KERN,
        libc::KERN_PROC,
        libc::KERN_PROC_PID,
        pid as libc::c_int,
    ];
    let mut kp: KinfoProc = unsafe { std::mem::zeroed() };
    let mut size: libc::size_t = std::mem::size_of::<KinfoProc>();
    let rc = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            mib.len() as libc::c_uint,
            (&mut kp as *mut KinfoProc).cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    (rc == 0 && size == std::mem::size_of::<KinfoProc>()).then_some((kp.p_ruid, kp.cr_uid))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn process_uids(_pid: u32) -> Option<(u32, u32)> {
    None
}

/// Full resolved path to `pid`'s executable.
#[cfg(target_os = "linux")]
pub fn exe_path(pid: u32) -> Option<std::path::PathBuf> {
    std::fs::read_link(format!("/proc/{pid}/exe")).ok()
}

#[cfg(target_os = "macos")]
pub fn exe_path(pid: u32) -> Option<std::path::PathBuf> {
    let mut buf = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    let n = unsafe { libc::proc_pidpath(pid as i32, buf.as_mut_ptr().cast(), buf.len() as u32) };
    if n <= 0 {
        return None;
    }
    buf.truncate(n as usize);
    use std::os::unix::ffi::OsStringExt;
    Some(std::path::PathBuf::from(std::ffi::OsString::from_vec(buf)))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn exe_path(_pid: u32) -> Option<std::path::PathBuf> {
    None
}

/// Controlling terminal device number (`rdev`) of `pid`, if it has one.
pub fn controlling_tty(pid: u32) -> Option<u64> {
    job(pid).and_then(|j| j.tty)
}

/// Whether `pid` has the daemon's root directory (what it reported is resolved and run in the
/// daemon's view of the filesystem), and `reference_pid`'s too when that one can be inspected
/// (setuid `login(1)` on macOS cannot).
#[cfg(target_os = "linux")]
pub fn same_root(pid: u32, reference_pid: u32) -> bool {
    roots_agree(
        root_identity(&format!("/proc/{pid}/root")),
        root_identity("/proc/self/root"),
        root_identity(&format!("/proc/{reference_pid}/root")).map(Some),
    )
}

/// The identity of the directory a procfs `root` link leads to: its device and inode, and the
/// mount it is reached through (a bind mount of `/` that leaves out the mounts under it has
/// the same device and inode, but not the same view). Read from one handle on it; `None` when
/// any of it cannot be read.
#[cfg(target_os = "linux")]
fn root_identity(link: &str) -> Option<(u64, u64, u64)> {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    let c = std::ffi::CString::new(link).ok()?;
    let fd = unsafe {
        libc::open(
            c.as_ptr(),
            libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return None;
    }
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd.as_raw_fd(), &mut st) } != 0 {
        return None;
    }
    let info = std::fs::read_to_string(format!("/proc/self/fdinfo/{}", fd.as_raw_fd())).ok()?;
    let mnt_id = fdinfo_mnt_id(&info)?;
    Some((st.st_dev as u64, st.st_ino as u64, mnt_id))
}

/// The `mnt_id:` field of a `/proc/<pid>/fdinfo/<fd>` file.
#[cfg(any(target_os = "linux", test))]
fn fdinfo_mnt_id(info: &str) -> Option<u64> {
    info.lines()
        .find_map(|l| l.strip_prefix("mnt_id:"))
        .and_then(|v| v.trim().parse().ok())
}

/// The rule [`same_root`] applies: the reporter's root must be read and be the daemon's (an
/// unreadable one proves nothing), and a readable reference root (`Some(None)`: read, but not
/// one the daemon can resolve) must be that same root too.
#[cfg(any(target_os = "linux", target_os = "macos", test))]
fn roots_agree<T: PartialEq>(
    reporter: Option<T>,
    daemon: Option<T>,
    reference: Option<Option<T>>,
) -> bool {
    match (reporter, daemon) {
        (Some(r), Some(d)) if r == d => reference.is_none_or(|x| x.as_ref() == Some(&r)),
        _ => false,
    }
}

/// Whether `pid` sees the filesystem through the daemon's mount namespace (a private one can
/// replace a subtree while `/` stays the same). False when either cannot be read.
#[cfg(target_os = "linux")]
pub fn same_mount_ns(pid: u32) -> bool {
    match (
        std::fs::read_link(format!("/proc/{pid}/ns/mnt")),
        std::fs::read_link("/proc/self/ns/mnt"),
    ) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

#[cfg(not(target_os = "linux"))]
pub fn same_mount_ns(_pid: u32) -> bool {
    true
}

/// Session id of `pid`.
pub fn session_id(pid: u32) -> Option<u32> {
    let sid = unsafe { libc::getsid(pid as libc::pid_t) };
    (sid > 0).then_some(sid as u32)
}

/// Session of the terminal behind `fd` (on Linux a PTY master answers for its slave).
pub fn terminal_session(fd: std::os::fd::RawFd) -> Option<u32> {
    let sid = unsafe { libc::tcgetsid(fd) };
    (sid > 0).then_some(sid as u32)
}

#[cfg(target_os = "macos")]
pub fn same_root(pid: u32, reference_pid: u32) -> bool {
    use std::os::unix::fs::MetadataExt;
    /// The root directory's vnode identity: `Some(None)` for the implicit system root (XNU
    /// leaves `pvi_rdir` zeroed when the process never called `chroot`), `None` when it
    /// cannot be read. The stat fields are authoritative; the path XNU rebuilds is not.
    fn root_id(p: u32) -> Option<Option<(u64, u64)>> {
        let mut info: libc::proc_vnodepathinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<libc::proc_vnodepathinfo>() as i32;
        let n = unsafe {
            libc::proc_pidinfo(
                p as i32,
                libc::PROC_PIDVNODEPATHINFO,
                0,
                (&mut info as *mut libc::proc_vnodepathinfo).cast(),
                size,
            )
        };
        if n != size {
            return None;
        }
        let st = &info.pvi_rdir.vip_vi.vi_stat;
        Some((st.vst_ino != 0).then_some((st.vst_dev as u64, st.vst_ino)))
    }
    // The implicit root is `/` as the daemon sees it, provided the daemon's own root is the
    // implicit one (or that same `/`).
    let system_root = || -> Option<(u64, u64)> {
        let m = std::fs::metadata("/").ok()?;
        let slash = (m.dev(), m.ino());
        match root_id(std::process::id())? {
            None => Some(slash),
            Some(own) if own == slash => Some(slash),
            Some(_) => None,
        }
    };
    let resolve = |id: Option<(u64, u64)>| id.or_else(system_root);
    roots_agree(
        root_id(pid).and_then(resolve),
        root_id(std::process::id()).and_then(resolve),
        root_id(reference_pid).map(resolve),
    )
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn same_root(_pid: u32, _reference_pid: u32) -> bool {
    true
}

/// Walks parent pointers from `pid` up toward `stop_at`, until it is reached or the walk ends
/// (pid 1, no readable parent, a cycle). Returns `(ancestors, reached_stop_at)` where
/// `ancestors` starts with `pid`'s parent and includes `stop_at` when reached (`ancestors` is
/// empty and `reached_stop_at` is `true` when `pid == stop_at`). [`MAX_ANCESTRY`] only guards
/// against a parent table changing under the walk: running out of it means "unknown", which
/// callers treat as not a descendant.
pub fn ancestors(pid: u32, stop_at: u32) -> (Vec<u32>, bool) {
    ancestors_with(pid, stop_at, parent)
}

/// Far more hops than any real process tree has.
pub const MAX_ANCESTRY: usize = 4096;

fn ancestors_with(
    pid: u32,
    stop_at: u32,
    parent_of: impl Fn(u32) -> Option<u32>,
) -> (Vec<u32>, bool) {
    if pid == stop_at {
        return (Vec::new(), true);
    }
    let mut chain = Vec::new();
    let mut seen = std::collections::HashSet::new();
    seen.insert(pid);
    let mut cur = pid;
    while chain.len() < MAX_ANCESTRY {
        let Some(ppid) = parent_of(cur) else {
            return (chain, false);
        };
        if ppid == 0 || !seen.insert(ppid) {
            return (chain, false);
        }
        chain.push(ppid);
        if ppid == stop_at {
            return (chain, true);
        }
        if ppid == 1 {
            return (chain, false);
        }
        cur = ppid;
    }
    (chain, false)
}

/// Directories a package manager installs shells and tools into. Their trees belong to the
/// user on some systems (Homebrew's prefix is its admin's, group-writable by `admin`; a
/// single-user Nix store is the user's), so they are trusted when only root, the daemon's user
/// or a group standing for those can change them, rather than only when root owns them.
/// Those groups are root's and macOS's `admin` (whose members can become root anyway); any
/// other group may only write to the Nix store, a sticky directory of root's where its build
/// users cannot replace what they do not own.
const PACKAGE_PREFIXES: &[&str] = &[
    "/opt/homebrew",
    "/usr/local",
    "/home/linuxbrew/.linuxbrew",
    "/nix/store",
    "/run/current-system",
];

/// What [`is_trusted_install`] looks at in a file or directory.
#[derive(Clone, Copy, Debug)]
struct Ownership {
    uid: u32,
    gid: u32,
    mode: u32,
    is_dir: bool,
    is_file: bool,
}

/// Whether the canonical executable `exe` is a trusted installation: owned by root with every
/// directory up to `/` owned by root and writable by nobody else, or, under a package-manager
/// prefix, with the executable and every directory up to `/` changeable by nobody but root and
/// the daemon's user. A program another account (or anyone) can replace is not, wherever it is;
/// one the user put somewhere outside a package prefix is not either.
pub fn is_trusted_install(exe: &std::path::Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let uid = unsafe { libc::geteuid() };
    is_trusted_install_with(exe, uid, |p| {
        std::fs::metadata(p).ok().map(|m| Ownership {
            uid: m.uid(),
            gid: m.gid(),
            mode: m.mode(),
            is_dir: m.is_dir(),
            is_file: m.is_file(),
        })
    })
}

fn is_trusted_install_with(
    exe: &std::path::Path,
    my_uid: u32,
    meta: impl Fn(&std::path::Path) -> Option<Ownership>,
) -> bool {
    if !exe.is_absolute() {
        return false;
    }
    let packaged = PACKAGE_PREFIXES
        .iter()
        .any(|p| exe.starts_with(p) && exe != std::path::Path::new(p));
    let root_only = |m: &Ownership| m.uid == 0 && m.mode & 0o022 == 0;
    // The group may write when it is root's or macOS's `admin` (who can become root anyway);
    // any other only to the Nix store, root's and sticky: its build users can add entries
    // there, but not replace root's (each checked in turn). Not even the user's own group:
    // that nobody else is in it cannot be shown (`gr_mem` leaves out the accounts whose
    // primary group it is, and a directory service may not list every account).
    let admin_gid = if cfg!(target_os = "macos") { 80 } else { 0 };
    let group_may_write = |path: &std::path::Path, m: &Ownership| {
        m.gid == 0
            || m.gid == admin_gid
            || (m.uid == 0
                && m.is_dir
                && m.mode & 0o1000 != 0
                && path == std::path::Path::new("/nix/store"))
    };
    let package_owned = |path: &std::path::Path, m: &Ownership| {
        (m.uid == 0 || m.uid == my_uid)
            && m.mode & 0o002 == 0
            && (m.mode & 0o020 == 0 || group_may_write(path, m))
    };
    let ok = |path: &std::path::Path, m: &Ownership| {
        if packaged {
            package_owned(path, m)
        } else {
            root_only(m)
        }
    };
    let Some(file) = meta(exe) else {
        return false;
    };
    if !file.is_file || !ok(exe, &file) {
        return false;
    }
    exe.ancestors()
        .skip(1)
        .all(|dir| meta(dir).is_some_and(|m| m.is_dir && ok(dir, &m)))
}

/// The process whose working directory represents a pane's active working directory.
///
/// Follows `login(1)`, nested active PTY proxies (e.g. `atuin pty-proxy`, `script`), and nested
/// foreground interactive shells on the pane's TTY to the innermost active shell, without letting
/// a non-interactive foreground job's private `chdir` override the shell's working directory.
/// Panes deliberately launched with a non-shell command keep their own PID.
pub fn cwd_pid(pane_pid: Option<u32>, raw_pgrp: Option<u32>) -> Option<u32> {
    cwd_pid_in(pane_pid, raw_pgrp, &System)
}

fn cwd_pid_in(pane_pid: Option<u32>, raw_pgrp: Option<u32>, procs: &impl Procs) -> Option<u32> {
    let mut current = pane_pid.or(raw_pgrp)?;
    let mut current_fg = raw_pgrp.or_else(|| procs.job(current).and_then(|j| j.tpgid));

    for _ in 0..8 {
        if procs
            .name(current)
            .is_some_and(|n| n.trim_start_matches('-') == "login")
        {
            if let Some((inner, inner_fg)) = current_fg
                .and_then(|fg| inner_proxy_child(fg, procs))
                .or_else(|| inner_proxy_child(current, procs))
                && inner != current
            {
                current = inner;
                current_fg = inner_fg.or_else(|| procs.job(inner).and_then(|j| j.tpgid));
                continue;
            }
            if let Some(shell) = procs.children(current).into_iter().find(|&c| {
                procs
                    .name(c)
                    .is_some_and(|n| is_shell_program(&n) || PTY_PROXIES.contains(&n.as_str()))
            }) {
                current = shell;
                if current_fg.is_none() {
                    current_fg = procs.job(shell).and_then(|j| j.tpgid);
                }
                continue;
            }
        }
        let proxy_match = current_fg
            .and_then(|fg| inner_proxy_child(fg, procs))
            .or_else(|| {
                if current_fg != Some(current) {
                    inner_proxy_child(current, procs)
                } else {
                    None
                }
            });
        if let Some((inner, inner_fg)) = proxy_match
            && inner != current
        {
            current = inner;
            current_fg = inner_fg.or_else(|| procs.job(inner).and_then(|j| j.tpgid));
            continue;
        }
        if let Some(fg) = current_fg
            && let Some(nested) = nested_interactive_shell(current, fg, procs)
            && nested != current
        {
            current = nested;
            continue;
        }
        break;
    }
    Some(current)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ShellInteractivity {
    /// Non-interactive invocation (script file, `-c`/`--command`, `--version`, `--help`, etc.).
    NonInteractive,
    /// Interactive when connected to the pane terminal (for Bash, both stdin and stderr).
    Implicit,
    /// Explicitly forced interactive via `-i` or `--interactive`.
    Explicit,
}

/// Classifies whether `argv` invokes shell `name` interactively (explicitly or implicitly)
/// rather than executing a `-c` command string or script file.
fn classify_shell_argv(name: &str, argv: &[String]) -> ShellInteractivity {
    if !is_shell_program(name) {
        return ShellInteractivity::NonInteractive;
    }
    let Some((_prog, args)) = argv.split_first() else {
        return ShellInteractivity::NonInteractive;
    };
    let base = name.trim_start_matches('-');
    let is_bash = base == "bash";
    let mut i = 0;
    let mut explicit_interactive = false;
    let mut read_stdin = false;
    while i < args.len() {
        let arg = &args[i];
        if arg == "--" {
            if i + 1 < args.len() && !read_stdin {
                return ShellInteractivity::NonInteractive;
            }
            break;
        }
        if arg.starts_with("--") {
            let opt = arg.split('=').next().unwrap_or(arg.as_str());
            match opt {
                "--command" | "--commands" | "--version" | "--help" => {
                    return ShellInteractivity::NonInteractive;
                }
                "--interactive" => explicit_interactive = true,
                "--rcfile" | "--init-file" | "--init-command" | "--config" | "--env-config"
                | "--features" | "--profile"
                    if !arg.contains('=') =>
                {
                    i += 1;
                }
                _ => {}
            }
            i += 1;
            continue;
        }
        if (arg.starts_with('-') || arg.starts_with('+')) && arg.len() > 1 {
            let is_minus = arg.starts_with('-');
            let mut consumed_next = 0usize;
            let chars: Vec<char> = arg[1..].chars().collect();
            for (idx, ch) in chars.iter().copied().enumerate() {
                let is_last = idx + 1 == chars.len();
                match ch {
                    'c' if is_minus || is_bash => return ShellInteractivity::NonInteractive,
                    'i' if is_minus => explicit_interactive = true,
                    's' if is_minus => read_stdin = true,
                    'o' if is_bash || is_last => consumed_next += 1,
                    'O' if is_bash => consumed_next += 1,
                    'C' if is_minus && base == "fish" && is_last => consumed_next += 1,
                    _ => {}
                }
            }
            i += 1 + consumed_next;
            continue;
        }
        // Any positional argument (script path) is non-interactive unless `-s` was passed.
        if !read_stdin {
            return ShellInteractivity::NonInteractive;
        }
        break;
    }
    if explicit_interactive {
        ShellInteractivity::Explicit
    } else if read_stdin && !is_bash {
        ShellInteractivity::NonInteractive
    } else {
        ShellInteractivity::Implicit
    }
}

fn is_interactive_shell(pid: u32, tty: Option<u64>, procs: &impl Procs) -> bool {
    let Some(name) = procs.name(pid) else {
        return false;
    };
    if !is_shell_program(&name) {
        return false;
    }
    let Some(argv) = procs.argv(pid) else {
        return false;
    };
    let interactivity = classify_shell_argv(&name, &argv);
    if interactivity == ShellInteractivity::NonInteractive {
        return false;
    }
    if let Some(tty) = tty {
        let on_pane_tty = |dev: Option<u64>| dev == Some(tty) || dev == procs.dev_tty();
        if !on_pane_tty(procs.stdin(pid)) {
            return false;
        }
        // Bash starts non-interactively without `-i` unless BOTH stdin and stderr are terminals.
        // Stdin must be on the pane terminal, whereas stderr may be any terminal (including a
        // different PTY), though not `/dev/null` or a regular file.
        if interactivity == ShellInteractivity::Implicit
            && name.trim_start_matches('-') == "bash"
            && !procs.stderr_is_tty(pid)
        {
            return false;
        }
    }
    true
}

/// Finds the deepest nested interactive shell descended from `current` on the same controlling
/// terminal along the active foreground path to `fg`.
fn nested_interactive_shell(current: u32, fg: u32, procs: &impl Procs) -> Option<u32> {
    if current == fg {
        return None;
    }
    let tty = procs
        .job(current)
        .and_then(|j| j.tty)
        .or_else(|| procs.job(fg).and_then(|j| j.tty))?;
    let mut parent_of = std::collections::HashMap::new();
    let mut queue = std::collections::VecDeque::from([current]);
    let mut visited = 0usize;
    let mut target = None;
    while let Some(pid) = queue.pop_front() {
        for child in procs.children(pid) {
            if parent_of.contains_key(&child) || child == current {
                continue;
            }
            visited += 1;
            if visited > 64 {
                break;
            }
            let Some(j) = procs.job(child) else {
                continue;
            };
            if j.tty != Some(tty) {
                continue;
            }
            parent_of.insert(child, pid);
            if child == fg || j.pgrp == fg {
                target = Some(child);
                break;
            }
            queue.push_back(child);
        }
        if target.is_some() || visited > 64 {
            break;
        }
    }
    let mut cursor = target?;
    while cursor != current {
        if is_interactive_shell(cursor, Some(tty), procs) {
            return Some(cursor);
        }
        cursor = *parent_of.get(&cursor)?;
    }
    None
}

/// Like [`inner_foreground`], but returns the child process hosted on the proxy's inner terminal
/// (the inner shell itself) together with that inner terminal's foreground group (`Job::tpgid`).
fn inner_proxy_child(pgrp: u32, procs: &impl Procs) -> Option<(u32, Option<u32>)> {
    let mut tty = procs.job(pgrp).and_then(|j| j.tty);
    let mut queue = vec![pgrp];
    let mut visited = 0;
    while let Some(pid) = queue.pop() {
        visited += 1;
        let Some(name) = procs.name(pid).filter(|_| visited <= 16) else {
            continue;
        };
        let proxy = PTY_PROXIES.contains(&name.as_str());
        if !proxy && !is_shell(&name) {
            continue;
        }
        let (own, others): (Vec<_>, Vec<_>) = procs
            .children(pid)
            .into_iter()
            .filter_map(|c| Some((c, procs.job(c)?)))
            .partition(|(_, j)| j.pgrp == pgrp);
        for (child, j) in own {
            if let Some(t) = j.tty
                && *tty.get_or_insert(t) == t
            {
                queue.push(child);
            }
        }
        if !proxy || tty.is_none() {
            continue;
        }
        let input = procs.stdin(pid);
        if input != tty && input != procs.dev_tty() {
            continue;
        }
        for (child, j) in others {
            if j.tty.is_some() && j.tty != tty {
                return Some((child, j.tpgid));
            }
        }
    }
    None
}

/// The foreground group of the pane's terminal (`pgrp`), seen through PTY proxies. While a
/// proxy runs, its shell and everything that shell starts are on the proxy's terminal, and
/// the pane's shows the proxy's group in front (login(1) and `atuin pty-proxy` under it). So
/// follow the shells and proxies of that group to a proxy that reads the pane's terminal, and
/// take the foreground group of the terminal it runs its child on (again, for a proxy behind
/// a proxy). Anything else in front (Neovim with a `:terminal` open) is what runs.
pub fn behind_proxy(pgrp: u32) -> u32 {
    behind_proxy_in(pgrp, &System)
}

fn behind_proxy_in(pgrp: u32, procs: &impl Procs) -> u32 {
    let mut fg = pgrp;
    for _ in 0..4 {
        match inner_foreground(fg, procs) {
            Some(inner) if inner != fg => fg = inner,
            _ => break,
        }
    }
    fg
}

fn inner_foreground(pgrp: u32, procs: &impl Procs) -> Option<u32> {
    // The pane's terminal. login(1) runs as root and tells us nothing: the next process of its
    // group does.
    let mut tty = procs.job(pgrp).and_then(|j| j.tty);
    let mut queue = vec![pgrp];
    let mut visited = 0;
    while let Some(pid) = queue.pop() {
        visited += 1;
        let Some(name) = procs.name(pid).filter(|_| visited <= 16) else {
            continue;
        };
        let proxy = PTY_PROXIES.contains(&name.as_str());
        if !proxy && !is_shell(&name) {
            continue;
        }
        // The group's own processes first: the shell's jobs are not what it relays, and a
        // process of the group tells the terminal when the leader didn't.
        let (own, others): (Vec<_>, Vec<_>) = procs
            .children(pid)
            .into_iter()
            .filter_map(|c| Some((c, procs.job(c)?)))
            .partition(|(_, j)| j.pgrp == pgrp);
        for (child, j) in own {
            if let Some(t) = j.tty
                && *tty.get_or_insert(t) == t
            {
                queue.push(child);
            }
        }
        // Only a proxy relays another terminal, and only one that reads the pane's: a shell's
        // own children on other terminals, or a proxy left running in the background without
        // its input, are not what is in front. Its input may be /dev/tty, its controlling
        // terminal, which is the pane's (`atuin init` runs it so when its input isn't one).
        if !proxy || tty.is_none() {
            continue;
        }
        let input = procs.stdin(pid);
        if input != tty && input != procs.dev_tty() {
            continue;
        }
        for (_, j) in others {
            if j.tty.is_some()
                && j.tty != tty
                && let Some(inner) = j.tpgid
            {
                return Some(inner);
            }
        }
    }
    None
}

/// What [`behind_proxy`] and [`cwd_pid`] ask about processes.
trait Procs {
    fn name(&self, pid: u32) -> Option<String>;
    fn argv(&self, pid: u32) -> Option<Vec<String>>;
    fn job(&self, pid: u32) -> Option<Job>;
    fn children(&self, pid: u32) -> Vec<u32>;
    /// The device `pid`'s standard input is (a terminal's, `/dev/null`'s), if it is one.
    fn stdin(&self, pid: u32) -> Option<u64>;
    /// Whether `pid`'s standard error is a terminal (any TTY/PTY, not `/dev/null` or a file).
    fn stderr_is_tty(&self, pid: u32) -> bool {
        self.stdin(pid).is_some()
    }
    /// The device of `/dev/tty`.
    fn dev_tty(&self) -> Option<u64>;
}

/// This machine's processes.
struct System;

impl Procs for System {
    fn name(&self, pid: u32) -> Option<String> {
        name(pid)
    }
    fn argv(&self, pid: u32) -> Option<Vec<String>> {
        argv(pid)
    }
    fn job(&self, pid: u32) -> Option<Job> {
        job(pid)
    }
    fn children(&self, pid: u32) -> Vec<u32> {
        children(pid)
    }
    fn stdin(&self, pid: u32) -> Option<u64> {
        stdin_tty(pid)
    }
    fn stderr_is_tty(&self, pid: u32) -> bool {
        stderr_is_tty(pid)
    }
    fn dev_tty(&self) -> Option<u64> {
        use std::os::unix::fs::MetadataExt;
        static DEV_TTY: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
        *DEV_TTY.get_or_init(|| std::fs::metadata("/dev/tty").ok().map(|m| m.rdev()))
    }
}

/// A process's group, its controlling terminal and that terminal's foreground group.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Job {
    pgrp: u32,
    tty: Option<u64>,
    tpgid: Option<u32>,
}

#[cfg(target_os = "linux")]
fn job(pid: u32) -> Option<Job> {
    // After the name: state ppid pgrp session tty_nr tpgid.
    let f = proc_stat(format!("/proc/{pid}/stat"))?;
    let num = |i: usize| f.get(i)?.parse::<i64>().ok();
    Some(Job {
        pgrp: num(2)? as u32,
        tty: num(4).filter(|&t| t != 0).map(|t| t as u64),
        tpgid: num(5).filter(|&t| t > 0).map(|t| t as u32),
    })
}

#[cfg(target_os = "linux")]
fn children(pid: u32) -> Vec<u32> {
    // Each thread lists the children it started.
    let Ok(tasks) = std::fs::read_dir(format!("/proc/{pid}/task")) else {
        return Vec::new();
    };
    tasks
        .flatten()
        .filter_map(|t| std::fs::read_to_string(t.path().join("children")).ok())
        .flat_map(|s| {
            s.split_whitespace()
                .filter_map(|p| p.parse().ok())
                .collect::<Vec<u32>>()
        })
        .collect()
}

#[cfg(target_os = "macos")]
fn job(pid: u32) -> Option<Job> {
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of_val(&info) as i32;
    let n = unsafe {
        libc::proc_pidinfo(
            pid as i32,
            libc::PROC_PIDTBSDINFO,
            0,
            (&mut info as *mut libc::proc_bsdinfo).cast(),
            size,
        )
    };
    // No terminal: e_tdev is NODEV and e_tpgid 0.
    (n == size).then_some(Job {
        pgrp: info.pbi_pgid,
        tty: (info.e_tdev != u32::MAX).then_some(info.e_tdev as u64),
        tpgid: (info.e_tpgid != 0).then_some(info.e_tpgid),
    })
}

#[cfg(target_os = "macos")]
fn children(pid: u32) -> Vec<u32> {
    let mut pids = [0 as libc::pid_t; 64];
    let n = unsafe {
        libc::proc_listchildpids(
            pid as i32,
            pids.as_mut_ptr().cast(),
            std::mem::size_of_val(&pids) as i32,
        )
    };
    pids[..n.clamp(0, pids.len() as i32) as usize]
        .iter()
        .map(|&p| p as u32)
        .collect()
}

#[cfg(target_os = "linux")]
fn stdin_tty(pid: u32) -> Option<u64> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    let m = std::fs::metadata(format!("/proc/{pid}/fd/0")).ok()?;
    m.file_type().is_char_device().then_some(m.rdev())
}

#[cfg(target_os = "linux")]
fn is_linux_tty_device(rdev: u64, link_target: Option<&[u8]>) -> bool {
    #[allow(clippy::unnecessary_cast)]
    let dev = rdev as libc::dev_t;
    match libc::major(dev) {
        // Legacy BSD PTY slaves (3), virtual/serial TTYs (4), Unix98 PTY slaves (136..=143),
        // and Linux hypervisor console TTYs (`hvc*`, major 229).
        3 | 4 | 136..=143 | 229 => true,
        // `/dev/tty` (5, 0) and `/dev/console` (5, 1); explicitly excludes `/dev/ptmx` (5, 2).
        5 => matches!(libc::minor(dev), 0 | 1),
        // USB/ACM/ARM/Xen/virtio serial TTY drivers whose procfs link names a terminal device.
        _ => link_target.is_some_and(|p| {
            p == b"/dev/console" || p.starts_with(b"/dev/pts/") || p.starts_with(b"/dev/tty")
        }),
    }
}

#[cfg(target_os = "linux")]
fn stderr_is_tty(pid: u32) -> bool {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    let path = format!("/proc/{pid}/fd/2");
    let Ok(m) = std::fs::metadata(&path) else {
        return false;
    };
    if !m.file_type().is_char_device() {
        return false;
    }
    let link = std::fs::read_link(&path).ok();
    is_linux_tty_device(m.rdev(), link.as_deref().map(|p| p.as_os_str().as_bytes()))
}

/// `struct vnode_fdinfowithpath` (`proc_fileinfo`, then the vnode), which libc lacks.
#[cfg(target_os = "macos")]
#[repr(C)]
struct VnodeFdInfo {
    openflags: u32,
    status: u32,
    offset: libc::off_t,
    kind: i32,
    guardflags: u32,
    vnode: libc::vnode_info_path,
}

// As <sys/proc_info.h> lays it out (`sizeof`, then `offsetof` `pvip` and the fields read).
#[cfg(target_os = "macos")]
const _: () = {
    assert!(std::mem::size_of::<VnodeFdInfo>() == 1200);
    assert!(std::mem::offset_of!(VnodeFdInfo, vnode) == 24);
    assert!(std::mem::offset_of!(VnodeFdInfo, vnode.vip_vi.vi_stat.vst_mode) == 28);
    assert!(std::mem::offset_of!(VnodeFdInfo, vnode.vip_vi.vi_stat.vst_rdev) == 140);
    assert!(std::mem::offset_of!(VnodeFdInfo, vnode.vip_path) == 176);
};

#[cfg(target_os = "macos")]
const PROC_PIDFDVNODEPATHINFO: libc::c_int = 2;

#[cfg(target_os = "macos")]
fn fd_vnode_info(pid: u32, fd: libc::c_int) -> Option<VnodeFdInfo> {
    let mut info: VnodeFdInfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of_val(&info) as i32;
    let n = unsafe {
        libc::proc_pidfdinfo(
            pid as i32,
            fd,
            PROC_PIDFDVNODEPATHINFO,
            (&mut info as *mut VnodeFdInfo).cast(),
            size,
        )
    };
    (n == size).then_some(info)
}

#[cfg(target_os = "macos")]
fn stdin_tty(pid: u32) -> Option<u64> {
    let info = fd_vnode_info(pid, 0)?;
    let stat = &info.vnode.vip_vi.vi_stat;
    (stat.vst_mode & libc::S_IFMT == libc::S_IFCHR).then_some(stat.vst_rdev as u64)
}

#[cfg(target_os = "macos")]
fn is_macos_tty_path(path: &[u8]) -> bool {
    path == b"/dev/console" || path.starts_with(b"/dev/tty") || path.starts_with(b"/dev/cu.")
}

#[cfg(target_os = "macos")]
fn stderr_is_tty(pid: u32) -> bool {
    let Some(info) = fd_vnode_info(pid, 2) else {
        return false;
    };
    let stat = &info.vnode.vip_vi.vi_stat;
    if stat.vst_mode & libc::S_IFMT != libc::S_IFCHR {
        return false;
    }
    let bytes: Vec<u8> = info
        .vnode
        .vip_path
        .iter()
        .flatten()
        .take_while(|&&c| c != 0)
        .map(|&c| c as u8)
        .collect();
    is_macos_tty_path(&bytes)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn job(_pid: u32) -> Option<Job> {
    None
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn stdin_tty(_pid: u32) -> Option<u64> {
    None
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn stderr_is_tty(_pid: u32) -> bool {
    false
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn children(_pid: u32) -> Vec<u32> {
    Vec::new()
}

/// Read the agent's identity and confirm that it belongs to the pane's foreground.
pub fn report_owner(pid: u32, foreground: Option<u32>) -> Result<(u64, u32), String> {
    if pid == 0 || pid > i32::MAX as u32 {
        return Err("invalid owner PID".into());
    }
    let birth = process_birth(pid).ok_or("cannot read the report owner's process")?;
    let pgrp = unsafe { libc::getpgid(pid as i32) };
    if pgrp <= 0 || Some(pgrp as u32) != foreground {
        return Err("report owner is not in the pane's foreground process group".into());
    }
    if process_info(pid).is_none_or(|p| is_shell(&p.name)) {
        return Err("report owner must be an agent process, not a shell".into());
    }
    Ok((birth, pgrp as u32))
}
