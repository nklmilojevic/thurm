//! Fail-closed peer-ID allowlist and optional shared-token access control for `thurm-iroh-relay`.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::str::FromStr as _;
use std::sync::Arc;
use std::time::{Duration, Instant};

use iroh_base::EndpointId;
use iroh_relay::server::clients::Clients;
use iroh_relay::server::{Access, AccessControl, ClientRequest, ConnectionId};
use parking_lot::Mutex;
use subtle::ConstantTimeEq as _;
use zeroize::Zeroizing;

/// Upper bound on an allowlist file so a misconfigured path cannot OOM the relay.
const MAX_ALLOWLIST_FILE_BYTES: u64 = 1024 * 1024;
/// Minimum interval between reload reads when checking `allow_peers_file`.
pub const RELOAD_INTERVAL: Duration = Duration::from_secs(2);
/// Default maximum age of a published allowlist file snapshot before file-only peers fail closed.
const DEFAULT_MAX_SNAPSHOT_AGE: Duration = Duration::from_secs(10);

struct AccessState {
    last_loaded: Instant,
    /// `None` means the most recent load failed (fail closed).
    file_peers: Option<HashSet<EndpointId>>,
    /// Currently admitted connections tracked for active revocation when `allow_peers_file`
    /// changes or becomes unreadable.
    connected: HashMap<EndpointId, HashSet<ConnectionId>>,
}

/// Fail-closed [`AccessControl`] enforcing:
/// 1. Optional peer-ID allowlist (union of static `allow_peers` and live-reloaded
///    `allow_peers_file`; fails closed if `allow_peers_file` becomes unreadable, symlinked,
///    oversized, stale, or contains invalid entries, and disconnects active file-only peers on
///    removal).
/// 2. Optional constant-time bearer token read from an environment variable (never argv).
///
/// File I/O never runs inside `on_connect` or while holding `state`: a blocking reload worker
/// reads and parses `allow_peers_file` outside the lock, publishes the snapshot in a short
/// critical section, and disconnects only the specific `ConnectionId`s covered by that decision.
pub struct ThurmAccessControl {
    static_peers: HashSet<EndpointId>,
    restrict_peers: bool,
    allow_peers_file: Option<PathBuf>,
    max_snapshot_age: Duration,
    /// Serializes blocking allowlist file reads + snapshot publication so overlapping reloads
    /// (e.g. periodic reconciler + `reconcile_now`) can never publish an older read over a newer
    /// revocation snapshot. Never acquired by `on_connect`.
    reload_lock: Mutex<()>,
    state: Mutex<AccessState>,
    access_token: Option<Zeroizing<String>>,
}

impl std::fmt::Debug for ThurmAccessControl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let state = self.state.lock();
        f.debug_struct("ThurmAccessControl")
            .field("restrict_peers", &self.restrict_peers)
            .field("static_peers_count", &self.static_peers.len())
            .field("has_allow_peers_file", &self.allow_peers_file.is_some())
            .field("connected_endpoints", &state.connected.len())
            .field("has_access_token", &self.access_token.is_some())
            .finish()
    }
}

impl ThurmAccessControl {
    /// Builds a fail-closed access controller.
    ///
    /// When `allow_peers_file` is provided, it is read and validated immediately so startup fails
    /// fast on a bad path, FIFO, symlink, permission error, or syntax error.
    pub fn new(
        static_peers: HashSet<EndpointId>,
        allow_peers_file: Option<PathBuf>,
        access_token: Option<Zeroizing<String>>,
        allow_all_unauthenticated: bool,
    ) -> Result<Arc<Self>, String> {
        Self::with_max_snapshot_age(
            static_peers,
            allow_peers_file,
            access_token,
            allow_all_unauthenticated,
            DEFAULT_MAX_SNAPSHOT_AGE,
        )
    }

