//! Iroh QUIC server listener, bounded accept channel, and live peer revocation handle.

use std::sync::Arc;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, TryRecvError};
use iroh::endpoint::{VarInt, presets};
use iroh::{Endpoint, EndpointAddr, RelayMode, RelayUrl, SecretKey};
use parking_lot::Mutex;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};

use crate::ALPN;
use crate::bridge::bridge_bidi_stream_cancellable;
use crate::error::IrohError;
use crate::gate::{GateHook, MAX_TRACKED_CONNS_PER_PEER, PeerGate};
use crate::stream::IrohStream;
use crate::types::{PeerId, PeerMeta};

/// Bounded backlog of accepted streams waiting for the daemon accept thread.
const MAX_ACCEPT_BACKLOG: usize = 64;

/// Maximum concurrent connection-handler tasks spawned by the accept loop.
const MAX_CONCURRENT_CONNECTIONS: usize = 256;

/// Timeout for graceful `Endpoint::close()` during [`IrohServerHandle::shutdown`].
const SHUTDOWN_CLOSE_TIMEOUT: Duration = Duration::from_secs(2);

/// Configuration for starting an [`IrohServerHandle`].
#[derive(Clone, Debug)]
pub struct IrohServerConfig {
    pub secret_key: SecretKey,
    /// Optional custom `https://` relay URL; `None` uses n0 default relays (unless `disable_relay`).
    pub relay_url: Option<String>,
    /// Enable public Pkarr/DNS address lookup and publication (default `true`).
    pub discovery: bool,
    /// Disable relay connectivity completely (for deterministic offline/loopback tests).
    pub disable_relay: bool,
    /// Initial allowlisted peers (config + paired).
    pub initial_peers: Vec<PeerMeta>,
}

impl IrohServerConfig {
    /// Creates a standard server config with n0 relays and discovery enabled.
    pub fn new(secret_key: SecretKey, initial_peers: Vec<PeerMeta>) -> Self {
        Self {
            secret_key,
            relay_url: None,
            discovery: true,
            disable_relay: false,
            initial_peers,
        }
    }
}

/// Blocking stream of accepted [`IrohStream`]s produced by an [`IrohServerHandle`].
#[derive(Debug)]
pub struct IrohAcceptStream {
    rx: Receiver<(IrohStream, OwnedSemaphorePermit)>,
    gate: Arc<PeerGate>,
}

impl IrohAcceptStream {
    fn is_stream_authorized(&self, stream: &IrohStream) -> bool {
        !stream.is_connection_closed() && self.gate.lookup(&stream.peer_id()).is_some()
    }

    /// Blocks until the next authorized peer stream is accepted, or returns `None` once the
    /// server shuts down. Any queued streams whose connection was closed or revoked while waiting
    /// in the backlog are discarded.
    pub fn accept(&self) -> Option<IrohStream> {
        loop {
            let (stream, _permit) = self.rx.recv().ok()?;
            if self.is_stream_authorized(&stream) {
                return Some(stream);
            }
        }
    }

    /// Blocks up to `timeout` waiting for the next authorized peer stream, discarding any queued
    /// streams whose connection was closed or revoked while waiting in the backlog.
    pub fn accept_timeout(&self, timeout: Duration) -> Result<IrohStream, RecvTimeoutError> {
        let Some(deadline) = Instant::now().checked_add(timeout) else {
            return self.accept().ok_or(RecvTimeoutError::Disconnected);
        };
        loop {
            let (stream, _permit) = self.rx.recv_deadline(deadline)?;
            if self.is_stream_authorized(&stream) {
                return Ok(stream);
            }
        }
    }

    /// Non-blocking check for an already-accepted peer stream, discarding any queued streams
    /// whose connection was closed or revoked while waiting in the backlog.
    pub fn try_accept(&self) -> Result<IrohStream, TryRecvError> {
        loop {
            let (stream, _permit) = self.rx.try_recv()?;
            if self.is_stream_authorized(&stream) {
                return Ok(stream);
            }
        }
    }
}

