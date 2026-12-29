//! Userspace WireGuard ingress listener managed by [`crate::daemon::Daemon`].
//!
//! Runs a `thurm_wg::WgServer` that accepts authenticated WireGuard peers on a UDP socket,
//! binds an in-tunnel TCP listener, verifies each connection's Noise-authenticated peer
//! identity, and hands the resulting [`thurm_wg::WgTcpStream`] to
//! [`crate::server::handle_wg_client`] under the shared [`ClientSlot`] connection cap.

use std::fs::OpenOptions;
use std::io::Read as _;
use std::net::SocketAddr;
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::time::Duration;

use parking_lot::Mutex;
use sha2::{Digest as _, Sha256};
use thurm_config::{WG_DEFAULT_MTU, WG_MAX_MTU, WG_MIN_MTU, WireGuardListenConfig};
use thurm_proto::{Principal, PrincipalKind};
use thurm_wg::{
    IpCidr, PublicKey, SecretKey, WgError, WgListenConfig, WgListenPeerConfig, WgListener,
    WgServer,
};
use zeroize::Zeroizing;

use crate::daemon::Daemon;
use crate::server::{ClientSlot, MAX_ACTIVE_CLIENTS};

const MAX_KEY_FILE_BYTES: usize = 4096;
const ACCEPT_POLL_INTERVAL: Duration = Duration::from_millis(250);

struct ActiveListener {
    fingerprint: [u8; 32],
    server: Arc<WgServer>,
    stop: Arc<AtomicBool>,
    accept_thread: Option<std::thread::JoinHandle<()>>,
}

/// Manages the lifecycle of `[wireguard.listen]` inside `thurmd`.
pub struct WireGuardServer {
    daemon: OnceLock<Weak<Daemon>>,
    active_clients: Arc<AtomicUsize>,
    lifecycle: Mutex<Option<ActiveListener>>,
}

impl WireGuardServer {
    pub fn new(active_clients: Arc<AtomicUsize>) -> Self {
        Self {
            daemon: OnceLock::new(),
            active_clients,
            lifecycle: Mutex::new(None),
        }
    }

    pub fn bind_daemon(&self, daemon: &Arc<Daemon>) {
        let _ = self.daemon.set(Arc::downgrade(daemon));
    }

    #[allow(dead_code)]
    pub fn is_running(&self) -> bool {
        self.lifecycle
            .lock()
            .as_ref()
            .is_some_and(|a| a.server.is_alive())
    }

    #[allow(dead_code)]
    pub fn local_udp_addr(&self) -> Option<SocketAddr> {
        self.lifecycle
            .lock()
            .as_ref()
            .map(|a| a.server.local_udp_addr())
    }

    /// Apply `[wireguard.listen]` configuration.
    ///
    /// Fails closed: any error validating keys, reading key files, binding the UDP socket, or
    /// spawning the accept thread stops any previously active listener and clears the cached
    /// fingerprint before returning the error.
    pub fn configure(&self, cfg: &WireGuardListenConfig) -> Result<(), String> {
        let mut guard = self.lifecycle.lock();
        if !cfg.enabled {
            stop_locked(&mut guard);
            return Ok(());
        }

        let (resolved, port, fingerprint) = match resolve_listen_config(cfg) {
            Ok(v) => v,
            Err(e) => {
                stop_locked(&mut guard);
                return Err(e);
            }
        };

        if let Some(active) = guard.as_ref()
            && active.fingerprint == fingerprint
            && active.server.is_alive()
        {
            return Ok(());
        }

        // Release any previous UDP socket before binding the new listener so an address/port
        // change or peer reload on the same listen socket never races with AddrInUse.
        stop_locked(&mut guard);

        // Bind under `SPAWN_LOCK`. On macOS, `UdpSocket::bind` sets `FIOCLEX` after `socket()`,
        // so a spawn in that gap would hand the socket to a child for good; and a spawn still in
        // flight from before `stop_locked` holds a copy of the old socket until its `exec`,
        // keeping the port bound. Taking the lock waits that spawn out.
        let listened = {
            let _spawning = crate::pty::SPAWN_LOCK.lock();
            WgServer::listen(resolved)
        };
        let server = match listened {
            Ok(s) => Arc::new(s),
            Err(e) => return Err(format!("start wireguard listener: {e}")),
        };
        let listener = match server.bind_listener(port) {
            Ok(l) => l,
            Err(e) => {
                server.shutdown();
                return Err(format!("bind in-tunnel wireguard TCP port {port}: {e}"));
            }
        };

        let stop = Arc::new(AtomicBool::new(false));
        let daemon = self.daemon.get().cloned().unwrap_or_default();
        let active_clients = Arc::clone(&self.active_clients);
        let thread_server = Arc::clone(&server);
        let thread_stop = Arc::clone(&stop);
        let accept_thread = match std::thread::Builder::new()
            .name("wg-accept".into())
            .spawn(move || {
                accept_loop(daemon, active_clients, thread_server, listener, thread_stop);
            }) {
            Ok(handle) => handle,
            Err(e) => {
                stop.store(true, Ordering::Release);
                server.shutdown();
                return Err(format!("spawn wireguard accept thread: {e}"));
            }
        };

        log::info!(
            "wireguard listener active on {} (in-tunnel tcp port {})",
            server.local_udp_addr(),
            port
        );
        *guard = Some(ActiveListener {
            fingerprint,
            server,
            stop,
            accept_thread: Some(accept_thread),
        });
        Ok(())
    }