    pub fn with_max_snapshot_age(
        static_peers: HashSet<EndpointId>,
        allow_peers_file: Option<PathBuf>,
        access_token: Option<Zeroizing<String>>,
        allow_all_unauthenticated: bool,
        max_snapshot_age: Duration,
    ) -> Result<Arc<Self>, String> {
        if let Some(ref tok) = access_token
            && tok.is_empty()
        {
            return Err("access token cannot be empty".into());
        }

        let restrict_peers = !static_peers.is_empty() || allow_peers_file.is_some();
        if !restrict_peers && access_token.is_none() && !allow_all_unauthenticated {
            return Err(
                "refusing to run an open relay without access control: configure allow_peers, \
                 allow_peers_file, access_token_env, or pass --allow-all explicitly"
                    .into(),
            );
        }

        let file_peers = match allow_peers_file.as_deref() {
            Some(path) => Some(read_allowlist_file(path)?),
            None => None,
        };

        Ok(Arc::new(Self {
            static_peers,
            restrict_peers,
            allow_peers_file,
            max_snapshot_age,
            reload_lock: Mutex::new(()),
            state: Mutex::new(AccessState {
                last_loaded: Instant::now(),
                file_peers,
                connected: HashMap::new(),
            }),
            access_token,
        }))
    }

    pub fn has_allow_peers_file(&self) -> bool {
        self.allow_peers_file.is_some()
    }

    /// Reads and parses `allow_peers_file` completely outside `self.state`, serialized by
    /// `self.reload_lock` so concurrent callers cannot publish stale reads out of order, then
    /// publishes the resulting snapshot in a short critical section. Safe to call from
    /// `spawn_blocking`.
    pub fn reload_allowlist_blocking(&self) {
        let Some(ref path) = self.allow_peers_file else {
            return;
        };
        let _reload = self.reload_lock.lock();
        // Always open and read (with O_NOFOLLOW | O_NONBLOCK and size cap) outside `self.state`
        // so stalled filesystems never block Tokio workers or static-peer handshakes, and
        // permission-only revocations (e.g. chmod 0000) fail closed promptly.
        let loaded = read_allowlist_file(path);
        let now = Instant::now();
        let mut state = self.state.lock();
        state.last_loaded = now;
        match loaded {
            Ok(peers) => {
                if state.file_peers.as_ref() != Some(&peers) {
                    log::info!(
                        "reloaded {} allowlisted peer(s) from {}",
                        peers.len(),
                        path.display()
                    );
                }
                state.file_peers = Some(peers);
            }
            Err(e) => {
                log::error!(
                    "failed to reload allow_peers_file {} (failing closed): {e}",
                    path.display()
                );
                state.file_peers = None;
            }
        }
    }

    fn is_peer_allowed_locked(&self, state: &AccessState, endpoint_id: &EndpointId) -> bool {
        if !self.restrict_peers {
            return true;
        }
        if self.static_peers.contains(endpoint_id) {
            return true;
        }
        if self.allow_peers_file.is_some() && state.last_loaded.elapsed() > self.max_snapshot_age {
            return false;
        }
        state
            .file_peers
            .as_ref()
            .is_some_and(|set| set.contains(endpoint_id))
    }

    fn is_token_valid(&self, provided: Option<&str>) -> bool {
        let Some(expected) = self.access_token.as_ref() else {
            return true;
        };
        let Some(provided) = provided else {
            return false;
        };
        constant_time_eq(expected.as_bytes(), provided.as_bytes())
    }

    /// Reloads `allow_peers_file` outside the access-state lock and disconnects only the specific
    /// `ConnectionId`s that were present under the revocation decision (so a peer restored and
    /// re-admitted after this snapshot is never disconnected by a stale pass).
    pub fn reconcile_connected(&self, clients: &Clients) -> usize {
        self.reload_allowlist_blocking();
        let to_disconnect: Vec<(EndpointId, Vec<ConnectionId>)> = {
            let state = self.state.lock();
            let mut revoked = Vec::new();
            for (&ep, conns) in &state.connected {
                if !self.is_peer_allowed_locked(&state, &ep) {
                    revoked.push((ep, conns.iter().copied().collect()));
                }
            }
            revoked
        };
        let mut disconnected_endpoints = 0usize;
        for (ep, conns) in to_disconnect {
            let mut matched = 0usize;
            for conn_id in conns {
                if clients.disconnect(ep, Some(conn_id)) {
                    matched += 1;
                }
            }
            if matched > 0 {
                log::info!(
                    "disconnected revoked relay endpoint {ep} ({matched} connection(s))"
                );
                disconnected_endpoints += 1;
            }
        }
        disconnected_endpoints
    }

