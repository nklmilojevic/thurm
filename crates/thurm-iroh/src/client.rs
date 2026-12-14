//! Reusable Iroh QUIC client endpoint with per-peer connection pooling and [`StreamOpener`].

use std::collections::HashMap;
use std::ops::{Deref, DerefMut};
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use iroh::endpoint::{ConnectError, ConnectingError, Connection, ConnectionError, VarInt, presets};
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

fn is_too_many_conns_connection_err(err: &ConnectionError) -> bool {
    matches!(
        err,
        ConnectionError::ApplicationClosed(close)
            if close.error_code == VarInt::from_u32(crate::CLOSE_TOO_MANY_CONNS)
    )
}

fn is_too_many_conns_connect_err(err: &ConnectError) -> bool {
    match err {
        ConnectError::Connection { source, .. } => is_too_many_conns_connection_err(source),
        ConnectError::Connecting { source, .. } => matches!(
            source,
            ConnectingError::ConnectionError { source, .. }
                if is_too_many_conns_connection_err(source)
        ),
        _ => false,
    }
}

/// Bidirectional stream returned by [`IrohClient::open_stream_detailed_with_cancel`], reporting
/// whether it reused an existing pooled QUIC connection and which connection `stable_id()` it used.
#[derive(Debug)]
pub struct OpenedStream {
    pub stream: UnixStream,
    pub reused_connection: bool,
    pub connection_id: usize,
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
    saturated_pooled_conn: Option<Connection>,
}

impl IrohProbeStream {
    /// Returns `true` when this probe used an ephemeral fallback connection (because the pooled
    /// connection's QUIC bidi stream credit was saturated), the peer rejected that fallback with
    /// [`crate::CLOSE_TOO_MANY_CONNS`], and the original pooled connection is still open.
    pub fn is_fallback_capacity_exhausted(&self) -> bool {
        let Some(ephemeral) = self.ephemeral_conn.as_ref() else {
            return false;
        };
        let Some(pooled) = self.saturated_pooled_conn.as_ref() else {
            return false;
        };
        pooled.close_reason().is_none()
            && ephemeral
                .close_reason()
                .as_ref()
                .is_some_and(is_too_many_conns_connection_err)
    }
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

/// Route-aware connection pool key so an old [`IrohStreamOpener`] carrying a previous relay hint
/// cannot repopulate the pool slot used by a refreshed route to the same peer.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct PoolKey {
    peer_id: PeerId,
    relay_urls: Vec<String>,
    direct_addrs: Vec<std::net::SocketAddr>,
}

impl PoolKey {
    fn from_target(target: &IrohTarget) -> Self {
        let mut relay_urls = target.relay_urls().to_vec();
        relay_urls.sort();
        relay_urls.dedup();
        let mut direct_addrs = target.direct_addrs().to_vec();
        direct_addrs.sort();
        direct_addrs.dedup();
        Self {
            peer_id: target.endpoint_id(),
            relay_urls,
            direct_addrs,
        }
    }
}

type PeerSlot = Arc<tokio::sync::Mutex<Option<Connection>>>;

struct IrohClientInner {
    endpoint: Endpoint,
    endpoint_id: PeerId,
    handle: tokio::runtime::Handle,
    conns: Mutex<HashMap<PoolKey, PeerSlot>>,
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

    fn peer_slot(&self, key: PoolKey) -> PeerSlot {
        let mut map = self.conns.lock();
        if let Some(slot) = map.get(&key) {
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
                && let Some(evict_key) = map.keys().next().cloned()
            {
                map.remove(&evict_key);
            }
        }
        let slot = Arc::new(tokio::sync::Mutex::new(None));
        map.insert(key, Arc::clone(&slot));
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

    /// Returns `true` if this client has been shut down or its underlying `iroh::Endpoint` closed
    /// (for example after fatal socket I/O errors terminated the QUIC endpoint driver).
    pub fn is_closed(&self) -> bool {
        self.inner.closed.load(Ordering::Acquire) || self.inner.endpoint.is_closed()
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
        if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
            return Err(IrohError::Cancelled);
        }
        self.open_stream_with_cancel(target, timeout, wait_cancel(cancel))
    }

