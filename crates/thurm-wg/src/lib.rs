//! Pure-Rust in-process userspace WireGuard transport (`boringtun` + `smoltcp`).
//!
//! Allows Thurm on desktop and iOS to import a standard WireGuard `.conf` and dial TCP
//! hosts inside `AllowedIPs` without an OS VPN profile or elevated privileges.

pub mod config;
pub mod device;
pub mod error;
pub mod tunnel;

pub use config::{IpCidr, PublicKey, SecretKey, WgConfig, WgEndpoint, WgPeerConfig};
pub use error::WgError;
#[cfg(any(test, feature = "testing"))]
pub use tunnel::{WgListener, testing};
pub use tunnel::{WgTcpReader, WgTcpStream, WgTcpWriter, WgTunnel};
