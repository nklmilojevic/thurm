//! Bounded, symlink-safe permission policy audit log (`<state_dir>/policy-audit.json`).
//!
//! Locking discipline (mirrors [`crate::daemon::todos::TodoStore`]):
//! - Never perform disk I/O while holding `Daemon::policy_audit`.
//! - Never acquire `Daemon::panes` or `Daemon::clients` while holding `Daemon::policy_audit`.
//! - Writes are coalesced via `Daemon::policy_audit_save_pending` onto `save_pool` and serialized
//!   under `Daemon::policy_audit_save_lock`.
//!
//! Filesystem hardening:
//! - Enforces `0o700` state directory and `0o600` file mode.
//! - Uses `O_NOFOLLOW` + `openat` + `fstatat(AT_SYMLINK_NOFOLLOW)` + `renameat` (refusing symlinks
//!   on both the state directory and `policy-audit.json`).
//! - Uses `flock(LOCK_EX)` on `.policy-audit.lock` around read-modify-write / atomic replacement.
//! - Uses `fsync` on the temporary file and parent directory around `renameat`.
//! - Bounded reads (`<= 16 MiB`, never `mmap`).

use std::collections::VecDeque;
use std::ffi::CString;
use std::fs::File;
use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use thurm_config::{MAX_POLICY_AUDIT_ENTRIES, MIN_POLICY_AUDIT_ENTRIES};
use thurm_proto::{PaneId, PolicyAuditEntry, PolicyAuditQuery, PolicyDecisionKind};

const AUDIT_FILE: &str = "policy-audit.json";
const AUDIT_LOCK_FILE: &str = ".policy-audit.lock";
const AUDIT_VERSION: u32 = 1;
const MAX_AUDIT_FILE_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_AUDIT_VERBATIM_BYTES: usize = 2048;
const MAX_AUDIT_SHORT_BYTES: usize = 128;
const MAX_AUDIT_PATH_BYTES: usize = 1024;
const DEFAULT_QUERY_LIMIT: usize = 50;
const MAX_QUERY_LIMIT: usize = 1000;

#[derive(Serialize, Deserialize)]
struct PersistedAudit {
    #[serde(default = "default_version")]
    version: u32,
    #[serde(default = "default_next_id")]
    next_id: u64,
    #[serde(default)]
    entries: Vec<PolicyAuditEntry>,
}

fn default_version() -> u32 {
    AUDIT_VERSION
}

fn default_next_id() -> u64 {
    1
}

/// Input parameters for recording a new [`PolicyAuditEntry`].
pub struct NewAuditEntry {
    pub pane: PaneId,
    pub agent: String,
    pub workspace: Option<String>,
    pub repo_root: Option<String>,
    pub tool: Option<String>,
    pub verbatim_request: Option<String>,
    pub decision: PolicyDecisionKind,
    pub rule_name: Option<String>,
    pub safety_override: Option<String>,
    pub escalated: bool,
}

/// In-memory bounded FIFO store backed by `<state_dir>/policy-audit.json`.
pub struct PolicyAuditStore {
    state_dir: PathBuf,
    next_id: u64,
    max_entries: usize,
    entries: VecDeque<PolicyAuditEntry>,
}

impl PolicyAuditStore {
    pub fn load(state_dir: &Path, max_entries: usize) -> Self {
        let cap = clamp_max_entries(max_entries);
        let mut store = Self {
            state_dir: state_dir.to_path_buf(),
            next_id: 1,
            max_entries: cap,
            entries: VecDeque::new(),
        };
        match read_audit_file(state_dir) {
            Ok(Some(raw)) => match serde_json::from_slice::<PersistedAudit>(&raw) {
                Ok(parsed) if parsed.version == AUDIT_VERSION => {
                    let mut entries: VecDeque<PolicyAuditEntry> =
                        parsed.entries.into_iter().collect();
                    while entries.len() > cap {
                        entries.pop_front();
                    }
                    let min_next = entries
                        .iter()
                        .map(|e| e.id)
                        .max()
                        .unwrap_or(0)
                        .saturating_add(1);
                    store.next_id = parsed.next_id.max(min_next).max(1);
                    store.entries = entries;
                }
                Ok(parsed) => {
                    log::warn!(
                        "ignoring {} with unsupported version {}",
                        state_dir.join(AUDIT_FILE).display(),
                        parsed.version
                    );
                }
                Err(e) => {
                    log::warn!(
                        "ignoring unreadable {}: {e}",
                        state_dir.join(AUDIT_FILE).display()
                    );
                }
            },
            Ok(None) => {}
            Err(e) => {
                log::warn!(
                    "skipping unsafe {}: {e}",
                    state_dir.join(AUDIT_FILE).display()
                );
            }
        }
        store
    }