impl Iterator for IrohAcceptStream {
    type Item = IrohStream;

    fn next(&mut self) -> Option<Self::Item> {
        self.accept()
    }
}

/// Handle owning a running Iroh QUIC listener endpoint and its dedicated Tokio runtime.
pub struct IrohServerHandle {
    endpoint: Endpoint,
    endpoint_id: PeerId,
    gate: Arc<PeerGate>,
    handle: tokio::runtime::Handle,
    shutdown_tx: Mutex<Option<watch::Sender<bool>>>,
    accept_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    rt: Mutex<Option<tokio::runtime::Runtime>>,
}

impl std::fmt::Debug for IrohServerHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IrohServerHandle")
            .field("endpoint_id", &self.endpoint_id)
            .finish()
    }
}

impl IrohServerHandle {
    /// Starts the Iroh listener on a dedicated 2-thread Tokio runtime (`"thurm-iroh-srv"`).
    pub fn start(cfg: IrohServerConfig) -> Result<(Self, IrohAcceptStream), IrohError> {
        Self::start_with_limits(cfg, MAX_TRACKED_CONNS_PER_PEER, MAX_ACCEPT_BACKLOG)
    }

    #[doc(hidden)]
    pub fn start_with_limits(
        cfg: IrohServerConfig,
        max_tracked_conns_per_peer: usize,
        max_accept_backlog: usize,
    ) -> Result<(Self, IrohAcceptStream), IrohError> {
        let parsed_relay = parse_optional_relay(cfg.relay_url.as_deref())?;
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("thurm-iroh-srv")
            .enable_all()
            .build()
            .map_err(|e| IrohError::Runtime(e.to_string()))?;

        let gate = Arc::new(PeerGate::with_max_tracked_conns(
            cfg.initial_peers,
            max_tracked_conns_per_peer,
        ));
        let hook = GateHook(Arc::clone(&gate));

        let endpoint = rt.block_on(async {
            let mut builder = if cfg.disable_relay {
                Endpoint::builder(presets::Minimal).relay_mode(RelayMode::Disabled)
            } else if cfg.discovery {
                let b = Endpoint::builder(presets::N0);
                if let Some(relay) = parsed_relay {
                    b.relay_mode(RelayMode::custom([relay]))
                } else {
                    b
                }
            } else {
                let mode = match parsed_relay {
                    Some(relay) => RelayMode::custom([relay]),
                    None => RelayMode::Default,
                };
                Endpoint::builder(presets::Minimal).relay_mode(mode)
            };

            builder = builder
                .secret_key(cfg.secret_key)
                .alpns(vec![ALPN.to_vec()])
                .hooks(hook);

            builder
                .bind()
                .await
                .map_err(|e| IrohError::Bind(e.to_string()))
        })?;

        let endpoint_id = PeerId::from_inner(endpoint.id());
        let backlog_cap = max_accept_backlog.max(1);
        let backlog = Arc::new(Semaphore::new(backlog_cap));
        let (tx, rx) = crossbeam_channel::bounded(backlog_cap);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let handle = rt.handle().clone();
        let accept_task = handle.spawn(run_accept_loop(
            endpoint.clone(),
            Arc::clone(&gate),
            tx,
            backlog,
            shutdown_rx,
            handle.clone(),
        ));

        Ok((
            Self {
                endpoint,
                endpoint_id,
                gate: Arc::clone(&gate),
                handle,
                shutdown_tx: Mutex::new(Some(shutdown_tx)),
                accept_task: Mutex::new(Some(accept_task)),
                rt: Mutex::new(Some(rt)),
            },
            IrohAcceptStream { rx, gate },
        ))
    }

    pub fn endpoint_id(&self) -> PeerId {
        self.endpoint_id
    }

    pub fn addr(&self) -> EndpointAddr {
        self.endpoint.addr()
    }

    /// Returns the endpoint's current home relay URL, if connected to a relay.
    pub fn relay_url(&self) -> Option<String> {
        self.endpoint
            .addr()
            .relay_urls()
            .next()
            .map(ToString::to_string)
    }

