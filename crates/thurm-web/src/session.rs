//! A connection to the daemon without its I/O: the page moves bytes between the WebSocket and
//! [`Session::receive`] / [`Session::take_outgoing`], and keeps time with [`Session::tick`].
//! Subscribed panes have a local copy, as in the apps (`thurm-ffi`): `Attach` and `Output`
//! feed it, it answers viewport and selection locally, and encodes keys and mice into bytes.

use std::collections::{HashMap, HashSet, VecDeque};
use std::time::Duration;

use serde_json::json;
use thurm_proto::{
    CAP_DEFLATE, CAP_DELTA_ATTACH, CAP_IDEMPOTENCY, CAP_LAYOUT_SYNC, CAP_MOBILE, CAP_PRESENCE,
    CAP_SHARE, CAP_UNDO_CLOSE, CreatePane, Envelope, Event, KeyAction, MouseButton, MouseEvent,
    MouseKind, PROTOCOL_VERSION, PaneId, PaneSize, Request, Response, ScrollCmd, ServerMessage,
    codec, hello_compatible,
};
use thurm_term::{
    ClientView, CopyKey, CopyModeSnapshot, CopyOutcome, CopySelectionKind, EngineConfig,
    MouseOutcome, PendingKey, Terminal,
};
use web_time::Instant;

use crate::grid::{Draw, Grid};
use crate::keys;

/// The daemon drops a mobile client after 45 s without a message.
const PING_EVERY: Duration = Duration::from_secs(15);

/// Maximum number of recently unsubscribed panes retained for `SubscribeSince` delta attach.
const MAX_RETAINED_PANES: usize = 16;

/// The client name in `Hello` (shown in the daemon's log).
pub const CLIENT: &str = "thurm-web";

struct LocalPane {
    term: Terminal,
    view: ClientView,
    grid: Grid,
    seq: Option<u64>,
    attach_rev: u64,
}

impl LocalPane {
    /// Everything the copy would do to the outside world is the daemon's copy's to do.
    fn drain(&mut self) {
        let _ = self.term.drain_events();
    }
}

struct AttachChunks {
    size: PaneSize,
    next_seq: u32,
    total: u32,
    data: Vec<u8>,
}

pub struct Session {
    inbuf: Vec<u8>,
    out: Vec<u8>,
    events: Vec<serde_json::Value>,
    pending_frame_panes: HashSet<PaneId>,
    next_id: u64,
    next_attach_rev: u64,
    hello_id: u64,
    panes: HashMap<PaneId, LocalPane>,
    retained: HashMap<PaneId, LocalPane>,
    retained_order: VecDeque<PaneId>,
    retained_pending: HashMap<PaneId, LocalPane>,
    pending_subscribe_reqs: HashMap<u64, PaneId>,
    pending_attach_chunks: HashMap<PaneId, AttachChunks>,
    daemon_delta_attach: bool,
    daemon_pending_prompt: bool,
    daemon_permission_actions: bool,
    daemon_agent_interrupt: bool,
    daemon_share: bool,
    daemon_presence: bool,
    daemon_layout_sync: bool,
    daemon_undo_close: bool,
    daemon_idempotency: bool,
    read_only: bool,
    share_peer_id: Option<u64>,
    dark: bool,
    engine: EngineConfig,
    last_sent: Instant,
}

/// What the page gets for a key: whether it was sent (and the browser's default is to be
/// prevented).
pub enum KeyResult {
    Sent,
    /// Not a key for the terminal (a dead key, IME): the browser's text input handles it.
    Ignored,
}

fn copy_mode_snapshot_json(snap: &CopyModeSnapshot) -> serde_json::Value {
    let selection_kind = snap.selection_kind.map(|k| match k {
        CopySelectionKind::Char => "char",
        CopySelectionKind::Line => "line",
        CopySelectionKind::Block => "block",
    });
    let pending = match snap.pending {
        PendingKey::None => "none",
        PendingKey::G => "g",
        PendingKey::Find {
            forward: true,
            till: false,
        } => "f",
        PendingKey::Find {
            forward: false,
            till: false,
        } => "F",
        PendingKey::Find {
            forward: true,
            till: true,
        } => "t",
        PendingKey::Find {
            forward: false,
            till: true,
        } => "T",
        PendingKey::Search { forward: true } => "search_forward",
        PendingKey::Search { forward: false } => "search_backward",
    };
    json!({
        "active": true,
        "selection_kind": selection_kind,
        "pending": pending,
        "count": snap.count,
        "search_query": snap.search_query,
        "search_forward": snap.search_forward,
        "match_count": snap.match_count,
        "focused_match_index": snap.focused_match_index,
        "cursor_row": snap.cursor.row,
        "cursor_col": snap.cursor.col,
        "total_rows": snap.total_rows,
        "viewport_top_row": snap.viewport_top_row,
        "viewport_rows": snap.viewport_rows,
        "cols": snap.cols,
    })
}

fn default_web_config() -> thurm_config::Config {
    let mut cfg = thurm_config::Config::default();
    cfg.colors.theme = Some("light:thurm-light,dark:thurm".into());
    cfg
}

impl Session {
    /// `dark`: the page's color scheme, which picks the default theme's dark or light side.
    pub fn new(dark: bool) -> Session {
        let mut s = Session {
            inbuf: Vec::new(),
            out: Vec::new(),
            events: Vec::new(),
            pending_frame_panes: HashSet::new(),
            next_id: 1,
            next_attach_rev: 0,
            hello_id: 0,
            panes: HashMap::new(),
            retained: HashMap::new(),
            retained_order: VecDeque::new(),
            retained_pending: HashMap::new(),
            pending_subscribe_reqs: HashMap::new(),
            pending_attach_chunks: HashMap::new(),
            daemon_delta_attach: false,
            daemon_pending_prompt: false,
            daemon_permission_actions: false,
            daemon_agent_interrupt: false,
            daemon_share: false,
            daemon_presence: false,
            daemon_layout_sync: false,
            daemon_undo_close: false,
            daemon_idempotency: false,
            read_only: false,
            share_peer_id: None,
            dark,
            engine: EngineConfig::from_config(&default_web_config(), dark),
            last_sent: Instant::now(),
        };
        s.hello_id = s.request(Request::Hello {
            client: CLIENT.into(),
            version: PROTOCOL_VERSION,
            ui: false,
            // Notices and pane info like the phone, no desktop UI commands. Deflated events.
            capabilities: vec![
                CAP_MOBILE.into(),
                CAP_DEFLATE.into(),
                thurm_proto::CAP_DEFLATE_V2.into(),
                thurm_proto::CAP_TODO.into(),
                CAP_DELTA_ATTACH.into(),
                thurm_proto::CAP_AGENT_STREAM.into(),
                thurm_proto::CAP_AGENT_MEDIA.into(),
                thurm_proto::CAP_PENDING_PROMPT.into(),
                thurm_proto::CAP_EXT.into(),
                thurm_proto::CAP_WIDGET_ACTIONS.into(),
                thurm_proto::CAP_PLUGIN_BLOCK_LAYOUT.into(),
                CAP_SHARE.into(),
                CAP_PRESENCE.into(),
                CAP_LAYOUT_SYNC.into(),
                CAP_UNDO_CLOSE.into(),
                CAP_IDEMPOTENCY.into(),
            ],
        });
        s
    }

    pub fn supports_pending_prompt(&self) -> bool {
        self.daemon_pending_prompt
    }

    pub fn supports_permission_actions(&self) -> bool {
        self.daemon_permission_actions
    }

    pub fn supports_agent_interrupt(&self) -> bool {
        self.daemon_agent_interrupt
    }

    pub fn supports_share(&self) -> bool {
        self.daemon_share
    }

    pub fn supports_presence(&self) -> bool {
        self.daemon_presence
    }

    pub fn supports_layout_sync(&self) -> bool {
        self.daemon_layout_sync
    }

    pub fn supports_undo_close(&self) -> bool {
        self.daemon_undo_close
    }

    pub fn supports_idempotency(&self) -> bool {
        self.daemon_idempotency
    }

    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    pub fn set_read_only(&mut self, read_only: bool) {
        self.read_only = read_only;
    }

    pub fn authenticate_share(&mut self, share_id: String, secret: String) -> u64 {
        self.request(Request::AuthenticateShare { share_id, secret })
    }

    pub fn share_status(&mut self) -> u64 {
        self.request(Request::ShareStatus)
    }

    pub fn request_share_control(&mut self, reason: Option<String>) -> u64 {
        self.request(Request::RequestShareControl { reason })
    }

    pub fn update_presence(&mut self, pane: PaneId, col: Option<u16>, row: Option<u16>) -> u64 {
        self.request(Request::UpdatePresence { pane, col, row })
    }

    pub fn set_layout_if_match(&mut self, json: String, expected_rev: u64) -> u64 {
        self.request(Request::SetLayoutIfMatch { json, expected_rev })
    }

    pub fn create_pane_idempotent(
        &mut self,
        pane: CreatePane,
        idempotency_key: Option<String>,
    ) -> u64 {
        self.request(Request::CreatePaneIdempotent {
            pane,
            idempotency_key,
        })
    }

    pub fn close_pane_undoable(&mut self, pane: PaneId, undoable_for_secs: u32) -> u64 {
        self.request(Request::ClosePaneUndoable {
            pane,
            undoable_for_secs,
        })
    }

    pub fn undo_close(&mut self) -> u64 {
        self.request(Request::UndoClose)
    }

    /// Bytes from the WebSocket, in any chunks.
    pub fn receive(&mut self, bytes: &[u8]) -> Result<(), String> {
        self.inbuf.extend_from_slice(bytes);
        let mut at = 0;
        while self.inbuf.len() - at >= 4 {
            let len = u32::from_le_bytes(self.inbuf[at..at + 4].try_into().unwrap()) as usize;
            if len > codec::MAX_MESSAGE {
                return Err("the daemon sent a message that is too large".into());
            }
            if self.inbuf.len() - at - 4 < len {
                break;
            }
            let frame = self.inbuf[at + 4..at + 4 + len].to_vec();
            at += 4 + len;
            self.message(&frame);
        }
        self.inbuf.drain(..at);
        Ok(())
    }

