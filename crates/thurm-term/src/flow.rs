//! Fire-and-forget in-band rich flow output cards (`ESC _ thurm;flow;<json> ESC \`) anchored to
//! terminal scrollback rows via `vt::Tracked`.

use crate::vt;

pub use thurm_proto::ext::{
    FLOW_APC_PREFIX, FLOW_APC_VERSION, FLOW_MAX_APC_BYTES, FLOW_MAX_CARDS, FLOW_MAX_NODES,
};

/// Prefix for replay-only metadata APCs (`ESC _ thurm;flow-meta;<row>;<ord> ESC \`) emitted in
/// snapshots so replaying clients restore exact row anchors and emission order even across wide
/// soft-wrap boundaries. Ignored on live PTY streams.
pub const FLOW_META_APC_PREFIX: &[u8] = b"thurm;flow-meta;";

/// Prefix for replay-only anchor-commit APCs (`ESC _ thurm;flow-anchor;<row_count> ESC \`)
/// emitted at the end of primary rows (before alternate-screen entry and live carry bytes) so
/// replaying clients anchor deferred cards on the primary screen without interrupting split
/// escape sequences and adjust surviving rows for receiver scrollback pruning.
pub const FLOW_ANCHOR_APC_PREFIX: &[u8] = b"thurm;flow-anchor;";

/// A validated flow card anchored to a tracked row on the primary terminal screen.
#[cfg(feature = "flow-cards")]
pub struct FlowCard {
    pub seq: u64,
    pub id: Option<String>,
    pub title: Option<String>,
    pub icon: Option<String>,
    /// Canonical validated JSON array of `WidgetNode` values.
    pub nodes_json: String,
    /// Canonical validated JSON `FlowCardSpec` payload (for snapshot/attach replay).
    pub(crate) canonical_json: Vec<u8>,
    pub(crate) anchor: vt::Tracked,
}

/// Sanitized plain-text flow card retained outside the VT grid when `flow-cards` is disabled
/// (e.g., browser WASM builds).
#[cfg(not(feature = "flow-cards"))]
pub struct PlainFlowCard {
    pub seq: u64,
    pub text: String,
    pub(crate) anchor: vt::Tracked,
}

/// Resolved snapshot-relative view of a plain-text fallback flow card.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlainFlowCardView {
    pub seq: u64,
    pub abs_row: usize,
    pub viewport_row: Option<i32>,
    pub text: String,
}

/// Snapshot metadata for a captured primary flow card.
#[cfg(feature = "flow-cards")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CapturedFlowCard {
    pub row: usize,
    pub ord: u64,
    pub canonical_json: Vec<u8>,
}

/// Encodes a replay-only `ESC _ thurm;flow-meta;<row>;<ord> ESC \` APC frame.
pub fn encode_flow_meta_apc_frame(row: usize, ord: u64) -> Vec<u8> {
    let mut out = Vec::with_capacity(2 + FLOW_META_APC_PREFIX.len() + 42 + 2);
    out.extend_from_slice(b"\x1b_");
    out.extend_from_slice(FLOW_META_APC_PREFIX);
    out.extend_from_slice(row.to_string().as_bytes());
    out.push(b';');
    out.extend_from_slice(ord.to_string().as_bytes());
    out.extend_from_slice(b"\x1b\\");
    out
}

/// Parses the body after `FLOW_META_APC_PREFIX` (`<row>;<ord>`).
pub fn parse_flow_meta_payload(payload: &[u8]) -> Option<(usize, u64)> {
    let s = std::str::from_utf8(payload).ok()?;
    let (row_s, ord_s) = s.split_once(';')?;
    let row = row_s.parse::<usize>().ok()?;
    let ord = ord_s.parse::<u64>().ok()?;
    Some((row, ord))
}

/// Encodes a replay-only `ESC _ thurm;flow-anchor;<row_count> ESC \` APC frame.
pub fn encode_flow_anchor_apc_frame(row_count: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(2 + FLOW_ANCHOR_APC_PREFIX.len() + 24 + 2);
    out.extend_from_slice(b"\x1b_");
    out.extend_from_slice(FLOW_ANCHOR_APC_PREFIX);
    out.extend_from_slice(row_count.to_string().as_bytes());
    out.extend_from_slice(b"\x1b\\");
    out
}

/// Parses the body after `FLOW_ANCHOR_APC_PREFIX` (`<row_count>`).
pub fn parse_flow_anchor_payload(payload: &[u8]) -> Option<usize> {
    std::str::from_utf8(payload).ok()?.parse::<usize>().ok()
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
///
/// Panics if `canonical_json` contains raw `ESC` (`0x1b`), `BEL` (`0x07`), `CAN` (`0x18`), or
/// `SUB` (`0x1a`) bytes that would prematurely terminate or abort the APC frame.
pub fn encode_flow_apc_frame(canonical_json: &[u8]) -> Vec<u8> {
    assert!(
        !canonical_json
            .iter()
            .any(|&b| matches!(b, 0x1b | 0x07 | 0x18 | 0x1a)),
        "flow APC payload must not contain raw ESC, BEL, CAN, or SUB bytes"
    );
    let mut out = Vec::with_capacity(2 + FLOW_APC_PREFIX.len() + canonical_json.len() + 2);
    out.extend_from_slice(b"\x1b_");
    out.extend_from_slice(FLOW_APC_PREFIX);
    out.extend_from_slice(canonical_json);
    out.extend_from_slice(b"\x1b\\");
    out
}
