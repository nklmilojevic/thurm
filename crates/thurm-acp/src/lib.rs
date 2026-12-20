//! Agent Client Protocol (ACP) client, vendor extensions, agent catalog, and
//! `--typed=<cli>` grammar translator.
//!
//! Host-only crate used by `thurm-daemon` and `thurm-cli`. Never linked into
//! `thurm-ffi` `mobile` or `wasm32` targets.

pub mod catalog;
pub mod client;
pub mod ext;
pub mod grammar;
pub mod rpc;
pub mod traffic;

pub use catalog::{AgentInfo, BUILTINS, CustomAgent, Launch, Source};
pub use client::{
    AcpClient, AcpEvent, AgentCapabilities, PROTOCOL_VERSION, PermissionOption,
    PermissionOptionKind, PermissionOutcome, PermissionRequest, RequestKind,
};
pub use ext::{
    Delivery, Lane, PendingSteer, PromptGate, QueuedPrompt, Quota, RateLimit, SteerOutcome,
    SteerRequest, SubagentEvent, SubagentState, enqueue_prompt, fingerprint, fork_meta,
    supports_steering,
};
pub use grammar::{AcpLaunchSpec, AcpStart, parse_typed};
pub use rpc::{Connection, Incoming, LineRead, RpcError, RpcTransportError, read_bounded_line};
pub use traffic::{Direction, TrafficMessage, TrafficRecorder, redact};