    /// Replaces the allowlist and immediately disconnects any active peers removed from it.
    pub fn set_peers(&self, peers: Vec<PeerMeta>) {
        self.gate.set_peers(peers);
    }

    /// Adds or updates one allowlisted peer.
    pub fn allow_peer(&self, peer: PeerMeta) {
        self.gate.allow_peer(peer);
    }

    /// Revokes one peer by [`PeerId`] and immediately closes its active connections.
    pub fn revoke_peer(&self, id: &PeerId) -> usize {
        self.gate.revoke_peer(id)
    }

    /// Revokes all peers with matching `name` and immediately closes their active connections.
    pub fn revoke_named(&self, name: &str) -> Vec<PeerId> {
        self.gate.revoke_named(name)
    }

    /// Signals the endpoint that the host network interface changed (e.g. wake from sleep).
    pub fn network_change(&self) {
        let ep = self.endpoint.clone();
        self.handle.spawn(async move {
            ep.network_change().await;
        });
    }

    /// Cleanly stops the accept loop, closes all active connections and the QUIC endpoint, and
    /// shuts down the dedicated Tokio runtime. Idempotent and safe to call or drop from inside a
    /// Tokio runtime.
    pub fn shutdown(&self) {
        if let Some(tx) = self.shutdown_tx.lock().take() {
            let _ = tx.send(true);
        }
        if let Some(task) = self.accept_task.lock().take() {
            task.abort();
        }
        self.gate.close_all();
        if let Some(rt) = self.rt.lock().take() {
            crate::shutdown_runtime_safely(rt, self.endpoint.clone(), SHUTDOWN_CLOSE_TIMEOUT);
        }
    }
}

impl Drop for IrohServerHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

pub(crate) fn parse_optional_relay(raw: Option<&str>) -> Result<Option<RelayUrl>, IrohError> {
    match raw {
        Some(url) => {
            let normalized =
                thurm_config::validate_iroh_relay_url(url).map_err(IrohError::InvalidRelayUrl)?;
            let parsed: RelayUrl = normalized
                .parse()
                .map_err(|e| IrohError::InvalidRelayUrl(format!("{e}")))?;
            Ok(Some(parsed))
        }
        None => Ok(None),
    }
}

async fn run_accept_loop(
    endpoint: Endpoint,
    gate: Arc<PeerGate>,
    tx: Sender<(IrohStream, OwnedSemaphorePermit)>,
    backlog: Arc<Semaphore>,
    mut shutdown_rx: watch::Receiver<bool>,
    rt: tokio::runtime::Handle,
) {
    let permits = Arc::new(Semaphore::new(MAX_CONCURRENT_CONNECTIONS));
    loop {
        let incoming = tokio::select! {
            biased;
            _ = shutdown_rx.changed() => break,
            inc = endpoint.accept() => match inc {
                Some(inc) => inc,
                None => break,
            },
        };

        let Ok(permit) = Arc::clone(&permits).try_acquire_owned() else {
            log::warn!("thurm-iroh: connection limit reached, dropping incoming connection");
            drop(incoming);
            continue;
        };

        let gate = Arc::clone(&gate);
        let tx = tx.clone();
        let backlog = Arc::clone(&backlog);
        let conn_shutdown = shutdown_rx.clone();
        let rt_clone = rt.clone();
        tokio::spawn(async move {
            let _permit = permit;
            handle_incoming_connection(incoming, gate, tx, backlog, conn_shutdown, rt_clone).await;
        });
    }
}

