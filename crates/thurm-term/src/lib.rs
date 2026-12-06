//! Thurm terminal engine: libghostty-vt plus kitty graphics, OSC extensions (cwd, program status,
//! notifications, shell-integration marks), input encoding and frame generation.

pub mod copy_mode;
pub mod filter;
pub mod keys;
pub mod kitty;
pub mod mode;
pub mod osc;
pub mod placeholder;
pub mod program_status;
pub mod terminal;
pub mod vt;

pub use copy_mode::{
    CopyAction, CopyCell, CopyCellWidth, CopyGrid, CopyKey, CopyMode, CopyModeSnapshot,
    CopyModeView, CopyOutcome, CopyPoint, CopyRow, CopySearchMatch, CopySelectionKind,
    CopySelectionSpan, PendingKey,
};
pub use mode::TermMode;
pub use terminal::{
    AttachSnapshot, ClientView, EngineConfig, MouseOutcome, ScrollHint, Snapshot, TermEvent,
    Terminal,
};
#[cfg(not(target_arch = "wasm32"))]
pub use terminal::ScrollbackSnapshot;
