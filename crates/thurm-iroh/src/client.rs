//! Reusable Iroh QUIC client endpoint with per-peer connection pooling and [`StreamOpener`].

use std::collections::HashMap;
use std::ops::{Deref, DerefMut};
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use iroh::endpoint::{Connection, VarInt, presets};
use iroh::{Endpoint, EndpointAddr, RelayMode, SecretKey};
use parking_lot::Mutex;
use thurm_client::ClientError;
use thurm_client::stream::StreamOpener;
use tokio::sync::watch;

use crate::ALPN;
use crate::bridge::bridge_bidi_stream;
use crate::error::IrohError;
use crate::server::parse_optional_relay;
use crate::types::{IrohTarget, PeerId};

/// Maximum time a health probe waits for bidi stream credit on a saturated pooled QUIC connection
/// before falling back to a dedicated ephemeral probe connection.
const PROBE_POOLED_CREDIT_WAIT: Duration = Duration::from_millis(200);

async fn wait_cancel(cancel: Option<&AtomicBool>) {
    match cancel {
        Some(flag) => {
            while !flag.load(Ordering::Acquire) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
        None => std::future::pending::<()>().await,
    }
}

/// Bidirectional stream opened by [`IrohClient::open_probe_stream`].
///
/// When the probe had to open an ephemeral QUIC connection (because the pooled data connection's
/// bidirectional stream credit was saturated), dropping this guard closes that ephemeral
/// connection immediately so server-side per-peer tracking slots are never leaked.
#[derive(Debug)]
pub struct IrohProbeStream {
    stream: UnixStream,
    ephemeral_conn: Option<Connection>,
}

impl Deref for IrohProbeStream {
    type Target = UnixStream;

    fn deref(&self) -> &Self::Target {
        &self.stream
    }
}

impl DerefMut for IrohProbeStream {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.stream
    }
}

impl Drop for IrohProbeStream {
    fn drop(&mut self) {
        if let Some(conn) = self.ephemeral_conn.take() {
            conn.close(VarInt::from_u32(crate::CLOSE_SHUTDOWN), b"probe-done");
        }
    }
}

/// Maximum number of distinct peers kept in the client's connection pool.
const MAX_POOLED_PEERS: usize = 64;

/// Timeout for graceful `Endpoint::close()` during [`IrohClient::shutdown`].
const SHUTDOWN_CLOSE_TIMEOUT: Duration = Duration::from_secs(2);

/// Configuration for creating an [`IrohClient`].
#[derive(Clone, Debug)]
pub struct IrohClientConfig {
    pub secret_key: SecretKey,
    pub relay_url: Option<String>,
    pub discovery: bool,
    /// Disable relay connectivity completely (for deterministic offline/loopback tests).
    pub disable_relay: bool,
}

type PeerSlot = Arc<tokio::sync::Mutex<Option<Connection>>>;

struct IrohClientInner {
    endpoint: Endpoint,
    endpoint_id: PeerId,
    handle: tokio::runtime::Handle,
    conns: Mutex<HashMap<PeerId, PeerSlot>>,
    closed: std::sync::atomic::AtomicBool,
    shutdown_tx: Mutex<Option<watch::Sender<bool>>>,
    shutdown_rx: watch::Receiver<bool>,
    rt: Mutex<Option<tokio::runtime::Runtime>>,
}

impl Drop for IrohClientInner {
    fn drop(&mut self) {
        self.shutdown_inner();
    }
}

impl IrohClientInner {
    fn shutdown_inner(&self) {
        if self
            .closed
            .swap(true, std::sync::atomic::Ordering::AcqRel)
        {
            return;
        }
        // Wake and cancel any in-flight `open_stream` dials immediately so shutdown never blocks
        // waiting on a slow or hung dial holding a per-peer slot mutex.
        if let Some(tx) = self.shutdown_tx.lock().take() {
            let _ = tx.send(true);
        }
        let slots: Vec<PeerSlot> = {
            let mut map = self.conns.lock();
            map.drain().map(|(_, slot)| slot).collect()
        };
        for slot in slots {
            if let Ok(mut guard) = slot.try_lock()
                && let Some(conn) = guard.take()
            {
                conn.close(VarInt::from_u32(crate::CLOSE_SHUTDOWN), b"shutdown");
            }
        }
        if let Some(rt) = self.rt.lock().take() {
            // Close the endpoint immediately (aborting any remaining in-flight dials/connections)
            // and shut down the runtime safely even if dropped inside a Tokio worker.
            crate::shutdown_runtime_safely(rt, self.endpoint.clone(), SHUTDOWN_CLOSE_TIMEOUT);
        }
    }

