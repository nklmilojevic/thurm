//! Peer-to-peer QUIC transport for Thurm built on `iroh` 1.7.
//!
//! Provides:
//! - [`IrohServerHandle`] and [`IrohAcceptStream`] for accepting allowlisted peers (enforced in
//!   `EndpointHooks::after_handshake` before streams reach the application) with live revocation.
//! - [`IrohStream`]: a branded blocking stream backed by an internal `unix_socket_pair` bridge,
//!   intentionally never exposing its raw `UnixStream` so daemon trust boundaries cannot confuse
//!   remote streams with local peer sockets.
//! - [`IrohClient`] and [`IrohStreamOpener`]: a reusable process-wide `iroh::Endpoint` with
//!   per-peer `Connection` pooling implementing [`thurm_client::stream::StreamOpener`].
//! - [`pair`]: the short-lived endpoint behind a pairing code, separate from the daemon's listener.

mod bridge;
mod client;
mod error;
mod gate;
pub mod pair;
mod server;
mod stream;
mod types;

pub use client::{
    IrohClient, IrohClientConfig, IrohProbeStream, IrohStreamOpener, OpenedStream,
    PooledConnectionToken, StreamAbortHandle,
};
pub use error::IrohError;
pub use iroh::{EndpointAddr, SecretKey, TransportAddr};
pub use server::{IrohAcceptStream, IrohServerConfig, IrohServerHandle};
pub use stream::IrohStream;
pub use types::{
    IrohTarget, PeerId, PeerMeta, PeerSource, encode_secret_key_hex, generate_secret_key,
    parse_secret_key_base64, parse_secret_key_hex, secret_key_from_bytes,
};

/// ALPN protocol identifier negotiated over Iroh QUIC connections.
pub const ALPN: &[u8] = b"thurm/1";

/// Application close code sent when an unallowlisted peer fails `after_handshake` authorization.
pub const CLOSE_UNAUTHORIZED: u32 = 0x403;

/// Application close code sent when an active peer is revoked or removed from the allowlist.
pub const CLOSE_REVOKED: u32 = 0x410;

/// Application close code sent when a peer exceeds the per-peer active connection limit.
pub const CLOSE_TOO_MANY_CONNS: u32 = 0x429;

/// Stream reset/stop error code sent when the server's accept backlog is full.
pub(crate) const CLOSE_BACKLOG_FULL: u32 = 0x503;

/// Stream reset/stop error code sent when the local socketpair bridge encounters an I/O error.
pub(crate) const STREAM_ERR_LOCAL_IO: u32 = 0x1;

/// Application close code sent when shutting down cleanly.
pub(crate) const CLOSE_SHUTDOWN: u32 = 0x0;

/// Gracefully closes `endpoint` and shuts down its dedicated Tokio `rt` without panicking if
/// called (or dropped) from inside another Tokio runtime context.
pub(crate) fn shutdown_runtime_safely(
    rt: tokio::runtime::Runtime,
    endpoint: iroh::Endpoint,
    close_timeout: std::time::Duration,
) {
    if tokio::runtime::Handle::try_current().is_ok() {
        // Calling `rt.block_on` or dropping a `Runtime` inside an active Tokio worker panics.
        // Hand cleanup to a short-lived OS thread; if thread creation fails, fall back to
        // `shutdown_background()` (which never blocks or panics inside a runtime).
        let state = std::sync::Arc::new(parking_lot::Mutex::new(Some((rt, endpoint))));
        let thread_state = std::sync::Arc::clone(&state);
        let spawned = std::thread::Builder::new()
            .name("thurm-iroh-drop".into())
            .spawn(move || {
                if let Some((rt, ep)) = thread_state.lock().take() {
                    rt.block_on(async move {
                        let _ = tokio::time::timeout(close_timeout, ep.close()).await;
                    });
                    rt.shutdown_timeout(std::time::Duration::from_millis(250));
                }
            });
        if spawned.is_err()
            && let Some((rt, ep)) = state.lock().take()
        {
            rt.spawn(async move {
                let _ = tokio::time::timeout(close_timeout, ep.close()).await;
            });
            rt.shutdown_background();
        }
    } else {
        rt.block_on(async move {
            let _ = tokio::time::timeout(close_timeout, endpoint.close()).await;
        });
        rt.shutdown_timeout(std::time::Duration::from_millis(250));
    }
}