    /// Evaluates access against the published snapshot (reloading first if `allow_peers_file` is
    /// configured and at least `RELOAD_INTERVAL` has elapsed) for synchronous unit testing.
    pub fn evaluate(&self, endpoint_id: &EndpointId, token: Option<&str>) -> Access {
        if !self.is_token_valid(token) {
            return Access::Deny {
                reason: Some("unauthorized".into()),
            };
        }
        if self.allow_peers_file.is_some()
            && self.state.lock().last_loaded.elapsed() >= RELOAD_INTERVAL
        {
            self.reload_allowlist_blocking();
        }
        let state = self.state.lock();
        if !self.is_peer_allowed_locked(&state, endpoint_id) {
            return Access::Deny {
                reason: Some("endpoint not allowlisted".into()),
            };
        }
        Access::Allow
    }
}

impl AccessControl for ThurmAccessControl {
    async fn on_connect(&self, request: &ClientRequest) -> Access {
        let endpoint_id = request.endpoint_id();
        let connection_id = request.connection_id();
        let token = request.auth_token();

        let decision = if !self.is_token_valid(token.as_deref()) {
            Access::Deny {
                reason: Some("unauthorized".into()),
            }
        } else {
            let mut state = self.state.lock();
            if self.is_peer_allowed_locked(&state, &endpoint_id) {
                state
                    .connected
                    .entry(endpoint_id)
                    .or_default()
                    .insert(connection_id);
                Access::Allow
            } else {
                Access::Deny {
                    reason: Some("endpoint not allowlisted".into()),
                }
            }
        };

        match &decision {
            Access::Allow => {
                log::debug!("admitted relay connection for {endpoint_id}");
            }
            Access::Deny { reason } => {
                log::warn!(
                    "denied relay connection for {endpoint_id}: {}",
                    reason.as_deref().unwrap_or("denied")
                );
            }
        }
        decision
    }

    fn on_disconnect(&self, endpoint_id: EndpointId, connection_id: ConnectionId) {
        let mut state = self.state.lock();
        if let Some(conns) = state.connected.get_mut(&endpoint_id) {
            conns.remove(&connection_id);
            if conns.is_empty() {
                state.connected.remove(&endpoint_id);
            }
        }
        log::debug!("relay connection closed for {endpoint_id}");
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    bool::from(a.ct_eq(b))
}

fn open_regular_nofollow(path: &Path) -> Result<File, String> {
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        // O_NONBLOCK prevents hanging if an operator accidentally points allow_peers_file at a FIFO.
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = opts
        .open(path)
        .map_err(|e| format!("open {}: {e}", path.display()))?;
    let meta = file
        .metadata()
        .map_err(|e| format!("fstat {}: {e}", path.display()))?;
    if !meta.file_type().is_file() {
        return Err(format!("{} must be a regular file", path.display()));
    }
    if meta.len() > MAX_ALLOWLIST_FILE_BYTES {
        return Err(format!(
            "{} exceeds maximum size of {MAX_ALLOWLIST_FILE_BYTES} bytes",
            path.display()
        ));
    }
    Ok(file)
}

fn read_allowlist_file(path: &Path) -> Result<HashSet<EndpointId>, String> {
    let mut file = open_regular_nofollow(path)?;
    let mut raw = String::new();
    let n = file
        .by_ref()
        .take(MAX_ALLOWLIST_FILE_BYTES + 1)
        .read_to_string(&mut raw)
        .map_err(|e| format!("read {}: {e}", path.display()))?;
    if (n as u64) > MAX_ALLOWLIST_FILE_BYTES {
        return Err(format!(
            "{} exceeds maximum size of {MAX_ALLOWLIST_FILE_BYTES} bytes",
            path.display()
        ));
    }
    parse_allowlist_text(&raw, path)
}

pub(crate) fn parse_allowlist_text(text: &str, path: &Path) -> Result<HashSet<EndpointId>, String> {
    let mut peers = HashSet::new();
    for (idx, line) in text.lines().enumerate() {
        let stripped = line.split('#').next().unwrap_or("").trim();
        if stripped.is_empty() {
            continue;
        }
        // Allow either `<endpoint_id>` or `<endpoint_id> <optional label/comment>`.
        let token = stripped.split_whitespace().next().unwrap_or("");
        let id = EndpointId::from_str(token).map_err(|e| {
            format!(
                "{}:{}: invalid EndpointId {token:?}: {e}",
                path.display(),
                idx + 1
            )
        })?;
        peers.insert(id);
    }
    Ok(peers)
}

#[cfg(test)]
mod tests {
    use super::*;
    use iroh_base::SecretKey;

