//! Reaching a `[[remote]]` over Iroh peer-to-peer QUIC (`iroh = { endpoint_id = "..." }`).
//!
//! Maintains a process-wide lazy [`thurm_iroh::IrohClient`] backed by a private `0o600` Ed25519
//! key in `<config_dir>/iroh-client.key`, exposes [`IrohRelay`] to multiplex local `<name>.sock`
//! Unix connections over pooled QUIC bidirectional streams, and provides a [`probe_target`]
//! helper (`Hello` + `Ping`).

use std::collections::HashMap;
use std::ffi::CString;
use std::fs::File;
use std::io::{self, Read as _, Write as _};
use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::str::FromStr as _;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde::Serialize;
use thurm_config::IrohRemoteTarget;
use thurm_iroh::{IrohClient, IrohTarget, PeerId, SecretKey};
use thurm_proto::{Envelope, PROTOCOL_VERSION, Request, Response, ServerMessage, codec};
use zeroize::Zeroizing;

/// Default connect / probe timeout when dialing an Iroh peer.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

const MAX_KEY_FILE_BYTES: usize = 4096;
const CLIENT_KEY_FILE: &str = "iroh-client.key";
const MAX_RELAY_CONNS: usize = 128;

static SHARED_CLIENT: OnceLock<Mutex<Option<IrohClient>>> = OnceLock::new();

fn shared_slot() -> &'static Mutex<Option<IrohClient>> {
    SHARED_CLIENT.get_or_init(|| Mutex::new(None))
}

/// Returns the process-wide lazy [`IrohClient`], creating and persisting
/// `<config_dir>/iroh-client.key` (`0o600`) on first use.
pub fn shared_iroh_client() -> Result<IrohClient, String> {
    let mut guard = shared_slot().lock();
    if let Some(client) = guard.as_ref() {
        return Ok(client.clone());
    }
    let sk = load_or_create_client_key()?;
    let client = IrohClient::start(sk, None, true)
        .map_err(|e| format!("start iroh client endpoint: {e}"))?;
    *guard = Some(client.clone());
    Ok(client)
}

/// Returns the local desktop client's canonical 64-character hex `EndpointId` (creating
/// `<config_dir>/iroh-client.key` with `0o600` if it does not exist yet).
pub fn iroh_client_endpoint_id() -> Result<String, String> {
    if let Some(client) = shared_slot().lock().as_ref() {
        return Ok(client.endpoint_id().to_string());
    }
    let sk = load_or_create_client_key()?;
    Ok(PeerId::from_inner(sk.public()).to_string())
}

/// Notifies the shared [`IrohClient`], if initialized, that the host network path changed
/// (e.g. wake from sleep or interface switch).
pub fn notify_iroh_network_change() {
    if let Some(client) = shared_slot().lock().as_ref() {
        client.network_change();
    }
}

/// Builds a validated [`IrohTarget`] from a `[[remote]].iroh` config block.
pub fn target_from_config(cfg: &IrohRemoteTarget) -> Result<IrohTarget, String> {
    thurm_config::validate_iroh_remote(cfg)?;
    let peer_id = PeerId::from_str(cfg.endpoint_id.trim()).map_err(|e| e.to_string())?;
    IrohTarget::new(peer_id, cfg.relay_url.as_deref()).map_err(|e| e.to_string())
}

/// Loads or creates `<config_dir>/iroh-client.key` with strict `0o600` + `O_NOFOLLOW` checks.
pub fn load_or_create_client_key() -> Result<SecretKey, String> {
    load_or_create_client_key_in_dir(&thurm_config::config_dir())
}

