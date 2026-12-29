//! Error types for [`crate`].

use thiserror::Error;

/// Errors produced by Iroh transport configuration, binding, dialing, and stream operations.
#[derive(Debug, Error)]
pub enum IrohError {
    #[error("invalid iroh peer id: {0}")]
    InvalidPeerId(String),
    #[error("invalid iroh relay url: {0}")]
    InvalidRelayUrl(String),
    #[error("invalid iroh secret key: {0}")]
    InvalidSecretKey(String),
    #[error("failed to initialize iroh runtime: {0}")]
    Runtime(String),
    #[error("failed to bind iroh endpoint: {0}")]
    Bind(String),
    #[error("failed to connect to iroh peer: {0}")]
    Connect(String),
    #[error("iroh stream error: {0}")]
    Stream(String),
    #[error("iroh operation timed out")]
    Timeout,
    #[error("iroh operation cancelled")]
    Cancelled,
    #[error("iroh peer stream capacity temporarily exhausted")]
    StreamCapacity,
    #[error("iroh endpoint is closed")]
    Closed,
    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),
}