    pub fn set_max_entries(&mut self, max_entries: usize) -> bool {
        let cap = clamp_max_entries(max_entries);
        self.max_entries = cap;
        let mut trimmed = false;
        while self.entries.len() > self.max_entries {
            self.entries.pop_front();
            trimmed = true;
        }
        trimmed
    }

    pub fn record(&mut self, input: NewAuditEntry) -> PolicyAuditEntry {
        let id = self.next_id.max(1);
        self.next_id = id.saturating_add(1);

        let entry = PolicyAuditEntry {
            id,
            timestamp_ms: now_ms(),
            pane: input.pane,
            agent: truncate_utf8(&input.agent, MAX_AUDIT_SHORT_BYTES),
            workspace: input
                .workspace
                .map(|s| truncate_utf8(&s, MAX_AUDIT_PATH_BYTES)),
            repo_root: input
                .repo_root
                .map(|s| truncate_utf8(&s, MAX_AUDIT_PATH_BYTES)),
            tool: input.tool.map(|s| truncate_utf8(&s, MAX_AUDIT_SHORT_BYTES)),
            verbatim_request: input
                .verbatim_request
                .map(|s| truncate_utf8(&s, MAX_AUDIT_VERBATIM_BYTES)),
            decision: input.decision,
            rule_name: input
                .rule_name
                .map(|s| truncate_utf8(&s, MAX_AUDIT_SHORT_BYTES)),
            safety_override: input
                .safety_override
                .map(|s| truncate_utf8(&s, MAX_AUDIT_SHORT_BYTES)),
            escalated: input.escalated,
        };

        while self.entries.len() >= self.max_entries {
            self.entries.pop_front();
        }
        self.entries.push_back(entry.clone());
        entry
    }

    pub fn query(&self, query: &PolicyAuditQuery) -> Vec<PolicyAuditEntry> {
        let limit = query
            .limit
            .map(|l| (l as usize).clamp(1, MAX_QUERY_LIMIT))
            .unwrap_or(DEFAULT_QUERY_LIMIT);
        self.entries
            .iter()
            .rev()
            .filter(|e| query.pane.is_none_or(|p| e.pane == p))
            .filter(|e| query.decision.is_none_or(|d| e.decision == d))
            .take(limit)
            .cloned()
            .collect()
    }

    pub fn clear(&mut self) -> bool {
        let had = !self.entries.is_empty();
        self.entries.clear();
        had
    }

    pub fn snapshot(&self) -> Result<(PathBuf, Vec<u8>), String> {
        let payload = PersistedAudit {
            version: AUDIT_VERSION,
            next_id: self.next_id,
            entries: self.entries.iter().cloned().collect(),
        };
        let bytes =
            serde_json::to_vec(&payload).map_err(|e| format!("serialize policy audit: {e}"))?;
        Ok((self.state_dir.clone(), bytes))
    }
}

fn clamp_max_entries(n: usize) -> usize {
    n.clamp(MIN_POLICY_AUDIT_ENTRIES, MAX_POLICY_AUDIT_ENTRIES)
}

fn truncate_utf8(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_owned()
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis().min(u64::MAX as u128) as u64)
}

fn cstr_from_os(s: &std::ffi::OsStr) -> io::Result<CString> {
    CString::new(s.as_bytes()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "path contains interior NUL byte",
        )
    })
}

