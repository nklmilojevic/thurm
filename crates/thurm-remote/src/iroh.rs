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
use std::os::unix::fs::{DirBuilderExt as _, FileTypeExt as _, MetadataExt as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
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
/// directory permission check, atomic `linkat` publication, `Zeroizing` buffers, and `fsync`.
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

    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
    let (wfd, c_tmp) = {
        let mut created = None;
        for _ in 0..64 {
            let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let tmp_name = format!(".{CLIENT_KEY_FILE}.tmp.{}-{seq}", std::process::id());
            let c_tmp = CString::new(tmp_name.as_bytes()).expect("valid tmp filename");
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
            return Err(format!(
                "create temp iroh client key in {}: {err}",
                dir.display()
            ));
        }
        created.ok_or_else(|| format!("exhausted temp filenames in {}", dir.display()))?
    };

    let mut file = File::from(wfd);
    let write_res = (|| -> io::Result<()> {
        if unsafe { libc::fchmod(file.as_raw_fd(), 0o600) } != 0 {
            return Err(io::Error::last_os_error());
        }
        file.write_all(payload.as_bytes())?;
        file.sync_all()?;
        Ok(())
    })();
    drop(file);
    if let Err(e) = write_res {
        unsafe {
            libc::unlinkat(dir_fd.as_raw_fd(), c_tmp.as_ptr(), 0);
        }
        return Err(format!(
            "write iroh client key {}: {e}",
            key_path.display()
        ));
    }

    let linked = unsafe {
        libc::linkat(
            dir_fd.as_raw_fd(),
            c_tmp.as_ptr(),
            dir_fd.as_raw_fd(),
            c_key.as_ptr(),
            0,
        )
    };
    let link_err = if linked != 0 {
        Some(io::Error::last_os_error())
    } else {
        None
    };
    unsafe {
        libc::unlinkat(dir_fd.as_raw_fd(), c_tmp.as_ptr(), 0);
    }

    if let Some(err) = link_err {
        if err.kind() == io::ErrorKind::AlreadyExists {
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
            "publish iroh client key {}: {err}",
            key_path.display()
        ));
    }

    if unsafe { libc::fsync(dir_fd.as_raw_fd()) } != 0 {
        return Err(format!(
            "sync directory {}: {}",
            dir.display(),
            io::Error::last_os_error()
        ));
    }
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
    if (st.st_mode & 0o022) != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "{} permissions {:04o} are too open (must not be writable by group/other)",
                dir.display(),
                st.st_mode & 0o7777
            ),
        ));
    }
    Ok(owned)
}

/// Failure from [`probe_connect_cancellable`] or [`probe_health_cancellable`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ProbeError {
    Cancelled,
    CapacityExhausted,
    Failed(String),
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
    /// True when the daemon's `Hello` passed `thurm_proto::hello_compatible` and answered `Ping`.
    pub compatible: bool,
}

impl Checked {
    /// Whether this probed daemon can talk to this build (`hello_compatible` + non-empty build).
    pub fn is_compatible(&self) -> bool {
        self.compatible && !self.build.is_empty()
    }
}

fn map_open_err(target: &IrohTarget, e: thurm_iroh::IrohError) -> ProbeError {
    match e {
        thurm_iroh::IrohError::Cancelled => ProbeError::Cancelled,
        thurm_iroh::IrohError::StreamCapacity => ProbeError::CapacityExhausted,
        other => ProbeError::Failed(format!("dial iroh peer {}: {other}", target.endpoint_id())),
    }
}

/// Probes an Iroh peer daemon for initial connection using the pooled stream opener (warming the
/// per-peer QUIC connection), enforcing `timeout` across `Hello` + `DaemonId` + `Ping` and
/// honoring `cancel` without evicting pooled peers on cancellation.
///
/// The probe stream is always dropped on return and never reused for local client sessions.
pub(crate) fn probe_connect_cancellable(
    client: &IrohClient,
    target: &IrohTarget,
    timeout: Duration,
    cancel: Option<&AtomicBool>,
) -> Result<Checked, ProbeError> {
    let deadline = Instant::now()
        .checked_add(timeout)
        .unwrap_or_else(|| Instant::now() + Duration::from_secs(60));
    if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
        return Err(ProbeError::Cancelled);
    }
    let rem = deadline
        .checked_duration_since(Instant::now())
        .filter(|d| !d.is_zero())
        .ok_or_else(|| ProbeError::Failed("iroh probe timed out".to_owned()))?;
    let mut stream = client
        .open_stream_cancellable(target, rem, cancel)
        .map_err(|e| map_open_err(target, e))?;
    probe_on_stream(&mut stream, target, deadline, cancel)
}