    /// Frames for the WebSocket.
    pub fn take_outgoing(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.out)
    }

    /// For the page, oldest first: `{"kind": "hello" | "response" | "event" | "frame", …}`.
    pub fn take_events(&mut self) -> Vec<serde_json::Value> {
        self.pending_frame_panes.clear();
        std::mem::take(&mut self.events)
    }

    /// Queues a request; its answer comes as a `response` event with this id.
    pub fn request(&mut self, request: Request) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        if let Request::Search {
            pane,
            ref query,
            direction,
        } = request
            && let Some(p) = self.panes.get_mut(&pane)
        {
            let found = p.term.search(query.as_deref(), direction);
            self.frame_event(pane);
            self.events.push(json!({
                "kind": "response",
                "id": id,
                "ok": Response::Search { found },
            }));
            return id;
        }
        self.send(id, request);
        id
    }

    /// Queues a request whose answer nobody waits for.
    pub fn notify(&mut self, request: Request) {
        self.send(0, request);
    }

    fn send(&mut self, id: u64, request: Request) {
        match codec::encode(&Envelope { id, request }) {
            Ok(bytes) => self.out.extend_from_slice(&bytes),
            Err(e) => self.error(format!("cannot encode a request: {e}")),
        }
        self.last_sent = Instant::now();
    }

    fn error(&mut self, message: String) {
        self.events
            .push(json!({"kind": "error", "message": message}));
    }

    fn message(&mut self, frame: &[u8]) {
        let msg = match codec::decode_message(frame) {
            Ok(m) => m,
            // A newer daemon's response: fail the request waiting for it. A newer event: skip.
            Err(_) => {
                if let Some(id) = codec::response_id(frame) {
                    if let Some(pane) = self.pending_subscribe_reqs.remove(&id) {
                        self.fallback_subscribe(pane);
                        return;
                    }
                    self.events.push(json!({"kind": "response", "id": id,
                        "error": "the daemon answered in a form this page does not know"}));
                }
                return;
            }
        };
        match msg {
            ServerMessage::Response { id, result } if id == self.hello_id => self.hello(result),
            ServerMessage::Response { id, result } => {
                if let Some(pane) = self.pending_subscribe_reqs.remove(&id) {
                    if result.is_err() {
                        self.fallback_subscribe(pane);
                    }
                    return;
                }
                if let Ok(Response::ShareSession(state)) = &result {
                    if state.is_share {
                        self.share_peer_id = Some(state.peer_id);
                        self.read_only = !state.interactive;
                    } else {
                        self.share_peer_id = None;
                        self.read_only = false;
                    }
                }
                self.events.push(match result {
                    Ok(r) => json!({"kind": "response", "id": id, "ok": r}),
                    Err(e) => json!({"kind": "response", "id": id, "error": e}),
                });
            }
            ServerMessage::Event(ev) => self.event(ev),
        }
    }

    fn hello(&mut self, result: Result<Response, String>) {
        self.events.push(match result {
            Ok(Response::Hello {
                version,
                build,
                capabilities,
                ..
            }) => {
                self.daemon_delta_attach = capabilities
                    .iter()
                    .any(|c| c == thurm_proto::CAP_DELTA_ATTACH);
                self.daemon_pending_prompt = capabilities
                    .iter()
                    .any(|c| c == thurm_proto::CAP_PENDING_PROMPT);
                self.daemon_permission_actions = capabilities
                    .iter()
                    .any(|c| c == thurm_proto::CAP_PERMISSION_ACTIONS);
                self.daemon_agent_interrupt = capabilities
                    .iter()
                    .any(|c| c == thurm_proto::CAP_AGENT_INTERRUPT);
                self.daemon_share = capabilities.iter().any(|c| c == CAP_SHARE);
                self.daemon_presence = capabilities.iter().any(|c| c == CAP_PRESENCE);
                self.daemon_layout_sync = capabilities.iter().any(|c| c == CAP_LAYOUT_SYNC);
                self.daemon_undo_close = capabilities.iter().any(|c| c == CAP_UNDO_CLOSE);
                self.daemon_idempotency = capabilities.iter().any(|c| c == CAP_IDEMPOTENCY);
                json!({
                    "kind": "hello",
                    "version": version,
                    "build": build,
                    "compatible": hello_compatible(version, &capabilities),
                    "newer": version > PROTOCOL_VERSION,
                    "capabilities": capabilities,
                })
            }
            Ok(other) => json!({"kind": "hello", "error": format!("unexpected answer {other:?}")}),
            Err(e) => json!({"kind": "hello", "error": e}),
        });
    }

    fn remove_retained(&mut self, pane: PaneId) -> Option<LocalPane> {
        self.retained_order.retain(|&p| p != pane);
        self.retained.remove(&pane)
    }

    fn stash_retained(&mut self, pane: PaneId, entry: LocalPane) {
        self.retained_order.retain(|&p| p != pane);
        while self.retained.len() >= MAX_RETAINED_PANES {
            if let Some(oldest) = self.retained_order.pop_front() {
                self.retained.remove(&oldest);
            } else {
                break;
            }
        }
        self.retained.insert(pane, entry);
        self.retained_order.push_back(pane);
    }

    fn fallback_subscribe(&mut self, pane: PaneId) {
        self.pending_subscribe_reqs.retain(|_, &mut p| p != pane);
        self.retained_pending.remove(&pane);
        self.remove_retained(pane);
        if !self.panes.contains_key(&pane) {
            self.notify(Request::Subscribe { pane });
        }
    }

    fn apply_attach(&mut self, pane: PaneId, size: PaneSize, state: &[u8]) {
        self.pending_subscribe_reqs.retain(|_, &mut p| p != pane);
        self.retained_pending.remove(&pane);
        self.remove_retained(pane);
        let mut term = Terminal::new(size, self.engine.clone());
        // A browser reads no files; the daemon has replaced the pane's own media.
        term.set_reads_media(false);
        term.set_flow_plain_fallback(Some(format_flow_card_plain));
        term.replay(state);
        let _ = term.drain_events();
        self.next_attach_rev = self.next_attach_rev.wrapping_add(1);
        let attach_rev = self.next_attach_rev;
        self.panes.insert(
            pane,
            LocalPane {
                term,
                view: ClientView::new(),
                grid: Grid::default(),
                seq: None,
                attach_rev,
            },
        );
        self.frame_event(pane);
    }

    fn event(&mut self, ev: Event) {
        match ev {
            Event::Attach { pane, size, state } => {
                self.pending_attach_chunks.remove(&pane);
                self.apply_attach(pane, size, &state);
            }
            Event::AttachChunk {
                pane,
                size,
                seq,
                total,
                data,
            } => {
                if total == 0 || seq >= total || data.len() > codec::MAX_ATTACH_BYTES {
                    self.pending_attach_chunks.remove(&pane);
                    return;
                }
                if seq == 0 {
                    self.pending_attach_chunks.remove(&pane);
                    if total == 1 {
                        self.apply_attach(pane, size, &data);
                    } else {
                        self.pending_attach_chunks.insert(
                            pane,
                            AttachChunks {
                                size,
                                next_seq: 1,
                                total,
                                data,
                            },
                        );
                    }
                    return;
                }
                let finished = {
                    let Some(entry) = self.pending_attach_chunks.get_mut(&pane) else {
                        return;
                    };
                    if entry.next_seq != seq
                        || entry.total != total
                        || entry.size != size
                        || entry.data.len().saturating_add(data.len()) > codec::MAX_ATTACH_BYTES
                    {
                        self.pending_attach_chunks.remove(&pane);
                        return;
                    }
                    entry.data.extend_from_slice(&data);
                    entry.next_seq += 1;
                    entry.next_seq == entry.total
                };
                if finished && let Some(entry) = self.pending_attach_chunks.remove(&pane) {
                    self.apply_attach(pane, entry.size, &entry.data);
                }
            }
            Event::AttachDelta { pane, seq, data } => {
                if let Some(p) = self.panes.get_mut(&pane) {
                    if data.is_empty() && (p.seq.is_none() || p.seq == Some(seq)) {
                        p.seq = Some(seq);
                        return;
                    }
                    if p.seq
                        .is_some_and(|s| s.checked_add(data.len() as u64) == Some(seq))
                    {
                        p.term.advance(&data);
                        p.drain();
                        p.seq = Some(seq);
                        if p.term.sync_deadline().is_none() {
                            self.frame_event(pane);
                        }
                        return;
                    }
                    p.seq = None;
                    self.notify(Request::Subscribe { pane });
                    return;
                }
                if let Some(mut p) = self.retained_pending.remove(&pane) {
                    let empty_anchor = data.is_empty() && p.seq == Some(seq);
                    let contiguous = !data.is_empty()
                        && p.seq
                            .is_some_and(|s| s.checked_add(data.len() as u64) == Some(seq));
                    if empty_anchor || contiguous {
                        if contiguous {
                            p.term.advance(&data);
                            p.drain();
                        }
                        p.seq = Some(seq);
                        p.view.invalidate();
                        p.grid.invalidate();
                        let draw_now = p.term.sync_deadline().is_none();
                        self.panes.insert(pane, p);
                        if draw_now {
                            self.frame_event(pane);
                        }
                    } else {
                        self.notify(Request::Subscribe { pane });
                    }
                }
            }
            // Inside a synchronized update, or at a prompt waiting for the shell's redraw after
            // a resize, the frame waits for its end or `tick` at the deadline.
            Event::Output { pane, data } => {
                if let Some(p) = self.panes.get_mut(&pane) {
                    p.term.advance(&data);
                    p.drain();
                    if let Some(s) = p.seq {
                        p.seq = s.checked_add(data.len() as u64);
                    }
                    if p.term.sync_deadline().is_none() {
                        self.frame_event(pane);
                    }
                }
            }
            Event::Resized { pane, size } => {
                if let Some(p) = self.panes.get_mut(&pane) {
                    p.term.resize(size);
                    if self.daemon_delta_attach {
                        p.seq = p.seq.and_then(|s| s.checked_add(1));
                    }
                    if p.term.sync_deadline().is_none() {
                        self.frame_event(pane);
                    }
                } else if let Some(p) = self.retained_pending.get_mut(&pane) {
                    p.term.resize(size);
                    if self.daemon_delta_attach {
                        p.seq = p.seq.and_then(|s| s.checked_add(1));
                        if p.seq.is_none() {
                            self.fallback_subscribe(pane);
                        }
                    }
                }
            }
            Event::EventDropped { count } => {
                for p in self.panes.values_mut() {
                    p.seq = None;
                }
                for p in self.retained.values_mut() {
                    p.seq = None;
                }
                for p in self.retained_pending.values_mut() {
                    p.seq = None;
                }
                self.events
                    .push(json!({"kind": "event", "event": {"EventDropped": {"count": count}}}));
            }
            other => {
                if let Event::PaneClosed { pane } = &other {
                    self.panes.remove(pane);
                    self.clear_pending_frame(*pane);
                    self.pending_attach_chunks.remove(pane);
                    self.pending_subscribe_reqs.retain(|_, &mut p| p != *pane);
                    self.retained_pending.remove(pane);
                    self.remove_retained(*pane);
                } else if let Event::ShareControlUpdated {
                    peer_id,
                    interactive,
                    ..
                } = &other
                    && self.share_peer_id == Some(*peer_id)
                {
                    self.read_only = !*interactive;
                }
                self.events.push(json!({"kind": "event", "event": other}));
            }
        }
    }

    /// A pane may have something new to draw: the page asks for [`Session::draw`] on its next
    /// animation frame. Coalesced per pane until [`Session::take_events`] drains.
    fn frame_event(&mut self, pane: PaneId) {
        if self.pending_frame_panes.insert(pane) {
            self.events.push(json!({"kind": "frame", "pane": pane}));
        }
    }

    fn clear_pending_frame(&mut self, pane: PaneId) {
        if self.pending_frame_panes.remove(&pane) {
            self.events.retain(|ev| {
                !(ev.get("kind").and_then(|v| v.as_str()) == Some("frame")
                    && ev.get("pane").and_then(|v| v.as_u64()) == Some(pane))
            });
        }
    }

    pub fn subscribe(&mut self, pane: PaneId, size: PaneSize) {
        if self.panes.contains_key(&pane) {
            if !self.read_only {
                self.notify(Request::Resize { pane, size });
            }
            return;
        }
        if self.daemon_delta_attach
            && let Some(mut p) = self.remove_retained(pane)
            && let Some(since_seq) = p.seq
        {
            p.view = ClientView::new();
            p.grid = Grid::default();
            self.retained_pending.insert(pane, p);
            let id = self.next_id;
            self.next_id += 1;
            self.pending_subscribe_reqs.insert(id, pane);
            self.send(id, Request::SubscribeSince { pane, since_seq });
            if !self.read_only {
                self.notify(Request::Resize { pane, size });
            }
            return;
        }
        self.pending_subscribe_reqs.retain(|_, &mut p| p != pane);
        self.retained_pending.remove(&pane);
        self.remove_retained(pane);
        self.notify(Request::Subscribe { pane });
        if !self.read_only {
            self.notify(Request::Resize { pane, size });
        }
    }

    pub fn unsubscribe(&mut self, pane: PaneId) {
        self.clear_pending_frame(pane);
        self.pending_attach_chunks.remove(&pane);
        self.pending_subscribe_reqs.retain(|_, &mut p| p != pane);
        self.retained_pending.remove(&pane);
        if let Some(mut p) = self.panes.remove(&pane)
            && self.daemon_delta_attach
            && p.seq.is_some()
        {
            p.term.exit_copy_mode();
            self.stash_retained(pane, p);
        }
        self.notify(Request::Unsubscribe { pane });
    }

    pub fn resize(&mut self, pane: PaneId, size: PaneSize) {
        if self.read_only {
            return;
        }
        self.notify(Request::Resize { pane, size });
    }

    pub fn set_appearance(&mut self, dark: bool) {
        if self.dark == dark {
            return;
        }
        self.dark = dark;
        self.engine = EngineConfig::from_config(&default_web_config(), dark);
        let mut active = Vec::new();
        for (&pane, p) in &mut self.panes {
            p.term.set_config(self.engine.clone());
            p.view.invalidate();
            p.grid.invalidate();
            active.push(pane);
        }
        for p in self.retained.values_mut() {
            p.term.set_config(self.engine.clone());
            p.view.invalidate();
            p.grid.invalidate();
        }
        for p in self.retained_pending.values_mut() {
            p.term.set_config(self.engine.clone());
            p.view.invalidate();
            p.grid.invalidate();
        }
        for pane in active {
            self.frame_event(pane);
        }
    }

    pub fn copy_mode_enter(&mut self, pane: PaneId) -> Option<serde_json::Value> {
        let p = self.panes.get_mut(&pane)?;
        let snap = p.term.enter_copy_mode();
        self.frame_event(pane);
        Some(copy_mode_snapshot_json(&snap))
    }

    pub fn copy_mode_exit(&mut self, pane: PaneId) -> bool {
        let Some(p) = self.panes.get_mut(&pane) else {
            return false;
        };
        let exited = p.term.exit_copy_mode();
        if exited {
            self.frame_event(pane);
        }
        exited
    }

    pub fn copy_mode_state(&self, pane: PaneId) -> Option<serde_json::Value> {
        self.panes
            .get(&pane)
            .and_then(|p| p.term.copy_mode_snapshot())
            .map(|s| copy_mode_snapshot_json(&s))
    }

    pub fn copy_mode_key(
        &mut self,
        pane: PaneId,
        code: &str,
        key: &str,
        mods: u8,
        action: KeyAction,
    ) -> serde_json::Value {
        let Some(ev) = keys::key_event(code, key, mods, action) else {
            let snap = self.copy_mode_state(pane);
            return match snap {
                Some(s) => json!({ "outcome": "ignored", "snapshot": s }),
                None => json!({ "outcome": "ignored" }),
            };
        };
        let Some(p) = self.panes.get_mut(&pane) else {
            return json!({ "outcome": "ignored" });
        };
        let outcome = p.term.copy_mode_key_event(&ev);
        let snap = match &outcome {
            CopyOutcome::Handled | CopyOutcome::Ignored => p
                .term
                .copy_mode_snapshot()
                .map(|s| copy_mode_snapshot_json(&s)),
            CopyOutcome::Exit | CopyOutcome::Yank(_) => None,
        };
        if !matches!(outcome, CopyOutcome::Ignored) {
            self.frame_event(pane);
        }
        match outcome {
            CopyOutcome::Ignored => match snap {
                Some(s) => json!({ "outcome": "ignored", "snapshot": s }),
                None => json!({ "outcome": "ignored" }),
            },
            CopyOutcome::Handled => match snap {
                Some(s) => json!({ "outcome": "handled", "snapshot": s }),
                None => json!({ "outcome": "handled" }),
            },
            CopyOutcome::Exit => json!({ "outcome": "exit" }),
            CopyOutcome::Yank(text) => json!({ "outcome": "yank", "yanked": text }),
        }
    }

    pub fn copy_mode_text(&mut self, pane: PaneId, text: &str) -> serde_json::Value {
        let Some(p) = self.panes.get_mut(&pane) else {
            return json!({ "outcome": "ignored" });
        };
        if !p.term.is_copy_mode() {
            return json!({ "outcome": "ignored" });
        }
        let mut last = CopyOutcome::Ignored;
        let mut changed = false;
        for ch in text.chars().filter(|c| !c.is_control()) {
            let outcome = p.term.copy_mode_key(CopyKey::Char(ch));
            if !matches!(outcome, CopyOutcome::Ignored) {
                changed = true;
            }
            last = outcome;
            if matches!(last, CopyOutcome::Exit | CopyOutcome::Yank(_)) {
                break;
            }
        }
        let snap = match &last {
            CopyOutcome::Handled | CopyOutcome::Ignored => p
                .term
                .copy_mode_snapshot()
                .map(|s| copy_mode_snapshot_json(&s)),
            CopyOutcome::Exit | CopyOutcome::Yank(_) => None,
        };
        if changed {
            self.frame_event(pane);
        }
        match last {
            CopyOutcome::Ignored => match snap {
                Some(s) => json!({ "outcome": "ignored", "snapshot": s }),
                None => json!({ "outcome": "ignored" }),
            },
            CopyOutcome::Handled => match snap {
                Some(s) => json!({ "outcome": "handled", "snapshot": s }),
                None => json!({ "outcome": "handled" }),
            },
            CopyOutcome::Exit => json!({ "outcome": "exit" }),
            CopyOutcome::Yank(yanked) => json!({ "outcome": "yank", "yanked": yanked }),
        }
    }

    pub fn focus(&mut self, pane: PaneId, focused: bool) {
        if let Some(p) = self.panes.get_mut(&pane) {
            // The daemon's copy reports focus to the program; this one only draws it.
            let _ = p.term.focus(focused);
            self.frame_event(pane);
        }
        if !self.read_only {
            self.notify(Request::Focus { pane, focused });
        }
    }

    /// A DOM key. Encoded here when the pane has a local copy, as the apps do.
    pub fn key(
        &mut self,
        pane: PaneId,
        code: &str,
        key: &str,
        mods: u8,
        action: KeyAction,
    ) -> KeyResult {
        if self.read_only {
            return KeyResult::Ignored;
        }
        let Some(ev) = keys::key_event(code, key, mods, action) else {
            return KeyResult::Ignored;
        };
        match self.panes.get_mut(&pane) {
            Some(p) if p.term.is_copy_mode() => return KeyResult::Ignored,
            Some(p) => {
                let bytes = p.term.key(&ev);
                if !bytes.is_empty() {
                    self.notify(Request::Input { pane, data: bytes });
                }
                self.frame_event(pane);
            }
            None => self.notify(Request::Key { pane, key: ev }),
        }
        KeyResult::Sent
    }

    pub fn key_if_encoded(
        &mut self,
        pane: PaneId,
        code: &str,
        key: &str,
        mods: u8,
        action: KeyAction,
    ) -> bool {
        if self.read_only {
            return false;
        }
        let Some(ev) = keys::key_event(code, key, mods, action) else {
            return false;
        };
        let Some(p) = self.panes.get_mut(&pane) else {
            return false;
        };
        if p.term.is_copy_mode()
            || !p
                .term
                .mode()
                .intersects(thurm_term::TermMode::KITTY_KEYBOARD_PROTOCOL)
        {
            return false;
        }
        let bytes = p.term.key(&ev);
        if bytes.is_empty() {
            return false;
        }
        self.notify(Request::Input { pane, data: bytes });
        self.frame_event(pane);
        true
    }

    /// Text the browser's input produced (IME commits, dead keys, a layout's composed
    /// characters).
    pub fn text(&mut self, pane: PaneId, text: &str) {
        if self.read_only || text.is_empty() {
            return;
        }
        if let Some(p) = self.panes.get_mut(&pane) {
            if p.term.is_copy_mode() {
                return;
            }
            p.term.scroll(ScrollCmd::Bottom);
            p.term.clear_selection();
            self.frame_event(pane);
        }
        self.notify(Request::Input {
            pane,
            data: text.as_bytes().to_vec(),
        });
    }

    pub fn paste(&mut self, pane: PaneId, text: &str) {
        if self.read_only {
            return;
        }
        if let Some(p) = self.panes.get_mut(&pane) {
            p.term.scroll(ScrollCmd::Bottom);
            p.term.clear_selection();
            self.frame_event(pane);
        }
        self.notify(Request::Paste {
            pane,
            text: text.to_owned(),
        });
    }

    /// A mouse press, release or move over a cell. Selects locally, or reports to a program
    /// that asked for the mouse.
    #[allow(clippy::too_many_arguments)]
    pub fn mouse(
        &mut self,
        pane: PaneId,
        kind: u8,
        button: u8,
        mods: u8,
        clicks: u8,
        col: u16,
        row: u16,
        right_half: bool,
        x: u32,
        y: u32,
    ) {
        let ev = MouseEvent {
            kind: match kind {
                0 => MouseKind::Press,
                1 => MouseKind::Release,
                _ => MouseKind::Move,
            },
            button: match button {
                0 => MouseButton::Left,
                1 => MouseButton::Middle,
                2 => MouseButton::Right,
                3 => MouseButton::Back,
                4 => MouseButton::Forward,
                _ => MouseButton::None,
            },
            col,
            row,
            right_half,
            mods: if self.read_only {
                mods | thurm_proto::mods::SHIFT
            } else {
                mods
            },
            clicks: clicks.max(1),
            x,
            y,
        };
        let Some(p) = self.panes.get_mut(&pane) else {
            if !self.read_only {
                self.notify(Request::Mouse { pane, event: ev });
            }
            return;
        };
        let (outcome, bytes) = p.term.mouse(&ev);
        if !matches!(outcome, MouseOutcome::None) {
            self.frame_event(pane);
        }
        if !bytes.is_empty() && !self.read_only {
            self.notify(Request::Input { pane, data: bytes });
        }
    }

    /// Wheel lines (> 0: up) over a cell: the local viewport, or the program's.
    pub fn wheel(&mut self, pane: PaneId, lines: i32, col: u16, row: u16, mods: u8) {
        if lines == 0 {
            return;
        }
        let Some(p) = self.panes.get_mut(&pane) else {
            if !self.read_only {
                self.notify(Request::Wheel {
                    pane,
                    lines,
                    col,
                    row,
                    mods,
                });
            }
            return;
        };
        let effective_mods = if self.read_only {
            mods | thurm_proto::mods::SHIFT
        } else {
            mods
        };
        let bytes = p.term.wheel(lines, col, row, effective_mods);
        if bytes.is_empty() {
            self.frame_event(pane);
        } else if !self.read_only {
            self.notify(Request::Input { pane, data: bytes });
        }
    }

    /// The local copy's selection, for the clipboard.
    pub fn selection_text(&self, pane: PaneId) -> String {
        self.panes
            .get(&pane)
            .map(|p| p.term.selection_text())
            .unwrap_or_default()
    }

    /// What changed in `pane` since its last draw; `None` while it holds its frame (a
    /// synchronized update, a resize waiting for the shell's redraw).
    pub fn draw(&mut self, pane: PaneId) -> Option<Draw> {
        let p = self.panes.get_mut(&pane)?;
        // A key or focus asks for a frame too; a synchronized update still shows nothing new
        // until it ends or `tick` times it out.
        if p.term.in_sync() {
            return None;
        }
        if let Some(snap) = p.term.snapshot(pane, &mut p.view) {
            p.grid.apply(snap.frame);
        }
        let mut draw = p.grid.take_draw();
        draw.meta.attach_rev = p.attach_rev;
        draw.meta.flow_generation = p.term.flow_generation();
        (!draw.dirty.is_empty() || draw.meta.cols > 0).then_some(draw)
    }

    /// Plain-text fallback flow cards for `pane` (empty when none or on the alternate screen).
    pub fn flow_cards(&self, pane: PaneId) -> Vec<thurm_term::PlainFlowCardView> {
        self.panes
            .get(&pane)
            .map(|p| p.term.plain_flow_cards())
            .unwrap_or_default()
    }

    /// JSON object `{ live_seqs, cards }` for `pane`, or `None` when no cards are live or on the
    /// alternate screen. Offscreen card text is never cloned or serialized.
    pub fn flow_cards_json(&self, pane: PaneId) -> Option<String> {
        let p = self.panes.get(&pane)?;
        let (live_seqs, visible) = p.term.plain_flow_cards_viewport();
        if live_seqs.is_empty() {
            return None;
        }
        let cards: Vec<serde_json::Value> = visible
            .into_iter()
            .map(|c| {
                json!({
                    "seq": c.seq,
                    "abs_row": c.abs_row,
                    "viewport_row": c.viewport_row,
                    "text": c.text,
                })
            })
            .collect();
        Some(
            json!({
                "live_seqs": live_seqs,
                "cards": cards,
            })
            .to_string(),
        )
    }

    /// Repaint everything on the next draw (a new canvas or font).
    pub fn invalidate(&mut self, pane: PaneId) {
        if let Some(p) = self.panes.get_mut(&pane) {
            p.view.invalidate();
            p.grid.invalidate();
        }
    }

    /// Milliseconds until [`Session::tick`] has something to do.
    pub fn next_deadline_ms(&self) -> f64 {
        let now = Instant::now();
        let mut next = self.last_sent + PING_EVERY;
        for p in self.panes.values() {
            if let Some(d) = p.term.sync_deadline() {
                next = next.min(d);
            }
        }
        next.saturating_duration_since(now).as_secs_f64() * 1000.0
    }

    /// Keeps the connection alive and ends synchronized updates that timed out.
    pub fn tick(&mut self) {
        let now = Instant::now();
        if now >= self.last_sent + PING_EVERY {
            self.notify(Request::Ping);
        }
        let mut flushed = Vec::new();
        for (&pane, p) in &mut self.panes {
            if p.term.sync_deadline().is_some_and(|d| d <= now) {
                p.term.flush_sync();
                p.drain();
                flushed.push(pane);
            }
        }
        for pane in flushed {
            self.frame_event(pane);
        }
    }
}

