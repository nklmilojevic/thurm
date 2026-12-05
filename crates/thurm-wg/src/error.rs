use std::fmt;
use std::net::IpAddr;

/// Errors returned by the userspace WireGuard transport.
#[derive(Debug)]
pub enum WgError {
    /// Invalid, missing, or oversized WireGuard configuration.
    Config(String),
    /// Underlying UDP socket or OS I/O failure.
    Io(std::io::Error),
    /// Endpoint DNS resolution failed or yielded no usable address.
    ResolveFailed(String),
    /// Destination IP is outside the peer's `AllowedIPs` (fail-closed) or
    /// lacks a matching local address family.
    AddressNotAllowed(IpAddr),
    /// TCP connection did not reach `Established` before the timeout expired.
    ConnectTimeout,
    /// Remote peer reset or refused the TCP connection.
    ConnectionReset,
    /// Remote peer closed the TCP connection.
    ConnectionClosed,
    /// Maximum concurrent in-tunnel TCP socket limit reached.
    TooManySockets,
    /// The tunnel driver has shut down or been dropped.
    TunnelClosed,
    /// Internal WireGuard or TCP/IP stack protocol error.
    Protocol(String),
}

impl fmt::Display for WgError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Config(msg) => write!(f, "wireguard config error: {msg}"),
            Self::Io(err) => write!(f, "wireguard I/O error: {err}"),
            Self::ResolveFailed(msg) => write!(f, "wireguard endpoint resolution failed: {msg}"),
            Self::AddressNotAllowed(ip) => {
                write!(f, "destination {ip} is not allowed by WireGuard AllowedIPs")
            }
            Self::ConnectTimeout => write!(f, "wireguard TCP connect timed out"),
            Self::ConnectionReset => write!(f, "wireguard TCP connection reset by peer"),
            Self::ConnectionClosed => write!(f, "wireguard TCP connection closed"),
            Self::TooManySockets => write!(f, "wireguard tunnel socket limit reached"),
            Self::TunnelClosed => write!(f, "wireguard tunnel is closed"),
            Self::Protocol(msg) => write!(f, "wireguard protocol error: {msg}"),
        }
    }
}

impl std::error::Error for WgError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            _ => None,
        }
    }
}

impl From<std::io::Error> for WgError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<WgError> for std::io::Error {
    fn from(err: WgError) -> Self {
        use std::io::ErrorKind;
        match err {
            WgError::Io(io) => io,
            WgError::ConnectTimeout => std::io::Error::new(ErrorKind::TimedOut, err),
            WgError::ConnectionReset => std::io::Error::new(ErrorKind::ConnectionReset, err),
            WgError::ConnectionClosed | WgError::TunnelClosed => {
                std::io::Error::new(ErrorKind::BrokenPipe, err)
            }
            WgError::AddressNotAllowed(_) => std::io::Error::new(ErrorKind::PermissionDenied, err),
            WgError::Config(_) | WgError::ResolveFailed(_) => {
                std::io::Error::new(ErrorKind::InvalidInput, err)
            }
            WgError::TooManySockets | WgError::Protocol(_) => std::io::Error::other(err),
        }
    }
}