fn ensure_private_state_dir(dir: &Path) -> io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    match std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
    {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    let meta = std::fs::symlink_metadata(dir)?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "refusing symlinked or non-directory state_dir",
        ));
    }
    if meta.uid() == unsafe { libc::geteuid() } && (meta.mode() & 0o077) != 0 {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn open_dir_nofollow(dir: &Path) -> io::Result<OwnedFd> {
    let c_dir = cstr_from_os(dir.as_os_str())?;
    let fd = unsafe {
        libc::open(
            c_dir.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn lock_audit_dir(dir_fd: &OwnedFd) -> io::Result<OwnedFd> {
    let c_lock = CString::new(AUDIT_LOCK_FILE).expect("static lock name");
    let fd = unsafe {
        libc::openat(
            dir_fd.as_raw_fd(),
            c_lock.as_ptr(),
            libc::O_RDWR | libc::O_CREAT | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o600 as libc::c_uint,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(owned.as_raw_fd(), &mut st) } != 0 {
        return Err(io::Error::last_os_error());
    }
    if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "audit lock file is not a regular file",
        ));
    }
    loop {
        if unsafe { libc::flock(owned.as_raw_fd(), libc::LOCK_EX) } == 0 {
            break;
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        return Err(err);
    }
    Ok(owned)
}

fn read_audit_file(state_dir: &Path) -> io::Result<Option<Vec<u8>>> {
    let dir_fd = match open_dir_nofollow(state_dir) {
        Ok(fd) => fd,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let _lock = lock_audit_dir(&dir_fd)?;
    let c_name = CString::new(AUDIT_FILE).expect("static file name");
    let fd = unsafe {
        libc::openat(
            dir_fd.as_raw_fd(),
            c_name.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::NotFound {
            return Ok(None);
        }
        return Err(err);
    }
    let file = unsafe { File::from_raw_fd(fd) };
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(file.as_raw_fd(), &mut st) } != 0 {
        return Err(io::Error::last_os_error());
    }
    if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "policy-audit.json is not a regular file",
        ));
    }
    if st.st_uid != unsafe { libc::geteuid() } {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "policy-audit.json has wrong owner",
        ));
    }
    let mut buf = Vec::new();
    file.take((MAX_AUDIT_FILE_BYTES as u64).saturating_add(1))
        .read_to_end(&mut buf)?;
    if buf.len() > MAX_AUDIT_FILE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "policy-audit.json exceeds size cap",
        ));
    }
    Ok(Some(buf))
}