/// Probes an already-connected Iroh peer daemon for health checks using
/// [`IrohClient::open_probe_stream`], which falls back to a short-lived ephemeral QUIC connection
/// when the pooled connection's bidirectional stream credit is full so healthy data streams are
/// never torn down.
pub(crate) fn probe_health_cancellable(
    client: &IrohClient,
    target: &IrohTarget,
    timeout: Duration,
    cancel: Option<&AtomicBool>,
) -> Result<Checked, ProbeError> {
    let deadline = Instant::now()
        .checked_add(timeout)
        .unwrap_or_else(|| Instant::now() + Duration::from_secs(60));
    if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
        return Err(ProbeError::Cancelled);
    }
    let rem = deadline
        .checked_duration_since(Instant::now())
        .filter(|d| !d.is_zero())
        .ok_or_else(|| ProbeError::Failed("iroh probe timed out".to_owned()))?;
    let mut probe_stream = client
        .open_probe_stream(target, rem, cancel)
        .map_err(|e| map_open_err(target, e))?;
    match probe_on_stream(&mut probe_stream, target, deadline, cancel) {
        Ok(checked) => Ok(checked),
        Err(ProbeError::Cancelled) => Err(ProbeError::Cancelled),
        Err(err) => {
            if probe_stream.is_fallback_capacity_exhausted() {
                Err(ProbeError::CapacityExhausted)
            } else {
                Err(err)
            }
        }
    }
}

