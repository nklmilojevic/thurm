//! Fail-closed peer-ID allowlist and optional shared-token access control for `thurm-iroh-relay`.

use std::collections::HashSet;
use std::fs::File;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::str::FromStr as _;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use iroh_base::EndpointId;
use iroh_relay::server::{Access, AccessControl, ClientRequest, ConnectionId};
use parking_lot::Mutex;
use subtle::ConstantTimeEq as _;
use zeroize::Zeroizing;

/// Upper bound on an allowlist file so a misconfigured path cannot OOM the relay.
const MAX_ALLOWLIST_FILE_BYTES: u64 = 1024 * 1024;
/// Minimum interval between stat checks when live-reloading `allow_peers_file`.
const RELOAD_STAT_INTERVAL: Duration = Duration::from_secs(2);

#[derive(Clone, Debug, PartialEq, Eq)]
struct FileStamp {
    modified: Option<SystemTime>,
    len: u64,
    #[cfg(unix)]
    ino: u64,
}

struct FileWatchState {
    path: PathBuf,
    last_checked: Instant,
    last_stamp: Option<FileStamp>,
    /// `None` means the most recent load failed (fail closed).
    peers: Option<HashSet<EndpointId>>,
}

/// Fail-closed [`AccessControl`] enforcing:
/// 1. Optional peer-ID allowlist (union of static `allow_peers` and live-reloaded
///    `allow_peers_file`; fails closed if `allow_peers_file` becomes unreadable, symlinked,
///    oversized, or contains invalid entries).
/// 2. Optional constant-time bearer token read from an environment variable (never argv).
pub struct ThurmAccessControl {
    static_peers: HashSet<EndpointId>,
    restrict_peers: bool,
    file_watch: Option<Mutex<FileWatchState>>,
    access_token: Option<Zeroizing<String>>,
}

impl std::fmt::Debug for ThurmAccessControl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ThurmAccessControl")
            .field("restrict_peers", &self.restrict_peers)
            .field("static_peers_count", &self.static_peers.len())
            .field("has_allow_peers_file", &self.file_watch.is_some())
            .field("has_access_token", &self.access_token.is_some())
            .finish()
    }
}

impl ThurmAccessControl {
    /// Builds a fail-closed access controller.
    ///
    /// When `allow_peers_file` is provided, it is read and validated immediately so startup fails
    /// fast on a bad path or syntax error.
    pub fn new(
        static_peers: HashSet<EndpointId>,
        allow_peers_file: Option<PathBuf>,
        access_token: Option<Zeroizing<String>>,
        allow_all_unauthenticated: bool,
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

        let file_watch = match allow_peers_file {
            Some(path) => {
                let (stamp, peers) = read_allowlist_file(&path)?;
                Some(Mutex::new(FileWatchState {
                    path,
                    last_checked: Instant::now(),
                    last_stamp: Some(stamp),
                    peers: Some(peers),
                }))
            }
            None => None,
        };

        Ok(Arc::new(Self {
            static_peers,
            restrict_peers,
            file_watch,
            access_token,
        }))
    }

