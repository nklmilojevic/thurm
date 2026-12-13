//! Self-hosted Iroh relay server for Thurm with fail-closed peer-ID allowlisting.

pub mod access;
pub mod config;

pub use access::ThurmAccessControl;
pub use config::{Cli, FileConfig, ResolvedConfig, TlsMode, spawn_server};
