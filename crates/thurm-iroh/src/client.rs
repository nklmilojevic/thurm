//! Reusable Iroh QUIC client endpoint with per-peer connection pooling and [`StreamOpener`].

use std::collections::HashMap;
use std::ops::{Deref, DerefMut};
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use iroh::endpoint::{
    ConnectError, ConnectWithOptsError, ConnectingError, Connection, ConnectionError,
    QuicConnectError, VarInt, presets,
};
use iroh::{Endpoint, EndpointAddr, RelayMode, SecretKey};
use parking_lot::Mutex;
use thurm_client::ClientError;
use thurm_client::stream::StreamOpener;
use tokio::sync::watch;

use crate::ALPN;
use crate::bridge::{BridgeCancel, bridge_bidi_stream, bridge_bidi_stream_cancellable};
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

fn is_endpoint_closed_connect_err(err: &ConnectError) -> bool {
    matches!(
        err,
        ConnectError::Connect {
            source: ConnectWithOptsError::EndpointClosed { .. }
                | ConnectWithOptsError::Noq {
                    source: QuicConnectError::EndpointStopping,
                    ..
                },
            ..
        }
    )
}

/// Opaque, monotonic pool-entry token identifying a specific pooled QUIC connection inside an
/// [`IrohClient`].
///
/// Unlike raw `noq::Connection::stable_id()` (which derives from the connection's allocation
/// address and can be reused after free), a [`PooledConnectionToken`] is assigned from a
/// monotonic counter per pooled entry and can never match a later replacement connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PooledConnectionToken(u64);

/// Opaque per-stream abort handle returned inside [`OpenedStream`].
///
/// Calling [`Self::abort`] immediately stops the local↔QUIC bridge tasks and resets/stops only
/// this QUIC bidirectional stream without closing sibling streams on the same QUIC connection.
/// Dropping this handle without calling [`Self::abort`] leaves a committed stream running.
pub struct StreamAbortHandle {
    cancel: Option<BridgeCancel>,
}

impl StreamAbortHandle {
    fn new(cancel: BridgeCancel) -> Self {
        Self {
            cancel: Some(cancel),
        }
    }

    /// Immediately aborts the bridged QUIC stream (resets send and stops recv) without affecting
    /// sibling streams on the shared connection.
    pub fn abort(mut self) {
        if let Some(cancel) = self.cancel.take() {
            cancel.cancel();
        }
    }
}

impl std::fmt::Debug for StreamAbortHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StreamAbortHandle")
            .field("armed", &self.cancel.is_some())
            .finish()
    }
}