/// Loads or creates `<dir>/iroh-client.key` with `0o600` permissions, `O_NOFOLLOW`, owner check,
/// `Zeroizing` buffers, and `fsync`.
pub fn load_or_create_client_key_in_dir(dir: &Path) -> Result<SecretKey, String> {
    let key_path = dir.join(CLIENT_KEY_FILE);
    ensure_dir(dir).map_err(|e| format!("prepare {}: {e}", dir.display()))?;
    let dir_fd = open_dir_nofollow(dir).map_err(|e| format!("open {}: {e}", dir.display()))?;

    let c_key = CString::new(CLIENT_KEY_FILE).expect("static client key filename");
    let fd = unsafe {
        libc::openat(
            dir_fd.as_raw_fd(),
            c_key.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if fd >= 0 {
        let file = unsafe { File::from_raw_fd(fd) };
        return read_secret_key_from_file(file, &key_path);
    }
    let err = io::Error::last_os_error();
    if err.kind() != io::ErrorKind::NotFound {
        return Err(format!("open iroh client key {}: {err}", key_path.display()));
    }

    let generated = thurm_iroh::generate_secret_key();
    let hex = thurm_iroh::encode_secret_key_hex(&generated);
    let mut payload = Zeroizing::new(String::with_capacity(hex.len() + 1));
    payload.push_str(&hex);
    payload.push('\n');

    let wfd = unsafe {
        libc::openat(
            dir_fd.as_raw_fd(),
            c_key.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o600 as libc::c_uint,
        )
    };
    if wfd < 0 {
        let create_err = io::Error::last_os_error();
        if create_err.kind() == io::ErrorKind::AlreadyExists {
            let rfd = unsafe {
                libc::openat(
                    dir_fd.as_raw_fd(),
                    c_key.as_ptr(),
                    libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
                )
            };
            if rfd < 0 {
                return Err(format!(
                    "open iroh client key {}: {}",
                    key_path.display(),
                    io::Error::last_os_error()
                ));
            }
            let file = unsafe { File::from_raw_fd(rfd) };
            return read_secret_key_from_file(file, &key_path);
        }
        return Err(format!(
            "create iroh client key {}: {create_err}",
            key_path.display()
        ));
    }

    let mut file = unsafe { File::from_raw_fd(wfd) };
    let write_res = (|| -> io::Result<()> {
        if unsafe { libc::fchmod(file.as_raw_fd(), 0o600) } != 0 {
            return Err(io::Error::last_os_error());
        }
        file.write_all(payload.as_bytes())?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(e) = write_res {
        unsafe {
            libc::unlinkat(dir_fd.as_raw_fd(), c_key.as_ptr(), 0);
        }
        return Err(format!(
            "write iroh client key {}: {e}",
            key_path.display()
        ));
    }
    let _ = unsafe { libc::fsync(dir_fd.as_raw_fd()) };
    Ok(generated)
}

fn read_secret_key_from_file(file: File, display_path: &Path) -> Result<SecretKey, String> {
    let meta = file
        .metadata()
        .map_err(|e| format!("stat iroh client key {}: {e}", display_path.display()))?;
    if !meta.is_file() {
        return Err(format!(
            "iroh client key {} must be a regular file",
            display_path.display()
        ));
    }
    let euid = unsafe { libc::geteuid() };
    if meta.uid() != euid {
        return Err(format!(
            "iroh client key {} must be owned by uid {euid} (found uid {})",
            display_path.display(),
            meta.uid()
        ));
    }
    let mode = meta.mode();
    if (mode & 0o077) != 0 {
        return Err(format!(
            "iroh client key {} permissions {:04o} are too open (must not allow group/other access)",
            display_path.display(),
            mode & 0o7777
        ));
    }
    if meta.len() > MAX_KEY_FILE_BYTES as u64 {
        return Err(format!(
            "iroh client key {} exceeds {MAX_KEY_FILE_BYTES} bytes",
            display_path.display()
        ));
    }

    let mut raw = Zeroizing::new(Vec::new());
    file.take(MAX_KEY_FILE_BYTES as u64 + 1)
        .read_to_end(&mut raw)
        .map_err(|e| format!("read iroh client key {}: {e}", display_path.display()))?;
    if raw.len() > MAX_KEY_FILE_BYTES {
        return Err(format!(
            "iroh client key {} exceeds {MAX_KEY_FILE_BYTES} bytes",
            display_path.display()
        ));
    }
    let bytes = std::mem::take(&mut *raw);
    let text = Zeroizing::new(
        String::from_utf8(bytes).map_err(|e| {
            format!(
                "invalid UTF-8 in iroh client key {}: {e}",
                display_path.display()
            )
        })?,
    );
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err(format!("iroh client key {} is empty", display_path.display()));
    }
    thurm_iroh::parse_secret_key_hex(trimmed)
        .or_else(|_| thurm_iroh::parse_secret_key_base64(trimmed))
        .map_err(|e| format!("invalid iroh client key in {}: {e}", display_path.display()))
}

fn ensure_dir(dir: &Path) -> io::Result<()> {
    match std::fs::symlink_metadata(dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("refusing to use symlinked directory {}", dir.display()),
                ));
            }
            if !meta.is_dir() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("{} is not a directory", dir.display()),
                ));
            }
            Ok(())
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir),
        Err(e) => Err(e),
    }
}