    /// Like [`Self::open_stream`], aborting promptly with [`IrohError::Cancelled`] if `cancel`
    /// resolves before the stream is opened.
    pub fn open_stream_with_cancel<F>(
        &self,
        target: &IrohTarget,
        timeout: Duration,
        cancel: F,
    ) -> Result<UnixStream, IrohError>
    where
        F: std::future::Future<Output = ()> + Send,
    {
        self.open_stream_detailed_with_cancel(target, timeout, cancel)
            .map(|opened| opened.stream)
    }

    /// Like [`Self::open_stream_with_cancel`], also reporting whether an existing pooled QUIC
    /// connection was reused and its `stable_id()` so callers can detect and evict a stale pooled
    /// connection if the application-level handshake stalls.
    pub fn open_stream_detailed_with_cancel<F>(
        &self,
        target: &IrohTarget,
        timeout: Duration,
        cancel: F,
    ) -> Result<OpenedStream, IrohError>
    where
        F: std::future::Future<Output = ()> + Send,
    {
        if self.is_closed() {
            return Err(IrohError::Closed);
        }

        let key = PoolKey::from_target(target);
        let addr = target.to_endpoint_addr();
        let slot = self.inner.peer_slot(key);
        let endpoint = self.inner.endpoint.clone();
        let rt_handle = self.inner.handle.clone();
        let mut shutdown_rx = self.inner.shutdown_rx.clone();

        self.inner.handle.block_on(async move {
            let res = tokio::time::timeout(timeout, async move {
                tokio::select! {
                    biased;
                    _ = shutdown_rx.wait_for(|&closed| closed) => Err(IrohError::Closed),
                    () = cancel => Err(IrohError::Cancelled),
                    dial = async {
                        loop {
                            let mut guard = slot.lock().await;
                            match guard.as_ref() {
                                Some(c) if c.close_reason().is_none() => {
                                    // Clone any healthy pooled connection without holding `slot`
                                    // across `open_bi().await`, so stream-credit waits never
                                    // serialize unrelated callers.
                                    let existing = c.clone();
                                    let connection_id = existing.stable_id();
                                    drop(guard);
                                    if let Ok((send, recv)) = existing.open_bi().await {
                                        let stream = bridge_bidi_stream(&rt_handle, send, recv)
                                            .map_err(IrohError::Io)?;
                                        return Ok(OpenedStream {
                                            stream,
                                            reused_connection: true,
                                            connection_id,
                                        });
                                    }
                                    let mut g = slot.lock().await;
                                    if g.as_ref()
                                        .is_some_and(|cur| cur.stable_id() == connection_id)
                                    {
                                        *g = None;
                                    }
                                    // Loop back to re-check the slot: another caller may have
                                    // already installed a healthy replacement connection.
                                    continue;
                                }
                                Some(_) => {
                                    *guard = None;
                                }
                                None => {}
                            }

                            // Slot contains no healthy connection; dial while holding `slot` so
                            // concurrent callers wait and share the single replacement connection.
                            let conn = endpoint.connect(addr.clone(), ALPN).await.map_err(|e| {
                                if endpoint.is_closed() {
                                    IrohError::Closed
                                } else {
                                    IrohError::Connect(e.to_string())
                                }
                            })?;
                            let (send, recv) = conn.open_bi().await.map_err(|e| {
                                if endpoint.is_closed() {
                                    IrohError::Closed
                                } else {
                                    IrohError::Stream(e.to_string())
                                }
                            })?;
                            let connection_id = conn.stable_id();
                            *guard = Some(conn);
                            let stream =
                                bridge_bidi_stream(&rt_handle, send, recv).map_err(IrohError::Io)?;
                            return Ok(OpenedStream {
                                stream,
                                reused_connection: false,
                                connection_id,
                            });
                        }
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
        if self.is_closed() {
            return Err(IrohError::Closed);
        }
        if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
            return Err(IrohError::Cancelled);
        }

        let deadline = Instant::now()
            .checked_add(timeout)
            .unwrap_or_else(|| Instant::now() + Duration::from_secs(60));
        let key = PoolKey::from_target(target);
        let addr = target.to_endpoint_addr();
        let slot = self.inner.peer_slot(key);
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
                                            saturated_pooled_conn: None,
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
                                if pooled_saturated
                                    && existing
                                        .as_ref()
                                        .is_some_and(|c| c.close_reason().is_none())
                                    && is_too_many_conns_connect_err(&e)
                                {
                                    return Err(IrohError::StreamCapacity);
                                }
                                return Err(IrohError::Connect(e.to_string()));
                            }
                        };
                        match probe_conn.open_bi().await {
                            Ok((send, recv)) => {
                                let stream = bridge_bidi_stream(&rt_handle, send, recv)
                                    .map_err(IrohError::Io)?;
                                Ok(IrohProbeStream {
                                    stream,
                                    ephemeral_conn: Some(probe_conn),
                                    saturated_pooled_conn: if pooled_saturated {
                                        existing
                                    } else {
                                        None
                                    },
                                })
                            }
                            Err(e) => {
                                let capacity_exhausted = pooled_saturated
                                    && existing
                                        .as_ref()
                                        .is_some_and(|c| c.close_reason().is_none())
                                    && (is_too_many_conns_connection_err(&e)
                                        || probe_conn
                                            .close_reason()
                                            .as_ref()
                                            .is_some_and(is_too_many_conns_connection_err));
                                probe_conn
                                    .close(VarInt::from_u32(crate::CLOSE_SHUTDOWN), b"probe-err");
                                if capacity_exhausted {
                                    Err(IrohError::StreamCapacity)
                                } else {
                                    Err(IrohError::Stream(e.to_string()))
                                }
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

    /// Removes and closes only the pooled connection matching `connection_id` (`stable_id()`) for
    /// `id`, leaving any newer replacement connection intact.
    ///
    /// Evicts synchronously when the slot lock is uncontended so an immediate retry on the same
    /// thread is guaranteed to dial a fresh QUIC connection.
    pub fn disconnect_connection(&self, id: &PeerId, connection_id: usize) -> bool {
        let slots: Vec<PeerSlot> = {
            let map = self.inner.conns.lock();
            map.iter()
                .filter(|(k, _)| &k.peer_id == id)
                .map(|(_, slot)| Arc::clone(slot))
                .collect()
        };
        let mut evicted = false;
        let mut contended = Vec::new();
        for slot in slots {
            let locked = {
                match slot.try_lock() {
                    Ok(mut guard) => {
                        let taken = if guard
                            .as_ref()
                            .is_some_and(|c| c.stable_id() == connection_id)
                        {
                            guard.take()
                        } else {
                            None
                        };
                        drop(guard);
                        if let Some(conn) = taken {
                            conn.close(VarInt::from_u32(crate::CLOSE_SHUTDOWN), b"evict-stale");
                            evicted = true;
                        }
                        true
                    }
                    Err(_) => false,
                }
            };
            if !locked {
                contended.push(slot);
            }
        }
        if !contended.is_empty() && !self.inner.closed.load(Ordering::Acquire) {
            self.inner.handle.spawn(async move {
                for slot in contended {
                    let mut guard = slot.lock().await;
                    if guard
                        .as_ref()
                        .is_some_and(|c| c.stable_id() == connection_id)
                        && let Some(conn) = guard.take()
                    {
                        drop(guard);
                        conn.close(VarInt::from_u32(crate::CLOSE_SHUTDOWN), b"evict-stale");
                    }
                }
            });
        }
        evicted
    }

    /// Removes and closes all pooled connections to `id` across every route key.
    pub fn disconnect_peer(&self, id: &PeerId) {
        let slots: Vec<PeerSlot> = {
            let mut map = self.inner.conns.lock();
            let keys: Vec<PoolKey> = map
                .keys()
                .filter(|k| &k.peer_id == id)
                .cloned()
                .collect();
            keys.into_iter().filter_map(|k| map.remove(&k)).collect()
        };
        if !slots.is_empty()
            && !self
                .inner
                .closed
                .load(std::sync::atomic::Ordering::Acquire)
        {
            self.inner.handle.spawn(async move {
                for slot in slots {
                    if let Some(conn) = slot.lock().await.take() {
                        conn.close(VarInt::from_u32(crate::CLOSE_SHUTDOWN), b"disconnect");
                    }
                }
            });
        }
    }

    /// Detaches all pooled connection slots for `id` from the pool without closing active QUIC
    /// streams, so existing streams stay alive while the next dial connects fresh (for example,
    /// after editing a host's relay hint while another alias shares the same endpoint).
    pub fn detach_peer(&self, id: &PeerId) {
        self.inner.conns.lock().retain(|k, _| &k.peer_id != id);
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