    /// Stop the active WireGuard listener, if any, and wait for its accept loop to exit.
    pub fn stop(&self) {
        let mut guard = self.lifecycle.lock();
        stop_locked(&mut guard);
    }
}

impl Drop for WireGuardServer {
    fn drop(&mut self) {
        self.stop();
    }
}

fn stop_locked(guard: &mut Option<ActiveListener>) {
    let Some(mut active) = guard.take() else {
        return;
    };
    active.stop.store(true, Ordering::Release);
    active.server.shutdown();
    if let Some(handle) = active.accept_thread.take() {
        let _ = handle.join();
    }
}

fn accept_loop(
    daemon: Weak<Daemon>,
    active_clients: Arc<AtomicUsize>,
    server: Arc<WgServer>,
    listener: WgListener,
    stop: Arc<AtomicBool>,
) {
    while !stop.load(Ordering::Acquire) && server.is_alive() {
        match listener.accept(ACCEPT_POLL_INTERVAL) {
            Ok(stream) => {
                let Some(daemon) = daemon.upgrade() else {
                    let _ = stream.shutdown(std::net::Shutdown::Both);
                    break;
                };
                if daemon.shutdown.load(Ordering::Relaxed) {
                    let _ = stream.shutdown(std::net::Shutdown::Both);
                    break;
                }
                let Some(identity) = stream.peer_wg_identity().cloned() else {
                    log::warn!("rejecting wireguard connection without peer identity");
                    let _ = stream.shutdown(std::net::Shutdown::Both);
                    continue;
                };
                let pubkey_b64 = identity.public_key.to_base64();
                if pubkey_b64.is_empty() {
                    log::warn!("rejecting wireguard connection with empty peer public key");
                    let _ = stream.shutdown(std::net::Shutdown::Both);
                    continue;
                }
                let Some(slot) = ClientSlot::try_acquire(&active_clients, MAX_ACTIVE_CLIENTS)
                else {
                    log::warn!(
                        "refusing wireguard connection: active client limit ({MAX_ACTIVE_CLIENTS}) reached"
                    );
                    let _ = stream.shutdown(std::net::Shutdown::Both);
                    continue;
                };
                let display = identity
                    .name
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| pubkey_b64.clone());
                let remote_addr = stream.peer_addr().ok().map(|a| a.to_string());
                let principal = Principal {
                    kind: PrincipalKind::WireGuard,
                    display,
                    uid: None,
                    user_id: None,
                    login_name: None,
                    node: Some(pubkey_b64),
                    tags: Vec::new(),
                    remote_addr,
                    via: Some("wireguard".into()),
                };
                if let Err(e) = std::thread::Builder::new()
                    .name("wg-client".into())
                    .spawn(move || {
                        let _slot = slot;
                        crate::server::handle_wg_client(daemon, stream, principal);
                    })
                {
                    log::warn!("failed to spawn wg-client thread: {e}");
                }
            }
            Err(WgError::ConnectTimeout) => continue,
            Err(WgError::TunnelClosed) => break,
            Err(e) => {
                if !stop.load(Ordering::Acquire) {
                    log::warn!("wireguard accept failed: {e}");
                }
                break;
            }
        }
    }
}