fn open_dir_nofollow(dir: &Path) -> io::Result<OwnedFd> {
    let c_path = CString::new(dir.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"))?;
    let fd = unsafe {
        libc::open(
            c_path.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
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
    if (st.st_mode & libc::S_IFMT) != libc::S_IFDIR {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path is not a directory",
        ));
    }
    if st.st_uid != unsafe { libc::geteuid() } {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{} is not owned by current user", dir.display()),
        ));
    }
    Ok(owned)
}

/// A remote daemon verified over Iroh via [`probe_target`] (`Hello` + `Ping`).
#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
pub struct Checked {
    pub endpoint_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub relay_url: Option<String>,
    pub protocol: u32,
    pub build: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub daemon_id: Option<String>,
}

/// Probes an Iroh peer daemon by opening a bidirectional QUIC stream and exchanging
/// `Request::Hello` followed by `Request::Ping`.
pub fn probe_target(
    client: &IrohClient,
    target: &IrohTarget,
    timeout: Duration,
) -> Result<Checked, String> {
    let deadline = Instant::now()
        .checked_add(timeout)
        .unwrap_or_else(|| Instant::now() + Duration::from_secs(60));
    let remaining = || {
        deadline
            .checked_duration_since(Instant::now())
            .filter(|d| !d.is_zero())
            .ok_or_else(|| "iroh probe timed out".to_owned())
    };

    let stream = client
        .open_stream(target, remaining()?)
        .map_err(|e| format!("dial iroh peer {}: {e}", target.endpoint_id()))?;
    let (reusable, hello) = match crate::tunnel::hello_stream_reusable(stream, remaining()?, true) {
        Ok(res) => res,
        Err(crate::tunnel::PingError::Protocol(v)) => {
            return Ok(Checked {
                endpoint_id: target.endpoint_id().to_string(),
                relay_url: target.relay_url().map(str::to_owned),
                protocol: v,
                build: String::new(),
                daemon_id: None,
            });
        }
        Err(crate::tunnel::PingError::Unreachable(detail)) => {
            client.disconnect_peer(&target.endpoint_id());
            return Err(format!(
                "iroh peer {} did not answer Hello: {detail}",
                target.endpoint_id()
            ));
        }
    };

    if let Some(mut s) = reusable {
        let rem = remaining()?;
        let _ = s.set_read_timeout(Some(rem));
        let _ = s.set_write_timeout(Some(rem));
        codec::write_message(
            &mut s,
            &Envelope {
                id: 3,
                request: Request::Ping,
            },
        )
        .map_err(|e| format!("write Ping to iroh peer: {e}"))?;
        let mut skipped = 0usize;
        loop {
            match codec::read_message::<_, ServerMessage>(&mut s) {
                Ok(Some(ServerMessage::Response {
                    id: 3,
                    result: Ok(Response::Ok),
                })) => break,
                Ok(Some(ServerMessage::Response {
                    id: 3,
                    result: Err(e),
                })) => return Err(format!("iroh peer rejected Ping: {e}")),
                Ok(Some(_)) => {
                    skipped += 1;
                    if skipped >= 32 {
                        return Err("iroh peer sent too many frames before Ping reply".into());
                    }
                }
                Ok(None) => return Err("iroh peer closed connection during Ping".into()),
                Err(e) => return Err(format!("read Ping reply from iroh peer: {e}")),
            }
        }
    }

    Ok(Checked {
        endpoint_id: target.endpoint_id().to_string(),
        relay_url: target.relay_url().map(str::to_owned),
        protocol: hello.version,
        build: hello.build,
        daemon_id: hello.daemon_id,
    })
}

/// Probes a configured `[[remote]].iroh` target using the process-wide shared [`IrohClient`].
pub fn check(cfg: &IrohRemoteTarget, timeout: Duration) -> Result<Checked, String> {
    let target = target_from_config(cfg)?;
    let client = shared_iroh_client()?;
    probe_target(&client, &target, timeout)
}

/// Failure observed by [`IrohRelay`] when accepting or dialing a stream.
#[derive(Clone, Debug)]
pub enum IrohRelayFailure {
    Open(String),
    Local(String),
}

