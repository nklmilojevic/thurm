//! Self-hosted Iroh relay server for Thurm with fail-closed peer-ID allowlisting.

pub mod access;
pub mod config;

pub use access::ThurmAccessControl;
pub use config::{
    Cli, FileConfig, ResolvedConfig, RunningRelay, TlsMode, spawn_server,
    spawn_server_with_reconcile_interval,
};