    fn peer_slot(&self, peer_id: PeerId) -> PeerSlot {
        let mut map = self.conns.lock();
        if let Some(slot) = map.get(&peer_id) {
            return Arc::clone(slot);
        }
        if map.len() >= MAX_POOLED_PEERS {
            // Evict any dead slots first; if still full, evict one arbitrary entry.
            map.retain(|_, slot| {
                slot.try_lock()
                    .ok()
                    .and_then(|g| g.as_ref().map(|c| c.close_reason().is_none()))
                    .unwrap_or(true)
            });
            if map.len() >= MAX_POOLED_PEERS
                && let Some(&evict_id) = map.keys().next()
            {
                map.remove(&evict_id);
            }
        }
        let slot = Arc::new(tokio::sync::Mutex::new(None));
        map.insert(peer_id, Arc::clone(&slot));
        slot
    }
}

/// Reusable process-wide Iroh QUIC client with per-peer connection pooling.
///
/// Cheaply cloneable; all clones share the same underlying `iroh::Endpoint` and connection pool.
#[derive(Clone)]
pub struct IrohClient {
    inner: Arc<IrohClientInner>,
}

impl std::fmt::Debug for IrohClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IrohClient")
            .field("endpoint_id", &self.inner.endpoint_id)
            .finish()
    }
}

impl IrohClient {
    /// Starts an [`IrohClient`] on a dedicated 2-thread Tokio runtime (`"thurm-iroh-cli"`).
    pub fn start(
        secret_key: SecretKey,
        relay_url: Option<String>,
        discovery: bool,
    ) -> Result<Self, IrohError> {
        Self::start_with_config(IrohClientConfig {
            secret_key,
            relay_url,
            discovery,
            disable_relay: false,
        })
    }

