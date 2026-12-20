//! Fire-and-forget in-band rich flow output cards (`ESC _ thurm;flow;<json> ESC \`) anchored to
//! terminal scrollback rows via `vt::Tracked`.

use crate::vt;

pub use thurm_proto::ext::{
    FLOW_APC_PREFIX, FLOW_APC_VERSION, FLOW_MAX_APC_BYTES, FLOW_MAX_CARDS, FLOW_MAX_NODES,
};

/// A validated flow card anchored to a tracked row on the primary terminal screen.
pub struct FlowCard {
    pub seq: u64,
    pub id: Option<String>,
    pub title: Option<String>,
    pub icon: Option<String>,
    /// Canonical validated JSON array of `WidgetNode` values.
    pub nodes_json: String,
    pub(crate) anchor: vt::Tracked,
}

/// Resolved snapshot-relative / history-relative view of an anchored flow card.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FlowCardView {
    pub id: Option<String>,
    pub seq: u64,
    pub title: Option<String>,
    pub icon: Option<String>,
    pub nodes_json: String,
    pub abs_row: usize,
    pub viewport_row: Option<i32>,
}

/// Wraps a canonical validated JSON payload into an in-band APC frame (`ESC _ thurm;flow;<json> ESC \`).
pub fn encode_flow_apc_frame(canonical_json: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(2 + FLOW_APC_PREFIX.len() + canonical_json.len() + 2);
    out.extend_from_slice(b"\x1b_");
    out.extend_from_slice(FLOW_APC_PREFIX);
    out.extend_from_slice(canonical_json);
    out.extend_from_slice(b"\x1b\\");
    out
}