async fn handle_incoming_connection(
    incoming: iroh::endpoint::Incoming,
    gate: Arc<PeerGate>,
    tx: Sender<(IrohStream, OwnedSemaphorePermit)>,
    backlog: Arc<Semaphore>,
    mut shutdown_rx: watch::Receiver<bool>,
    rt: tokio::runtime::Handle,
) {
    let conn = tokio::select! {
        biased;
        _ = shutdown_rx.changed() => return,
        res = incoming => match res {
            Ok(c) => c,
            Err(err) => {
                log::debug!("thurm-iroh: incoming connection rejected/failed: {err}");
                return;
            }
        },
    };

    let peer_id = PeerId::from_inner(conn.remote_id());
    if gate.lookup(&peer_id).is_none() {
        conn.close(VarInt::from_u32(crate::CLOSE_REVOKED), b"revoked");
        return;
    }

    loop {
        let (mut send, mut recv) = tokio::select! {
            biased;
            _ = shutdown_rx.changed() => break,
            bi = conn.accept_bi() => match bi {
                Ok(pair) => pair,
                Err(_) => break,
            },
        };

        let Some(meta) = gate.lookup(&peer_id) else {
            conn.close(VarInt::from_u32(crate::CLOSE_REVOKED), b"revoked");
            break;
        };

        // Reserve accept backlog capacity BEFORE allocating a socketpair or spawning bridge tasks.
        let Ok(backlog_permit) = Arc::clone(&backlog).try_acquire_owned() else {
            log::warn!("thurm-iroh: accept backlog full; resetting stream for {peer_id}");
            let _ = send.reset(VarInt::from_u32(crate::CLOSE_BACKLOG_FULL));
            let _ = recv.stop(VarInt::from_u32(crate::CLOSE_BACKLOG_FULL));
            continue;
        };

        let (sync_end, cancel) = match bridge_bidi_stream_cancellable(&rt, send, recv) {
            Ok(pair) => pair,
            Err(err) => {
                log::warn!("thurm-iroh: failed to bridge stream for {peer_id}: {err}");
                continue;
            }
        };

        let stream = IrohStream::new(sync_end, peer_id, meta.name, conn.weak_handle());
        if let Err(err) = tx.try_send((stream, backlog_permit)) {
            cancel.cancel();
            log::warn!("thurm-iroh: accept channel closed ({err}); cancelled bridge");
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::{ErrorKind, Read, Write};
    use std::thread;

    use super::*;
    use crate::{IrohClient, IrohClientConfig, IrohTarget, PeerSource, generate_secret_key};

    fn test_client(secret_key: SecretKey) -> IrohClient {
        IrohClient::start_with_config(IrohClientConfig {
            secret_key,
            relay_url: None,
            discovery: false,
            disable_relay: true,
        })
        .expect("start test client")
    }

    #[test]
    fn peer_gate_cap_rejects_excess_connections_without_evicting_live_handles() {
        let key = generate_secret_key();
        let peer_id = PeerId::from_inner(key.public());
        let (server, accept) = IrohServerHandle::start_with_limits(
            IrohServerConfig {
                secret_key: generate_secret_key(),
                relay_url: None,
                discovery: false,
                disable_relay: true,
                initial_peers: vec![PeerMeta {
                    id: peer_id,
                    name: Some("multi-conn-peer".into()),
                    source: PeerSource::Paired,
                }],
            },
            2,
            16,
        )
        .expect("start capped server");
        let target = IrohTarget::from_endpoint_addr(&server.addr()).unwrap();

        // Two distinct clients sharing the same peer identity fill the 2-connection cap.
        let c1 = test_client(key.clone());
        let c2 = test_client(key.clone());
        let c3 = test_client(key);

        let mut cs1 = c1.open_stream(&target, Duration::from_secs(5)).unwrap();
        cs1.write_all(b"1").unwrap();
        let mut s1 = accept.accept_timeout(Duration::from_secs(5)).unwrap();
        let mut b = [0u8; 1];
        s1.read_exact(&mut b).unwrap();
        assert_eq!(&b, b"1");

        let mut cs2 = c2.open_stream(&target, Duration::from_secs(5)).unwrap();
        cs2.write_all(b"2").unwrap();
        let mut s2 = accept.accept_timeout(Duration::from_secs(5)).unwrap();
        s2.read_exact(&mut b).unwrap();
        assert_eq!(&b, b"2");

        // 3rd simultaneous connection for the same peer MUST be rejected instead of evicting s1.
        match c3.open_stream(&target, Duration::from_secs(3)) {
            Err(err) => assert!(
                !matches!(err, IrohError::Timeout),
                "excess connection should fail with rejection, not timeout: {err:?}"
            ),
            Ok(mut cs3) => {
                cs3.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
                let _ = cs3.write_all(b"3");
                let mut probe = [0u8; 4];
                let r = cs3.read(&mut probe);
                assert!(
                    matches!(r, Ok(0))
                        || matches!(
                            r,
                            Err(ref e)
                                if !matches!(e.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock)
                        ),
                    "3rd connection must be rejected, got {r:?}"
                );
            }
        }
        assert!(
            accept.accept_timeout(Duration::from_millis(200)).is_err(),
            "3rd connection must never be accepted"
        );

        // Revoking the peer MUST close BOTH original live connections (neither was evicted!).
        s1.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        s2.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let closed = server.revoke_peer(&peer_id);
        assert_eq!(closed, 2, "all 2 live connections must remain tracked and be closed");

        let mut eof = [0u8; 4];
        assert_eq!(s1.read(&mut eof).unwrap(), 0);
        assert_eq!(s2.read(&mut eof).unwrap(), 0);
        assert!(s1.is_connection_closed());
        assert!(s2.is_connection_closed());

        c1.shutdown();
        c2.shutdown();
        c3.shutdown();
        server.shutdown();
    }

    #[test]
    fn accept_backlog_reserves_capacity_before_bridging_and_resets_overflow() {
        let key = generate_secret_key();
        let peer_id = PeerId::from_inner(key.public());
        let (server, accept) = IrohServerHandle::start_with_limits(
            IrohServerConfig {
                secret_key: generate_secret_key(),
                relay_url: None,
                discovery: false,
                disable_relay: true,
                initial_peers: vec![PeerMeta {
                    id: peer_id,
                    name: Some("burst".into()),
                    source: PeerSource::Config,
                }],
            },
            8,
            2,
        )
        .expect("start backlog-capped server");
        let target = IrohTarget::from_endpoint_addr(&server.addr()).unwrap();
        let client = test_client(key);

        // Fill the 2-slot accept backlog without consuming from `accept`.
        let mut s1 = client.open_stream(&target, Duration::from_secs(5)).unwrap();
        s1.write_all(b"a").unwrap();
        let mut s2 = client.open_stream(&target, Duration::from_secs(5)).unwrap();
        s2.write_all(b"b").unwrap();
        thread::sleep(Duration::from_millis(100));

        // 3rd stream overflows the backlog and must be reset immediately rather than stalling.
        let mut s3 = client.open_stream(&target, Duration::from_secs(5)).unwrap();
        s3.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let _ = s3.write_all(b"c");
        let mut buf = [0u8; 4];
        let overflow_read = s3.read(&mut buf);
        assert!(
            matches!(overflow_read, Ok(0))
                || matches!(
                    overflow_read,
                    Err(ref e)
                        if !matches!(e.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock)
                ),
            "overflow stream must be reset/closed, got {overflow_read:?}"
        );

        // Drain the 2 queued streams; their backlog permits are released.
        let mut a1 = accept.accept_timeout(Duration::from_secs(5)).unwrap();
        let mut a2 = accept.accept_timeout(Duration::from_secs(5)).unwrap();
        let mut got = [0u8; 1];
        let mut seen = Vec::new();
        a1.read_exact(&mut got).unwrap();
        seen.push(got[0]);
        a2.read_exact(&mut got).unwrap();
        seen.push(got[0]);
        seen.sort();
        assert_eq!(seen, vec![b'a', b'b']);
        assert!(matches!(accept.try_accept(), Err(TryRecvError::Empty)));

        // After draining, a new stream succeeds again.
        let mut s4 = client.open_stream(&target, Duration::from_secs(5)).unwrap();
        s4.write_all(b"d").unwrap();
        let mut a4 = accept.accept_timeout(Duration::from_secs(5)).unwrap();
        a4.read_exact(&mut got).unwrap();
        assert_eq!(&got, b"d");

        client.shutdown();
        server.shutdown();
    }
}