    fn random_endpoint_id(seed: u8) -> EndpointId {
        SecretKey::from_bytes(&[seed; 32]).public()
    }

    #[test]
    fn refuses_open_relay_unless_explicitly_allowed() {
        let err = ThurmAccessControl::new(HashSet::new(), None, None, false).unwrap_err();
        assert!(err.contains("--allow-all"), "{err}");

        let open = ThurmAccessControl::new(HashSet::new(), None, None, true).unwrap();
        assert_eq!(open.evaluate(&random_endpoint_id(1), None), Access::Allow);
    }

    #[test]
    fn enforces_static_allowlist_and_access_token() {
        let allowed = random_endpoint_id(1);
        let denied = random_endpoint_id(2);
        let ac = ThurmAccessControl::new(
            HashSet::from([allowed]),
            None,
            Some(Zeroizing::new("secret-token".into())),
            false,
        )
        .unwrap();

        assert_eq!(ac.evaluate(&allowed, Some("secret-token")), Access::Allow);
        assert!(matches!(
            ac.evaluate(&allowed, Some("wrong-token")),
            Access::Deny { .. }
        ));
        assert!(matches!(ac.evaluate(&allowed, None), Access::Deny { .. }));
        assert!(matches!(
            ac.evaluate(&denied, Some("secret-token")),
            Access::Deny { .. }
        ));
    }

