//! Thurm terminal engine: libghostty-vt plus kitty graphics, OSC extensions (cwd, program status,
//! notifications, shell-integration marks), input encoding and frame generation.

pub mod blocks;
pub mod copy_mode;
pub mod filter;
pub mod flow;
pub mod keys;
pub mod kitty;
pub mod mode;
pub mod osc;
pub mod placeholder;
pub mod program_status;
pub mod redact;
pub mod terminal;
pub mod vt;

pub use blocks::{
    BlockFailureContext, BlockLensLine, BlockLensLink, BlockPhase, CommandBlock, CommandBlockView,
    CommandLensSnapshot, MAX_BLOCK_EXTRACT_BYTES, MAX_COMMAND_BLOCKS, MAX_COMMAND_LINE_BYTES,
    MAX_FAILURE_CONTEXT_BYTES, MAX_FAILURE_CONTEXT_LINES,
};
pub use copy_mode::{
    CopyAction, CopyCell, CopyCellWidth, CopyGrid, CopyKey, CopyMode, CopyModeSnapshot,
    CopyModeView, CopyOutcome, CopyPoint, CopyRow, CopySearchMatch, CopySelectionKind,
    CopySelectionSpan, PendingKey,
};
pub use flow::{
    FLOW_ANCHOR_APC_PREFIX, FLOW_APC_PREFIX, FLOW_APC_VERSION, FLOW_MAX_APC_BYTES, FLOW_MAX_CARDS,
    FLOW_MAX_NODES, FLOW_META_APC_PREFIX, FlowCardView, PlainFlowCardView,
    encode_flow_anchor_apc_frame, encode_flow_apc_frame, encode_flow_meta_apc_frame,
    parse_flow_anchor_payload, parse_flow_meta_payload,
};
#[cfg(feature = "flow-cards")]
pub use flow::FlowCard;
pub use mode::TermMode;
pub use terminal::{
    AttachSnapshot, ClientView, EngineConfig, MouseOutcome, ScrollHint, Snapshot, TermEvent,
    Terminal,
};
#[cfg(not(target_arch = "wasm32"))]
pub use terminal::ScrollbackSnapshot;