fn probe_on_stream(
    stream: &mut UnixStream,
    target: &IrohTarget,
    deadline: Instant,
    cancel: Option<&AtomicBool>,
) -> Result<Checked, ProbeError> {
    let mut io = crate::tunnel::DeadlineStream::new(stream, deadline, cancel);

    let classify_io = |e: io::Error, what: &str| -> ProbeError {
        if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
            return ProbeError::Cancelled;
        }
        ProbeError::Failed(format!("{what}: {e}"))
    };

    // 1. Hello handshake.
    codec::write_message(
        &mut io,
        &Envelope {
            id: 1,
            request: Request::Hello {
                client: "thurm-remote-ping".into(),
                version: PROTOCOL_VERSION,
                ui: false,
                capabilities: Vec::new(),
            },
        },
    )
    .map_err(|e| classify_io(e, "write Hello to iroh peer"))?;

    let mut skipped = 0usize;
    let (version, build, capabilities) = loop {
        match codec::read_message::<_, ServerMessage>(&mut io) {
            Ok(Some(ServerMessage::Response { id: 1, result })) => match result {
                Ok(Response::Hello {
                    version,
                    build,
                    capabilities,
                    ..
                }) if thurm_proto::hello_compatible(version, &capabilities) => {
                    break (version, build, capabilities);
                }
                Ok(Response::Hello { version, .. }) => {
                    return Ok(Checked {
                        endpoint_id: target.endpoint_id().to_string(),
                        relay_url: target.relay_url().map(str::to_owned),
                        protocol: version,
                        build: String::new(),
                        daemon_id: None,
                        compatible: false,
                    });
                }
                Ok(other) => {
                    return Err(ProbeError::Failed(format!(
                        "iroh peer {} answered Hello with unexpected {other:?}",
                        target.endpoint_id()
                    )));
                }
                Err(e) => match crate::tunnel::mismatched_protocol(&e) {
                    Some(v) => {
                        return Ok(Checked {
                            endpoint_id: target.endpoint_id().to_string(),
                            relay_url: target.relay_url().map(str::to_owned),
                            protocol: v,
                            build: String::new(),
                            daemon_id: None,
                            compatible: false,
                        });
                    }
                    None => {
                        return Err(ProbeError::Failed(format!(
                            "iroh peer {} rejected Hello: {e}",
                            target.endpoint_id()
                        )));
                    }
                },
            },
            Ok(Some(_)) => {
                skipped += 1;
                if skipped >= 64 {
                    return Err(ProbeError::Failed(
                        "iroh peer sent too many frames before Hello reply".into(),
                    ));
                }
            }
            Ok(None) => {
                if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
                    return Err(ProbeError::Cancelled);
                }
                return Err(ProbeError::Failed(format!(
                    "iroh peer {} closed connection during Hello",
                    target.endpoint_id()
                )));
            }
            Err(e) => return Err(classify_io(e, "read Hello reply from iroh peer")),
        }
    };

    // 2. Optional DaemonId exchange when advertised.
    let mut daemon_id = None;
    if capabilities.iter().any(|c| c == thurm_proto::CAP_DAEMON_ID) {
        codec::write_message(
            &mut io,
            &Envelope {
                id: 2,
                request: Request::DaemonId,
            },
        )
        .map_err(|e| classify_io(e, "write DaemonId to iroh peer"))?;
        let mut did_skipped = 0usize;
        loop {
            match codec::read_message::<_, ServerMessage>(&mut io) {
                Ok(Some(ServerMessage::Response { id: 2, result })) => {
                    if let Ok(Response::Text(id)) = result
                        && !id.is_empty()
                    {
                        daemon_id = Some(id);
                    }
                    break;
                }
                Ok(Some(_)) => {
                    did_skipped += 1;
                    if did_skipped >= 32 {
                        return Err(ProbeError::Failed(
                            "iroh peer sent too many frames before DaemonId reply".into(),
                        ));
                    }
                }
                Ok(None) => {
                    if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
                        return Err(ProbeError::Cancelled);
                    }
                    return Err(ProbeError::Failed(
                        "iroh peer closed connection during DaemonId".into(),
                    ));
                }
                Err(e) => return Err(classify_io(e, "read DaemonId reply from iroh peer")),
            }
        }
    }

    // 3. Mandatory Ping check requiring Response::Ok within the same original deadline.
    codec::write_message(
        &mut io,
        &Envelope {
            id: 3,
            request: Request::Ping,
        },
    )
    .map_err(|e| classify_io(e, "write Ping to iroh peer"))?;
    let mut ping_skipped = 0usize;
    loop {
        match codec::read_message::<_, ServerMessage>(&mut io) {
            Ok(Some(ServerMessage::Response {
                id: 3,
                result: Ok(Response::Ok),
            })) => break,
            Ok(Some(ServerMessage::Response {
                id: 3,
                result: Ok(other),
            })) => {
                return Err(ProbeError::Failed(format!(
                    "iroh peer answered Ping with unexpected {other:?}"
                )));
            }
            Ok(Some(ServerMessage::Response {
                id: 3,
                result: Err(e),
            })) => {
                return Err(ProbeError::Failed(format!("iroh peer rejected Ping: {e}")));
            }
            Ok(Some(_)) => {
                ping_skipped += 1;
                if ping_skipped >= 32 {
                    return Err(ProbeError::Failed(
                        "iroh peer sent too many frames before Ping reply".into(),
                    ));
                }
            }
            Ok(None) => {
                if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
                    return Err(ProbeError::Cancelled);
                }
                return Err(ProbeError::Failed(
                    "iroh peer closed connection during Ping".into(),
                ));
            }
            Err(e) => return Err(classify_io(e, "read Ping reply from iroh peer")),
        }
    }

    Ok(Checked {
        endpoint_id: target.endpoint_id().to_string(),
        relay_url: target.relay_url().map(str::to_owned),
        protocol: version,
        build,
        daemon_id,
        compatible: true,
    })
}