pub(crate) fn resolve_listen_config(
    cfg: &WireGuardListenConfig,
) -> Result<(WgListenConfig, u16, [u8; 32]), String> {
    thurm_config::validate_wireguard_listen(cfg)?;
    if !cfg.enabled {
        return Err("wireguard.listen is disabled".into());
    }

    let listen_addr: SocketAddr = cfg
        .listen
        .trim()
        .parse()
        .map_err(|e| format!("invalid wireguard.listen.listen {:?}: {e}", cfg.listen))?;
    let addresses_raw = cfg
        .address
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "wireguard.listen.address is required".to_string())?;
    let addresses = addresses_raw
        .split(',')
        .map(|part| {
            part.trim()
                .parse::<IpCidr>()
                .map_err(|e| format!("invalid wireguard.listen.address CIDR {part:?}: {e}"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let mtu = cfg.mtu.unwrap_or(WG_DEFAULT_MTU).clamp(WG_MIN_MTU, WG_MAX_MTU);

    let private_key = resolve_secret_key(
        cfg.private_key.as_ref().map(|s| s.expose()),
        cfg.private_key_file.as_deref(),
        "wireguard.listen.private_key",
    )?;

    let mut peers = Vec::with_capacity(cfg.peers.len());
    for (idx, peer) in cfg.peers.iter().enumerate() {
        let public_key = PublicKey::from_base64(peer.public_key.trim())
            .map_err(|e| format!("wireguard.listen.peers[{idx}].public_key: {e}"))?;
        let preshared_key = if peer.preshared_key.is_some() || peer.preshared_key_file.is_some() {
            Some(resolve_secret_key(
                peer.preshared_key.as_ref().map(|s| s.expose()),
                peer.preshared_key_file.as_deref(),
                &format!("wireguard.listen.peers[{idx}].preshared_key"),
            )?)
        } else {
            None
        };
        let allowed_ips = peer
            .allowed_ips
            .iter()
            .map(|raw| {
                raw.trim().parse::<IpCidr>().map_err(|e| {
                    format!("wireguard.listen.peers[{idx}].allowed_ips {raw:?}: {e}")
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        let name = peer
            .name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        peers.push(WgListenPeerConfig {
            name,
            public_key,
            preshared_key,
            allowed_ips,
        });
    }

    let resolved = WgListenConfig {
        private_key,
        addresses,
        listen_addr,
        mtu,
        peers,
    };
    let fingerprint = fingerprint_config(&resolved, cfg.port);
    Ok((resolved, cfg.port, fingerprint))
}

fn resolve_secret_key(
    inline: Option<&str>,
    file: Option<&str>,
    field: &str,
) -> Result<SecretKey, String> {
    match (inline, file) {
        (Some(raw), None) => SecretKey::from_base64(raw.trim())
            .map_err(|e| format!("invalid {field}: {e}")),
        (None, Some(path)) => read_secret_key_file(path, field),
        (Some(_), Some(_)) => Err(format!(
            "{field} and {field}_file cannot both be set"
        )),
        (None, None) => Err(format!("{field} or {field}_file is required")),
    }
}

fn read_secret_key_file(path: &str, field: &str) -> Result<SecretKey, String> {
    let trimmed_path = path.trim();
    if trimmed_path.is_empty() || trimmed_path.contains('\0') {
        return Err(format!("invalid {field}_file path"));
    }
    let expanded = thurm_config::expand_home(trimmed_path);
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(&expanded)
        .map_err(|e| format!("open {field}_file {}: {e}", expanded.display()))?;
    let meta = file
        .metadata()
        .map_err(|e| format!("stat {field}_file {}: {e}", expanded.display()))?;
    if !meta.is_file() {
        return Err(format!(
            "{field}_file {} must be a regular file",
            expanded.display()
        ));
    }
    let euid = unsafe { libc::geteuid() };
    if meta.uid() != euid {
        return Err(format!(
            "{field}_file {} must be owned by uid {euid} (found uid {})",
            expanded.display(),
            meta.uid()
        ));
    }
    let mode = meta.mode();
    if (mode & 0o077) != 0 {
        return Err(format!(
            "{field}_file {} permissions {:04o} are too open (must not allow group/other access)",
            expanded.display(),
            mode & 0o7777
        ));
    }
    if meta.len() > MAX_KEY_FILE_BYTES as u64 {
        return Err(format!(
            "{field}_file {} exceeds {MAX_KEY_FILE_BYTES} bytes",
            expanded.display()
        ));
    }

    let mut raw = Zeroizing::new(Vec::new());
    file.take(MAX_KEY_FILE_BYTES as u64 + 1)
        .read_to_end(&mut raw)
        .map_err(|e| format!("read {field}_file {}: {e}", expanded.display()))?;
    if raw.len() > MAX_KEY_FILE_BYTES {
        return Err(format!(
            "{field}_file {} exceeds {MAX_KEY_FILE_BYTES} bytes",
            expanded.display()
        ));
    }
    let bytes = std::mem::take(&mut *raw);
    let text = Zeroizing::new(
        String::from_utf8(bytes)
            .map_err(|e| format!("invalid UTF-8 in {field}_file {}: {e}", expanded.display()))?,
    );
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err(format!("{field}_file {} is empty", expanded.display()));
    }
    SecretKey::from_base64(trimmed)
        .map_err(|e| format!("invalid WireGuard key in {field}_file {}: {e}", expanded.display()))
}

fn fingerprint_config(cfg: &WgListenConfig, port: u16) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(b"thurm-wg-listen-v1");
    hasher.update(port.to_le_bytes());
    hash_str(&mut hasher, &cfg.listen_addr.to_string());
    hasher.update(cfg.mtu.to_le_bytes());
    hasher.update(cfg.private_key.as_bytes());
    hasher.update((cfg.addresses.len() as u64).to_le_bytes());
    for addr in &cfg.addresses {
        hash_str(&mut hasher, &addr.to_string());
    }
    hasher.update((cfg.peers.len() as u64).to_le_bytes());
    for peer in &cfg.peers {
        match &peer.name {
            Some(name) => {
                hasher.update([1u8]);
                hash_str(&mut hasher, name);
            }
            None => hasher.update([0u8]),
        }
        hasher.update(peer.public_key.as_bytes());
        match &peer.preshared_key {
            Some(psk) => {
                hasher.update([1u8]);
                hasher.update(psk.as_bytes());
            }
            None => hasher.update([0u8]),
        }
        hasher.update((peer.allowed_ips.len() as u64).to_le_bytes());
        for cidr in &peer.allowed_ips {
            hash_str(&mut hasher, &cidr.to_string());
        }
    }
    hasher.finalize().into()
}

fn hash_str(hasher: &mut Sha256, s: &str) {
    hasher.update((s.len() as u64).to_le_bytes());
    hasher.update(s.as_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD as BASE64;
    use std::os::unix::fs::PermissionsExt as _;
    use thurm_config::{Config, WireGuardListenPeerConfig};

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "thurm-wg-unit-{name}-{}-{}",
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

    fn free_udp_port() -> u16 {
        std::net::UdpSocket::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    }

    fn secret_b64(sk: &SecretKey) -> String {
        BASE64.encode(sk.as_bytes())
    }

    #[test]
    fn configure_rejects_open_key_file_permissions_and_fails_closed_on_reload_error() {
        let dir = temp_dir("fail-closed");
        let server_sk = SecretKey::generate();
        let peer_sk = SecretKey::generate();
        let psk = SecretKey::generate();
        let key_path = dir.join("server.key");
        let psk_path = dir.join("peer.psk");
        std::fs::write(&key_path, format!("{}\n", secret_b64(&server_sk))).unwrap();
        std::fs::write(&psk_path, format!("{}\n", secret_b64(&psk))).unwrap();
        std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::set_permissions(&psk_path, std::fs::Permissions::from_mode(0o600)).unwrap();

        let wg = WireGuardServer::new(Arc::new(AtomicUsize::new(0)));
        let listen_port = free_udp_port();
        let mut cfg = WireGuardListenConfig {
            enabled: true,
            listen: format!("127.0.0.1:{listen_port}"),
            port: 7297,
            private_key: None,
            private_key_file: Some(key_path.display().to_string()),
            address: Some("10.88.0.1/24".into()),
            mtu: None,
            peers: vec![WireGuardListenPeerConfig {
                name: Some("phone".into()),
                public_key: peer_sk.public_key().to_base64(),
                preshared_key: None,
                preshared_key_file: Some(psk_path.display().to_string()),
                allowed_ips: vec!["10.88.0.2/32".into()],
            }],
        };

        wg.configure(&cfg).expect("initial 0o600 config succeeds");
        assert!(wg.is_running());
        assert_eq!(wg.local_udp_addr().unwrap().port(), listen_port);

        // Reloading with identical resolved config is a no-op and stays alive.
        wg.configure(&cfg).expect("unchanged reload stays alive");
        assert!(wg.is_running());

        // Loosen permissions to 0o644 and force a fingerprint change by changing PSK path or port:
        // reload must fail closed AND stop the previously running listener.
        std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o644)).unwrap();
        cfg.port = 7298;
        let err = wg
            .configure(&cfg)
            .expect_err("0o644 private_key_file must be rejected");
        assert!(err.contains("0644") || err.contains("too open"), "{err}");
        assert!(
            !wg.is_running(),
            "failed reload must stop previous listener (fail closed)"
        );

        // Restore 0o600, verify empty/oversized key files are rejected too.
        std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::write(&key_path, "a".repeat(MAX_KEY_FILE_BYTES + 1)).unwrap();
        let err = wg.configure(&cfg).expect_err("oversized key file rejected");
        assert!(err.contains("exceeds"), "{err}");
        assert!(!wg.is_running());

        wg.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn upgrade_abort_guard_stops_and_restarts_wireguard_listener() {
        let dir = temp_dir("upgrade-guard");
        let server_sk = SecretKey::generate();
        let peer_sk = SecretKey::generate();
        let listen_port = free_udp_port();
        let config = Config {
            wireguard_listen: WireGuardListenConfig {
                enabled: true,
                listen: format!("127.0.0.1:{listen_port}"),
                port: 7297,
                private_key: Some(secret_b64(&server_sk).into()),
                private_key_file: None,
                address: Some("10.89.0.1/24".into()),
                mtu: None,
                peers: vec![WireGuardListenPeerConfig {
                    name: Some("laptop".into()),
                    public_key: peer_sk.public_key().to_base64(),
                    preshared_key: None,
                    preshared_key_file: None,
                    allowed_ips: vec!["10.89.0.2/32".into()],
                }],
            },
            ..Default::default()
        };

        let daemon = Daemon::new(
            config.clone(),
            dir.join("d.sock"),
            dir.join("state"),
            Arc::new(AtomicBool::new(false)),
        );
        daemon
            .wireguard
            .configure(&config.wireguard_listen)
            .expect("start listener");
        assert!(daemon.wireguard.is_running());

        {
            let _guard = crate::upgrade::stop_wireguard_with_abort_guard(&daemon);
            assert!(
                !daemon.wireguard.is_running(),
                "listener must be stopped before exec"
            );
        }
        assert!(
            daemon.wireguard.is_running(),
            "dropping abort guard must restart listener"
        );

        daemon.notify_shutdown();
        assert!(!daemon.wireguard.is_running());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn restart_on_the_same_port_survives_concurrent_spawns() {
        struct Spawners {
            stop: Arc<AtomicBool>,
            threads: Vec<std::thread::JoinHandle<()>>,
        }
        impl Drop for Spawners {
            fn drop(&mut self) {
                self.stop.store(true, Ordering::Relaxed);
                for t in self.threads.drain(..) {
                    let _ = t.join();
                }
            }
        }

        let stop = Arc::new(AtomicBool::new(false));
        let threads: Vec<_> = (0..4)
            .map(|_| {
                let stop = stop.clone();
                std::thread::spawn(move || {
                    while !stop.load(Ordering::Relaxed) {
                        let mut cmd = std::process::Command::new("/bin/sh");
                        cmd.args(["-c", ""])
                            .stdin(std::process::Stdio::null())
                            .stdout(std::process::Stdio::null())
                            .stderr(std::process::Stdio::null());
                        if let Ok(mut child) = crate::pty::spawn_locked(&mut cmd) {
                            let _ = child.wait();
                        }
                    }
                })
            })
            .collect();
        let _spawners = Spawners { stop, threads };

        let server_sk = SecretKey::generate();
        let peer_sk = SecretKey::generate();
        let mut cfg = WireGuardListenConfig {
            enabled: true,
            listen: format!("127.0.0.1:{}", free_udp_port()),
            port: 7297,
            private_key: Some(secret_b64(&server_sk).into()),
            private_key_file: None,
            address: Some("10.90.0.1/24".into()),
            mtu: None,
            peers: vec![WireGuardListenPeerConfig {
                name: None,
                public_key: peer_sk.public_key().to_base64(),
                preshared_key: None,
                preshared_key_file: None,
                allowed_ips: vec!["10.90.0.2/32".into()],
            }],
        };
        let wg = WireGuardServer::new(Arc::new(AtomicUsize::new(0)));
        wg.configure(&cfg).expect("start listener");
        for round in 0..40 {
            wg.stop();
            wg.configure(&cfg)
                .unwrap_or_else(|e| panic!("restart {round} on the same port: {e}"));
            cfg.port = if cfg.port == 7297 { 7298 } else { 7297 };
            wg.configure(&cfg)
                .unwrap_or_else(|e| panic!("reload {round} on the same port: {e}"));
            assert!(wg.is_running());
        }
        wg.stop();
    }
}