#[cfg(target_arch = "wasm32")]
fn format_flow_card_plain(payload: &[u8]) -> Option<Vec<u8>> {
    if payload.len() > thurm_proto::ext::FLOW_MAX_APC_BYTES {
        return None;
    }
    let raw = std::str::from_utf8(payload).ok()?;
    let out = crate::wasm::format_flow_card_plain_js(raw);
    (!out.is_empty()).then(|| out.into_bytes())
}

#[cfg(not(target_arch = "wasm32"))]
fn push_safe_flow_text(out: &mut String, s: &str, max_bytes: usize) {
    let start = out.len();
    for ch in s.chars() {
        let mapped = match ch {
            '\r' => continue,
            '\n' | '\t' => ' ',
            c => c,
        };
        if thurm_proto::ext::is_forbidden_flow_scalar(mapped, false) {
            continue;
        }
        if out.len() - start + mapped.len_utf8() > max_bytes {
            break;
        }
        out.push(mapped);
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn format_flow_node_plain(
    node: &serde_json::Value,
    depth: usize,
    budget: &mut usize,
    out: &mut String,
) {
    if depth > thurm_proto::ext::WIDGET_MAX_DEPTH || *budget == 0 {
        return;
    }
    *budget -= 1;
    let Some(kind) = node.get("kind").and_then(serde_json::Value::as_str) else {
        return;
    };
    let line = |out: &mut String, s: &str, max_bytes: usize| {
        push_safe_flow_text(out, s, max_bytes);
        out.push('\n');
    };
    match kind {
        "text" | "markdown" => {
            if let Some(t) = node.get("text").and_then(serde_json::Value::as_str) {
                for l in t.split('\n') {
                    line(out, l.trim_end_matches('\r'), 4096);
                }
            }
        }
        "code" => {
            if let Some(t) = node.get("text").and_then(serde_json::Value::as_str) {
                for l in t.split('\n') {
                    line(out, l.trim_end_matches('\r'), thurm_proto::ext::WIDGET_MAX_CODE_BYTES);
                }
            }
        }
        "diff" => {
            if let Some(t) = node.get("text").and_then(serde_json::Value::as_str) {
                for l in t.split('\n') {
                    line(out, l.trim_end_matches('\r'), thurm_proto::ext::WIDGET_MAX_DIFF_BYTES);
                }
            }
        }
        "key_value" => {
            let k = node.get("key").and_then(serde_json::Value::as_str).unwrap_or("");
            let v = node.get("value").and_then(serde_json::Value::as_str).unwrap_or("");
            push_safe_flow_text(out, k, 256);
            out.push_str(": ");
            push_safe_flow_text(out, v, 1024);
            out.push('\n');
        }
        "badge" => {
            if let Some(t) = node.get("text").and_then(serde_json::Value::as_str) {
                out.push('[');
                push_safe_flow_text(out, t, 256);
                out.push_str("]\n");
            }
        }
        "button" => {
            if let Some(t) = node.get("label").and_then(serde_json::Value::as_str) {
                out.push('[');
                push_safe_flow_text(out, t, 256);
                out.push_str("]\n");
            }
        }
        "progress" => {
            let label = node.get("label").and_then(serde_json::Value::as_str).unwrap_or("Progress");
            let raw_val = node.get("value").and_then(serde_json::Value::as_f64).unwrap_or(0.0);
            let val = if raw_val.is_finite() { raw_val } else { 0.0 };
            let max = node
                .get("max")
                .and_then(serde_json::Value::as_f64)
                .filter(|m| m.is_finite() && *m > 0.0)
                .unwrap_or(1.0);
            let pct = ((val / max).clamp(0.0, 1.0) * 100.0).round() as u32;
            push_safe_flow_text(out, label, 256);
            out.push_str(&format!(": {pct}%\n"));
        }
        "list" => {
            if let Some(t) = node.get("title").and_then(serde_json::Value::as_str) {
                line(out, t, 256);
            }
            let items = node.get("items").and_then(serde_json::Value::as_array);
            let has_items = items.is_some_and(|a| !a.is_empty());
            if !has_items {
                if let Some(empty) = node.get("empty_text").and_then(serde_json::Value::as_str)
                    && !empty.is_empty()
                {
                    line(out, empty, 256);
                }
            } else if let Some(items) = items {
                for item in items.iter().take(64) {
                    if *budget == 0 {
                        break;
                    }
                    *budget -= 1;
                    let t = item.get("title").and_then(serde_json::Value::as_str).unwrap_or("");
                    out.push_str("- ");
                    line(out, t, 256);
                }
            }
        }
        "table" => {
            if let Some(cols) = node.get("columns").and_then(serde_json::Value::as_array) {
                for (i, c) in cols.iter().take(16).enumerate() {
                    if i > 0 {
                        out.push_str("  ");
                    }
                    push_safe_flow_text(
                        out,
                        c.get("label").and_then(serde_json::Value::as_str).unwrap_or(""),
                        128,
                    );
                }
                out.push('\n');
            }
            if let Some(rows) = node.get("rows").and_then(serde_json::Value::as_array) {
                for r in rows.iter().take(128) {
                    if let Some(cells) = r.get("cells").and_then(serde_json::Value::as_array) {
                        for (i, c) in cells.iter().take(16).enumerate() {
                            if i > 0 {
                                out.push_str("  ");
                            }
                            push_safe_flow_text(out, c.as_str().unwrap_or(""), 256);
                        }
                        out.push('\n');
                    }
                }
            }
        }
        "stats" => {
            if let Some(items) = node.get("items").and_then(serde_json::Value::as_array) {
                for item in items.iter().take(16) {
                    let l = item.get("label").and_then(serde_json::Value::as_str).unwrap_or("");
                    let v = item.get("value").and_then(serde_json::Value::as_str).unwrap_or("");
                    push_safe_flow_text(out, l, 128);
                    out.push_str(": ");
                    push_safe_flow_text(out, v, 128);
                    out.push('\n');
                }
            }
        }
        "section" | "row" => {
            if let Some(t) = node.get("title").and_then(serde_json::Value::as_str) {
                line(out, t, 256);
            }
            if let Some(children) = node.get("children").and_then(serde_json::Value::as_array) {
                for child in children {
                    format_flow_node_plain(child, depth + 1, budget, out);
                }
            }
        }
        _ => {}
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn format_flow_card_plain(payload: &[u8]) -> Option<Vec<u8>> {
    if payload.len() > thurm_proto::ext::FLOW_MAX_APC_BYTES {
        return None;
    }
    let val: serde_json::Value = serde_json::from_slice(payload).ok()?;
    if val.get("v").and_then(serde_json::Value::as_u64)
        != Some(thurm_proto::ext::FLOW_APC_VERSION as u64)
    {
        return None;
    }
    let nodes = val.get("nodes").and_then(serde_json::Value::as_array)?;
    if nodes.is_empty() {
        return None;
    }
    let mut out = String::new();
    if let Some(title) = val.get("title").and_then(serde_json::Value::as_str) {
        push_safe_flow_text(&mut out, title, thurm_proto::ext::WIDGET_MAX_TITLE_BYTES);
        out.push('\n');
    }
    let mut budget = thurm_proto::ext::FLOW_MAX_NODES;
    for node in nodes {
        format_flow_node_plain(node, 1, &mut budget, &mut out);
        if out.len() > thurm_proto::ext::FLOW_MAX_APC_BYTES {
            out.truncate(out.floor_char_boundary(thurm_proto::ext::FLOW_MAX_APC_BYTES));
            break;
        }
    }
    (!out.is_empty()).then(|| out.into_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use thurm_proto::{CAPABILITIES, Key, NamedKey};

    fn size() -> PaneSize {
        PaneSize {
            cols: 20,
            rows: 4,
            cell_width: 8,
            cell_height: 16,
        }
    }

    fn server(msg: &ServerMessage) -> Vec<u8> {
        codec::encode(msg).unwrap()
    }

    fn sent(s: &mut Session) -> Vec<Envelope> {
        let bytes = s.take_outgoing();
        let mut r = bytes.as_slice();
        let mut out = Vec::new();
        while let Some(env) = codec::read_message::<_, Envelope>(&mut r).unwrap() {
            out.push(env);
        }
        out
    }

    fn hello_ok(s: &mut Session) {
        let caps = CAPABILITIES.iter().map(|c| (*c).to_owned()).collect();
        s.receive(&server(&ServerMessage::Response {
            id: s.hello_id,
            result: Ok(Response::Hello {
                version: PROTOCOL_VERSION,
                daemon_pid: 1,
                restored: false,
                build: "test".into(),
                capabilities: caps,
            }),
        }))
        .unwrap();
    }

    fn attach(s: &mut Session, pane: PaneId, state: &[u8]) {
        s.receive(&server(&ServerMessage::Event(Event::Attach {
            pane,
            size: size(),
            state: state.to_vec(),
        })))
        .unwrap();
    }

    fn screen(s: &mut Session, pane: PaneId) -> Vec<String> {
        let p = s.panes.get_mut(&pane).unwrap();
        p.grid.invalidate();
        let d = s.draw(pane).unwrap();
        d.cells
            .chunks(20 * crate::grid::CELL_WORDS)
            .map(|row| {
                row.chunks(crate::grid::CELL_WORDS)
                    .map(|c| char::from_u32(c[0]).filter(|&c| c != '\0').unwrap_or(' '))
                    .collect::<String>()
                    .trim_end()
                    .to_owned()
            })
            .collect()
    }

    #[test]
    fn says_hello_as_a_mobile_client() {
        let mut s = Session::new(true);
        let out = sent(&mut s);
        assert_eq!(out.len(), 1);
        match &out[0].request {
            Request::Hello {
                client,
                version,
                ui,
                capabilities,
            } => {
                assert_eq!(
                    (client.as_str(), *version, *ui),
                    (CLIENT, PROTOCOL_VERSION, false)
                );
                assert_eq!(
                    capabilities,
                    &[
                        CAP_MOBILE.to_owned(),
                        CAP_DEFLATE.to_owned(),
                        thurm_proto::CAP_DEFLATE_V2.to_owned(),
                        thurm_proto::CAP_TODO.to_owned(),
                        CAP_DELTA_ATTACH.to_owned(),
                        thurm_proto::CAP_AGENT_STREAM.to_owned(),
                        thurm_proto::CAP_AGENT_MEDIA.to_owned(),
                        thurm_proto::CAP_PENDING_PROMPT.to_owned(),
                        thurm_proto::CAP_EXT.to_owned(),
                        thurm_proto::CAP_WIDGET_ACTIONS.to_owned(),
                        thurm_proto::CAP_PLUGIN_BLOCK_LAYOUT.to_owned(),
                        CAP_SHARE.to_owned(),
                        CAP_PRESENCE.to_owned(),
                        CAP_LAYOUT_SYNC.to_owned(),
                        CAP_UNDO_CLOSE.to_owned(),
                        CAP_IDEMPOTENCY.to_owned(),
                    ]
                );
            }
            other => panic!("{other:?}"),
        }
        hello_ok(&mut s);
        let ev = s.take_events();
        assert_eq!(ev[0]["kind"], "hello");
        assert_eq!(ev[0]["compatible"], true);
    }

    #[test]
    fn a_daemon_without_active_size_is_incompatible() {
        let mut s = Session::new(true);
        s.receive(&server(&ServerMessage::Response {
            id: s.hello_id,
            result: Ok(Response::Hello {
                version: PROTOCOL_VERSION,
                daemon_pid: 1,
                restored: false,
                build: "old".into(),
                capabilities: vec![],
            }),
        }))
        .unwrap();
        assert_eq!(s.take_events()[0]["compatible"], false);
    }

    #[test]
    fn frames_split_anywhere() {
        let mut stream = Vec::new();
        for pane in 1..=3 {
            stream.extend(server(&ServerMessage::Event(Event::Bell { pane })));
        }
        stream.extend(server(&ServerMessage::Response {
            id: 9,
            result: Ok(Response::Text("x".repeat(70_000))),
        }));
        for chunk in [1, 2, 3, 7, 64, 65_536, stream.len()] {
            let mut s = Session::new(true);
            for part in stream.chunks(chunk) {
                s.receive(part).unwrap();
            }
            let ev = s.take_events();
            assert_eq!(ev.len(), 4, "chunk {chunk}");
            assert_eq!(ev[2]["event"]["Bell"]["pane"], 3);
            assert_eq!(ev[3]["id"], 9);
            assert_eq!(ev[3]["ok"]["Text"].as_str().unwrap().len(), 70_000);
            assert!(s.inbuf.is_empty());
        }
    }

    #[test]
    fn unknown_messages_are_skipped_or_fail_their_request() {
        let mut s = Session::new(true);
        // An event variant from a newer daemon, then a response this build can't decode.
        let mut stream = Vec::new();
        for payload in [vec![1u8, 200, 1, 0], vec![0, 5, 0, 0xE7, 0x07]] {
            stream.extend((payload.len() as u32).to_le_bytes());
            stream.extend(payload);
        }
        stream.extend(server(&ServerMessage::Event(Event::Bell { pane: 2 })));
        s.receive(&stream).unwrap();
        let ev = s.take_events();
        assert_eq!(ev.len(), 2);
        assert_eq!(ev[0]["kind"], "response");
        assert_eq!(ev[0]["id"], 5);
        assert!(ev[0]["error"].is_string());
        assert_eq!(ev[1]["event"]["Bell"]["pane"], 2);
    }

    #[test]
    fn requests_get_ids_and_answers() {
        let mut s = Session::new(true);
        sent(&mut s);
        let id = s.request(Request::ListPanes);
        assert!(
            matches!(sent(&mut s)[0], Envelope { id: i, request: Request::ListPanes } if i == id)
        );
        s.receive(&server(&ServerMessage::Response {
            id,
            result: Err("nope".into()),
        }))
        .unwrap();
        let ev = s.take_events();
        assert_eq!(
            (ev[0]["id"].as_u64(), ev[0]["error"].as_str()),
            (Some(id), Some("nope"))
        );
    }

    #[test]
    fn attach_replays_and_output_follows() {
        let mut s = Session::new(true);
        hello_ok(&mut s);
        attach(&mut s, 4, b"hello\r\n");
        s.receive(&server(&ServerMessage::Event(Event::Output {
            pane: 4,
            data: b"world".to_vec(),
        })))
        .unwrap();
        let kinds: Vec<_> = s
            .take_events()
            .into_iter()
            .map(|e| e["kind"].clone())
            .collect();
        assert_eq!(kinds, ["hello", "frame"]);
        assert_eq!(screen(&mut s, 4), ["hello", "world", "", ""]);
        // A second Attach (the daemon resynced a client that fell behind) starts over.
        attach(&mut s, 4, b"again");
        assert_eq!(screen(&mut s, 4), ["again", "", "", ""]);
    }

    #[test]
    fn frame_events_coalesce_per_pane_until_drained() {
        let mut s = Session::new(true);
        hello_ok(&mut s);
        attach(&mut s, 4, b"a");
        attach(&mut s, 9, b"b");
        s.take_events();

        for i in 0..50 {
            s.receive(&server(&ServerMessage::Event(Event::Output {
                pane: 4,
                data: format!("line {i}\r\n").into_bytes(),
            })))
            .unwrap();
        }
        s.receive(&server(&ServerMessage::Event(Event::Output {
            pane: 9,
            data: b"other".to_vec(),
        })))
        .unwrap();

        let frames: Vec<u64> = s
            .take_events()
            .into_iter()
            .filter(|e| e["kind"] == "frame")
            .map(|e| e["pane"].as_u64().unwrap())
            .collect();
        assert_eq!(frames, [4, 9]);

        // After draining, the next output emits a fresh frame event.
        s.receive(&server(&ServerMessage::Event(Event::Output {
            pane: 4,
            data: b"more".to_vec(),
        })))
        .unwrap();
        let next_frames: Vec<u64> = s
            .take_events()
            .into_iter()
            .filter(|e| e["kind"] == "frame")
            .map(|e| e["pane"].as_u64().unwrap())
            .collect();
        assert_eq!(next_frames, [4]);
    }

    #[test]
    fn deflated_output_is_unwrapped() {
        let mut s = Session::new(true);
        hello_ok(&mut s);
        attach(&mut s, 4, b"hello\r\n");
        let output = ServerMessage::Event(Event::Output {
            pane: 4,
            data: b"world\r\n".repeat(2048),
        });
        s.receive(&codec::encode_frame(&output, true).unwrap())
            .unwrap();
        let kinds: Vec<_> = s
            .take_events()
            .into_iter()
            .map(|e| e["kind"].clone())
            .collect();
        assert_eq!(kinds, ["hello", "frame"]);
        // The output scrolled the attach's line off the top: what's left is the output.
        assert_eq!(screen(&mut s, 4)[0], "world");
    }

    #[test]
    fn keys_are_encoded_locally_once_attached() {
        let mut s = Session::new(true);
        sent(&mut s);
        // Not attached: the daemon encodes.
        assert!(matches!(
            s.key(1, "ArrowUp", "ArrowUp", 0, KeyAction::Press),
            KeyResult::Sent
        ));
        match &sent(&mut s)[0].request {
            Request::Key { pane: 1, key } => assert_eq!(key.key, Key::Named(NamedKey::Up)),
            other => panic!("{other:?}"),
        }
        attach(&mut s, 1, b"\x1b[?1h");
        s.key(1, "ArrowUp", "ArrowUp", 0, KeyAction::Press);
        match &sent(&mut s)[0].request {
            Request::Input { pane: 1, data } => assert_eq!(data, b"\x1bOA"),
            other => panic!("{other:?}"),
        }
        assert!(matches!(
            s.key(1, "KeyE", "Dead", 0, KeyAction::Press),
            KeyResult::Ignored
        ));
        assert!(sent(&mut s).is_empty());
    }

    #[test]
    fn key_if_encoded_distinguishes_legacy_and_kitty_super_c() {
        let mut s = Session::new(true);
        sent(&mut s);

        assert!(!s.key_if_encoded(1, "KeyC", "c", thurm_proto::mods::SUPER, KeyAction::Press));
        assert!(sent(&mut s).is_empty());

        attach(&mut s, 1, b"shell$ ");
        assert!(!s.key_if_encoded(1, "KeyC", "c", thurm_proto::mods::SUPER, KeyAction::Press));
        assert!(!s.key_if_encoded(
            1,
            "ArrowLeft",
            "ArrowLeft",
            thurm_proto::mods::SUPER,
            KeyAction::Press
        ));
        assert!(sent(&mut s).is_empty());

        assert!(matches!(
            s.key(
                1,
                "ArrowLeft",
                "ArrowLeft",
                thurm_proto::mods::SUPER,
                KeyAction::Press
            ),
            KeyResult::Sent
        ));
        match &sent(&mut s)[0].request {
            Request::Input { pane: 1, data } => assert_eq!(data, b"\x1b[1;9D"),
            other => panic!("{other:?}"),
        }

        attach(&mut s, 2, b"\x1b[>5u");
        assert!(s.key_if_encoded(2, "KeyC", "c", thurm_proto::mods::SUPER, KeyAction::Press));
        match &sent(&mut s)[0].request {
            Request::Input { pane: 2, data } => assert_eq!(data, b"\x1b[99;9u"),
            other => panic!("{other:?}"),
        }
        assert!(s.key_if_encoded(
            2,
            "ArrowLeft",
            "ArrowLeft",
            thurm_proto::mods::SUPER,
            KeyAction::Press
        ));
        match &sent(&mut s)[0].request {
            Request::Input { pane: 2, data } => assert_eq!(data, b"\x1b[1;9D"),
            other => panic!("{other:?}"),
        }

        s.set_read_only(true);
        assert!(!s.key_if_encoded(2, "KeyC", "c", thurm_proto::mods::SUPER, KeyAction::Press));
        assert!(sent(&mut s).is_empty());
    }

    #[test]
    fn text_paste_and_focus() {
        let mut s = Session::new(true);
        sent(&mut s);
        s.text(1, "é");
        s.paste(1, "a\nb");
        s.focus(1, true);
        let reqs: Vec<_> = sent(&mut s).into_iter().map(|e| e.request).collect();
        assert!(matches!(&reqs[0], Request::Input { data, .. } if data == "é".as_bytes()));
        assert!(matches!(&reqs[1], Request::Paste { text, .. } if text == "a\nb"));
        assert!(matches!(
            reqs[2],
            Request::Focus {
                pane: 1,
                focused: true
            }
        ));
    }

    #[test]
    fn wheel_scrolls_the_local_copy() {
        let mut s = Session::new(true);
        hello_ok(&mut s);
        let lines: String = (0..10).map(|i| format!("line{i}\r\n")).collect();
        attach(&mut s, 1, lines.as_bytes());
        sent(&mut s);
        s.wheel(1, 3, 0, 0, 0);
        assert!(sent(&mut s).is_empty(), "scrolled locally");
        assert_eq!(screen(&mut s, 1)[0], "line4");
        // In the alternate screen the wheel is arrow keys for the program.
        s.receive(&server(&ServerMessage::Event(Event::Output {
            pane: 1,
            data: b"\x1b[?1049h".to_vec(),
        })))
        .unwrap();
        s.wheel(1, 1, 0, 0, 0);
        assert!(matches!(&sent(&mut s)[0].request, Request::Input { .. }));
    }

    #[test]
    fn selection_by_mouse() {
        let mut s = Session::new(true);
        attach(&mut s, 1, b"hello world");
        // Double-click on "world" selects the word.
        s.mouse(1, 0, 0, 0, 2, 7, 0, false, 60, 8);
        s.mouse(1, 1, 0, 0, 2, 7, 0, false, 60, 8);
        assert_eq!(s.selection_text(1), "world");
    }

    #[test]
    fn paste_and_text_clear_the_local_selection() {
        let mut s = Session::new(true);
        attach(&mut s, 1, b"hello world");
        s.mouse(1, 0, 0, 0, 2, 7, 0, false, 60, 8);
        s.mouse(1, 1, 0, 0, 2, 7, 0, false, 60, 8);
        assert_eq!(s.selection_text(1), "world");
        s.paste(1, "x");
        assert_eq!(s.selection_text(1), "");

        s.mouse(1, 0, 0, 0, 2, 7, 0, false, 60, 8);
        s.mouse(1, 1, 0, 0, 2, 7, 0, false, 60, 8);
        assert_eq!(s.selection_text(1), "world");
        s.text(1, "é");
        assert_eq!(s.selection_text(1), "");
    }

    #[test]
    fn pings_when_quiet() {
        let mut s = Session::new(true);
        sent(&mut s);
        assert!(s.next_deadline_ms() > 14_000.0);
        s.last_sent -= PING_EVERY;
        assert!(s.next_deadline_ms() < 1.0);
        s.tick();
        assert!(matches!(sent(&mut s)[0].request, Request::Ping));
    }

    #[test]
    fn synchronized_updates_hold_the_frame_until_they_end_or_time_out() {
        let mut s = Session::new(true);
        attach(&mut s, 1, b"");
        s.receive(&server(&ServerMessage::Event(Event::Output {
            pane: 1,
            data: b"\x1b[?2026hpartial".to_vec(),
        })))
        .unwrap();
        assert!(s.next_deadline_ms() <= 150.0);
        let frames = |s: &mut Session| {
            s.take_events()
                .iter()
                .filter(|e| e["kind"] == "frame")
                .count()
        };
        assert_eq!(frames(&mut s), 1, "only the attach's");
        // A key during the update asks for a frame, but nothing partial is drawn.
        s.key(1, "KeyA", "a", 0, KeyAction::Press);
        assert!(s.draw(1).is_none());
        s.take_events();
        std::thread::sleep(Duration::from_millis(160));
        s.tick();
        assert_eq!(frames(&mut s), 1);
        assert_eq!(screen(&mut s, 1)[0], "partial");
        // Ended by the program: drawn at once.
        s.receive(&server(&ServerMessage::Event(Event::Output {
            pane: 1,
            data: b"\x1b[?2026h!\x1b[?2026l".to_vec(),
        })))
        .unwrap();
        assert_eq!(frames(&mut s), 1);
    }

    #[test]
    fn attach_chunk_reassembly_handles_valid_invalid_and_cleanup() {
        let mut s = Session::new(true);
        let size = PaneSize {
            cols: 80,
            rows: 24,
            cell_width: 8,
            cell_height: 16,
        };
        s.receive(&server(&ServerMessage::Event(Event::AttachChunk {
            pane: 1,
            size,
            seq: 0,
            total: 2,
            data: b"abc ".to_vec(),
        })))
        .unwrap();
        assert!(!s.panes.contains_key(&1));
        s.receive(&server(&ServerMessage::Event(Event::AttachChunk {
            pane: 1,
            size,
            seq: 1,
            total: 2,
            data: b"def".to_vec(),
        })))
        .unwrap();
        assert_eq!(screen(&mut s, 1)[0], "abc def");

        // Out-of-order chunk clears pending entry.
        s.receive(&server(&ServerMessage::Event(Event::AttachChunk {
            pane: 2,
            size,
            seq: 0,
            total: 3,
            data: b"0".to_vec(),
        })))
        .unwrap();
        s.receive(&server(&ServerMessage::Event(Event::AttachChunk {
            pane: 2,
            size,
            seq: 2,
            total: 3,
            data: b"2".to_vec(),
        })))
        .unwrap();
        assert!(!s.pending_attach_chunks.contains_key(&2));
        assert!(!s.panes.contains_key(&2));

        // Unsubscribe clears partial chunks.
        s.receive(&server(&ServerMessage::Event(Event::AttachChunk {
            pane: 3,
            size,
            seq: 0,
            total: 2,
            data: b"partial".to_vec(),
        })))
        .unwrap();
        assert!(s.pending_attach_chunks.contains_key(&3));
        s.unsubscribe(3);
        assert!(!s.pending_attach_chunks.contains_key(&3));
    }

    #[test]
    fn event_dropped_is_forwarded_to_page_events() {
        let mut s = Session::new(true);
        let _ = s.take_outgoing();
        s.receive(&server(&ServerMessage::Event(Event::EventDropped {
            count: 9,
        })))
        .unwrap();
        let events = s.take_events();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["kind"], "event");
        assert_eq!(events[0]["event"]["EventDropped"]["count"], 9);
    }

    #[test]
    fn delta_attach_tracks_sequences_and_resumes_via_subscribe_since() {
        let mut s = Session::new(true);
        hello_ok(&mut s);
        assert!(s.daemon_delta_attach);
        sent(&mut s);
        s.take_events();

        attach(&mut s, 1, b"hello\r\n");
        // Empty anchor right after Attach establishes seq = 100.
        s.receive(&server(&ServerMessage::Event(Event::AttachDelta {
            pane: 1,
            seq: 100,
            data: Vec::new(),
        })))
        .unwrap();
        assert_eq!(s.panes.get(&1).unwrap().seq, Some(100));

        // Output (5 bytes) advances seq to 105; Resized advances seq to 106.
        s.receive(&server(&ServerMessage::Event(Event::Output {
            pane: 1,
            data: b"world".to_vec(),
        })))
        .unwrap();
        s.receive(&server(&ServerMessage::Event(Event::Resized {
            pane: 1,
            size: size(),
        })))
        .unwrap();
        assert_eq!(s.panes.get(&1).unwrap().seq, Some(106));

        // Unsubscribe retains pane for delta attach; resubscribing sends SubscribeSince(106).
        s.unsubscribe(1);
        assert!(!s.panes.contains_key(&1));
        assert!(s.retained.contains_key(&1));
        let out = sent(&mut s);
        assert!(matches!(out[0].request, Request::Unsubscribe { pane: 1 }));

        s.take_events();
        s.subscribe(1, size());
        let out = sent(&mut s);
        assert!(matches!(
            out[0].request,
            Request::SubscribeSince {
                pane: 1,
                since_seq: 106
            }
        ));
        assert!(matches!(out[1].request, Request::Resize { pane: 1, .. }));

        // Daemon replays missed bytes via AttachDelta(111, "!\r\nok").
        s.receive(&server(&ServerMessage::Event(Event::AttachDelta {
            pane: 1,
            seq: 111,
            data: b"!\r\nok".to_vec(),
        })))
        .unwrap();
        assert!(s.panes.contains_key(&1));
        assert!(!s.retained_pending.contains_key(&1));
        assert_eq!(s.panes.get(&1).unwrap().seq, Some(111));
        assert!(
            s.take_events()
                .iter()
                .any(|e| e["kind"] == "frame" && e["pane"] == 1)
        );
        assert_eq!(screen(&mut s, 1), ["hello", "world!", "ok", ""]);
    }

    #[test]
    fn delta_attach_falls_back_safely_on_mismatch_error_and_eviction() {
        let mut s = Session::new(true);
        hello_ok(&mut s);
        sent(&mut s);

        // 1. Sequence mismatch on retained_pending triggers full Subscribe.
        attach(&mut s, 1, b"first");
        s.receive(&server(&ServerMessage::Event(Event::AttachDelta {
            pane: 1,
            seq: 50,
            data: Vec::new(),
        })))
        .unwrap();
        s.unsubscribe(1);
        sent(&mut s);
        s.subscribe(1, size());
        sent(&mut s);
        s.receive(&server(&ServerMessage::Event(Event::AttachDelta {
            pane: 1,
            seq: 999, // mismatch: expected 50 + 3 = 53
            data: b"abc".to_vec(),
        })))
        .unwrap();
        let out = sent(&mut s);
        assert!(
            out.iter()
                .any(|e| matches!(e.request, Request::Subscribe { pane: 1 }))
        );
        assert!(!s.retained_pending.contains_key(&1));

        // 2. SubscribeSince error response falls back to Subscribe without leaking response to page.
        attach(&mut s, 2, b"two");
        s.receive(&server(&ServerMessage::Event(Event::AttachDelta {
            pane: 2,
            seq: 10,
            data: Vec::new(),
        })))
        .unwrap();
        s.unsubscribe(2);
        sent(&mut s);
        s.take_events();
        s.subscribe(2, size());
        let out = sent(&mut s);
        let sub_id = out[0].id;
        assert!(matches!(
            out[0].request,
            Request::SubscribeSince {
                pane: 2,
                since_seq: 10
            }
        ));
        s.receive(&server(&ServerMessage::Response {
            id: sub_id,
            result: Err("unsupported".into()),
        }))
        .unwrap();
        let evs = s.take_events();
        assert!(!evs.iter().any(|e| e["kind"] == "response"));
        let out = sent(&mut s);
        assert!(
            out.iter()
                .any(|e| matches!(e.request, Request::Subscribe { pane: 2 }))
        );

        // 3. EventDropped clears retained sequences so stale seq is never sent.
        attach(&mut s, 3, b"three");
        s.receive(&server(&ServerMessage::Event(Event::AttachDelta {
            pane: 3,
            seq: 20,
            data: Vec::new(),
        })))
        .unwrap();
        s.receive(&server(&ServerMessage::Event(Event::EventDropped {
            count: 1,
        })))
        .unwrap();
        assert_eq!(s.panes.get(&3).unwrap().seq, None);
        s.unsubscribe(3);
        assert!(!s.retained.contains_key(&3));

        // 4. Daemon without CAP_DELTA_ATTACH uses plain Subscribe.
        let mut legacy = Session::new(true);
        legacy
            .receive(&server(&ServerMessage::Response {
                id: legacy.hello_id,
                result: Ok(Response::Hello {
                    version: PROTOCOL_VERSION,
                    daemon_pid: 1,
                    restored: false,
                    build: "legacy".into(),
                    capabilities: vec!["active-size".into()],
                }),
            }))
            .unwrap();
        sent(&mut legacy);
        attach(&mut legacy, 1, b"legacy");
        legacy.unsubscribe(1);
        assert!(legacy.retained.is_empty());
        sent(&mut legacy);
        legacy.subscribe(1, size());
        assert!(matches!(
            sent(&mut legacy)[0].request,
            Request::Subscribe { pane: 1 }
        ));
    }

    #[test]
    fn retained_panes_are_bounded() {
        let mut s = Session::new(true);
        hello_ok(&mut s);
        for id in 1..=(MAX_RETAINED_PANES as u64 + 4) {
            attach(&mut s, id, b"hi");
            s.receive(&server(&ServerMessage::Event(Event::AttachDelta {
                pane: id,
                seq: 1,
                data: Vec::new(),
            })))
            .unwrap();
            s.unsubscribe(id);
        }
        assert_eq!(s.retained.len(), MAX_RETAINED_PANES);
        assert!(!s.retained.contains_key(&1));
        assert!(s.retained.contains_key(&(MAX_RETAINED_PANES as u64 + 4)));
    }

    #[test]
    fn copy_mode_navigation_visual_search_and_sgr8_blanking() {
        let mut s = Session::new(true);
        hello_ok(&mut s);
        attach(&mut s, 1, b"user \x1b[8mhunter2\x1b[m ok\r\nalpha beta\r\n");
        sent(&mut s);
        s.take_events();

        let snap = s.copy_mode_enter(1).expect("entered copy mode");
        assert_eq!(snap["active"], true);
        assert_eq!(snap["selection_kind"], serde_json::Value::Null);
        assert!(s.take_events().iter().any(|e| e["kind"] == "frame"));

        // Keys while in Copy Mode must NOT forward to PTY.
        assert!(matches!(
            s.key(1, "KeyJ", "j", 0, KeyAction::Press),
            KeyResult::Ignored
        ));
        s.text(1, "abc");
        assert!(sent(&mut s).is_empty());

        // Move to top row, toggle line visual selection (`V`), and yank (`y`) — SGR 8 blanked.
        s.copy_mode_key(1, "KeyG", "g", 0, KeyAction::Press);
        let g2 = s.copy_mode_key(1, "KeyG", "g", 0, KeyAction::Press);
        assert_eq!(g2["snapshot"]["cursor_row"], 0);
        let vis = s.copy_mode_key(1, "KeyV", "V", thurm_proto::mods::SHIFT, KeyAction::Press);
        assert_eq!(vis["snapshot"]["selection_kind"], "line");
        let yanked = s.copy_mode_key(1, "KeyY", "y", 0, KeyAction::Press);
        assert_eq!(yanked["outcome"], "yank");
        assert_eq!(yanked["yanked"], "user         ok");
        assert!(s.copy_mode_state(1).is_none());

        // Search inside Copy Mode ignores concealed SGR 8 text and finds visible text.
        s.copy_mode_enter(1);
        s.copy_mode_key(1, "KeyG", "g", 0, KeyAction::Press);
        s.copy_mode_key(1, "KeyG", "g", 0, KeyAction::Press);
        s.copy_mode_key(1, "Slash", "/", 0, KeyAction::Press);
        let mid = s.copy_mode_text(1, "hunter2");
        assert_eq!(mid["snapshot"]["match_count"], 0);
        assert_eq!(
            s.copy_mode_key(1, "Escape", "Escape", 0, KeyAction::Press)["outcome"],
            "handled"
        );
        s.copy_mode_key(1, "Slash", "/", 0, KeyAction::Press);
        let hit = s.copy_mode_text(1, "beta");
        assert_eq!(hit["snapshot"]["match_count"], 1);
        assert_eq!(
            s.copy_mode_key(1, "Enter", "Enter", 0, KeyAction::Press)["snapshot"]["cursor_row"],
            1
        );
        assert!(s.copy_mode_exit(1));
        assert!(!s.copy_mode_exit(1));
    }

    #[test]
    fn local_search_request_emits_highlights_and_response() {
        let mut s = Session::new(true);
        hello_ok(&mut s);
        attach(&mut s, 1, b"one match\r\ntwo match\r\n");
        sent(&mut s);
        s.take_events();

        let id = s.request(Request::Search {
            pane: 1,
            query: Some("match".into()),
            direction: thurm_proto::SearchDirection::Backward,
        });
        // Answered locally without sending Request::Search to daemon.
        assert!(sent(&mut s).is_empty());
        let evs = s.take_events();
        assert!(evs.iter().any(|e| e["kind"] == "frame" && e["pane"] == 1));
        assert!(evs.iter().any(|e| {
            e["kind"] == "response" && e["id"] == id && e["ok"]["Search"]["found"] == true
        }));

        let p = s.panes.get_mut(&1).unwrap();
        p.grid.invalidate();
        let draw = s.draw(1).unwrap();
        let has_match_flag = draw
            .cells
            .chunks(crate::grid::CELL_WORDS)
            .any(|c| (c[4] as u16) & thurm_proto::cell_flags::SEARCH_MATCH != 0);
        let has_focus_flag = draw
            .cells
            .chunks(crate::grid::CELL_WORDS)
            .any(|c| (c[4] as u16) & thurm_proto::cell_flags::SEARCH_FOCUS != 0);
        assert!(has_match_flag);
        assert!(has_focus_flag);

        // Clearing search clears highlights.
        s.request(Request::Search {
            pane: 1,
            query: None,
            direction: thurm_proto::SearchDirection::Backward,
        });
        let p = s.panes.get_mut(&1).unwrap();
        p.grid.invalidate();
        let cleared = s.draw(1).unwrap();
        assert!(
            !cleared
                .cells
                .chunks(crate::grid::CELL_WORDS)
                .any(|c| (c[4] as u16) & thurm_proto::cell_flags::SEARCH_MATCH != 0)
        );
    }

    #[test]
    fn set_appearance_updates_theme_and_requests_repaint() {
        let mut s = Session::new(true);
        hello_ok(&mut s);
        attach(&mut s, 1, b"hi");
        let dark_bg = s.draw(1).unwrap().meta.colors.background;
        s.take_events();

        s.set_appearance(false);
        let evs = s.take_events();
        assert!(evs.iter().any(|e| e["kind"] == "frame" && e["pane"] == 1));
        let light_bg = s.draw(1).unwrap().meta.colors.background;
        assert_ne!(dark_bg, light_bg);
    }

    #[test]
    fn subscribe_since_pruned_on_unsubscribe_pane_closed_and_attach() {
        let mut s = Session::new(true);
        hello_ok(&mut s);
        sent(&mut s);

        // Helper: attach pane with seq=10, unsubscribe so it's retained, then subscribe() -> SubscribeSince.
        let setup_pending_since = |s: &mut Session, pane: PaneId| -> u64 {
            attach(s, pane, b"data");
            s.receive(&server(&ServerMessage::Event(Event::AttachDelta {
                pane,
                seq: 10,
                data: Vec::new(),
            })))
            .unwrap();
            s.unsubscribe(pane);
            sent(s);
            s.subscribe(pane, size());
            let out = sent(s);
            assert!(matches!(
                out[0].request,
                Request::SubscribeSince {
                    pane: p,
                    since_seq: 10
                } if p == pane
            ));
            out[0].id
        };

        // 1. unsubscribe(pane) while SubscribeSince is pending -> Err response emits no Subscribe.
        let sub_id_1 = setup_pending_since(&mut s, 1);
        s.unsubscribe(1);
        sent(&mut s);
        s.receive(&server(&ServerMessage::Response {
            id: sub_id_1,
            result: Err("unsubscribed".into()),
        }))
        .unwrap();
        assert!(
            !sent(&mut s)
                .iter()
                .any(|e| matches!(e.request, Request::Subscribe { pane: 1 }))
        );

        // 2. Event::PaneClosed while SubscribeSince is pending -> Err response emits no Subscribe.
        let sub_id_2 = setup_pending_since(&mut s, 2);
        s.receive(&server(&ServerMessage::Event(Event::PaneClosed {
            pane: 2,
        })))
        .unwrap();
        s.receive(&server(&ServerMessage::Response {
            id: sub_id_2,
            result: Err("closed".into()),
        }))
        .unwrap();
        assert!(
            !sent(&mut s)
                .iter()
                .any(|e| matches!(e.request, Request::Subscribe { pane: 2 }))
        );

        // 3. apply_attach while SubscribeSince is pending -> Err response emits no Subscribe.
        let sub_id_3 = setup_pending_since(&mut s, 3);
        attach(&mut s, 3, b"fresh");
        assert!(s.pending_subscribe_reqs.is_empty());
        s.receive(&server(&ServerMessage::Response {
            id: sub_id_3,
            result: Err("stale".into()),
        }))
        .unwrap();
        assert!(
            !sent(&mut s)
                .iter()
                .any(|e| matches!(e.request, Request::Subscribe { pane: 3 }))
        );
    }

    #[test]
    fn retained_pane_exits_copy_mode_on_unsubscribe() {
        let mut s = Session::new(true);
        hello_ok(&mut s);
        attach(&mut s, 1, b"hello world\r\n");
        s.receive(&server(&ServerMessage::Event(Event::AttachDelta {
            pane: 1,
            seq: 10,
            data: Vec::new(),
        })))
        .unwrap();
        assert!(s.copy_mode_enter(1).is_some());
        assert!(s.copy_mode_state(1).is_some());

        s.unsubscribe(1);
        sent(&mut s);
        s.subscribe(1, size());
        let out = sent(&mut s);
        assert!(matches!(
            out[0].request,
            Request::SubscribeSince {
                pane: 1,
                since_seq: 10
            }
        ));

        s.receive(&server(&ServerMessage::Event(Event::AttachDelta {
            pane: 1,
            seq: 10,
            data: Vec::new(),
        })))
        .unwrap();
        assert!(s.copy_mode_state(1).is_none());
        assert!(matches!(
            s.key(1, "KeyA", "a", 0, KeyAction::Press),
            KeyResult::Sent
        ));
    }

    #[test]
    fn agent_stream_v1_v2_and_media_chunk_messages_round_trip() {
        use thurm_proto::{
            AgentItem, AgentItemKind, AgentItemV2, AgentMediaChunk, AgentMediaRef,
            AgentStreamDelta, AgentStreamSnapshot, AgentStreamV2Delta, AgentStreamV2Snapshot,
        };

        let mut s = Session::new(true);
        hello_ok(&mut s);
        sent(&mut s);
        s.take_events();

        // Outgoing agent chat requests encode cleanly.
        let sub_v2_id = s.request(Request::SubscribeAgentV2 {
            pane: 7,
            limit: Some(50),
        });
        let sub_v1_id = s.request(Request::SubscribeAgent {
            pane: 7,
            limit: Some(25),
        });
        let page_v2_id = s.request(Request::AgentStreamPageV2 {
            pane: 7,
            before_seq: Some(10),
            limit: Some(20),
        });
        let page_v1_id = s.request(Request::AgentStreamPage {
            pane: 7,
            before_seq: Some(10),
            limit: Some(20),
        });
        let media_id = s.request(Request::ReadAgentMedia {
            pane: 7,
            id: "a".repeat(64),
            offset: 0,
            max_bytes: 262_144,
        });
        let prompt_id = s.request(Request::AgentPrompt {
            pane: 7,
            text: "hello".into(),
            wait: false,
            timeout_ms: 0,
        });
        let int_id = s.request(Request::InterruptAgent { pane: 7 });
        let search_id = s.request(Request::SearchPaths {
            pane: 7,
            query: "src/".into(),
        });
        let unsub_id = s.request(Request::UnsubscribeAgent { pane: 7 });

        let out = sent(&mut s);
        assert_eq!(out.len(), 9);
        assert!(matches!(
            out[0].request,
            Request::SubscribeAgentV2 {
                pane: 7,
                limit: Some(50)
            }
        ));
        assert!(matches!(
            out[1].request,
            Request::SubscribeAgent {
                pane: 7,
                limit: Some(25)
            }
        ));
        assert!(matches!(
            out[2].request,
            Request::AgentStreamPageV2 {
                pane: 7,
                before_seq: Some(10),
                limit: Some(20)
            }
        ));
        assert!(matches!(
            out[3].request,
            Request::AgentStreamPage {
                pane: 7,
                before_seq: Some(10),
                limit: Some(20)
            }
        ));
        assert!(matches!(
            out[4].request,
            Request::ReadAgentMedia {
                pane: 7,
                offset: 0,
                max_bytes: 262_144,
                ..
            }
        ));
        assert!(matches!(out[5].request, Request::AgentPrompt { pane: 7, .. }));
        assert!(matches!(out[6].request, Request::InterruptAgent { pane: 7 }));
        assert!(matches!(out[7].request, Request::SearchPaths { pane: 7, .. }));
        assert!(matches!(
            out[8].request,
            Request::UnsubscribeAgent { pane: 7 }
        ));

        // Incoming V2 snapshot response with inline + path attachments.
        let snap_v2 = AgentStreamV2Snapshot {
            pane: 7,
            supported: true,
            agent_kind: Some("claude".into()),
            session_id: Some("sess-1".into()),
            items: vec![AgentItemV2 {
                seq: 1,
                timestamp_ms: Some(1_700_000_000_000),
                kind: AgentItemKind::User {
                    text: "look at this".into(),
                },
                attachments: vec![
                    AgentMediaRef::Inline {
                        id: "b".repeat(64),
                        mime: "image/png".into(),
                        width: Some(120),
                        height: Some(80),
                        byte_len: 4,
                        alt: Some("shot".into()),
                    },
                    AgentMediaRef::Path {
                        id: "c".repeat(64),
                        path: "/tmp/img.png".into(),
                        cwd: Some("/repo".into()),
                        mime: Some("image/png".into()),
                        alt: None,
                    },
                ],
            }],
            has_more: false,
            total_items: 1,
        };
        s.receive(&server(&ServerMessage::Response {
            id: sub_v2_id,
            result: Ok(Response::AgentStreamV2(snap_v2)),
        }))
        .unwrap();

        // Incoming V1 snapshot response.
        s.receive(&server(&ServerMessage::Response {
            id: sub_v1_id,
            result: Ok(Response::AgentStream(AgentStreamSnapshot {
                pane: 7,
                supported: true,
                agent_kind: Some("claude".into()),
                session_id: Some("sess-1".into()),
                items: vec![AgentItem {
                    seq: 2,
                    timestamp_ms: None,
                    kind: AgentItemKind::Assistant { text: "ok".into() },
                }],
                has_more: false,
                total_items: 2,
            })),
        }))
        .unwrap();

        // Incoming AgentMediaChunk response (compressed via V2 deflate as well).
        let chunk = AgentMediaChunk {
            mime: "image/png".into(),
            data: vec![137, 80, 78, 71],
            total_bytes: 4,
            eof: true,
        };
        s.receive(
            &codec::encode_frame_mode(
                &ServerMessage::Response {
                    id: media_id,
                    result: Ok(Response::AgentMediaChunk(chunk)),
                },
                codec::DeflateMode::V2,
            )
            .unwrap(),
        )
        .unwrap();

        // Incoming V2 and V1 delta events.
        s.receive(&server(&ServerMessage::Event(Event::AgentStreamV2(
            AgentStreamV2Delta {
                pane: 7,
                supported: true,
                agent_kind: Some("claude".into()),
                session_id: Some("sess-1".into()),
                reset: false,
                items: vec![AgentItemV2 {
                    seq: 3,
                    timestamp_ms: None,
                    kind: AgentItemKind::Assistant {
                        text: "done".into(),
                    },
                    attachments: vec![],
                }],
                has_more: false,
                total_items: 3,
            },
        ))))
        .unwrap();
        s.receive(&server(&ServerMessage::Event(Event::AgentStream(
            AgentStreamDelta {
                pane: 7,
                supported: true,
                agent_kind: Some("claude".into()),
                session_id: Some("sess-1".into()),
                reset: false,
                items: vec![AgentItem {
                    seq: 4,
                    timestamp_ms: None,
                    kind: AgentItemKind::Notice {
                        text: "finished".into(),
                        is_error: false,
                    },
                }],
                has_more: false,
                total_items: 4,
            },
        ))))
        .unwrap();

        // Quiet unused ids warning.
        let _ = (page_v2_id, page_v1_id, prompt_id, int_id, search_id, unsub_id);

        let evs = s.take_events();
        assert_eq!(evs.len(), 5);
        assert_eq!(evs[0]["kind"], "response");
        assert_eq!(evs[0]["id"], sub_v2_id);
        assert_eq!(evs[0]["ok"]["AgentStreamV2"]["pane"], 7);
        assert_eq!(
            evs[0]["ok"]["AgentStreamV2"]["items"][0]["attachments"][0]["Inline"]["mime"],
            "image/png"
        );
        assert_eq!(
            evs[0]["ok"]["AgentStreamV2"]["items"][0]["attachments"][1]["Path"]["path"],
            "/tmp/img.png"
        );
        assert_eq!(evs[1]["kind"], "response");
        assert_eq!(evs[1]["id"], sub_v1_id);
        assert_eq!(evs[1]["ok"]["AgentStream"]["items"][0]["seq"], 2);
        assert_eq!(evs[2]["kind"], "response");
        assert_eq!(evs[2]["id"], media_id);
        assert_eq!(evs[2]["ok"]["AgentMediaChunk"]["mime"], "image/png");
        assert_eq!(
            evs[2]["ok"]["AgentMediaChunk"]["data"],
            serde_json::json!([137, 80, 78, 71])
        );
        assert_eq!(evs[2]["ok"]["AgentMediaChunk"]["eof"], true);
        assert_eq!(evs[3]["kind"], "event");
        assert_eq!(evs[3]["event"]["AgentStreamV2"]["pane"], 7);
        assert_eq!(evs[4]["kind"], "event");
        assert_eq!(evs[4]["event"]["AgentStream"]["pane"], 7);
    }

    #[test]
    fn pending_prompt_permission_actions_and_interrupt_round_trip() {
        use thurm_proto::{
            CAP_AGENT_INTERRUPT, CAP_PENDING_PROMPT, CAP_PERMISSION_ACTIONS, PendingPrompt,
            PermissionAction,
        };

        let mut s = Session::new(true);
        assert!(!s.supports_pending_prompt());
        assert!(!s.supports_permission_actions());
        assert!(!s.supports_agent_interrupt());

        // Hello with CAP_PENDING_PROMPT, CAP_PERMISSION_ACTIONS, CAP_AGENT_INTERRUPT.
        let mut caps: Vec<String> = CAPABILITIES.iter().map(|c| (*c).to_owned()).collect();
        caps.push(CAP_PENDING_PROMPT.to_owned());
        s.receive(&server(&ServerMessage::Response {
            id: s.hello_id,
            result: Ok(Response::Hello {
                version: PROTOCOL_VERSION,
                daemon_pid: 1,
                restored: false,
                build: "test".into(),
                capabilities: caps,
            }),
        }))
        .unwrap();
        assert!(s.supports_pending_prompt());
        assert!(s.supports_permission_actions());
        assert!(s.supports_agent_interrupt());

        let hello_evs = s.take_events();
        let hello_caps = hello_evs[0]["capabilities"].as_array().unwrap();
        assert!(hello_caps.iter().any(|c| c == CAP_PENDING_PROMPT));
        assert!(hello_caps.iter().any(|c| c == CAP_PERMISSION_ACTIONS));
        assert!(hello_caps.iter().any(|c| c == CAP_AGENT_INTERRUPT));
        sent(&mut s);

        // Outgoing GetPendingPrompt, AnswerPermissionWith, InterruptAgent encode cleanly.
        let pending_id = s.request(Request::GetPendingPrompt { pane: 7 });
        let answer_id = s.request(Request::AnswerPermissionWith {
            pane: 7,
            prompt: 42,
            action: PermissionAction::DenyWithReason {
                reason: "use rg instead".into(),
            },
        });
        let session_id = s.request(Request::AnswerPermissionWith {
            pane: 7,
            prompt: 43,
            action: PermissionAction::AllowForSession,
        });
        let int_id = s.request(Request::InterruptAgent { pane: 7 });

        let out = sent(&mut s);
        assert_eq!(out.len(), 4);
        assert!(matches!(
            out[0].request,
            Request::GetPendingPrompt { pane: 7 }
        ));
        assert!(matches!(
            &out[1].request,
            Request::AnswerPermissionWith {
                pane: 7,
                prompt: 42,
                action: PermissionAction::DenyWithReason { reason },
            } if reason == "use rg instead"
        ));
        assert!(matches!(
            out[2].request,
            Request::AnswerPermissionWith {
                pane: 7,
                prompt: 43,
                action: PermissionAction::AllowForSession,
            }
        ));
        assert!(matches!(
            out[3].request,
            Request::InterruptAgent { pane: 7 }
        ));

        // Incoming Event::NotifyPrompt with and without verbatim request.
        s.receive(&server(&ServerMessage::Event(Event::NotifyPrompt {
            pane: 7,
            title: "Claude Code".into(),
            body: "Claude needs your permission to use Bash".into(),
            permission: Some(42),
            sound: Some("default".into()),
            request: Some("Bash: git status".into()),
        })))
        .unwrap();
        s.receive(&server(&ServerMessage::Event(Event::NotifyPrompt {
            pane: 7,
            title: "Claude Code".into(),
            body: "Needs input".into(),
            permission: Some(43),
            sound: None,
            request: None,
        })))
        .unwrap();

        // Incoming Response::PendingPrompt(Some) and (None), plus Ok & error responses.
        s.receive(&server(&ServerMessage::Response {
            id: pending_id,
            result: Ok(Response::PendingPrompt(Some(PendingPrompt {
                pane: 7,
                prompt: 42,
                title: "Claude Code".into(),
                body: "Claude needs your permission to use Bash".into(),
                request: Some("Bash: git status".into()),
            }))),
        }))
        .unwrap();
        s.receive(&server(&ServerMessage::Response {
            id: answer_id,
            result: Ok(Response::Ok),
        }))
        .unwrap();
        s.receive(&server(&ServerMessage::Response {
            id: session_id,
            result: Err("that permission prompt is no longer showing".into()),
        }))
        .unwrap();
        s.receive(&server(&ServerMessage::Response {
            id: int_id,
            result: Ok(Response::Ok),
        }))
        .unwrap();

        let pending_none_id = s.request(Request::GetPendingPrompt { pane: 8 });
        s.receive(&server(&ServerMessage::Response {
            id: pending_none_id,
            result: Ok(Response::PendingPrompt(None)),
        }))
        .unwrap();

        let evs = s.take_events();
        assert_eq!(evs.len(), 7);
        assert_eq!(evs[0]["kind"], "event");
        assert_eq!(evs[0]["event"]["NotifyPrompt"]["pane"], 7);
        assert_eq!(evs[0]["event"]["NotifyPrompt"]["permission"], 42);
        assert_eq!(
            evs[0]["event"]["NotifyPrompt"]["request"],
            "Bash: git status"
        );
        assert_eq!(evs[1]["event"]["NotifyPrompt"]["permission"], 43);
        assert!(evs[1]["event"]["NotifyPrompt"]["request"].is_null());

        assert_eq!(evs[2]["kind"], "response");
        assert_eq!(evs[2]["id"], pending_id);
        assert_eq!(evs[2]["ok"]["PendingPrompt"]["pane"], 7);
        assert_eq!(evs[2]["ok"]["PendingPrompt"]["prompt"], 42);
        assert_eq!(evs[2]["ok"]["PendingPrompt"]["request"], "Bash: git status");

        assert_eq!(evs[3]["id"], answer_id);
        assert_eq!(evs[3]["ok"], "Ok");

        assert_eq!(evs[4]["id"], session_id);
        assert_eq!(
            evs[4]["error"],
            "that permission prompt is no longer showing"
        );

        assert_eq!(evs[5]["id"], int_id);
        assert_eq!(evs[5]["ok"], "Ok");

        assert_eq!(evs[6]["id"], pending_none_id);
        assert!(evs[6]["ok"]["PendingPrompt"].is_null());
    }

    #[test]
    fn git_diff_scoped_commits_and_agent_prompt_round_trip() {
        use thurm_proto::{
            AgentPromptOutcome, CAP_GIT_DIFF, CAP_GIT_DIFF_SCOPES, GitCommitInfo, GitDiff,
            GitDiffFile, GitDiffScope, GitFileStatus,
        };

        let mut s = Session::new(true);
        let mut caps: Vec<String> = CAPABILITIES.iter().map(|c| (*c).to_owned()).collect();
        if !caps.iter().any(|c| c == CAP_GIT_DIFF) {
            caps.push(CAP_GIT_DIFF.to_owned());
        }
        if !caps.iter().any(|c| c == CAP_GIT_DIFF_SCOPES) {
            caps.push(CAP_GIT_DIFF_SCOPES.to_owned());
        }
        s.receive(&server(&ServerMessage::Response {
            id: s.hello_id,
            result: Ok(Response::Hello {
                version: PROTOCOL_VERSION,
                daemon_pid: 1,
                restored: false,
                build: "test".into(),
                capabilities: caps,
            }),
        }))
        .unwrap();

        let hello_evs = s.take_events();
        let hello_caps = hello_evs[0]["capabilities"].as_array().unwrap();
        assert!(hello_caps.iter().any(|c| c == CAP_GIT_DIFF));
        assert!(hello_caps.iter().any(|c| c == CAP_GIT_DIFF_SCOPES));
        sent(&mut s);

        let working_id = s.request(Request::GitDiff { pane: 7 });
        let staged_id = s.request(Request::GitDiffScoped {
            pane: 7,
            scope: GitDiffScope::Staged,
        });
        let commit_diff_id = s.request(Request::GitDiffScoped {
            pane: 7,
            scope: GitDiffScope::Commit {
                rev: Some("HEAD~1".into()),
            },
        });
        let commits_id = s.request(Request::GitCommits {
            pane: 7,
            limit: Some(25),
        });
        let prompt_id = s.request(Request::AgentPrompt {
            pane: 7,
            text: "Review `src/lib.rs:L10-L12`:\nPlease check this.".into(),
            wait: false,
            timeout_ms: 10_000,
        });

        let out = sent(&mut s);
        assert_eq!(out.len(), 5);
        assert!(matches!(out[0].request, Request::GitDiff { pane: 7 }));
        assert!(matches!(
            out[1].request,
            Request::GitDiffScoped {
                pane: 7,
                scope: GitDiffScope::Staged
            }
        ));
        assert!(matches!(
            &out[2].request,
            Request::GitDiffScoped {
                pane: 7,
                scope: GitDiffScope::Commit { rev: Some(r) }
            } if r == "HEAD~1"
        ));
        assert!(matches!(
            out[3].request,
            Request::GitCommits {
                pane: 7,
                limit: Some(25)
            }
        ));
        assert!(matches!(
            &out[4].request,
            Request::AgentPrompt {
                pane: 7,
                text,
                wait: false,
                timeout_ms: 10_000,
            } if text.contains("src/lib.rs:L10-L12")
        ));

        let sample_diff = GitDiff {
            root: "/repo".into(),
            branch: "main".into(),
            files: vec![GitDiffFile {
                path: "src/lib.rs".into(),
                old_path: None,
                status: GitFileStatus::Modified,
                added: 1,
                removed: 1,
                patch: "@@ -10,1 +10,1 @@\n-old\n+new\n".into(),
                binary: false,
                truncated: false,
            }],
            truncated: false,
        };
        s.receive(&server(&ServerMessage::Response {
            id: working_id,
            result: Ok(Response::GitDiff(sample_diff.clone())),
        }))
        .unwrap();
        s.receive(&server(&ServerMessage::Response {
            id: staged_id,
            result: Ok(Response::GitDiff(sample_diff)),
        }))
        .unwrap();
        s.receive(&server(&ServerMessage::Response {
            id: commit_diff_id,
            result: Err("Unknown commit reference.".into()),
        }))
        .unwrap();
        s.receive(&server(&ServerMessage::Response {
            id: commits_id,
            result: Ok(Response::GitCommits(vec![GitCommitInfo {
                oid: "0123456789abcdef0123456789abcdef01234567".into(),
                short_oid: "0123456".into(),
                summary: "feat: scoped diff".into(),
                author: "Dev".into(),
                timestamp: 1_700_000_000,
            }])),
        }))
        .unwrap();
        s.receive(&server(&ServerMessage::Response {
            id: prompt_id,
            result: Ok(Response::AgentPrompt(AgentPromptOutcome::Submitted)),
        }))
        .unwrap();

        let evs = s.take_events();
        assert_eq!(evs.len(), 5);
        assert_eq!(evs[0]["kind"], "response");
        assert_eq!(evs[0]["id"], working_id);
        assert_eq!(evs[0]["ok"]["GitDiff"]["branch"], "main");
        assert_eq!(evs[0]["ok"]["GitDiff"]["files"][0]["status"], "modified");

        assert_eq!(evs[1]["id"], staged_id);
        assert_eq!(evs[1]["ok"]["GitDiff"]["files"][0]["path"], "src/lib.rs");

        assert_eq!(evs[2]["id"], commit_diff_id);
        assert_eq!(evs[2]["error"], "Unknown commit reference.");

        assert_eq!(evs[3]["id"], commits_id);
        assert_eq!(evs[3]["ok"]["GitCommits"][0]["short_oid"], "0123456");
        assert_eq!(
            evs[3]["ok"]["GitCommits"][0]["summary"],
            "feat: scoped diff"
        );

        assert_eq!(evs[4]["id"], prompt_id);
        assert_eq!(evs[4]["ok"]["AgentPrompt"], "Submitted");
    }

    #[test]
    fn read_only_suppresses_pty_resize_focus_while_preserving_local_selection_search_scroll() {
        use thurm_proto::{
            PeerPresence, ShareScope, ShareSessionState,
        };

        let mut s = Session::new(true);
        hello_ok(&mut s);
        assert!(s.supports_share());
        assert!(s.supports_presence());
        assert!(s.supports_layout_sync());
        assert!(s.supports_undo_close());
        assert!(s.supports_idempotency());
        sent(&mut s);
        s.take_events();

        // AuthenticateShare response automatically sets read_only=true and records share_peer_id.
        let auth_id = s.authenticate_share("AbCdEf0123456789_-abcd".into(), "x".repeat(43));
        assert!(matches!(
            &sent(&mut s)[0].request,
            Request::AuthenticateShare { .. }
        ));
        s.receive(&server(&ServerMessage::Response {
            id: auth_id,
            result: Ok(Response::ShareSession(ShareSessionState {
                is_share: true,
                share_id: Some("AbCdEf0123456789_-abcd".into()),
                peer_id: 42,
                scope: Some(ShareScope::Pane(1)),
                interactive: false,
                can_edit_layout: false,
                expires_at_ms: Some(1_800_000_000_000),
                control_requested: false,
            })),
        }))
        .unwrap();
        assert!(s.is_read_only());
        s.take_events();

        // Subscribing in read-only mode sends Subscribe without Resize.
        s.subscribe(1, size());
        let out = sent(&mut s);
        assert_eq!(out.len(), 1);
        assert!(matches!(out[0].request, Request::Subscribe { pane: 1 }));

        let lines: String = (0..10).map(|i| format!("line{i} hello world\r\n")).collect();
        attach(&mut s, 1, lines.as_bytes());
        sent(&mut s);
        s.take_events();

        // Already-subscribed subscribe(), resize(), focus(), key(), text(), paste() emit zero RPCs.
        s.subscribe(1, size());
        s.resize(1, size());
        s.focus(1, true);
        assert!(matches!(
            s.key(1, "KeyA", "a", 0, KeyAction::Press),
            KeyResult::Ignored
        ));
        s.text(1, "abc");
        s.paste(1, "def");
        assert!(sent(&mut s).is_empty());

        // Unattached key/text/paste/mouse/wheel/resize/focus also emit zero RPCs when read_only.
        s.resize(99, size());
        s.focus(99, true);
        assert!(matches!(
            s.key(99, "KeyA", "a", 0, KeyAction::Press),
            KeyResult::Ignored
        ));
        s.text(99, "abc");
        s.paste(99, "def");
        s.mouse(99, 0, 0, 0, 1, 0, 0, false, 0, 0);
        s.wheel(99, 1, 0, 0, 0);
        assert!(sent(&mut s).is_empty());

        // Local selection still works even when the terminal program enabled mouse reporting.
        s.receive(&server(&ServerMessage::Event(Event::Output {
            pane: 1,
            data: b"\x1b[?1000h".to_vec(),
        })))
        .unwrap();
        s.mouse(1, 0, 0, 0, 2, 7, 2, false, 60, 40);
        s.mouse(1, 1, 0, 0, 2, 7, 2, false, 60, 40);
        assert!(sent(&mut s).is_empty());
        assert_eq!(s.selection_text(1), "hello");

        // Local wheel scroll still works without emitting Input/Wheel even when mouse mode or alt-screen is on.
        s.wheel(1, 3, 0, 0, 0);
        assert!(sent(&mut s).is_empty());
        s.receive(&server(&ServerMessage::Event(Event::Output {
            pane: 1,
            data: b"\x1b[?1049h".to_vec(),
        })))
        .unwrap();
        s.wheel(1, 1, 0, 0, 0);
        assert!(sent(&mut s).is_empty());

        // Local search still works without emitting Request::Search.
        let search_id = s.request(Request::Search {
            pane: 1,
            query: Some("hello".into()),
            direction: thurm_proto::SearchDirection::Backward,
        });
        assert!(sent(&mut s).is_empty());
        let search_evs = s.take_events();
        assert!(
            search_evs
                .iter()
                .any(|e| e["kind"] == "response" && e["id"] == search_id)
        );

        // ShareControlUpdated for our peer_id unlocks interactive mode automatically.
        s.receive(&server(&ServerMessage::Event(
            Event::ShareControlUpdated {
                share_id: "AbCdEf0123456789_-abcd".into(),
                peer_id: 42,
                interactive: true,
                approved_by_host: true,
            },
        )))
        .unwrap();
        assert!(!s.is_read_only());
        assert!(matches!(
            s.key(1, "KeyA", "a", 0, KeyAction::Press),
            KeyResult::Sent
        ));
        assert!(matches!(
            &sent(&mut s)[0].request,
            Request::Input { pane: 1, .. }
        ));

        // Presence and share/layout/undo convenience methods round-trip cleanly.
        let _ = s.share_status();
        let _ = s.request_share_control(Some("help".into()));
        let _ = s.update_presence(1, Some(4), Some(2));
        let _ = s.set_layout_if_match("{}".into(), 3);
        let _ = s.create_pane_idempotent(CreatePane::default(), Some("k1".into()));
        let _ = s.close_pane_undoable(1, 300);
        let _ = s.undo_close();
        let out = sent(&mut s);
        assert_eq!(out.len(), 7);
        assert!(matches!(out[0].request, Request::ShareStatus));
        assert!(matches!(
            out[1].request,
            Request::RequestShareControl { .. }
        ));
        assert!(matches!(
            out[2].request,
            Request::UpdatePresence {
                pane: 1,
                col: Some(4),
                row: Some(2)
            }
        ));
        assert!(matches!(
            out[3].request,
            Request::SetLayoutIfMatch { expected_rev: 3, .. }
        ));
        assert!(matches!(
            out[4].request,
            Request::CreatePaneIdempotent { .. }
        ));
        assert!(matches!(
            out[5].request,
            Request::ClosePaneUndoable {
                pane: 1,
                undoable_for_secs: 300
            }
        ));
        assert!(matches!(out[6].request, Request::UndoClose));

        s.receive(&server(&ServerMessage::Event(Event::PanePresence {
            pane: 1,
            peers: vec![PeerPresence {
                peer_id: 9,
                label: "alice".into(),
                color_index: 2,
                interactive: false,
                is_share: true,
                col: Some(3),
                row: Some(1),
            }],
        })))
        .unwrap();
        let evs = s.take_events();
        assert!(evs.iter().any(|e| {
            e["kind"] == "event" && e["event"]["PanePresence"]["peers"][0]["label"] == "alice"
        }));
    }

    #[test]
    fn multiple_wheel_inputs_before_draw_emit_combined_shift_and_exposed_rows() {
        let mut s = Session::new(true);
        hello_ok(&mut s);
        let lines: String = (0..12).map(|i| format!("line{i:02}\r\n")).collect();
        attach(&mut s, 1, lines.as_bytes());
        // Paint the scrollback baseline (4-row pane showing the bottom lines).
        let base = s.draw(1).expect("baseline draw");
        assert_eq!(base.shift, 0);
        assert_eq!(base.dirty, [0, 1, 2, 3]);

        // Queue two wheel-up inputs before the next Session::draw.
        s.wheel(1, 1, 0, 0, 0);
        s.wheel(1, 1, 0, 0, 0);
        let d = s.draw(1).expect("scrolled draw");
        assert_eq!(d.shift, 2);
        assert_eq!(d.dirty, [0, 1]);
        let row_text = |i: usize| -> String {
            let cols = d.meta.cols as usize;
            d.cells[i * cols * crate::grid::CELL_WORDS..(i + 1) * cols * crate::grid::CELL_WORDS]
                .chunks(crate::grid::CELL_WORDS)
                .map(|c| char::from_u32(c[0]).unwrap_or(' '))
                .collect::<String>()
                .trim_end()
                .to_owned()
        };
        assert_eq!(row_text(0), "line07");
        assert_eq!(row_text(1), "line08");
    }

    #[test]
    fn unsubscribe_and_reattach_before_drain_emits_single_frame_event() {
        let mut s = Session::new(true);
        hello_ok(&mut s);
        s.take_events();

        attach(&mut s, 1, b"first");
        s.receive(&server(&ServerMessage::Event(Event::PaneRead { pane: 2 })))
            .unwrap();
        s.unsubscribe(1);
        attach(&mut s, 1, b"second");

        let evs = s.take_events();
        let frames_for_1: Vec<_> = evs
            .iter()
            .filter(|e| e["kind"] == "frame" && e["pane"] == 1)
            .collect();
        assert_eq!(frames_for_1.len(), 1);
        // Unrelated event is preserved in order before the fresh frame notification.
        assert_eq!(evs.len(), 2);
        assert_eq!(evs[0]["kind"], "event");
        assert_eq!(evs[0]["event"]["PaneRead"]["pane"], 2);
        assert_eq!(evs[1]["kind"], "frame");
        assert_eq!(evs[1]["pane"], 1);
    }

    #[test]
    fn flow_card_apc_renders_sanitized_plain_text_in_browser() {
        let mut s = Session::new(true);
        hello_ok(&mut s);
        attach(&mut s, 1, b"");
        s.take_events();

        // Direct formatter check verifies bidi/control stripping, long code/diff lines,
        // small positive progress max, and empty_text list rendering.
        let bidi_payload = br#"{"v":1,"title":"Build\u202E","nodes":[{"kind":"key_value","key":"status","value":"ok"},{"kind":"text","text":"all green"}]}"#;
        let plain = String::from_utf8(format_flow_card_plain(bidi_payload).unwrap()).unwrap();
        assert!(plain.contains("Build"), "expected title in {plain:?}");
        assert!(!plain.contains('\u{202E}'), "bidi scalar must be stripped");
        assert!(plain.contains("status: ok"), "expected key-value in {plain:?}");
        assert!(plain.contains("all green"), "expected body text in {plain:?}");

        let long_code = "x".repeat(5000);
        let code_payload = format!(
            r#"{{"v":1,"nodes":[{{"kind":"code","text":"{long_code}"}}]}}"#
        );
        let code_plain =
            String::from_utf8(format_flow_card_plain(code_payload.as_bytes()).unwrap()).unwrap();
        assert!(
            code_plain.contains(&long_code),
            "code line >4096 bytes must not be truncated"
        );

        let tiny_progress =
            br#"{"v":1,"nodes":[{"kind":"progress","label":"Tiny","value":1e-12,"max":1e-12}]}"#;
        let prog_plain = String::from_utf8(format_flow_card_plain(tiny_progress).unwrap()).unwrap();
        assert!(prog_plain.contains("Tiny: 100%"), "got {prog_plain:?}");

        let empty_list =
            br#"{"v":1,"nodes":[{"kind":"list","items":[],"empty_text":"No failed checks"}]}"#;
        let list_plain = String::from_utf8(format_flow_card_plain(empty_list).unwrap()).unwrap();
        assert!(
            list_plain.contains("No failed checks"),
            "empty list must render empty_text, got {list_plain:?}"
        );

        let valid_payload = br#"{"v":1,"title":"Build","nodes":[{"kind":"key_value","key":"status","value":"ok"},{"kind":"text","text":"all green"}]}"#;
        let mut frame = b"\x1b_thurm;flow;".to_vec();
        frame.extend_from_slice(valid_payload);
        frame.extend_from_slice(b"\x1b\\");

        // Compare live stream with an APC against a baseline stream without the APC:
        // VT grid text and cursor coordinates must remain identical.
        let mut with_card = b"AB".to_vec();
        with_card.extend_from_slice(&frame);
        with_card.extend_from_slice(b"CD");
        s.receive(&server(&ServerMessage::Event(Event::Output {
            pane: 1,
            data: with_card,
        })))
        .unwrap();

        let mut base = Session::new(true);
        hello_ok(&mut base);
        attach(&mut base, 1, b"");
        base.receive(&server(&ServerMessage::Event(Event::Output {
            pane: 1,
            data: b"ABCD".to_vec(),
        })))
        .unwrap();

        assert_eq!(
            s.panes.get(&1).unwrap().term.screen_text(),
            base.panes.get(&1).unwrap().term.screen_text(),
            "live browser fallback must not mutate the VT grid or cursor"
        );
        let d_with = s.draw(1).unwrap();
        let d_base = base.draw(1).unwrap();
        assert_eq!(d_with.meta.cursor, d_base.meta.cursor);

        let term = &s.panes.get(&1).unwrap().term;
        let text = term.screen_text();
        assert!(!text.contains("thurm;flow"), "raw APC must not leak");
        if term.flow_cards().is_empty() {
            // Standalone browser build (`flow-cards` disabled): fallback card is exposed outside
            // the VT grid.
            let cards = s.flow_cards(1);
            assert_eq!(cards.len(), 1);
            assert!(cards[0].text.contains("Build"));
            assert!(cards[0].text.contains("status: ok"));
            assert!(cards[0].text.contains("all green"));
            assert!(d_with.meta.flow_generation > 0);
        }

        // Full browser attach snapshot with ordinary text + retained card preserves both without
        // mutating the restored VT grid.
        let mut snap_stream = b"hello".to_vec();
        snap_stream.extend_from_slice(&thurm_term::encode_flow_meta_apc_frame(0, 1));
        snap_stream.extend_from_slice(&frame);
        snap_stream.extend_from_slice(b"world");
        let mut reattached = Session::new(true);
        hello_ok(&mut reattached);
        attach(&mut reattached, 2, &snap_stream);
        let re_term = &reattached.panes.get(&2).unwrap().term;
        assert!(re_term.screen_text().contains("helloworld"));
        if re_term.flow_cards().is_empty() {
            let cards = reattached.flow_cards(2);
            assert_eq!(cards.len(), 1);
            assert!(cards[0].text.contains("Build"));
            assert_eq!(cards[0].abs_row, 0);

            // Offscreen card's seq stays in live_seqs without serializing its body text.
            let secret = "OFFSCREEN_HUGE_DIFF_SENTINEL_998877";
            let off_payload = format!(
                r#"{{"v":1,"nodes":[{{"kind":"text","text":"{secret}"}}]}}"#
            );
            let mut off_frame = b"\x1b_thurm;flow;".to_vec();
            off_frame.extend_from_slice(off_payload.as_bytes());
            off_frame.extend_from_slice(b"\x1b\\");
            let mut scroll_stream = off_frame;
            for i in 0..40 {
                scroll_stream.extend_from_slice(format!("\r\nline-{i}").as_bytes());
            }
            let mut visible_frame = b"\x1b_thurm;flow;".to_vec();
            visible_frame.extend_from_slice(br#"{"v":1,"nodes":[{"kind":"text","text":"VISIBLE_CARD"}]}"#);
            visible_frame.extend_from_slice(b"\x1b\\");
            scroll_stream.extend_from_slice(&visible_frame);
            reattached
                .receive(&server(&ServerMessage::Event(Event::Output {
                    pane: 2,
                    data: scroll_stream,
                })))
                .unwrap();
            let raw_json = reattached.flow_cards_json(2).expect("cards json");
            assert!(
                !raw_json.contains(secret),
                "offscreen card text must not be serialized: {raw_json}"
            );
            assert!(
                raw_json.contains("VISIBLE_CARD"),
                "visible card text must be serialized: {raw_json}"
            );
            let parsed: serde_json::Value = serde_json::from_str(&raw_json).unwrap();
            assert_eq!(parsed["live_seqs"].as_array().unwrap().len(), 3);
            assert_eq!(parsed["cards"].as_array().unwrap().len(), 1);
        }

        // Second full Attach for an already-mounted pane bumps attach_rev even when the new
        // terminal's flow_generation matches the previous one.
        let mut resync = Session::new(true);
        hello_ok(&mut resync);
        let mut snap1 = b"first".to_vec();
        snap1.extend_from_slice(&thurm_term::encode_flow_meta_apc_frame(0, 1));
        snap1.extend_from_slice(&frame);
        attach(&mut resync, 7, &snap1);
        let d1 = resync.draw(7).unwrap();

        let mut frame2 = b"\x1b_thurm;flow;".to_vec();
        frame2.extend_from_slice(br#"{"v":1,"nodes":[{"kind":"text","text":"second card"}]}"#);
        frame2.extend_from_slice(b"\x1b\\");
        let mut snap2 = b"resync".to_vec();
        snap2.extend_from_slice(&thurm_term::encode_flow_meta_apc_frame(0, 1));
        snap2.extend_from_slice(&frame);
        snap2.extend_from_slice(&thurm_term::encode_flow_meta_apc_frame(0, 2));
        snap2.extend_from_slice(&frame2);
        attach(&mut resync, 7, &snap2);
        let d2 = resync.draw(7).unwrap();
        assert_eq!(d1.meta.flow_generation, d2.meta.flow_generation);
        assert!(d2.meta.attach_rev > d1.meta.attach_rev);
    }
}