/// Atomically writes `data` to `<state_dir>/policy-audit.json` with `0o700` dir, `0o600` file,
/// `O_NOFOLLOW`, `flock`, `fsync`, and `renameat`.
pub fn write_audit_snapshot(state_dir: &Path, data: &[u8]) -> io::Result<()> {
    ensure_private_state_dir(state_dir)?;
    let dir_fd = open_dir_nofollow(state_dir)?;
    let _lock = lock_audit_dir(&dir_fd)?;

    let c_dst = CString::new(AUDIT_FILE).expect("static audit filename");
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
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "refusing to replace symlinked or non-regular policy-audit.json",
            ));
        }
    } else {
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::NotFound {
            return Err(err);
        }
    }

    static SEQ: AtomicU64 = AtomicU64::new(0);
    let (tmp_fd, c_tmp) = {
        let mut created = None;
        for _ in 0..64 {
            let seq = SEQ.fetch_add(1, Ordering::Relaxed);
            let tmp_name = format!(".{AUDIT_FILE}.tmp.{}-{seq}", std::process::id());
            let c_tmp = CString::new(tmp_name.as_bytes()).expect("valid tmp name");
            let fd = unsafe {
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
            if fd >= 0 {
                created = Some((unsafe { OwnedFd::from_raw_fd(fd) }, c_tmp));
                break;
            }
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::AlreadyExists {
                continue;
            }
            return Err(err);
        }
        created.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::AlreadyExists,
                "could not allocate unique temp file for policy-audit.json",
            )
        })?
    };

    let res = (|| -> io::Result<()> {
        if unsafe { libc::fchmod(tmp_fd.as_raw_fd(), 0o600 as libc::mode_t) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let mut written = 0usize;
        while written < data.len() {
            let n = unsafe {
                libc::write(
                    tmp_fd.as_raw_fd(),
                    data[written..].as_ptr().cast(),
                    data.len() - written,
                )
            };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            }
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "write returned 0 bytes",
                ));
            }
            written += n as usize;
        }
        if unsafe { libc::fsync(tmp_fd.as_raw_fd()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let raw_fd = tmp_fd.into_raw_fd();
        if unsafe { libc::close(raw_fd) } != 0 {
            return Err(io::Error::last_os_error());
        }
        if unsafe {
            libc::renameat(
                dir_fd.as_raw_fd(),
                c_tmp.as_ptr(),
                dir_fd.as_raw_fd(),
                c_dst.as_ptr(),
            )
        } != 0
        {
            return Err(io::Error::last_os_error());
        }
        if unsafe { libc::fsync(dir_fd.as_raw_fd()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    })();

    if res.is_err() {
        unsafe { libc::unlinkat(dir_fd.as_raw_fd(), c_tmp.as_ptr(), 0) };
    }
    res
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn sample_input(pane: PaneId, verbatim: Option<&str>) -> NewAuditEntry {
        NewAuditEntry {
            pane,
            agent: "claude".into(),
            workspace: Some("work".into()),
            repo_root: Some("/tmp/repo".into()),
            tool: Some("Bash".into()),
            verbatim_request: verbatim.map(str::to_owned),
            decision: PolicyDecisionKind::Allow,
            rule_name: Some("allow-test".into()),
            safety_override: None,
            escalated: false,
        }
    }

    #[test]
    fn enforces_fifo_cap_truncation_permissions_and_reload() {
        let dir = std::env::temp_dir().join(format!("thurm-audit-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let state_dir = dir.join("state");

        let mut store = PolicyAuditStore::load(&state_dir, 10);
        for i in 0..15 {
            let text = if i == 14 {
                "x".repeat(3000)
            } else {
                format!("Bash: echo {i}")
            };
            store.record(sample_input(i as PaneId + 1, Some(&text)));
        }

        let all = store.query(&PolicyAuditQuery {
            pane: None,
            decision: None,
            limit: Some(100),
        });
        assert_eq!(all.len(), 10);
        // Newest-first order, ids 15 down to 6.
        assert_eq!(all[0].id, 15);
        assert_eq!(all[9].id, 6);
        assert_eq!(
            all[0].verbatim_request.as_ref().unwrap().len(),
            MAX_AUDIT_VERBATIM_BYTES
        );

        let (sd, bytes) = store.snapshot().unwrap();
        write_audit_snapshot(&sd, &bytes).unwrap();

        assert_eq!(
            std::fs::metadata(&state_dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            std::fs::metadata(state_dir.join(AUDIT_FILE))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );

        let reloaded = PolicyAuditStore::load(&state_dir, 10);
        let q = reloaded.query(&PolicyAuditQuery::default());
        assert_eq!(q.len(), 10);
        assert_eq!(q[0].id, 15);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn refuses_symlinked_audit_file_and_symlinked_state_dir() {
        let dir = std::env::temp_dir().join(format!("thurm-audit-sym-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let state_dir = dir.join("state");
        std::fs::create_dir_all(&state_dir).unwrap();

        let target = dir.join("secret.txt");
        std::fs::write(&target, b"untouched").unwrap();
        std::os::unix::fs::symlink(&target, state_dir.join(AUDIT_FILE)).unwrap();

        let err = write_audit_snapshot(&state_dir, b"{}").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(std::fs::read(&target).unwrap(), b"untouched");

        let real_state = dir.join("real_state");
        std::fs::create_dir_all(&real_state).unwrap();
        let sym_state = dir.join("sym_state");
        std::os::unix::fs::symlink(&real_state, &sym_state).unwrap();
        let err = write_audit_snapshot(&sym_state, b"{}").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