struct RelaySlot {
    active: Arc<AtomicUsize>,
}

impl RelaySlot {
    fn try_acquire(active: &Arc<AtomicUsize>, limit: usize) -> Option<Self> {
        active
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n < limit).then_some(n + 1)
            })
            .ok()
            .map(|_| Self {
                active: Arc::clone(active),
            })
    }
}

impl Drop for RelaySlot {
    fn drop(&mut self) {
        self.active.fetch_sub(1, Ordering::AcqRel);
    }
}

struct IrohRelayShared {
    stop: AtomicBool,
    client: IrohClient,
    target: IrohTarget,
    failure: Mutex<Option<IrohRelayFailure>>,
    conns: Mutex<HashMap<u64, UnixStream>>,
    active_conns: Arc<AtomicUsize>,
    wake_w: UnixStream,
    preopened: Mutex<Option<UnixStream>>,
}

/// Local Unix socket relay that multiplexes each accepted client connection onto a fresh
/// bidirectional QUIC stream via [`IrohClient::open_stream`].
///
/// Dropping [`IrohRelay`] stops accepting, wakes the poll loop, and closes all active local
/// connections cleanly.
pub struct IrohRelay {
    shared: Arc<IrohRelayShared>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl IrohRelay {
    /// Starts relaying connections accepted on `listener` to `target` over `client`.
    pub fn start(
        listener: UnixListener,
        client: IrohClient,
        target: IrohTarget,
        name: &str,
    ) -> io::Result<Self> {
        Self::start_with_preopened(listener, client, target, name, None)
    }

    /// Starts relaying connections accepted on `listener`, optionally handing `preopened` to the
    /// first incoming local connection.
    pub fn start_with_preopened(
        listener: UnixListener,
        client: IrohClient,
        target: IrohTarget,
        name: &str,
        preopened: Option<UnixStream>,
    ) -> io::Result<Self> {
        listener.set_nonblocking(true)?;
        let (wake_r, wake_w) = thurm_config::unix_socket_pair()?;
        wake_r.set_nonblocking(true)?;
        let shared = Arc::new(IrohRelayShared {
            stop: AtomicBool::new(false),
            client,
            target,
            failure: Mutex::new(None),
            conns: Mutex::new(HashMap::new()),
            active_conns: Arc::new(AtomicUsize::new(0)),
            wake_w,
            preopened: Mutex::new(preopened),
        });
        let ours = Arc::clone(&shared);
        let thread = std::thread::Builder::new()
            .name(format!("iroh-relay-{name}"))
            .spawn(move || {
                let next = AtomicU64::new(0);
                while !ours.stop.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((conn, _)) => {
                            let Some(slot) =
                                RelaySlot::try_acquire(&ours.active_conns, MAX_RELAY_CONNS)
                            else {
                                log::warn!(
                                    "iroh relay concurrency limit ({MAX_RELAY_CONNS}) reached; dropping connection"
                                );
                                let _ = conn.shutdown(std::net::Shutdown::Both);
                                continue;
                            };
                            let id = next.fetch_add(1, Ordering::Relaxed);
                            match conn.try_clone() {
                                Ok(c) => {
                                    ours.conns.lock().insert(id, c);
                                }
                                Err(_) => continue,
                            }
                            let shared_conn = Arc::clone(&ours);
                            if let Err(e) = std::thread::Builder::new()
                                .name("thurm-iroh-conn".into())
                                .spawn(move || {
                                    let _slot = slot;
                                    relay_one(conn, &shared_conn);
                                    shared_conn.conns.lock().remove(&id);
                                })
                            {
                                ours.conns.lock().remove(&id);
                                *ours.failure.lock() = Some(IrohRelayFailure::Local(format!(
                                    "spawning iroh relay handler: {e}"
                                )));
                            }
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            let mut fds = [
                                libc::pollfd {
                                    fd: listener.as_raw_fd(),
                                    events: libc::POLLIN,
                                    revents: 0,
                                },
                                libc::pollfd {
                                    fd: wake_r.as_raw_fd(),
                                    events: libc::POLLIN,
                                    revents: 0,
                                },
                            ];
                            let _ = crate::tunnel::poll_fds(&mut fds, -1);
                        }
                        Err(e) => {
                            *ours.failure.lock() =
                                Some(IrohRelayFailure::Local(format!("the local socket: {e}")));
                            let mut fds = [libc::pollfd {
                                fd: wake_r.as_raw_fd(),
                                events: libc::POLLIN,
                                revents: 0,
                            }];
                            let _ = crate::tunnel::poll_fds(&mut fds, 500);
                        }
                    }
                }
            })?;
        Ok(Self {
            shared,
            thread: Some(thread),
        })
    }

    pub fn take_failure(&self) -> Option<IrohRelayFailure> {
        self.shared.failure.lock().take()
    }

    pub fn clear_preopened(&self) {
        drop(self.shared.preopened.lock().take());
    }

    pub fn notify_network_change(&self) {
        self.shared.client.network_change();
    }

    pub fn disconnect_peer(&self) {
        self.shared
            .client
            .disconnect_peer(&self.shared.target.endpoint_id());
    }

    /// Signals the relay to stop accepting and shuts down all active local streams.
    pub fn stop(&self) {
        self.shared.stop.store(true, Ordering::Release);
        let _ = self.shared.wake_w.shutdown(std::net::Shutdown::Write);
        for (_, conn) in self.shared.conns.lock().drain() {
            let _ = conn.shutdown(std::net::Shutdown::Both);
        }
        drop(self.shared.preopened.lock().take());
    }
}