    #[test]
    fn allowlist_file_rejects_symlinks_fifos_and_fails_closed_on_unreadable_or_corrupt() {
        let dir = std::env::temp_dir().join(format!("thurm-relay-acl-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let p1 = random_endpoint_id(10);
        let p2 = random_endpoint_id(11);
        let file_path = dir.join("peers.txt");
        std::fs::write(
            &file_path,
            format!("# Allowed Thurm nodes\n{p1} # office-mac\n"),
        )
        .unwrap();

        #[cfg(unix)]
        {
            use std::ffi::CString;
            use std::os::unix::ffi::OsStrExt as _;
            let link_path = dir.join("peers-link.txt");
            std::os::unix::fs::symlink(&file_path, &link_path).unwrap();
            assert!(ThurmAccessControl::new(HashSet::new(), Some(link_path), None, false).is_err());

            // FIFO must be rejected immediately without hanging for a writer.
            let fifo_path = dir.join("peers.fifo");
            let c_fifo = CString::new(fifo_path.as_os_str().as_bytes()).unwrap();
            assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);
            assert!(ThurmAccessControl::new(HashSet::new(), Some(fifo_path), None, false).is_err());
        }

        let ac = ThurmAccessControl::new(HashSet::new(), Some(file_path.clone()), None, false)
            .unwrap();
        assert_eq!(ac.evaluate(&p1, None), Access::Allow);
        assert!(matches!(ac.evaluate(&p2, None), Access::Deny { .. }));

        // Permission-only revocation (leaves mtime, size, and inode unchanged) must fail closed
        // when running as a non-root user.
        #[cfg(unix)]
        if unsafe { libc::geteuid() } != 0 {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&file_path, std::fs::Permissions::from_mode(0o000)).unwrap();
            ac.state.lock().last_loaded =
                Instant::now() - RELOAD_INTERVAL - Duration::from_secs(1);
            assert!(
                matches!(ac.evaluate(&p1, None), Access::Deny { .. }),
                "unreadable file after chmod 0000 must fail closed"
            );
            std::fs::set_permissions(&file_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }

        // Corrupt the file and expire debounce: must fail closed!
        std::fs::write(&file_path, "not-a-valid-endpoint-id\n").unwrap();
        ac.state.lock().last_loaded = Instant::now() - RELOAD_INTERVAL - Duration::from_secs(1);
        assert!(matches!(ac.evaluate(&p1, None), Access::Deny { .. }));

        // Repair with p2 only: p1 revoked, p2 admitted.
        std::fs::write(&file_path, format!("{p2}\n")).unwrap();
        ac.state.lock().last_loaded = Instant::now() - RELOAD_INTERVAL - Duration::from_secs(1);
        assert!(matches!(ac.evaluate(&p1, None), Access::Deny { .. }));
        assert_eq!(ac.evaluate(&p2, None), Access::Allow);

        // Stale snapshot fails closed for file-only peers without blocking on file I/O while
        // static peers remain admitted.
        let mut static_set = HashSet::new();
        static_set.insert(p1);
        let stale_ac = ThurmAccessControl::with_max_snapshot_age(
            static_set,
            Some(file_path.clone()),
            None,
            false,
            Duration::from_secs(5),
        )
        .unwrap();
        {
            let mut st = stale_ac.state.lock();
            st.last_loaded = Instant::now() - Duration::from_secs(10);
            assert!(stale_ac.is_peer_allowed_locked(&st, &p1));
            assert!(
                !stale_ac.is_peer_allowed_locked(&st, &p2),
                "file-only peer must fail closed when snapshot is stale"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn overlapping_reloads_preserve_newer_atomic_revocation_snapshot() {
        let dir = std::env::temp_dir().join(format!(
            "thurm-relay-reload-order-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let p1 = iroh_base::SecretKey::from_bytes(&[11u8; 32]).public();
        let p2 = iroh_base::SecretKey::from_bytes(&[12u8; 32]).public();
        let file_path = dir.join("peers.txt");
        let tmp_path = dir.join("peers.txt.tmp");
        std::fs::write(&file_path, format!("{p1}\n")).unwrap();

        let ac = ThurmAccessControl::new(HashSet::new(), Some(file_path.clone()), None, false)
            .unwrap();
        assert_eq!(ac.evaluate(&p1, None), Access::Allow);

        // Hold `reload_lock` to simulate an in-flight reload while a concurrent caller queues
        // behind it around an atomic replacement that revokes p1 and admits p2.
        let guard = ac.reload_lock.lock();
        let ac_bg = Arc::clone(&ac);
        let bg = std::thread::spawn(move || {
            ac_bg.reload_allowlist_blocking();
        });

        // Atomically replace the allowlist file while the first reload holds `reload_lock`, then
        // release `reload_lock` so the queued reload sees the newer file and cannot be overwritten.
        std::fs::write(&tmp_path, format!("{p2}\n")).unwrap();
        std::fs::rename(&tmp_path, &file_path).unwrap();
        drop(guard);

        bg.join().unwrap();
        assert!(
            matches!(ac.evaluate(&p1, None), Access::Deny { .. }),
            "revoked peer p1 must remain denied after serialized reload"
        );
        assert_eq!(ac.evaluate(&p2, None), Access::Allow);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