    /// Starts an [`IrohClient`] with full configuration (including `disable_relay` for offline
    /// loopback tests).
    pub fn start_with_config(cfg: IrohClientConfig) -> Result<Self, IrohError> {
        let parsed_relay = parse_optional_relay(cfg.relay_url.as_deref())?;
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("thurm-iroh-cli")
            .enable_all()
            .build()
            .map_err(|e| IrohError::Runtime(e.to_string()))?;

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

            builder = builder.secret_key(cfg.secret_key);
            builder
                .bind()
                .await
                .map_err(|e| IrohError::Bind(e.to_string()))
        })?;

        let endpoint_id = PeerId::from_inner(endpoint.id());
        let handle = rt.handle().clone();
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        Ok(Self {
            inner: Arc::new(IrohClientInner {
                endpoint,
                endpoint_id,
                handle,
                conns: Mutex::new(HashMap::new()),
                closed: std::sync::atomic::AtomicBool::new(false),
                shutdown_tx: Mutex::new(Some(shutdown_tx)),
                shutdown_rx,
                rt: Mutex::new(Some(rt)),
            }),
        })
    }

    pub fn endpoint_id(&self) -> PeerId {
        self.inner.endpoint_id
    }

    pub fn addr(&self) -> EndpointAddr {
        self.inner.endpoint.addr()
    }

    /// Opens a bidirectional QUIC stream to `target` (reusing a healthy pooled `Connection` when
    /// available, or reconnecting transparently) and bridges it onto a blocking [`UnixStream`].
    pub fn open_stream(
        &self,
        target: &IrohTarget,
        timeout: Duration,
    ) -> Result<UnixStream, IrohError> {
        self.open_stream_cancellable(target, timeout, None)
    }

    /// Like [`Self::open_stream`], cooperatively aborting within ~20 ms if `cancel` is set without
    /// evicting any healthy pooled peer connection.
    pub fn open_stream_cancellable(
        &self,
        target: &IrohTarget,
        timeout: Duration,
        cancel: Option<&AtomicBool>,
    ) -> Result<UnixStream, IrohError> {
        if self.inner.closed.load(Ordering::Acquire) {
            return Err(IrohError::Closed);
        }
        if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
            return Err(IrohError::Cancelled);
        }

        let peer_id = target.endpoint_id();
        let addr = target.to_endpoint_addr();
        let slot = self.inner.peer_slot(peer_id);
        let endpoint = self.inner.endpoint.clone();
        let rt_handle = self.inner.handle.clone();
        let mut shutdown_rx = self.inner.shutdown_rx.clone();

        self.inner.handle.block_on(async move {
            let res = tokio::time::timeout(timeout, async move {
                tokio::select! {
                    biased;
                    _ = shutdown_rx.wait_for(|&closed| closed) => Err(IrohError::Closed),
                    () = wait_cancel(cancel) => Err(IrohError::Cancelled),
                    dial = async {
                        // Clone any healthy pooled connection without holding `slot` across
                        // `open_bi().await`, so stream-credit waits never serialize unrelated callers.
                        let existing_conn = {
                            let mut guard = slot.lock().await;
                            match guard.as_ref() {
                                Some(c) if c.close_reason().is_none() => Some(c.clone()),
                                Some(_) => {
                                    *guard = None;
                                    None
                                }
                                None => None,
                            }
                        };
                        if let Some(existing) = existing_conn {
                            if let Ok((send, recv)) = existing.open_bi().await {
                                return bridge_bidi_stream(&rt_handle, send, recv)
                                    .map_err(IrohError::Io);
                            }
                            let mut guard = slot.lock().await;
                            if guard
                                .as_ref()
                                .is_some_and(|c| c.stable_id() == existing.stable_id())
                            {
                                *guard = None;
                            }
                        }

                        let mut guard = slot.lock().await;
                        if let Some(existing) = guard.as_ref()
                            && existing.close_reason().is_none()
                        {
                            let existing = existing.clone();
                            drop(guard);
                            if let Ok((send, recv)) = existing.open_bi().await {
                                return bridge_bidi_stream(&rt_handle, send, recv)
                                    .map_err(IrohError::Io);
                            }
                            let mut g = slot.lock().await;
                            if g.as_ref()
                                .is_some_and(|c| c.stable_id() == existing.stable_id())
                            {
                                *g = None;
                            }
                            guard = g;
                        }

                        let conn = endpoint
                            .connect(addr, ALPN)
                            .await
                            .map_err(|e| IrohError::Connect(e.to_string()))?;
                        let (send, recv) = conn
                            .open_bi()
                            .await
                            .map_err(|e| IrohError::Stream(e.to_string()))?;
                        *guard = Some(conn);
                        bridge_bidi_stream(&rt_handle, send, recv).map_err(IrohError::Io)
                    } => dial,
                }
            })
            .await;

            match res {
                Ok(inner) => inner,
                Err(_) => Err(IrohError::Timeout),
            }
        })
    }

    /// Opens a bidirectional QUIC stream dedicated to a health probe against `target`.
    ///
    /// Tries the pooled connection first with a short credit wait (`PROBE_POOLED_CREDIT_WAIT`).
    /// When the pooled connection is still open (`close_reason().is_none()`) but its QUIC
    /// bidirectional stream credit is saturated (e.g. 100 active streams), leaves the pooled
    /// connection intact and dials a short-lived ephemeral probe connection that closes on drop.
    /// Returns [`IrohError::StreamCapacity`] if the server's per-peer connection cap rejects the
    /// ephemeral probe while the pooled connection remains open.
    pub fn open_probe_stream(
        &self,
        target: &IrohTarget,
        timeout: Duration,
        cancel: Option<&AtomicBool>,
    ) -> Result<IrohProbeStream, IrohError> {
        if self.inner.closed.load(Ordering::Acquire) {
            return Err(IrohError::Closed);
        }
        if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
            return Err(IrohError::Cancelled);
        }

        let deadline = Instant::now()
            .checked_add(timeout)
            .unwrap_or_else(|| Instant::now() + Duration::from_secs(60));
        let peer_id = target.endpoint_id();
        let addr = target.to_endpoint_addr();
        let slot = self.inner.peer_slot(peer_id);
        let endpoint = self.inner.endpoint.clone();
        let rt_handle = self.inner.handle.clone();
        let mut shutdown_rx = self.inner.shutdown_rx.clone();

        self.inner.handle.block_on(async move {
            let res = tokio::time::timeout(timeout, async move {
                tokio::select! {
                    biased;
                    _ = shutdown_rx.wait_for(|&closed| closed) => Err(IrohError::Closed),
                    () = wait_cancel(cancel) => Err(IrohError::Cancelled),
                    probe = async {
                        let existing = slot
                            .try_lock()
                            .ok()
                            .and_then(|g| g.as_ref().cloned())
                            .filter(|c| c.close_reason().is_none());

                        let mut pooled_saturated = false;
                        if let Some(ref conn) = existing {
                            let rem = deadline
                                .checked_duration_since(Instant::now())
                                .unwrap_or(Duration::ZERO);
                            let credit_wait = rem.min(PROBE_POOLED_CREDIT_WAIT);
                            if !credit_wait.is_zero() {
                                match tokio::time::timeout(credit_wait, conn.open_bi()).await {
                                    Ok(Ok((send, recv))) => {
                                        let stream = bridge_bidi_stream(&rt_handle, send, recv)
                                            .map_err(IrohError::Io)?;
                                        return Ok(IrohProbeStream {
                                            stream,
                                            ephemeral_conn: None,
                                        });
                                    }
                                    Ok(Err(_)) => {}
                                    Err(_) if conn.close_reason().is_none() => {
                                        pooled_saturated = true;
                                    }
                                    Err(_) => {}
                                }
                            } else if conn.close_reason().is_none() {
                                pooled_saturated = true;
                            }
                        }

                        // Pooled connection is missing, closed, locked, or out of QUIC bidi stream
                        // credit: open a short-lived ephemeral QUIC connection for the probe so we
                        // never stall behind or tear down healthy data streams.
                        let probe_conn = match endpoint.connect(addr, ALPN).await {
                            Ok(c) => c,
                            Err(e) => {
                                let msg = e.to_string();
                                if pooled_saturated
                                    && existing
                                        .as_ref()
                                        .is_some_and(|c| c.close_reason().is_none())
                                    && (msg.contains("too many connections")
                                        || msg.contains("0x429")
                                        || msg.contains("1065"))
                                {
                                    return Err(IrohError::StreamCapacity);
                                }
                                return Err(IrohError::Connect(msg));
                            }
                        };
                        match probe_conn.open_bi().await {
                            Ok((send, recv)) => {
                                let stream = bridge_bidi_stream(&rt_handle, send, recv)
                                    .map_err(IrohError::Io)?;
                                Ok(IrohProbeStream {
                                    stream,
                                    ephemeral_conn: Some(probe_conn),
                                })
                            }
                            Err(e) => {
                                probe_conn
                                    .close(VarInt::from_u32(crate::CLOSE_SHUTDOWN), b"probe-err");
                                Err(IrohError::Stream(e.to_string()))
                            }
                        }
                    } => probe,
                }
            })
            .await;

            match res {
                Ok(inner) => inner,
                Err(_) => Err(IrohError::Timeout),
            }
        })
    }

    /// Returns a [`StreamOpener`] bound to `target` sharing this client's endpoint and pool.
    pub fn opener(&self, target: IrohTarget) -> Arc<dyn StreamOpener> {
        Arc::new(IrohStreamOpener::new(self.clone(), target))
    }

    /// Non-blocking trigger telling the endpoint that the host network path changed.
    pub fn network_change(&self) {
        if self
            .inner
            .closed
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return;
        }
        let ep = self.inner.endpoint.clone();
        self.inner.handle.spawn(async move {
            ep.network_change().await;
        });
    }

    /// Removes and closes any pooled connection to `id`.
    pub fn disconnect_peer(&self, id: &PeerId) {
        let slot = self.inner.conns.lock().remove(id);
        if let Some(slot) = slot
            && !self
                .inner
                .closed
                .load(std::sync::atomic::Ordering::Acquire)
        {
            self.inner.handle.spawn(async move {
                if let Some(conn) = slot.lock().await.take() {
                    conn.close(VarInt::from_u32(crate::CLOSE_SHUTDOWN), b"disconnect");
                }
            });
        }
    }

    /// Explicitly shuts down the endpoint and dedicated Tokio runtime. Idempotent.
    pub fn shutdown(&self) {
        self.inner.shutdown_inner();
    }
}

/// [`StreamOpener`] implementation backed by an [`IrohClient`] and validated [`IrohTarget`].
#[derive(Clone, Debug)]
pub struct IrohStreamOpener {
    client: IrohClient,
    target: IrohTarget,
}

impl IrohStreamOpener {
    pub fn new(client: IrohClient, target: IrohTarget) -> Self {
        Self { client, target }
    }

    pub fn target(&self) -> &IrohTarget {
        &self.target
    }
}

impl StreamOpener for IrohStreamOpener {
    fn open_raw(&self, timeout: Duration) -> Result<UnixStream, ClientError> {
        let stream = self
            .client
            .open_stream(&self.target, timeout)
            .map_err(|e| ClientError::Connect(e.to_string()))?;
        let _ = stream.set_read_timeout(Some(timeout));
        let _ = stream.set_write_timeout(Some(timeout));
        Ok(stream)
    }
}