/// Bidirectional stream returned by [`IrohClient::open_stream_detailed_with_cancel`] and
/// [`IrohClient::open_stream_detailed_excluding_with_cancel`], reporting whether it reused an
/// existing pooled QUIC connection, the opaque [`PooledConnectionToken`] of that pool entry, and
/// a per-stream [`StreamAbortHandle`] to cancel the QUIC bridge on abandoned handshakes.
#[derive(Debug)]
pub struct OpenedStream {
    pub stream: UnixStream,
    pub reused_connection: bool,
    pub connection_token: PooledConnectionToken,
    pub abort_handle: StreamAbortHandle,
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

#[derive(Clone)]
struct PooledConn {
    token: PooledConnectionToken,
    conn: Connection,
}

type PeerSlot = Arc<tokio::sync::Mutex<Option<PooledConn>>>;

struct IrohClientInner {
    endpoint: Endpoint,
    endpoint_id: PeerId,
    handle: tokio::runtime::Handle,
    conns: Mutex<HashMap<PoolKey, PeerSlot>>,
    next_conn_token: AtomicU64,
    closed: AtomicBool,
    /// Set when `noq`'s endpoint driver exits (`driver_lost`, detected via `Endpoint::accept()` or
    /// `QuicConnectError::EndpointStopping`). Kept separate from `closed` so `shutdown_inner()`
    /// still runs once to tear down resources.
    driver_dead: Arc<AtomicBool>,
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
                && let Some(entry) = guard.take()
            {
                entry
                    .conn
                    .close(VarInt::from_u32(crate::CLOSE_SHUTDOWN), b"shutdown");
            }
        }
        if let Some(rt) = self.rt.lock().take() {
            // Close the endpoint immediately (aborting any remaining in-flight dials/connections)
            // and shut down the runtime safely even if dropped inside a Tokio worker.
            crate::shutdown_runtime_safely(rt, self.endpoint.clone(), SHUTDOWN_CLOSE_TIMEOUT);
        }
    }

    fn is_closed(&self) -> bool {
        if self.closed.load(Ordering::Acquire)
            || self.driver_dead.load(Ordering::Acquire)
            || self.endpoint.is_closed()
        {
            return true;
        }
        // Probe `noq`'s `Endpoint::accept()` synchronously with a noop waker: when `noq`'s
        // `EndpointDriver` terminates (`driver_lost = true`) while `iroh::Endpoint::is_closed()`
        // remains `false`, `Accept::poll` returns `Poll::Ready(None)` immediately, allowing
        // same-seed reinitialization to detect and replace the dead endpoint even before a dial.
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        let mut accept = std::pin::pin!(self.endpoint.accept());
        match std::future::Future::poll(accept.as_mut(), &mut cx) {
            std::task::Poll::Ready(None) => {
                self.driver_dead.store(true, Ordering::Release);
                true
            }
            std::task::Poll::Ready(Some(incoming)) => {
                incoming.refuse();
                false
            }
            std::task::Poll::Pending => false,
        }
    }

    fn next_connection_token(&self) -> PooledConnectionToken {
        PooledConnectionToken(self.next_conn_token.fetch_add(1, Ordering::Relaxed))
    }

    fn handle_connect_error(&self, err: ConnectError) -> IrohError {
        if is_endpoint_closed_connect_err(&err) || self.endpoint.is_closed() {
            self.driver_dead.store(true, Ordering::Release);
            IrohError::Closed
        } else {
            IrohError::Connect(err.to_string())
        }
    }

    fn handle_stream_error(&self, err: ConnectionError) -> IrohError {
        if self.is_closed() {
            IrohError::Closed
        } else {
            IrohError::Stream(err.to_string())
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
                    .and_then(|g| g.as_ref().map(|e| e.conn.close_reason().is_none()))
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
        let driver_dead = Arc::new(AtomicBool::new(false));

        // Watch `endpoint.accept()` in the background on this client-only endpoint: when `noq`'s
        // `EndpointDriver` drops (`driver_lost = true`), `noq` wakes `accept()` waiters with
        // `None` even though `iroh::Endpoint::is_closed()` stays `false`. Holding only `endpoint`
        // and `driver_dead` (never `Arc<IrohClientInner>`) avoids any drop cycle.
        let watch_ep = endpoint.clone();
        let watch_driver_dead = Arc::clone(&driver_dead);
        handle.spawn(async move {
            loop {
                match watch_ep.accept().await {
                    Some(incoming) => incoming.refuse(),
                    None => {
                        watch_driver_dead.store(true, Ordering::Release);
                        break;
                    }
                }
            }
        });

        Ok(Self {
            inner: Arc::new(IrohClientInner {
                endpoint,
                endpoint_id,
                handle,
                conns: Mutex::new(HashMap::new()),
                next_conn_token: AtomicU64::new(1),
                closed: AtomicBool::new(false),
                driver_dead,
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

    /// Returns `true` if this client has been shut down, its underlying `iroh::Endpoint` closed,
    /// or its QUIC endpoint driver terminated (e.g. `QuicConnectError::EndpointStopping` after
    /// fatal socket I/O errors).
    pub fn is_closed(&self) -> bool {
        self.inner.is_closed()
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
    /// connection was reused and its opaque [`PooledConnectionToken`] so callers can detach or
    /// exclude a stale pooled connection if the application-level handshake stalls.
    pub fn open_stream_detailed_with_cancel<F>(
        &self,
        target: &IrohTarget,
        timeout: Duration,
        cancel: F,
    ) -> Result<OpenedStream, IrohError>
    where
        F: std::future::Future<Output = ()> + Send,
    {
        self.open_stream_detailed_excluding_with_cancel(target, timeout, None, cancel)
    }

    /// Like [`Self::open_stream_detailed_with_cancel`], guaranteeing under the per-route pool
    /// slot lock that `exclude` (if `Some`) will not be selected for reuse.
    ///
    /// If the slot still holds `exclude`, it is detached from the pool without closing active
    /// sibling streams and a fresh QUIC connection is dialed immediately. Any newer replacement
    /// connection installed by another caller is preserved and reused.
    pub fn open_stream_detailed_excluding_with_cancel<F>(
        &self,
        target: &IrohTarget,
        timeout: Duration,
        exclude: Option<PooledConnectionToken>,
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
        let inner = Arc::clone(&self.inner);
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
                            if inner.is_closed() {
                                return Err(IrohError::Closed);
                            }
                            let mut guard = slot.lock().await;
                            match guard.as_ref() {
                                Some(entry) if Some(entry.token) == exclude => {
                                    // Detach the excluded connection under the route lock without
                                    // closing active sibling streams so retries never re-select
                                    // the failed transport even if the slot was contended earlier.
                                    *guard = None;
                                }
                                Some(entry) if entry.conn.close_reason().is_none() => {
                                    // Clone any healthy pooled connection without holding `slot`
                                    // across `open_bi().await`, so stream-credit waits never
                                    // serialize unrelated callers.
                                    let existing = entry.conn.clone();
                                    let connection_token = entry.token;
                                    drop(guard);
                                    if let Ok((send, recv)) = existing.open_bi().await {
                                        let (stream, cancel) = bridge_bidi_stream_cancellable(
                                            &rt_handle, send, recv,
                                        )
                                        .map_err(IrohError::Io)?;
                                        return Ok(OpenedStream {
                                            stream,
                                            reused_connection: true,
                                            connection_token,
                                            abort_handle: StreamAbortHandle::new(cancel),
                                        });
                                    }
                                    let mut g = slot.lock().await;
                                    if g.as_ref()
                                        .is_some_and(|cur| cur.token == connection_token)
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
                            let conn = endpoint
                                .connect(addr.clone(), ALPN)
                                .await
                                .map_err(|e| inner.handle_connect_error(e))?;
                            let (send, recv) = conn
                                .open_bi()
                                .await
                                .map_err(|e| inner.handle_stream_error(e))?;
                            let connection_token = inner.next_connection_token();
                            *guard = Some(PooledConn {
                                token: connection_token,
                                conn,
                            });
                            let (stream, cancel) =
                                bridge_bidi_stream_cancellable(&rt_handle, send, recv)
                                    .map_err(IrohError::Io)?;
                            return Ok(OpenedStream {
                                stream,
                                reused_connection: false,
                                connection_token,
                                abort_handle: StreamAbortHandle::new(cancel),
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
        let inner = Arc::clone(&self.inner);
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
                            .and_then(|g| g.as_ref().map(|e| e.conn.clone()))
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
                                if is_endpoint_closed_connect_err(&e) || endpoint.is_closed() {
                                    inner.driver_dead.store(true, Ordering::Release);
                                    return Err(IrohError::Closed);
                                }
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
                                    Err(inner.handle_stream_error(e))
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
        if self.is_closed() {
            return;
        }
        let ep = self.inner.endpoint.clone();
        self.inner.handle.spawn(async move {
            ep.network_change().await;
        });
    }

    fn remove_matching_connection(
        &self,
        id: &PeerId,
        token: PooledConnectionToken,
        close_conn: bool,
    ) -> bool {
        let slots: Vec<PeerSlot> = {
            let map = self.inner.conns.lock();
            map.iter()
                .filter(|(k, _)| &k.peer_id == id)
                .map(|(_, slot)| Arc::clone(slot))
                .collect()
        };
        let mut removed = false;
        let mut contended = Vec::new();
        for slot in slots {
            let locked = {
                match slot.try_lock() {
                    Ok(mut guard) => {
                        let taken = if guard.as_ref().is_some_and(|e| e.token == token) {
                            guard.take()
                        } else {
                            None
                        };
                        drop(guard);
                        if let Some(entry) = taken {
                            if close_conn {
                                entry
                                    .conn
                                    .close(VarInt::from_u32(crate::CLOSE_SHUTDOWN), b"evict-stale");
                            }
                            removed = true;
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
                    if guard.as_ref().is_some_and(|e| e.token == token)
                        && let Some(entry) = guard.take()
                    {
                        drop(guard);
                        if close_conn {
                            entry
                                .conn
                                .close(VarInt::from_u32(crate::CLOSE_SHUTDOWN), b"evict-stale");
                        }
                    }
                }
            });
        }
        removed
    }

    /// Detaches only the pooled connection matching `token` for `id` without closing active QUIC
    /// streams, preserving healthy sibling streams while forcing subsequent dials to establish a
    /// fresh connection. Leaves any newer replacement connection intact.
    pub fn detach_connection(&self, id: &PeerId, token: PooledConnectionToken) -> bool {
        self.remove_matching_connection(id, token, false)
    }

    /// Removes and closes only the pooled connection matching `token` for `id`, leaving any newer
    /// replacement connection intact.
    pub fn disconnect_connection(&self, id: &PeerId, token: PooledConnectionToken) -> bool {
        self.remove_matching_connection(id, token, true)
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
        if !slots.is_empty() && !self.inner.closed.load(Ordering::Acquire) {
            self.inner.handle.spawn(async move {
                for slot in slots {
                    if let Some(entry) = slot.lock().await.take() {
                        entry
                            .conn
                            .close(VarInt::from_u32(crate::CLOSE_SHUTDOWN), b"disconnect");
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

    /// The endpoint and runtime for a connection outside the pool ([`crate::pair`]).
    pub(crate) fn endpoint(&self) -> (Endpoint, tokio::runtime::Handle) {
        (self.inner.endpoint.clone(), self.inner.handle.clone())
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::generate_secret_key;

    fn loopback_client_for_unit_test() -> IrohClient {
        IrohClient::start_with_config(IrohClientConfig {
            secret_key: generate_secret_key(),
            relay_url: None,
            discovery: false,
            disable_relay: true,
        })
        .expect("start loopback client")
    }

    #[test]
    fn endpoint_stopping_marks_driver_dead_without_skipping_shutdown() {
        let client = loopback_client_for_unit_test();
        assert!(!client.is_closed());
        assert!(!client.inner.closed.load(Ordering::Acquire));
        assert!(!client.inner.driver_dead.load(Ordering::Acquire));

        // Ordinary connect error must not mark the client closed.
        let ordinary: ConnectError = ConnectWithOptsError::from(
            QuicConnectError::InvalidRemoteAddress("0.0.0.0:0".parse().unwrap()),
        )
        .into();
        assert!(matches!(
            client.inner.handle_connect_error(ordinary),
            IrohError::Connect(_)
        ));
        assert!(!client.is_closed());
        assert!(!client.inner.driver_dead.load(Ordering::Acquire));

        // noq EndpointStopping indicates the QUIC endpoint driver died while Endpoint::is_closed()
        // is still false. Record driver_dead without tripping shutdown_inner's once-guard.
        let stopping: ConnectError =
            ConnectWithOptsError::from(QuicConnectError::EndpointStopping).into();
        assert!(matches!(
            client.inner.handle_connect_error(stopping),
            IrohError::Closed
        ));
        assert!(!client.inner.endpoint.is_closed());
        assert!(!client.inner.closed.load(Ordering::Acquire));
        assert!(client.inner.driver_dead.load(Ordering::Acquire));
        assert!(client.is_closed());

        // Subsequent dials immediately observe IrohError::Closed without attempting I/O.
        let peer_id = PeerId::from_inner(generate_secret_key().public());
        let target = IrohTarget::new(peer_id, None).expect("valid target");
        assert!(matches!(
            client.open_stream(&target, Duration::from_secs(1)),
            Err(IrohError::Closed)
        ));

        // Explicit shutdown still executes and tears down the Tokio runtime.
        assert!(client.inner.rt.lock().is_some());
        client.shutdown();
        assert!(client.inner.closed.load(Ordering::Acquire));
        assert!(client.inner.rt.lock().is_none());
    }

    #[test]
    fn accept_watcher_detects_endpoint_close_without_client_shutdown() {
        let client = loopback_client_for_unit_test();
        assert!(!client.is_closed());
        assert!(!client.inner.closed.load(Ordering::Acquire));
        assert!(!client.inner.driver_dead.load(Ordering::Acquire));

        // Close the underlying endpoint directly without calling IrohClient::shutdown():
        // both the synchronous accept() probe in is_closed() and the background accept() watcher
        // must observe closure and mark driver_dead while leaving shutdown()'s once-guard false.
        let ep = client.inner.endpoint.clone();
        client.inner.handle.block_on(async move {
            ep.close().await;
        });
        assert!(client.is_closed());
        assert!(!client.inner.closed.load(Ordering::Acquire));
        let deadline = Instant::now() + Duration::from_secs(1);
        while !client.inner.driver_dead.load(Ordering::Acquire) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(client.inner.driver_dead.load(Ordering::Acquire));

        client.shutdown();
        assert!(client.inner.closed.load(Ordering::Acquire));
    }
}
