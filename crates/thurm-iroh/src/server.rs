//! Iroh QUIC server listener, bounded accept channel, and live peer revocation handle.

use std::sync::Arc;
use std::time::Duration;

use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, TryRecvError};
use iroh::endpoint::presets;
use iroh::{Endpoint, EndpointAddr, RelayMode, RelayUrl, SecretKey};
use parking_lot::Mutex;
use tokio::sync::{Semaphore, watch};

use crate::ALPN;
use crate::bridge::bridge_bidi_stream;
use crate::error::IrohError;
use crate::gate::{GateHook, PeerGate};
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
    rx: Receiver<IrohStream>,
}

impl IrohAcceptStream {
    /// Blocks until the next authorized peer stream is accepted, or returns `None` once the
    /// server shuts down.
    pub fn accept(&self) -> Option<IrohStream> {
        self.rx.recv().ok()
    }

    /// Blocks up to `timeout` waiting for the next authorized peer stream.
    pub fn accept_timeout(&self, timeout: Duration) -> Result<IrohStream, RecvTimeoutError> {
        self.rx.recv_timeout(timeout)
    }

    /// Non-blocking check for an already-accepted peer stream.
    pub fn try_accept(&self) -> Result<IrohStream, TryRecvError> {
        self.rx.try_recv()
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
        let parsed_relay = parse_optional_relay(cfg.relay_url.as_deref())?;
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("thurm-iroh-srv")
            .enable_all()
            .build()
            .map_err(|e| IrohError::Runtime(e.to_string()))?;

        let gate = Arc::new(PeerGate::new(cfg.initial_peers));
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
        let (tx, rx) = crossbeam_channel::bounded(MAX_ACCEPT_BACKLOG);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let handle = rt.handle().clone();
        let accept_task = handle.spawn(run_accept_loop(
            endpoint.clone(),
            Arc::clone(&gate),
            tx,
            shutdown_rx,
            handle.clone(),
        ));

        Ok((
            Self {
                endpoint,
                endpoint_id,
                gate,
                handle,
                shutdown_tx: Mutex::new(Some(shutdown_tx)),
                accept_task: Mutex::new(Some(accept_task)),
                rt: Mutex::new(Some(rt)),
            },
            IrohAcceptStream { rx },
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
    /// shuts down the dedicated Tokio runtime. Idempotent.
    pub fn shutdown(&self) {
        if let Some(tx) = self.shutdown_tx.lock().take() {
            let _ = tx.send(true);
        }
        if let Some(task) = self.accept_task.lock().take() {
            task.abort();
        }
        self.gate.close_all();
        if let Some(rt) = self.rt.lock().take() {
            let ep = self.endpoint.clone();
            rt.block_on(async {
                let _ = tokio::time::timeout(SHUTDOWN_CLOSE_TIMEOUT, ep.close()).await;
            });
            rt.shutdown_timeout(Duration::from_millis(250));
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
    tx: Sender<IrohStream>,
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
        let conn_shutdown = shutdown_rx.clone();
        let rt_clone = rt.clone();
        tokio::spawn(async move {
            let _permit = permit;
            handle_incoming_connection(incoming, gate, tx, conn_shutdown, rt_clone).await;
        });
    }
}

async fn handle_incoming_connection(
    incoming: iroh::endpoint::Incoming,
    gate: Arc<PeerGate>,
    tx: Sender<IrohStream>,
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
        conn.close(iroh::endpoint::VarInt::from_u32(crate::CLOSE_REVOKED), b"revoked");
        return;
    }

    loop {
        let (send, recv) = tokio::select! {
            biased;
            _ = shutdown_rx.changed() => break,
            bi = conn.accept_bi() => match bi {
                Ok(pair) => pair,
                Err(_) => break,
            },
        };

        let Some(meta) = gate.lookup(&peer_id) else {
            conn.close(iroh::endpoint::VarInt::from_u32(crate::CLOSE_REVOKED), b"revoked");
            break;
        };

        let sync_end = match bridge_bidi_stream(&rt, send, recv) {
            Ok(s) => s,
            Err(err) => {
                log::warn!("thurm-iroh: failed to bridge stream for {peer_id}: {err}");
                continue;
            }
        };

        let stream = IrohStream::new(sync_end, peer_id, meta.name, conn.weak_handle());
        if let Err(err) = tx.try_send(stream) {
            log::warn!("thurm-iroh: accept backlog full or closed ({err}); dropping stream");
        }
    }
}