/// Probes an Iroh peer daemon by opening a bidirectional QUIC stream and exchanging
/// `Request::Hello` followed by `Request::Ping`.
pub fn probe_target(
    client: &IrohClient,
    target: &IrohTarget,
    timeout: Duration,
) -> Result<Checked, String> {
    probe_connect_cancellable(client, target, timeout, None).map_err(|e| match e {
        ProbeError::Cancelled => "iroh probe cancelled".to_owned(),
        ProbeError::CapacityExhausted => "iroh peer stream capacity temporarily exhausted".to_owned(),
        ProbeError::Failed(m) => {
            client.disconnect_peer(&target.endpoint_id());
            m
        }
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
}

/// Local Unix socket relay that multiplexes each accepted client connection onto a fresh
/// bidirectional QUIC stream via [`IrohClient::open_stream`].
///
/// Dropping [`IrohRelay`] stops accepting, wakes the poll loop, and closes all active local
/// connections cleanly.
pub struct IrohRelay {
    shared: Arc<IrohRelayShared>,
    thread: Option<std::thread::JoinHandle<()>>,
    socket_identity: Option<(PathBuf, u64, u64)>,
}

impl IrohRelay {
    /// Starts relaying connections accepted on `listener` to `target` over `client`.
    pub fn start(
        listener: UnixListener,
        client: IrohClient,
        target: IrohTarget,
        name: &str,
    ) -> io::Result<Self> {
        Self::start_at(listener, None, client, target, name)
    }

    /// Starts relaying connections accepted on `listener` bound at `local_path` (recording its
    /// `(dev, ino)` so health checks can detect if the socket path is unlinked or replaced).
    pub(crate) fn start_at(
        listener: UnixListener,
        local_path: Option<PathBuf>,
        client: IrohClient,
        target: IrohTarget,
        name: &str,
    ) -> io::Result<Self> {
        let socket_identity = local_path
            .map(|p| {
                let meta = std::fs::symlink_metadata(&p)?;
                Ok::<_, io::Error>((p, meta.dev(), meta.ino()))
            })
            .transpose()?;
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
            socket_identity,
        })
    }

    /// Returns `true` when the relay's bound local Unix socket still exists at its original path
    /// with the same `(dev, ino)` file identity.
    pub(crate) fn local_socket_intact(&self) -> bool {
        let Some((ref path, expected_dev, expected_ino)) = self.socket_identity else {
            return true;
        };
        std::fs::symlink_metadata(path).is_ok_and(|m| {
            m.file_type().is_socket() && m.dev() == expected_dev && m.ino() == expected_ino
        })
    }

    pub fn take_failure(&self) -> Option<IrohRelayFailure> {
        self.shared.failure.lock().take()
    }

    /// Probes the remote Iroh daemon directly via [`IrohClient::open_probe_stream`], without
    /// consuming a local relay connection slot or tearing down saturated data connections, and
    /// honoring `cancel`.
    pub(crate) fn probe(&self, timeout: Duration, cancel: &AtomicBool) -> Result<Checked, ProbeError> {
        probe_health_cancellable(&self.shared.client, &self.shared.target, timeout, Some(cancel))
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
    }
}

fn relay_one(conn: UnixStream, shared: &IrohRelayShared) {
    if conn.set_nonblocking(false).is_err() || shared.stop.load(Ordering::Acquire) {
        return;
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
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .unwrap();
        dir
    }

    #[test]
    fn client_key_auto_creates_0600_atomically_and_rejects_open_permissions() {
        let dir = temp_dir("client-key");
        let sk1 = load_or_create_client_key_in_dir(&dir).expect("create client key");
        let key_path = dir.join(CLIENT_KEY_FILE);
        assert_eq!(std::fs::metadata(&key_path).unwrap().mode() & 0o777, 0o600);

        // No leftover temp files in directory.
        let entries: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec![CLIENT_KEY_FILE.to_owned()]);

        let sk2 = load_or_create_client_key_in_dir(&dir).expect("reload client key");
        assert_eq!(sk1.public(), sk2.public());

        // Group/other writable directory (0o775) must fail closed.
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o775)).unwrap();
        let err = load_or_create_client_key_in_dir(&dir).expect_err("0o775 dir must fail");
        assert!(err.contains("too open") || err.contains("writable"), "{err}");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();

        // 0o644 key file must fail closed.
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

    #[test]
    fn client_key_concurrent_first_create_converges_on_single_valid_key() {
        let dir = temp_dir("client-key-race");
        let mut handles = Vec::new();
        for _ in 0..8 {
            let d = dir.clone();
            handles.push(std::thread::spawn(move || {
                load_or_create_client_key_in_dir(&d).expect("concurrent key load/create")
            }));
        }
        let keys: Vec<_> = handles
            .into_iter()
            .map(|h| h.join().unwrap().public())
            .collect();
        for pk in &keys[1..] {
            assert_eq!(*pk, keys[0], "all racers must converge on one key");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