    fn is_peer_allowed(&self, endpoint_id: &EndpointId) -> bool {
        if !self.restrict_peers {
            return true;
        }
        if self.static_peers.contains(endpoint_id) {
            return true;
        }
        let Some(ref watch) = self.file_watch else {
            return false;
        };
        let mut state = watch.lock();
        if state.last_checked.elapsed() >= RELOAD_STAT_INTERVAL {
            state.last_checked = Instant::now();
            match stat_no_follow(&state.path) {
                Ok(stamp) => {
                    if state.last_stamp.as_ref() != Some(&stamp) {
                        match read_allowlist_file(&state.path) {
                            Ok((fresh_stamp, peers)) => {
                                log::info!(
                                    "reloaded {} allowlisted peer(s) from {}",
                                    peers.len(),
                                    state.path.display()
                                );
                                state.last_stamp = Some(fresh_stamp);
                                state.peers = Some(peers);
                            }
                            Err(e) => {
                                log::error!(
                                    "failed to reload allow_peers_file {} (failing closed): {e}",
                                    state.path.display()
                                );
                                state.last_stamp = None;
                                state.peers = None;
                            }
                        }
                    }
                }
                Err(e) => {
                    log::error!(
                        "failed to stat allow_peers_file {} (failing closed): {e}",
                        state.path.display()
                    );
                    state.last_stamp = None;
                    state.peers = None;
                }
            }
        }
        state
            .peers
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

    /// Evaluates access synchronously for testing and reuse.
    pub fn evaluate(&self, endpoint_id: &EndpointId, token: Option<&str>) -> Access {
        if !self.is_token_valid(token) {
            return Access::Deny {
                reason: Some("unauthorized".into()),
            };
        }
        if !self.is_peer_allowed(endpoint_id) {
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
        let token = request.auth_token();
        let decision = self.evaluate(&endpoint_id, token.as_deref());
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

    fn on_disconnect(&self, endpoint_id: EndpointId, _connection_id: ConnectionId) {
        log::debug!("relay connection closed for {endpoint_id}");
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    bool::from(a.ct_eq(b))
}

fn stat_no_follow(path: &Path) -> Result<FileStamp, String> {
    let meta = std::fs::symlink_metadata(path)
        .map_err(|e| format!("stat {}: {e}", path.display()))?;
    if meta.file_type().is_symlink() {
        return Err(format!("{} must not be a symlink", path.display()));
    }
    if !meta.file_type().is_file() {
        return Err(format!("{} must be a regular file", path.display()));
    }
    if meta.len() > MAX_ALLOWLIST_FILE_BYTES {
        return Err(format!(
            "{} exceeds maximum size of {MAX_ALLOWLIST_FILE_BYTES} bytes",
            path.display()
        ));
    }
    #[cfg(unix)]
    let ino = {
        use std::os::unix::fs::MetadataExt as _;
        meta.ino()
    };
    Ok(FileStamp {
        modified: meta.modified().ok(),
        len: meta.len(),
        #[cfg(unix)]
        ino,
    })
}

fn open_regular_nofollow(path: &Path) -> Result<File, String> {
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.custom_flags(libc::O_NOFOLLOW);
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

fn read_allowlist_file(path: &Path) -> Result<(FileStamp, HashSet<EndpointId>), String> {
    let mut file = open_regular_nofollow(path)?;
    let meta = file
        .metadata()
        .map_err(|e| format!("fstat {}: {e}", path.display()))?;
    #[cfg(unix)]
    let ino = {
        use std::os::unix::fs::MetadataExt as _;
        meta.ino()
    };
    let stamp = FileStamp {
        modified: meta.modified().ok(),
        len: meta.len(),
        #[cfg(unix)]
        ino,
    };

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
    let peers = parse_allowlist_text(&raw, path)?;
    Ok((stamp, peers))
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
    fn allowlist_file_rejects_symlinks_and_fails_closed_on_corruption() {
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
            let link_path = dir.join("peers-link.txt");
            std::os::unix::fs::symlink(&file_path, &link_path).unwrap();
            assert!(ThurmAccessControl::new(HashSet::new(), Some(link_path), None, false).is_err());
        }

        let ac = ThurmAccessControl::new(HashSet::new(), Some(file_path.clone()), None, false)
            .unwrap();
        assert_eq!(ac.evaluate(&p1, None), Access::Allow);
        assert!(matches!(ac.evaluate(&p2, None), Access::Deny { .. }));

        // Corrupt the file and expire stat debounce: must fail closed!
        std::fs::write(&file_path, "not-a-valid-endpoint-id\n").unwrap();
        ac.file_watch.as_ref().unwrap().lock().last_checked =
            Instant::now() - RELOAD_STAT_INTERVAL - Duration::from_secs(1);
        assert!(matches!(ac.evaluate(&p1, None), Access::Deny { .. }));

        // Repair with p2 only: p1 revoked, p2 admitted.
        std::fs::write(&file_path, format!("{p2}\n")).unwrap();
        ac.file_watch.as_ref().unwrap().lock().last_checked =
            Instant::now() - RELOAD_STAT_INTERVAL - Duration::from_secs(1);
        assert!(matches!(ac.evaluate(&p1, None), Access::Deny { .. }));
        assert_eq!(ac.evaluate(&p2, None), Access::Allow);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