impl Drop for IrohRelay {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        let _ = self.shared.wake_w.shutdown(std::net::Shutdown::Write);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        for (_, conn) in self.shared.conns.lock().drain() {
            let _ = conn.shutdown(std::net::Shutdown::Both);
        }
        drop(self.shared.preopened.lock().take());
    }
}

fn relay_one(conn: UnixStream, shared: &IrohRelayShared) {
    if conn.set_nonblocking(false).is_err() || shared.stop.load(Ordering::Acquire) {
        return;
    }
    if let Some(pre_stream) = shared.preopened.lock().take() {
        if crate::tunnel::preopened_healthy(&pre_stream)
            && pre_stream.set_nonblocking(false).is_ok()
        {
            if shared.stop.load(Ordering::Acquire) {
                return;
            }
            crate::tunnel::splice(conn, pre_stream);
            return;
        }
        drop(pre_stream);
    }
    let upstream = match shared.client.open_stream(&shared.target, CONNECT_TIMEOUT) {
        Ok(s) => s,
        Err(e) => {
            *shared.failure.lock() = Some(IrohRelayFailure::Open(e.to_string()));
            return;
        }
    };
    if shared.stop.load(Ordering::Acquire) {
        return;
    }
    crate::tunnel::splice(conn, upstream);
}

/// Validates that a peer daemon's `Hello` answer matches our protocol version.
pub(crate) fn protocol_compatible(version: u32, capabilities: &[String], build: &str) -> bool {
    thurm_proto::hello_compatible(version, capabilities) && !build.is_empty()
}

pub(crate) fn incompatible_protocol_message(name: &str, version: u32) -> String {
    format!(
        "the daemon on {name} speaks protocol {version}, this app {PROTOCOL_VERSION}; \
         installing this build there needs ssh (`thurm remote install {name}`)"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "thurm-remote-iroh-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn client_key_auto_creates_0600_and_rejects_open_permissions() {
        let dir = temp_dir("client-key");
        let sk1 = load_or_create_client_key_in_dir(&dir).expect("create client key");
        let key_path = dir.join(CLIENT_KEY_FILE);
        assert_eq!(std::fs::metadata(&key_path).unwrap().mode() & 0o777, 0o600);

        let sk2 = load_or_create_client_key_in_dir(&dir).expect("reload client key");
        assert_eq!(sk1.public(), sk2.public());

        // 0o644 must fail closed.
        std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let err = load_or_create_client_key_in_dir(&dir).expect_err("0o644 must fail");
        assert!(err.contains("0644") || err.contains("too open"), "{err}");

        // Symlink must fail closed via O_NOFOLLOW.
        let real = dir.join("other.key");
        let hex = thurm_iroh::encode_secret_key_hex(&sk1);
        std::fs::write(&real, format!("{}\n", *hex)).unwrap();
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::remove_file(&key_path).unwrap();
        std::os::unix::fs::symlink(&real, &key_path).unwrap();
        assert!(load_or_create_client_key_in_dir(&dir).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
