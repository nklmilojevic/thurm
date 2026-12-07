//! Pure-Rust in-process userspace WireGuard transport (`boringtun` + `smoltcp`).
//!
//! Allows Thurm on desktop and iOS to import a standard WireGuard `.conf` and dial TCP/UDP
//! hosts inside `AllowedIPs`, or listen for direct WireGuard peers via [`WgServer`], without an
//! OS VPN profile or elevated privileges.

pub mod config;
pub mod device;
pub mod error;
pub mod tunnel;

pub use config::{
    IpCidr, MAX_LISTEN_PEERS, PublicKey, SecretKey, WgConfig, WgEndpoint, WgListenConfig,
    WgListenPeerConfig, WgPeerConfig, WgPeerIdentity,
};
pub use error::WgError;
#[cfg(any(test, feature = "testing"))]
pub use tunnel::testing;
pub use tunnel::{
    LISTENER_BACKLOG, MAX_ACCEPT_QUEUE, MAX_SOCKETS, MAX_UDP_SOCKETS, UDP_PAYLOAD_RING_BYTES,
    UDP_QUEUE_PACKETS, WgListener, WgServer, WgTcpReader, WgTcpStream, WgTcpWriter, WgTunnel,
    WgUdpSocket,
};
