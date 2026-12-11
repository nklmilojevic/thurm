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

mod bridge;
mod client;
mod error;
mod gate;
mod server;
mod stream;
mod types;

pub use client::{IrohClient, IrohClientConfig, IrohStreamOpener};
pub use error::IrohError;
pub use iroh::{EndpointAddr, SecretKey};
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

/// Application close code sent when shutting down cleanly.
pub(crate) const CLOSE_SHUTDOWN: u32 = 0x0;
