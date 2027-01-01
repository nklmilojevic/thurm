//! C ABI for the Swift front end. See `include/thurm.h` for the contract.

#![allow(non_camel_case_types, clippy::missing_safety_doc)]

// Link the Apple render entry points into the same static library as the core.
#[cfg(any(target_os = "macos", target_os = "ios"))]
pub use thurm_render as render;

mod iroh;
#[cfg(feature = "mobile")]
mod mobile;
#[cfg(feature = "mobile")]
mod mobile_forwards;
mod pair;
#[cfg(feature = "desktop")]
mod remote;
mod transfer;

use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::{CStr, CString, c_char, c_void};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::time::{Duration, Instant};

use ::thurm_client::{Client, ClientError, ConnectOptions};
use parking_lot::{ArcMutexGuard, Condvar, Mutex, RawMutex};
use thurm_proto::{
    Event, Frame, GitDiffScope, ImagePlacement, Key, KeyAction, KeyEvent, MouseButton, MouseEvent,
    MouseKind, NamedKey, PaneId, PaneSize, PermissionAction, Request, Response,
};
use thurm_term::keys::{StandaloneKeyEncoder, key_mode};
use thurm_term::vt::CompressOutcome;
use thurm_term::{
    BlockFailureContext, BlockPhase, ClientView, CommandBlockView, CopyModeSnapshot, CopyOutcome,
    CopySelectionKind, EngineConfig, MAX_BLOCK_EXTRACT_BYTES, MouseOutcome, PendingKey, TermEvent,
    Terminal,
};

pub type thurm_event_cb = Option<unsafe extern "C" fn(ctx: *mut c_void, json: *const c_char)>;
pub type thurm_frame_cb = Option<unsafe extern "C" fn(ctx: *mut c_void, pane: u64)>;
pub type thurm_ctx_drop_cb = Option<unsafe extern "C" fn(ctx: *mut c_void)>;
pub type thurm_remote_status_cb =
    Option<unsafe extern "C" fn(ctx: *mut c_void, json: *const c_char)>;
pub type thurm_clipboard_chunk_cb = Option<
    unsafe extern "C" fn(
        ctx: *mut c_void,
        data: *const u8,
        len: usize,
        eof: bool,
        err: *const c_char,
    ),
>;
pub type thurm_agent_media_chunk_cb = Option<
    unsafe extern "C" fn(
        mime: *const c_char,
        data: *const u8,
        data_len: usize,
        total_len: u64,
        eof: bool,
        err: *const c_char,
        ctx: *mut c_void,
    ),
>;

#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct thurm_cell {
    pub ch: u32,
    pub fg: u32,
    pub bg: u32,
    pub ul: u32,
    pub flags: u16,
    pub link: u16,
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
pub struct thurm_grid_info {
    pub cols: u16,
    pub rows: u16,
    pub cursor_col: u16,
    pub cursor_row: u16,
    pub cursor_shape: u8,
    pub cursor_blinking: bool,
    pub cursor_wide: bool,
    pub display_offset: u32,
    pub history_size: u32,
    pub modes: u32,
    pub foreground: u32,
    pub background: u32,
    pub cursor_color: u32,
    pub cursor_text_color: u32,
    pub selection_fg: u32,
    pub selection_bg: u32,
    pub generation: u64,
    pub dirty_rows: u64,
    pub image_count: usize,
    pub link_count: usize,
    pub shift: i32,
    pub has_peek: bool,
    pub scroll_hint_seq: u64,
    pub scroll_hint_top: u16,
    pub scroll_hint_bottom: u16,
    pub scroll_hint_left: u16,
    pub scroll_hint_right: u16,
    pub scroll_hint_delta: i16,
    pub blocks_generation: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
pub struct thurm_image_placement {
    pub image: u32,
    pub placement: u32,
    pub row: i32,
    pub col: i32,
    pub x_offset: u32,
    pub y_offset: u32,
    pub src_x: u32,
    pub src_y: u32,
    pub src_w: u32,
    pub src_h: u32,
    pub cols: u32,
    pub rows: u32,
    pub z: i32,
    pub dst_w: u32,
    pub dst_h: u32,
}

#[repr(C)]
pub struct thurm_key_event {
    pub kind: u32,
    pub code: u32,
    pub mods: u8,
    pub action: u8,
    pub text: *const c_char,
    pub shifted: u32,
    pub base_layout: u32,
}

#[repr(C)]
pub struct thurm_mouse_event {
    pub kind: u8,
    pub button: u8,
    pub mods: u8,
    pub clicks: u8,
    pub col: u16,
    pub row: u16,
    pub right_half: bool,
    pub x: u32,
    pub y: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PublishedTermState {
    local_id: u64,
    term_gen: u64,
    term_blocks_gen: u64,
    display_offset: usize,
    alt_screen: bool,
}

impl PublishedTermState {
    fn capture(local_id: u64, term: &Terminal) -> Self {
        Self {
            local_id,
            term_gen: term.generation(),
            term_blocks_gen: term.blocks_generation(),
            display_offset: term.display_offset(),
            alt_screen: term.is_alt_screen(),
        }
    }
}

#[derive(Default)]
struct Grid {
    info: thurm_grid_info,
    cells: Vec<thurm_cell>,
    clusters: HashMap<(u16, u16), CString>,
    links: Vec<CString>,
    images: Vec<thurm_image_placement>,
    has_frame: bool,
    /// Generation at which a reader last locked and consumed `dirty_rows` / `shift`.
    last_consumed_gen: u64,
    /// History line above the viewport (smooth scrolling); empty when there is none.
    peek: Vec<thurm_cell>,
    peek_clusters: HashMap<u16, CString>,
    /// Terminal state identity matching the currently published grid snapshot.
    last_published_term_state: Option<PublishedTermState>,
    /// Last `(local_entry_id, term_blocks_generation)` observed while `!in_sync()`.
    last_blocks_source: Option<(u64, u64)>,
    /// Last `(local_entry_id, term_blocks_generation, display_offset, alt_screen)` whose
    /// paired command-block JSON was captured alongside a published grid snapshot.
    last_captured_blocks_key: Option<(u64, u64, usize, bool)>,
    last_captured_flow_key: Option<(u64, u64, usize, bool)>,
}

/// Moves the rows of a `cols`×`rows` grid down by `shift` (up when negative), in place.
/// Exposed rows are cleared.
fn shift_rows(cells: &mut [thurm_cell], cols: usize, rows: usize, shift: i32) {
    let n = shift.unsigned_abs() as usize;
    if n >= rows {
        cells.fill(thurm_cell::default());
        return;
    }
    let keep = (rows - n) * cols;
    if shift > 0 {
        cells.copy_within(0..keep, n * cols);
        cells[..n * cols].fill(thurm_cell::default());
    } else {
        cells.copy_within(n * cols.., 0);
        cells[keep..].fill(thurm_cell::default());
    }
}

/// Moves a dirty-row mask by `shift` rows. Bit 63 stands for "row 63 or below".
fn shift_dirty(mask: u64, shift: i32, rows: usize) -> u64 {
    let mut out = 0u64;
    for bit in 0..64i64 {
        if mask & (1 << bit) == 0 {
            continue;
        }
        let last = if bit == 63 { rows as i64 - 1 } else { bit };
        for r in bit..=last.max(bit) {
            let to = r + shift as i64;
            if (0..rows as i64).contains(&to) {
                out |= 1 << to.min(63);
            }
        }
    }
    out
}

impl Grid {
    fn apply(&mut self, f: Frame) {
        let (cols, rows) = (f.cols as usize, f.rows as usize);
        let reset = f.full || self.info.cols != f.cols || self.info.rows != f.rows;
        if reset {
            self.cells = vec![thurm_cell::default(); cols * rows];
            self.clusters.clear();
            self.info.dirty_rows = u64::MAX;
            self.info.shift = 0;
            self.info.scroll_hint_seq = 0;
            self.info.scroll_hint_top = 0;
            self.info.scroll_hint_bottom = 0;
            self.info.scroll_hint_left = 0;
            self.info.scroll_hint_right = 0;
            self.info.scroll_hint_delta = 0;
        }
        self.info.cols = f.cols;
        self.info.rows = f.rows;
        if f.shift != 0 && !reset {
            // Row r now shows what row r - shift showed; exposed rows follow in `lines`.
            let s = f.shift as i64;
            shift_rows(&mut self.cells, cols, rows, f.shift);
            self.clusters = std::mem::take(&mut self.clusters)
                .into_iter()
                .filter_map(|((row, col), v)| {
                    let to = row as i64 + s;
                    (0..rows as i64)
                        .contains(&to)
                        .then_some(((to as u16, col), v))
                })
                .collect();
            self.info.dirty_rows = shift_dirty(self.info.dirty_rows, f.shift, rows);
            self.info.shift += f.shift;
        }
        let sent: HashSet<u16> = f.lines.iter().map(|l| l.row).collect();
        self.clusters.retain(|(row, _), _| !sent.contains(row));
        for line in f.lines {
            let r = line.row as usize;
            if r >= rows {
                continue;
            }
            let base = r * cols;
            for (c, cell) in line.cells.iter().enumerate().take(cols) {
                self.cells[base + c] = ffi_cell(cell);
            }
            for (col, text) in line.clusters {
                if let Ok(s) = CString::new(text) {
                    self.clusters.insert((line.row, col), s);
                }
            }
            self.info.dirty_rows |= 1u64 << r.min(63);
        }
        if let Some(peek) = f.peek {
            self.peek = peek.cells.iter().take(cols).map(ffi_cell).collect();
            self.peek_clusters = peek
                .clusters
                .into_iter()
                .filter_map(|(col, text)| Some((col, CString::new(text).ok()?)))
                .collect();
        }
        if !f.has_peek {
            self.peek.clear();
            self.peek_clusters.clear();
        }
        self.info.has_peek = !self.peek.is_empty();
        if !f.links.is_empty() {
            self.links = f
                .links
                .into_iter()
                .map(|l| CString::new(l).unwrap_or_default())
                .collect();
        }
        self.images.clear();
        self.images.extend(f.images.iter().map(placement));
        let i = &mut self.info;
        i.cursor_col = f.cursor.col;
        i.cursor_row = f.cursor.row;
        i.cursor_shape = f.cursor.shape as u8;
        i.cursor_blinking = f.cursor.blinking;
        i.cursor_wide = f.cursor.wide;
        i.display_offset = f.display_offset;
        i.history_size = f.history_size;
        i.modes = f.modes;
        i.foreground = f.colors.foreground;
        i.background = f.colors.background;
        i.cursor_color = f.colors.cursor;
        i.cursor_text_color = f.colors.cursor_text;
        i.selection_fg = f.colors.selection_fg;
        i.selection_bg = f.colors.selection_bg;
        i.generation += 1;
        i.image_count = self.images.len();
        i.link_count = self.links.len();
        self.has_frame = true;
    }

    fn apply_scroll_hint(&mut self, hint: Option<thurm_term::ScrollHint>, had_unconsumed: bool) {
        let Some(h) = hint else { return };
        let i = &mut self.info;
        let same_band = i.scroll_hint_seq != 0
            && i.scroll_hint_top == h.top
            && i.scroll_hint_bottom == h.bottom
            && i.scroll_hint_left == h.left
            && i.scroll_hint_right == h.right;
        i.scroll_hint_seq = h.seq;
        i.scroll_hint_top = h.top;
        i.scroll_hint_bottom = h.bottom;
        i.scroll_hint_left = h.left;
        i.scroll_hint_right = h.right;
        i.scroll_hint_delta = if had_unconsumed && same_band {
            i.scroll_hint_delta.saturating_add(h.delta)
        } else {
            h.delta
        };
    }
}

fn ffi_cell(cell: &thurm_proto::Cell) -> thurm_cell {
    thurm_cell {
        ch: cell.ch as u32,
        fg: cell.fg,
        bg: cell.bg,
        ul: cell.ul,
        flags: cell.flags,
        link: cell.link,
    }
}

fn placement(p: &ImagePlacement) -> thurm_image_placement {
    thurm_image_placement {
        image: p.image,
        placement: p.placement,
        row: p.row,
        col: p.col,
        x_offset: p.x_offset,
        y_offset: p.y_offset,
        src_x: p.src_x,
        src_y: p.src_y,
        src_w: p.src_w,
        src_h: p.src_h,
        cols: p.cols,
        rows: p.rows,
        z: p.z,
        dst_w: p.dst_w,
        dst_h: p.dst_h,
    }
}

struct ImageSlot {
    width: u32,
    height: u32,
    /// Shared with the terminal's copy of the image.
    rgba: Arc<Vec<u8>>,
    /// Unique per stored image, so a replaced image (same id) gets a new texture.
    serial: u64,
}

static IMAGE_SERIAL: AtomicU64 = AtomicU64::new(1);
static LOCAL_ENTRY_ID: AtomicU64 = AtomicU64::new(1);

type ImageKey = (PaneId, u32);

/// The app's own copy of a subscribed pane's terminal, fed the daemon's output stream (like
/// tty7: the daemon relays bytes, the app emulates and draws straight from its copy).
/// Viewport, selection and search are local; input it encodes goes to the daemon as bytes.
struct LocalPane {
    term: Terminal,
    view: ClientView,
    seq: Option<u64>,
}

impl LocalPane {
    /// Drops what the copy would do to the outside world (the daemon's copy does it) and frees
    /// images it no longer holds.
    fn drain(&mut self, pane: PaneId, images: &Mutex<HashMap<ImageKey, Arc<ImageSlot>>>) {
        for ev in self.term.drain_events() {
            if let TermEvent::ImageFreed(id) = ev {
                images.lock().remove(&(pane, id));
            }
        }
    }
}

const MAX_WARM_PANE_BYTES: usize = 4 * 1024 * 1024;
const MAX_WARM_TOTAL_BYTES: usize = 16 * 1024 * 1024;

enum WarmOp {
    Output(Vec<u8>),
    Resized(PaneSize),
    AttachDelta { seq: u64, data: Vec<u8> },
}

impl WarmOp {
    fn byte_len(&self) -> usize {
        match self {
            Self::Output(data) => data.len(),
            Self::Resized(_) => 0,
            Self::AttachDelta { data, .. } => data.len(),
        }
    }
}

struct WarmQueue {
    items: VecDeque<WarmOp>,
    bytes: usize,
    in_flight: bool,
    scheduled: bool,
    is_high: bool,
    cancelled: bool,
}

impl Default for WarmQueue {
    fn default() -> Self {
        Self {
            items: VecDeque::new(),
            bytes: 0,
            in_flight: false,
            scheduled: false,
            is_high: true,
            cancelled: false,
        }
    }
}

fn sub_atomic_sat(counter: &AtomicUsize, n: usize) {
    if n == 0 {
        return;
    }
    let mut cur = counter.load(Ordering::Acquire);
    while let Err(actual) = counter.compare_exchange_weak(
        cur,
        cur.saturating_sub(n),
        Ordering::AcqRel,
        Ordering::Acquire,
    ) {
        cur = actual;
    }
}

fn try_reserve_warm_bytes(counter: &AtomicUsize, add: usize, max_total: usize) -> bool {
    if add == 0 {
        return true;
    }
    let mut cur = counter.load(Ordering::Acquire);
    loop {
        let Some(next) = cur.checked_add(add) else {
            return false;
        };
        if next > max_total {
            return false;
        }
        match counter.compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => return true,
            Err(actual) => cur = actual,
        }
    }
}

/// Per-pane local state with atomic keystroke mode cache and standalone encoder so `thurm_key`
/// never contends with output parsing or snapshot locks in steady state.
struct LocalEntry {
    id: u64,
    key_state: AtomicU32,
    key_enc: Mutex<StandaloneKeyEncoder>,
    pane: Mutex<Option<LocalPane>>,
    warm: Mutex<WarmQueue>,
    warm_cancelled: AtomicBool,
    compress_activity: AtomicU64,
    compress_scheduled: AtomicBool,
}

impl LocalEntry {
    fn new(mut local: LocalPane) -> Arc<Self> {
        let state = local.term.key_state_bits();
        let activity = local.term.compression_activity();
        Arc::new(Self {
            id: LOCAL_ENTRY_ID.fetch_add(1, Ordering::Relaxed),
            key_state: AtomicU32::new(state),
            key_enc: Mutex::new(StandaloneKeyEncoder::new()),
            pane: Mutex::new(Some(local)),
            warm: Mutex::new(WarmQueue::default()),
            warm_cancelled: AtomicBool::new(false),
            compress_activity: AtomicU64::new(activity),
            compress_scheduled: AtomicBool::new(false),
        })
    }

    fn sync_key_state(&self, term: &mut Terminal) {
        self.key_state
            .store(term.key_state_bits(), Ordering::Release);
    }

    fn cancel_warm(&self, total_bytes: &AtomicUsize) {
        self.warm_cancelled.store(true, Ordering::Release);
        let drained = {
            let mut w = self.warm.lock();
            w.cancelled = true;
            w.scheduled = false;
            let bytes = std::mem::take(&mut w.bytes);
            if bytes > 0 {
                sub_atomic_sat(total_bytes, bytes);
            }
            std::mem::take(&mut w.items)
        };
        drop(drained);
    }

    fn is_warm_cancelled(&self) -> bool {
        self.warm_cancelled.load(Ordering::Acquire)
    }
}

const RETAIN_TTL: Duration = Duration::from_secs(120);
#[cfg(feature = "mobile")]
const MAX_RETAINED_PANES: usize = 16;
#[cfg(not(feature = "mobile"))]
const MAX_RETAINED_PANES: usize = 64;

type RetainedKey = (String, u32, PaneId);

struct RetainedPane {
    entry: Arc<LocalEntry>,
    retained_at: Instant,
}

fn retained_panes() -> &'static Mutex<HashMap<RetainedKey, RetainedPane>> {
    static MAP: OnceLock<Mutex<HashMap<RetainedKey, RetainedPane>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

fn prune_retained_locked(map: &mut HashMap<RetainedKey, RetainedPane>) {
    map.retain(|_, v| v.retained_at.elapsed() < RETAIN_TTL);
    while map.len() > MAX_RETAINED_PANES {
        let oldest = map
            .iter()
            .min_by_key(|(_, v)| v.retained_at)
            .map(|(k, _)| k.clone());
        match oldest {
            Some(k) => {
                map.remove(&k);
            }
            None => break,
        }
    }
}

fn pop_retained(retention_key: &str, daemon_pid: u32, pane: PaneId) -> Option<Arc<LocalEntry>> {
    if retention_key.is_empty() || daemon_pid == 0 {
        return None;
    }
    let mut map = retained_panes().lock();
    prune_retained_locked(&mut map);
    map.remove(&(retention_key.to_owned(), daemon_pid, pane))
        .map(|r| r.entry)
}

fn remove_retained_pane(retention_key: Option<&str>, daemon_pid: u32, pane: PaneId) {
    let Some(key) = retention_key else {
        return;
    };
    if key.is_empty() || daemon_pid == 0 {
        return;
    }
    retained_panes()
        .lock()
        .remove(&(key.to_owned(), daemon_pid, pane));
}

struct Engine {
    cfg: thurm_config::Config,
    dark: bool,
    /// A theme shown instead of the configured one (the theme picker), not saved.
    preview: Option<thurm_config::Theme>,
}

impl Engine {
    fn engine_config(&self) -> EngineConfig {
        let mut ec = EngineConfig::from_config(&self.cfg, self.dark);
        if let Some(t) = &self.preview {
            ec.theme = t.clone();
        }
        ec
    }
}

#[derive(Default)]
struct Subscriptions {
    /// Refcount of active views currently showing each pane.
    active: HashMap<PaneId, usize>,
    /// Panes currently subscribed on the daemon (including in-flight before `Event::Attach`).
    subscribed: HashSet<PaneId>,
    /// Panes with `active == 0` kept subscribed & warm in LRU order (oldest at front).
    warm_order: VecDeque<PaneId>,
    /// Maximum number of parked warm panes (`0` = legacy immediate-unsubscribe behavior).
    warm_limit: usize,
    /// Panes with a `Subscribe` in flight whose `Event::Attach` has not been applied yet.
    pending_attach: HashSet<PaneId>,
    /// Panes whose cancelled in-flight `Subscribe` should discard a late `Event::Attach`.
    discard_attach: HashSet<PaneId>,
    /// Panes for which a single self-healing `Request::Subscribe` fallback has been sent during
    /// the current attach generation.
    fallback_sent: HashSet<PaneId>,
    /// Per-pane generation bumped on subscribe/unsubscribe/evict/remove so stale in-flight
    /// `Event::Attach` replays cannot resurrect an evicted pane.
    sub_gen: HashMap<PaneId, u64>,
    /// Global generation bumped on disconnect (`clear()`).
    clear_gen: u64,
}

impl Subscriptions {
    fn remove_warm(&mut self, pane: PaneId) {
        self.warm_order.retain(|&p| p != pane);
    }

    fn is_warm(&self, pane: PaneId) -> bool {
        self.warm_order.contains(&pane)
    }

    fn bump_gen(&mut self, pane: PaneId) {
        let g = self.sub_gen.entry(pane).or_insert(0);
        *g = g.wrapping_add(1);
    }

    fn next_gen(&self, pane: PaneId) -> (u64, u64) {
        (
            self.clear_gen,
            self.sub_gen
                .get(&pane)
                .copied()
                .unwrap_or(0)
                .wrapping_add(1),
        )
    }

    fn gen_of(&self, pane: PaneId) -> (u64, u64) {
        (
            self.clear_gen,
            self.sub_gen.get(&pane).copied().unwrap_or(0),
        )
    }

    fn note_subscribe_sent(&mut self, pane: PaneId) {
        self.discard_attach.remove(&pane);
        self.fallback_sent.remove(&pane);
        self.pending_attach.insert(pane);
        self.bump_gen(pane);
    }

    fn note_unsubscribe_sent(&mut self, pane: PaneId) {
        if self.pending_attach.remove(&pane) {
            self.discard_attach.insert(pane);
        }
        self.fallback_sent.remove(&pane);
        self.bump_gen(pane);
    }

    fn remove_pane(&mut self, pane: PaneId) {
        self.active.remove(&pane);
        self.remove_warm(pane);
        self.subscribed.remove(&pane);
        self.pending_attach.remove(&pane);
        self.discard_attach.remove(&pane);
        self.fallback_sent.remove(&pane);
        self.bump_gen(pane);
    }

    fn clear(&mut self) {
        self.active.clear();
        self.warm_order.clear();
        self.subscribed.clear();
        self.pending_attach.clear();
        self.discard_attach.clear();
        self.fallback_sent.clear();
        self.sub_gen.clear();
        self.clear_gen = self.clear_gen.wrapping_add(1);
    }

    fn evict_excess(&mut self, shared: &Shared, client: &Client) {
        while self.warm_order.len() > self.warm_limit {
            let Some(old) = self.warm_order.pop_front() else {
                break;
            };
            let was_subscribed = self.subscribed.remove(&old);
            shared.pending_replays.lock().remove(&old);
            shared.pending_replays_cv.notify_all();
            let old_entry = {
                let mut locals = shared.locals.lock();
                let removed = locals.remove(&old);
                shared.published_blocks.lock().remove(&old);
                shared.published_flow.lock().remove(&old);
                removed
            };
            if let Some(old_entry) = old_entry {
                old_entry.cancel_warm(&shared.warm_queued_bytes);
            }
            shared.retained_pending.lock().remove(&old);
            shared.pending_attach_chunks.lock().remove(&old);
            sync_timer_worker().cancel_pane(shared.id, old);
            if was_subscribed {
                self.note_unsubscribe_sent(old);
                send_checked(client, Request::Unsubscribe { pane: old });
            }
        }
    }
}

#[derive(Default)]
struct LockedGrid {
    active_locks: usize,
    current: Option<ArcMutexGuard<RawMutex, Grid>>,
    retired: Vec<ArcMutexGuard<RawMutex, Grid>>,
}

#[derive(Default)]
struct LockedImage {
    active_locks: usize,
    retained: Vec<Arc<ImageSlot>>,
}

static NEXT_CLIENT_ID: AtomicU64 = AtomicU64::new(1);

struct AttachChunks {
    size: PaneSize,
    next_seq: u32,
    total: u32,
    data: Vec<u8>,
    before_gen: (u64, u64),
}

const MAX_PENDING_REPLAY_BYTES: usize = 16 * 1024 * 1024;

enum TrailingEvent {
    Output(Vec<u8>),
    Resized(PaneSize),
    AttachDelta { seq: u64, data: Vec<u8> },
}

struct PendingReplay {
    token: u64,
    before_gen: (u64, u64),
    trailing: VecDeque<TrailingEvent>,
    trailing_bytes: usize,
    overflowed: bool,
}

#[derive(Clone, Debug)]
enum PublishedBlocksPayload {
    Static(Arc<String>),
    /// Pre-serialized JSON array split around the running block's `"duration_ms":` value
    /// (`prefix + duration_ms + suffix`) so both key-change warm-resubscribes and 1 Hz elapsed
    /// refreshes splice a fresh live duration in O(1) without re-collecting or re-serializing
    /// the entire block list. `last_served_duration_ms` ratchets monotonically so returning to a
    /// warm pane during a synchronized-update hold never jumps the timer backward.
    WithRunning {
        prefix: Arc<String>,
        suffix: Arc<String>,
        block_id: u64,
        last_served_duration_ms: Arc<AtomicU64>,
    },
}

impl PublishedBlocksPayload {
    fn from_blocks(blocks: &[CommandBlockView]) -> Self {
        if let Some((last, init)) = blocks.split_last()
            && last.phase == BlockPhase::Running
            && let Some(captured_duration_ms) = last.duration_ms
            && let serde_json::Value::Object(mut obj) = command_block_view_json(last)
        {
            obj.remove("duration_ms");
            let mut last_without_dur = serde_json::Value::Object(obj).to_string();
            if last_without_dur.pop() == Some('}') {
                let mut prefix = String::from("[");
                for (i, b) in init.iter().enumerate() {
                    if i > 0 {
                        prefix.push(',');
                    }
                    prefix.push_str(&command_block_view_json(b).to_string());
                }
                if !init.is_empty() {
                    prefix.push(',');
                }
                prefix.push_str(&last_without_dur);
                prefix.push_str(",\"duration_ms\":");
                return Self::WithRunning {
                    prefix: Arc::new(prefix),
                    suffix: Arc::new("}]".to_owned()),
                    block_id: last.id,
                    last_served_duration_ms: Arc::new(AtomicU64::new(captured_duration_ms)),
                };
            }
        }
        let arr: Vec<serde_json::Value> = blocks.iter().map(command_block_view_json).collect();
        Self::Static(Arc::new(serde_json::Value::Array(arr).to_string()))
    }

    fn render(&self, live_running: Option<(u64, u64)>) -> String {
        match self {
            Self::Static(json) => json.as_str().to_owned(),
            Self::WithRunning {
                prefix,
                suffix,
                block_id,
                last_served_duration_ms,
            } => {
                let dur = match live_running {
                    Some((live_id, live_dur)) if live_id == *block_id => {
                        let prev = last_served_duration_ms.fetch_max(live_dur, Ordering::AcqRel);
                        prev.max(live_dur)
                    }
                    _ => last_served_duration_ms.load(Ordering::Acquire),
                };
                format!("{prefix}{dur}{suffix}")
            }
        }
    }
}

#[derive(Clone, Debug)]
struct PublishedBlocksState {
    local_id: u64,
    term_blocks_gen: u64,
    display_offset: usize,
    grid_blocks_gen: u64,
    alt_screen: bool,
    sync_held: bool,
    payload: Option<PublishedBlocksPayload>,
}

#[derive(Clone, Debug)]
struct PublishedFlowState {
    token: u64,
    local_id: u64,
    term_flow_gen: u64,
    display_offset: usize,
    alt_screen: bool,
    json: Option<Arc<str>>,
}

struct Shared {
    pub(crate) id: u64,
    grids: Mutex<HashMap<PaneId, Arc<Mutex<Grid>>>>,
    published_blocks: Mutex<HashMap<PaneId, PublishedBlocksState>>,
    blocks_capture_toggle_mu: Mutex<()>,
    blocks_capture_enabled: AtomicBool,
    published_flow: Mutex<HashMap<PaneId, PublishedFlowState>>,
    next_flow_token: AtomicU64,
    locked: Mutex<HashMap<PaneId, LockedGrid>>,
    images: Mutex<HashMap<(PaneId, u32), Arc<ImageSlot>>>,
    locked_images: Mutex<HashMap<ImageKey, LockedImage>>,
    locals: Mutex<HashMap<PaneId, Arc<LocalEntry>>>,
    retained_pending: Mutex<HashMap<PaneId, Arc<LocalEntry>>>,
    subs: Mutex<Subscriptions>,
    pending_replays: Mutex<HashMap<PaneId, PendingReplay>>,
    pending_replays_cv: Condvar,
    next_replay_token: AtomicU64,
    pending_attach_chunks: Mutex<HashMap<PaneId, AttachChunks>>,
    warm_queued_bytes: AtomicUsize,
    warm_cancelled: AtomicBool,
    engine: Mutex<Engine>,
    engine_gen: AtomicU64,
    retention_key: Mutex<Option<String>>,
    daemon_pid: AtomicU32,
    delta_attach: AtomicBool,
    client: OnceLock<Weak<Client>>,
}

impl Default for Shared {
    fn default() -> Self {
        Self {
            id: NEXT_CLIENT_ID.fetch_add(1, Ordering::Relaxed),
            grids: Default::default(),
            published_blocks: Default::default(),
            blocks_capture_toggle_mu: Mutex::new(()),
            blocks_capture_enabled: AtomicBool::new(true),
            published_flow: Default::default(),
            next_flow_token: AtomicU64::new(1),
            locked: Default::default(),
            images: Default::default(),
            locked_images: Default::default(),
            locals: Default::default(),
            retained_pending: Default::default(),
            subs: Default::default(),
            pending_replays: Default::default(),
            pending_replays_cv: Condvar::new(),
            next_replay_token: AtomicU64::new(1),
            pending_attach_chunks: Default::default(),
            warm_queued_bytes: AtomicUsize::new(0),
            warm_cancelled: AtomicBool::new(false),
            engine: Mutex::new(Engine {
                cfg: thurm_config::Config::load().unwrap_or_default(),
                dark: true,
                preview: None,
            }),
            engine_gen: AtomicU64::new(0),
            retention_key: Mutex::new(None),
            daemon_pid: AtomicU32::new(0),
            delta_attach: AtomicBool::new(false),
            client: OnceLock::new(),
        }
    }
}

impl Drop for Shared {
    fn drop(&mut self) {
        self.warm_cancelled.store(true, Ordering::Release);
        warm_worker().cancel_client(self.id);
        sync_timer_worker().cancel_client(self.id);
    }
}

impl Shared {
    fn local_entry(&self, pane: PaneId) -> Option<Arc<LocalEntry>> {
        self.locals.lock().get(&pane).cloned()
    }

    #[cfg(test)]
    fn wait_pending_replays(&self) {
        let mut replays = self.pending_replays.lock();
        while !replays.is_empty() {
            self.pending_replays_cv.wait(&mut replays);
        }
    }

    #[cfg(test)]
    fn wait_warm_idle(&self) {
        warm_worker().wait_client(self.id);
    }

    fn set_retention_key(&self, key: Option<String>) {
        *self.retention_key.lock() = key.filter(|s| !s.is_empty());
    }

    /// Moves all local terminals carrying a valid sequence number into [`RETAINED_PANES`] on
    /// disconnect so a prompt reconnect can catch up with `SubscribeSince`. Never blocks or holds
    /// `RETAINED_PANES` across `Shared`/`LocalEntry` locks, and is a no-op when no panes were
    /// attached (preserving Happy-Eyeballs loser disconnects).
    fn stash_retained(&self) {
        let mut entries: Vec<(PaneId, Arc<LocalEntry>)> = {
            let mut locals = self.locals.lock();
            let drained = locals.drain().collect();
            self.published_blocks.lock().clear();
            self.published_flow.lock().clear();
            drained
        };
        entries.extend(self.retained_pending.lock().drain());
        if entries.is_empty() {
            return;
        }
        for (_, entry) in &entries {
            entry.cancel_warm(&self.warm_queued_bytes);
        }
        if !self.delta_attach.load(Ordering::Acquire) {
            return;
        }
        let daemon_pid = self.daemon_pid.load(Ordering::Acquire);
        let Some(retention_key) = self.retention_key.lock().clone() else {
            return;
        };
        if retention_key.is_empty() || daemon_pid == 0 {
            return;
        }
        let mut ready = Vec::with_capacity(entries.len());
        for (pane, entry) in entries {
            let mut guard = entry.pane.lock();
            let Some(mut local) = guard.take() else {
                continue;
            };
            drop(guard);
            if local.seq.is_none() {
                continue;
            }
            local.view = ClientView::new();
            entry.compress_scheduled.store(false, Ordering::Release);
            ready.push((pane, LocalEntry::new(local)));
        }
        if ready.is_empty() {
            return;
        }
        let now = Instant::now();
        let mut map = retained_panes().lock();
        for (pane, entry) in ready {
            map.insert(
                (retention_key.clone(), daemon_pid, pane),
                RetainedPane {
                    entry,
                    retained_at: now,
                },
            );
        }
        prune_retained_locked(&mut map);
    }

    fn is_warm(&self, pane: PaneId) -> bool {
        self.subs.lock().is_warm(pane)
    }

    /// Active (non-warm) subscribed panes that currently have a local terminal copy.
    fn active_panes(&self) -> Vec<PaneId> {
        let subs = self.subs.lock();
        self.locals
            .lock()
            .keys()
            .copied()
            .filter(|p| !subs.is_warm(*p))
            .collect()
    }

    /// Show the panes in the light or dark variant of the theme, returning the active panes that
    /// need repainting when it changed.
    fn set_dark_panes(&self, dark: bool) -> Option<Vec<PaneId>> {
        let changed = std::mem::replace(&mut self.engine.lock().dark, dark) != dark;
        changed.then(|| self.reload_engine(false))
    }

    fn reload_engine(&self, reload_file: bool) -> Vec<PaneId> {
        let cfg = {
            let mut e = self.engine.lock();
            if reload_file && let Ok(c) = thurm_config::Config::load() {
                e.cfg = c;
                // Choosing a theme saves it and reloads: the preview has served its purpose.
                e.preview = None;
            }
            self.engine_gen.fetch_add(1, Ordering::Release);
            e.engine_config()
        };
        let entries: Vec<Arc<LocalEntry>> = self.locals.lock().values().cloned().collect();
        for entry in entries {
            let mut guard = entry.pane.lock();
            let Some(l) = guard.as_mut() else {
                continue;
            };
            l.term.set_config(cfg.clone());
            l.view.invalidate();
            entry.sync_key_state(&mut l.term);
        }
        self.active_panes()
    }
}

pub struct thurm_client {
    client: Arc<Client>,
    shared: Arc<Shared>,
    on_event: thurm_event_cb,
    on_frame: thurm_frame_cb,
    ctx: Arc<CallbackCtx>,
    /// Transport-agnostic opener for secondary streams (`StreamOpen` / transfers / forwards).
    opener: Option<Arc<dyn ::thurm_client::stream::StreamOpener>>,
    #[cfg(feature = "desktop")]
    direct_host_name: Option<String>,
    /// What carries the connection when it is not a plain socket (the SSH/Mosh `Direct` server
    /// or iOS SSH/tailnet session); dropped after `client`.
    _transport: Option<Box<dyn std::any::Any + Send>>,
}

impl Drop for thurm_client {
    fn drop(&mut self) {
        self.shared.warm_cancelled.store(true, Ordering::Release);
        self.shared.stash_retained();
        warm_worker().cancel_client(self.shared.id);
        sync_timer_worker().cancel_client(self.shared.id);
        #[cfg(feature = "desktop")]
        if let Some(name) = self.direct_host_name.take() {
            remote::direct_disconnected(&name, self.shared.id);
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Ctx(pub(crate) *mut c_void);
unsafe impl Send for Ctx {}
unsafe impl Sync for Ctx {}

/// Shared owner of the caller's opaque `ctx` pointer across the client handle, reader callbacks,
/// and background sync-flush tasks. Runs the optional `on_drop` hook once when the last reference
/// drops so callers never leak or prematurely free `ctx`. On a failed connection attempt,
/// [`CallbackCtx::detach`] waits for any in-flight callback to exit and clears the pointer so
/// lingering background threads can never invoke a callback with `ctx` after connect returns NULL.
struct CallbackCtx {
    raw: parking_lot::RwLock<Option<Ctx>>,
    on_drop: Mutex<thurm_ctx_drop_cb>,
}

impl CallbackCtx {
    fn new(raw: *mut c_void) -> Arc<Self> {
        Arc::new(Self {
            raw: parking_lot::RwLock::new(Some(Ctx(raw))),
            on_drop: Mutex::new(None),
        })
    }

    fn with_ptr<R>(&self, f: impl FnOnce(*mut c_void) -> R) -> Option<R> {
        let guard = self.raw.read();
        guard.map(|c| f(c.0))
    }

    fn detach(&self) {
        *self.raw.write() = None;
    }

    fn set_on_drop(&self, cb: thurm_ctx_drop_cb) {
        *self.on_drop.lock() = cb;
    }
}

impl Drop for CallbackCtx {
    fn drop(&mut self) {
        if let (Some(cb), Some(raw)) = (*self.on_drop.get_mut(), *self.raw.get_mut()) {
            unsafe { cb(raw.0) };
        }
    }
}

fn emit_json(cb: thurm_event_cb, ctx: &CallbackCtx, json: &str) {
    if let (Some(cb), Ok(s)) = (cb, CString::new(json)) {
        ctx.with_ptr(|ptr| unsafe { cb(ptr, s.as_ptr()) });
    }
}

pub(crate) unsafe fn opt_str<'a>(p: *const c_char) -> Option<&'a str> {
    if p.is_null() {
        None
    } else {
        unsafe { CStr::from_ptr(p) }.to_str().ok()
    }
}

pub(crate) fn into_c(s: String) -> *mut c_char {
    CString::new(s.replace('\0', ""))
        .unwrap_or_default()
        .into_raw()
}

pub(crate) fn direct_failure_json(
    kind: &str,
    message: impl std::fmt::Display,
    fingerprint: Option<&str>,
    url: Option<&str>,
) -> String {
    let mut obj = serde_json::json!({
        "kind": kind,
        "message": message.to_string(),
        "fingerprint": fingerprint,
    });
    if let Some(u) = url {
        obj["url"] = serde_json::Value::String(u.to_owned());
    }
    obj.to_string()
}

pub(crate) fn map_direct_connect_error(e: &thurm_direct::DirectError) -> String {
    let (kind, fingerprint, url) = match e {
        thurm_direct::DirectError::UnknownHostKey(k) => ("unknown_host_key", Some(k.as_str()), None),
        thurm_direct::DirectError::HostKeyChanged(k) => ("host_key_changed", Some(k.as_str()), None),
        thurm_direct::DirectError::UnsupportedHostCertificate
        | thurm_direct::DirectError::UnsupportedHostKey(_) => ("unsupported_host_key", None, None),
        thurm_direct::DirectError::KeyRejected => ("key_rejected", None, None),
        thurm_direct::DirectError::PasswordRejected => ("password_rejected", None, None),
        thurm_direct::DirectError::ImportedKeyRejected => ("imported_key_rejected", None, None),
        thurm_direct::DirectError::PassphraseRequired => ("passphrase_required", None, None),
        thurm_direct::DirectError::BadPassphrase => ("bad_passphrase", None, None),
        thurm_direct::DirectError::UnsupportedKey(_) => ("unsupported_key", None, None),
        thurm_direct::DirectError::InvalidKey(_) => ("invalid_key", None, None),
        thurm_direct::DirectError::UnsafeAgentSocket(_) => ("unsafe_agent_socket", None, None),
        thurm_direct::DirectError::AgentUnavailable(_) => ("agent_unavailable", None, None),
        thurm_direct::DirectError::AuthCancelled => ("auth_cancelled", None, None),
        thurm_direct::DirectError::AuthFailed(_) => ("auth_failed", None, None),
        thurm_direct::DirectError::Failed(_) => ("failed", None, None),
        thurm_direct::DirectError::TailscaleCheckRequired(u) => {
            ("tailscale_check_required", None, Some(u.as_str()))
        }
    };
    direct_failure_json(kind, e, fingerprint, url)
}

pub(crate) fn error_json(e: impl std::fmt::Display) -> String {
    serde_json::json!({ "error": e.to_string() }).to_string()
}

/// Ignores `SIGPIPE` once per process when its disposition is still `SIG_DFL`, so broken
/// pipes/sockets return `EPIPE` instead of killing host processes (like `Thurm.app` on macOS
/// or iOS) without overriding an explicit handler installed by an embedding host.
pub(crate) fn ignore_sigpipe() {
    #[cfg(unix)]
    {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            // SAFETY: `sigaction` with a null `act` pointer only queries the current disposition;
            // installing `SIG_IGN` when it is `SIG_DFL` matches Rust's standard runtime default
            // while preserving any host-installed handler.
            unsafe {
                let mut cur: libc::sigaction = std::mem::zeroed();
                if libc::sigaction(libc::SIGPIPE, std::ptr::null(), &mut cur) == 0
                    && cur.sa_sigaction == libc::SIG_DFL
                {
                    libc::signal(libc::SIGPIPE, libc::SIG_IGN);
                }
            }
        });
    }
}

/// Opt-in flag for `thurm_connect_with_flags` and `thurm_connect_socket_with_flags`: advertises
/// [`thurm_proto::CAP_PANE_UID`] so pane snapshots and undo replies carry non-reused pane UIDs.
pub const THURM_CONNECT_FLAG_PANE_UID: u64 = 1 << 0;

/// Opt-in flag for `thurm_connect_with_flags`, `thurm_connect_socket_with_flags`, and
/// `thurm_direct_connect_host_with_flags`: advertises [`thurm_proto::CAP_AGENT_STATUS_SINCE`] so
/// pane snapshots carry `status_since_ms`.
pub const THURM_CONNECT_FLAG_AGENT_STATUS_SINCE: u64 = 1 << 1;

pub(crate) const KNOWN_CONNECT_FLAGS: u64 =
    THURM_CONNECT_FLAG_PANE_UID | THURM_CONNECT_FLAG_AGENT_STATUS_SINCE;

fn validate_connect_flags(flags: u64, err: *mut *mut c_char) -> bool {
    if flags & !KNOWN_CONNECT_FLAGS != 0 {
        if !err.is_null() {
            unsafe { *err = into_c(format!("unknown connect flags: {flags:#x}")) };
        }
        return false;
    }
    true
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_connect(
    daemon_path: *const c_char,
    client_name: *const c_char,
    on_event: thurm_event_cb,
    on_frame: thurm_frame_cb,
    ctx: *mut c_void,
    err: *mut *mut c_char,
) -> *mut thurm_client {
    unsafe {
        thurm_connect_with_flags(daemon_path, client_name, 0, on_event, on_frame, ctx, err)
    }
}

/// Like `thurm_connect`, with optional capability opt-in flags (`THURM_CONNECT_FLAG_*`).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_connect_with_flags(
    daemon_path: *const c_char,
    client_name: *const c_char,
    flags: u64,
    on_event: thurm_event_cb,
    on_frame: thurm_frame_cb,
    ctx: *mut c_void,
    err: *mut *mut c_char,
) -> *mut thurm_client {
    crate::ignore_sigpipe();
    if !validate_connect_flags(flags, err) {
        return std::ptr::null_mut();
    }
    let socket = thurm_config::socket_path();
    #[cfg(feature = "desktop")]
    let caps: &[&str] = &[
        thurm_proto::CAP_EXT_UI,
        thurm_proto::CAP_EXT_FORWARDS,
        thurm_proto::CAP_BROWSER,
        thurm_proto::CAP_EXT_OPEN_APP,
        thurm_proto::CAP_PLUGIN_BLOCK_LAYOUT,
    ];
    #[cfg(not(feature = "desktop"))]
    let caps: &[&str] = &[thurm_proto::CAP_EXT_UI, thurm_proto::CAP_EXT_FORWARDS];
    unsafe {
        // This Mac's daemon only: what a remote host's plugins ask goes to its own users.
        connect_to(
            caps,
            flags,
            socket,
            daemon_path,
            client_name,
            on_event,
            on_frame,
            ctx,
            None,
            false,
            err,
        )
    }
}

/// Like `thurm_connect`, to the daemon on `socket` (a remote host's, through its tunnel).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_connect_socket(
    socket: *const c_char,
    daemon_path: *const c_char,
    client_name: *const c_char,
    on_event: thurm_event_cb,
    on_frame: thurm_frame_cb,
    ctx: *mut c_void,
    err: *mut *mut c_char,
) -> *mut thurm_client {
    unsafe {
        thurm_connect_socket_with_flags(
            socket,
            daemon_path,
            client_name,
            0,
            on_event,
            on_frame,
            ctx,
            err,
        )
    }
}

/// Like `thurm_connect_socket`, with optional capability opt-in flags (`THURM_CONNECT_FLAG_*`).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_connect_socket_with_flags(
    socket: *const c_char,
    daemon_path: *const c_char,
    client_name: *const c_char,
    flags: u64,
    on_event: thurm_event_cb,
    on_frame: thurm_frame_cb,
    ctx: *mut c_void,
    err: *mut *mut c_char,
) -> *mut thurm_client {
    crate::ignore_sigpipe();
    if !validate_connect_flags(flags, err) {
        return std::ptr::null_mut();
    }
    let Some(socket) = (unsafe { opt_str(socket) }) else {
        if !err.is_null() {
            unsafe { *err = into_c("no socket".into()) };
        }
        return std::ptr::null_mut();
    };
    let socket = std::path::PathBuf::from(socket);
    unsafe {
        connect_to(
            remote_capabilities(),
            flags,
            socket,
            daemon_path,
            client_name,
            on_event,
            on_frame,
            ctx,
            Some(std::time::Duration::from_secs(15)),
            true,
            err,
        )
    }
}

/// What a remote connection says in `Hello` besides the build's capabilities. Both tailnet
/// relays and desktop ssh tunnels (`-o Compression=no`) leave compression to the inner protocol
/// (`CAP_DEFLATE`), the desktop app hears a remote host's ports to forward them,
/// [`CAP_PASSIVE_UI`] marks the tunnel as a passive monitor that does not own layouts on the
/// remote daemon, and [`CAP_REMOTE_EXT_UI`] opts in to running remote plugin actions and
/// answering their UI prompts locally.
fn remote_capabilities() -> &'static [&'static str] {
    #[cfg(feature = "desktop")]
    {
        &[
            thurm_proto::CAP_DEFLATE,
            thurm_proto::CAP_DEFLATE_V2,
            thurm_proto::CAP_PORT_EVENTS,
            thurm_proto::CAP_PORT_EVENTS_V2,
            thurm_proto::CAP_PASSIVE_UI,
            thurm_proto::CAP_REMOTE_EXT_UI,
            thurm_proto::CAP_BROWSER,
            thurm_proto::CAP_EXT_OPEN_APP,
            thurm_proto::CAP_PLUGIN_BLOCK_LAYOUT,
        ]
    }
    #[cfg(not(feature = "desktop"))]
    {
        &[thurm_proto::CAP_PASSIVE_UI]
    }
}

#[allow(clippy::too_many_arguments)]
unsafe fn connect_to(
    capabilities: &[&str],
    flags: u64,
    socket: std::path::PathBuf,
    daemon_path: *const c_char,
    client_name: *const c_char,
    on_event: thurm_event_cb,
    on_frame: thurm_frame_cb,
    ctx: *mut c_void,
    hello_timeout: Option<std::time::Duration>,
    keepalive: bool,
    err: *mut *mut c_char,
) -> *mut thurm_client {
    let daemon = unsafe { opt_str(daemon_path) }.map(Path::new);
    let name = unsafe { opt_str(client_name) }
        .unwrap_or("Thurm.app")
        .to_owned();
    let mut capabilities = capabilities.to_vec();
    capabilities.push(thurm_proto::CAP_AGENT_ACTIVITY);
    if flags & THURM_CONNECT_FLAG_PANE_UID != 0 {
        capabilities.push(thurm_proto::CAP_PANE_UID);
    }
    if flags & THURM_CONNECT_FLAG_AGENT_STATUS_SINCE != 0 {
        capabilities.push(thurm_proto::CAP_AGENT_STATUS_SINCE);
    }
    capabilities.push(thurm_proto::CAP_PENDING_PROMPT);
    capabilities.push(thurm_proto::CAP_CLIP_SPOOL);
    let streams_on = socket.clone();
    let connected = new_connection(on_event, on_frame, ctx, |on_ev, on_disc| {
        Client::connect_with_timeout(
            ConnectOptions {
                socket,
                spawn_daemon: daemon,
                client_name: &name,
                ui: true,
            },
            &capabilities,
            hello_timeout,
            on_ev,
            on_disc,
        )
        .map(|c| {
            if keepalive {
                c.enable_keepalive(
                    std::time::Duration::from_secs(15),
                    std::time::Duration::from_secs(45),
                );
            }
            (c, None)
        })
        .map_err(|e| e.to_string())
    });
    match connected {
        Ok(client) => {
            unsafe {
                (*client)
                    .shared
                    .set_retention_key(Some(format!("socket:{}", streams_on.display())));
                (*client).opener = Some(Arc::new(::thurm_client::stream::UnixSocketOpener(
                    streams_on,
                )));
            }
            client
        }
        Err(e) => {
            if !err.is_null() {
                unsafe { *err = into_c(e) };
            }
            std::ptr::null_mut()
        }
    }
}

type Transport = Option<Box<dyn std::any::Any + Send>>;

/// A `thurm_client` for the connection `connect` makes with the event and disconnect handlers
/// it is given.
fn new_connection(
    on_event: thurm_event_cb,
    on_frame: thurm_frame_cb,
    ctx: *mut c_void,
    connect: impl FnOnce(
        Box<dyn Fn(Event) + Send>,
        Box<dyn FnOnce() + Send>,
    ) -> Result<(Arc<Client>, Transport), String>,
) -> Result<*mut thurm_client, String> {
    new_connection_impl(on_event, on_frame, ctx, None, connect)
}

#[cfg(feature = "desktop")]
pub(crate) fn new_direct_host_connection(
    host_name: String,
    on_event: thurm_event_cb,
    on_frame: thurm_frame_cb,
    ctx: *mut c_void,
    connect: impl FnOnce(
        u64,
        Box<dyn Fn(Event) + Send>,
        Box<dyn FnOnce() + Send>,
    ) -> Result<(Arc<Client>, Transport), String>,
) -> Result<*mut thurm_client, String> {
    let shared = Arc::new(Shared::default());
    let conn_id = shared.id;
    let ctx = CallbackCtx::new(ctx);
    let events_shared = shared.clone();
    let ev_ctx = ctx.clone();
    let on_ev = move |ev: Event| {
        let handled = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            handle_event(&events_shared, ev, on_event, on_frame, &ev_ctx)
        }));
        if handled.is_err() {
            log::error!("an event from the daemon panicked the app's handler");
        }
    };
    let disc_shared = shared.clone();
    let disc_ctx = ctx.clone();
    let disc_host = host_name.clone();
    let on_disc = move || {
        disc_shared.warm_cancelled.store(true, Ordering::Release);
        disc_shared.subs.lock().clear();
        disc_shared.pending_replays.lock().clear();
        disc_shared.pending_replays_cv.notify_all();
        disc_shared.pending_attach_chunks.lock().clear();
        disc_shared.stash_retained();
        warm_worker().cancel_client(disc_shared.id);
        sync_timer_worker().cancel_client(disc_shared.id);
        remote::direct_disconnected(&disc_host, disc_shared.id);
        emit_json(on_event, &disc_ctx, "\"Disconnected\"");
    };
    let (client, transport) = match connect(conn_id, Box::new(on_ev), Box::new(on_disc)) {
        Ok(pair) => pair,
        Err(e) => {
            ctx.detach();
            return Err(e);
        }
    };
    let _ = shared.client.set(Arc::downgrade(&client));
    shared.delta_attach.store(
        client.has_capability(thurm_proto::CAP_DELTA_ATTACH),
        Ordering::Release,
    );
    let daemon_pid = client
        .hello
        .lock()
        .as_ref()
        .and_then(|r| match r {
            Response::Hello { daemon_pid, .. } => Some(*daemon_pid),
            _ => None,
        })
        .unwrap_or(0);
    shared.daemon_pid.store(daemon_pid, Ordering::Release);
    Ok(Box::into_raw(Box::new(thurm_client {
        client,
        shared,
        on_event,
        on_frame,
        ctx,
        opener: None,
        direct_host_name: Some(host_name),
        _transport: transport,
    })))
}

fn new_connection_impl(
    on_event: thurm_event_cb,
    on_frame: thurm_frame_cb,
    ctx: *mut c_void,
    direct_host_name: Option<String>,
    connect: impl FnOnce(
        Box<dyn Fn(Event) + Send>,
        Box<dyn FnOnce() + Send>,
    ) -> Result<(Arc<Client>, Transport), String>,
) -> Result<*mut thurm_client, String> {
    #[cfg(not(feature = "desktop"))]
    let _ = direct_host_name;
    let shared = Arc::new(Shared::default());
    let ctx = CallbackCtx::new(ctx);
    let events_shared = shared.clone();
    let ev_ctx = ctx.clone();
    // A panic here would end the connection's reader thread (and with it the pane updates).
    let on_ev = move |ev: Event| {
        let handled = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            handle_event(&events_shared, ev, on_event, on_frame, &ev_ctx)
        }));
        if handled.is_err() {
            log::error!("an event from the daemon panicked the app's handler");
        }
    };
    let disc_shared = shared.clone();
    let disc_ctx = ctx.clone();
    let on_disc = move || {
        disc_shared.warm_cancelled.store(true, Ordering::Release);
        disc_shared.subs.lock().clear();
        disc_shared.pending_replays.lock().clear();
        disc_shared.pending_replays_cv.notify_all();
        disc_shared.pending_attach_chunks.lock().clear();
        disc_shared.stash_retained();
        warm_worker().cancel_client(disc_shared.id);
        sync_timer_worker().cancel_client(disc_shared.id);
        emit_json(on_event, &disc_ctx, "\"Disconnected\"");
    };
    let (client, transport) = match connect(Box::new(on_ev), Box::new(on_disc)) {
        Ok(pair) => pair,
        Err(e) => {
            ctx.detach();
            return Err(e);
        }
    };
    let _ = shared.client.set(Arc::downgrade(&client));
    shared.delta_attach.store(
        client.has_capability(thurm_proto::CAP_DELTA_ATTACH),
        Ordering::Release,
    );
    let daemon_pid = client
        .hello
        .lock()
        .as_ref()
        .and_then(|r| match r {
            Response::Hello { daemon_pid, .. } => Some(*daemon_pid),
            _ => None,
        })
        .unwrap_or(0);
    shared.daemon_pid.store(daemon_pid, Ordering::Release);
    Ok(Box::into_raw(Box::new(thurm_client {
        client,
        shared,
        on_event,
        on_frame,
        ctx,
        opener: None,
        #[cfg(feature = "desktop")]
        direct_host_name,
        _transport: transport,
    })))
}

const WRITE_TEMP_FILE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

fn write_temp_file_with_timeout(
    client: &Client,
    name: String,
    data: Vec<u8>,
    timeout: std::time::Duration,
) -> Result<String, String> {
    match client.request_timeout(Request::WriteTempFile { name, data }, Some(timeout)) {
        Ok(Response::Text(path)) => Ok(path),
        Ok(other) => Err(format!("unexpected response {other:?}")),
        Err(e) => Err(e.to_string()),
    }
}

/// Writes `data` to a new private file in the daemon's runtime directory (on the daemon's
/// machine) and returns its path, or NULL with `err` set. Free the result.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_write_temp_file(
    client: *mut thurm_client,
    name: *const c_char,
    data: *const u8,
    len: usize,
    err: *mut *mut c_char,
) -> *mut c_char {
    let fail = |e: String| {
        if !err.is_null() {
            unsafe { *err = into_c(e) };
        }
        std::ptr::null_mut()
    };
    let Some(c) = (unsafe { client_ref(client) }) else {
        return fail("not connected".into());
    };
    if data.is_null() {
        return fail("no data".into());
    }
    let name = unsafe { opt_str(name) }.unwrap_or("paste.bin").to_owned();
    let data = unsafe { std::slice::from_raw_parts(data, len) }.to_vec();
    match write_temp_file_with_timeout(&c.client, name, data, WRITE_TEMP_FILE_TIMEOUT) {
        Ok(path) => into_c(path),
        Err(e) => fail(e),
    }
}

struct PoolState {
    queue: VecDeque<Box<dyn FnOnce() + Send>>,
    workers: usize,
    idle: usize,
}

pub(crate) struct BoundedPool {
    name: &'static str,
    max_workers: usize,
    max_queue: usize,
    state: Mutex<PoolState>,
    cv: Condvar,
}

impl BoundedPool {
    pub(crate) const fn new(name: &'static str, max_workers: usize, max_queue: usize) -> Self {
        Self {
            name,
            max_workers,
            max_queue,
            state: Mutex::new(PoolState {
                queue: VecDeque::new(),
                workers: 0,
                idle: 0,
            }),
            cv: Condvar::new(),
        }
    }

    pub(crate) fn try_submit(
        &'static self,
        job: impl FnOnce() + Send + 'static,
    ) -> Result<(), String> {
        self.try_submit_with(job, || {
            std::thread::Builder::new()
                .name(self.name.into())
                .spawn(move || self.worker_loop())
                .map(|_| ())
        })
    }

    /// Submits `job` without queueing behind busy workers: succeeds immediately when an idle
    /// worker is waiting or the pool has room to spawn another worker, otherwise returns
    /// `Err(job)` so callers can fall back without starving behind hung peers.
    pub(crate) fn try_submit_if_available<J>(&'static self, job: J) -> Result<(), J>
    where
        J: FnOnce() + Send + 'static,
    {
        self.try_submit_if_available_with(job, || {
            std::thread::Builder::new()
                .name(self.name.into())
                .spawn(move || self.worker_loop())
                .map(|_| ())
        })
    }

    fn try_submit_if_available_with<J, F>(&self, job: J, spawn_worker: F) -> Result<(), J>
    where
        J: FnOnce() + Send + 'static,
        F: FnOnce() -> std::io::Result<()>,
    {
        let mut st = self.state.lock();
        if st.idle <= st.queue.len() {
            if st.workers >= self.max_workers {
                return Err(job);
            }
            if spawn_worker().is_err() {
                return Err(job);
            }
            st.workers += 1;
        }
        st.queue.push_back(Box::new(job));
        self.cv.notify_one();
        Ok(())
    }

    fn try_submit_with<F>(
        &self,
        job: impl FnOnce() + Send + 'static,
        spawn_worker: F,
    ) -> Result<(), String>
    where
        F: FnOnce() -> std::io::Result<()>,
    {
        let mut st = self.state.lock();
        if st.queue.len() >= self.max_queue {
            return Err("too many pending background operations".into());
        }
        // Spawn before queueing so a spawn failure when no live worker exists never leaves an
        // unserviced job in `queue` or causes callers to double-invoke completion callbacks.
        if st.idle == 0 && st.workers < self.max_workers {
            match spawn_worker() {
                Ok(()) => st.workers += 1,
                Err(e) if st.workers == 0 => {
                    return Err(format!("cannot start worker thread: {e}"));
                }
                Err(_) => {}
            }
        }
        if st.workers == 0 {
            return Err("cannot start worker thread: pool has no workers".into());
        }
        st.queue.push_back(Box::new(job));
        self.cv.notify_one();
        Ok(())
    }

    fn worker_loop(&self) {
        const IDLE_TIMEOUT: Duration = Duration::from_secs(30);
        struct WorkerExit<'a>(&'a BoundedPool, bool);
        impl Drop for WorkerExit<'_> {
            fn drop(&mut self) {
                if !self.1 {
                    let mut st = self.0.state.lock();
                    st.workers = st.workers.saturating_sub(1);
                }
            }
        }
        let mut exit_guard = WorkerExit(self, false);
        loop {
            let job = {
                let mut st = self.state.lock();
                loop {
                    if let Some(job) = st.queue.pop_front() {
                        break Some(job);
                    }
                    st.idle += 1;
                    let timed_out = self.cv.wait_for(&mut st, IDLE_TIMEOUT).timed_out();
                    st.idle -= 1;
                    if timed_out && st.queue.is_empty() {
                        st.workers -= 1;
                        break None;
                    }
                }
            };
            let Some(job) = job else {
                exit_guard.1 = true;
                return;
            };
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
        }
    }
}

fn write_temp_pool() -> &'static BoundedPool {
    static POOL: OnceLock<BoundedPool> = OnceLock::new();
    POOL.get_or_init(|| BoundedPool::new("thurm-write-temp", 4, 64))
}

fn clipboard_answer_pool() -> &'static BoundedPool {
    static POOL: OnceLock<BoundedPool> = OnceLock::new();
    POOL.get_or_init(|| BoundedPool::new("thurm-clip-answer", 2, 64))
}

fn clipboard_read_pool() -> &'static BoundedPool {
    static POOL: OnceLock<BoundedPool> = OnceLock::new();
    POOL.get_or_init(|| BoundedPool::new("thurm-clip-read", 4, 64))
}

fn agent_media_read_pool() -> &'static BoundedPool {
    static POOL: OnceLock<BoundedPool> = OnceLock::new();
    POOL.get_or_init(|| BoundedPool::new("thurm-media-read", 4, 64))
}

fn request_async_pool() -> &'static BoundedPool {
    static POOL: OnceLock<BoundedPool> = OnceLock::new();
    POOL.get_or_init(|| BoundedPool::new("thurm-request", 16, 256))
}

const CLIPBOARD_READ_TIMEOUT: Duration = Duration::from_secs(10);

/// Asynchronously reads a byte chunk of a spooled clipboard payload (`Event::ClipboardSpoolReady`).
/// `max_bytes == 0` defaults to `CLIP_SPOOL_CHUNK_DEFAULT` (48 KiB) and clamps to
/// `CLIP_SPOOL_CHUNK_MAX` (960 KiB). On success, invokes `cb` with a non-NULL borrowed `data`
/// pointer (even when `len == 0`) and `err == NULL`. On failure, invokes `cb` with `data == NULL`
/// and a borrowed `err` string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_clipboard_read_chunk_async(
    client: *mut thurm_client,
    pane: u64,
    id: u64,
    offset: u64,
    max_bytes: u32,
    cb: thurm_clipboard_chunk_cb,
    ctx: *mut c_void,
) {
    let Some(cb) = cb else {
        return;
    };
    let reply_err = move |ctx: Ctx, msg: &str| {
        let cstr = CString::new(msg.replace('\0', " "))
            .unwrap_or_else(|_| CString::new("clipboard read failed").expect("static"));
        unsafe { cb(ctx.0, std::ptr::null(), 0, false, cstr.as_ptr()) };
    };
    let ctx = Ctx(ctx);
    let Some(c) = (unsafe { client_ref(client) }) else {
        return reply_err(ctx, "not connected");
    };
    if !c.client.has_capability(thurm_proto::CAP_CLIP_SPOOL) {
        return reply_err(ctx, "daemon does not support clip-spool");
    }
    let conn = c.client.clone();
    let direct = direct_host(c);
    let max_bytes = if max_bytes == 0 {
        thurm_proto::CLIP_SPOOL_CHUNK_DEFAULT
    } else {
        max_bytes.min(thurm_proto::CLIP_SPOOL_CHUNK_MAX)
    };
    if let Err(e) = clipboard_read_pool().try_submit(move || {
        if direct {
            return reply_err(ctx, "not available on a host without Thurm");
        }
        match conn.request_timeout(
            Request::ClipboardReadChunk {
                pane,
                id,
                offset,
                max_bytes,
            },
            Some(CLIPBOARD_READ_TIMEOUT),
        ) {
            Ok(Response::ClipboardChunk { data, eof }) => {
                let ptr = if data.is_empty() {
                    (&[] as &[u8]).as_ptr()
                } else {
                    data.as_ptr()
                };
                unsafe { cb(ctx.0, ptr, data.len(), eof, std::ptr::null()) };
            }
            Ok(other) => reply_err(ctx, &format!("unexpected response {other:?}")),
            Err(e) => reply_err(ctx, &e.to_string()),
        }
    }) {
        reply_err(ctx, &e);
    }
}

const AGENT_MEDIA_READ_TIMEOUT: Duration = Duration::from_secs(15);

/// Asynchronously reads a raw byte chunk of an [`thurm_proto::AgentMediaRef`] attachment for
/// `pane` by its 64-char SHA-256 hex `id`. `max_bytes == 0` defaults to
/// [`thurm_proto::AGENT_MEDIA_CHUNK_DEFAULT`] (256 KiB) and clamps to
/// [`thurm_proto::AGENT_MEDIA_CHUNK_MAX`] (960 KiB). Guarantees `cb` is invoked on every exit
/// path (when `cb` is non-NULL).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_read_agent_media_async(
    client: *mut thurm_client,
    pane: u64,
    id: *const c_char,
    offset: u64,
    max_bytes: u32,
    cb: thurm_agent_media_chunk_cb,
    ctx: *mut c_void,
) {
    let Some(cb) = cb else {
        return;
    };
    let reply_err = move |ctx: Ctx, msg: &str| {
        let cstr = CString::new(msg.replace('\0', " "))
            .unwrap_or_else(|_| CString::new("agent media read failed").expect("static"));
        unsafe {
            cb(
                std::ptr::null(),
                std::ptr::null(),
                0,
                0,
                false,
                cstr.as_ptr(),
                ctx.0,
            )
        };
    };
    let ctx = Ctx(ctx);
    let Some(c) = (unsafe { client_ref(client) }) else {
        return reply_err(ctx, "not connected");
    };
    let Some(id) = (unsafe { opt_str(id) }).filter(|s| !s.is_empty()) else {
        return reply_err(ctx, "invalid media id");
    };
    let id = id.to_owned();
    if !c.client.has_capability(thurm_proto::CAP_AGENT_MEDIA) {
        return reply_err(ctx, "daemon does not support agent-media");
    }
    let conn = c.client.clone();
    let direct = direct_host(c);
    let max_bytes = if max_bytes == 0 {
        thurm_proto::AGENT_MEDIA_CHUNK_DEFAULT
    } else {
        max_bytes.min(thurm_proto::AGENT_MEDIA_CHUNK_MAX)
    };
    if let Err(e) = agent_media_read_pool().try_submit(move || {
        if direct {
            return reply_err(ctx, "not available on a host without Thurm");
        }
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            conn.request_timeout(
                Request::ReadAgentMedia {
                    pane,
                    id,
                    offset,
                    max_bytes,
                },
                Some(AGENT_MEDIA_READ_TIMEOUT),
            )
        }));
        match res {
            Ok(Ok(Response::AgentMediaChunk(chunk))) => {
                let Ok(c_mime) = CString::new(chunk.mime.replace('\0', " ")) else {
                    return reply_err(ctx, "invalid media mime");
                };
                let ptr = if chunk.data.is_empty() {
                    (&[] as &[u8]).as_ptr()
                } else {
                    chunk.data.as_ptr()
                };
                unsafe {
                    cb(
                        c_mime.as_ptr(),
                        ptr,
                        chunk.data.len(),
                        chunk.total_bytes,
                        chunk.eof,
                        std::ptr::null(),
                        ctx.0,
                    )
                };
            }
            Ok(Ok(other)) => reply_err(ctx, &format!("unexpected response {other:?}")),
            Ok(Err(e)) => reply_err(ctx, &e.to_string()),
            Err(_) => reply_err(ctx, "internal error reading agent media"),
        }
    }) {
        reply_err(ctx, &e);
    }
}

/// Asynchronous variant of [`thurm_write_temp_file`]: copies `name` and `data` synchronously
/// before queuing so caller buffers can be freed on return, writes on a bounded worker pool,
/// and invokes `cb` with `{"Text":"/path/..."}` or `{"error":"..."}` (or `timeout_ms` == 0
/// defaulting to [`WRITE_TEMP_FILE_TIMEOUT`]).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_write_temp_file_async(
    client: *mut thurm_client,
    name: *const c_char,
    data: *const u8,
    len: usize,
    timeout_ms: u64,
    cb: thurm_response_cb,
    ctx: *mut c_void,
) {
    let reply = move |ctx: Ctx, out: String| {
        if let Some(cb) = cb {
            unsafe { cb(ctx.0, into_c(out)) };
        }
    };
    let ctx = Ctx(ctx);
    let Some(c) = (unsafe { client_ref(client) }) else {
        return reply(ctx, error_json("not connected"));
    };
    if data.is_null() {
        return reply(ctx, error_json("no data"));
    }
    let name = unsafe { opt_str(name) }.unwrap_or("paste.bin").to_owned();
    let data = unsafe { std::slice::from_raw_parts(data, len) }.to_vec();
    let effective_timeout_ms = if timeout_ms == 0 {
        WRITE_TEMP_FILE_TIMEOUT.as_millis() as u64
    } else {
        timeout_ms
    };
    let shared = c.shared.clone();
    let conn = c.client.clone();
    let direct = direct_host(c);
    if let Err(e) = write_temp_pool().try_submit(move || {
        let out = daemon_request(
            &shared,
            &conn,
            Request::WriteTempFile { name, data },
            effective_timeout_ms,
            direct,
        );
        reply(ctx, out);
    }) {
        reply(ctx, error_json(e));
    }
}

/// Whether `data` (`len` UTF-8 bytes) is safe to paste without confirmation.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_paste_is_safe(data: *const u8, len: usize) -> bool {
    if len == 0 {
        return true;
    }
    if data.is_null() {
        return false;
    }
    let bytes = unsafe { std::slice::from_raw_parts(data, len) };
    std::str::from_utf8(bytes).is_ok_and(thurm_term::keys::paste_is_safe)
}

/// Whether the daemon listed `cap` (a `CAP_*` name) in its answer to the Hello.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_has_capability(
    client: *mut thurm_client,
    cap: *const c_char,
) -> bool {
    let (Some(c), Some(cap)) = (unsafe { client_ref(client) }, unsafe { opt_str(cap) }) else {
        return false;
    };
    c.client.has_capability(cap)
}

/// Answers the daemon's `ClipboardQuery` `id` with `len` bytes at `data`, or refuses it when
/// `data` is NULL. Does not wait for the daemon.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_clipboard_answer(
    client: *mut thurm_client,
    id: u64,
    data: *const u8,
    len: usize,
) {
    let Some(c) = (unsafe { client_ref(client) }) else {
        return;
    };
    let data = (!data.is_null()).then(|| unsafe { std::slice::from_raw_parts(data, len) }.to_vec());
    // Up to 32 MiB over a tunnel that may be slow: written on a bounded background pool, so the
    // caller (the app's main thread) does not wait for it.
    let client = c.client.clone();
    if let Err(e) = clipboard_answer_pool().try_submit(move || {
        send_checked(&client, Request::ClipboardAnswer { id, data });
    }) {
        log::warn!("cannot send a clipboard answer: {e}");
    }
}

/// Re-read this Mac's config into the connection's terminal copies (fonts aside, colors and
/// terminal behavior): remote daemons don't send ConfigReloaded when the Mac's config changes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_reload_engine(client: *mut thurm_client) {
    if let Some(c) = unsafe { client_ref(client) } {
        for pane in c.shared.reload_engine(true) {
            fire_frame(c.on_frame, &c.ctx, pane);
        }
    }
}

/// Show the connection's panes in the light or dark variant of this device's theme, without
/// telling the daemon: unlike a `SetAppearance` request, the host (and the other devices showing
/// its panes) keep their appearance. The iPhone follows its own.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_set_local_appearance(client: *mut thurm_client, dark: bool) {
    if let Some(c) = unsafe { client_ref(client) }
        && let Some(panes) = c.shared.set_dark_panes(dark)
    {
        for pane in panes {
            fire_frame(c.on_frame, &c.ctx, pane);
        }
    }
}

fn fire_frame(on_frame: thurm_frame_cb, ctx: &CallbackCtx, pane: PaneId) {
    if let Some(cb) = on_frame {
        ctx.with_ptr(|ptr| unsafe { cb(ptr, pane) });
    }
}

const IDLE_COMPRESS_DELAY: Duration = Duration::from_millis(250);
const IDLE_COMPRESS_RETRY: Duration = Duration::from_millis(15);
const MAX_TIMERS: usize = 4096;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum TimerKind {
    SyncFlush,
    IdleCompress,
}

type TimerKey = (u64, PaneId, TimerKind);

struct TimerEntry {
    deadline: Instant,
    shared: Weak<Shared>,
    on_frame: thurm_frame_cb,
    ctx: Option<Arc<CallbackCtx>>,
}

struct TimerWorkerInner {
    mu: Mutex<HashMap<TimerKey, TimerEntry>>,
    cv: Condvar,
}

struct SyncTimerWorker {
    inner: Arc<TimerWorkerInner>,
    started: bool,
}

impl SyncTimerWorker {
    fn new() -> Self {
        let inner = Arc::new(TimerWorkerInner {
            mu: Mutex::new(HashMap::new()),
            cv: Condvar::new(),
        });
        let worker_inner = inner.clone();
        let started = match std::thread::Builder::new()
            .name("thurm-sync-timer".into())
            .spawn(move || run_sync_timer_worker(worker_inner))
        {
            Ok(_) => true,
            Err(e) => {
                log::warn!("cannot start sync timer worker: {e}");
                false
            }
        };
        Self { inner, started }
    }

    fn schedule_sync(
        &self,
        shared: &Arc<Shared>,
        pane: PaneId,
        deadline: Instant,
        on_frame: thurm_frame_cb,
        ctx: Arc<CallbackCtx>,
    ) {
        if !self.started {
            return;
        }
        let key = (shared.id, pane, TimerKind::SyncFlush);
        let mut timers = self.inner.mu.lock();
        if let Some(existing) = timers.get_mut(&key) {
            if deadline < existing.deadline {
                existing.deadline = deadline;
                self.inner.cv.notify_one();
            }
            return;
        }
        if timers.len() >= MAX_TIMERS {
            return;
        }
        timers.insert(
            key,
            TimerEntry {
                deadline,
                shared: Arc::downgrade(shared),
                on_frame,
                ctx: Some(ctx),
            },
        );
        self.inner.cv.notify_one();
    }

    fn schedule_idle_compress(
        &self,
        shared: &Arc<Shared>,
        pane: PaneId,
        deadline: Instant,
        local: &LocalEntry,
    ) {
        if !self.started {
            local.compress_scheduled.store(false, Ordering::Release);
            return;
        }
        let key = (shared.id, pane, TimerKind::IdleCompress);
        let mut timers = self.inner.mu.lock();
        if let Some(existing) = timers.get_mut(&key) {
            if deadline < existing.deadline {
                existing.deadline = deadline;
                self.inner.cv.notify_one();
            }
            return;
        }
        if timers.len() >= MAX_TIMERS {
            local.compress_scheduled.store(false, Ordering::Release);
            return;
        }
        timers.insert(
            key,
            TimerEntry {
                deadline,
                shared: Arc::downgrade(shared),
                on_frame: None,
                ctx: None,
            },
        );
        self.inner.cv.notify_one();
    }

    fn cancel_client(&self, client_id: u64) {
        let mut removed = Vec::new();
        {
            let mut timers = self.inner.mu.lock();
            let keys: Vec<TimerKey> = timers
                .keys()
                .copied()
                .filter(|k| k.0 == client_id)
                .collect();
            for k in keys {
                if let Some(v) = timers.remove(&k) {
                    removed.push(v);
                }
            }
        }
        drop(removed);
    }

    fn cancel_pane(&self, client_id: u64, pane: PaneId) {
        let mut removed = Vec::new();
        {
            let mut timers = self.inner.mu.lock();
            for kind in [TimerKind::SyncFlush, TimerKind::IdleCompress] {
                if let Some(v) = timers.remove(&(client_id, pane, kind)) {
                    removed.push(v);
                }
            }
        }
        drop(removed);
    }
}

fn sync_timer_worker() -> &'static SyncTimerWorker {
    static WORKER: OnceLock<SyncTimerWorker> = OnceLock::new();
    WORKER.get_or_init(SyncTimerWorker::new)
}

fn run_sync_timer_worker(inner: Arc<TimerWorkerInner>) {
    loop {
        let due: Vec<(TimerKey, TimerEntry)> = {
            let mut timers = inner.mu.lock();
            let Some(earliest) = timers.values().map(|e| e.deadline).min() else {
                inner.cv.wait(&mut timers);
                continue;
            };
            let now = Instant::now();
            if earliest > now {
                inner.cv.wait_for(&mut timers, earliest - now);
                continue;
            }
            let ready_keys: Vec<TimerKey> = timers
                .iter()
                .filter_map(|(&k, v)| (v.deadline <= now).then_some(k))
                .collect();
            ready_keys
                .into_iter()
                .filter_map(|k| timers.remove(&k).map(|v| (k, v)))
                .collect()
        };
        for ((_, pane, kind), entry) in due {
            let Some(shared) = entry.shared.upgrade() else {
                continue;
            };
            let Some(local) = shared.local_entry(pane) else {
                continue;
            };
            match kind {
                TimerKind::SyncFlush => {
                    let next = {
                        let mut guard = local.pane.lock();
                        let Some(l) = guard.as_mut() else {
                            continue;
                        };
                        match l.term.sync_deadline() {
                            Some(d) if d > Instant::now() => Some(d),
                            Some(_) => {
                                l.term.flush_sync();
                                l.drain(pane, &shared.images);
                                local.sync_key_state(&mut l.term);
                                l.term.sync_deadline()
                            }
                            None => None,
                        }
                    };
                    match next {
                        Some(d) => {
                            if let Some(ctx) = entry.ctx {
                                schedule_sync_flush(&shared, pane, d, entry.on_frame, ctx);
                            }
                        }
                        None => {
                            if !shared.is_warm(pane)
                                && let Some(ctx) = entry.ctx
                            {
                                fire_frame(entry.on_frame, &ctx, pane);
                            }
                        }
                    }
                }
                TimerKind::IdleCompress => {
                    let reschedule = match local.pane.try_lock() {
                        None => Some(Instant::now() + IDLE_COMPRESS_DELAY),
                        Some(mut guard) => match guard.as_mut() {
                            None => {
                                local.compress_scheduled.store(false, Ordering::Release);
                                None
                            }
                            Some(l) => {
                                let elapsed = l.term.last_output.elapsed();
                                if elapsed < IDLE_COMPRESS_DELAY {
                                    Some(Instant::now() + (IDLE_COMPRESS_DELAY - elapsed))
                                } else {
                                    let act = l.term.compression_activity();
                                    let prev = local.compress_activity.swap(act, Ordering::AcqRel);
                                    if act != prev {
                                        Some(Instant::now() + IDLE_COMPRESS_DELAY)
                                    } else {
                                        match l.term.compress_incremental() {
                                            CompressOutcome::Pending => {
                                                Some(Instant::now() + IDLE_COMPRESS_RETRY)
                                            }
                                            CompressOutcome::Complete
                                            | CompressOutcome::Unsupported => {
                                                local
                                                    .compress_scheduled
                                                    .store(false, Ordering::Release);
                                                None
                                            }
                                        }
                                    }
                                }
                            }
                        },
                    };
                    if let Some(deadline) = reschedule {
                        sync_timer_worker().schedule_idle_compress(&shared, pane, deadline, &local);
                    }
                }
            }
        }
    }
}

/// Inside a synchronized update the copy shows nothing new until it ends or times out; make
/// sure a frame is requested at the timeout even if no more output comes.
fn schedule_sync_flush(
    shared: &Arc<Shared>,
    pane: PaneId,
    deadline: Instant,
    on_frame: thurm_frame_cb,
    ctx: Arc<CallbackCtx>,
) {
    sync_timer_worker().schedule_sync(shared, pane, deadline, on_frame, ctx);
}

fn schedule_idle_compress(shared: &Arc<Shared>, pane: PaneId, local: &LocalEntry) {
    if !local.compress_scheduled.swap(true, Ordering::AcqRel) {
        sync_timer_worker().schedule_idle_compress(
            shared,
            pane,
            Instant::now() + IDLE_COMPRESS_DELAY,
            local,
        );
    }
}

struct WarmTask {
    client_id: u64,
    shared: Weak<Shared>,
    pane: PaneId,
    entry: Arc<LocalEntry>,
    on_frame: thurm_frame_cb,
    ctx: Arc<CallbackCtx>,
}

struct WarmWorkerInner {
    high: VecDeque<WarmTask>,
    normal: VecDeque<WarmTask>,
    started: bool,
    in_flight_by_client: HashMap<u64, usize>,
}

struct WarmWorker {
    mu: Mutex<WarmWorkerInner>,
    cv: Condvar,
    idle_cv: Condvar,
}

impl WarmWorker {
    fn new() -> Self {
        Self {
            mu: Mutex::new(WarmWorkerInner {
                high: VecDeque::new(),
                normal: VecDeque::new(),
                started: false,
                in_flight_by_client: HashMap::new(),
            }),
            cv: Condvar::new(),
            idle_cv: Condvar::new(),
        }
    }

    fn schedule_locked(&self, task: WarmTask, high: bool) -> Result<(), WarmTask> {
        let mut inner = self.mu.lock();
        if !inner.started {
            match std::thread::Builder::new()
                .name("thurm-warm-output".into())
                .spawn(run_warm_worker)
            {
                Ok(_) => inner.started = true,
                Err(e) => {
                    log::warn!("cannot start warm output worker: {e}");
                    return Err(task);
                }
            }
        }
        if high {
            inner.high.push_back(task);
        } else {
            inner.normal.push_back(task);
        }
        self.cv.notify_one();
        Ok(())
    }

    fn promote_locked(&self, client_id: u64, pane: PaneId) {
        let mut inner = self.mu.lock();
        let mut i = 0;
        let mut moved = false;
        while i < inner.normal.len() {
            if inner.normal[i].client_id == client_id
                && inner.normal[i].pane == pane
                && let Some(task) = inner.normal.remove(i)
            {
                inner.high.push_back(task);
                moved = true;
                continue;
            }
            i += 1;
        }
        if moved {
            self.cv.notify_one();
        }
    }

    fn cancel_client(&self, client_id: u64) {
        let mut removed = Vec::new();
        {
            let mut inner = self.mu.lock();
            let mut i = 0;
            while i < inner.high.len() {
                if inner.high[i].client_id == client_id
                    && let Some(task) = inner.high.remove(i)
                {
                    removed.push(task);
                    continue;
                }
                i += 1;
            }
            let mut i = 0;
            while i < inner.normal.len() {
                if inner.normal[i].client_id == client_id
                    && let Some(task) = inner.normal.remove(i)
                {
                    removed.push(task);
                    continue;
                }
                i += 1;
            }
            self.idle_cv.notify_all();
        }
        drop(removed);
    }

    fn finish_in_flight(&self, client_id: u64) {
        let mut inner = self.mu.lock();
        if let Some(cnt) = inner.in_flight_by_client.get_mut(&client_id) {
            *cnt = cnt.saturating_sub(1);
            if *cnt == 0 {
                inner.in_flight_by_client.remove(&client_id);
                self.idle_cv.notify_all();
            }
        }
    }

    #[cfg(test)]
    fn wait_client(&self, client_id: u64) {
        let mut inner = self.mu.lock();
        while inner
            .in_flight_by_client
            .get(&client_id)
            .copied()
            .unwrap_or(0)
            > 0
            || inner.high.iter().any(|t| t.client_id == client_id)
            || inner.normal.iter().any(|t| t.client_id == client_id)
        {
            self.idle_cv.wait(&mut inner);
        }
    }
}

fn warm_worker() -> &'static WarmWorker {
    static WORKER: OnceLock<WarmWorker> = OnceLock::new();
    WORKER.get_or_init(WarmWorker::new)
}

fn run_warm_worker() {
    let worker = warm_worker();
    loop {
        let task = {
            let mut inner = worker.mu.lock();
            loop {
                if let Some(t) = inner.high.pop_front().or_else(|| inner.normal.pop_front()) {
                    *inner.in_flight_by_client.entry(t.client_id).or_insert(0) += 1;
                    break t;
                }
                worker.cv.wait(&mut inner);
            }
        };
        let client_id = task.client_id;
        let Some(shared) = task.shared.upgrade() else {
            drop(task);
            worker.finish_in_flight(client_id);
            continue;
        };
        if shared.warm_cancelled.load(Ordering::Acquire) || task.entry.is_warm_cancelled() {
            drop(task);
            drop(shared);
            worker.finish_in_flight(client_id);
            continue;
        }
        let op = {
            let mut w = task.entry.warm.lock();
            w.scheduled = false;
            if w.cancelled {
                None
            } else if let Some(op) = w.items.pop_front() {
                let op_bytes = op.byte_len();
                w.bytes = w.bytes.saturating_sub(op_bytes);
                if op_bytes > 0 {
                    sub_atomic_sat(&shared.warm_queued_bytes, op_bytes);
                }
                w.in_flight = true;
                Some(op)
            } else {
                None
            }
        };
        let Some(op) = op else {
            drop(task);
            drop(shared);
            worker.finish_in_flight(client_id);
            continue;
        };
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            apply_warm_op(
                &shared,
                task.pane,
                &task.entry,
                op,
                task.on_frame,
                &task.ctx,
                true,
            );
        }));
        let entry = Arc::clone(&task.entry);
        let mut drop_task: Option<WarmTask> = None;
        {
            let mut w = entry.warm.lock();
            w.in_flight = false;
            let more = !w.cancelled
                && !w.items.is_empty()
                && !shared.warm_cancelled.load(Ordering::Acquire);
            let high = w.is_high;
            if more && !w.scheduled {
                w.scheduled = true;
                let mut inner = worker.mu.lock();
                if high {
                    inner.high.push_back(task);
                } else {
                    inner.normal.push_back(task);
                }
                if let Some(cnt) = inner.in_flight_by_client.get_mut(&client_id) {
                    *cnt = cnt.saturating_sub(1);
                    if *cnt == 0 {
                        inner.in_flight_by_client.remove(&client_id);
                    }
                }
                worker.cv.notify_one();
            } else {
                drop_task = Some(task);
            }
        }
        if let Some(task) = drop_task {
            drop(task);
            drop(shared);
            worker.finish_in_flight(client_id);
        }
    }
}

fn apply_warm_op(
    shared: &Arc<Shared>,
    pane: PaneId,
    local: &Arc<LocalEntry>,
    op: WarmOp,
    on_frame: thurm_frame_cb,
    ctx: &Arc<CallbackCtx>,
    from_worker: bool,
) {
    let still_live = |entry: &Arc<LocalEntry>| -> bool {
        if from_worker {
            !entry.is_warm_cancelled()
                && shared
                    .local_entry(pane)
                    .is_some_and(|cur| Arc::ptr_eq(&cur, entry))
        } else {
            true
        }
    };
    if !still_live(local) {
        return;
    }
    enum OpOutcome {
        Skip,
        Updated(Option<Instant>),
        DeltaMismatch,
    }
    let outcome = {
        let mut guard = local.pane.lock();
        let Some(l) = guard.as_mut() else {
            return;
        };
        match op {
            WarmOp::Output(data) => {
                l.term.advance(&data);
                if !from_worker || !local.is_warm_cancelled() {
                    l.drain(pane, &shared.images);
                }
                if let Some(s) = l.seq {
                    l.seq = s.checked_add(data.len() as u64);
                }
                local.sync_key_state(&mut l.term);
                OpOutcome::Updated(l.term.sync_deadline())
            }
            WarmOp::Resized(size) => {
                l.term.resize(size);
                if shared.delta_attach.load(Ordering::Acquire) {
                    l.seq = l.seq.and_then(|s| s.checked_add(1));
                }
                local.sync_key_state(&mut l.term);
                OpOutcome::Updated(l.term.sync_deadline())
            }
            WarmOp::AttachDelta { seq, data } => {
                if (l.seq.is_none() || l.seq == Some(seq)) && data.is_empty() {
                    l.seq = Some(seq);
                    OpOutcome::Skip
                } else if l
                    .seq
                    .is_some_and(|s| s.checked_add(data.len() as u64) == Some(seq))
                {
                    l.term.advance(&data);
                    if !from_worker || !local.is_warm_cancelled() {
                        l.drain(pane, &shared.images);
                    }
                    l.seq = Some(seq);
                    local.sync_key_state(&mut l.term);
                    OpOutcome::Updated(l.term.sync_deadline())
                } else {
                    l.seq = None;
                    OpOutcome::DeltaMismatch
                }
            }
        }
    };
    if !still_live(local) {
        return;
    }
    match outcome {
        OpOutcome::Skip => {}
        OpOutcome::Updated(sync) => {
            schedule_idle_compress(shared, pane, local);
            match sync {
                Some(deadline) => {
                    schedule_sync_flush(shared, pane, deadline, on_frame, ctx.clone());
                }
                None => {
                    if !shared.is_warm(pane) {
                        fire_frame(on_frame, ctx, pane);
                    }
                }
            }
        }
        OpOutcome::DeltaMismatch => trigger_subscribe_fallback(shared, pane),
    }
}

fn evict_warm_overflow(shared: &Arc<Shared>, pane: PaneId, entry: &Arc<LocalEntry>) {
    let mut subs = shared.subs.lock();
    if !subs.is_warm(pane) {
        let same_entry = shared
            .locals
            .lock()
            .get(&pane)
            .is_some_and(|cur| Arc::ptr_eq(cur, entry));
        drop(subs);
        if same_entry {
            trigger_subscribe_fallback(shared, pane);
        }
        return;
    }
    let removed = {
        let mut locals = shared.locals.lock();
        if locals.get(&pane).is_some_and(|cur| Arc::ptr_eq(cur, entry)) {
            let old = locals.remove(&pane);
            shared.published_blocks.lock().remove(&pane);
            shared.published_flow.lock().remove(&pane);
            old
        } else {
            None
        }
    };
    let Some(old) = removed else {
        return;
    };
    old.cancel_warm(&shared.warm_queued_bytes);
    subs.remove_warm(pane);
    let was_subscribed = subs.subscribed.remove(&pane);
    shared.pending_replays.lock().remove(&pane);
    shared.pending_replays_cv.notify_all();
    shared.retained_pending.lock().remove(&pane);
    shared.pending_attach_chunks.lock().remove(&pane);
    sync_timer_worker().cancel_pane(shared.id, pane);
    if was_subscribed {
        subs.note_unsubscribe_sent(pane);
        if let Some(client) = shared.client.get().and_then(Weak::upgrade) {
            send_checked(&client, Request::Unsubscribe { pane });
        }
    }
}

fn enqueue_or_run_warm(
    shared: &Arc<Shared>,
    pane: PaneId,
    local: &Arc<LocalEntry>,
    op: WarmOp,
    on_frame: thurm_frame_cb,
    ctx: &Arc<CallbackCtx>,
) {
    enum Action {
        RunInline(WarmOp),
        EvictOverflow,
        Queued,
    }
    let action = {
        let mut w = local.warm.lock();
        if w.cancelled || shared.warm_cancelled.load(Ordering::Acquire) {
            return;
        }
        if w.is_high && !w.in_flight && w.items.is_empty() {
            Action::RunInline(op)
        } else {
            let op_bytes = op.byte_len();
            if !w.is_high {
                let pane_ok = w.bytes.saturating_add(op_bytes) <= MAX_WARM_PANE_BYTES;
                let total_ok = pane_ok
                    && try_reserve_warm_bytes(
                        &shared.warm_queued_bytes,
                        op_bytes,
                        MAX_WARM_TOTAL_BYTES,
                    );
                if !total_ok {
                    Action::EvictOverflow
                } else {
                    w.bytes = w.bytes.saturating_add(op_bytes);
                    w.items.push_back(op);
                    if !w.scheduled && !w.in_flight {
                        w.scheduled = true;
                        let task = WarmTask {
                            client_id: shared.id,
                            shared: Arc::downgrade(shared),
                            pane,
                            entry: Arc::clone(local),
                            on_frame,
                            ctx: Arc::clone(ctx),
                        };
                        if warm_worker().schedule_locked(task, false).is_err() {
                            w.scheduled = false;
                            let op = w.items.pop_back().expect("just pushed");
                            let op_bytes = op.byte_len();
                            w.bytes = w.bytes.saturating_sub(op_bytes);
                            sub_atomic_sat(&shared.warm_queued_bytes, op_bytes);
                            Action::RunInline(op)
                        } else {
                            Action::Queued
                        }
                    } else {
                        Action::Queued
                    }
                }
            } else {
                if op_bytes > 0 {
                    shared
                        .warm_queued_bytes
                        .fetch_add(op_bytes, Ordering::AcqRel);
                }
                w.bytes = w.bytes.saturating_add(op_bytes);
                w.items.push_back(op);
                if !w.scheduled && !w.in_flight {
                    w.scheduled = true;
                    let task = WarmTask {
                        client_id: shared.id,
                        shared: Arc::downgrade(shared),
                        pane,
                        entry: Arc::clone(local),
                        on_frame,
                        ctx: Arc::clone(ctx),
                    };
                    if warm_worker().schedule_locked(task, true).is_err() {
                        w.scheduled = false;
                        let op = w.items.pop_back().expect("just pushed");
                        let op_bytes = op.byte_len();
                        w.bytes = w.bytes.saturating_sub(op_bytes);
                        sub_atomic_sat(&shared.warm_queued_bytes, op_bytes);
                        Action::RunInline(op)
                    } else {
                        Action::Queued
                    }
                } else {
                    Action::Queued
                }
            }
        }
    };
    match action {
        Action::RunInline(op) => apply_warm_op(shared, pane, local, op, on_frame, ctx, false),
        Action::EvictOverflow => evict_warm_overflow(shared, pane, local),
        Action::Queued => {}
    }
}

const INLINE_ATTACH_MAX: usize = 4 * 1024;
const ATTACH_REPLAY_WORKERS: usize = 4;
const MAX_REPLAY_JOBS: usize = 256;

struct ReplayJob {
    shared: Weak<Shared>,
    pane: PaneId,
    size: PaneSize,
    state: Vec<u8>,
    token: u64,
    before_gen: (u64, u64),
    on_frame: thurm_frame_cb,
    ctx: Arc<CallbackCtx>,
}

struct ReplayWorkerInner {
    queue: VecDeque<ReplayJob>,
    workers: usize,
    idle: usize,
}

struct AttachReplayWorker {
    mu: Mutex<ReplayWorkerInner>,
    cv: Condvar,
}

impl AttachReplayWorker {
    fn new() -> Self {
        Self {
            mu: Mutex::new(ReplayWorkerInner {
                queue: VecDeque::new(),
                workers: 0,
                idle: 0,
            }),
            cv: Condvar::new(),
        }
    }

    fn submit(&self, job: ReplayJob) -> Result<(), ReplayJob> {
        let mut inner = self.mu.lock();
        if inner.queue.len() >= MAX_REPLAY_JOBS {
            return Err(job);
        }
        if inner.workers < ATTACH_REPLAY_WORKERS && inner.queue.len() + 1 > inner.idle {
            let worker_id = inner.workers;
            if std::thread::Builder::new()
                .name(format!("thurm-attach-replay-{worker_id}"))
                .spawn(run_attach_replay_worker)
                .is_ok()
            {
                inner.workers += 1;
            } else if inner.workers == 0 {
                return Err(job);
            }
        }
        inner.queue.push_back(job);
        self.cv.notify_one();
        Ok(())
    }
}

fn attach_replay_worker() -> &'static AttachReplayWorker {
    static WORKER: OnceLock<AttachReplayWorker> = OnceLock::new();
    WORKER.get_or_init(AttachReplayWorker::new)
}

fn run_attach_replay_worker() {
    let worker = attach_replay_worker();
    loop {
        let job = {
            let mut inner = worker.mu.lock();
            loop {
                if let Some(job) = inner.queue.pop_front() {
                    break job;
                }
                inner.idle += 1;
                worker.cv.wait(&mut inner);
                inner.idle = inner.idle.saturating_sub(1);
            }
        };
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run_attach_replay(job);
        }));
    }
}

fn enqueue_attach_replay(
    shared: &Arc<Shared>,
    pane: PaneId,
    size: PaneSize,
    state: Vec<u8>,
    before_gen: (u64, u64),
    on_frame: thurm_frame_cb,
    ctx: &Arc<CallbackCtx>,
) {
    let use_inline =
        state.len() <= INLINE_ATTACH_MAX && !shared.pending_replays.lock().contains_key(&pane);
    if use_inline {
        apply_attach_inline(shared, pane, size, state, before_gen, on_frame, ctx);
        return;
    }
    let token = shared.next_replay_token.fetch_add(1, Ordering::AcqRel);
    {
        let mut replays = shared.pending_replays.lock();
        replays.insert(
            pane,
            PendingReplay {
                token,
                before_gen,
                trailing: VecDeque::new(),
                trailing_bytes: 0,
                overflowed: false,
            },
        );
    }
    let job = ReplayJob {
        shared: Arc::downgrade(shared),
        pane,
        size,
        state,
        token,
        before_gen,
        on_frame,
        ctx: ctx.clone(),
    };
    if let Err(job) = attach_replay_worker().submit(job) {
        run_attach_replay(job);
    }
}

fn apply_attach_inline(
    shared: &Arc<Shared>,
    pane: PaneId,
    size: PaneSize,
    state: Vec<u8>,
    before_gen: (u64, u64),
    on_frame: thurm_frame_cb,
    ctx: &Arc<CallbackCtx>,
) {
    let mut term = Terminal::new(size, shared.engine.lock().engine_config());
    // The daemon has read (and replaced) the pane's own transmissions; any left in the
    // stream (an older or hostile remote daemon) must not read this Mac's files.
    term.set_reads_media(false);
    term.replay(&state);
    let _ = term.drain_events();
    let sync = term.sync_deadline();
    let local = LocalEntry::new(LocalPane {
        term,
        view: ClientView::new(),
        seq: None,
    });
    let should_fire = {
        let mut subs = shared.subs.lock();
        if subs.gen_of(pane) != before_gen || subs.discard_attach.remove(&pane) {
            shared.retained_pending.lock().remove(&pane);
            return;
        }
        subs.pending_attach.remove(&pane);
        subs.fallback_sent.remove(&pane);
        shared.retained_pending.lock().remove(&pane);
        // Clear stale images before exposing the new LocalPane so a concurrent
        // thurm_grid_lock that snapshots the new LocalPane cannot have its fresh
        // images wiped out.
        let is_warm = subs.is_warm(pane);
        local.warm.lock().is_high = !is_warm;
        shared.images.lock().retain(|(p, _), _| *p != pane);
        if let Some(old) = shared.locals.lock().insert(pane, local.clone()) {
            old.cancel_warm(&shared.warm_queued_bytes);
        }
        !is_warm
    };
    schedule_idle_compress(shared, pane, &local);
    match sync {
        Some(deadline) => {
            schedule_sync_flush(shared, pane, deadline, on_frame, ctx.clone());
        }
        None => {
            if should_fire {
                fire_frame(on_frame, ctx, pane);
            }
        }
    }
}

fn run_attach_replay(job: ReplayJob) {
    let Some(shared) = job.shared.upgrade() else {
        return;
    };
    let pane = job.pane;
    let token = job.token;
    let before_gen = job.before_gen;
    {
        let subs = shared.subs.lock();
        let mut replays = shared.pending_replays.lock();
        let valid_token = replays
            .get(&pane)
            .is_some_and(|pr| pr.token == token && pr.before_gen == before_gen);
        if !valid_token || subs.gen_of(pane) != before_gen {
            if replays.get(&pane).is_some_and(|pr| pr.token == token) {
                replays.remove(&pane);
                shared.pending_replays_cv.notify_all();
            }
            return;
        }
    }
    let (mut used_engine_gen, engine_cfg) = {
        let egen = shared.engine_gen.load(Ordering::Acquire);
        let cfg = shared.engine.lock().engine_config();
        (egen, cfg)
    };
    let mut term = Terminal::new(job.size, engine_cfg);
    // The daemon has read (and replaced) the pane's own transmissions; any left in the
    // stream (an older or hostile remote daemon) must not read this Mac's files.
    term.set_reads_media(false);
    term.replay(&job.state);
    let _ = term.drain_events();
    drop(job.state);

    let mut seq: Option<u64> = None;
    let mut delta_mismatch = false;
    let delta_attach = shared.delta_attach.load(Ordering::Acquire);

    loop {
        let cur_engine_gen = shared.engine_gen.load(Ordering::Acquire);
        if cur_engine_gen != used_engine_gen {
            let cfg = shared.engine.lock().engine_config();
            term.set_config(cfg);
            used_engine_gen = cur_engine_gen;
        }
        let batch = {
            let mut replays = shared.pending_replays.lock();
            let Some(pr) = replays.get_mut(&pane) else {
                return;
            };
            if pr.token != token {
                return;
            }
            if pr.overflowed {
                replays.remove(&pane);
                shared.pending_replays_cv.notify_all();
                drop(replays);
                trigger_subscribe_fallback(&shared, pane);
                return;
            }
            pr.trailing_bytes = 0;
            std::mem::take(&mut pr.trailing)
        };
        if !batch.is_empty() {
            for ev in batch {
                match ev {
                    TrailingEvent::Output(data) => {
                        term.advance(&data);
                        let _ = term.drain_events();
                        if let Some(s) = seq {
                            seq = s.checked_add(data.len() as u64);
                            if seq.is_none() && delta_attach {
                                delta_mismatch = true;
                            }
                        }
                    }
                    TrailingEvent::Resized(new_size) => {
                        term.resize(new_size);
                        if delta_attach {
                            seq = seq.and_then(|s| s.checked_add(1));
                            if seq.is_none() {
                                delta_mismatch = true;
                            }
                        }
                    }
                    TrailingEvent::AttachDelta { seq: dseq, data } => {
                        if (seq.is_none() || seq == Some(dseq)) && data.is_empty() {
                            seq = Some(dseq);
                        } else if seq
                            .is_some_and(|s| s.checked_add(data.len() as u64) == Some(dseq))
                        {
                            term.advance(&data);
                            let _ = term.drain_events();
                            seq = Some(dseq);
                        } else {
                            seq = None;
                            delta_mismatch = true;
                        }
                    }
                }
            }
            continue;
        }
        let mut subs = shared.subs.lock();
        let mut replays = shared.pending_replays.lock();
        let Some(pr) = replays.get(&pane) else {
            return;
        };
        if pr.token != token {
            return;
        }
        if !pr.trailing.is_empty() || pr.overflowed {
            continue;
        }
        replays.remove(&pane);
        shared.pending_replays_cv.notify_all();
        if subs.gen_of(pane) != before_gen || subs.discard_attach.remove(&pane) {
            shared.retained_pending.lock().remove(&pane);
            return;
        }
        if delta_mismatch {
            drop(replays);
            drop(subs);
            trigger_subscribe_fallback(&shared, pane);
            return;
        }
        subs.pending_attach.remove(&pane);
        subs.fallback_sent.remove(&pane);
        shared.retained_pending.lock().remove(&pane);
        shared.images.lock().retain(|(p, _), _| *p != pane);
        let sync = term.sync_deadline();
        let is_warm = subs.is_warm(pane);
        let local = LocalEntry::new(LocalPane {
            term,
            view: ClientView::new(),
            seq,
        });
        local.warm.lock().is_high = !is_warm;
        if let Some(old) = shared.locals.lock().insert(pane, local.clone()) {
            old.cancel_warm(&shared.warm_queued_bytes);
        }
        let should_fire = !is_warm;
        drop(replays);
        drop(subs);
        schedule_idle_compress(&shared, pane, &local);
        match sync {
            Some(deadline) => {
                schedule_sync_flush(&shared, pane, deadline, job.on_frame, job.ctx.clone());
            }
            None => {
                if should_fire {
                    fire_frame(job.on_frame, &job.ctx, pane);
                }
            }
        }
        return;
    }
}

fn push_trailing_output(shared: &Shared, pane: PaneId, data: Vec<u8>) -> Result<(), Vec<u8>> {
    let mut replays = shared.pending_replays.lock();
    let Some(pr) = replays.get_mut(&pane) else {
        return Err(data);
    };
    if !pr.overflowed {
        if pr.trailing_bytes.saturating_add(data.len()) <= MAX_PENDING_REPLAY_BYTES {
            pr.trailing_bytes += data.len();
            pr.trailing.push_back(TrailingEvent::Output(data));
        } else {
            pr.overflowed = true;
            pr.trailing.clear();
            pr.trailing_bytes = 0;
        }
    }
    Ok(())
}

fn push_trailing_resized(shared: &Shared, pane: PaneId, size: PaneSize) -> bool {
    let mut replays = shared.pending_replays.lock();
    let Some(pr) = replays.get_mut(&pane) else {
        return false;
    };
    if !pr.overflowed {
        pr.trailing.push_back(TrailingEvent::Resized(size));
    }
    true
}

fn push_trailing_delta(
    shared: &Shared,
    pane: PaneId,
    seq: u64,
    data: Vec<u8>,
) -> Result<(), (u64, Vec<u8>)> {
    let mut replays = shared.pending_replays.lock();
    let Some(pr) = replays.get_mut(&pane) else {
        return Err((seq, data));
    };
    if !pr.overflowed {
        if pr.trailing_bytes.saturating_add(data.len()) <= MAX_PENDING_REPLAY_BYTES {
            pr.trailing_bytes += data.len();
            pr.trailing
                .push_back(TrailingEvent::AttachDelta { seq, data });
        } else {
            pr.overflowed = true;
            pr.trailing.clear();
            pr.trailing_bytes = 0;
        }
    }
    Ok(())
}

fn trigger_subscribe_fallback(shared: &Arc<Shared>, pane: PaneId) {
    let Some(client) = shared.client.get().and_then(Weak::upgrade) else {
        return;
    };
    let mut subs = shared.subs.lock();
    if subs.subscribed.contains(&pane) && subs.fallback_sent.insert(pane) {
        let next_gen = subs.next_gen(pane);
        if send_subscribe_checked(shared, &client, pane, Request::Subscribe { pane }, next_gen) {
            subs.discard_attach.remove(&pane);
            subs.pending_attach.insert(pane);
            subs.bump_gen(pane);
            shared.pending_attach_chunks.lock().remove(&pane);
        } else {
            subs.fallback_sent.remove(&pane);
        }
    }
}

fn cleanup_failed_chunk(shared: &Arc<Shared>, pane: PaneId, expected_gen: Option<(u64, u64)>) {
    let should_fallback = {
        let mut subs = shared.subs.lock();
        if let Some(g) = expected_gen
            && subs.gen_of(pane) != g
        {
            return;
        }
        subs.pending_attach.remove(&pane);
        let active = subs.active.contains_key(&pane);
        let fallback_unused = !subs.fallback_sent.contains(&pane);
        if active && fallback_unused && subs.subscribed.contains(&pane) {
            true
        } else {
            if !shared.locals.lock().contains_key(&pane)
                && !shared.pending_replays.lock().contains_key(&pane)
                && !shared.retained_pending.lock().contains_key(&pane)
            {
                subs.subscribed.remove(&pane);
                subs.remove_warm(pane);
            }
            false
        }
    };
    if should_fallback {
        trigger_subscribe_fallback(shared, pane);
    }
}

fn push_attach_chunk(
    shared: &Arc<Shared>,
    pane: PaneId,
    size: PaneSize,
    seq: u32,
    total: u32,
    chunk: Vec<u8>,
) -> Option<(Vec<u8>, (u64, u64))> {
    if total == 0 || seq >= total || chunk.len() > thurm_proto::codec::MAX_ATTACH_BYTES {
        let removed_gen = shared
            .pending_attach_chunks
            .lock()
            .remove(&pane)
            .map(|c| c.before_gen);
        cleanup_failed_chunk(shared, pane, removed_gen);
        return None;
    }
    if seq == 0 {
        shared.pending_attach_chunks.lock().remove(&pane);
        let before_gen = {
            let mut subs = shared.subs.lock();
            if subs.discard_attach.remove(&pane) {
                return None;
            }
            subs.gen_of(pane)
        };
        if total == 1 {
            return Some((chunk, before_gen));
        }
        shared.pending_attach_chunks.lock().insert(
            pane,
            AttachChunks {
                size,
                next_seq: 1,
                total,
                data: chunk,
                before_gen,
            },
        );
        return None;
    }
    let (res, err_gen) = {
        let mut map = shared.pending_attach_chunks.lock();
        let entry = map.get_mut(&pane)?;
        if entry.next_seq != seq
            || entry.total != total
            || entry.size != size
            || entry.data.len().saturating_add(chunk.len()) > thurm_proto::codec::MAX_ATTACH_BYTES
        {
            let removed = map.remove(&pane);
            (None, removed.map(|e| e.before_gen))
        } else {
            entry.data.extend_from_slice(&chunk);
            entry.next_seq += 1;
            if entry.next_seq == entry.total {
                let finished = map.remove(&pane);
                (finished.map(|f| (f.data, f.before_gen)), None)
            } else {
                (None, None)
            }
        }
    };
    if let Some(g) = err_gen {
        cleanup_failed_chunk(shared, pane, Some(g));
    }
    res
}

fn promote_retained_pending(
    shared: &Arc<Shared>,
    pane: PaneId,
    on_frame: thurm_frame_cb,
    ctx: &Arc<CallbackCtx>,
    mutate: impl FnOnce(&LocalEntry, &mut LocalPane) -> Result<Option<Instant>, ()>,
) -> bool {
    let (before_gen, entry) = {
        let mut subs = shared.subs.lock();
        let mut rp = shared.retained_pending.lock();
        if !rp.contains_key(&pane) {
            return false;
        }
        if subs.discard_attach.remove(&pane) {
            rp.remove(&pane);
            return true;
        }
        let Some(entry) = rp.remove(&pane) else {
            return false;
        };
        (subs.gen_of(pane), entry)
    };
    let outcome = {
        let mut guard = entry.pane.lock();
        match guard.as_mut() {
            Some(l) => mutate(&entry, l),
            None => Err(()),
        }
    };
    match outcome {
        Ok(sync) => {
            let should_fire = {
                let mut subs = shared.subs.lock();
                if subs.gen_of(pane) != before_gen
                    || !subs.subscribed.contains(&pane)
                    || subs.discard_attach.remove(&pane)
                {
                    return true;
                }
                subs.pending_attach.remove(&pane);
                subs.fallback_sent.remove(&pane);
                let is_warm = subs.is_warm(pane);
                entry.warm.lock().is_high = !is_warm;
                shared.images.lock().retain(|(p, _), _| *p != pane);
                if let Some(old) = shared.locals.lock().insert(pane, entry.clone()) {
                    old.cancel_warm(&shared.warm_queued_bytes);
                }
                !is_warm
            };
            schedule_idle_compress(shared, pane, &entry);
            match sync {
                Some(deadline) => {
                    schedule_sync_flush(shared, pane, deadline, on_frame, ctx.clone());
                }
                None => {
                    if should_fire {
                        fire_frame(on_frame, ctx, pane);
                    }
                }
            }
        }
        Err(()) => trigger_subscribe_fallback(shared, pane),
    }
    true
}

fn handle_event(
    shared: &Arc<Shared>,
    ev: Event,
    on_event: thurm_event_cb,
    on_frame: thurm_frame_cb,
    ctx: &Arc<CallbackCtx>,
) {
    match ev {
        Event::Attach { pane, size, state } => {
            shared.pending_attach_chunks.lock().remove(&pane);
            let before_gen = {
                let mut subs = shared.subs.lock();
                if subs.discard_attach.remove(&pane) {
                    shared.retained_pending.lock().remove(&pane);
                    return;
                }
                subs.gen_of(pane)
            };
            enqueue_attach_replay(shared, pane, size, state, before_gen, on_frame, ctx);
        }
        Event::AttachChunk {
            pane,
            size,
            seq,
            total,
            data,
        } => {
            if let Some((state, before_gen)) =
                push_attach_chunk(shared, pane, size, seq, total, data)
            {
                enqueue_attach_replay(shared, pane, size, state, before_gen, on_frame, ctx);
            }
        }
        Event::AttachDelta { pane, seq, data } => {
            let (seq, data) = match push_trailing_delta(shared, pane, seq, data) {
                Ok(()) => return,
                Err(pair) => pair,
            };
            if promote_retained_pending(shared, pane, on_frame, ctx, |entry, l| {
                if l.seq
                    .is_some_and(|s| s.checked_add(data.len() as u64) == Some(seq))
                {
                    l.term.advance(&data);
                    l.drain(pane, &shared.images);
                    l.seq = Some(seq);
                    entry.sync_key_state(&mut l.term);
                    Ok(l.term.sync_deadline())
                } else {
                    Err(())
                }
            }) {
                return;
            }
            if let Some(local) = shared.local_entry(pane) {
                enqueue_or_run_warm(
                    shared,
                    pane,
                    &local,
                    WarmOp::AttachDelta { seq, data },
                    on_frame,
                    ctx,
                );
                return;
            }
            if shared.subs.lock().pending_attach.contains(&pane) {
                trigger_subscribe_fallback(shared, pane);
            }
        }
        Event::Output { pane, data } => {
            let data = match push_trailing_output(shared, pane, data) {
                Ok(()) => return,
                Err(data) => data,
            };
            let Some(local) = shared.local_entry(pane) else {
                return;
            };
            enqueue_or_run_warm(shared, pane, &local, WarmOp::Output(data), on_frame, ctx);
        }
        Event::Resized { pane, size } => {
            if push_trailing_resized(shared, pane, size) {
                return;
            }
            if let Some(local) = shared.local_entry(pane) {
                enqueue_or_run_warm(shared, pane, &local, WarmOp::Resized(size), on_frame, ctx);
            } else {
                let delta_attach = shared.delta_attach.load(Ordering::Acquire);
                promote_retained_pending(shared, pane, on_frame, ctx, |entry, l| {
                    l.term.resize(size);
                    if delta_attach {
                        l.seq = l.seq.and_then(|s| s.checked_add(1));
                        if l.seq.is_none() {
                            return Err(());
                        }
                    }
                    entry.sync_key_state(&mut l.term);
                    Ok(l.term.sync_deadline())
                });
            }
        }
        Event::NotifyPrompt {
            pane,
            title,
            body,
            permission,
            sound,
            request,
        } => {
            emit_notify_json(
                on_event,
                ctx,
                pane,
                title,
                body,
                permission,
                sound,
                request,
                false,
                None,
            );
        }
        Event::NotifyPromptV2 {
            pane,
            title,
            body,
            permission,
            sound,
            request,
            escalated,
            policy_rule,
        } => {
            emit_notify_json(
                on_event,
                ctx,
                pane,
                title,
                body,
                permission,
                sound,
                request,
                escalated,
                policy_rule,
            );
        }
        Event::PortsChangedV2 {
            pane,
            ports,
            complete,
            initial,
        } => {
            let payload = serde_json::json!({
                "PortsChanged": {
                    "pane": pane,
                    "ports": ports,
                    "complete": complete,
                    "initial": initial,
                }
            });
            emit_json(on_event, ctx, &payload.to_string());
        }
        Event::EventDropped { count } => {
            log::warn!("daemon dropped {count} outbound event(s)");
            match serde_json::to_string(&Event::EventDropped { count }) {
                Ok(json) => emit_json(on_event, ctx, &json),
                Err(e) => log::warn!("cannot encode event: {e}"),
            }
        }
        other => {
            if let Event::PaneClosed { pane } = &other {
                evict_local_pane_cache(shared, *pane);
            }
            let reloaded =
                matches!(other, Event::ConfigReloaded).then(|| shared.reload_engine(true));
            match serde_json::to_string(&other) {
                Ok(json) => emit_json(on_event, ctx, &json),
                Err(e) => log::warn!("cannot encode event: {e}"),
            }
            if let Some(panes) = reloaded {
                for pane in panes {
                    fire_frame(on_frame, ctx, pane);
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn emit_notify_json(
    on_event: thurm_event_cb,
    ctx: &CallbackCtx,
    pane: PaneId,
    title: String,
    body: String,
    permission: Option<u64>,
    sound: Option<String>,
    request: Option<String>,
    escalated: bool,
    policy_rule: Option<String>,
) {
    let mut obj = serde_json::json!({
        "pane": pane,
        "title": title,
        "body": body,
        "permission": permission,
        "sound": sound,
        "escalated": escalated,
        "policy_rule": policy_rule,
    });
    if let Some(req) = request {
        obj["request"] = serde_json::Value::String(req);
    }
    let json = serde_json::json!({ "Notify": obj }).to_string();
    emit_json(on_event, ctx, &json);
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_disconnect(client: *mut thurm_client) {
    if !client.is_null() {
        drop(unsafe { Box::from_raw(client) });
    }
}

/// Disconnects `client` and, when backed by an in-process `Direct` host server, waits up to
/// `timeout_ms` (clamped to 5000 ms) for creating panes, remote `kill`, SSH disconnect, and Mosh
/// close datagrams to finish. Do not call from `@MainActor`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_disconnect_and_wait(client: *mut thurm_client, timeout_ms: u64) {
    if client.is_null() {
        return;
    }
    let mut boxed = unsafe { Box::from_raw(client) };
    let transport = boxed._transport.take();
    drop(boxed);
    if let Some(direct) = transport
        .as_ref()
        .and_then(|t| t.downcast_ref::<thurm_direct::Direct>())
    {
        direct.shutdown_and_wait(Duration::from_millis(timeout_ms.min(5_000)));
    }
}

/// Returns `true` when `client` is backed by an in-process `Direct` host (`thurm_direct_connect`
/// or `thurm_direct_connect_host`), `false` otherwise (including when `client` is NULL).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_is_direct_host(client: *const thurm_client) -> bool {
    unsafe { client.as_ref() }.is_some_and(direct_host)
}

/// The network changed or the app came back to the foreground: a client backed by
/// `thurm-direct` moves its mosh sessions to new sockets at once. Does nothing for other clients.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_direct_wake(client: *mut thurm_client) {
    let Some(c) = (unsafe { client_ref(client) }) else {
        return;
    };
    if let Some(direct) = c
        ._transport
        .as_ref()
        .and_then(|t| t.downcast_ref::<thurm_direct::Direct>())
    {
        direct.wake();
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_client_set_ctx_drop(
    client: *mut thurm_client,
    on_drop: thurm_ctx_drop_cb,
) {
    if let Some(c) = unsafe { client_ref(client) } {
        c.ctx.set_on_drop(on_drop);
    }
}

/// Monotonic, non-zero connection identifier for `client`, or `0` when `client` is NULL.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_connection_id(client: *const thurm_client) -> u64 {
    unsafe { client.as_ref() }.map_or(0, |c| c.shared.id)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_string_free(s: *mut c_char) {
    if !s.is_null() {
        drop(unsafe { CString::from_raw(s) });
    }
}

pub(crate) unsafe fn client_ref<'a>(c: *mut thurm_client) -> Option<&'a thurm_client> {
    unsafe { c.as_ref() }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_request(
    client: *mut thurm_client,
    json: *const c_char,
) -> *mut c_char {
    let Some(c) = (unsafe { client_ref(client) }) else {
        return into_c(error_json("null client"));
    };
    let req = match unsafe { parse_request(json, RequestCaps::from_client(&c.client)) } {
        Ok(r) => r,
        Err(e) => return into_c(e),
    };
    let req = match c.local_request(req) {
        Ok(resp) => return into_c(serde_json::to_string(&resp).unwrap_or_else(error_json)),
        Err(req) => req,
    };
    let out = match execute_daemon_request(&c.shared, &c.client, req, None, direct_host(c)) {
        Ok(resp) => serde_json::to_string(&resp).unwrap_or_else(error_json),
        Err(e) => error_json(e),
    };
    into_c(out)
}

/// Like [`thurm_request`], but gives up after `timeout_ms` (0: no limit) with an error.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_request_timeout(
    client: *mut thurm_client,
    json: *const c_char,
    timeout_ms: u64,
) -> *mut c_char {
    let Some(c) = (unsafe { client_ref(client) }) else {
        return into_c(error_json("null client"));
    };
    let req = match unsafe { parse_request(json, RequestCaps::from_client(&c.client)) } {
        Ok(r) => r,
        Err(e) => return into_c(e),
    };
    let req = match c.local_request(req) {
        Ok(resp) => return into_c(serde_json::to_string(&resp).unwrap_or_else(error_json)),
        Err(req) => req,
    };
    into_c(daemon_request(
        &c.shared,
        &c.client,
        req,
        timeout_ms,
        direct_host(c),
    ))
}

/// Callback of [`thurm_request_async`]: the response JSON (freed with `thurm_string_free` by
/// the callee), on an arbitrary thread.
pub type thurm_response_cb = Option<unsafe extern "C" fn(ctx: *mut c_void, json: *mut c_char)>;

/// Sends a request without waiting: `cb` gets the response (or an error after `timeout_ms`,
/// 0: no limit) on another thread. The connection is held until then, so the caller may
/// disconnect `client` meanwhile.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_request_async(
    client: *mut thurm_client,
    json: *const c_char,
    timeout_ms: u64,
    cb: thurm_response_cb,
    ctx: *mut c_void,
) {
    let reply = move |ctx: Ctx, out: String| {
        if let Some(cb) = cb {
            unsafe { cb(ctx.0, into_c(out)) };
        }
    };
    let ctx = Ctx(ctx);
    let Some(c) = (unsafe { client_ref(client) }) else {
        return reply(ctx, error_json("null client"));
    };
    let req = match unsafe { parse_request(json, RequestCaps::from_client(&c.client)) } {
        Ok(r) => r,
        Err(e) => return reply(ctx, e),
    };
    let req = match c.local_request(req) {
        Ok(resp) => return reply(ctx, serde_json::to_string(&resp).unwrap_or_else(error_json)),
        Err(req) => req,
    };
    // The Arc keeps the connection alive for the request, whatever the caller does.
    dispatch_daemon_request_async(c, req, timeout_ms, cb, ctx);
}

const DEFAULT_GIT_DIFF_TIMEOUT_MS: u64 = 12_000;

fn dispatch_daemon_request_async(
    c: &thurm_client,
    req: Request,
    timeout_ms: u64,
    cb: thurm_response_cb,
    ctx: Ctx,
) {
    let reply = move |ctx: Ctx, out: String| {
        if let Some(cb) = cb {
            unsafe { cb(ctx.0, into_c(out)) };
        }
    };
    let shared = c.shared.clone();
    let conn = c.client.clone();
    let direct = direct_host(c);
    let task = move || {
        let timeout = (timeout_ms > 0).then(|| std::time::Duration::from_millis(timeout_ms));
        let out = match execute_daemon_request(&shared, &conn, req, timeout, direct) {
            Ok(resp) => serde_json::to_string(&resp).unwrap_or_else(error_json),
            Err(e) => error_json(e),
        };
        reply(ctx, out);
    };
    // Unbounded requests (`timeout_ms == 0`) never pin a shared pool slot, and bounded requests
    // only take an immediately available pool worker (overflowing to a dedicated thread if all
    // pool workers are busy on a hung host) so slow peers can never starve healthy RPCs.
    let overflow = if timeout_ms > 0 {
        request_async_pool().try_submit_if_available(task)
    } else {
        Err(task)
    };
    if let Err(task) = overflow {
        let name = if timeout_ms > 0 {
            "thurm-request-overflow"
        } else {
            "thurm-request"
        };
        if let Err(e) = std::thread::Builder::new().name(name.into()).spawn(task) {
            reply(
                ctx,
                error_json(format!("cannot dispatch async request: {e}")),
            );
        }
    }
}

struct SendPtr(*mut c_char);
unsafe impl Send for SendPtr {}

fn sync_from_async(launch: impl FnOnce(thurm_response_cb, *mut c_void)) -> *mut c_char {
    let (tx, rx) = std::sync::mpsc::sync_channel::<SendPtr>(1);
    unsafe extern "C" fn sync_cb(ctx: *mut c_void, json: *mut c_char) {
        let tx = unsafe { Box::from_raw(ctx as *mut std::sync::mpsc::SyncSender<SendPtr>) };
        let _ = tx.send(SendPtr(json));
    }
    let ctx = Box::into_raw(Box::new(tx)) as *mut c_void;
    launch(Some(sync_cb), ctx);
    match rx.recv() {
        Ok(SendPtr(ptr)) => ptr,
        Err(_) => into_c(error_json("async request cancelled")),
    }
}

#[derive(Clone, Copy, Default)]
struct RequestCaps {
    idempotency: bool,
    undo_close: bool,
    pending_prompt: bool,
    permission_actions: bool,
    agent_interrupt: bool,
    git_diff: bool,
    git_diff_scopes: bool,
    agent_policy: bool,
    nvim_open: bool,
    #[cfg(feature = "desktop")]
    program_resume_v2: bool,
    tailnet_discover: bool,
    host_book_sync: bool,
    replay: bool,
    share: bool,
    presence: bool,
    agent_launcher: bool,
}

impl RequestCaps {
    fn from_client(client: &Client) -> Self {
        Self {
            idempotency: client.has_capability(thurm_proto::CAP_IDEMPOTENCY),
            undo_close: client.has_capability(thurm_proto::CAP_UNDO_CLOSE),
            pending_prompt: client.has_capability(thurm_proto::CAP_PENDING_PROMPT),
            permission_actions: client.has_capability(thurm_proto::CAP_PERMISSION_ACTIONS),
            agent_interrupt: client.has_capability(thurm_proto::CAP_AGENT_INTERRUPT),
            git_diff: client.has_capability(thurm_proto::CAP_GIT_DIFF),
            git_diff_scopes: client.has_capability(thurm_proto::CAP_GIT_DIFF_SCOPES),
            agent_policy: client.has_capability(thurm_proto::CAP_AGENT_POLICY),
            nvim_open: client.has_capability(thurm_proto::CAP_NVIM_OPEN),
            #[cfg(feature = "desktop")]
            program_resume_v2: client.has_capability(thurm_proto::CAP_PROGRAM_RESUME_V2),
            tailnet_discover: client.has_capability(thurm_proto::CAP_TAILNET_DISCOVER),
            host_book_sync: client.has_capability(thurm_proto::CAP_HOST_BOOK_SYNC),
            replay: client.has_capability(thurm_proto::CAP_REPLAY),
            share: client.has_capability(thurm_proto::CAP_SHARE),
            presence: client.has_capability(thurm_proto::CAP_PRESENCE),
            agent_launcher: client.has_capability(thurm_proto::CAP_AGENT_LAUNCHER),
        }
    }
}

fn parse_request_str(json: &str, caps: RequestCaps) -> Result<Request, String> {
    let req: Request = serde_json::from_str(json).map_err(|e| format!("bad request: {e}"))?;
    match req {
        Request::CreatePane(pane) => {
            if let Ok(serde_json::Value::Object(mut root)) =
                serde_json::from_str::<serde_json::Value>(json)
                && let Some(serde_json::Value::Object(mut inner)) = root.remove("CreatePane")
                && let Some(key_val) = inner.remove("idempotency_key")
            {
                return match key_val {
                    serde_json::Value::Null => Ok(Request::CreatePane(pane)),
                    serde_json::Value::String(key) => {
                        thurm_proto::validate_idempotency_key(&key)
                            .map_err(|e| format!("bad request: {e}"))?;
                        if caps.idempotency {
                            Ok(Request::CreatePaneIdempotent {
                                pane,
                                idempotency_key: Some(key),
                            })
                        } else {
                            Ok(Request::CreatePane(pane))
                        }
                    }
                    _ => Err(
                        "bad request: CreatePane.idempotency_key must be a string or null".into(),
                    ),
                };
            }
            Ok(Request::CreatePane(pane))
        }
        Request::CreatePaneIdempotent {
            pane,
            idempotency_key,
        } => {
            if let Some(ref key) = idempotency_key {
                thurm_proto::validate_idempotency_key(key)
                    .map_err(|e| format!("bad request: {e}"))?;
            }
            if caps.idempotency {
                Ok(Request::CreatePaneIdempotent {
                    pane,
                    idempotency_key,
                })
            } else {
                Ok(Request::CreatePane(pane))
            }
        }
        Request::ClosePaneUndoable {
            pane,
            undoable_for_secs,
        } => {
            if caps.undo_close {
                Ok(Request::ClosePaneUndoable {
                    pane,
                    undoable_for_secs,
                })
            } else {
                Ok(Request::ClosePane { pane })
            }
        }
        Request::ClosePanesUndoable {
            panes,
            undoable_for_secs,
        } => {
            if caps.undo_close {
                Ok(Request::ClosePanesUndoable {
                    panes,
                    undoable_for_secs,
                })
            } else {
                Err("this daemon does not support undo_close".into())
            }
        }
        Request::UndoClose => {
            if caps.undo_close {
                Ok(Request::UndoClose)
            } else {
                Err("this daemon does not support undo_close".into())
            }
        }
        Request::GetPendingPrompt { pane } => {
            if caps.pending_prompt {
                Ok(Request::GetPendingPrompt { pane })
            } else {
                Err("this daemon does not support pending-prompt inspection".into())
            }
        }
        Request::AnswerPermissionWith {
            pane,
            prompt,
            action,
        } => {
            if !caps.permission_actions {
                return Err("this daemon does not support extended permission actions".into());
            }
            let action = match action {
                PermissionAction::DenyWithReason { reason } => PermissionAction::DenyWithReason {
                    reason: thurm_proto::sanitize_denial_reason(&reason)
                        .map_err(|e| format!("bad request: {e}"))?,
                },
                other => other,
            };
            Ok(Request::AnswerPermissionWith {
                pane,
                prompt,
                action,
            })
        }
        Request::InterruptAgent { pane } => {
            if caps.agent_interrupt {
                Ok(Request::InterruptAgent { pane })
            } else {
                Err("this daemon does not support agent interrupt".into())
            }
        }
        Request::GitDiff { pane } => {
            if caps.git_diff {
                Ok(Request::GitDiff { pane })
            } else {
                Err("this daemon does not support git-diff".into())
            }
        }
        Request::GitDiffScoped { pane, scope } => {
            if !caps.git_diff_scopes {
                return Err("this daemon does not support scoped git diffs".into());
            }
            let scope = match scope {
                GitDiffScope::Commit { rev } => GitDiffScope::Commit {
                    rev: rev
                        .as_deref()
                        .map(thurm_proto::validate_commit_ref)
                        .transpose()
                        .map_err(str::to_owned)?
                        .flatten(),
                },
                other => other,
            };
            Ok(Request::GitDiffScoped { pane, scope })
        }
        Request::GitCommits { pane, limit } => {
            if caps.git_diff_scopes {
                Ok(Request::GitCommits { pane, limit })
            } else {
                Err("this daemon does not support git commit history".into())
            }
        }
        Request::GetPolicyAudit(query) => {
            if caps.agent_policy {
                Ok(Request::GetPolicyAudit(query))
            } else {
                Err("this daemon does not support agent policy auditing".into())
            }
        }
        Request::ClearPolicyAudit => {
            if caps.agent_policy {
                Ok(Request::ClearPolicyAudit)
            } else {
                Err("this daemon does not support agent policy auditing".into())
            }
        }
        Request::GetPendingPromptV2 { pane } => {
            if caps.agent_policy {
                Ok(Request::GetPendingPromptV2 { pane })
            } else {
                Err("this daemon does not support agent policy inspection".into())
            }
        }
        Request::NvimSplit { pane, dir } => {
            if caps.nvim_open {
                Ok(Request::NvimSplit { pane, dir })
            } else {
                Err("this daemon does not support nvim-open".into())
            }
        }
        Request::NvimOpen {
            pane,
            path,
            line,
            dir,
            cwd,
        } => {
            if !caps.nvim_open {
                return Err("this daemon does not support nvim-open".into());
            }
            thurm_proto::validate_nvim_open_path(&path).map_err(|e| format!("bad request: {e}"))?;
            if line == Some(0) {
                return Err("bad request: line must be >= 1".into());
            }
            if let Some(ref cwd) = cwd {
                thurm_proto::validate_nvim_open_cwd(cwd)
                    .map_err(|e| format!("bad request: {e}"))?;
            }
            Ok(Request::NvimOpen {
                pane,
                path,
                line,
                dir,
                cwd,
            })
        }
        #[cfg(not(feature = "desktop"))]
        Request::ResumeRecords { .. } | Request::ResumeRecordsV2 { .. } => {
            Err("program resume inspection is only available on desktop".into())
        }
        #[cfg(feature = "desktop")]
        Request::ResumeRecordsV2 { pane } => {
            if caps.program_resume_v2 {
                Ok(Request::ResumeRecordsV2 { pane })
            } else {
                Err("this daemon does not support program-resume-v2".into())
            }
        }
        Request::TailnetDiscover(opts) => {
            if caps.tailnet_discover {
                Ok(Request::TailnetDiscover(opts))
            } else {
                Err("this daemon does not support tailnet peer discovery".into())
            }
        }
        Request::HostBookGet => {
            if caps.host_book_sync {
                Ok(Request::HostBookGet)
            } else {
                Err("this daemon does not support host-book sync".into())
            }
        }
        Request::HostBookSyncPush(patch) => {
            if caps.host_book_sync {
                Ok(Request::HostBookSyncPush(patch))
            } else {
                Err("this daemon does not support host-book sync".into())
            }
        }
        Request::HostBookTrustWriter { writer } => {
            if caps.host_book_sync {
                Ok(Request::HostBookTrustWriter { writer })
            } else {
                Err("this daemon does not support host-book sync".into())
            }
        }
        Request::HostBookUntrustWriter { pubkey } => {
            if caps.host_book_sync {
                Ok(Request::HostBookUntrustWriter { pubkey })
            } else {
                Err("this daemon does not support host-book sync".into())
            }
        }
        Request::HostBookListWriters => {
            if caps.host_book_sync {
                Ok(Request::HostBookListWriters)
            } else {
                Err("this daemon does not support host-book sync".into())
            }
        }
        Request::ExportReplay { pane } => {
            if caps.replay {
                Ok(Request::ExportReplay { pane })
            } else {
                Err("this daemon does not support session replay export".into())
            }
        }
        Request::RetiredManagedChat { .. } | Request::RetiredAgentHistory { .. } => {
            Err("bad request: retired request".into())
        }
        Request::ListAgentLaunchOptions => {
            if caps.agent_launcher {
                Ok(Request::ListAgentLaunchOptions)
            } else {
                Err("this daemon does not support agent-launcher".into())
            }
        }
        Request::LaunchAgentPane {
            preset,
            cwd,
            inherit_cwd_from,
            size,
            model,
            mode,
            initial_prompt,
            idempotency_key,
        } => {
            if !caps.agent_launcher {
                return Err("this daemon does not support agent-launcher".into());
            }
            if let Some(ref m) = model {
                thurm_proto::validate_agent_launch_model(m)
                    .map_err(|e| format!("bad request: {e}"))?;
            }
            let initial_prompt = match initial_prompt.as_deref() {
                Some(p) => thurm_proto::sanitize_agent_initial_prompt(p)
                    .map_err(|e| format!("bad request: {e}"))?,
                None => None,
            };
            if let Some(ref key) = idempotency_key {
                thurm_proto::validate_idempotency_key(key)
                    .map_err(|e| format!("bad request: {e}"))?;
            }
            Ok(Request::LaunchAgentPane {
                preset,
                cwd,
                inherit_cwd_from,
                size,
                model,
                mode,
                initial_prompt,
                idempotency_key,
            })
        }
        Request::CreateShare {
            scope,
            mode,
            ttl_secs,
            label,
        } => {
            if !caps.share {
                return Err("this daemon does not support pane sharing".into());
            }
            let ttl_secs =
                thurm_proto::validate_share_ttl(ttl_secs).map_err(|e| format!("bad request: {e}"))?;
            let label = label
                .as_deref()
                .map(thurm_proto::validate_share_label)
                .transpose()
                .map_err(|e| format!("bad request: {e}"))?;
            Ok(Request::CreateShare {
                scope,
                mode,
                ttl_secs,
                label,
            })
        }
        Request::ListShares => {
            if caps.share {
                Ok(Request::ListShares)
            } else {
                Err("this daemon does not support pane sharing".into())
            }
        }
        Request::RevokeShare { share_id } => {
            if !caps.share {
                return Err("this daemon does not support pane sharing".into());
            }
            if let Some(ref id) = share_id {
                thurm_proto::validate_share_id(id).map_err(|e| format!("bad request: {e}"))?;
            }
            Ok(Request::RevokeShare { share_id })
        }
        Request::AuthenticateShare { share_id, secret } => {
            if !caps.share {
                return Err("this daemon does not support pane sharing".into());
            }
            thurm_proto::validate_share_id(&share_id).map_err(|e| format!("bad request: {e}"))?;
            thurm_proto::validate_share_secret(&secret)
                .map_err(|e| format!("bad request: {e}"))?;
            Ok(Request::AuthenticateShare { share_id, secret })
        }
        Request::RequestShareControl { reason } => {
            if !caps.share {
                return Err("this daemon does not support pane sharing".into());
            }
            let reason = reason
                .as_deref()
                .map(thurm_proto::validate_control_reason)
                .transpose()
                .map_err(|e| format!("bad request: {e}"))?;
            Ok(Request::RequestShareControl { reason })
        }
        Request::AnswerShareControl { request_id, allow } => {
            if caps.share {
                Ok(Request::AnswerShareControl { request_id, allow })
            } else {
                Err("this daemon does not support pane sharing".into())
            }
        }
        Request::ShareStatus => {
            if caps.share {
                Ok(Request::ShareStatus)
            } else {
                Err("this daemon does not support pane sharing".into())
            }
        }
        Request::UpdatePresence { pane, col, row } => {
            if caps.presence {
                Ok(Request::UpdatePresence { pane, col, row })
            } else {
                Err("this daemon does not support presence cursors".into())
            }
        }
        other => Ok(other),
    }
}

unsafe fn parse_request(json: *const c_char, caps: RequestCaps) -> Result<Request, String> {
    let json = unsafe { opt_str(json) }.ok_or_else(|| error_json("invalid string"))?;
    parse_request_str(json, caps).map_err(error_json)
}

/// Whether `c` is a host without Thurm (`thurm_direct_connect` / `thurm_direct_connect_host`),
/// whose daemon is in the app.
fn direct_host(c: &thurm_client) -> bool {
    c._transport
        .as_ref()
        .is_some_and(|t| t.is::<thurm_direct::Direct>())
}

fn evict_local_pane_cache(shared: &Shared, pane: PaneId) {
    shared.subs.lock().remove_pane(pane);
    shared.pending_replays.lock().remove(&pane);
    shared.pending_replays_cv.notify_all();
    shared.pending_attach_chunks.lock().remove(&pane);
    shared.retained_pending.lock().remove(&pane);
    shared.grids.lock().remove(&pane);
    let old = {
        let mut locals = shared.locals.lock();
        let removed = locals.remove(&pane);
        shared.published_blocks.lock().remove(&pane);
        shared.published_flow.lock().remove(&pane);
        removed
    };
    if let Some(old) = old {
        old.cancel_warm(&shared.warm_queued_bytes);
    }
    shared.images.lock().retain(|(p, _), _| *p != pane);
    sync_timer_worker().cancel_pane(shared.id, pane);
    let key = shared.retention_key.lock().clone();
    let pid = shared.daemon_pid.load(Ordering::Acquire);
    remove_retained_pane(key.as_deref(), pid, pane);
}

fn undoable_panes_for_request(req: &Request) -> Vec<PaneId> {
    match req {
        Request::ClosePaneUndoable {
            pane,
            undoable_for_secs,
        } if *undoable_for_secs > 0 => vec![*pane],
        Request::ClosePanesUndoable {
            panes,
            undoable_for_secs,
        } if *undoable_for_secs > 0 => panes.clone(),
        _ => Vec::new(),
    }
}

fn evict_undoable_close_caches(shared: &Shared, panes: &[PaneId]) {
    for &pane in panes {
        evict_local_pane_cache(shared, pane);
    }
}

fn evict_restored_pane_caches(shared: &Shared, panes: &[thurm_proto::PaneInfo]) {
    for info in panes {
        evict_local_pane_cache(shared, info.id);
    }
}

fn execute_daemon_request(
    shared: &Shared,
    client: &Client,
    req: Request,
    timeout: Option<std::time::Duration>,
    direct: bool,
) -> Result<Response, String> {
    let doomed_undoable = undoable_panes_for_request(&req);
    match client.request_timeout(req, timeout) {
        Ok(resp) => {
            if matches!(resp, Response::Ok) && !doomed_undoable.is_empty() {
                evict_undoable_close_caches(shared, &doomed_undoable);
            }
            match &resp {
                Response::UndoRestored { panes } => {
                    evict_restored_pane_caches(shared, panes);
                }
                Response::UndoRestoredWithIdentity { panes } => {
                    for ident in panes {
                        evict_local_pane_cache(shared, ident.info.id);
                    }
                }
                _ => {}
            }
            Ok(resp)
        }
        Err(e) => {
            if matches!(e, ::thurm_client::ClientError::Timeout) && direct {
                Err("the host did not answer in time".into())
            } else {
                Err(e.to_string())
            }
        }
    }
}

fn daemon_request(
    shared: &Shared,
    client: &Client,
    req: Request,
    timeout_ms: u64,
    direct: bool,
) -> String {
    let timeout = (timeout_ms > 0).then(|| std::time::Duration::from_millis(timeout_ms));
    match execute_daemon_request(shared, client, req, timeout, direct) {
        Ok(resp) => serde_json::to_string(&resp).unwrap_or_else(error_json),
        Err(e) => error_json(e),
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_send(client: *mut thurm_client, json: *const c_char) {
    let Some(c) = (unsafe { client_ref(client) }) else {
        return;
    };
    let Some(json) = (unsafe { opt_str(json) }) else {
        return;
    };
    match parse_request_str(json, RequestCaps::from_client(&c.client)) {
        Ok(req) => {
            if let Err(req) = c.local_request(req) {
                let _ = send_checked(&c.client, req);
            }
        }
        Err(e) => log::warn!("thurm_send: {e}"),
    }
}

/// Whether the connected daemon advertises [`thurm_proto::CAP_UNDO_CLOSE`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_supports_undo_close(client: *mut thurm_client) -> bool {
    let Some(c) = (unsafe { client_ref(client) }) else {
        return false;
    };
    c.client.has_capability(thurm_proto::CAP_UNDO_CLOSE)
}

/// Closes `pane` undoably for up to `undoable_for_secs` seconds (clamped to
/// [`thurm_proto::MAX_UNDOABLE_FOR_SECS`]), falling back to `ClosePane` when
/// `undoable_for_secs == 0` or the daemon lacks `undo_close`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_close_pane_undoable(
    client: *mut thurm_client,
    pane: u64,
    undoable_for_secs: u32,
) -> bool {
    let Some(c) = (unsafe { client_ref(client) }) else {
        return false;
    };
    let req = if undoable_for_secs > 0 && c.client.has_capability(thurm_proto::CAP_UNDO_CLOSE) {
        Request::ClosePaneUndoable {
            pane,
            undoable_for_secs: undoable_for_secs.min(thurm_proto::MAX_UNDOABLE_FOR_SECS),
        }
    } else {
        Request::ClosePane { pane }
    };
    matches!(
        execute_daemon_request(
            &c.shared,
            &c.client,
            req,
            Some(std::time::Duration::from_secs(10)),
            direct_host(c),
        ),
        Ok(Response::Ok)
    )
}

/// Atomically closes `count` panes (`1..=MAX_UNDO_GROUP_PANES`) undoably for up to
/// `undoable_for_secs` seconds (clamped to `MAX_UNDOABLE_FOR_SECS`), falling back to
/// individual `ClosePane` requests when `undoable_for_secs == 0` or the daemon lacks
/// `undo_close`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_close_panes_undoable(
    client: *mut thurm_client,
    panes: *const u64,
    count: usize,
    undoable_for_secs: u32,
) -> bool {
    let Some(c) = (unsafe { client_ref(client) }) else {
        return false;
    };
    if count == 0 || count > thurm_proto::MAX_UNDO_GROUP_PANES || panes.is_null() {
        return false;
    }
    let pane_ids = unsafe { std::slice::from_raw_parts(panes, count) }.to_vec();
    let mut seen = std::collections::HashSet::with_capacity(pane_ids.len());
    if !pane_ids.iter().all(|id| seen.insert(*id)) {
        return false;
    }
    if undoable_for_secs > 0 && c.client.has_capability(thurm_proto::CAP_UNDO_CLOSE) {
        let secs = undoable_for_secs.min(thurm_proto::MAX_UNDOABLE_FOR_SECS);
        matches!(
            execute_daemon_request(
                &c.shared,
                &c.client,
                Request::ClosePanesUndoable {
                    panes: pane_ids,
                    undoable_for_secs: secs,
                },
                Some(std::time::Duration::from_secs(10)),
                direct_host(c),
            ),
            Ok(Response::Ok)
        )
    } else {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut all_ok = true;
        for pane in pane_ids {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                all_ok = false;
                break;
            }
            match c
                .client
                .request_timeout(Request::ClosePane { pane }, Some(remaining))
            {
                Ok(Response::Ok) => {}
                Err(::thurm_client::ClientError::Timeout | ::thurm_client::ClientError::Disconnected) => {
                    all_ok = false;
                    break;
                }
                Ok(_) | Err(_) => {
                    all_ok = false;
                }
            }
        }
        all_ok
    }
}

/// Restores the most recent undoable close for this caller, returning a JSON array of
/// restored [`thurm_proto::PaneInfo`] objects (freed with `thurm_string_free`) or `NULL`
/// on empty/error/unsupported.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_undo_close(client: *mut thurm_client) -> *mut c_char {
    let Some(c) = (unsafe { client_ref(client) }) else {
        return std::ptr::null_mut();
    };
    if !c.client.has_capability(thurm_proto::CAP_UNDO_CLOSE) {
        return std::ptr::null_mut();
    }
    match execute_daemon_request(
        &c.shared,
        &c.client,
        Request::UndoClose,
        Some(std::time::Duration::from_secs(10)),
        direct_host(c),
    ) {
        Ok(Response::UndoRestored { panes }) if !panes.is_empty() => serde_json::to_string(&panes)
            .ok()
            .map(into_c)
            .unwrap_or(std::ptr::null_mut()),
        Ok(Response::UndoRestoredWithIdentity { panes }) if !panes.is_empty() => {
            let infos: Vec<thurm_proto::PaneInfo> = panes.into_iter().map(|p| p.info).collect();
            serde_json::to_string(&infos)
                .ok()
                .map(into_c)
                .unwrap_or(std::ptr::null_mut())
        }
        _ => std::ptr::null_mut(),
    }
}

/// Whether the connected daemon advertises [`thurm_proto::CAP_PENDING_PROMPT`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_supports_pending_prompt(client: *mut thurm_client) -> bool {
    unsafe { client_ref(client) }
        .is_some_and(|c| c.client.has_capability(thurm_proto::CAP_PENDING_PROMPT))
}

/// Whether the connected daemon advertises [`thurm_proto::CAP_PERMISSION_ACTIONS`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_supports_permission_actions(client: *mut thurm_client) -> bool {
    unsafe { client_ref(client) }
        .is_some_and(|c| c.client.has_capability(thurm_proto::CAP_PERMISSION_ACTIONS))
}

/// Whether the connected daemon advertises [`thurm_proto::CAP_AGENT_INTERRUPT`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_supports_agent_interrupt(client: *mut thurm_client) -> bool {
    unsafe { client_ref(client) }
        .is_some_and(|c| c.client.has_capability(thurm_proto::CAP_AGENT_INTERRUPT))
}

/// Fetches pending permission prompt metadata (including verbatim request when available) for
/// `pane`. Synchronous helper waiting up to 10s; returns heap-allocated JSON or `NULL` on NULL
/// `client`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_get_pending_prompt(
    client: *mut thurm_client,
    pane: u64,
) -> *mut c_char {
    let Some(c) = (unsafe { client_ref(client) }) else {
        return std::ptr::null_mut();
    };
    if !c.client.has_capability(thurm_proto::CAP_PENDING_PROMPT) {
        return into_c(error_json(
            "this daemon does not support pending-prompt inspection",
        ));
    }
    into_c(daemon_request(
        &c.shared,
        &c.client,
        Request::GetPendingPrompt { pane },
        10_000,
        direct_host(c),
    ))
}

/// Answers permission `prompt` in `pane` with `action` (`"allow_once"`, `"allow_for_session"`,
/// `"deny"`, or `"deny_with_reason"`). Synchronous helper waiting up to 10s; returns
/// heap-allocated JSON or `NULL` on NULL `client`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_answer_permission_with(
    client: *mut thurm_client,
    pane: u64,
    prompt: u64,
    action: *const c_char,
    reason: *const c_char,
) -> *mut c_char {
    let Some(c) = (unsafe { client_ref(client) }) else {
        return std::ptr::null_mut();
    };
    let parsed_action = match unsafe { opt_str(action) } {
        Some("allow_once") => PermissionAction::AllowOnce,
        Some("allow_for_session") => PermissionAction::AllowForSession,
        Some("deny") => PermissionAction::Deny,
        Some("deny_with_reason") => {
            let Some(raw) = (unsafe { opt_str(reason) }) else {
                return into_c(error_json("invalid denial reason"));
            };
            match thurm_proto::sanitize_denial_reason(raw) {
                Ok(clean) => PermissionAction::DenyWithReason { reason: clean },
                Err(e) => return into_c(error_json(e)),
            }
        }
        _ => return into_c(error_json("unknown permission action")),
    };
    let req = if c
        .client
        .has_capability(thurm_proto::CAP_PERMISSION_ACTIONS)
    {
        Request::AnswerPermissionWith {
            pane,
            prompt,
            action: parsed_action,
        }
    } else {
        match parsed_action {
            PermissionAction::AllowOnce => Request::AnswerPermission {
                pane,
                prompt,
                allow: true,
            },
            PermissionAction::Deny => Request::AnswerPermission {
                pane,
                prompt,
                allow: false,
            },
            PermissionAction::AllowForSession | PermissionAction::DenyWithReason { .. } => {
                return into_c(error_json(
                    "this daemon does not support extended permission actions",
                ));
            }
        }
    };
    into_c(daemon_request(
        &c.shared,
        &c.client,
        req,
        10_000,
        direct_host(c),
    ))
}

/// Interrupts a working agent in `pane`. Synchronous helper waiting up to 10s; returns
/// heap-allocated JSON or `NULL` on NULL `client`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_interrupt_agent(
    client: *mut thurm_client,
    pane: u64,
) -> *mut c_char {
    let Some(c) = (unsafe { client_ref(client) }) else {
        return std::ptr::null_mut();
    };
    if !c.client.has_capability(thurm_proto::CAP_AGENT_INTERRUPT) {
        return into_c(error_json("this daemon does not support agent interrupt"));
    }
    into_c(daemon_request(
        &c.shared,
        &c.client,
        Request::InterruptAgent { pane },
        10_000,
        direct_host(c),
    ))
}

/// Whether the connected daemon advertises [`thurm_proto::CAP_GIT_DIFF`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_supports_git_diff(client: *mut thurm_client) -> bool {
    unsafe { client_ref(client) }
        .is_some_and(|c| c.client.has_capability(thurm_proto::CAP_GIT_DIFF))
}

/// Whether the connected daemon advertises [`thurm_proto::CAP_GIT_DIFF_SCOPES`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_supports_git_diff_scopes(client: *mut thurm_client) -> bool {
    unsafe { client_ref(client) }
        .is_some_and(|c| c.client.has_capability(thurm_proto::CAP_GIT_DIFF_SCOPES))
}

/// Asynchronously fetches a scoped git diff for `pane`.
///
/// `scope_json` may be NULL (defaults to `"working"`), or a JSON-encoded [`GitDiffScope`].
/// `timeout_ms == 0` defaults to `12000` ms. Falls back to [`Request::GitDiff`] only when
/// `scope` is [`GitDiffScope::Working`] and the daemon lacks `git-diff-scopes` while
/// advertising `git-diff`. Guarantees `cb` is invoked on every exit path.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_git_diff_scoped_async(
    client: *mut thurm_client,
    pane: u64,
    scope_json: *const c_char,
    timeout_ms: u64,
    cb: thurm_response_cb,
    ctx: *mut c_void,
) {
    let reply = move |ctx: Ctx, out: String| {
        if let Some(cb) = cb {
            unsafe { cb(ctx.0, into_c(out)) };
        }
    };
    let ctx = Ctx(ctx);
    let Some(c) = (unsafe { client_ref(client) }) else {
        return reply(ctx, error_json("null client"));
    };
    if direct_host(c) {
        return reply(ctx, error_json("git diff requires a paired host running Thurm"));
    }
    let scope = if scope_json.is_null() {
        GitDiffScope::Working
    } else {
        let Some(raw) = (unsafe { opt_str(scope_json) }) else {
            return reply(ctx, error_json("invalid scope string"));
        };
        let parsed: GitDiffScope = match serde_json::from_str(raw) {
            Ok(s) => s,
            Err(e) => return reply(ctx, error_json(format!("invalid git diff scope: {e}"))),
        };
        match parsed {
            GitDiffScope::Commit { rev } => match rev
                .as_deref()
                .map(thurm_proto::validate_commit_ref)
                .transpose()
            {
                Ok(normalized) => GitDiffScope::Commit {
                    rev: normalized.flatten(),
                },
                Err(e) => return reply(ctx, error_json(e)),
            },
            other => other,
        }
    };
    let req = if c.client.has_capability(thurm_proto::CAP_GIT_DIFF_SCOPES) {
        Request::GitDiffScoped { pane, scope }
    } else if matches!(scope, GitDiffScope::Working) {
        if c.client.has_capability(thurm_proto::CAP_GIT_DIFF) {
            Request::GitDiff { pane }
        } else {
            return reply(ctx, error_json("this daemon does not support git-diff"));
        }
    } else {
        return reply(
            ctx,
            error_json("this daemon does not support scoped git diffs"),
        );
    };
    let effective_timeout_ms = if timeout_ms == 0 {
        DEFAULT_GIT_DIFF_TIMEOUT_MS
    } else {
        timeout_ms
    };
    dispatch_daemon_request_async(c, req, effective_timeout_ms, cb, ctx);
}

/// Synchronous convenience wrapper over [`thurm_git_diff_scoped_async`] (12 s default timeout).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_git_diff_scoped(
    client: *mut thurm_client,
    pane: u64,
    scope_json: *const c_char,
) -> *mut c_char {
    sync_from_async(|cb, ctx| unsafe {
        thurm_git_diff_scoped_async(client, pane, scope_json, 0, cb, ctx);
    })
}

/// Asynchronously fetches recent commits for `pane`'s repository. Requires `git-diff-scopes`.
///
/// `limit == 0` sends `limit: None` (daemon default: 20); non-zero values are clamped to
/// `1..=50`. `timeout_ms == 0` defaults to `12000` ms. Guarantees `cb` is invoked on every exit
/// path.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_git_commits_async(
    client: *mut thurm_client,
    pane: u64,
    limit: u32,
    timeout_ms: u64,
    cb: thurm_response_cb,
    ctx: *mut c_void,
) {
    let reply = move |ctx: Ctx, out: String| {
        if let Some(cb) = cb {
            unsafe { cb(ctx.0, into_c(out)) };
        }
    };
    let ctx = Ctx(ctx);
    let Some(c) = (unsafe { client_ref(client) }) else {
        return reply(ctx, error_json("null client"));
    };
    if direct_host(c) {
        return reply(ctx, error_json("git diff requires a paired host running Thurm"));
    }
    if !c.client.has_capability(thurm_proto::CAP_GIT_DIFF_SCOPES) {
        return reply(
            ctx,
            error_json("this daemon does not support git commit history"),
        );
    }
    let req_limit = (limit > 0).then(|| limit.clamp(1, 50));
    let effective_timeout_ms = if timeout_ms == 0 {
        DEFAULT_GIT_DIFF_TIMEOUT_MS
    } else {
        timeout_ms
    };
    dispatch_daemon_request_async(
        c,
        Request::GitCommits {
            pane,
            limit: req_limit,
        },
        effective_timeout_ms,
        cb,
        ctx,
    );
}

/// Synchronous convenience wrapper over [`thurm_git_commits_async`] (12 s default timeout).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_git_commits(
    client: *mut thurm_client,
    pane: u64,
    limit: u32,
) -> *mut c_char {
    sync_from_async(|cb, ctx| unsafe {
        thurm_git_commits_async(client, pane, limit, 0, cb, ctx);
    })
}

#[cfg(feature = "desktop")]
const DEFAULT_PROGRAM_RESUME_TIMEOUT_MS: u64 = 10_000;

/// Whether the connected daemon advertises [`thurm_proto::CAP_PROGRAM_RESUME_V2`].
/// Desktop-only (`desktop` feature).
#[cfg(feature = "desktop")]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_supports_program_resume_v2(client: *mut thurm_client) -> bool {
    unsafe { client_ref(client) }
        .is_some_and(|c| c.client.has_capability(thurm_proto::CAP_PROGRAM_RESUME_V2))
}

/// Asynchronously fetches Program Resume v2 records (`Response::ResumeRecordsV2`) for one pane
/// (`!all_panes`) or all panes (`all_panes == true`). Desktop-only (`desktop` feature).
///
/// When `timeout_ms == 0`, defaults to `10_000` ms. Invokes `cb(ctx, json)` on every exit path
/// (including NULL `client`, unsupported daemon, or spawn failure). Free `json` with
/// `thurm_string_free()`.
#[cfg(feature = "desktop")]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_resume_records_v2_async(
    client: *mut thurm_client,
    all_panes: bool,
    pane: u64,
    timeout_ms: u64,
    cb: thurm_response_cb,
    ctx: *mut c_void,
) {
    let reply = move |ctx: Ctx, out: String| {
        if let Some(cb) = cb {
            unsafe { cb(ctx.0, into_c(out)) };
        }
    };
    let ctx = Ctx(ctx);
    let Some(c) = (unsafe { client_ref(client) }) else {
        return reply(ctx, error_json("null client"));
    };
    if !c
        .client
        .has_capability(thurm_proto::CAP_PROGRAM_RESUME_V2)
    {
        return reply(
            ctx,
            error_json("this daemon does not support program-resume-v2"),
        );
    }
    let effective_timeout_ms = if timeout_ms == 0 {
        DEFAULT_PROGRAM_RESUME_TIMEOUT_MS
    } else {
        timeout_ms
    };
    dispatch_daemon_request_async(
        c,
        Request::ResumeRecordsV2 {
            pane: (!all_panes).then_some(pane),
        },
        effective_timeout_ms,
        cb,
        ctx,
    );
}

/// Synchronous convenience wrapper over [`thurm_resume_records_v2_async`] (10 s timeout).
/// Desktop-only (`desktop` feature). Returns heap-allocated JSON (`{"ResumeRecordsV2":[...]}` or
/// `{"error":"..."}`), or `NULL` if `client` is NULL. Free with `thurm_string_free()`.
#[cfg(feature = "desktop")]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_resume_records_v2(
    client: *mut thurm_client,
    all_panes: bool,
    pane: u64,
) -> *mut c_char {
    if unsafe { client_ref(client) }.is_none() {
        return std::ptr::null_mut();
    }
    sync_from_async(|cb, ctx| unsafe {
        thurm_resume_records_v2_async(
            client,
            all_panes,
            pane,
            DEFAULT_PROGRAM_RESUME_TIMEOUT_MS,
            cb,
            ctx,
        );
    })
}

impl thurm_client {
    /// Requests about what the app shows (viewport, selection, search) are answered by the
    /// pane's local copy; anything else comes back to go to the daemon.
    #[allow(clippy::result_large_err)]
    fn local_request(&self, req: Request) -> Result<Response, Request> {
        let pane = match &req {
            Request::Selection { pane, .. }
            | Request::CopySelection { pane }
            | Request::Search { pane, .. }
            | Request::Scroll { pane, .. } => *pane,
            Request::SetAppearance { dark } => {
                if let Some(panes) = self.shared.set_dark_panes(*dark) {
                    for pane in panes {
                        fire_frame(self.on_frame, &self.ctx, pane);
                    }
                }
                return Err(req);
            }
            _ => return Err(req),
        };
        let Some(local) = self.shared.local_entry(pane) else {
            return Err(req);
        };
        let is_scroll_or_search = matches!(req, Request::Search { .. } | Request::Scroll { .. });
        let is_copy_selection = matches!(req, Request::CopySelection { .. });
        let mut guard = local.pane.lock();
        let Some(l) = guard.as_mut() else {
            return Err(req);
        };
        let resp = match req {
            Request::Selection { op, .. } => {
                l.term.selection(op);
                Response::Ok
            }
            Request::CopySelection { .. } => Response::Text(l.term.selection_text()),
            Request::Search {
                query, direction, ..
            } => Response::Search {
                found: l.term.search(query.as_deref(), direction),
            },
            Request::Scroll { scroll, .. } => {
                l.term.scroll(scroll);
                Response::Ok
            }
            _ => unreachable!(),
        };
        local.sync_key_state(&mut l.term);
        drop(guard);
        if is_scroll_or_search {
            schedule_idle_compress(&self.shared, pane, &local);
        }
        if !is_copy_selection {
            fire_frame(self.on_frame, &self.ctx, pane);
        }
        Ok(resp)
    }

    /// Bytes the local copy encoded for the program (keys, mouse reports).
    fn input(&self, pane: PaneId, data: Vec<u8>) {
        if !data.is_empty() {
            send_checked(&self.client, Request::Input { pane, data });
        }
    }
}

/// Enqueues `req` onto `client`. If the bounded outgoing byte queue is full (peer/tunnel stalled),
/// forces a disconnect immediately rather than silently discarding accepted UI input or control
/// frames on an apparently live connection, allowing the UI to show offline state and resync.
fn send_checked(client: &Client, req: Request) -> bool {
    match client.send(req) {
        Ok(()) => true,
        Err(ClientError::QueueFull) => {
            log::warn!(
                "thurm-ffi: outgoing queue full; closing stalled connection to resynchronize"
            );
            client.force_close();
            false
        }
        Err(_) => false,
    }
}

fn send_subscribe_checked(
    shared: &Arc<Shared>,
    client: &Client,
    pane: PaneId,
    req: Request,
    sent_gen: (u64, u64),
) -> bool {
    let weak = Arc::downgrade(shared);
    let res = client.send_with_reply(req, move |reply| {
        let Err(err) = reply else {
            return;
        };
        if err == "disconnected" {
            return;
        }
        let Some(shared) = weak.upgrade() else {
            return;
        };
        let mut subs = shared.subs.lock();
        if subs.gen_of(pane) == sent_gen {
            subs.pending_attach.remove(&pane);
            subs.subscribed.remove(&pane);
            subs.remove_warm(pane);
            shared.pending_replays.lock().remove(&pane);
            shared.pending_replays_cv.notify_all();
            if let Some(entry) = shared.retained_pending.lock().remove(&pane) {
                restash_retained(&shared, pane, entry);
            }
        }
    });
    match res {
        Ok(()) => true,
        Err(ClientError::QueueFull) => {
            log::warn!(
                "thurm-ffi: outgoing queue full; closing stalled connection to resynchronize"
            );
            client.force_close();
            false
        }
        Err(_) => false,
    }
}

fn send(client: *mut thurm_client, req: Request) {
    if let Some(c) = unsafe { client_ref(client) } {
        send_checked(&c.client, req);
    }
}

fn try_pop_retained(shared: &Shared, pane: PaneId) -> Option<(Arc<LocalEntry>, u64)> {
    if !shared.delta_attach.load(Ordering::Acquire) {
        return None;
    }
    let daemon_pid = shared.daemon_pid.load(Ordering::Acquire);
    if daemon_pid == 0 {
        return None;
    }
    let retention_key = shared.retention_key.lock().clone()?;
    if retention_key.is_empty() {
        return None;
    }
    let entry = pop_retained(&retention_key, daemon_pid, pane)?;
    let cfg = shared.engine.lock().engine_config();
    let seq = {
        let mut guard = entry.pane.lock();
        let l = guard.as_mut()?;
        let seq = l.seq?;
        l.term.set_config(cfg);
        l.view = ClientView::new();
        entry.sync_key_state(&mut l.term);
        Some(seq)
    }?;
    Some((entry, seq))
}

fn restash_retained(shared: &Shared, pane: PaneId, entry: Arc<LocalEntry>) {
    if !shared.delta_attach.load(Ordering::Acquire) {
        return;
    }
    let daemon_pid = shared.daemon_pid.load(Ordering::Acquire);
    let Some(retention_key) = shared.retention_key.lock().clone() else {
        return;
    };
    if retention_key.is_empty() || daemon_pid == 0 {
        return;
    }
    {
        let guard = entry.pane.lock();
        if !guard.as_ref().is_some_and(|l| l.seq.is_some()) {
            return;
        }
    }
    entry.compress_scheduled.store(false, Ordering::Release);
    let mut map = retained_panes().lock();
    map.entry((retention_key, daemon_pid, pane))
        .or_insert(RetainedPane {
            entry,
            retained_at: Instant::now(),
        });
    prune_retained_locked(&mut map);
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_set_retention_key(client: *mut thurm_client, key: *const c_char) {
    let Some(c) = (unsafe { client_ref(client) }) else {
        return;
    };
    let key = unsafe { opt_str(key) }.map(str::to_owned);
    c.shared.set_retention_key(key);
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_clear_retained(key: *const c_char) {
    let mut map = retained_panes().lock();
    if key.is_null() {
        map.clear();
    } else if let Some(k) = unsafe { opt_str(key) } {
        map.retain(|(rk, _, _), _| rk != k);
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_subscribe(client: *mut thurm_client, pane: u64) {
    let Some(c) = (unsafe { client_ref(client) }) else {
        return;
    };
    let fire = {
        let mut subs = c.shared.subs.lock();
        let already_subscribed = if subs.subscribed.contains(&pane) {
            let warm_hit = c.shared.locals.lock().get(&pane).cloned();
            if let Some(entry) = warm_hit {
                *subs.active.entry(pane).or_insert(0) += 1;
                subs.remove_warm(pane);
                {
                    let mut w = entry.warm.lock();
                    w.is_high = true;
                    warm_worker().promote_locked(c.shared.id, pane);
                }
                return {
                    drop(subs);
                    fire_frame(c.on_frame, &c.ctx, pane);
                };
            }
            let in_flight = subs.pending_attach.contains(&pane)
                || c.shared.pending_replays.lock().contains_key(&pane)
                || c.shared.retained_pending.lock().contains_key(&pane);
            if in_flight {
                *subs.active.entry(pane).or_insert(0) += 1;
                subs.remove_warm(pane);
                true
            } else {
                subs.subscribed.remove(&pane);
                subs.remove_warm(pane);
                false
            }
        } else {
            false
        };
        if !already_subscribed {
            let next_gen = subs.next_gen(pane);
            if let Some((retained, since_seq)) = try_pop_retained(&c.shared, pane) {
                c.shared.retained_pending.lock().insert(pane, retained);
                if send_subscribe_checked(
                    &c.shared,
                    &c.client,
                    pane,
                    Request::SubscribeSince { pane, since_seq },
                    next_gen,
                ) {
                    *subs.active.entry(pane).or_insert(0) += 1;
                    subs.remove_warm(pane);
                    subs.subscribed.insert(pane);
                    subs.note_subscribe_sent(pane);
                    c.shared.pending_attach_chunks.lock().remove(&pane);
                } else if let Some(entry) = c.shared.retained_pending.lock().remove(&pane) {
                    restash_retained(&c.shared, pane, entry);
                }
            } else if send_subscribe_checked(
                &c.shared,
                &c.client,
                pane,
                Request::Subscribe { pane },
                next_gen,
            ) {
                *subs.active.entry(pane).or_insert(0) += 1;
                subs.remove_warm(pane);
                subs.subscribed.insert(pane);
                subs.note_subscribe_sent(pane);
                c.shared.pending_attach_chunks.lock().remove(&pane);
            }
        }
        false
    };
    if fire {
        fire_frame(c.on_frame, &c.ctx, pane);
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_unsubscribe(client: *mut thurm_client, pane: u64) {
    let Some(c) = (unsafe { client_ref(client) }) else {
        return;
    };
    let mut subs = c.shared.subs.lock();
    if let Some(count) = subs.active.get_mut(&pane) {
        *count = count.saturating_sub(1);
        if *count > 0 {
            return;
        }
        subs.active.remove(&pane);
    }
    if subs.warm_limit > 0 && subs.subscribed.contains(&pane) {
        // Keep the local copy subscribed and warm in LRU order.
        subs.remove_warm(pane);
        subs.warm_order.push_back(pane);
        if let Some(entry) = c.shared.locals.lock().get(&pane).cloned() {
            entry.warm.lock().is_high = false;
        }
        subs.evict_excess(&c.shared, &c.client);
    } else if subs.warm_limit == 0 {
        // Legacy behavior: drop copy immediately and unsubscribe on the daemon.
        let was_subscribed = subs.subscribed.remove(&pane);
        c.shared.pending_replays.lock().remove(&pane);
        c.shared.pending_replays_cv.notify_all();
        let old = {
            let mut locals = c.shared.locals.lock();
            let removed = locals.remove(&pane);
            c.shared.published_blocks.lock().remove(&pane);
            c.shared.published_flow.lock().remove(&pane);
            removed
        };
        if let Some(old) = old {
            old.cancel_warm(&c.shared.warm_queued_bytes);
        }
        c.shared.retained_pending.lock().remove(&pane);
        c.shared.pending_attach_chunks.lock().remove(&pane);
        sync_timer_worker().cancel_pane(c.shared.id, pane);
        if was_subscribed {
            subs.note_unsubscribe_sent(pane);
        }
        send_checked(&c.client, Request::Unsubscribe { pane });
    } else {
        c.shared.pending_replays.lock().remove(&pane);
        c.shared.pending_replays_cv.notify_all();
        let old = {
            let mut locals = c.shared.locals.lock();
            let removed = locals.remove(&pane);
            c.shared.published_blocks.lock().remove(&pane);
            c.shared.published_flow.lock().remove(&pane);
            removed
        };
        if let Some(old) = old {
            old.cancel_warm(&c.shared.warm_queued_bytes);
        }
        c.shared.retained_pending.lock().remove(&pane);
        sync_timer_worker().cancel_pane(c.shared.id, pane);
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_set_warm_limit(client: *mut thurm_client, limit: u32) {
    let Some(c) = (unsafe { client_ref(client) }) else {
        return;
    };
    let mut subs = c.shared.subs.lock();
    subs.warm_limit = limit as usize;
    subs.evict_excess(&c.shared, &c.client);
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_evict_pane(client: *mut thurm_client, pane: u64) {
    let Some(c) = (unsafe { client_ref(client) }) else {
        return;
    };
    let mut subs = c.shared.subs.lock();
    subs.active.remove(&pane);
    subs.remove_warm(pane);
    let was_subscribed = subs.subscribed.remove(&pane);
    c.shared.pending_replays.lock().remove(&pane);
    c.shared.pending_replays_cv.notify_all();
    let old = {
        let mut locals = c.shared.locals.lock();
        let removed = locals.remove(&pane);
        c.shared.published_blocks.lock().remove(&pane);
        c.shared.published_flow.lock().remove(&pane);
        removed
    };
    if let Some(old) = old {
        old.cancel_warm(&c.shared.warm_queued_bytes);
    }
    c.shared.retained_pending.lock().remove(&pane);
    c.shared.pending_attach_chunks.lock().remove(&pane);
    sync_timer_worker().cancel_pane(c.shared.id, pane);
    let key = c.shared.retention_key.lock().clone();
    let pid = c.shared.daemon_pid.load(Ordering::Acquire);
    remove_retained_pane(key.as_deref(), pid, pane);
    if was_subscribed {
        subs.note_unsubscribe_sent(pane);
        send_checked(&c.client, Request::Unsubscribe { pane });
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_prewarm_pane(client: *mut thurm_client, pane: u64) {
    let Some(c) = (unsafe { client_ref(client) }) else {
        return;
    };
    let mut subs = c.shared.subs.lock();
    if subs.warm_limit == 0 || subs.active.contains_key(&pane) {
        return;
    }
    if subs.subscribed.contains(&pane) {
        let has_local = c.shared.locals.lock().contains_key(&pane);
        let in_flight = subs.pending_attach.contains(&pane)
            || c.shared.pending_replays.lock().contains_key(&pane)
            || c.shared.retained_pending.lock().contains_key(&pane);
        if has_local || in_flight {
            return;
        }
        subs.subscribed.remove(&pane);
        subs.remove_warm(pane);
    }
    let next_gen = subs.next_gen(pane);
    if let Some((retained, since_seq)) = try_pop_retained(&c.shared, pane) {
        c.shared.retained_pending.lock().insert(pane, retained);
        if send_subscribe_checked(
            &c.shared,
            &c.client,
            pane,
            Request::SubscribeSince { pane, since_seq },
            next_gen,
        ) {
            subs.subscribed.insert(pane);
            subs.note_subscribe_sent(pane);
            c.shared.pending_attach_chunks.lock().remove(&pane);
            subs.warm_order.push_back(pane);
            subs.evict_excess(&c.shared, &c.client);
        } else if let Some(entry) = c.shared.retained_pending.lock().remove(&pane) {
            restash_retained(&c.shared, pane, entry);
        }
    } else if send_subscribe_checked(
        &c.shared,
        &c.client,
        pane,
        Request::Subscribe { pane },
        next_gen,
    ) {
        subs.subscribed.insert(pane);
        subs.note_subscribe_sent(pane);
        c.shared.pending_attach_chunks.lock().remove(&pane);
        subs.warm_order.push_back(pane);
        subs.evict_excess(&c.shared, &c.client);
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_input(
    client: *mut thurm_client,
    pane: u64,
    data: *const u8,
    len: usize,
) {
    if data.is_null() || len == 0 {
        return;
    }
    let data = unsafe { std::slice::from_raw_parts(data, len) }.to_vec();
    clear_local_selection(client, pane);
    send(client, Request::Input { pane, data });
}

fn clear_local_selection(client: *mut thurm_client, pane: PaneId) {
    let Some(c) = (unsafe { client_ref(client) }) else {
        return;
    };
    let Some(local) = c.shared.local_entry(pane) else {
        return;
    };
    if (local.key_state.load(Ordering::Acquire) & key_mode::HAS_SELECTION) == 0 {
        return;
    }
    let cleared = {
        let mut guard = local.pane.lock();
        let Some(l) = guard.as_mut() else {
            return;
        };
        let cleared = l.term.clear_selection();
        if cleared {
            local.sync_key_state(&mut l.term);
        }
        cleared
    };
    if cleared {
        fire_frame(c.on_frame, &c.ctx, pane);
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_paste(client: *mut thurm_client, pane: u64, text: *const c_char) {
    if let Some(t) = unsafe { opt_str(text) } {
        clear_local_selection(client, pane);
        send(
            client,
            Request::Paste {
                pane,
                text: t.to_owned(),
            },
        );
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_resize(
    client: *mut thurm_client,
    pane: u64,
    cols: u16,
    rows: u16,
    cell_width: u16,
    cell_height: u16,
) {
    send(
        client,
        Request::Resize {
            pane,
            size: PaneSize {
                cols,
                rows,
                cell_width,
                cell_height,
            },
        },
    );
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_focus(client: *mut thurm_client, pane: u64, focused: bool) {
    send(client, Request::Focus { pane, focused });
}

pub fn named_key(code: u32) -> Option<NamedKey> {
    use NamedKey::*;
    Some(match code {
        1 => Escape,
        2 => Enter,
        3 => Tab,
        4 => Backspace,
        5 => Insert,
        6 => Delete,
        7 => Left,
        8 => Right,
        9 => Up,
        10 => Down,
        11 => PageUp,
        12 => PageDown,
        13 => Home,
        14 => End,
        15 => CapsLock,
        16 => ScrollLock,
        17 => NumLock,
        18 => PrintScreen,
        19 => Pause,
        20 => Menu,
        21 => Kp0,
        22 => Kp1,
        23 => Kp2,
        24 => Kp3,
        25 => Kp4,
        26 => Kp5,
        27 => Kp6,
        28 => Kp7,
        29 => Kp8,
        30 => Kp9,
        31 => KpDecimal,
        32 => KpDivide,
        33 => KpMultiply,
        34 => KpSubtract,
        35 => KpAdd,
        36 => KpEnter,
        37 => KpEqual,
        38 => LeftShift,
        39 => LeftControl,
        40 => LeftAlt,
        41 => LeftSuper,
        42 => RightShift,
        43 => RightControl,
        44 => RightAlt,
        45 => RightSuper,
        46 => VolumeDown,
        47 => VolumeUp,
        48 => VolumeMute,
        100..=134 => F((code - 99) as u8),
        _ => return None,
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_key(
    client: *mut thurm_client,
    pane: u64,
    ev: *const thurm_key_event,
) {
    let Some(ev) = (unsafe { ev.as_ref() }) else {
        return;
    };
    let Some(c) = (unsafe { client_ref(client) }) else {
        return;
    };
    let local_entry = c.shared.local_entry(pane);
    if let Some(entry) = &local_entry {
        let state = entry.key_state.load(Ordering::Acquire);
        if ev.action == 2 && !key_mode::kitty_report_event_types(state) {
            return;
        }
    }
    let key = if ev.kind == 1 {
        match named_key(ev.code) {
            Some(k) => Key::Named(k),
            None => return,
        }
    } else {
        match char::from_u32(ev.code) {
            Some(c) => Key::Char(c),
            None => return,
        }
    };
    let action = match ev.action {
        1 => KeyAction::Repeat,
        2 => KeyAction::Release,
        _ => KeyAction::Press,
    };
    let key = KeyEvent {
        key,
        mods: ev.mods,
        action,
        text: unsafe { opt_str(ev.text) }.unwrap_or("").to_owned(),
        shifted: (ev.shifted != 0)
            .then(|| char::from_u32(ev.shifted))
            .flatten(),
        base_layout: (ev.base_layout != 0)
            .then(|| char::from_u32(ev.base_layout))
            .flatten(),
    };
    match local_entry {
        Some(entry) => {
            let state = entry.key_state.load(Ordering::Acquire);
            if key.action == KeyAction::Release && !key_mode::kitty_report_event_types(state) {
                return;
            }
            let bytes = entry.key_enc.lock().encode(state, &key);
            if !bytes.is_empty() {
                let types_input = thurm_term::keys::types_input(&key);
                let need_pane_mut = (state & key_mode::SCROLLED_BACK) != 0
                    || (types_input && (state & key_mode::HAS_SELECTION) != 0);
                if need_pane_mut {
                    let cleared = {
                        let mut guard = entry.pane.lock();
                        if let Some(l) = guard.as_mut() {
                            l.term.scroll_to_bottom_if_needed();
                            let cleared = if types_input {
                                l.term.clear_selection()
                            } else {
                                false
                            };
                            entry.sync_key_state(&mut l.term);
                            cleared
                        } else {
                            false
                        }
                    };
                    if cleared {
                        fire_frame(c.on_frame, &c.ctx, pane);
                    }
                }
            }
            c.input(pane, bytes);
        }
        None => {
            send_checked(&c.client, Request::Key { pane, key });
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_has_selection(client: *mut thurm_client, pane: u64) -> bool {
    let Some(c) = (unsafe { client_ref(client) }) else {
        return false;
    };
    c.shared
        .local_entry(pane)
        .is_some_and(|e| (e.key_state.load(Ordering::Acquire) & key_mode::HAS_SELECTION) != 0)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_mouse(
    client: *mut thurm_client,
    pane: u64,
    ev: *const thurm_mouse_event,
) {
    let Some(ev) = (unsafe { ev.as_ref() }) else {
        return;
    };
    let kind = match ev.kind {
        0 => MouseKind::Press,
        1 => MouseKind::Release,
        _ => MouseKind::Move,
    };
    let button = match ev.button {
        0 => MouseButton::Left,
        1 => MouseButton::Middle,
        2 => MouseButton::Right,
        3 => MouseButton::Back,
        4 => MouseButton::Forward,
        _ => MouseButton::None,
    };
    let event = MouseEvent {
        kind,
        button,
        col: ev.col,
        row: ev.row,
        right_half: ev.right_half,
        mods: ev.mods,
        clicks: ev.clicks.max(1),
        x: ev.x,
        y: ev.y,
    };
    let Some(c) = (unsafe { client_ref(client) }) else {
        return;
    };
    let Some(local) = c.shared.local_entry(pane) else {
        send_checked(&c.client, Request::Mouse { pane, event });
        return;
    };
    let (should_fire, text, bytes) = {
        let mut guard = local.pane.lock();
        let Some(l) = guard.as_mut() else {
            drop(guard);
            send_checked(&c.client, Request::Mouse { pane, event });
            return;
        };
        if l.term.is_copy_mode() {
            (false, None, Vec::new())
        } else {
            let had = l.term.has_selection();
            let (outcome, bytes) = l.term.mouse(&event);
            let copy = outcome == MouseOutcome::SelectionDone
                && c.shared.engine.lock().cfg.terminal.copy_on_select;
            let cleared = had && !l.term.has_selection();
            let should_fire =
                cleared || (outcome != MouseOutcome::None && outcome != MouseOutcome::Reported);
            local.sync_key_state(&mut l.term);
            (should_fire, copy.then(|| l.term.selection_text()), bytes)
        }
    };
    if should_fire {
        fire_frame(c.on_frame, &c.ctx, pane);
    }
    c.input(pane, bytes);
    // The user's own selection (copy on select): no policy applies.
    if let Some(text) = text.filter(|t| !t.is_empty()) {
        let json =
            serde_json::json!({"ClipboardStore": {"pane": pane, "text": text, "user": true}});
        emit_json(c.on_event, &c.ctx, &json.to_string());
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_wheel(
    client: *mut thurm_client,
    pane: u64,
    lines: i32,
    col: u16,
    row: u16,
    mods: u8,
) {
    if lines == 0 {
        return;
    }
    let Some(c) = (unsafe { client_ref(client) }) else {
        return;
    };
    match c.shared.local_entry(pane) {
        Some(local) => {
            let bytes = {
                let mut guard = local.pane.lock();
                let Some(l) = guard.as_mut() else {
                    drop(guard);
                    send_checked(
                        &c.client,
                        Request::Wheel {
                            pane,
                            lines,
                            col,
                            row,
                            mods,
                        },
                    );
                    return;
                };
                let bytes = if l.term.is_copy_mode() {
                    l.term.scroll(thurm_proto::ScrollCmd::Lines(lines));
                    Vec::new()
                } else {
                    l.term.wheel(lines, col, row, mods)
                };
                local.sync_key_state(&mut l.term);
                bytes
            };
            if bytes.is_empty() {
                // Scrolled the local viewport.
                fire_frame(c.on_frame, &c.ctx, pane);
            }
            c.input(pane, bytes);
        }
        None => {
            send_checked(
                &c.client,
                Request::Wheel {
                    pane,
                    lines,
                    col,
                    row,
                    mods,
                },
            );
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Grid access
// ---------------------------------------------------------------------------------------------

unsafe fn grid_lock_inner(
    client: *mut thurm_client,
    pane: u64,
    last_generation: Option<u64>,
    info: *mut thurm_grid_info,
    cells: *mut *const thurm_cell,
) -> bool {
    let Some(c) = (unsafe { client_ref(client) }) else {
        return false;
    };
    let slot = c.shared.grids.lock().entry(pane).or_default().clone();
    let mut guard = slot.lock_arc();
    enum BlocksSourceState {
        Live {
            term_state: PublishedTermState,
            term_flow_gen: u64,
            captured_blocks: Option<Option<Vec<thurm_term::CommandBlockView>>>,
            captured_flow: Option<Option<Vec<thurm_term::FlowCardView>>>,
        },
        Held,
        Missing,
    }

    let capture_blocks = c.shared.blocks_capture_enabled.load(Ordering::Acquire);
    let prev_captured_key = capture_blocks
        .then(|| {
            c.shared
                .published_blocks
                .lock()
                .contains_key(&pane)
                .then_some(guard.last_captured_blocks_key)
                .flatten()
        })
        .flatten();
    let prev_flow_key = c
        .shared
        .published_flow
        .lock()
        .contains_key(&pane)
        .then_some(guard.last_captured_flow_key)
        .flatten();
    let grid_had_frame = guard.has_frame;

    let (had_snap, blocks_source) = if let Some(local) = c.shared.local_entry(pane) {
        let local_id = local.id;
        let (snap, blocks_source) = {
            let mut guard = local.pane.lock();
            match guard.as_mut() {
                Some(l) => {
                    let snap = l.term.snapshot(pane, &mut l.view);
                    let blocks_source = if snap.is_none() && l.term.in_sync() {
                        BlocksSourceState::Held
                    } else {
                        let term_state = PublishedTermState::capture(local_id, &l.term);
                        let term_flow_gen = l.term.flow_generation();
                        let key = (
                            term_state.local_id,
                            term_state.term_blocks_gen,
                            term_state.display_offset,
                            term_state.alt_screen,
                        );
                        let captured_blocks = if capture_blocks
                            && (snap.is_some() || grid_had_frame)
                            && prev_captured_key != Some(key)
                        {
                            Some(if term_state.alt_screen {
                                None
                            } else {
                                Some(l.term.command_blocks())
                            })
                        } else {
                            None
                        };
                        let flow_key = (
                            term_state.local_id,
                            term_flow_gen,
                            term_state.display_offset,
                            term_state.alt_screen,
                        );
                        let captured_flow = if (snap.is_some() || grid_had_frame)
                            && prev_flow_key != Some(flow_key)
                        {
                            Some(if term_state.alt_screen {
                                None
                            } else {
                                Some(l.term.flow_cards())
                            })
                        } else {
                            None
                        };
                        BlocksSourceState::Live {
                            term_state,
                            term_flow_gen,
                            captured_blocks,
                            captured_flow,
                        }
                    };
                    (snap, blocks_source)
                }
                None => (None, BlocksSourceState::Missing),
            }
        };
        let had_snap = snap.is_some();
        if let Some(snap) = snap {
            let mut images = c.shared.images.lock();
            for img in snap.new_images {
                images.insert(
                    (pane, img.id),
                    Arc::new(ImageSlot {
                        width: img.width,
                        height: img.height,
                        rgba: Arc::clone(&img.rgba),
                        serial: IMAGE_SERIAL.fetch_add(1, Ordering::Relaxed),
                    }),
                );
            }
            drop(images);
            let had_unconsumed = guard.has_frame && guard.last_consumed_gen < guard.info.generation;
            guard.apply(snap.frame);
            guard.apply_scroll_hint(snap.scroll_hint, had_unconsumed);
        }
        (had_snap, blocks_source)
    } else {
        (false, BlocksSourceState::Missing)
    };

    match blocks_source {
        BlocksSourceState::Live {
            term_state,
            term_flow_gen,
            captured_blocks,
            captured_flow,
        } => {
            let PublishedTermState {
                local_id,
                term_blocks_gen,
                display_offset,
                alt_screen,
                ..
            } = term_state;
            let source = (local_id, term_blocks_gen);
            let blocks_changed = match guard.last_blocks_source {
                None => {
                    guard.last_blocks_source = Some(source);
                    if term_blocks_gen > 0 {
                        guard.info.blocks_generation =
                            guard.info.blocks_generation.saturating_add(1);
                        true
                    } else {
                        false
                    }
                }
                Some(prev) if prev != source => {
                    guard.last_blocks_source = Some(source);
                    guard.info.blocks_generation = guard.info.blocks_generation.saturating_add(1);
                    true
                }
                Some(_) => false,
            };
            if blocks_changed && !had_snap && guard.has_frame {
                guard.info.generation = guard.info.generation.saturating_add(1);
            }
            if guard.has_frame {
                let serialized = if capture_blocks {
                    captured_blocks
                        .map(|opt| opt.map(|blocks| PublishedBlocksPayload::from_blocks(&blocks)))
                } else {
                    None
                };
                let serialized_flow: Option<Option<Arc<str>>> = captured_flow.map(|opt| {
                    opt.map(|cards| {
                        let arr: Vec<serde_json::Value> =
                            cards.iter().map(flow_card_view_json).collect();
                        Arc::from(serde_json::Value::Array(arr).to_string())
                    })
                });
                // Coordinate with `locals` so a concurrent eviction (`evict_warm_overflow`,
                // `evict_excess`, `stash_retained`, `thurm_evict_pane`) cannot be overwritten by
                // an in-flight grid lock for the evicted `LocalEntry`.
                let locals = c.shared.locals.lock();
                if locals.get(&pane).is_some_and(|cur| cur.id == local_id) {
                    guard.last_published_term_state = Some(term_state);
                    {
                        // Re-check the flag under `published_blocks` so a concurrent disable
                        // cannot be repopulated by an in-flight grid lock.
                        let mut published = c.shared.published_blocks.lock();
                        if capture_blocks && c.shared.blocks_capture_enabled.load(Ordering::Acquire)
                        {
                            let key = (local_id, term_blocks_gen, display_offset, alt_screen);
                            match serialized {
                                Some(fresh) => {
                                    // If a deferred re-enable skipped this pane while it was busy,
                                    // advance both reader-visible generations on the first valid
                                    // snapshot published after the gap without marking rows dirty.
                                    if !blocks_changed
                                        && grid_had_frame
                                        && !published.contains_key(&pane)
                                    {
                                        guard.info.blocks_generation =
                                            guard.info.blocks_generation.saturating_add(1);
                                        if !had_snap && guard.has_frame {
                                            guard.info.generation =
                                                guard.info.generation.saturating_add(1);
                                        }
                                    }
                                    guard.last_captured_blocks_key = Some(key);
                                    published.insert(
                                        pane,
                                        PublishedBlocksState {
                                            local_id,
                                            term_blocks_gen,
                                            display_offset,
                                            grid_blocks_gen: guard.info.blocks_generation,
                                            alt_screen,
                                            sync_held: false,
                                            payload: fresh,
                                        },
                                    );
                                }
                                None => {
                                    let matching_payload = published
                                        .get(&pane)
                                        .filter(|prev| {
                                            prev.local_id == local_id
                                                && prev.term_blocks_gen == term_blocks_gen
                                                && prev.display_offset == display_offset
                                                && prev.alt_screen == alt_screen
                                                && (prev.alt_screen || prev.payload.is_some())
                                        })
                                        .map(|prev| prev.payload.clone());
                                    if let Some(payload) = matching_payload {
                                        published.insert(
                                            pane,
                                            PublishedBlocksState {
                                                local_id,
                                                term_blocks_gen,
                                                display_offset,
                                                grid_blocks_gen: guard.info.blocks_generation,
                                                alt_screen,
                                                sync_held: false,
                                                payload,
                                            },
                                        );
                                    } else {
                                        // An overlapping toggle cleared the cache between the
                                        // capture-key check and publication. Clear the key and
                                        // leave no placeholder so the next lock captures fresh.
                                        published.remove(&pane);
                                        guard.last_captured_blocks_key = None;
                                    }
                                }
                            }
                        } else {
                            guard.last_captured_blocks_key = None;
                        }
                    }

                    let mut published_flow = c.shared.published_flow.lock();
                    let next_token = || {
                        let t = c.shared.next_flow_token.fetch_add(1, Ordering::Relaxed);
                        if t == 0 {
                            c.shared.next_flow_token.fetch_add(1, Ordering::Relaxed)
                        } else {
                            t
                        }
                    };
                    let prev_matching_flow = published_flow.get(&pane).filter(|prev| {
                        prev.local_id == local_id
                            && prev.term_flow_gen == term_flow_gen
                            && prev.display_offset == display_offset
                            && prev.alt_screen == alt_screen
                    });
                    let (token, flow_json) = match (serialized_flow, prev_matching_flow) {
                        (Some(fresh), Some(prev)) => {
                            guard.last_captured_flow_key =
                                Some((local_id, term_flow_gen, display_offset, alt_screen));
                            (prev.token, fresh)
                        }
                        (Some(fresh), None) => {
                            guard.last_captured_flow_key =
                                Some((local_id, term_flow_gen, display_offset, alt_screen));
                            (next_token(), fresh)
                        }
                        (None, Some(prev)) => (prev.token, prev.json.clone()),
                        (None, None) => (next_token(), None),
                    };
                    published_flow.insert(
                        pane,
                        PublishedFlowState {
                            token,
                            local_id,
                            term_flow_gen,
                            display_offset,
                            alt_screen,
                            json: flow_json,
                        },
                    );
                } else {
                    guard.last_published_term_state = None;
                    guard.last_captured_blocks_key = None;
                    guard.last_captured_flow_key = None;
                }
            } else {
                guard.last_published_term_state = None;
            }
        }
        BlocksSourceState::Missing => {
            guard.last_published_term_state = None;
            guard.last_captured_blocks_key = None;
            guard.last_captured_flow_key = None;
            c.shared.published_blocks.lock().remove(&pane);
            c.shared.published_flow.lock().remove(&pane);
            if guard.last_blocks_source.take().is_some() {
                guard.info.blocks_generation = guard.info.blocks_generation.saturating_add(1);
                if !had_snap && guard.has_frame {
                    guard.info.generation = guard.info.generation.saturating_add(1);
                }
            }
        }
        BlocksSourceState::Held => {
            if capture_blocks
                && let Some(published) = c.shared.published_blocks.lock().get_mut(&pane)
            {
                published.sync_held = true;
            }
        }
    }
    if !guard.has_frame {
        return false;
    }
    let mut out_info = guard.info;
    if let Some(last_gen) = last_generation {
        if last_gen == 0 {
            // A first-time reader has never drawn this grid, even if an incremental update's
            // dirty bits are still unconsumed from another reader.
            out_info.dirty_rows = u64::MAX;
            out_info.shift = 0;
        } else if out_info.generation != last_gen {
            // Preserve zero dirty_rows on a consecutive metadata/cursor-only update when no other
            // reader has already consumed that generation; force a full repaint only if the
            // reader skipped/rewound generations or another reader already consumed the mask.
            let jumped = out_info.generation != last_gen.saturating_add(1);
            let consumed_by_other = last_gen < guard.last_consumed_gen;
            if jumped || consumed_by_other {
                out_info.dirty_rows = u64::MAX;
                out_info.shift = 0;
            }
        }
    }
    if !info.is_null() {
        unsafe { *info = out_info };
    }
    if !cells.is_null() {
        unsafe { *cells = guard.cells.as_ptr() };
    }
    // The caller now has a consistent view; the next lock reports rows changed after this.
    guard.last_consumed_gen = guard.info.generation;
    guard.info.dirty_rows = 0;
    guard.info.shift = 0;
    // Keep all overlapping locked guards alive until every reader unlocks; if `PaneClosed`
    // replaced the grid slot while an earlier reader still holds pointers into the old grid,
    // retain the prior guard in `retired` instead of dropping it prematurely.
    let mut locked = c.shared.locked.lock();
    let entry = locked.entry(pane).or_default();
    if let Some(prev) = entry.current.replace(guard) {
        entry.retired.push(prev);
    }
    entry.active_locks += 1;
    true
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_grid_lock(
    client: *mut thurm_client,
    pane: u64,
    info: *mut thurm_grid_info,
    cells: *mut *const thurm_cell,
) -> bool {
    unsafe { grid_lock_inner(client, pane, None, info, cells) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_grid_lock_for(
    client: *mut thurm_client,
    pane: u64,
    last_generation: u64,
    info: *mut thurm_grid_info,
    cells: *mut *const thurm_cell,
) -> bool {
    unsafe { grid_lock_inner(client, pane, Some(last_generation), info, cells) }
}

/// Runs `f` against `pane`'s current (most recently locked) grid.
///
/// Under the backwards-compatible `(client, pane)` accessor signature, `thurm_grid_cluster`,
/// `thurm_grid_clusters`, `thurm_grid_peek`, `thurm_grid_peek_cluster`, `thurm_grid_link`, and
/// `thurm_grid_images` read from `current`, while any previously locked retired grids (e.g.,
/// displaced across `PaneClosed` + pane-ID reuse) remain pinned in `LockedGrid::retired` and
/// memory-safe until all overlapping readers call `thurm_grid_unlock()`.
fn with_locked_grid<R>(
    client: *mut thurm_client,
    pane: u64,
    f: impl FnOnce(&Grid) -> R,
) -> Option<R> {
    let c = unsafe { client_ref(client) }?;
    let locked = c.shared.locked.lock();
    let guard = locked.get(&pane)?.current.as_deref()?;
    Some(f(guard))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_grid_cluster(
    client: *mut thurm_client,
    pane: u64,
    row: u16,
    col: u16,
) -> *const c_char {
    with_locked_grid(client, pane, |g| {
        g.clusters
            .get(&(row, col))
            .map_or(std::ptr::null(), |s| s.as_ptr())
    })
    .unwrap_or(std::ptr::null())
}

#[repr(C)]
pub struct thurm_cluster {
    pub row: u16,
    pub col: u16,
    pub text: *const c_char,
}

/// While locked: every grapheme cluster of the grid (one call instead of one per cell).
/// Copies up to `max` into `out` and returns the total count.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_grid_clusters(
    client: *mut thurm_client,
    pane: u64,
    out: *mut thurm_cluster,
    max: usize,
) -> usize {
    with_locked_grid(client, pane, |g| {
        if !out.is_null() {
            for (i, ((row, col), text)) in g.clusters.iter().take(max).enumerate() {
                unsafe {
                    *out.add(i) = thurm_cluster {
                        row: *row,
                        col: *col,
                        text: text.as_ptr(),
                    }
                };
            }
        }
        g.clusters.len()
    })
    .unwrap_or(0)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_grid_peek(
    client: *mut thurm_client,
    pane: u64,
    cells: *mut *const thurm_cell,
) -> usize {
    with_locked_grid(client, pane, |g| {
        if !cells.is_null() {
            unsafe { *cells = g.peek.as_ptr() };
        }
        g.peek.len()
    })
    .unwrap_or(0)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_grid_peek_cluster(
    client: *mut thurm_client,
    pane: u64,
    col: u16,
) -> *const c_char {
    with_locked_grid(client, pane, |g| {
        g.peek_clusters
            .get(&col)
            .map_or(std::ptr::null(), |s| s.as_ptr())
    })
    .unwrap_or(std::ptr::null())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_grid_link(
    client: *mut thurm_client,
    pane: u64,
    index: u16,
) -> *const c_char {
    with_locked_grid(client, pane, |g| {
        g.links
            .get(index as usize)
            .map_or(std::ptr::null(), |s| s.as_ptr())
    })
    .unwrap_or(std::ptr::null())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_grid_images(
    client: *mut thurm_client,
    pane: u64,
    out: *mut thurm_image_placement,
    max: usize,
) -> usize {
    with_locked_grid(client, pane, |g| {
        if out.is_null() {
            return 0;
        }
        let n = g.images.len().min(max);
        unsafe { std::ptr::copy_nonoverlapping(g.images.as_ptr(), out, n) };
        n
    })
    .unwrap_or(0)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_grid_unlock(client: *mut thurm_client, pane: u64) {
    let Some(c) = (unsafe { client_ref(client) }) else {
        return;
    };
    let mut locked = c.shared.locked.lock();
    if let Some(entry) = locked.get_mut(&pane) {
        entry.active_locks = entry.active_locks.saturating_sub(1);
        if entry.active_locks == 0 {
            locked.remove(&pane);
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_grid_set_smooth_scroll(
    client: *mut thurm_client,
    pane: u64,
    active: bool,
) {
    let Some(c) = (unsafe { client_ref(client) }) else {
        return;
    };
    let Some(entry) = c.shared.local_entry(pane) else {
        return;
    };
    let flipped_on = {
        let mut guard = entry.pane.lock();
        let Some(l) = guard.as_mut() else {
            return;
        };
        let was = l.view.smooth_scrolling;
        l.view.smooth_scrolling = active;
        !was && active
    };
    if flipped_on {
        fire_frame(c.on_frame, &c.ctx, pane);
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_image_serial(
    client: *mut thurm_client,
    pane: u64,
    image: u32,
) -> u64 {
    let Some(c) = (unsafe { client_ref(client) }) else {
        return 0;
    };
    c.shared
        .images
        .lock()
        .get(&(pane, image))
        .map_or(0, |slot| slot.serial)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_image_lock(
    client: *mut thurm_client,
    pane: u64,
    image: u32,
    width: *mut u32,
    height: *mut u32,
    rgba: *mut *const u8,
) -> bool {
    let Some(c) = (unsafe { client_ref(client) }) else {
        return false;
    };
    let Some(slot) = c.shared.images.lock().get(&(pane, image)).cloned() else {
        return false;
    };
    // Clients borrow width * height tightly packed RGBA pixels.
    let bytes = (slot.width as usize)
        .checked_mul(slot.height as usize)
        .and_then(|pixels| pixels.checked_mul(4));
    if !bytes.is_some_and(|len| len > 0 && len <= slot.rgba.len()) {
        return false;
    }
    unsafe {
        if !width.is_null() {
            *width = slot.width;
        }
        if !height.is_null() {
            *height = slot.height;
        }
        if !rgba.is_null() {
            *rgba = slot.rgba.as_ptr();
        }
    }
    let mut locked = c.shared.locked_images.lock();
    let entry = locked.entry((pane, image)).or_default();
    entry.active_locks += 1;
    if !entry
        .retained
        .iter()
        .any(|existing| Arc::ptr_eq(existing, &slot))
    {
        entry.retained.push(slot);
    }
    true
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_image_unlock(client: *mut thurm_client, pane: u64, image: u32) {
    let Some(c) = (unsafe { client_ref(client) }) else {
        return;
    };
    let mut locked = c.shared.locked_images.lock();
    if let Some(entry) = locked.get_mut(&(pane, image)) {
        entry.active_locks = entry.active_locks.saturating_sub(1);
        if entry.active_locks == 0 {
            locked.remove(&(pane, image));
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Keyboard Copy Mode
// ---------------------------------------------------------------------------------------------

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
    serde_json::json!({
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

#[derive(serde::Deserialize)]
struct CopyModeKeyInput {
    key: Key,
    #[serde(default)]
    mods: u8,
    #[serde(default)]
    action: KeyAction,
    #[serde(default)]
    text: String,
    #[serde(default)]
    shifted: Option<char>,
    #[serde(default)]
    base_layout: Option<char>,
}

impl CopyModeKeyInput {
    fn into_key_event(self) -> KeyEvent {
        KeyEvent {
            key: self.key,
            mods: self.mods,
            action: self.action,
            text: self.text,
            shifted: self.shifted,
            base_layout: self.base_layout,
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_pane_copy_mode_enter(
    client: *mut thurm_client,
    pane: u64,
) -> *mut c_char {
    let Some(c) = (unsafe { client_ref(client) }) else {
        return std::ptr::null_mut();
    };
    let Some(local) = c.shared.local_entry(pane) else {
        return std::ptr::null_mut();
    };
    let snap = {
        let mut guard = local.pane.lock();
        let Some(l) = guard.as_mut() else {
            return std::ptr::null_mut();
        };
        let snap = l.term.enter_copy_mode();
        local.sync_key_state(&mut l.term);
        snap
    };
    fire_frame(c.on_frame, &c.ctx, pane);
    into_c(copy_mode_snapshot_json(&snap).to_string())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_pane_copy_mode_exit(client: *mut thurm_client, pane: u64) -> bool {
    let Some(c) = (unsafe { client_ref(client) }) else {
        return false;
    };
    let Some(local) = c.shared.local_entry(pane) else {
        return false;
    };
    let exited = {
        let mut guard = local.pane.lock();
        let Some(l) = guard.as_mut() else {
            return false;
        };
        let exited = l.term.exit_copy_mode();
        if exited {
            local.sync_key_state(&mut l.term);
        }
        exited
    };
    if exited {
        fire_frame(c.on_frame, &c.ctx, pane);
    }
    exited
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_pane_copy_mode_state(
    client: *mut thurm_client,
    pane: u64,
) -> *mut c_char {
    let Some(c) = (unsafe { client_ref(client) }) else {
        return std::ptr::null_mut();
    };
    let Some(local) = c.shared.local_entry(pane) else {
        return std::ptr::null_mut();
    };
    let snap = {
        let guard = local.pane.lock();
        let Some(l) = guard.as_ref() else {
            return std::ptr::null_mut();
        };
        l.term.copy_mode_snapshot()
    };
    match snap {
        Some(s) => into_c(copy_mode_snapshot_json(&s).to_string()),
        None => std::ptr::null_mut(),
    }
}

const MAX_COPY_MODE_KEY_JSON_BYTES: usize = 4096;

#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_pane_copy_mode_key(
    client: *mut thurm_client,
    pane: u64,
    key_json: *const c_char,
) -> *mut c_char {
    let Some(c) = (unsafe { client_ref(client) }) else {
        return std::ptr::null_mut();
    };
    if key_json.is_null() {
        return std::ptr::null_mut();
    }
    let raw_bytes = unsafe { CStr::from_ptr(key_json) }.to_bytes();
    if raw_bytes.len() > MAX_COPY_MODE_KEY_JSON_BYTES {
        return std::ptr::null_mut();
    }
    let Ok(raw) = std::str::from_utf8(raw_bytes) else {
        return std::ptr::null_mut();
    };
    let Ok(input) = serde_json::from_str::<CopyModeKeyInput>(raw) else {
        return std::ptr::null_mut();
    };
    let ev = input.into_key_event();
    let Some(local) = c.shared.local_entry(pane) else {
        return std::ptr::null_mut();
    };
    let (outcome, snap) = {
        let mut guard = local.pane.lock();
        let Some(l) = guard.as_mut() else {
            return std::ptr::null_mut();
        };
        let outcome = l.term.copy_mode_key_event(&ev);
        let snap = match &outcome {
            CopyOutcome::Handled | CopyOutcome::Ignored => l.term.copy_mode_snapshot(),
            CopyOutcome::Exit | CopyOutcome::Yank(_) => None,
        };
        if !matches!(outcome, CopyOutcome::Ignored) {
            local.sync_key_state(&mut l.term);
        }
        (outcome, snap)
    };
    if !matches!(outcome, CopyOutcome::Ignored) {
        schedule_idle_compress(&c.shared, pane, &local);
        fire_frame(c.on_frame, &c.ctx, pane);
    }
    let json = match outcome {
        CopyOutcome::Ignored => {
            let mut obj = serde_json::json!({ "outcome": "ignored" });
            if let Some(s) = &snap {
                obj["snapshot"] = copy_mode_snapshot_json(s);
            }
            obj
        }
        CopyOutcome::Handled => {
            let mut obj = serde_json::json!({ "outcome": "handled" });
            if let Some(s) = &snap {
                obj["snapshot"] = copy_mode_snapshot_json(s);
            }
            obj
        }
        CopyOutcome::Exit => serde_json::json!({ "outcome": "exit" }),
        CopyOutcome::Yank(text) => serde_json::json!({
            "outcome": "yank",
            "yanked": text,
        }),
    };
    into_c(json.to_string())
}

// ---------------------------------------------------------------------------------------------
// Semantic Command Blocks
// ---------------------------------------------------------------------------------------------

fn command_block_view_json(b: &CommandBlockView) -> serde_json::Value {
    let phase = match b.phase {
        BlockPhase::Prompt => "prompt",
        BlockPhase::Running => "running",
        BlockPhase::Finished => "finished",
    };
    serde_json::json!({
        "id": b.id,
        "daemon_id": b.daemon_id,
        "phase": phase,
        "command": b.command,
        "exit_code": b.exit_code,
        "duration_ms": b.duration_ms,
        "folded": b.folded,
        "total_output_lines": b.total_output_lines,
        "hidden_output_lines": b.hidden_output_lines,
        "prompt_abs_row": b.prompt_abs_row,
        "command_abs_row": b.command_abs_row,
        "output_abs_row": b.output_abs_row,
        "end_abs_row": b.end_abs_row,
        "viewport_prompt_row": b.viewport_prompt_row,
        "viewport_end_row": b.viewport_end_row,
    })
}

fn block_failure_context_json(ctx: &BlockFailureContext) -> serde_json::Value {
    serde_json::json!({
        "id": ctx.id,
        "command": ctx.command,
        "exit_code": ctx.exit_code,
        "duration_ms": ctx.duration_ms,
        "cwd": ctx.cwd,
        "output_tail": ctx.output_tail,
        "truncated": ctx.truncated,
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_pane_blocks_json(
    client: *mut thurm_client,
    pane: u64,
) -> *mut c_char {
    let Some(c) = (unsafe { client_ref(client) }) else {
        return std::ptr::null_mut();
    };
    let Some(local) = c.shared.local_entry(pane) else {
        return std::ptr::null_mut();
    };
    let blocks = {
        let guard = local.pane.lock();
        let Some(l) = guard.as_ref() else {
            return std::ptr::null_mut();
        };
        if l.term.is_alt_screen() {
            return std::ptr::null_mut();
        }
        l.term.command_blocks()
    };
    let arr: Vec<serde_json::Value> = blocks.iter().map(command_block_view_json).collect();
    into_c(serde_json::Value::Array(arr).to_string())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_set_blocks_capture_enabled(
    client: *mut thurm_client,
    enabled: bool,
) {
    let Some(c) = (unsafe { client_ref(client) }) else {
        return;
    };
    let _toggle_guard = c.shared.blocks_capture_toggle_mu.lock();

    if !enabled {
        // Flip the flag and clear cached payloads under `published_blocks` so concurrent
        // `grid_lock_inner` / `thurm_pane_blocks_json_sync` calls linearize cleanly without
        // acquiring any grid locks (callers may already hold `thurm_grid_lock`).
        let mut published = c.shared.published_blocks.lock();
        c.shared
            .blocks_capture_enabled
            .store(false, Ordering::Release);
        published.clear();
        return;
    }

    if c.shared.blocks_capture_enabled.load(Ordering::Acquire) {
        return;
    }

    {
        let _published = c.shared.published_blocks.lock();
        c.shared
            .blocks_capture_enabled
            .store(true, Ordering::Release);
    }

    // Transitioned false -> true: backfill idle framed panes whose live terminal state still
    // matches the published grid. Use `try_lock_arc` so callers holding `thurm_grid_lock` never
    // self-deadlock; busy or advanced panes are captured on the next grid publication.
    let slots: Vec<(PaneId, Arc<Mutex<Grid>>)> = c
        .shared
        .grids
        .lock()
        .iter()
        .map(|(&pane, slot)| (pane, Arc::clone(slot)))
        .collect();
    for (pane, slot) in slots {
        let Some(mut guard) = slot.try_lock_arc() else {
            continue;
        };
        guard.last_captured_blocks_key = None;
        if !guard.has_frame {
            continue;
        }
        let Some(expected_state) = guard.last_published_term_state else {
            continue;
        };
        let Some(local) = c.shared.local_entry(pane) else {
            continue;
        };
        if local.id != expected_state.local_id {
            continue;
        }
        let local_id = local.id;
        let captured = {
            let pane_guard = local.pane.lock();
            match pane_guard.as_ref() {
                Some(l) if !l.term.in_sync() => {
                    let cur_state = PublishedTermState::capture(local_id, &l.term);
                    if cur_state != expected_state {
                        None
                    } else {
                        let blocks = if cur_state.alt_screen {
                            None
                        } else {
                            Some(l.term.command_blocks())
                        };
                        Some((cur_state, blocks))
                    }
                }
                _ => None,
            }
        };
        let Some((cur_state, blocks)) = captured else {
            continue;
        };
        let payload = blocks.map(|b| PublishedBlocksPayload::from_blocks(&b));
        let locals = c.shared.locals.lock();
        if locals.get(&pane).is_some_and(|cur| cur.id == local_id) {
            let mut published = c.shared.published_blocks.lock();
            if !c.shared.blocks_capture_enabled.load(Ordering::Acquire) {
                continue;
            }
            guard.last_blocks_source = Some((local_id, cur_state.term_blocks_gen));
            guard.info.blocks_generation = guard.info.blocks_generation.saturating_add(1);
            // Bump `generation` without marking `dirty_rows` so generation-based readers observe
            // the newly available blocks metadata on an otherwise unchanged frame.
            guard.info.generation = guard.info.generation.saturating_add(1);
            guard.last_captured_blocks_key = Some((
                local_id,
                cur_state.term_blocks_gen,
                cur_state.display_offset,
                cur_state.alt_screen,
            ));
            published.insert(
                pane,
                PublishedBlocksState {
                    local_id,
                    term_blocks_gen: cur_state.term_blocks_gen,
                    display_offset: cur_state.display_offset,
                    grid_blocks_gen: guard.info.blocks_generation,
                    alt_screen: cur_state.alt_screen,
                    sync_held: false,
                    payload,
                },
            );
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_pane_blocks_json_sync(
    client: *mut thurm_client,
    pane: u64,
    expected_blocks_generation: u64,
    allow_cached_snapshot: bool,
    out_json: *mut *mut c_char,
) -> i32 {
    if out_json.is_null() {
        return 0;
    }
    unsafe { *out_json = std::ptr::null_mut() };
    let Some(c) = (unsafe { client_ref(client) }) else {
        return 0;
    };
    if !c.shared.blocks_capture_enabled.load(Ordering::Acquire) {
        return 0;
    }
    let Some(local) = c.shared.local_entry(pane) else {
        return 0;
    };
    let Some(published) = ({
        let published_map = c.shared.published_blocks.lock();
        if !c.shared.blocks_capture_enabled.load(Ordering::Acquire) {
            return 0;
        }
        published_map.get(&pane).cloned()
    }) else {
        return -1;
    };
    if published.grid_blocks_gen != expected_blocks_generation {
        return -1;
    }
    if allow_cached_snapshot {
        if published.alt_screen {
            return 0;
        }
        let Some(payload) = published.payload else {
            return -1;
        };
        let live_running = match &payload {
            PublishedBlocksPayload::Static(_) => None,
            PublishedBlocksPayload::WithRunning { .. } => {
                let guard = local.pane.lock();
                let Some(l) = guard.as_ref() else {
                    return 0;
                };
                let live_matches = !published.sync_held
                    && !l.term.in_sync()
                    && published.local_id == local.id
                    && published.term_blocks_gen == l.term.blocks_generation()
                    && published.display_offset == l.term.display_offset()
                    && published.alt_screen == l.term.is_alt_screen();
                if live_matches {
                    l.term.running_block_duration_ms()
                } else {
                    None
                }
            }
        };
        let ptr = into_c(payload.render(live_running));
        if ptr.is_null() {
            return 0;
        }
        unsafe { *out_json = ptr };
        return 1;
    }

    let live_running = {
        let guard = local.pane.lock();
        let Some(l) = guard.as_ref() else {
            return 0;
        };
        let live_matches = !published.sync_held
            && !l.term.in_sync()
            && published.local_id == local.id
            && published.term_blocks_gen == l.term.blocks_generation()
            && published.display_offset == l.term.display_offset()
            && published.alt_screen == l.term.is_alt_screen();
        if !live_matches {
            return -1;
        }
        if l.term.is_alt_screen() {
            return 0;
        }
        l.term.running_block_duration_ms()
    };
    let Some(payload) = published.payload else {
        return -1;
    };
    let ptr = into_c(payload.render(live_running));
    if ptr.is_null() {
        return 0;
    }
    unsafe { *out_json = ptr };
    1
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_pane_block_toggle_fold(
    client: *mut thurm_client,
    pane: u64,
    block_id: u64,
) -> i32 {
    let Some(c) = (unsafe { client_ref(client) }) else {
        return -1;
    };
    let Some(local) = c.shared.local_entry(pane) else {
        return -1;
    };
    let result = {
        let mut guard = local.pane.lock();
        let Some(l) = guard.as_mut() else {
            return -1;
        };
        l.term.toggle_block_fold(block_id)
    };
    let Some(folded) = result else {
        return -1;
    };
    fire_frame(c.on_frame, &c.ctx, pane);
    if folded { 1 } else { 0 }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_pane_block_set_folded(
    client: *mut thurm_client,
    pane: u64,
    block_id: u64,
    folded: bool,
) -> bool {
    let Some(c) = (unsafe { client_ref(client) }) else {
        return false;
    };
    let Some(local) = c.shared.local_entry(pane) else {
        return false;
    };
    let changed = {
        let mut guard = local.pane.lock();
        let Some(l) = guard.as_mut() else {
            return false;
        };
        l.term.set_block_folded(block_id, folded)
    };
    if changed {
        fire_frame(c.on_frame, &c.ctx, pane);
    }
    changed
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_pane_block_output_text(
    client: *mut thurm_client,
    pane: u64,
    block_id: u64,
    max_bytes: usize,
) -> *mut c_char {
    let Some(c) = (unsafe { client_ref(client) }) else {
        return std::ptr::null_mut();
    };
    let Some(local) = c.shared.local_entry(pane) else {
        return std::ptr::null_mut();
    };
    let capped_max = if max_bytes == 0 {
        MAX_BLOCK_EXTRACT_BYTES
    } else {
        max_bytes.min(MAX_BLOCK_EXTRACT_BYTES)
    };
    let text = {
        let guard = local.pane.lock();
        let Some(l) = guard.as_ref() else {
            return std::ptr::null_mut();
        };
        l.term.block_output_text(block_id, capped_max)
    };
    match text {
        Some(t) => into_c(t),
        None => std::ptr::null_mut(),
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_pane_block_failure_context_json(
    client: *mut thurm_client,
    pane: u64,
    block_id: u64,
) -> *mut c_char {
    let Some(c) = (unsafe { client_ref(client) }) else {
        return std::ptr::null_mut();
    };
    let Some(local) = c.shared.local_entry(pane) else {
        return std::ptr::null_mut();
    };
    let ctx = {
        let guard = local.pane.lock();
        let Some(l) = guard.as_ref() else {
            return std::ptr::null_mut();
        };
        l.term.block_failure_context(block_id)
    };
    match ctx {
        Some(ctx) => into_c(block_failure_context_json(&ctx).to_string()),
        None => std::ptr::null_mut(),
    }
}

// ---------------------------------------------------------------------------------------------
// In-Band Rich Flow Output Cards
// ---------------------------------------------------------------------------------------------

fn flow_card_view_json(card: &thurm_term::FlowCardView) -> serde_json::Value {
    let nodes: serde_json::Value =
        serde_json::from_str(&card.nodes_json).unwrap_or_else(|_| serde_json::json!([]));
    serde_json::json!({
        "id": card.id,
        "seq": card.seq,
        "title": card.title,
        "icon": card.icon,
        "nodes": nodes,
        "abs_row": card.abs_row,
        "viewport_row": card.viewport_row,
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_pane_flow_generation(
    client: *mut thurm_client,
    pane: u64,
) -> u64 {
    let Some(c) = (unsafe { client_ref(client) }) else {
        return 0;
    };
    let Some(local) = c.shared.local_entry(pane) else {
        return 0;
    };
    let published = c.shared.published_flow.lock();
    let Some(state) = published.get(&pane) else {
        return 0;
    };
    if state.local_id != local.id || state.alt_screen {
        return 0;
    }
    state.token
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_pane_flow_cards_json(
    client: *mut thurm_client,
    pane: u64,
) -> *mut c_char {
    let Some(c) = (unsafe { client_ref(client) }) else {
        return std::ptr::null_mut();
    };
    let Some(local) = c.shared.local_entry(pane) else {
        return std::ptr::null_mut();
    };
    let json = {
        let published = c.shared.published_flow.lock();
        let Some(state) = published.get(&pane) else {
            return std::ptr::null_mut();
        };
        if state.local_id != local.id || state.alt_screen {
            return std::ptr::null_mut();
        }
        state.json.clone()
    };
    let Some(json) = json else {
        return std::ptr::null_mut();
    };
    into_c(json.to_string())
}

// ---------------------------------------------------------------------------------------------
// Config
// ---------------------------------------------------------------------------------------------

/// Show every pane in theme `name` (a theme name or file) without saving it; `NULL` goes back
/// to the configured theme. Returns the theme as JSON (like `theme` in `thurm_config_json`),
/// or `NULL` for an unknown theme (nothing changes then). Free the result.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_preview_theme(
    client: *mut thurm_client,
    name: *const c_char,
) -> *mut c_char {
    let Some(c) = (unsafe { client_ref(client) }) else {
        return std::ptr::null_mut();
    };
    let theme = match unsafe { opt_str(name) } {
        Some(n) => match thurm_config::load_theme(n) {
            Ok(t) => Some(t),
            Err(_) => return std::ptr::null_mut(),
        },
        None => None,
    };
    let shown = {
        let mut e = c.shared.engine.lock();
        e.preview = theme;
        e.engine_config().theme
    };
    for pane in c.shared.reload_engine(false) {
        fire_frame(c.on_frame, &c.ctx, pane);
    }
    into_c(serde_json::to_string(&shown).unwrap_or_default())
}

/// Show every pane in the in-memory `Theme` serialized as JSON without saving to disk;
/// `NULL` clears the preview back to the configured theme. Returns the active theme JSON, or
/// `NULL` if `theme_json` is invalid. Free the result.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_preview_theme_json(
    client: *mut thurm_client,
    theme_json: *const c_char,
) -> *mut c_char {
    let Some(c) = (unsafe { client_ref(client) }) else {
        return std::ptr::null_mut();
    };
    let theme = match unsafe { opt_str(theme_json) } {
        Some(raw) => match serde_json::from_str::<thurm_config::Theme>(raw) {
            Ok(t) => Some(t),
            Err(_) => return std::ptr::null_mut(),
        },
        None => None,
    };
    let shown = {
        let mut e = c.shared.engine.lock();
        e.preview = theme;
        e.engine_config().theme
    };
    for pane in c.shared.reload_engine(false) {
        fire_frame(c.on_frame, &c.ctx, pane);
    }
    into_c(serde_json::to_string(&shown).unwrap_or_default())
}

/// Atomically save a custom `Theme` (JSON) into `<config_dir>/themes/<name>.toml` with strict
/// name validation and symlink-safe atomic writes. Returns `NULL` on success, or an error string
/// (free with `thurm_string_free()`).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_save_custom_theme(theme_json: *const c_char) -> *mut c_char {
    let Some(raw) = (unsafe { opt_str(theme_json) }) else {
        return into_c("no theme JSON given".into());
    };
    let theme: thurm_config::Theme = match serde_json::from_str(raw) {
        Ok(t) => t,
        Err(e) => return into_c(e.to_string()),
    };
    match thurm_config::save_custom_theme(&theme) {
        Ok(_) => std::ptr::null_mut(),
        Err(e) => into_c(e),
    }
}

/// Use theme `spec` (as `colors.theme`) in place of the config file's for the rest of this
/// process, when the file cannot record it; `NULL` goes back to the file's. Reload the config
/// and the engines afterwards. Returns `NULL`, or why `spec` is not a theme. Free the result.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_set_session_theme(spec: *const c_char) -> *mut c_char {
    let Some(spec) = (unsafe { opt_str(spec) }) else {
        thurm_config::set_session_theme(None);
        return std::ptr::null_mut();
    };
    let spec = thurm_config::ThemeSpec::parse(spec);
    match spec.validate() {
        Ok(()) => {
            thurm_config::set_session_theme(Some(&spec));
            std::ptr::null_mut()
        }
        Err(e) => into_c(e),
    }
}

/// Theme `name` (a theme name or file) as JSON, like `theme` in `thurm_config_json`, or null
/// when there is no such theme: the theme picker draws its previews with it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_theme_json(name: *const c_char) -> *mut c_char {
    let Some(name) = (unsafe { opt_str(name) }) else {
        return std::ptr::null_mut();
    };
    match thurm_config::load_theme(name).map(|t| serde_json::to_string(&t)) {
        Ok(Ok(json)) => into_c(json),
        _ => std::ptr::null_mut(),
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn thurm_config_json(dark: bool) -> *mut c_char {
    let _ = thurm_config::ensure_default_config();
    let json = match thurm_config::Config::load_with_warnings() {
        Ok((cfg, warnings)) if warnings.is_empty() => cfg.ui_json(dark),
        Ok((cfg, warnings)) => {
            let mut v: serde_json::Value =
                serde_json::from_str(&cfg.ui_json(dark)).unwrap_or_default();
            if let Some(obj) = v.as_object_mut() {
                obj.insert("warnings".into(), serde_json::json!(warnings));
            }
            v.to_string()
        }
        Err(e) => {
            let mut v: serde_json::Value =
                serde_json::from_str(&thurm_config::Config::default().ui_json(dark))
                    .unwrap_or_default();
            if let Some(obj) = v.as_object_mut() {
                obj.insert("error".into(), serde_json::Value::String(e.to_string()));
            }
            v.to_string()
        }
    };
    into_c(json)
}

/// Stop the daemon on the default socket whatever version it is (SIGTERM; it saves the
/// session). Blocks until it has exited (at most ~10 s). Returns false if none was running or
/// it did not stop.
#[unsafe(no_mangle)]
pub extern "C" fn thurm_terminate_daemon() -> bool {
    ::thurm_client::terminate_daemon(&thurm_config::socket_path()).is_ok()
}

/// Replace the running daemon with `daemon_path` in place (its panes keep running).
/// Returns 0 when the daemon now runs this library's build, 1 when it is too old for in-place
/// upgrades (only `thurm_terminate_daemon` replaces it), 2 on failure. Blocks up to ~15 s.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_upgrade_daemon(daemon_path: *const c_char) -> i32 {
    let Some(daemon) = (unsafe { opt_str(daemon_path) }) else {
        return 2;
    };
    match ::thurm_client::upgrade_daemon(&thurm_config::socket_path(), Path::new(daemon)) {
        Ok(_) => 0,
        Err(::thurm_client::UpgradeError::TooOld(_)) => 1,
        Err(e) => {
            log::warn!("daemon upgrade: {e}");
            2
        }
    }
}

/// This build's identifier (the daemon reports its own in the Hello response). Static; do not
/// free.
#[unsafe(no_mangle)]
pub extern "C" fn thurm_build_id() -> *const c_char {
    static BUILD: std::sync::OnceLock<std::ffi::CString> = std::sync::OnceLock::new();
    BUILD
        .get_or_init(|| std::ffi::CString::new(thurm_proto::BUILD).unwrap_or_default())
        .as_ptr()
}

/// The wire protocol version this library speaks (the app sends it in `Hello`).
#[unsafe(no_mangle)]
pub extern "C" fn thurm_protocol_version() -> u32 {
    thurm_proto::PROTOCOL_VERSION
}

/// The cached `Response::Hello` JSON from the initial handshake (NULL if not connected or
/// unavailable). Free the result with `thurm_string_free()`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_hello_json(client: *mut thurm_client) -> *mut c_char {
    let Some(c) = (unsafe { client_ref(client) }) else {
        return std::ptr::null_mut();
    };
    let guard = c.client.hello.lock();
    let Some(hello) = guard.as_ref() else {
        return std::ptr::null_mut();
    };
    match serde_json::to_string(hello) {
        Ok(s) => into_c(s),
        Err(_) => std::ptr::null_mut(),
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn thurm_config_path() -> *mut c_char {
    into_c(thurm_config::config_path().display().to_string())
}

#[unsafe(no_mangle)]
pub extern "C" fn thurm_settings_json() -> *mut c_char {
    into_c(thurm_config::settings::view().to_string())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_settings_set(
    key: *const c_char,
    json: *const c_char,
) -> *mut c_char {
    let (Some(key), Some(json)) = (unsafe { opt_str(key) }, unsafe { opt_str(json) }) else {
        return into_c("no setting or value given".into());
    };
    let value: serde_json::Value = match serde_json::from_str(json) {
        Ok(value) => value,
        Err(e) => return into_c(e.to_string()),
    };
    match thurm_config::settings::set(key, &value) {
        Ok(()) => std::ptr::null_mut(),
        Err(e) => into_c(e),
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_settings_set_keybinding(
    chord: *const c_char,
    action: *const c_char,
) -> *mut c_char {
    if chord.is_null() {
        return into_c("no key chord given".into());
    }
    let Ok(chord) = (unsafe { std::ffi::CStr::from_ptr(chord) }).to_str() else {
        return into_c("invalid UTF-8 in key chord".into());
    };
    let action = if action.is_null() {
        None
    } else {
        match unsafe { std::ffi::CStr::from_ptr(action) }.to_str() {
            Ok(s) => Some(s),
            Err(_) => return into_c("invalid UTF-8 in keybinding action".into()),
        }
    };
    match thurm_config::settings::set_keybinding(chord, action) {
        Ok(()) => std::ptr::null_mut(),
        Err(e) => into_c(e),
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn thurm_settings_overlay_path() -> *mut c_char {
    into_c(
        thurm_config::settings::open_overlay()
            .map(|path| path.display().to_string())
            .unwrap_or_default(),
    )
}

fn agent_policy_json_for(config_path: &Path) -> String {
    let view = thurm_config::settings::view_at(config_path);
    let base_policy = thurm_config::Config::load_from(config_path)
        .map(|c| c.agents.policy)
        .unwrap_or_default();
    let locked_default =
        (base_policy.default > thurm_config::PolicyDefault::Ask).then_some(base_policy.default);
    let file_deny_rules: Vec<thurm_config::AgentPolicyRule> = base_policy
        .rules
        .iter()
        .filter(|r| r.action == thurm_config::PolicyAction::Deny)
        .cloned()
        .collect();

    let mut policy_default = thurm_config::PolicyDefault::Ask;
    let mut audit_enabled = true;
    let mut audit_max_entries = thurm_config::DEFAULT_POLICY_AUDIT_ENTRIES;
    let mut effective_rules: Vec<thurm_config::AgentPolicyRule> = Vec::new();
    let mut any_overlay = false;
    let mut any_file = false;

    if let Some(items) = view.get("settings").and_then(|v| v.as_array()) {
        for item in items {
            let Some(key) = item.get("key").and_then(|v| v.as_str()) else {
                continue;
            };
            if !key.starts_with("agents.policy.") {
                continue;
            }
            match item.get("source").and_then(|v| v.as_str()) {
                Some("overlay") => any_overlay = true,
                Some("file") => any_file = true,
                _ => {}
            }
            let Some(val) = item.get("value") else {
                continue;
            };
            match key {
                "agents.policy.default" => {
                    if let Ok(d) = serde_json::from_value(val.clone()) {
                        policy_default = d;
                    }
                }
                "agents.policy.audit_enabled" => {
                    if let Some(b) = val.as_bool() {
                        audit_enabled = b;
                    }
                }
                "agents.policy.audit_max_entries" => {
                    if let Some(n) = val.as_u64() {
                        audit_max_entries = n as usize;
                    }
                }
                "agents.policy.rules" => {
                    if let Ok(r) = serde_json::from_value(val.clone()) {
                        effective_rules = r;
                    }
                }
                _ => {}
            }
        }
    }

    let editable_rules: Vec<thurm_config::AgentPolicyRule> = if !file_deny_rules.is_empty()
        && effective_rules.len() >= file_deny_rules.len()
        && effective_rules[..file_deny_rules.len()] == file_deny_rules[..]
    {
        effective_rules[file_deny_rules.len()..].to_vec()
    } else if !file_deny_rules.is_empty() {
        let mut remaining_denies = file_deny_rules.clone();
        effective_rules
            .into_iter()
            .filter(|r| {
                if r.action == thurm_config::PolicyAction::Deny
                    && let Some(pos) = remaining_denies.iter().position(|d| d == r)
                {
                    remaining_denies.remove(pos);
                    return false;
                }
                true
            })
            .collect()
    } else {
        effective_rules
    };

    let source = if any_overlay {
        "overlay"
    } else if any_file {
        "file"
    } else {
        "default"
    };

    let mut obj = serde_json::json!({
        "default": policy_default,
        "audit_enabled": audit_enabled,
        "audit_max_entries": audit_max_entries,
        "source": source,
        "locked_default": locked_default,
        "file_deny_rules": file_deny_rules,
        "rules": editable_rules,
    });
    if let Some(err) = view.get("error").filter(|v| !v.is_null())
        && let Some(map) = obj.as_object_mut()
    {
        map.insert("error".to_owned(), err.clone());
    }
    obj.to_string()
}

#[cfg(not(feature = "mobile"))]
fn agent_policy_save_for(config_path: &Path, raw: &str) -> Result<(), String> {
    let policy: thurm_config::AgentPolicyConfig =
        serde_json::from_str(raw).map_err(|e| format!("invalid policy JSON: {e}"))?;
    policy.validate()?;
    thurm_config::save_agent_policy(config_path, &policy)
}

/// Returns the effective `[agents.policy]` configuration and lock/floor metadata as JSON.
/// Free the returned string with [`thurm_string_free`].
#[unsafe(no_mangle)]
pub extern "C" fn thurm_agent_policy_json() -> *mut c_char {
    into_c(agent_policy_json_for(&thurm_config::config_path()))
}

/// Validates and atomically saves `[agents.policy]` JSON into `settings.toml` (`0600`,
/// `O_NOFOLLOW`, honoring `config.toml` floors and immutable `deny` rules). Returns `NULL` on
/// success, or a heap-allocated UTF-8 error string to free with [`thurm_string_free`].
/// Unsupported on mobile (`feature = "mobile"`).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_agent_policy_save(json: *const c_char) -> *mut c_char {
    #[cfg(feature = "mobile")]
    {
        let _ = json;
        into_c("unsupported on mobile".into())
    }
    #[cfg(not(feature = "mobile"))]
    {
        if json.is_null() {
            return into_c("null policy JSON".into());
        }
        let Ok(raw) = (unsafe { CStr::from_ptr(json) }).to_str() else {
            return into_c("invalid UTF-8 in policy JSON".into());
        };
        match agent_policy_save_for(&thurm_config::config_path(), raw) {
            Ok(()) => std::ptr::null_mut(),
            Err(e) => into_c(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn short_socket_dir(tag: &str) -> std::path::PathBuf {
        use std::os::unix::fs::DirBuilderExt;

        static SEQ: AtomicU64 = AtomicU64::new(0);
        let pid = std::process::id();
        loop {
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            // Keep socket paths well under macOS SUN_LEN (104 bytes) even when TMPDIR is long.
            let dir = std::path::PathBuf::from(format!("/tmp/tf-{tag}-{pid}-{n}"));
            match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
                Ok(()) => return dir,
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => panic!("create short socket dir {}: {e}", dir.display()),
            }
        }
    }

    #[test]
    fn port_events_reach_the_app_saying_whether_they_are_initial() {
        // The JSON the app decodes: the event's name, then its fields, `initial` among them.
        let json = |initial| {
            serde_json::to_value(Event::PortsChanged {
                pane: 3,
                ports: vec![thurm_proto::PortEntry {
                    port: 5173,
                    address: "127.0.0.1".into(),
                    pid: 9,
                    command: "vite".into(),
                }],
                complete: true,
                initial,
            })
            .unwrap()
        };
        assert_eq!(json(true)["PortsChanged"]["initial"], true);
        assert_eq!(json(false)["PortsChanged"]["initial"], false);
        assert_eq!(json(true)["PortsChanged"]["ports"][0]["port"], 5173);
    }
    use thurm_proto::{Cell, FrameRow};

    #[test]
    fn resize_flush_keeps_the_synchronized_update_timeout() {
        let shared = Arc::new(Shared::default());
        let size = PaneSize {
            cols: 40,
            rows: 5,
            cell_width: 10,
            cell_height: 20,
        };
        let mut term = Terminal::new(size, EngineConfig::default());
        term.resize(PaneSize { cols: 30, ..size });
        term.advance(b"\x1b[?2026h\x1b[H\x1b[2Jpartial");
        let deadline = term.sync_deadline().unwrap();
        let local = LocalEntry::new(LocalPane {
            term,
            view: ClientView::new(),
            seq: None,
        });
        shared.locals.lock().insert(1, local.clone());
        // No output follows: the timer must flush both the short resize hold and the
        // longer synchronized update before announcing a drawable frame.
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        unsafe extern "C" fn frame(ctx: *mut c_void, _pane: u64) {
            let tx = unsafe { Box::from_raw(ctx.cast::<std::sync::mpsc::Sender<()>>()) };
            let _ = tx.send(());
        }
        let ctx = CallbackCtx::new(Box::into_raw(Box::new(tx)).cast());
        schedule_sync_flush(&shared, 1, deadline, Some(frame), ctx);
        rx.recv_timeout(std::time::Duration::from_secs(2)).unwrap();
        let mut guard = local.pane.lock();
        let l = guard.as_mut().unwrap();
        assert!(
            !l.term.in_sync(),
            "callback fired before the second hold expired"
        );
        assert_eq!(l.term.snapshot(1, &mut l.view).unwrap().frame.cols, 30);
    }

    #[test]
    fn async_requests_always_answer() {
        unsafe extern "C" fn cb(ctx: *mut c_void, json: *mut c_char) {
            let tx = unsafe { Box::from_raw(ctx as *mut std::sync::mpsc::Sender<String>) };
            let text = unsafe { CStr::from_ptr(json) }
                .to_string_lossy()
                .into_owned();
            unsafe { thurm_string_free(json) };
            let _ = tx.send(text);
        }
        for (client, json) in [
            (std::ptr::null_mut(), c"\"ListPanes\""),
            (std::ptr::null_mut(), c"not json"),
        ] {
            let (tx, rx) = std::sync::mpsc::channel::<String>();
            let ctx = Box::into_raw(Box::new(tx)) as *mut c_void;
            unsafe { thurm_request_async(client, json.as_ptr(), 100, Some(cb), ctx) };
            let text = rx.recv_timeout(std::time::Duration::from_secs(2)).unwrap();
            assert!(text.contains("error"), "{text}");
        }
    }

    #[test]
    fn async_request_pool_reuses_workers_and_never_starves() {
        let pool: &'static BoundedPool = Box::leak(Box::new(BoundedPool::new("test-req-reuse", 2, 8)));

        // Sequential bounded submissions reuse the exact same warm worker thread.
        let mut seen = std::collections::HashSet::new();
        for _ in 0..8 {
            let (tx, rx) = std::sync::mpsc::channel();
            assert!(pool
                .try_submit_if_available(move || {
                    let _ = tx.send(std::thread::current().id());
                })
                .is_ok());
            seen.insert(rx.recv_timeout(std::time::Duration::from_secs(2)).unwrap());
            // Wait until the worker returns to idle before submitting the next sequential job.
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
            while pool.state.lock().idle == 0 && std::time::Instant::now() < deadline {
                std::thread::yield_now();
            }
        }
        assert_eq!(seen.len(), 1, "expected sequential jobs to reuse one worker");

        // When all pool workers are blocked on hung peers, `try_submit_if_available` returns
        // `Err(job)` immediately instead of queueing behind them so callers can overflow.
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let release_rx = Arc::new(Mutex::new(release_rx));
        for _ in 0..2 {
            let started_tx = started_tx.clone();
            let release_rx = Arc::clone(&release_rx);
            assert!(pool
                .try_submit_if_available(move || {
                    let _ = started_tx.send(());
                    let _ = release_rx.lock().recv();
                })
                .is_ok());
        }
        for _ in 0..2 {
            started_rx
                .recv_timeout(std::time::Duration::from_secs(2))
                .unwrap();
        }
        let ran_overflow = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&ran_overflow);
        let overflow = pool.try_submit_if_available(move || {
            flag.store(true, Ordering::SeqCst);
        });
        let job = overflow.expect_err("saturated pool must return job for overflow");
        job();
        assert!(ran_overflow.load(Ordering::SeqCst));
        drop(release_tx);
    }

    #[test]
    fn local_appearance_changes_only_this_devices_engine() {
        let shared = Shared::default();
        assert!(shared.engine.lock().dark);
        assert!(shared.set_dark_panes(false).is_some());
        assert!(!shared.engine.lock().dark);
        assert!(
            shared.set_dark_panes(false).is_none(),
            "no change, no reload"
        );
        // Without a connection there is nothing to change.
        unsafe { thurm_set_local_appearance(std::ptr::null_mut(), true) };
    }

    /// Through a connection to a daemon that records what it is sent: the local call turns
    /// the attached pane light and sends nothing; `SetAppearance` turns it dark and reaches
    /// the daemon.
    #[test]
    fn local_appearance_stays_off_the_daemon() {
        use std::io::BufReader;
        use std::os::unix::net::UnixListener;
        use thurm_proto::{Envelope, ServerMessage, codec};

        let dir = short_socket_dir("lk");
        let sock = dir.join("s");
        let _ = std::fs::remove_file(&sock);
        let listener = UnixListener::bind(&sock).unwrap();
        let received = Arc::new(Mutex::new(Vec::<Request>::new()));
        let log = received.clone();
        std::thread::spawn(move || {
            let (s, _) = listener.accept().unwrap();
            let mut r = BufReader::new(s.try_clone().unwrap());
            let mut w = s;
            while let Ok(Some(env)) = codec::read_message::<_, Envelope>(&mut r) {
                let result = match &env.request {
                    Request::Hello { .. } => Response::Hello {
                        version: thurm_proto::PROTOCOL_VERSION,
                        daemon_pid: 1,
                        restored: false,
                        build: String::new(),
                        capabilities: thurm_proto::CAPABILITIES
                            .iter()
                            .map(|c| (*c).to_owned())
                            .collect(),
                    },
                    // The pane arrives before the answer, so it is attached when that returns.
                    Request::ListPanes => {
                        let attach = Event::Attach {
                            pane: 1,
                            size: PaneSize {
                                cols: 20,
                                rows: 5,
                                cell_width: 8,
                                cell_height: 16,
                            },
                            state: Vec::new(),
                        };
                        codec::write_message(&mut w, &ServerMessage::Event(attach)).unwrap();
                        Response::Ok
                    }
                    _ => Response::Ok,
                };
                log.lock().push(env.request);
                let resp = ServerMessage::Response {
                    id: env.id,
                    result: Ok(result),
                };
                codec::write_message(&mut w, &resp).unwrap();
            }
        });

        let socket = CString::new(sock.to_str().unwrap()).unwrap();
        let mut err = std::ptr::null_mut();
        let client = unsafe {
            thurm_connect_socket(
                socket.as_ptr(),
                std::ptr::null(),
                c"test".as_ptr(),
                None,
                None,
                std::ptr::null_mut(),
                &mut err,
            )
        };
        assert!(!client.is_null());
        // This device's theme, not the config of whoever runs the tests.
        let c = unsafe { client_ref(client) }.unwrap();
        c.shared.engine.lock().cfg =
            thurm_config::Config::parse("[colors]\ntheme = \"light:thurm-light,dark:thurm\"\n")
                .unwrap();
        let request = |json: &CStr| {
            let out = unsafe { thurm_request(client, json.as_ptr()) };
            let text = unsafe { CStr::from_ptr(out) }
                .to_string_lossy()
                .into_owned();
            unsafe { thurm_string_free(out) };
            text
        };
        assert_eq!(request(c"\"ListPanes\""), "\"Ok\"");
        let background = || {
            let mut info = thurm_grid_info::default();
            assert!(unsafe { thurm_grid_lock(client, 1, &mut info, std::ptr::null_mut()) });
            unsafe { thurm_grid_unlock(client, 1) };
            info.background
        };
        let light = thurm_config::builtin_theme("thurm-light")
            .unwrap()
            .background;
        let dark = thurm_config::builtin_theme("thurm").unwrap().background;
        assert_ne!(light, dark);
        assert_eq!(background(), dark);

        unsafe { thurm_set_local_appearance(client, false) };
        assert_eq!(background(), light);
        // A round trip: anything sent before it has reached the daemon.
        assert_eq!(request(c"\"ListPanes\""), "\"Ok\"");
        let seen = |r: &[Request]| r.iter().any(|r| matches!(r, Request::SetAppearance { .. }));
        assert!(!seen(&received.lock()), "{:?}", received.lock());

        assert_eq!(request(c"{\"SetAppearance\":{\"dark\":true}}"), "\"Ok\"");
        assert_eq!(background(), dark);
        assert!(
            received
                .lock()
                .iter()
                .any(|r| matches!(r, Request::SetAppearance { dark: true })),
            "{:?}",
            received.lock()
        );

        unsafe { thurm_disconnect(client) };
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn theme_json_has_the_colors() {
        let json = unsafe { thurm_theme_json(c"thurm-light".as_ptr()) };
        assert!(!json.is_null());
        let text = unsafe { CStr::from_ptr(json) }
            .to_string_lossy()
            .into_owned();
        unsafe { thurm_string_free(json) };
        let t: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(t["background"], 0xfafbfc);
        assert_eq!(t["palette"].as_array().unwrap().len(), 16);
        assert!(unsafe { thurm_theme_json(c"no such theme".as_ptr()) }.is_null());
        assert!(unsafe { thurm_theme_json(std::ptr::null()) }.is_null());
    }

    #[test]
    fn save_custom_theme_validates_and_rejects_bad_input() {
        let err = unsafe { thurm_save_custom_theme(std::ptr::null()) };
        assert!(!err.is_null());
        unsafe { thurm_string_free(err) };

        let bad_json = std::ffi::CString::new(r#"{"name":"../evil","foreground":1,"background":2,"cursor":1,"cursor_text":2,"selection_foreground":2,"selection_background":1,"palette":[0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15]}"#).unwrap();
        let err = unsafe { thurm_save_custom_theme(bad_json.as_ptr()) };
        assert!(!err.is_null());
        unsafe { thurm_string_free(err) };
    }

    #[test]
    fn dirty_mask_shifts() {
        assert_eq!(shift_dirty(0b1011, 1, 10), 0b10110);
        assert_eq!(shift_dirty(0b1011, -1, 10), 0b101);
        // Bit 63 covers rows 63.., which stay folded into bit 63 or move below it.
        assert_eq!(
            shift_dirty(1 << 63, -2, 100),
            (1 << 61) | (1 << 62) | (1 << 63)
        );
        assert_eq!(shift_dirty(1 << 4, 10, 10), 0);
    }

    #[test]
    fn rows_shift_in_place() {
        let grid = |chars: &str| -> Vec<thurm_cell> {
            chars
                .chars()
                .map(|ch| thurm_cell {
                    ch: ch as u32,
                    ..Default::default()
                })
                .collect()
        };
        let text = |cells: &[thurm_cell]| -> String {
            cells
                .iter()
                .map(|c| char::from_u32(c.ch).filter(|&c| c != '\0').unwrap_or('.'))
                .collect()
        };
        // 2 columns, 4 rows.
        let mut cells = grid("aabbccdd");
        shift_rows(&mut cells, 2, 4, 1);
        assert_eq!(text(&cells), "..aabbcc");
        let mut cells = grid("aabbccdd");
        shift_rows(&mut cells, 2, 4, -3);
        assert_eq!(text(&cells), "dd......");
        let mut cells = grid("aabbccdd");
        shift_rows(&mut cells, 2, 4, 4);
        assert_eq!(text(&cells), "........");
    }

    #[test]
    fn grid_apply_shift_moves_cells_and_clusters() {
        let row = |r: u16, ch: char| FrameRow {
            row: r,
            cells: vec![
                Cell {
                    ch,
                    ..Default::default()
                };
                2
            ],
            clusters: vec![],
        };
        let mut g = Grid::default();
        let mut lines = vec![row(0, 'a'), row(1, 'b'), row(2, 'c')];
        lines[1].clusters = vec![(0, "e\u{301}".into())];
        g.apply(Frame {
            cols: 2,
            rows: 3,
            full: true,
            lines,
            ..Default::default()
        });
        g.info.dirty_rows = 0;
        g.apply(Frame {
            cols: 2,
            rows: 3,
            shift: 1,
            lines: vec![row(0, 'z')],
            ..Default::default()
        });
        let col0: String = (0..3)
            .map(|r| char::from_u32(g.cells[r * 2].ch).unwrap())
            .collect();
        assert_eq!(col0, "zab");
        assert!(g.clusters.contains_key(&(2, 0)) && !g.clusters.contains_key(&(1, 0)));
        assert_eq!(g.info.shift, 1);
        assert_eq!(g.info.dirty_rows, 0b001);
    }

    #[test]
    fn grid_apply_incremental() {
        let mut g = Grid::default();
        let mut f = Frame {
            pane: 1,
            cols: 3,
            rows: 2,
            full: true,
            ..Default::default()
        };
        f.lines = vec![
            FrameRow {
                row: 0,
                cells: vec![
                    Cell {
                        ch: 'a',
                        ..Default::default()
                    };
                    3
                ],
                clusters: vec![],
            },
            FrameRow {
                row: 1,
                cells: vec![
                    Cell {
                        ch: 'b',
                        ..Default::default()
                    };
                    3
                ],
                clusters: vec![(0, "e\u{301}".into())],
            },
        ];
        f.links = vec!["https://x".into()];
        g.apply(f);
        assert_eq!(g.cells[0].ch, 'a' as u32);
        assert_eq!(g.cells[3].ch, 'b' as u32);
        assert_eq!(g.info.dirty_rows, u64::MAX);
        assert_eq!(g.links.len(), 1);
        g.info.dirty_rows = 0;
        let f2 = Frame {
            pane: 1,
            cols: 3,
            rows: 2,
            lines: vec![FrameRow {
                row: 1,
                cells: vec![
                    Cell {
                        ch: 'c',
                        ..Default::default()
                    };
                    3
                ],
                clusters: vec![],
            }],
            ..Default::default()
        };
        g.apply(f2);
        assert_eq!(g.cells[0].ch, 'a' as u32);
        assert_eq!(g.cells[3].ch, 'c' as u32);
        assert_eq!(g.info.dirty_rows, 0b10);
        assert!(g.clusters.is_empty());
        assert_eq!(g.links.len(), 1, "empty links = unchanged");
        assert_eq!(g.info.generation, 2);
    }

    #[test]
    fn key_codes_match_header() {
        assert_eq!(named_key(1), Some(NamedKey::Escape));
        assert_eq!(named_key(48), Some(NamedKey::VolumeMute));
        assert_eq!(named_key(100), Some(NamedKey::F(1)));
        assert_eq!(named_key(134), Some(NamedKey::F(35)));
        assert_eq!(named_key(99), None);
        // The header's enum must agree with these numbers.
        let header = include_str!("../include/thurm.h");
        assert!(header.contains("THURM_KEY_F1 = 100"));
        assert!(header.contains("THURM_KEY_VOLUME_MUTE,\n    THURM_KEY_F1"));
    }

    #[test]
    fn request_json_shapes() {
        // Shapes documented in the header must parse.
        for s in [
            r#""ListPanes""#,
            r#"{"ClosePane":{"pane":3}}"#,
            r#"{"Scroll":{"pane":1,"scroll":"PageUp"}}"#,
            r#"{"Scroll":{"pane":1,"scroll":{"Lines":3}}}"#,
            r#"{"Selection":{"pane":1,"op":{"Start":{"col":0,"row":0,"right_half":false,"kind":"Simple"}}}}"#,
            r#"{"Search":{"pane":1,"query":"error","direction":"Backward"}}"#,
            r#"{"CreatePane":{"command":null,"cwd":"/tmp","env":[],"size":{"cols":80,"rows":24,"cell_width":8,"cell_height":16},"agent_preset":null,"inherit_cwd_from":null,"hold":false}}"#,
            r#"{"SetLayout":{"json":"{}"}}"#,
            r#"{"Hello":{"client":"Thurm.app","version":1,"ui":true}}"#,
            r#"{"ClipboardReply":{"pane":1,"text":"x"}}"#,
            r#"{"Shutdown":{"kill_panes":true}}"#,
            r#"{"SetAppearance":{"dark":false}}"#,
            r#"{"SetTheme":{"spec":"light:catppuccin-latte,dark:catppuccin-mocha"}}"#,
            r#"{"CreatePaneIdempotent":{"pane":{"command":null,"cwd":"/tmp","env":[],"size":{"cols":80,"rows":24,"cell_width":8,"cell_height":16},"agent_preset":null,"inherit_cwd_from":null,"hold":false},"idempotency_key":"req-1"}}"#,
            r#"{"ClosePaneUndoable":{"pane":3,"undoable_for_secs":60}}"#,
            r#"{"ClosePanesUndoable":{"panes":[3,4],"undoable_for_secs":120}}"#,
            r#""UndoClose""#,
        ] {
            serde_json::from_str::<Request>(s).unwrap_or_else(|e| panic!("{s}: {e}"));
        }
        let caps_all = RequestCaps {
            idempotency: true,
            undo_close: true,
            pending_prompt: true,
            permission_actions: true,
            agent_interrupt: true,
            git_diff: true,
            git_diff_scopes: true,
            agent_policy: true,
            nvim_open: true,
            #[cfg(feature = "desktop")]
            program_resume_v2: true,
            tailnet_discover: true,
            host_book_sync: true,
            replay: true,
            share: true,
            presence: true,
            agent_launcher: true,
        };
        let caps_none = RequestCaps::default();
        assert!(matches!(
            parse_request_str(
                r#"{"CreatePane":{"command":null,"cwd":"/tmp","env":[],"size":{"cols":80,"rows":24,"cell_width":8,"cell_height":16},"agent_preset":null,"inherit_cwd_from":null,"hold":false,"idempotency_key":"k-123"}}"#,
                caps_all,
            ),
            Ok(Request::CreatePaneIdempotent {
                idempotency_key: Some(k),
                ..
            }) if k == "k-123"
        ));
        assert!(matches!(
            parse_request_str(
                r#"{"CreatePane":{"command":null,"cwd":"/tmp","env":[],"size":{"cols":80,"rows":24,"cell_width":8,"cell_height":16},"agent_preset":null,"inherit_cwd_from":null,"hold":false,"idempotency_key":"k-123"}}"#,
                caps_none,
            ),
            Ok(Request::CreatePane(_))
        ));
        assert!(matches!(
            parse_request_str(
                r#"{"CreatePaneIdempotent":{"pane":{"command":null,"cwd":"/tmp","env":[],"size":{"cols":80,"rows":24,"cell_width":8,"cell_height":16},"agent_preset":null,"inherit_cwd_from":null,"hold":false},"idempotency_key":"k-123"}}"#,
                caps_none,
            ),
            Ok(Request::CreatePane(_))
        ));
        assert!(parse_request_str(
            r#"{"CreatePane":{"command":null,"cwd":"/tmp","env":[],"size":{"cols":80,"rows":24,"cell_width":8,"cell_height":16},"agent_preset":null,"inherit_cwd_from":null,"hold":false,"idempotency_key":"   "}}"#,
            caps_all,
        ).is_err());
        assert!(parse_request_str(
            r#"{"CreatePane":{"command":null,"cwd":"/tmp","env":[],"size":{"cols":80,"rows":24,"cell_width":8,"cell_height":16},"agent_preset":null,"inherit_cwd_from":null,"hold":false,"idempotency_key":"   "}}"#,
            caps_none,
        ).is_err());
        assert!(matches!(
            parse_request_str(
                r#"{"CreatePane":{"command":null,"cwd":"/tmp","env":[],"size":{"cols":80,"rows":24,"cell_width":8,"cell_height":16},"agent_preset":null,"inherit_cwd_from":null,"hold":false,"idempotency_key":null}}"#,
                caps_all,
            ),
            Ok(Request::CreatePane(_))
        ));
        assert!(parse_request_str(
            r#"{"CreatePane":{"command":null,"cwd":"/tmp","env":[],"size":{"cols":80,"rows":24,"cell_width":8,"cell_height":16},"agent_preset":null,"inherit_cwd_from":null,"hold":false,"idempotency_key":42}}"#,
            caps_all,
        ).is_err());
        assert!(matches!(
            parse_request_str(
                r#"{"ClosePaneUndoable":{"pane":9,"undoable_for_secs":45}}"#,
                caps_all,
            ),
            Ok(Request::ClosePaneUndoable {
                pane: 9,
                undoable_for_secs: 45,
            })
        ));
        assert!(matches!(
            parse_request_str(
                r#"{"ClosePaneUndoable":{"pane":9,"undoable_for_secs":45}}"#,
                caps_none,
            ),
            Ok(Request::ClosePane { pane: 9 })
        ));
        assert!(matches!(
            parse_request_str(
                r#"{"ClosePanesUndoable":{"panes":[9,10],"undoable_for_secs":45}}"#,
                caps_all,
            ),
            Ok(Request::ClosePanesUndoable {
                ref panes,
                undoable_for_secs: 45,
            }) if panes == &[9, 10]
        ));
        assert!(parse_request_str(
            r#"{"ClosePanesUndoable":{"panes":[9,10],"undoable_for_secs":45}}"#,
            caps_none,
        ).is_err());
        assert!(matches!(
            parse_request_str(r#""UndoClose""#, caps_all),
            Ok(Request::UndoClose)
        ));
        assert!(parse_request_str(r#""UndoClose""#, caps_none).is_err());
        assert!(parse_request_str(
            r#"{"RetiredManagedChat":{"payload":"{}"}}"#,
            caps_all,
        ).is_err());
        assert!(parse_request_str(
            r#"{"RetiredAgentHistory":{"pane":1,"before_seq":null,"limit":10}}"#,
            caps_all,
        ).is_err());
        assert!(parse_request_str(r#"{"ManagedChat":{"payload":"{}"}}"#, caps_all).is_err());
        assert!(parse_request_str(
            r#"{"AgentHistory":{"pane":1,"before_seq":null,"limit":10}}"#,
            caps_all,
        ).is_err());
        let ev = serde_json::to_string(&Event::ConfigReloaded).unwrap();
        assert_eq!(ev, r#""ConfigReloaded""#);
        let ev = serde_json::to_string(&Event::ClipboardQuery {
            pane: 1,
            id: 7,
            mime: "text/plain".into(),
        })
        .unwrap();
        assert_eq!(
            ev, r#"{"ClipboardQuery":{"pane":1,"id":7,"mime":"text/plain"}}"#,
            "as the header documents it"
        );
        assert_eq!(
            serde_json::to_string(&Event::ClipboardWrite {
                pane: 1,
                id: 7,
                text: None
            })
            .unwrap(),
            r#"{"ClipboardWrite":{"pane":1,"id":7,"text":null}}"#
        );
    }

    #[derive(Debug, PartialEq, Eq)]
    enum SubOp {
        Sub(PaneId),
        Unsub(PaneId),
    }

    struct MockCallbacks {
        frames: Mutex<Vec<PaneId>>,
        disconnected: std::sync::atomic::AtomicBool,
    }

    struct MockDaemon {
        client: *mut thurm_client,
        ops: Arc<Mutex<Vec<SubOp>>>,
        server_writer: Arc<Mutex<std::os::unix::net::UnixStream>>,
        callbacks: Arc<MockCallbacks>,
        ctx_ptr: *mut MockCallbacks,
    }

    impl MockDaemon {
        fn start(auto_attach: bool) -> Self {
            use std::io::BufReader;
            use std::os::unix::net::UnixStream;
            use thurm_proto::{Envelope, ServerMessage, codec};

            let (client_stream, server_stream) = UnixStream::pair().unwrap();
            let ops = Arc::new(Mutex::new(Vec::<SubOp>::new()));
            let log = ops.clone();
            let server_writer = Arc::new(Mutex::new(server_stream.try_clone().unwrap()));
            let resp_writer = server_writer.clone();

            std::thread::spawn(move || {
                let mut r = BufReader::new(server_stream);
                while let Ok(Some(env)) = codec::read_message::<_, Envelope>(&mut r) {
                    let mut w = resp_writer.lock();
                    let resp = match env.request {
                        Request::Hello { .. } => Some(Response::Hello {
                            version: thurm_proto::PROTOCOL_VERSION,
                            daemon_pid: 1,
                            restored: false,
                            build: String::new(),
                            capabilities: thurm_proto::CAPABILITIES
                                .iter()
                                .map(|c| (*c).to_owned())
                                .collect(),
                        }),
                        Request::Subscribe { pane } => {
                            log.lock().push(SubOp::Sub(pane));
                            if auto_attach {
                                let attach = Event::Attach {
                                    pane,
                                    size: PaneSize {
                                        cols: 40,
                                        rows: 10,
                                        cell_width: 8,
                                        cell_height: 16,
                                    },
                                    state: format!("pane-{pane}").into_bytes(),
                                };
                                let _ =
                                    codec::write_message(&mut *w, &ServerMessage::Event(attach));
                            }
                            None
                        }
                        Request::Unsubscribe { pane } => {
                            log.lock().push(SubOp::Unsub(pane));
                            None
                        }
                        Request::ListPanes => Some(Response::Panes(vec![])),
                        _ => (env.id != 0).then_some(Response::Ok),
                    };
                    if let Some(result) = resp {
                        let _ = codec::write_message(
                            &mut *w,
                            &ServerMessage::Response {
                                id: env.id,
                                result: Ok(result),
                            },
                        );
                    }
                }
            });

            let callbacks = Arc::new(MockCallbacks {
                frames: Mutex::new(Vec::new()),
                disconnected: std::sync::atomic::AtomicBool::new(false),
            });
            let ctx_ptr = Arc::into_raw(callbacks.clone()) as *mut MockCallbacks;
            unsafe extern "C" fn on_event(ctx: *mut c_void, json: *const c_char) {
                let cbs = unsafe { &*(ctx as *const MockCallbacks) };
                if let Ok(s) = unsafe { CStr::from_ptr(json) }.to_str()
                    && s == "\"Disconnected\""
                {
                    cbs.disconnected.store(true, Ordering::Release);
                }
            }
            unsafe extern "C" fn on_frame(ctx: *mut c_void, pane: u64) {
                let cbs = unsafe { &*(ctx as *const MockCallbacks) };
                cbs.frames.lock().push(pane);
            }
            let client = new_connection(
                Some(on_event),
                Some(on_frame),
                ctx_ptr.cast(),
                |on_ev, on_disc| {
                    Client::from_stream(client_stream, "test", true, &[], on_ev, on_disc)
                        .map(|c| (c, None))
                        .map_err(|e| e.to_string())
                },
            )
            .unwrap();

            Self {
                client,
                ops,
                server_writer,
                callbacks,
                ctx_ptr,
            }
        }

        /// Round-trips a synchronous request so all prior async `send()`s and server-side
        /// events written before it have been processed in FIFO order.
        fn sync(&self) {
            let out = unsafe { thurm_request(self.client, c"\"ListPanes\"".as_ptr()) };
            assert!(!out.is_null());
            unsafe { thurm_string_free(out) };
            if let Some(c) = unsafe { client_ref(self.client) } {
                c.shared.wait_pending_replays();
                c.shared.wait_warm_idle();
            }
        }

        fn push(&self, ev: Event) {
            use thurm_proto::{ServerMessage, codec};
            let mut w = self.server_writer.lock();
            codec::write_message(&mut *w, &ServerMessage::Event(ev)).unwrap();
        }

        fn close_server(&self) {
            let _ = self.server_writer.lock().shutdown(std::net::Shutdown::Both);
        }

        fn wait_disconnected(&self) {
            let deadline = Instant::now() + std::time::Duration::from_secs(2);
            while Instant::now() < deadline {
                if self.callbacks.disconnected.load(Ordering::Acquire) {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            panic!("timed out waiting for disconnect callback");
        }

        fn take_ops(&self) -> Vec<SubOp> {
            self.sync();
            std::mem::take(&mut *self.ops.lock())
        }

        fn take_frames(&self) -> Vec<PaneId> {
            std::mem::take(&mut *self.callbacks.frames.lock())
        }

        fn read_row0(&self, pane: PaneId) -> Option<(u16, u16, String)> {
            let mut info = thurm_grid_info::default();
            let mut cells: *const thurm_cell = std::ptr::null();
            if !unsafe { thurm_grid_lock(self.client, pane, &mut info, &mut cells) } {
                return None;
            }
            let row0: String = (0..info.cols as usize)
                .map(|c| {
                    let ch = unsafe { (*cells.add(c)).ch };
                    char::from_u32(ch).filter(|&c| c != '\0').unwrap_or(' ')
                })
                .collect::<String>()
                .trim_end()
                .to_owned();
            unsafe { thurm_grid_unlock(self.client, pane) };
            Some((info.cols, info.rows, row0))
        }
    }

    impl Drop for MockDaemon {
        fn drop(&mut self) {
            unsafe { thurm_disconnect(self.client) };
            self.wait_disconnected();
            unsafe { drop(Arc::from_raw(self.ctx_ptr)) };
        }
    }

    #[test]
    fn default_warm_limit_zero_preserves_legacy_unsubscribe() {
        let d = MockDaemon::start(true);
        unsafe { thurm_subscribe(d.client, 1) };
        assert_eq!(d.take_ops(), vec![SubOp::Sub(1)]);
        assert_eq!(d.take_frames(), vec![1]);
        assert!(
            unsafe { client_ref(d.client) }
                .unwrap()
                .shared
                .local_entry(1)
                .is_some()
        );

        unsafe { thurm_unsubscribe(d.client, 1) };
        assert_eq!(d.take_ops(), vec![SubOp::Unsub(1)]);
        assert!(
            unsafe { client_ref(d.client) }
                .unwrap()
                .shared
                .local_entry(1)
                .is_none()
        );

        // Re-subscribing sends Request::Subscribe again.
        unsafe { thurm_subscribe(d.client, 1) };
        assert_eq!(d.take_ops(), vec![SubOp::Sub(1)]);
        assert_eq!(d.take_frames(), vec![1]);
    }

    #[test]
    fn warm_hit_skips_subscribe_and_fires_frame_immediately() {
        let d = MockDaemon::start(true);
        unsafe { thurm_set_warm_limit(d.client, 4) };

        unsafe { thurm_subscribe(d.client, 7) };
        assert_eq!(d.take_ops(), vec![SubOp::Sub(7)]);
        assert_eq!(d.take_frames(), vec![7]);

        // Unsubscribing parks pane 7 warm without sending Request::Unsubscribe.
        unsafe { thurm_unsubscribe(d.client, 7) };
        assert_eq!(d.take_ops(), vec![]);
        assert!(
            unsafe { client_ref(d.client) }
                .unwrap()
                .shared
                .local_entry(7)
                .is_some()
        );

        // Re-subscribing hits the warm cache: fires on_frame synchronously and sends nothing.
        unsafe { thurm_subscribe(d.client, 7) };
        assert_eq!(d.take_frames(), vec![7]);
        assert_eq!(d.take_ops(), vec![]);
        assert_eq!(d.read_row0(7), Some((40, 10, "pane-7".into())));
    }

    #[test]
    fn parked_warm_pane_applies_live_output_and_resize() {
        let d = MockDaemon::start(true);
        unsafe { thurm_set_warm_limit(d.client, 4) };

        unsafe { thurm_subscribe(d.client, 1) };
        assert_eq!(d.take_ops(), vec![SubOp::Sub(1)]);
        assert_eq!(d.take_frames(), vec![1]);

        // Park pane 1 warm.
        unsafe { thurm_unsubscribe(d.client, 1) };
        assert_eq!(d.take_ops(), vec![]);

        // Push resize and live output while parked; warm pane should update silently.
        d.push(Event::Resized {
            pane: 1,
            size: PaneSize {
                cols: 60,
                rows: 12,
                cell_width: 8,
                cell_height: 16,
            },
        });
        d.push(Event::Output {
            pane: 1,
            data: b"\r\x1b[2Klive-while-warm".to_vec(),
        });
        // Wait for any short resize hold timer to flush so snapshot reflects the resized grid.
        let deadline = Instant::now() + std::time::Duration::from_secs(2);
        while Instant::now() < deadline {
            d.sync();
            let in_sync = unsafe { client_ref(d.client) }
                .unwrap()
                .shared
                .local_entry(1)
                .unwrap()
                .pane
                .lock()
                .as_ref()
                .unwrap()
                .term
                .in_sync();
            if !in_sync {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(
            d.take_frames().is_empty(),
            "parked warm pane should not spam on_frame"
        );

        // Re-subscribing immediately fires on_frame and shows the live-updated content & size.
        unsafe { thurm_subscribe(d.client, 1) };
        assert_eq!(d.take_frames(), vec![1]);
        assert_eq!(d.take_ops(), vec![]);
        assert_eq!(d.read_row0(1), Some((60, 12, "live-while-warm".into())));
    }

    #[test]
    fn warm_lru_evicts_oldest_and_limit_reduction_evicts_excess() {
        let d = MockDaemon::start(true);
        unsafe { thurm_set_warm_limit(d.client, 2) };

        for p in [1, 2] {
            unsafe { thurm_subscribe(d.client, p) };
            d.sync();
            unsafe { thurm_unsubscribe(d.client, p) };
        }
        assert_eq!(d.take_ops(), vec![SubOp::Sub(1), SubOp::Sub(2)]);

        // Touch pane 1 so pane 2 becomes the oldest warm entry.
        unsafe { thurm_subscribe(d.client, 1) };
        unsafe { thurm_unsubscribe(d.client, 1) };
        assert_eq!(d.take_ops(), vec![]);

        // Parking pane 3 exceeds limit 2 -> pane 2 (oldest) is evicted.
        unsafe { thurm_subscribe(d.client, 3) };
        d.sync();
        unsafe { thurm_unsubscribe(d.client, 3) };
        assert_eq!(d.take_ops(), vec![SubOp::Sub(3), SubOp::Unsub(2)]);
        let shared = &unsafe { client_ref(d.client) }.unwrap().shared;
        assert!(shared.local_entry(1).is_some());
        assert!(shared.local_entry(2).is_none());
        assert!(shared.local_entry(3).is_some());

        // Lowering limit to 1 immediately evicts oldest remaining warm pane (1).
        unsafe { thurm_set_warm_limit(d.client, 1) };
        assert_eq!(d.take_ops(), vec![SubOp::Unsub(1)]);
        assert!(shared.local_entry(1).is_none());
        assert!(shared.local_entry(3).is_some());

        // Lowering limit to 0 evicts the last warm pane (3).
        unsafe { thurm_set_warm_limit(d.client, 0) };
        assert_eq!(d.take_ops(), vec![SubOp::Unsub(3)]);
        assert!(shared.local_entry(3).is_none());
    }

    #[test]
    fn pane_closed_and_evict_pane_clean_up_immediately() {
        let d = MockDaemon::start(true);
        unsafe { thurm_set_warm_limit(d.client, 2) };

        for p in [1, 2] {
            unsafe { thurm_subscribe(d.client, p) };
            d.sync();
            unsafe { thurm_unsubscribe(d.client, p) };
        }
        let _ = d.take_ops();

        // PaneClosed for warm pane 1 frees its warm slot without sending Unsubscribe.
        d.push(Event::PaneClosed { pane: 1 });
        assert_eq!(d.take_ops(), vec![]);
        assert!(
            unsafe { client_ref(d.client) }
                .unwrap()
                .shared
                .local_entry(1)
                .is_none()
        );

        // Parking pane 3 now fits in the freed slot without evicting pane 2.
        unsafe { thurm_subscribe(d.client, 3) };
        d.sync();
        unsafe { thurm_unsubscribe(d.client, 3) };
        assert_eq!(d.take_ops(), vec![SubOp::Sub(3)]);

        // thurm_evict_pane drops parked pane 2 immediately and sends Unsubscribe.
        unsafe { thurm_evict_pane(d.client, 2) };
        assert_eq!(d.take_ops(), vec![SubOp::Unsub(2)]);
        assert!(
            unsafe { client_ref(d.client) }
                .unwrap()
                .shared
                .local_entry(2)
                .is_none()
        );

        // thurm_evict_pane on an active pane also drops it immediately and unsubscribes.
        unsafe { thurm_subscribe(d.client, 4) };
        d.sync();
        let _ = d.take_ops();
        unsafe { thurm_evict_pane(d.client, 4) };
        assert_eq!(d.take_ops(), vec![SubOp::Unsub(4)]);
        assert!(
            unsafe { client_ref(d.client) }
                .unwrap()
                .shared
                .local_entry(4)
                .is_none()
        );
        // Calling evict again is a no-op (no duplicate Unsubscribe).
        unsafe { thurm_evict_pane(d.client, 4) };
        assert_eq!(d.take_ops(), vec![]);
    }

    #[test]
    fn prewarm_pane_subscribes_silently_and_respects_lru_limit() {
        let d = MockDaemon::start(true);
        // With warm_limit == 0, prewarm is a no-op.
        unsafe { thurm_prewarm_pane(d.client, 10) };
        assert_eq!(d.take_ops(), vec![]);

        unsafe { thurm_set_warm_limit(d.client, 2) };
        unsafe { thurm_prewarm_pane(d.client, 10) };
        unsafe { thurm_prewarm_pane(d.client, 11) };
        // Prewarming an already-warm pane is a no-op.
        unsafe { thurm_prewarm_pane(d.client, 10) };
        assert_eq!(d.take_ops(), vec![SubOp::Sub(10), SubOp::Sub(11)]);
        // Prewarmed Attach did not spuriously fire on_frame.
        assert!(d.take_frames().is_empty());

        // Prewarming a 3rd pane evicts the oldest warm pane (10).
        unsafe { thurm_prewarm_pane(d.client, 12) };
        assert_eq!(d.take_ops(), vec![SubOp::Sub(12), SubOp::Unsub(10)]);

        // Subscribing to prewarmed pane 11 is an instant warm hit with no Subscribe sent.
        unsafe { thurm_subscribe(d.client, 11) };
        assert_eq!(d.take_frames(), vec![11]);
        assert_eq!(d.take_ops(), vec![]);
        assert_eq!(d.read_row0(11), Some((40, 10, "pane-11".into())));

        // Prewarming an already-active pane is a no-op.
        unsafe { thurm_prewarm_pane(d.client, 11) };
        assert_eq!(d.take_ops(), vec![]);
    }

    #[test]
    fn subscribe_refcount_handles_overlapping_views() {
        let d = MockDaemon::start(true);
        // Works with warm_limit == 0 too: old view unsubscribing must not tear down new view.
        unsafe { thurm_subscribe(d.client, 5) };
        assert_eq!(d.take_ops(), vec![SubOp::Sub(5)]);
        assert_eq!(d.take_frames(), vec![5]);

        // Second view subscribes before first view unsubscribes.
        unsafe { thurm_subscribe(d.client, 5) };
        assert_eq!(d.take_frames(), vec![5]);
        assert_eq!(d.take_ops(), vec![]);

        // First view unsubscribes -> refcount 2 -> 1: stays subscribed & local stays alive.
        unsafe { thurm_unsubscribe(d.client, 5) };
        assert_eq!(d.take_ops(), vec![]);
        assert!(
            unsafe { client_ref(d.client) }
                .unwrap()
                .shared
                .local_entry(5)
                .is_some()
        );

        // Second view unsubscribes -> refcount 1 -> 0: unsubscribes now (warm_limit == 0).
        unsafe { thurm_unsubscribe(d.client, 5) };
        assert_eq!(d.take_ops(), vec![SubOp::Unsub(5)]);
        assert!(
            unsafe { client_ref(d.client) }
                .unwrap()
                .shared
                .local_entry(5)
                .is_none()
        );
    }

    #[test]
    fn late_attach_after_evict_does_not_leak_local_pane() {
        let d = MockDaemon::start(false);
        unsafe { thurm_subscribe(d.client, 9) };
        assert_eq!(d.take_ops(), vec![SubOp::Sub(9)]);

        // Evict before Event::Attach arrives.
        unsafe { thurm_evict_pane(d.client, 9) };
        assert_eq!(d.take_ops(), vec![SubOp::Unsub(9)]);

        // Late Event::Attach arrives from the cancelled Subscribe -> must be discarded.
        d.push(Event::Attach {
            pane: 9,
            size: PaneSize {
                cols: 40,
                rows: 10,
                cell_width: 8,
                cell_height: 16,
            },
            state: b"stale".to_vec(),
        });
        d.sync();
        assert!(
            unsafe { client_ref(d.client) }
                .unwrap()
                .shared
                .local_entry(9)
                .is_none()
        );
        assert!(d.take_frames().is_empty());
    }

    #[test]
    fn disconnect_clears_warm_and_active_state() {
        let d = MockDaemon::start(true);
        unsafe { thurm_set_warm_limit(d.client, 4) };
        unsafe { thurm_subscribe(d.client, 1) };
        unsafe { thurm_subscribe(d.client, 2) };
        d.sync();
        unsafe { thurm_unsubscribe(d.client, 2) };
        assert_eq!(d.take_ops(), vec![SubOp::Sub(1), SubOp::Sub(2)]);

        d.close_server();
        d.wait_disconnected();

        let shared = &unsafe { client_ref(d.client) }.unwrap().shared;
        let subs = shared.subs.lock();
        assert!(subs.active.is_empty());
        assert!(subs.warm_order.is_empty());
        assert!(subs.subscribed.is_empty());
        drop(subs);
        assert!(shared.locals.lock().is_empty());
    }

    fn start_stalled_ffi_client() -> (
        *mut thurm_client,
        Arc<MockCallbacks>,
        *mut MockCallbacks,
        std::sync::mpsc::Sender<()>,
        std::thread::JoinHandle<()>,
    ) {
        use std::os::unix::net::UnixStream;
        use thurm_proto::{Envelope, ServerMessage, codec};

        let (client_stream, mut peer) = UnixStream::pair().unwrap();
        let (stop_tx, stop_rx) = std::sync::mpsc::channel::<()>();
        let server = std::thread::spawn(move || {
            let hello: Envelope = codec::read_message(&mut peer).unwrap().unwrap();
            codec::write_message(
                &mut peer,
                &ServerMessage::Response {
                    id: hello.id,
                    result: Ok(Response::Hello {
                        version: thurm_proto::PROTOCOL_VERSION,
                        daemon_pid: 1,
                        restored: false,
                        build: String::new(),
                        capabilities: thurm_proto::CAPABILITIES
                            .iter()
                            .map(|c| (*c).to_owned())
                            .collect(),
                    }),
                },
            )
            .unwrap();
            // Stop reading so outgoing writes stall and exhaust the client's byte budget.
            let _ = stop_rx.recv();
        });

        let callbacks = Arc::new(MockCallbacks {
            frames: Mutex::new(Vec::new()),
            disconnected: std::sync::atomic::AtomicBool::new(false),
        });
        let ctx_ptr = Arc::into_raw(callbacks.clone()) as *mut MockCallbacks;
        unsafe extern "C" fn on_event(ctx: *mut c_void, json: *const c_char) {
            let cbs = unsafe { &*(ctx as *const MockCallbacks) };
            if let Ok(s) = unsafe { CStr::from_ptr(json) }.to_str()
                && s == "\"Disconnected\""
            {
                cbs.disconnected.store(true, Ordering::Release);
            }
        }
        unsafe extern "C" fn on_frame(ctx: *mut c_void, pane: u64) {
            let cbs = unsafe { &*(ctx as *const MockCallbacks) };
            cbs.frames.lock().push(pane);
        }
        let client = new_connection(
            Some(on_event),
            Some(on_frame),
            ctx_ptr.cast(),
            |on_ev, on_disc| {
                Client::from_stream(client_stream, "test", true, &[], on_ev, on_disc)
                    .map(|c| (c, None))
                    .map_err(|e| e.to_string())
            },
        )
        .unwrap();
        (client, callbacks, ctx_ptr, stop_tx, server)
    }

    fn wait_ffi_disconnected(callbacks: &MockCallbacks) {
        let deadline = Instant::now() + std::time::Duration::from_secs(2);
        while !callbacks.disconnected.load(Ordering::Acquire) {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for Disconnected"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    #[test]
    fn stalled_peer_queue_full_on_input_disconnects_instead_of_silently_dropping() {
        let (client, callbacks, ctx_ptr, stop_tx, server) = start_stalled_ffi_client();
        let inner = unsafe { client_ref(client) }.unwrap();
        inner.client.set_max_queued_bytes(15 * 1024);

        // First input fills the Unix socket buffer so subsequent HighPri writes stay queued in
        // user-space; a single 16 KiB HighPri input then exceeds the 15 KiB budget so the next
        // keystroke must trigger a disconnect/resync rather than being silently dropped on an
        // apparently live connection.
        let filler = vec![b'a'; 2 * 1024 * 1024];
        unsafe { thurm_input(client, 1, filler.as_ptr(), filler.len()) };
        let high_pri_filler = vec![b'b'; 16_000];
        unsafe { thurm_input(client, 1, high_pri_filler.as_ptr(), high_pri_filler.len()) };
        assert!(inner.client.is_alive());

        let key = b"x";
        unsafe { thurm_input(client, 1, key.as_ptr(), key.len()) };
        assert!(!inner.client.is_alive());
        wait_ffi_disconnected(&callbacks);

        unsafe { thurm_disconnect(client) };
        drop(unsafe { Arc::from_raw(ctx_ptr) });
        let _ = stop_tx.send(());
        server.join().unwrap();
    }

    #[test]
    fn stalled_peer_queue_full_does_not_mark_subscribe_or_prewarm_active() {
        let (client, callbacks, ctx_ptr, stop_tx, server) = start_stalled_ffi_client();
        let inner = unsafe { client_ref(client) }.unwrap();
        inner.client.set_max_queued_bytes(15 * 1024);
        unsafe { thurm_set_warm_limit(client, 4) };

        let filler = vec![b'a'; 2 * 1024 * 1024];
        unsafe { thurm_input(client, 1, filler.as_ptr(), filler.len()) };
        let high_pri_filler = vec![b'b'; 16_000];
        unsafe { thurm_input(client, 1, high_pri_filler.as_ptr(), high_pri_filler.len()) };
        assert!(inner.client.is_alive());

        // Subscribe fails with QueueFull: must not record pane 42 as subscribed/active, and must
        // close the stalled connection so the UI reconnects and resyncs.
        unsafe { thurm_subscribe(client, 42) };
        assert!(!inner.client.is_alive());
        {
            let subs = inner.shared.subs.lock();
            assert!(!subs.subscribed.contains(&42));
            assert!(!subs.active.contains_key(&42));
        }

        // Prewarm on the failed/disconnected client must likewise not record pane 43.
        unsafe { thurm_prewarm_pane(client, 43) };
        {
            let subs = inner.shared.subs.lock();
            assert!(!subs.subscribed.contains(&43));
            assert!(!subs.is_warm(43));
        }
        wait_ffi_disconnected(&callbacks);

        unsafe { thurm_disconnect(client) };
        drop(unsafe { Arc::from_raw(ctx_ptr) });
        let _ = stop_tx.send(());
        server.join().unwrap();
    }

    #[test]
    fn grid_apply_full_frame_resets_shift() {
        let mut g = Grid::default();
        let mk_row = |r: u16, ch: char| FrameRow {
            row: r,
            cells: vec![
                Cell {
                    ch,
                    ..Default::default()
                };
                2
            ],
            clusters: vec![],
        };
        g.apply(Frame {
            cols: 2,
            rows: 3,
            full: true,
            lines: vec![mk_row(0, 'a'), mk_row(1, 'b'), mk_row(2, 'c')],
            ..Default::default()
        });
        g.apply(Frame {
            cols: 2,
            rows: 3,
            shift: 2,
            lines: vec![mk_row(0, 'x')],
            ..Default::default()
        });
        assert_eq!(g.info.shift, 2);
        g.apply(Frame {
            cols: 2,
            rows: 3,
            full: true,
            shift: 5,
            lines: vec![mk_row(0, 'q'), mk_row(1, 'w'), mk_row(2, 'e')],
            ..Default::default()
        });
        assert_eq!(g.info.shift, 0, "full frame must reset shift to 0");
        assert_eq!(g.info.dirty_rows, u64::MAX);
    }

    #[test]
    fn grid_lock_for_multi_reader_preserves_dirty_rows() {
        let d = MockDaemon::start(true);
        unsafe { thurm_subscribe(d.client, 1) };
        d.sync();

        let lock_for = |last_gen: u64| -> thurm_grid_info {
            let mut info = thurm_grid_info::default();
            let mut cells: *const thurm_cell = std::ptr::null();
            assert!(unsafe { thurm_grid_lock_for(d.client, 1, last_gen, &mut info, &mut cells) });
            unsafe { thurm_grid_unlock(d.client, 1) };
            info
        };

        // Reader A locks first -> gen 1, all rows dirty.
        let a1 = lock_for(0);
        assert_eq!(a1.generation, 1);
        assert_eq!(a1.dirty_rows, u64::MAX);

        // Reader B locks first after Reader A consumed gen 1 -> must still see all rows dirty!
        let b1 = lock_for(0);
        assert_eq!(b1.generation, 1);
        assert_eq!(b1.dirty_rows, u64::MAX);
        assert_eq!(b1.shift, 0);

        // Incremental update arrives (row 1 changes).
        d.push(Event::Output {
            pane: 1,
            data: b"\r\nsecond-line".to_vec(),
        });
        d.sync();

        // Reader A locks with last_gen = 1 -> incremental dirty bits (not u64::MAX).
        let a2 = lock_for(a1.generation);
        assert_eq!(a2.generation, 2);
        assert_ne!(a2.dirty_rows, 0);
        assert_ne!(a2.dirty_rows, u64::MAX);

        // Reader B locks with last_gen = 1 AFTER Reader A already consumed gen 2's dirty bits.
        let b2 = lock_for(b1.generation);
        assert_eq!(b2.generation, 2);
        assert_eq!(b2.dirty_rows, u64::MAX);
        assert_eq!(b2.shift, 0);

        // Reader A locks again with no new frames -> generation unchanged, dirty_rows == 0.
        let a3 = lock_for(a2.generation);
        assert_eq!(a3.generation, 2);
        assert_eq!(a3.dirty_rows, 0);

        // Incremental update arrives (gen 3), leaving partial dirty bits unconsumed; a brand-new
        // first-time Reader C locking with last_gen = 0 MUST still get a full grid (u64::MAX).
        d.push(Event::Output {
            pane: 1,
            data: b"\r\nthird-line".to_vec(),
        });
        d.sync();
        let c1 = lock_for(0);
        assert_eq!(c1.generation, 3);
        assert_eq!(c1.dirty_rows, u64::MAX);
        assert_eq!(c1.shift, 0);

        // Metadata/cursor-only update (gen 4, no dirty rows): the first consecutive reader keeps
        // dirty_rows == 0 so it does not recopy the grid, while a second reader that missed or
        // had the mask consumed still gets a full grid.
        d.push(Event::Output {
            pane: 1,
            data: b"\x1b[?25l".to_vec(),
        });
        d.sync();
        let c2 = lock_for(c1.generation);
        assert_eq!(c2.generation, 4);
        assert_eq!(c2.dirty_rows, 0);
        assert_eq!(c2.shift, 0);
        assert_eq!(c2.cursor_shape, 4);

        let b3 = lock_for(b2.generation);
        assert_eq!(b3.generation, 4);
        assert_eq!(b3.dirty_rows, u64::MAX);
        assert_eq!(b3.shift, 0);

        // Second consecutive metadata-only update (gen 5): Reader B (at gen 4) gets dirty_rows == 0,
        // and Reader C (also at gen 4) locking AFTER Reader B consumed gen 5 gets u64::MAX.
        d.push(Event::Output {
            pane: 1,
            data: b"\x1b[?25h".to_vec(),
        });
        d.sync();
        let b4 = lock_for(b3.generation);
        assert_eq!(b4.generation, 5);
        assert_eq!(b4.dirty_rows, 0);
        assert_eq!(b4.shift, 0);
        assert_ne!(b4.cursor_shape, 4);

        let c3 = lock_for(c2.generation);
        assert_eq!(c3.generation, 5);
        assert_eq!(c3.dirty_rows, u64::MAX);
        assert_eq!(c3.shift, 0);
    }

    #[test]
    fn appearance_and_reload_fire_on_frame_for_active_panes() {
        let d = MockDaemon::start(true);
        unsafe { thurm_subscribe(d.client, 1) };
        d.sync();
        let _ = d.take_frames();

        unsafe { thurm_set_local_appearance(d.client, false) };
        assert_eq!(d.take_frames(), vec![1]);
        // Setting same appearance again is a no-op (no spurious frame).
        unsafe { thurm_set_local_appearance(d.client, false) };
        assert!(d.take_frames().is_empty());

        unsafe { thurm_reload_engine(d.client) };
        assert_eq!(d.take_frames(), vec![1]);
    }

    #[test]
    fn client_ctx_drop_runs_once_when_last_reference_drops() {
        use std::os::unix::net::UnixStream;
        use std::sync::atomic::AtomicUsize;
        use thurm_proto::{Envelope, ServerMessage, codec};

        let (client_stream, mut peer) = UnixStream::pair().unwrap();
        let server = std::thread::spawn(move || {
            let hello: Envelope = codec::read_message(&mut peer).unwrap().unwrap();
            codec::write_message(
                &mut peer,
                &ServerMessage::Response {
                    id: hello.id,
                    result: Ok(Response::Hello {
                        version: thurm_proto::PROTOCOL_VERSION,
                        daemon_pid: 1,
                        restored: false,
                        build: String::new(),
                        capabilities: thurm_proto::CAPABILITIES
                            .iter()
                            .map(|c| (*c).to_owned())
                            .collect(),
                    }),
                },
            )
            .unwrap();
            // Keep stream open until client disconnects.
            while codec::read_message::<_, Envelope>(&mut peer)
                .ok()
                .flatten()
                .is_some()
            {}
        });

        let drops = Arc::new(AtomicUsize::new(0));
        let raw = Arc::into_raw(drops.clone()) as *mut c_void;
        unsafe extern "C" fn on_drop(ctx: *mut c_void) {
            let counter = unsafe { Arc::from_raw(ctx as *const AtomicUsize) };
            counter.fetch_add(1, Ordering::SeqCst);
        }
        let client = new_connection(None, None, raw, |on_ev, on_disc| {
            Client::from_stream(client_stream, "test", true, &[], on_ev, on_disc)
                .map(|c| (c, None))
                .map_err(|e| e.to_string())
        })
        .unwrap();
        unsafe { thurm_client_set_ctx_drop(client, Some(on_drop)) };
        assert_eq!(drops.load(Ordering::SeqCst), 0);

        unsafe { thurm_disconnect(client) };
        let deadline = Instant::now() + std::time::Duration::from_secs(2);
        while drops.load(Ordering::SeqCst) == 0 {
            assert!(Instant::now() < deadline, "ctx_drop never ran");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(drops.load(Ordering::SeqCst), 1);
        server.join().unwrap();
    }

    #[test]
    fn failed_connect_detaches_ctx_before_returning() {
        use std::sync::atomic::AtomicUsize;

        let calls = Arc::new(AtomicUsize::new(0));
        let raw = Arc::into_raw(calls.clone()) as *mut c_void;
        unsafe extern "C" fn on_ev(ctx: *mut c_void, _json: *const c_char) {
            let counter = unsafe { &*(ctx as *const AtomicUsize) };
            counter.fetch_add(1, Ordering::SeqCst);
        }

        let (tx, rx) =
            std::sync::mpsc::channel::<(Box<dyn Fn(Event) + Send>, Box<dyn FnOnce() + Send>)>();
        let res = new_connection(Some(on_ev), None, raw, |ev, disc| {
            tx.send((ev, disc)).unwrap();
            Err("hello failed".into())
        });
        assert!(res.is_err());

        // Caller can now treat `raw` as detached; even if a lingering reader thread fires
        // callbacks later, `on_ev` MUST NOT be invoked with `raw`.
        let (late_ev, late_disc) = rx.recv().unwrap();
        late_ev(Event::ConfigReloaded);
        late_disc();
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        unsafe { drop(Arc::from_raw(raw as *const AtomicUsize)) };
    }

    #[test]
    fn notify_prompt_translates_to_notify_json_with_optional_request() {
        let shared = Arc::new(Shared::default());
        let events = Arc::new(Mutex::new(Vec::<String>::new()));
        let raw = Arc::into_raw(events.clone()) as *mut c_void;
        unsafe extern "C" fn on_ev(ctx: *mut c_void, json: *const c_char) {
            let log = unsafe { &*(ctx as *const Mutex<Vec<String>>) };
            let s = unsafe { CStr::from_ptr(json) }
                .to_string_lossy()
                .into_owned();
            log.lock().push(s);
        }
        let ctx = CallbackCtx::new(raw);
        handle_event(
            &shared,
            Event::NotifyPrompt {
                pane: 4,
                title: "Claude Code".into(),
                body: "Run command".into(),
                permission: Some(9),
                sound: Some("Glass".into()),
                request: Some("Bash: git status".into()),
            },
            Some(on_ev),
            None,
            &ctx,
        );
        handle_event(
            &shared,
            Event::NotifyPrompt {
                pane: 5,
                title: "Claude Code".into(),
                body: "waiting".into(),
                permission: Some(10),
                sound: Some("Glass".into()),
                request: None,
            },
            Some(on_ev),
            None,
            &ctx,
        );
        let got = events.lock().clone();
        assert_eq!(got.len(), 2);
        let v0: serde_json::Value = serde_json::from_str(&got[0]).unwrap();
        assert_eq!(v0["Notify"]["pane"], 4);
        assert_eq!(v0["Notify"]["permission"], 9);
        assert_eq!(v0["Notify"]["request"], "Bash: git status");
        assert_eq!(v0["Notify"]["escalated"], false);
        assert_eq!(v0["Notify"]["policy_rule"], serde_json::Value::Null);
        let v1: serde_json::Value = serde_json::from_str(&got[1]).unwrap();
        assert_eq!(v1["Notify"]["pane"], 5);
        assert!(v1["Notify"].get("request").is_none());
        assert_eq!(v1["Notify"]["escalated"], false);
        assert_eq!(v1["Notify"]["policy_rule"], serde_json::Value::Null);

        handle_event(
            &shared,
            Event::NotifyPromptV2 {
                pane: 6,
                title: "Claude Code".into(),
                body: "Permission escalated".into(),
                permission: Some(11),
                sound: Some("Sosumi".into()),
                request: Some("Bash: rm -rf target".into()),
                escalated: true,
                policy_rule: Some("escalate-destructive".into()),
            },
            Some(on_ev),
            None,
            &ctx,
        );
        handle_event(
            &shared,
            Event::PolicyAuditAdded(thurm_proto::PolicyAuditEntry {
                id: 1,
                timestamp_ms: 1_700_000_000_000,
                pane: 6,
                agent: "claude".into(),
                workspace: None,
                repo_root: None,
                tool: Some("Bash".into()),
                verbatim_request: Some("Bash: rm -rf target".into()),
                decision: thurm_proto::PolicyDecisionKind::Escalate,
                rule_name: Some("escalate-destructive".into()),
                safety_override: Some("destructive".into()),
                escalated: true,
            }),
            Some(on_ev),
            None,
            &ctx,
        );

        handle_event(
            &shared,
            Event::EventDropped { count: 12 },
            Some(on_ev),
            None,
            &ctx,
        );
        let got_after = events.lock().clone();
        assert_eq!(got_after.len(), 5);
        let v2: serde_json::Value = serde_json::from_str(&got_after[2]).unwrap();
        assert_eq!(v2["Notify"]["pane"], 6);
        assert_eq!(v2["Notify"]["permission"], 11);
        assert_eq!(v2["Notify"]["sound"], "Sosumi");
        assert_eq!(v2["Notify"]["request"], "Bash: rm -rf target");
        assert_eq!(v2["Notify"]["escalated"], true);
        assert_eq!(v2["Notify"]["policy_rule"], "escalate-destructive");
        let v3: serde_json::Value = serde_json::from_str(&got_after[3]).unwrap();
        assert_eq!(v3["PolicyAuditAdded"]["id"], 1);
        assert_eq!(v3["PolicyAuditAdded"]["decision"], "escalate");
        assert_eq!(v3["PolicyAuditAdded"]["escalated"], true);
        let v4: serde_json::Value = serde_json::from_str(&got_after[4]).unwrap();
        assert_eq!(v4["EventDropped"]["count"], 12);

        drop(ctx);
        unsafe { drop(Arc::from_raw(raw as *const Mutex<Vec<String>>)) };
    }

    #[test]
    fn mouse_on_frame_synchronously_locking_grid_does_not_deadlock() {
        use std::os::unix::net::UnixStream;
        use std::sync::atomic::AtomicBool;
        use thurm_proto::{Envelope, ServerMessage, codec};

        struct State {
            client: std::sync::atomic::AtomicPtr<thurm_client>,
            locked_ok: AtomicBool,
            disconnected: AtomicBool,
        }

        let (client_stream, mut peer) = UnixStream::pair().unwrap();
        let server = std::thread::spawn(move || {
            let hello: Envelope = codec::read_message(&mut peer).unwrap().unwrap();
            codec::write_message(
                &mut peer,
                &ServerMessage::Response {
                    id: hello.id,
                    result: Ok(Response::Hello {
                        version: thurm_proto::PROTOCOL_VERSION,
                        daemon_pid: 1,
                        restored: false,
                        build: String::new(),
                        capabilities: thurm_proto::CAPABILITIES
                            .iter()
                            .map(|c| (*c).to_owned())
                            .collect(),
                    }),
                },
            )
            .unwrap();
            while let Ok(Some(env)) = codec::read_message::<_, Envelope>(&mut peer) {
                let result = match env.request {
                    Request::Subscribe { pane } => {
                        let attach = Event::Attach {
                            pane,
                            size: PaneSize {
                                cols: 40,
                                rows: 10,
                                cell_width: 8,
                                cell_height: 16,
                            },
                            state: b"hello".to_vec(),
                        };
                        codec::write_message(&mut peer, &ServerMessage::Event(attach)).unwrap();
                        continue;
                    }
                    Request::Unsubscribe { .. } => continue,
                    _ => Response::Ok,
                };
                let _ = codec::write_message(
                    &mut peer,
                    &ServerMessage::Response {
                        id: env.id,
                        result: Ok(result),
                    },
                );
            }
        });

        let state = Arc::new(State {
            client: std::sync::atomic::AtomicPtr::new(std::ptr::null_mut()),
            locked_ok: AtomicBool::new(false),
            disconnected: AtomicBool::new(false),
        });
        let raw = Arc::into_raw(state.clone()) as *mut c_void;

        unsafe extern "C" fn on_event(ctx: *mut c_void, json: *const c_char) {
            let st = unsafe { &*(ctx as *const State) };
            if let Ok(s) = unsafe { CStr::from_ptr(json) }.to_str()
                && s == "\"Disconnected\""
            {
                st.disconnected.store(true, Ordering::Release);
            }
        }
        unsafe extern "C" fn on_frame(ctx: *mut c_void, pane: u64) {
            let st = unsafe { &*(ctx as *const State) };
            let client = st.client.load(Ordering::Acquire);
            if !client.is_null() {
                let mut info = thurm_grid_info::default();
                let mut cells: *const thurm_cell = std::ptr::null();
                if unsafe { thurm_grid_lock(client, pane, &mut info, &mut cells) } {
                    st.locked_ok.store(true, Ordering::Release);
                    unsafe { thurm_grid_unlock(client, pane) };
                }
            }
        }

        let client = new_connection(Some(on_event), Some(on_frame), raw, |on_ev, on_disc| {
            Client::from_stream(client_stream, "test", true, &[], on_ev, on_disc)
                .map(|c| (c, None))
                .map_err(|e| e.to_string())
        })
        .unwrap();
        state.client.store(client, Ordering::Release);

        unsafe { thurm_subscribe(client, 1) };
        let resp = unsafe { thurm_request(client, c"\"ListPanes\"".as_ptr()) };
        unsafe { thurm_string_free(resp) };

        state.locked_ok.store(false, Ordering::Release);
        let ev = thurm_mouse_event {
            kind: 0,
            button: 0,
            mods: 0,
            clicks: 1,
            col: 1,
            row: 0,
            right_half: false,
            x: 8,
            y: 0,
        };
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let client_addr = client as usize;
        std::thread::spawn(move || {
            unsafe { thurm_mouse(client_addr as *mut thurm_client, 1, &ev) };
            let _ = done_tx.send(());
        });
        done_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("thurm_mouse deadlocked inside synchronous on_frame");
        assert!(state.locked_ok.load(Ordering::Acquire));

        unsafe { thurm_disconnect(client) };
        let deadline = Instant::now() + std::time::Duration::from_secs(2);
        while !state.disconnected.load(Ordering::Acquire) {
            assert!(Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        unsafe { drop(Arc::from_raw(raw as *const State)) };
        server.join().unwrap();
    }

    #[test]
    fn image_lock_rejects_truncated_empty_and_overflowing_images() {
        let d = MockDaemon::start(false);
        let shared = &unsafe { client_ref(d.client) }.unwrap().shared;
        for (width, height) in [(2, 1), (0, 1), (1, 0), (u32::MAX, u32::MAX)] {
            shared.images.lock().insert(
                (1, 9),
                Arc::new(ImageSlot {
                    width,
                    height,
                    rgba: Arc::new(vec![0; 4]),
                    serial: 1,
                }),
            );
            let (mut w, mut h, mut ptr) = (0, 0, std::ptr::null());
            assert!(!unsafe { thurm_image_lock(d.client, 1, 9, &mut w, &mut h, &mut ptr) });
            assert!(ptr.is_null());
            assert!(!shared.locked_images.lock().contains_key(&(1, 9)));
        }
    }

    #[test]
    fn image_lock_keeps_replaced_slots_alive_until_all_readers_unlock() {
        let d = MockDaemon::start(false);
        let shared = &unsafe { client_ref(d.client) }.unwrap().shared;

        let v1_bytes = Arc::new(vec![11u8, 22, 33, 44]);
        let v1 = Arc::new(ImageSlot {
            width: 1,
            height: 1,
            rgba: Arc::clone(&v1_bytes),
            serial: 1,
        });
        let v1_weak = Arc::downgrade(&v1);
        shared.images.lock().insert((1, 9), Arc::clone(&v1));
        drop(v1);

        let (mut w1, mut h1, mut ptr1) = (0, 0, std::ptr::null());
        assert!(unsafe { thurm_image_lock(d.client, 1, 9, &mut w1, &mut h1, &mut ptr1) });
        assert_eq!((w1, h1), (1, 1));

        // Replace with v2 while v1 is still locked.
        let v2_bytes = Arc::new(vec![55u8, 66, 77, 88, 99, 0, 0, 0]);
        let v2 = Arc::new(ImageSlot {
            width: 2,
            height: 1,
            rgba: Arc::clone(&v2_bytes),
            serial: 2,
        });
        let v2_weak = Arc::downgrade(&v2);
        shared.images.lock().insert((1, 9), Arc::clone(&v2));
        drop(v2);

        let (mut w2, mut h2, mut ptr2) = (0, 0, std::ptr::null());
        assert!(unsafe { thurm_image_lock(d.client, 1, 9, &mut w2, &mut h2, &mut ptr2) });
        assert_eq!((w2, h2), (2, 1));

        // Remove from shared.images (e.g. ImageFreed / PaneClosed).
        shared.images.lock().remove(&(1, 9));

        // First unlock must NOT drop v1 or v2 regardless of unlock order.
        unsafe { thurm_image_unlock(d.client, 1, 9) };
        assert!(v1_weak.upgrade().is_some(), "v1 dropped on first unlock");
        assert!(v2_weak.upgrade().is_some(), "v2 dropped on first unlock");
        assert_eq!(
            unsafe { std::slice::from_raw_parts(ptr1, 4) },
            &[11, 22, 33, 44]
        );
        assert_eq!(
            unsafe { std::slice::from_raw_parts(ptr2, 4) },
            &[55, 66, 77, 88]
        );

        // Second unlock brings active_locks to 0 and releases both.
        unsafe { thurm_image_unlock(d.client, 1, 9) };
        assert!(v1_weak.upgrade().is_none(), "v1 leaked after final unlock");
        assert!(v2_weak.upgrade().is_none(), "v2 leaked after final unlock");
    }

    #[test]
    fn grid_lock_retains_old_grid_across_pane_closed_until_all_readers_unlock() {
        let d = MockDaemon::start(false);
        unsafe { thurm_subscribe(d.client, 1) };
        d.push(Event::Attach {
            pane: 1,
            size: PaneSize {
                cols: 20,
                rows: 4,
                cell_width: 8,
                cell_height: 16,
            },
            state: "OLD-GRID e\u{0301}".as_bytes().to_vec(),
        });
        d.sync();

        let shared = &unsafe { client_ref(d.client) }.unwrap().shared;
        let mut info1 = thurm_grid_info::default();
        let mut cells1: *const thurm_cell = std::ptr::null();
        assert!(unsafe { thurm_grid_lock(d.client, 1, &mut info1, &mut cells1) });
        let old_slot_weak = Arc::downgrade(shared.grids.lock().get(&1).unwrap());
        let old_cluster = unsafe { thurm_grid_cluster(d.client, 1, 0, 9) };
        assert!(!old_cluster.is_null());
        assert_eq!(
            unsafe { CStr::from_ptr(old_cluster) }.to_str().unwrap(),
            "e\u{0301}"
        );

        // Deliver PaneClosed while reader 1 still holds `cells1`.
        d.push(Event::PaneClosed { pane: 1 });
        d.sync();
        assert!(shared.grids.lock().get(&1).is_none());
        assert!(
            old_slot_weak.upgrade().is_some(),
            "old grid slot must stay alive while locked"
        );

        // Re-attach pane 1 with different content and lock again (now 2 active locks).
        unsafe { thurm_subscribe(d.client, 1) };
        d.push(Event::Attach {
            pane: 1,
            size: PaneSize {
                cols: 20,
                rows: 4,
                cell_width: 8,
                cell_height: 16,
            },
            state: "NEW-GRID a\u{0308}".as_bytes().to_vec(),
        });
        d.sync();

        let mut info2 = thurm_grid_info::default();
        let mut cells2: *const thurm_cell = std::ptr::null();
        assert!(unsafe { thurm_grid_lock(d.client, 1, &mut info2, &mut cells2) });
        assert_ne!(cells1, cells2);

        let read_prefix = |ptr: *const thurm_cell, n: usize| -> String {
            (0..n)
                .map(|i| char::from_u32(unsafe { (*ptr.add(i)).ch }).unwrap_or(' '))
                .collect()
        };
        assert_eq!(read_prefix(cells1, 8), "OLD-GRID");
        assert_eq!(read_prefix(cells2, 8), "NEW-GRID");
        let new_cluster = unsafe { thurm_grid_cluster(d.client, 1, 0, 9) };
        assert!(!new_cluster.is_null());
        assert_ne!(new_cluster, old_cluster);
        assert_eq!(
            unsafe { CStr::from_ptr(new_cluster) }.to_str().unwrap(),
            "a\u{0308}"
        );
        assert_eq!(
            unsafe { CStr::from_ptr(old_cluster) }.to_str().unwrap(),
            "e\u{0301}"
        );
        assert!(old_slot_weak.upgrade().is_some());

        // First unlock must keep both slots alive.
        unsafe { thurm_grid_unlock(d.client, 1) };
        assert!(
            old_slot_weak.upgrade().is_some(),
            "old slot dropped on first unlock"
        );
        assert_eq!(read_prefix(cells1, 8), "OLD-GRID");
        assert_eq!(
            unsafe { CStr::from_ptr(old_cluster) }.to_str().unwrap(),
            "e\u{0301}"
        );

        // Second unlock drops the retired slot cleanly.
        unsafe { thurm_grid_unlock(d.client, 1) };
        assert!(
            old_slot_weak.upgrade().is_none(),
            "old slot leaked after final unlock"
        );
    }

    #[test]
    fn concurrent_grid_accessors_and_unlock_do_not_race() {
        let d = MockDaemon::start(false);
        unsafe { thurm_subscribe(d.client, 1) };
        d.push(Event::Attach {
            pane: 1,
            size: PaneSize {
                cols: 20,
                rows: 4,
                cell_width: 8,
                cell_height: 16,
            },
            state: "\x1b]8;;https://example.com\x07link\x1b]8;;\x07 e\u{0301}"
                .as_bytes()
                .to_vec(),
        });
        d.sync();

        let client_addr = d.client as usize;
        for _ in 0..40 {
            let mut info = thurm_grid_info::default();
            let mut cells: *const thurm_cell = std::ptr::null();
            assert!(unsafe { thurm_grid_lock(d.client, 1, &mut info, &mut cells) });

            let t1 = std::thread::spawn(move || {
                let c = client_addr as *mut thurm_client;
                let mut buf = std::array::from_fn::<_, 8, _>(|_| thurm_cluster {
                    row: 0,
                    col: 0,
                    text: std::ptr::null(),
                });
                let _ = unsafe { thurm_grid_clusters(c, 1, buf.as_mut_ptr(), buf.len()) };
                let mut imgs = [thurm_image_placement::default(); 4];
                let _ = unsafe { thurm_grid_images(c, 1, imgs.as_mut_ptr(), imgs.len()) };
                let mut peek: *const thurm_cell = std::ptr::null();
                let _ = unsafe { thurm_grid_peek(c, 1, &mut peek) };
                let _ = unsafe { thurm_grid_link(c, 1, 0) };
                let _ = unsafe { thurm_grid_cluster(c, 1, 0, 5) };
            });
            let t2 = std::thread::spawn(move || {
                let c = client_addr as *mut thurm_client;
                unsafe { thurm_grid_unlock(c, 1) };
            });
            t1.join().unwrap();
            t2.join().unwrap();
        }
    }

    #[test]
    fn write_temp_file_times_out_when_stalled_and_async_completes_after_disconnect() {
        use std::os::unix::net::UnixStream;
        use thurm_proto::{Envelope, ServerMessage, codec};

        let (client, _cbs, ctx_ptr, stop_tx, server) = start_stalled_ffi_client();
        let inner = unsafe { client_ref(client) }.unwrap();
        let err = write_temp_file_with_timeout(
            &inner.client,
            "a.bin".into(),
            b"abc".to_vec(),
            std::time::Duration::from_millis(80),
        )
        .unwrap_err();
        assert!(!err.is_empty());

        unsafe extern "C" fn on_resp(ctx: *mut c_void, json: *mut c_char) {
            let tx = unsafe { Box::from_raw(ctx as *mut std::sync::mpsc::Sender<String>) };
            let text = unsafe { CStr::from_ptr(json) }
                .to_string_lossy()
                .into_owned();
            unsafe { thurm_string_free(json) };
            let _ = tx.send(text);
        }
        let (tx, rx) = std::sync::mpsc::channel::<String>();
        let data = b"hello";
        unsafe {
            thurm_write_temp_file_async(
                client,
                c"clip.png".as_ptr(),
                data.as_ptr(),
                data.len(),
                80,
                Some(on_resp),
                Box::into_raw(Box::new(tx)).cast(),
            );
        }
        let out = rx.recv_timeout(std::time::Duration::from_secs(2)).unwrap();
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert!(
            v.get("error").is_some(),
            "expected timeout error, got {out}"
        );

        unsafe { thurm_disconnect(client) };
        drop(unsafe { Arc::from_raw(ctx_ptr) });
        let _ = stop_tx.send(());
        server.join().unwrap();

        // Success case + disconnect while in-flight.
        let (client_stream, mut peer) = UnixStream::pair().unwrap();
        let (seen_tx, seen_rx) = std::sync::mpsc::channel();
        let (allow_tx, allow_rx) = std::sync::mpsc::channel();
        let server = std::thread::spawn(move || {
            let hello: Envelope = codec::read_message(&mut peer).unwrap().unwrap();
            codec::write_message(
                &mut peer,
                &ServerMessage::Response {
                    id: hello.id,
                    result: Ok(Response::Hello {
                        version: thurm_proto::PROTOCOL_VERSION,
                        daemon_pid: 1,
                        restored: false,
                        build: String::new(),
                        capabilities: thurm_proto::CAPABILITIES
                            .iter()
                            .map(|c| (*c).to_owned())
                            .collect(),
                    }),
                },
            )
            .unwrap();
            let env: Envelope = codec::read_message(&mut peer).unwrap().unwrap();
            let _ = seen_tx.send(env.request);
            let _ = allow_rx.recv();
            let _ = codec::write_message(
                &mut peer,
                &ServerMessage::Response {
                    id: env.id,
                    result: Ok(Response::Text("/tmp/paste-123.png".into())),
                },
            );
        });
        let client = new_connection(None, None, std::ptr::null_mut(), |on_ev, on_disc| {
            Client::from_stream(client_stream, "test", true, &[], on_ev, on_disc)
                .map(|c| (c, None))
                .map_err(|e| e.to_string())
        })
        .unwrap();

        let (tx, rx) = std::sync::mpsc::channel::<String>();
        let mut payload = b"png-bytes".to_vec();
        let mut name = b"shot.png\0".to_vec();
        unsafe {
            thurm_write_temp_file_async(
                client,
                name.as_ptr().cast(),
                payload.as_ptr(),
                payload.len(),
                5_000,
                Some(on_resp),
                Box::into_raw(Box::new(tx)).cast(),
            );
        }
        // Mutate and drop caller buffers immediately after return, and disconnect while in-flight.
        payload.fill(0);
        name.fill(b'X');
        drop(payload);
        drop(name);
        let req = seen_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .unwrap();
        assert!(matches!(
            req,
            Request::WriteTempFile { ref name, ref data }
                if name == "shot.png" && data == b"png-bytes"
        ));
        unsafe { thurm_disconnect(client) };
        let _ = allow_tx.send(());
        let out = rx.recv_timeout(std::time::Duration::from_secs(2)).unwrap();
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["Text"], "/tmp/paste-123.png");
        server.join().unwrap();
    }

    #[test]
    fn re_subscribe_before_attach_is_not_swallowed_by_prior_cancel() {
        let d = MockDaemon::start(false);
        unsafe { thurm_subscribe(d.client, 9) };
        unsafe { thurm_evict_pane(d.client, 9) };
        // No Attach arrived for the first Subscribe; subscribe again immediately.
        unsafe { thurm_subscribe(d.client, 9) };
        assert_eq!(
            d.take_ops(),
            vec![SubOp::Sub(9), SubOp::Unsub(9), SubOp::Sub(9)]
        );

        d.push(Event::Attach {
            pane: 9,
            size: PaneSize {
                cols: 30,
                rows: 10,
                cell_width: 8,
                cell_height: 16,
            },
            state: b"fresh".to_vec(),
        });
        d.sync();
        assert_eq!(d.read_row0(9), Some((30, 10, "fresh".into())));

        // Repeated subscribe -> unsubscribe -> subscribe -> unsubscribe -> subscribe with warm_limit=0
        // and only a single Attach arriving at the end must also be accepted.
        unsafe { thurm_subscribe(d.client, 10) };
        unsafe { thurm_unsubscribe(d.client, 10) };
        unsafe { thurm_subscribe(d.client, 10) };
        unsafe { thurm_unsubscribe(d.client, 10) };
        unsafe { thurm_subscribe(d.client, 10) };
        let _ = d.take_ops();
        d.push(Event::Attach {
            pane: 10,
            size: PaneSize {
                cols: 25,
                rows: 8,
                cell_width: 8,
                cell_height: 16,
            },
            state: b"final".to_vec(),
        });
        d.sync();
        assert_eq!(d.read_row0(10), Some((25, 8, "final".into())));
    }

    #[test]
    fn attach_clears_stale_images_before_exposing_local_pane() {
        let d = MockDaemon::start(false);
        let shared = &unsafe { client_ref(d.client) }.unwrap().shared;
        shared.images.lock().insert(
            (1, 42),
            Arc::new(ImageSlot {
                width: 1,
                height: 1,
                rgba: Arc::new(vec![1, 2, 3, 4]),
                serial: 99,
            }),
        );
        d.push(Event::Attach {
            pane: 1,
            size: PaneSize {
                cols: 20,
                rows: 5,
                cell_width: 8,
                cell_height: 16,
            },
            state: b"clean".to_vec(),
        });
        d.sync();
        assert!(shared.local_entry(1).is_some());
        assert!(shared.images.lock().get(&(1, 42)).is_none());
    }

    #[test]
    fn thurm_key_encodes_without_locking_local_pane_and_skips_legacy_release() {
        use std::os::unix::net::UnixStream;
        use thurm_proto::{Envelope, ServerMessage, codec};

        let (client_stream, mut peer) = UnixStream::pair().unwrap();
        let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
        let server = std::thread::spawn(move || {
            let hello: Envelope = codec::read_message(&mut peer).unwrap().unwrap();
            codec::write_message(
                &mut peer,
                &ServerMessage::Response {
                    id: hello.id,
                    result: Ok(Response::Hello {
                        version: thurm_proto::PROTOCOL_VERSION,
                        daemon_pid: 1,
                        restored: false,
                        build: String::new(),
                        capabilities: thurm_proto::CAPABILITIES
                            .iter()
                            .map(|c| (*c).to_owned())
                            .collect(),
                    }),
                },
            )
            .unwrap();
            while let Ok(Some(env)) = codec::read_message::<_, Envelope>(&mut peer) {
                if let Request::Input { data, .. } = env.request {
                    let _ = tx.send(data);
                }
            }
        });

        let client = new_connection(None, None, std::ptr::null_mut(), |on_ev, on_disc| {
            Client::from_stream(client_stream, "test", true, &[], on_ev, on_disc)
                .map(|c| (c, None))
                .map_err(|e| e.to_string())
        })
        .unwrap();
        let shared = &unsafe { client_ref(client) }.unwrap().shared;
        let size = PaneSize {
            cols: 40,
            rows: 10,
            cell_width: 8,
            cell_height: 16,
        };
        let entry = LocalEntry::new(LocalPane {
            term: Terminal::new(size, EngineConfig::default()),
            view: ClientView::new(),
            seq: None,
        });
        shared.locals.lock().insert(1, entry.clone());

        // Hold `entry.pane` lock across `thurm_key`: must still encode & send without deadlock!
        let _held = entry.pane.lock();
        let ev_press = thurm_key_event {
            kind: 0,
            code: 'x' as u32,
            mods: 0,
            action: 0,
            text: c"x".as_ptr(),
            shifted: 0,
            base_layout: 0,
        };
        unsafe { thurm_key(client, 1, &ev_press) };
        let got = rx.recv_timeout(std::time::Duration::from_secs(2)).unwrap();
        assert_eq!(got, b"x");

        // Legacy release event must be skipped before allocating/sending anything.
        let ev_rel = thurm_key_event {
            kind: 0,
            code: 'x' as u32,
            mods: 0,
            action: 2,
            text: std::ptr::null(),
            shifted: 0,
            base_layout: 0,
        };
        unsafe { thurm_key(client, 1, &ev_rel) };
        assert!(
            rx.recv_timeout(std::time::Duration::from_millis(50))
                .is_err()
        );

        drop(_held);
        unsafe { thurm_disconnect(client) };
        server.join().unwrap();
    }

    #[test]
    fn disconnect_cancels_pending_sync_timer_and_runs_ctx_drop() {
        use std::os::unix::net::UnixStream;
        use std::sync::atomic::AtomicUsize;
        use thurm_proto::{Envelope, ServerMessage, codec};

        let (client_stream, mut peer) = UnixStream::pair().unwrap();
        let server = std::thread::spawn(move || {
            let hello: Envelope = codec::read_message(&mut peer).unwrap().unwrap();
            codec::write_message(
                &mut peer,
                &ServerMessage::Response {
                    id: hello.id,
                    result: Ok(Response::Hello {
                        version: thurm_proto::PROTOCOL_VERSION,
                        daemon_pid: 1,
                        restored: false,
                        build: String::new(),
                        capabilities: thurm_proto::CAPABILITIES
                            .iter()
                            .map(|c| (*c).to_owned())
                            .collect(),
                    }),
                },
            )
            .unwrap();
            while codec::read_message::<_, Envelope>(&mut peer)
                .ok()
                .flatten()
                .is_some()
            {}
        });

        let drops = Arc::new(AtomicUsize::new(0));
        let raw = Arc::into_raw(drops.clone()) as *mut c_void;
        unsafe extern "C" fn on_drop(ctx: *mut c_void) {
            let counter = unsafe { Arc::from_raw(ctx as *const AtomicUsize) };
            counter.fetch_add(1, Ordering::SeqCst);
        }
        let client = new_connection(None, None, raw, |on_ev, on_disc| {
            Client::from_stream(client_stream, "test", true, &[], on_ev, on_disc)
                .map(|c| (c, None))
                .map_err(|e| e.to_string())
        })
        .unwrap();
        unsafe { thurm_client_set_ctx_drop(client, Some(on_drop)) };

        // Schedule a long sync timer (30 s) holding `c.ctx`.
        let c = unsafe { client_ref(client) }.unwrap();
        schedule_sync_flush(
            &c.shared,
            1,
            Instant::now() + std::time::Duration::from_secs(30),
            None,
            c.ctx.clone(),
        );

        // Disconnecting must cancel the 30 s timer immediately so `on_drop` runs without waiting 30 s.
        unsafe { thurm_disconnect(client) };
        let deadline = Instant::now() + std::time::Duration::from_secs(2);
        while drops.load(Ordering::SeqCst) == 0 {
            assert!(
                Instant::now() < deadline,
                "ctx_drop was blocked by uncancelled sync timer"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(drops.load(Ordering::SeqCst), 1);
        server.join().unwrap();
    }

    #[test]
    fn idle_compress_runs_after_250ms_without_blocking_pane_lock() {
        let shared = Arc::new(Shared::default());
        let size = PaneSize {
            cols: 80,
            rows: 24,
            cell_width: 10,
            cell_height: 20,
        };
        let mut term = Terminal::new(
            size,
            EngineConfig {
                scrollback: 10_000,
                ..EngineConfig::default()
            },
        );
        let mut bulk = String::new();
        for i in 0..5_000 {
            use std::fmt::Write;
            let _ = writeln!(bulk, "idle-compress-row-{i:05}\r");
        }
        term.advance(bulk.as_bytes());
        let entry = LocalEntry::new(LocalPane {
            term,
            view: ClientView::new(),
            seq: None,
        });
        shared.locals.lock().insert(1, entry.clone());
        schedule_idle_compress(&shared, 1, &entry);
        assert!(entry.compress_scheduled.load(Ordering::Acquire));

        let deadline = Instant::now() + std::time::Duration::from_secs(3);
        while entry.compress_scheduled.load(Ordering::Acquire) {
            assert!(
                Instant::now() < deadline,
                "idle compression did not complete within 3s"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    #[test]
    fn hello_json_avoids_second_wire_hello() {
        use std::ffi::{CStr, CString};
        use std::os::unix::net::UnixListener;
        use std::sync::atomic::AtomicUsize;
        use thurm_proto::{Envelope, ServerMessage, codec};

        let dir = short_socket_dir("hl");
        let sock = dir.join("s.sock");
        let ln = UnixListener::bind(&sock).unwrap();
        let hello_count = Arc::new(AtomicUsize::new(0));
        let hello_count_bg = hello_count.clone();
        let server = std::thread::spawn(move || {
            let (mut peer, _) = ln.accept().unwrap();
            while let Ok(Some(env)) = codec::read_message::<_, Envelope>(&mut peer) {
                let result = match env.request {
                    Request::Hello { .. } => {
                        hello_count_bg.fetch_add(1, Ordering::SeqCst);
                        Ok(Response::Hello {
                            version: thurm_proto::PROTOCOL_VERSION,
                            daemon_pid: 42,
                            restored: false,
                            build: "hello-build-1".into(),
                            capabilities: thurm_proto::CAPABILITIES
                                .iter()
                                .map(|c| (*c).to_owned())
                                .collect(),
                        })
                    }
                    Request::Ping => Ok(Response::Ok),
                    _ => Ok(Response::Ok),
                };
                if codec::write_message(&mut peer, &ServerMessage::Response { id: env.id, result })
                    .is_err()
                {
                    break;
                }
            }
        });

        let c_sock = CString::new(sock.to_string_lossy().as_bytes()).unwrap();
        let mut err: *mut c_char = std::ptr::null_mut();
        let client = unsafe {
            thurm_connect_socket(
                c_sock.as_ptr(),
                std::ptr::null(),
                c"ThurmTest".as_ptr(),
                None,
                None,
                std::ptr::null_mut(),
                &mut err,
            )
        };
        assert!(!client.is_null());
        assert!(err.is_null());

        let raw_json = unsafe { thurm_hello_json(client) };
        assert!(!raw_json.is_null());
        let json_str = unsafe { CStr::from_ptr(raw_json) }
            .to_str()
            .unwrap()
            .to_owned();
        unsafe { thurm_string_free(raw_json) };
        let v: serde_json::Value = serde_json::from_str(&json_str).unwrap();
        assert_eq!(v["Hello"]["build"], "hello-build-1");
        assert_eq!(v["Hello"]["daemon_pid"], 42);
        assert_eq!(hello_count.load(Ordering::SeqCst), 1);

        assert!(unsafe { thurm_hello_json(std::ptr::null_mut()) }.is_null());

        unsafe { thurm_disconnect(client) };
        server.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn remote_capabilities_includes_deflate_for_ssh_and_tailnet() {
        use std::ffi::CString;
        use std::os::unix::net::UnixListener;
        use thurm_proto::{Envelope, ServerMessage, codec};

        #[cfg(feature = "desktop")]
        {
            let caps = remote_capabilities();
            assert!(caps.contains(&thurm_proto::CAP_DEFLATE));
            assert!(caps.contains(&thurm_proto::CAP_PORT_EVENTS));
            assert!(caps.contains(&thurm_proto::CAP_PASSIVE_UI));
            assert!(caps.contains(&thurm_proto::CAP_REMOTE_EXT_UI));
            assert!(caps.contains(&thurm_proto::CAP_BROWSER));
            assert!(caps.contains(&thurm_proto::CAP_EXT_OPEN_APP));
        }
        #[cfg(not(feature = "desktop"))]
        {
            assert!(!remote_capabilities().contains(&thurm_proto::CAP_BROWSER));
            assert!(!remote_capabilities().contains(&thurm_proto::CAP_EXT_OPEN_APP));
        }

        let dir = short_socket_dir("rc");
        let sock = dir.join("ssh-like.sock");
        let ln = UnixListener::bind(&sock).unwrap();
        let (caps_tx, caps_rx) = std::sync::mpsc::channel();
        let server = std::thread::spawn(move || {
            let (mut peer, _) = ln.accept().unwrap();
            while let Ok(Some(env)) = codec::read_message::<_, Envelope>(&mut peer) {
                let result = match env.request {
                    Request::Hello { capabilities, .. } => {
                        let _ = caps_tx.send(capabilities);
                        Ok(Response::Hello {
                            version: thurm_proto::PROTOCOL_VERSION,
                            daemon_pid: 1,
                            restored: false,
                            build: String::new(),
                            capabilities: thurm_proto::CAPABILITIES
                                .iter()
                                .map(|c| (*c).to_owned())
                                .collect(),
                        })
                    }
                    _ => Ok(Response::Ok),
                };
                if codec::write_message(&mut peer, &ServerMessage::Response { id: env.id, result })
                    .is_err()
                {
                    break;
                }
            }
        });

        let c_sock = CString::new(sock.to_string_lossy().as_bytes()).unwrap();
        let client = unsafe {
            thurm_connect_socket(
                c_sock.as_ptr(),
                std::ptr::null(),
                c"ThurmTest".as_ptr(),
                None,
                None,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        assert!(!client.is_null());
        let seen = caps_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .unwrap();
        let _ = &seen;
        assert!(
            seen.iter().any(|c| c == thurm_proto::CAP_PASSIVE_UI),
            "{seen:?}"
        );
        #[cfg(feature = "desktop")]
        {
            assert!(
                seen.iter().any(|c| c == thurm_proto::CAP_DEFLATE),
                "{seen:?}"
            );
            assert!(
                seen.iter().any(|c| c == thurm_proto::CAP_DEFLATE_V2),
                "{seen:?}"
            );
            assert!(
                seen.iter().any(|c| c == thurm_proto::CAP_PORT_EVENTS),
                "{seen:?}"
            );
            assert!(
                seen.iter().any(|c| c == thurm_proto::CAP_REMOTE_EXT_UI),
                "{seen:?}"
            );
            assert!(
                seen.iter().any(|c| c == thurm_proto::CAP_BROWSER),
                "{seen:?}"
            );
            assert!(
                seen.iter().any(|c| c == thurm_proto::CAP_EXT_OPEN_APP),
                "{seen:?}"
            );
        }
        #[cfg(not(feature = "desktop"))]
        {
            assert!(
                !seen.iter().any(|c| c == thurm_proto::CAP_BROWSER),
                "{seen:?}"
            );
            assert!(
                !seen.iter().any(|c| c == thurm_proto::CAP_EXT_OPEN_APP),
                "{seen:?}"
            );
        }
        unsafe { thurm_disconnect(client) };
        server.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn connect_socket_times_out_on_stalled_hello() {
        use std::os::unix::net::UnixListener;
        use thurm_proto::{Envelope, codec};

        let dir = short_socket_dir("hs");
        let sock = dir.join("stalled.sock");
        let ln = UnixListener::bind(&sock).unwrap();
        let server = std::thread::spawn(move || {
            let (mut peer, _) = ln.accept().unwrap();
            // Read Hello and intentionally never reply until the client closes.
            let _hello: Option<Envelope> = codec::read_message(&mut peer).ok().flatten();
            let mut buf = [0u8; 1];
            let _ = std::io::Read::read(&mut peer, &mut buf);
        });

        let mut err: *mut c_char = std::ptr::null_mut();
        let started = Instant::now();
        let client = unsafe {
            connect_to(
                remote_capabilities(),
                0,
                sock.clone(),
                std::ptr::null(),
                c"ThurmTest".as_ptr(),
                None,
                None,
                std::ptr::null_mut(),
                Some(std::time::Duration::from_millis(120)),
                true,
                &mut err,
            )
        };
        assert!(client.is_null());
        assert!(!err.is_null());
        unsafe { thurm_string_free(err) };
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
        server.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn attach_chunk_reassembly_validates_order_bounds_and_cleanup() {
        let shared = Arc::new(Shared::default());
        let ctx = CallbackCtx::new(std::ptr::null_mut());
        let size = PaneSize::default();

        // 1. Valid multi-chunk attach reassembles and populates `locals`.
        handle_event(
            &shared,
            Event::AttachChunk {
                pane: 1,
                size,
                seq: 0,
                total: 2,
                data: b"hello ".to_vec(),
            },
            None,
            None,
            &ctx,
        );
        assert!(shared.locals.lock().get(&1).is_none());
        handle_event(
            &shared,
            Event::AttachChunk {
                pane: 1,
                size,
                seq: 1,
                total: 2,
                data: b"world".to_vec(),
            },
            None,
            None,
            &ctx,
        );
        let entry = shared.locals.lock().get(&1).cloned().expect("reassembled");
        assert!(
            entry
                .pane
                .lock()
                .as_ref()
                .unwrap()
                .term
                .screen_text()
                .starts_with("hello world")
        );
        assert!(shared.pending_attach_chunks.lock().is_empty());

        // 2. Out-of-order chunk is rejected and clears partial state.
        handle_event(
            &shared,
            Event::AttachChunk {
                pane: 2,
                size,
                seq: 0,
                total: 3,
                data: b"part0".to_vec(),
            },
            None,
            None,
            &ctx,
        );
        handle_event(
            &shared,
            Event::AttachChunk {
                pane: 2,
                size,
                seq: 2,
                total: 3,
                data: b"part2".to_vec(),
            },
            None,
            None,
            &ctx,
        );
        assert!(shared.pending_attach_chunks.lock().get(&2).is_none());
        assert!(shared.locals.lock().get(&2).is_none());

        // 3. total == 0 and > MAX_ATTACH_BYTES are rejected.
        handle_event(
            &shared,
            Event::AttachChunk {
                pane: 3,
                size,
                seq: 0,
                total: 0,
                data: b"bad".to_vec(),
            },
            None,
            None,
            &ctx,
        );
        assert!(shared.pending_attach_chunks.lock().get(&3).is_none());

        handle_event(
            &shared,
            Event::AttachChunk {
                pane: 4,
                size,
                seq: 0,
                total: 2,
                data: vec![0; thurm_proto::codec::MAX_ATTACH_BYTES],
            },
            None,
            None,
            &ctx,
        );
        handle_event(
            &shared,
            Event::AttachChunk {
                pane: 4,
                size,
                seq: 1,
                total: 2,
                data: vec![1],
            },
            None,
            None,
            &ctx,
        );
        assert!(shared.pending_attach_chunks.lock().get(&4).is_none());
        assert!(shared.locals.lock().get(&4).is_none());

        // 4. PaneClosed clears partial chunks.
        handle_event(
            &shared,
            Event::AttachChunk {
                pane: 5,
                size,
                seq: 0,
                total: 2,
                data: b"partial".to_vec(),
            },
            None,
            None,
            &ctx,
        );
        assert!(shared.pending_attach_chunks.lock().get(&5).is_some());
        handle_event(&shared, Event::PaneClosed { pane: 5 }, None, None, &ctx);
        assert!(shared.pending_attach_chunks.lock().get(&5).is_none());
    }

    #[derive(Debug, PartialEq, Eq)]
    enum DeltaOp {
        Sub(PaneId),
        SubSince(PaneId, u64),
        Unsub(PaneId),
        Key(PaneId),
    }

    struct DeltaClient {
        client: Option<*mut thurm_client>,
        ops: Arc<Mutex<Vec<DeltaOp>>>,
        server_writer: Arc<Mutex<std::os::unix::net::UnixStream>>,
        callbacks: Arc<MockCallbacks>,
        ctx_ptr: *mut MockCallbacks,
    }

    impl DeltaClient {
        fn connect(daemon_pid: u32, caps: Vec<String>, retention_key: Option<&str>) -> Self {
            use std::io::BufReader;
            use std::os::unix::net::UnixStream;
            use thurm_proto::{Envelope, ServerMessage, codec};

            let (client_stream, server_stream) = UnixStream::pair().unwrap();
            let ops = Arc::new(Mutex::new(Vec::<DeltaOp>::new()));
            let log = ops.clone();
            let server_writer = Arc::new(Mutex::new(server_stream.try_clone().unwrap()));
            let resp_writer = server_writer.clone();

            std::thread::spawn(move || {
                let mut r = BufReader::new(server_stream);
                while let Ok(Some(env)) = codec::read_message::<_, Envelope>(&mut r) {
                    let mut w = resp_writer.lock();
                    let resp = match env.request {
                        Request::Hello { .. } => Some(Response::Hello {
                            version: thurm_proto::PROTOCOL_VERSION,
                            daemon_pid,
                            restored: false,
                            build: String::new(),
                            capabilities: caps.clone(),
                        }),
                        Request::Subscribe { pane } => {
                            log.lock().push(DeltaOp::Sub(pane));
                            None
                        }
                        Request::SubscribeSince { pane, since_seq } => {
                            log.lock().push(DeltaOp::SubSince(pane, since_seq));
                            None
                        }
                        Request::Unsubscribe { pane } => {
                            log.lock().push(DeltaOp::Unsub(pane));
                            None
                        }
                        Request::Key { pane, .. } => {
                            log.lock().push(DeltaOp::Key(pane));
                            None
                        }
                        Request::ListPanes => Some(Response::Panes(vec![])),
                        _ => (env.id != 0).then_some(Response::Ok),
                    };
                    if let Some(result) = resp {
                        let _ = codec::write_message(
                            &mut *w,
                            &ServerMessage::Response {
                                id: env.id,
                                result: Ok(result),
                            },
                        );
                    }
                }
            });

            let callbacks = Arc::new(MockCallbacks {
                frames: Mutex::new(Vec::new()),
                disconnected: std::sync::atomic::AtomicBool::new(false),
            });
            let ctx_ptr = Arc::into_raw(callbacks.clone()) as *mut MockCallbacks;
            unsafe extern "C" fn on_event(ctx: *mut c_void, json: *const c_char) {
                let cbs = unsafe { &*(ctx as *const MockCallbacks) };
                if let Ok(s) = unsafe { CStr::from_ptr(json) }.to_str()
                    && s == "\"Disconnected\""
                {
                    cbs.disconnected.store(true, Ordering::Release);
                }
            }
            unsafe extern "C" fn on_frame(ctx: *mut c_void, pane: u64) {
                let cbs = unsafe { &*(ctx as *const MockCallbacks) };
                cbs.frames.lock().push(pane);
            }
            let client = new_connection(
                Some(on_event),
                Some(on_frame),
                ctx_ptr.cast(),
                |on_ev, on_disc| {
                    Client::from_stream(client_stream, "test", true, &[], on_ev, on_disc)
                        .map(|c| (c, None))
                        .map_err(|e| e.to_string())
                },
            )
            .unwrap();
            if let Some(key) = retention_key {
                let ck = CString::new(key).unwrap();
                unsafe { thurm_set_retention_key(client, ck.as_ptr()) };
            }
            Self {
                client: Some(client),
                ops,
                server_writer,
                callbacks,
                ctx_ptr,
            }
        }

        fn ptr(&self) -> *mut thurm_client {
            self.client.expect("client not disconnected")
        }

        fn sync(&self) {
            let out = unsafe { thurm_request(self.ptr(), c"\"ListPanes\"".as_ptr()) };
            assert!(!out.is_null());
            unsafe { thurm_string_free(out) };
            if let Some(c) = unsafe { client_ref(self.ptr()) } {
                c.shared.wait_pending_replays();
                c.shared.wait_warm_idle();
            }
        }

        fn push(&self, ev: Event) {
            use thurm_proto::{ServerMessage, codec};
            let mut w = self.server_writer.lock();
            codec::write_message(&mut *w, &ServerMessage::Event(ev)).unwrap();
        }

        fn close_server(&self) {
            let _ = self.server_writer.lock().shutdown(std::net::Shutdown::Both);
        }

        fn wait_disconnected(&self) {
            let deadline = Instant::now() + std::time::Duration::from_secs(2);
            while Instant::now() < deadline {
                if self.callbacks.disconnected.load(Ordering::Acquire) {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            panic!("timed out waiting for disconnect callback");
        }

        fn disconnect(mut self) {
            if let Some(c) = self.client.take() {
                unsafe { thurm_disconnect(c) };
                self.wait_disconnected();
            }
        }

        fn take_ops(&self) -> Vec<DeltaOp> {
            self.sync();
            std::mem::take(&mut *self.ops.lock())
        }

        fn wait_for_op(&self, expected: DeltaOp) {
            let deadline = Instant::now() + std::time::Duration::from_secs(2);
            while Instant::now() < deadline {
                if self.ops.lock().contains(&expected) {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            panic!(
                "timed out waiting for op {expected:?}; got {:?}",
                *self.ops.lock()
            );
        }

        fn read_row0(&self, pane: PaneId) -> Option<String> {
            self.read_grid_size_and_row0(pane).map(|(_, _, r)| r)
        }

        fn read_grid_size_and_row0(&self, pane: PaneId) -> Option<(u16, u16, String)> {
            let mut info = thurm_grid_info::default();
            let mut cells: *const thurm_cell = std::ptr::null();
            if !unsafe { thurm_grid_lock(self.ptr(), pane, &mut info, &mut cells) } {
                return None;
            }
            let row0: String = (0..info.cols as usize)
                .map(|c| {
                    let ch = unsafe { (*cells.add(c)).ch };
                    char::from_u32(ch).filter(|&c| c != '\0').unwrap_or(' ')
                })
                .collect::<String>()
                .trim_end()
                .to_owned();
            unsafe { thurm_grid_unlock(self.ptr(), pane) };
            Some((info.cols, info.rows, row0))
        }

        fn wait_until_grid(
            &self,
            pane: PaneId,
            pred: impl Fn(u16, u16, &str) -> bool,
        ) -> (u16, u16, String) {
            let deadline = Instant::now() + std::time::Duration::from_secs(2);
            while Instant::now() < deadline {
                self.sync();
                if let Some((cols, rows, row0)) = self.read_grid_size_and_row0(pane)
                    && pred(cols, rows, &row0)
                {
                    return (cols, rows, row0);
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            panic!(
                "timed out waiting for grid on pane {pane}; last={:?}",
                self.read_grid_size_and_row0(pane)
            );
        }
    }

    impl Drop for DeltaClient {
        fn drop(&mut self) {
            if let Some(c) = self.client.take() {
                unsafe { thurm_disconnect(c) };
                self.wait_disconnected();
            }
            unsafe { drop(Arc::from_raw(self.ctx_ptr)) };
        }
    }

    fn all_caps() -> Vec<String> {
        thurm_proto::CAPABILITIES
            .iter()
            .map(|c| (*c).to_owned())
            .collect()
    }

    #[test]
    fn delta_reconnect_replays_missed_bytes_and_handles_eof_and_happy_eyeballs() {
        let key = "test-delta-reconnect-1";
        let ck = CString::new(key).unwrap();
        unsafe { thurm_clear_retained(ck.as_ptr()) };

        let size = PaneSize {
            cols: 40,
            rows: 10,
            cell_width: 8,
            cell_height: 16,
        };
        let d1 = DeltaClient::connect(9001, all_caps(), Some(key));
        unsafe { thurm_subscribe(d1.ptr(), 1) };
        assert_eq!(d1.take_ops(), vec![DeltaOp::Sub(1)]);
        d1.push(Event::Attach {
            pane: 1,
            size,
            state: b"hello ".to_vec(),
        });
        d1.push(Event::AttachDelta {
            pane: 1,
            seq: 1000,
            data: Vec::new(),
        });
        d1.push(Event::Output {
            pane: 1,
            data: b"world".to_vec(),
        });
        d1.sync();
        assert_eq!(d1.read_row0(1).as_deref(), Some("hello world"));

        // Simulate abrupt EOF from server (on_disc stashes retained pane).
        d1.close_server();
        d1.wait_disconnected();
        drop(d1);

        // Happy-Eyeballs loser sharing the same key/pid disconnects without subscribing:
        // must NOT clobber the retained pane.
        let loser = DeltaClient::connect(9001, all_caps(), Some(key));
        loser.disconnect();

        // Winner reconnects and subscribes -> sends SubscribeSince { pane: 1, since_seq: 1005 }.
        let d2 = DeltaClient::connect(9001, all_caps(), Some(key));
        unsafe { thurm_subscribe(d2.ptr(), 1) };
        assert_eq!(d2.take_ops(), vec![DeltaOp::SubSince(1, 1005)]);

        // While delta handshake is pending (retained_pending), thurm_key falls back to Request::Key
        // rather than silently dropping input or using stale modes.
        let ev_key = thurm_key_event {
            kind: 0,
            code: 'k' as u32,
            mods: 0,
            action: 0,
            text: c"k".as_ptr(),
            shifted: 0,
            base_layout: 0,
        };
        unsafe { thurm_key(d2.ptr(), 1, &ev_key) };
        assert_eq!(d2.take_ops(), vec![DeltaOp::Key(1)]);

        // Server delivers delta up to 1011, then live Output.
        d2.push(Event::AttachDelta {
            pane: 1,
            seq: 1011,
            data: b" delta".to_vec(),
        });
        d2.push(Event::Output {
            pane: 1,
            data: b"!".to_vec(),
        });
        d2.sync();
        assert_eq!(d2.read_row0(1).as_deref(), Some("hello world delta!"));

        // Disconnect via thurm_disconnect (Drop path) and verify seq advanced to 1012.
        d2.disconnect();
        let d3 = DeltaClient::connect(9001, all_caps(), Some(key));
        unsafe { thurm_subscribe(d3.ptr(), 1) };
        assert_eq!(d3.take_ops(), vec![DeltaOp::SubSince(1, 1012)]);

        drop(d3);
        unsafe { thurm_clear_retained(ck.as_ptr()) };
    }

    #[test]
    fn delta_prewarm_resize_pending_and_attach_chunk_fallback() {
        let key = "test-delta-prewarm-2";
        let ck = CString::new(key).unwrap();
        unsafe { thurm_clear_retained(ck.as_ptr()) };

        let size = PaneSize {
            cols: 40,
            rows: 10,
            cell_width: 8,
            cell_height: 16,
        };
        let d1 = DeltaClient::connect(9002, all_caps(), Some(key));
        unsafe { thurm_subscribe(d1.ptr(), 2) };
        d1.take_ops();
        d1.push(Event::Attach {
            pane: 2,
            size,
            state: b"seed".to_vec(),
        });
        d1.push(Event::AttachDelta {
            pane: 2,
            seq: 2000,
            data: Vec::new(),
        });
        d1.sync();
        d1.disconnect();

        // Reconnect and prewarm pane 2; server sends Resized (seq 2000->2001) then AttachDelta.
        let d2 = DeltaClient::connect(9002, all_caps(), Some(key));
        unsafe { thurm_set_warm_limit(d2.ptr(), 4) };
        unsafe { thurm_prewarm_pane(d2.ptr(), 2) };
        assert_eq!(d2.take_ops(), vec![DeltaOp::SubSince(2, 2000)]);
        let big = PaneSize { cols: 60, ..size };
        d2.push(Event::Resized { pane: 2, size: big });
        d2.push(Event::AttachDelta {
            pane: 2,
            seq: 2006,
            data: b"-more".to_vec(),
        });
        let deadline = Instant::now() + std::time::Duration::from_secs(2);
        while Instant::now() < deadline {
            d2.sync();
            let in_sync = unsafe { client_ref(d2.ptr()) }
                .unwrap()
                .shared
                .local_entry(2)
                .and_then(|e| e.pane.lock().as_ref().map(|l| l.term.in_sync()))
                .unwrap_or(true);
            if !in_sync {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(d2.read_row0(2).as_deref(), Some("seed-more"));
        d2.disconnect();

        // Now test AttachChunk fallback clearing retained_pending cleanly.
        let d3 = DeltaClient::connect(9002, all_caps(), Some(key));
        unsafe { thurm_subscribe(d3.ptr(), 2) };
        assert_eq!(d3.take_ops(), vec![DeltaOp::SubSince(2, 2006)]);
        d3.push(Event::AttachChunk {
            pane: 2,
            size,
            seq: 0,
            total: 2,
            data: b"full-".to_vec(),
        });
        d3.push(Event::AttachChunk {
            pane: 2,
            size,
            seq: 1,
            total: 2,
            data: b"chunk".to_vec(),
        });
        d3.push(Event::AttachDelta {
            pane: 2,
            seq: 3000,
            data: Vec::new(),
        });
        d3.sync();
        assert_eq!(d3.read_row0(2).as_deref(), Some("full-chunk"));
        let shared = &unsafe { client_ref(d3.ptr()) }.unwrap().shared;
        assert!(shared.retained_pending.lock().is_empty());

        drop(d3);
        unsafe { thurm_clear_retained(ck.as_ptr()) };
    }

    #[test]
    fn delta_fallback_on_older_daemon_pid_change_and_seq_mismatch() {
        let key = "test-delta-fallback-3";
        let ck = CString::new(key).unwrap();
        unsafe { thurm_clear_retained(ck.as_ptr()) };

        let size = PaneSize {
            cols: 40,
            rows: 10,
            cell_width: 8,
            cell_height: 16,
        };
        let d1 = DeltaClient::connect(9003, all_caps(), Some(key));
        unsafe { thurm_subscribe(d1.ptr(), 3) };
        d1.take_ops();
        d1.push(Event::Attach {
            pane: 3,
            size,
            state: b"ok".to_vec(),
        });
        d1.push(Event::AttachDelta {
            pane: 3,
            seq: 500,
            data: Vec::new(),
        });
        d1.sync();
        d1.disconnect();

        // 1. Daemon PID changed -> ignores retained entry and sends plain Subscribe.
        let wrong_pid = DeltaClient::connect(9999, all_caps(), Some(key));
        unsafe { thurm_subscribe(wrong_pid.ptr(), 3) };
        assert_eq!(wrong_pid.take_ops(), vec![DeltaOp::Sub(3)]);
        wrong_pid.disconnect();

        // 2. Older daemon without CAP_DELTA_ATTACH -> sends plain Subscribe.
        let legacy_caps: Vec<String> = thurm_proto::CAPABILITIES
            .iter()
            .copied()
            .filter(|&c| c != thurm_proto::CAP_DELTA_ATTACH)
            .map(str::to_owned)
            .collect();
        let legacy = DeltaClient::connect(9003, legacy_caps, Some(key));
        unsafe { thurm_subscribe(legacy.ptr(), 3) };
        assert_eq!(legacy.take_ops(), vec![DeltaOp::Sub(3)]);
        legacy.disconnect();

        // 3. Adversarial seq mismatch / overflow triggers single-shot Subscribe fallback.
        let d2 = DeltaClient::connect(9004, all_caps(), Some(key));
        unsafe { thurm_subscribe(d2.ptr(), 4) };
        d2.take_ops();
        d2.push(Event::Attach {
            pane: 4,
            size,
            state: b"init".to_vec(),
        });
        d2.push(Event::AttachDelta {
            pane: 4,
            seq: u64::MAX - 1,
            data: Vec::new(),
        });
        d2.sync();
        // Send two mismatched AttachDeltas: only ONE Request::Subscribe fallback may fire.
        d2.push(Event::AttachDelta {
            pane: 4,
            seq: 123,
            data: b"bad-gap".to_vec(),
        });
        d2.push(Event::AttachDelta {
            pane: 4,
            seq: 124,
            data: b"bad-gap-2".to_vec(),
        });
        d2.wait_for_op(DeltaOp::Sub(4));
        assert_eq!(d2.take_ops(), vec![DeltaOp::Sub(4)]);

        drop(d2);
        unsafe { thurm_clear_retained(ck.as_ptr()) };
    }

    #[test]
    fn retained_panes_bound_clear_and_kitty_image_reemission() {
        let key_a = "test-retained-cap-a";
        let key_b = "test-retained-cap-b";
        let cka = CString::new(key_a).unwrap();
        let ckb = CString::new(key_b).unwrap();
        unsafe { thurm_clear_retained(cka.as_ptr()) };
        unsafe { thurm_clear_retained(ckb.as_ptr()) };

        let size = PaneSize {
            cols: 40,
            rows: 10,
            cell_width: 8,
            cell_height: 16,
        };
        let d1 = DeltaClient::connect(9005, all_caps(), Some(key_a));
        unsafe { thurm_subscribe(d1.ptr(), 1) };
        d1.take_ops();
        // Send Kitty graphics image (1x1 RGBA pixel, a=T, f=32, s=1, v=1, i=7).
        let kitty = b"\x1b_Ga=T,f=32,s=1,v=1,i=7,q=2;/wAA/w==\x1b\\".to_vec();
        let expected_seq = 700 + kitty.len() as u64;
        d1.push(Event::Attach {
            pane: 1,
            size,
            state: Vec::new(),
        });
        d1.push(Event::AttachDelta {
            pane: 1,
            seq: 700,
            data: Vec::new(),
        });
        d1.push(Event::Output {
            pane: 1,
            data: kitty,
        });
        d1.sync();
        assert!(d1.read_row0(1).is_some());
        {
            let shared = &unsafe { client_ref(d1.ptr()) }.unwrap().shared;
            assert!(!shared.images.lock().is_empty());
        }
        d1.disconnect();

        // Reconnect: ClientView was reset on stash so first snapshot re-emits Kitty image into
        // new_client.shared.images.
        let d2 = DeltaClient::connect(9005, all_caps(), Some(key_a));
        unsafe { thurm_subscribe(d2.ptr(), 1) };
        assert_eq!(d2.take_ops(), vec![DeltaOp::SubSince(1, expected_seq)]);
        d2.push(Event::AttachDelta {
            pane: 1,
            seq: expected_seq,
            data: Vec::new(),
        });
        d2.sync();
        assert!(d2.read_row0(1).is_some());
        {
            let shared = &unsafe { client_ref(d2.ptr()) }.unwrap().shared;
            assert!(
                !shared.images.lock().is_empty(),
                "retained Kitty image must re-populate new client images on reconnect"
            );
        }
        d2.disconnect();

        // Verify MAX_RETAINED_PANES cap and selective thurm_clear_retained(key).
        let db = DeltaClient::connect(9006, all_caps(), Some(key_b));
        unsafe { thurm_subscribe(db.ptr(), 99) };
        db.take_ops();
        db.push(Event::Attach {
            pane: 99,
            size,
            state: Vec::new(),
        });
        db.push(Event::AttachDelta {
            pane: 99,
            seq: 10,
            data: Vec::new(),
        });
        db.sync();
        db.disconnect();

        unsafe { thurm_clear_retained(cka.as_ptr()) };
        assert!(pop_retained(key_a, 9005, 1).is_none());
        assert!(pop_retained(key_b, 9006, 99).is_some());

        // Test prune_retained_locked on a local HashMap (never mutating the process-global map)
        // covering both oldest-retained_at MAX_RETAINED_PANES eviction and RETAIN_TTL expiry.
        let mut local_map: HashMap<RetainedKey, RetainedPane> = HashMap::new();
        let now = Instant::now();
        for i in 0..(MAX_RETAINED_PANES + 10) {
            let term = Terminal::new(size, EngineConfig::default());
            let entry = LocalEntry::new(LocalPane {
                term,
                view: ClientView::new(),
                seq: Some(1),
            });
            let offset = Duration::from_millis(((MAX_RETAINED_PANES + 10 - i) * 10) as u64);
            let retained_at = now.checked_sub(offset).unwrap_or(now);
            local_map.insert(
                ("local-cap-key".to_owned(), 9007, i as u64 + 1),
                RetainedPane { entry, retained_at },
            );
        }
        prune_retained_locked(&mut local_map);
        assert_eq!(local_map.len(), MAX_RETAINED_PANES);
        for i in 0..10 {
            assert!(
                !local_map.contains_key(&("local-cap-key".to_owned(), 9007, i as u64 + 1)),
                "oldest retained entry {i} should have been evicted"
            );
        }
        for i in 10..(MAX_RETAINED_PANES + 10) {
            assert!(
                local_map.contains_key(&("local-cap-key".to_owned(), 9007, i as u64 + 1)),
                "newer retained entry {i} should remain"
            );
        }

        // Verify RETAIN_TTL (120s) wall-clock expiration.
        local_map.clear();
        let expired_at = Instant::now()
            .checked_sub(RETAIN_TTL + Duration::from_secs(5))
            .expect("host uptime should exceed RETAIN_TTL + 5s");
        local_map.insert(
            ("local-ttl-key".to_owned(), 9008, 1),
            RetainedPane {
                entry: LocalEntry::new(LocalPane {
                    term: Terminal::new(size, EngineConfig::default()),
                    view: ClientView::new(),
                    seq: Some(1),
                }),
                retained_at: expired_at,
            },
        );
        local_map.insert(
            ("local-ttl-key".to_owned(), 9008, 2),
            RetainedPane {
                entry: LocalEntry::new(LocalPane {
                    term: Terminal::new(size, EngineConfig::default()),
                    view: ClientView::new(),
                    seq: Some(2),
                }),
                retained_at: Instant::now(),
            },
        );
        prune_retained_locked(&mut local_map);
        assert!(!local_map.contains_key(&("local-ttl-key".to_owned(), 9008, 1)));
        assert!(local_map.contains_key(&("local-ttl-key".to_owned(), 9008, 2)));
    }

    #[test]
    fn delta_resized_alone_promotes_retained_pending_and_accepts_subsequent_output() {
        let key = "test-delta-resize-only-4";
        let ck = CString::new(key).unwrap();
        unsafe { thurm_clear_retained(ck.as_ptr()) };

        let size = PaneSize {
            cols: 40,
            rows: 10,
            cell_width: 8,
            cell_height: 16,
        };
        let d1 = DeltaClient::connect(9010, all_caps(), Some(key));
        unsafe { thurm_subscribe(d1.ptr(), 10) };
        d1.take_ops();
        d1.push(Event::Attach {
            pane: 10,
            size,
            state: b"seed".to_vec(),
        });
        d1.push(Event::AttachDelta {
            pane: 10,
            seq: 500,
            data: Vec::new(),
        });
        d1.sync();
        assert_eq!(
            d1.read_grid_size_and_row0(10),
            Some((40, 10, "seed".into()))
        );
        d1.disconnect();

        // Reconnect and send Event::Resized ALONE (no trailing Event::AttachDelta).
        let d2 = DeltaClient::connect(9010, all_caps(), Some(key));
        unsafe { thurm_subscribe(d2.ptr(), 10) };
        assert_eq!(d2.take_ops(), vec![DeltaOp::SubSince(10, 500)]);
        let big = PaneSize {
            cols: 100,
            rows: 30,
            ..size
        };
        d2.push(Event::Resized {
            pane: 10,
            size: big,
        });
        let (cols, rows, row0) =
            d2.wait_until_grid(10, |c, r, text| c == 100 && r == 30 && text == "seed");
        assert_eq!((cols, rows, row0.as_str()), (100, 30, "seed"));
        {
            let shared = &unsafe { client_ref(d2.ptr()) }.unwrap().shared;
            assert!(shared.retained_pending.lock().is_empty());
        }

        // Subsequent live Event::Output must update the promoted local terminal cleanly.
        d2.push(Event::Output {
            pane: 10,
            data: b"-live".to_vec(),
        });
        d2.sync();
        assert_eq!(
            d2.read_grid_size_and_row0(10),
            Some((100, 30, "seed-live".into()))
        );

        // Next reconnect must see seq = 500 + 1 (resize) + 5 ("-live") = 506.
        d2.disconnect();
        let d3 = DeltaClient::connect(9010, all_caps(), Some(key));
        unsafe { thurm_subscribe(d3.ptr(), 10) };
        assert_eq!(d3.take_ops(), vec![DeltaOp::SubSince(10, 506)]);

        drop(d3);
        unsafe { thurm_clear_retained(ck.as_ptr()) };
    }

    #[test]
    fn delta_resized_followed_by_empty_anchor_is_idempotent_and_overflow_falls_back() {
        let key = "test-delta-resize-anchor-5";
        let ck = CString::new(key).unwrap();
        unsafe { thurm_clear_retained(ck.as_ptr()) };

        let size = PaneSize {
            cols: 40,
            rows: 10,
            cell_width: 8,
            cell_height: 16,
        };
        let d1 = DeltaClient::connect(9011, all_caps(), Some(key));
        unsafe { thurm_subscribe(d1.ptr(), 12) };
        d1.take_ops();
        d1.push(Event::Attach {
            pane: 12,
            size,
            state: b"base".to_vec(),
        });
        d1.push(Event::AttachDelta {
            pane: 12,
            seq: 900,
            data: Vec::new(),
        });
        d1.sync();
        d1.disconnect();

        // 1. Event::Resized promotes retained_pending; trailing empty anchor AttachDelta at
        // seq = 901 must be an idempotent no-op (no fallback Subscribe, no extra frame).
        let d2 = DeltaClient::connect(9011, all_caps(), Some(key));
        unsafe { thurm_subscribe(d2.ptr(), 12) };
        assert_eq!(d2.take_ops(), vec![DeltaOp::SubSince(12, 900)]);
        d2.callbacks.frames.lock().clear();

        let big = PaneSize {
            cols: 100,
            rows: 30,
            ..size
        };
        d2.push(Event::Resized {
            pane: 12,
            size: big,
        });
        d2.wait_until_grid(12, |c, r, text| c == 100 && r == 30 && text == "base");
        let frame_deadline = Instant::now() + std::time::Duration::from_secs(2);
        while d2.callbacks.frames.lock().is_empty() && Instant::now() < frame_deadline {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let frames_after_resize = d2.callbacks.frames.lock().len();
        assert_eq!(frames_after_resize, 1);

        d2.push(Event::AttachDelta {
            pane: 12,
            seq: 901,
            data: Vec::new(),
        });
        d2.sync();
        assert_eq!(d2.take_ops(), Vec::new());
        assert_eq!(
            d2.callbacks.frames.lock().len(),
            frames_after_resize,
            "trailing empty anchor after Resized must not trigger redundant frame callback"
        );

        d2.push(Event::Output {
            pane: 12,
            data: b"!".to_vec(),
        });
        d2.sync();
        assert_eq!(
            d2.read_grid_size_and_row0(12),
            Some((100, 30, "base!".into()))
        );
        d2.disconnect();

        // 2. Overflow on Event::Resized in retained_pending triggers single-shot Subscribe fallback.
        let d3 = DeltaClient::connect(9011, all_caps(), Some(key));
        unsafe { thurm_subscribe(d3.ptr(), 13) };
        d3.take_ops();
        d3.push(Event::Attach {
            pane: 13,
            size,
            state: b"edge".to_vec(),
        });
        d3.push(Event::AttachDelta {
            pane: 13,
            seq: u64::MAX,
            data: Vec::new(),
        });
        d3.sync();
        d3.disconnect();

        let d4 = DeltaClient::connect(9011, all_caps(), Some(key));
        unsafe { thurm_subscribe(d4.ptr(), 13) };
        assert_eq!(d4.take_ops(), vec![DeltaOp::SubSince(13, u64::MAX)]);
        d4.push(Event::Resized {
            pane: 13,
            size: big,
        });
        d4.wait_for_op(DeltaOp::Sub(13));
        assert_eq!(d4.take_ops(), vec![DeltaOp::Sub(13)]);
        {
            let shared = &unsafe { client_ref(d4.ptr()) }.unwrap().shared;
            assert!(shared.retained_pending.lock().is_empty());
        }

        drop(d4);
        unsafe { thurm_clear_retained(ck.as_ptr()) };
    }

    #[test]
    fn delta_subscribe_after_disconnect_preserves_retained_pane() {
        let key = "test-delta-restash-6";
        let ck = CString::new(key).unwrap();
        unsafe { thurm_clear_retained(ck.as_ptr()) };

        let size = PaneSize {
            cols: 40,
            rows: 10,
            cell_width: 8,
            cell_height: 16,
        };
        let d1 = DeltaClient::connect(9012, all_caps(), Some(key));
        unsafe { thurm_subscribe(d1.ptr(), 11) };
        d1.take_ops();
        d1.push(Event::Attach {
            pane: 11,
            size,
            state: b"keep-me".to_vec(),
        });
        d1.push(Event::AttachDelta {
            pane: 11,
            seq: 800,
            data: Vec::new(),
        });
        d1.sync();
        d1.disconnect();

        // Simulate client disconnecting right before UI invokes thurm_subscribe.
        let d2 = DeltaClient::connect(9012, all_caps(), Some(key));
        d2.close_server();
        d2.wait_disconnected();
        unsafe { thurm_subscribe(d2.ptr(), 11) };
        drop(d2);

        // Next connection must still find the retained pane and send SubscribeSince.
        let d3 = DeltaClient::connect(9012, all_caps(), Some(key));
        unsafe { thurm_subscribe(d3.ptr(), 11) };
        assert_eq!(d3.take_ops(), vec![DeltaOp::SubSince(11, 800)]);

        drop(d3);
        unsafe { thurm_clear_retained(ck.as_ptr()) };
    }

    #[test]
    fn paste_is_safe_checks_newlines_escapes_nuls_and_pointers() {
        unsafe {
            assert!(thurm_paste_is_safe(std::ptr::null(), 0));
            assert!(!thurm_paste_is_safe(std::ptr::null(), 1));
            for safe in [&b"ls -la"[..], "héllo 🚀".as_bytes(), b"\x1b[200~ok"] {
                assert!(thurm_paste_is_safe(safe.as_ptr(), safe.len()));
            }
            for unsafe_bytes in [
                &b"a\nb"[..],
                b"a\rb",
                b"a\x1b[201~b",
                b"ok\0\nb",
                b"ok\0\x1b[201~",
                b"\xff\xfe",
            ] {
                assert!(
                    !thurm_paste_is_safe(unsafe_bytes.as_ptr(), unsafe_bytes.len()),
                    "expected unsafe for {unsafe_bytes:?}"
                );
            }
        }
    }

    #[test]
    fn local_request_copy_selection_does_not_fire_frame() {
        let d = DeltaClient::connect(9013, all_caps(), None);
        let pane = 41;
        unsafe { thurm_subscribe(d.ptr(), pane) };
        d.push(Event::Attach {
            pane,
            size: PaneSize {
                cols: 40,
                rows: 10,
                cell_width: 8,
                cell_height: 16,
            },
            state: b"hello world".to_vec(),
        });
        d.sync();
        d.callbacks.frames.lock().clear();

        let inner = unsafe { client_ref(d.ptr()) }.unwrap();
        // Selection fires a frame.
        assert!(matches!(
            inner.local_request(Request::Selection {
                pane,
                op: thurm_proto::SelectionOp::SelectAll,
            }),
            Ok(Response::Ok)
        ));
        assert_eq!(d.callbacks.frames.lock().len(), 1);

        // CopySelection is read-only and must not fire a frame.
        assert!(matches!(
            inner.local_request(Request::CopySelection { pane }),
            Ok(Response::Text(ref t)) if t.trim_end() == "hello world"
        ));
        assert_eq!(d.callbacks.frames.lock().len(), 1);

        drop(d);
    }

    #[test]
    fn clipboard_answer_sends_through_bounded_pool() {
        use std::os::unix::net::UnixStream;
        use thurm_proto::{Envelope, ServerMessage, codec};

        let (client_stream, mut peer) = UnixStream::pair().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let server = std::thread::spawn(move || {
            let hello: Envelope = codec::read_message(&mut peer).unwrap().unwrap();
            codec::write_message(
                &mut peer,
                &ServerMessage::Response {
                    id: hello.id,
                    result: Ok(Response::Hello {
                        version: thurm_proto::PROTOCOL_VERSION,
                        daemon_pid: 1,
                        restored: false,
                        build: String::new(),
                        capabilities: thurm_proto::CAPABILITIES
                            .iter()
                            .map(|c| (*c).to_owned())
                            .collect(),
                    }),
                },
            )
            .unwrap();
            let env: Envelope = codec::read_message(&mut peer).unwrap().unwrap();
            let _ = tx.send(env.request);
        });
        let client = new_connection(None, None, std::ptr::null_mut(), |on_ev, on_disc| {
            Client::from_stream(client_stream, "test", true, &[], on_ev, on_disc)
                .map(|c| (c, None))
                .map_err(|e| e.to_string())
        })
        .unwrap();
        let data = b"clip-payload";
        unsafe { thurm_clipboard_answer(client, 77, data.as_ptr(), data.len()) };
        let req = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(matches!(
            req,
            Request::ClipboardAnswer { id: 77, data: Some(ref d) } if d == b"clip-payload"
        ));
        unsafe { thurm_disconnect(client) };
        server.join().unwrap();
    }

    #[test]
    fn mouse_copy_on_select_emits_clipboard_store_once() {
        use std::os::unix::net::UnixStream;
        use thurm_proto::{Envelope, ServerMessage, codec};

        let (client_stream, mut peer) = UnixStream::pair().unwrap();
        let server = std::thread::spawn(move || {
            let hello: Envelope = codec::read_message(&mut peer).unwrap().unwrap();
            codec::write_message(
                &mut peer,
                &ServerMessage::Response {
                    id: hello.id,
                    result: Ok(Response::Hello {
                        version: thurm_proto::PROTOCOL_VERSION,
                        daemon_pid: 1,
                        restored: false,
                        build: String::new(),
                        capabilities: thurm_proto::CAPABILITIES
                            .iter()
                            .map(|c| (*c).to_owned())
                            .collect(),
                    }),
                },
            )
            .unwrap();
            while let Ok(Some(env)) = codec::read_message::<_, Envelope>(&mut peer) {
                if let Request::Subscribe { pane } = env.request {
                    let attach = Event::Attach {
                        pane,
                        size: PaneSize {
                            cols: 40,
                            rows: 10,
                            cell_width: 8,
                            cell_height: 16,
                        },
                        state: b"hello world".to_vec(),
                    };
                    codec::write_message(&mut peer, &ServerMessage::Event(attach)).unwrap();
                } else if env.id != 0 {
                    let _ = codec::write_message(
                        &mut peer,
                        &ServerMessage::Response {
                            id: env.id,
                            result: Ok(Response::Ok),
                        },
                    );
                }
            }
        });

        let events: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let ctx_ptr = Arc::into_raw(events.clone()) as *mut Mutex<Vec<String>>;
        unsafe extern "C" fn on_event(ctx: *mut c_void, json: *const c_char) {
            let events = unsafe { &*(ctx as *const Mutex<Vec<String>>) };
            if let Ok(s) = unsafe { CStr::from_ptr(json) }.to_str() {
                events.lock().push(s.to_owned());
            }
        }
        let client = new_connection(Some(on_event), None, ctx_ptr.cast(), |on_ev, on_disc| {
            Client::from_stream(client_stream, "test", true, &[], on_ev, on_disc)
                .map(|c| (c, None))
                .map_err(|e| e.to_string())
        })
        .unwrap();
        let inner = unsafe { client_ref(client) }.unwrap();
        inner.shared.engine.lock().cfg.terminal.copy_on_select = true;

        unsafe { thurm_subscribe(client, 1) };
        let req = unsafe { thurm_request(client, c"\"ListPanes\"".as_ptr()) };
        unsafe { thurm_string_free(req) };
        events.lock().clear();

        unsafe {
            let press = thurm_mouse_event {
                kind: 0,
                button: 0,
                mods: 0,
                clicks: 1,
                col: 0,
                row: 0,
                right_half: false,
                x: 0,
                y: 0,
            };
            let drag = thurm_mouse_event {
                kind: 2,
                col: 4,
                right_half: true,
                ..press
            };
            let release = thurm_mouse_event { kind: 1, ..drag };
            thurm_mouse(client, 1, &press);
            thurm_mouse(client, 1, &drag);
            thurm_mouse(client, 1, &release);
        }

        let stores: Vec<serde_json::Value> = events
            .lock()
            .iter()
            .filter_map(|s| serde_json::from_str::<serde_json::Value>(s).ok())
            .filter(|v| v.get("ClipboardStore").is_some())
            .collect();
        assert_eq!(stores.len(), 1, "{stores:?}");
        assert_eq!(stores[0]["ClipboardStore"]["text"], "hello");
        assert_eq!(stores[0]["ClipboardStore"]["user"], true);

        unsafe { thurm_disconnect(client) };
        drop(unsafe { Arc::from_raw(ctx_ptr) });
        server.join().unwrap();
    }

    #[test]
    fn bounded_pool_rejects_excess_without_running_or_leaking() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let pool: &'static BoundedPool = Box::leak(Box::new(BoundedPool::new("test-qfull", 1, 2)));
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::sync_channel::<()>(0);
        let ran = Arc::new(AtomicUsize::new(0));

        // Job 1 starts immediately on the single worker and blocks until `release_tx` sends.
        let ran1 = ran.clone();
        pool.try_submit(move || {
            let _ = entered_tx.send(());
            let _ = release_rx.recv();
            ran1.fetch_add(1, Ordering::AcqRel);
        })
        .unwrap();
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        // Fill `max_queue = 2`.
        for _ in 0..2 {
            let ran_i = ran.clone();
            pool.try_submit(move || {
                ran_i.fetch_add(1, Ordering::AcqRel);
            })
            .unwrap();
        }

        // Excess submission must be rejected without running its closure.
        let ran_excess = ran.clone();
        let err = pool
            .try_submit(move || {
                ran_excess.fetch_add(100, Ordering::AcqRel);
            })
            .unwrap_err();
        assert!(err.contains("too many pending"), "unexpected err: {err}");

        release_tx.send(()).unwrap();

        // Wait until all 3 accepted jobs have completed and the worker becomes idle.
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while ran.load(Ordering::Acquire) < 3 {
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for queued jobs: ran={}",
                ran.load(Ordering::Acquire)
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(ran.load(Ordering::Acquire), 3);
        assert_eq!(pool.state.lock().queue.len(), 0);
    }

    #[test]
    fn bounded_pool_spawn_failure_never_pushes_or_double_runs_jobs() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let pool: &'static BoundedPool =
            Box::leak(Box::new(BoundedPool::new("test-spawn-fail", 2, 4)));
        let ran = Arc::new(AtomicUsize::new(0));

        // Case 1: spawn fails with 0 active workers -> Err, job is never queued or executed.
        let ran_fail = ran.clone();
        let err = pool
            .try_submit_with(
                move || {
                    ran_fail.fetch_add(1, Ordering::AcqRel);
                },
                || Err(std::io::Error::from(std::io::ErrorKind::WouldBlock)),
            )
            .unwrap_err();
        assert!(
            err.contains("cannot start worker thread"),
            "unexpected err: {err}"
        );
        {
            let st = pool.state.lock();
            assert_eq!(st.workers, 0);
            assert!(st.queue.is_empty());
        }
        assert_eq!(ran.load(Ordering::Acquire), 0);

        // Case 2: one active worker exists and is busy (`idle == 0`, `workers == 1 < max_workers`).
        // A failing spawn for the second job must STILL queue the job and return Ok(()) so the
        // existing worker runs it exactly once without losing or double-running anything.
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::sync_channel::<()>(0);
        let ran1 = ran.clone();
        pool.try_submit(move || {
            let _ = entered_tx.send(());
            let _ = release_rx.recv();
            ran1.fetch_add(1, Ordering::AcqRel);
        })
        .unwrap();
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        let ran2 = ran.clone();
        pool.try_submit_with(
            move || {
                ran2.fetch_add(10, Ordering::AcqRel);
            },
            || Err(std::io::Error::from(std::io::ErrorKind::WouldBlock)),
        )
        .unwrap();

        release_tx.send(()).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while ran.load(Ordering::Acquire) < 11 {
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for existing worker to drain job: ran={}",
                ran.load(Ordering::Acquire)
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(ran.load(Ordering::Acquire), 11);
        assert!(pool.state.lock().queue.is_empty());
    }

    #[test]
    fn bounded_pool_concurrent_submissions_execute_every_accepted_job_once() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let pool: &'static BoundedPool =
            Box::leak(Box::new(BoundedPool::new("test-concurrent", 4, 32)));
        let accepted = Arc::new(AtomicUsize::new(0));
        let executed = Arc::new(AtomicUsize::new(0));

        let mut handles = Vec::new();
        for _ in 0..8 {
            let pool_ref = pool;
            let acc = accepted.clone();
            let exe = executed.clone();
            handles.push(std::thread::spawn(move || {
                for _ in 0..16 {
                    let exe_job = exe.clone();
                    if pool_ref
                        .try_submit(move || {
                            exe_job.fetch_add(1, Ordering::AcqRel);
                        })
                        .is_ok()
                    {
                        acc.fetch_add(1, Ordering::AcqRel);
                    }
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }

        let total_accepted = accepted.load(Ordering::Acquire);
        assert!(total_accepted > 0);
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while executed.load(Ordering::Acquire) < total_accepted {
            assert!(
                std::time::Instant::now() < deadline,
                "executed {} < accepted {}",
                executed.load(Ordering::Acquire),
                total_accepted
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(executed.load(Ordering::Acquire), total_accepted);
        assert!(pool.state.lock().queue.is_empty());
    }

    #[test]
    fn clipboard_read_chunk_async_streams_raw_bytes_and_propagates_errors() {
        use std::os::unix::net::UnixStream;
        use thurm_proto::{Envelope, PROTOCOL_VERSION, ServerMessage, codec};

        #[derive(Debug)]
        enum ChunkOutcome {
            Ok {
                data: Vec<u8>,
                eof: bool,
                non_null_ptr: bool,
            },
            Err(String),
        }

        unsafe extern "C" fn on_chunk(
            ctx: *mut c_void,
            data: *const u8,
            len: usize,
            eof: bool,
            err: *const c_char,
        ) {
            let tx = unsafe { Box::from_raw(ctx as *mut std::sync::mpsc::Sender<ChunkOutcome>) };
            let out = if !err.is_null() {
                assert!(data.is_null());
                assert_eq!(len, 0);
                let msg = unsafe { CStr::from_ptr(err) }
                    .to_string_lossy()
                    .into_owned();
                ChunkOutcome::Err(msg)
            } else {
                let non_null_ptr = !data.is_null();
                let bytes = if len == 0 {
                    Vec::new()
                } else {
                    unsafe { std::slice::from_raw_parts(data, len) }.to_vec()
                };
                ChunkOutcome::Ok {
                    data: bytes,
                    eof,
                    non_null_ptr,
                }
            };
            let _ = tx.send(out);
        }

        let call_chunk =
            |client: *mut thurm_client, pane: u64, id: u64, offset: u64, max_bytes: u32| {
                let (tx, rx) = std::sync::mpsc::channel();
                let ctx = Box::into_raw(Box::new(tx)) as *mut c_void;
                unsafe {
                    thurm_clipboard_read_chunk_async(
                        client,
                        pane,
                        id,
                        offset,
                        max_bytes,
                        Some(on_chunk),
                        ctx,
                    );
                }
                rx.recv_timeout(Duration::from_secs(5)).unwrap()
            };

        // 1. Disconnected client returns synchronous error.
        let err = call_chunk(std::ptr::null_mut(), 1, 1, 0, 0);
        assert!(matches!(err, ChunkOutcome::Err(ref s) if s.contains("not connected")));

        // 2. Client missing CAP_CLIP_SPOOL fails immediately.
        let (c_nocap, mut s_nocap) = UnixStream::pair().unwrap();
        let srv_nocap = std::thread::spawn(move || {
            let hello: Envelope = codec::read_message(&mut s_nocap).unwrap().unwrap();
            codec::write_message(
                &mut s_nocap,
                &ServerMessage::Response {
                    id: hello.id,
                    result: Ok(Response::Hello {
                        version: PROTOCOL_VERSION,
                        daemon_pid: 1,
                        restored: false,
                        build: "test".into(),
                        capabilities: vec![thurm_proto::CAP_ACTIVE_SIZE.into()],
                    }),
                },
            )
            .unwrap();
            let _ = codec::read_message::<_, Envelope>(&mut s_nocap);
        });
        let nocap_client = new_connection(None, None, std::ptr::null_mut(), |on_ev, on_disc| {
            Client::from_stream(c_nocap, "test", true, &[], on_ev, on_disc)
                .map(|c| (c, None))
                .map_err(|e| e.to_string())
        })
        .unwrap();
        let err = call_chunk(nocap_client, 1, 1, 0, 0);
        assert!(matches!(err, ChunkOutcome::Err(ref s) if s.contains("clip-spool")));
        unsafe { thurm_disconnect(nocap_client) };
        srv_nocap.join().unwrap();

        // 3. Mock server with CAP_CLIP_SPOOL: multi-chunk raw bytes + empty EOF + error.
        let payload = b"hello-\xF0\x9F\x9A\x80-spool".to_vec();
        let payload_srv = payload.clone();
        let (c_stream, mut s_stream) = UnixStream::pair().unwrap();
        let srv = std::thread::spawn(move || {
            while let Ok(Some(env)) = codec::read_message::<_, Envelope>(&mut s_stream) {
                let result = match env.request {
                    Request::Hello { .. } => Ok(Response::Hello {
                        version: thurm_proto::PROTOCOL_VERSION,
                        daemon_pid: 1,
                        restored: false,
                        build: "test".into(),
                        capabilities: vec![
                            thurm_proto::CAP_ACTIVE_SIZE.into(),
                            thurm_proto::CAP_CLIP_SPOOL.into(),
                        ],
                    }),
                    Request::ClipboardReadChunk {
                        pane: 7,
                        id: 5,
                        offset,
                        max_bytes,
                    } => {
                        let start = offset as usize;
                        if start > payload_srv.len() {
                            Err("clipboard offset out of range".into())
                        } else {
                            let end = start
                                .saturating_add(max_bytes as usize)
                                .min(payload_srv.len());
                            Ok(Response::ClipboardChunk {
                                data: payload_srv[start..end].to_vec(),
                                eof: end == payload_srv.len(),
                            })
                        }
                    }
                    Request::ClipboardReadChunk { .. } => {
                        Err("clipboard blob expired or unavailable".into())
                    }
                    _ => Ok(Response::Ok),
                };
                codec::write_message(
                    &mut s_stream,
                    &ServerMessage::Response { id: env.id, result },
                )
                .unwrap();
            }
        });
        let client = new_connection(None, None, std::ptr::null_mut(), |on_ev, on_disc| {
            Client::from_stream(
                c_stream,
                "test",
                true,
                &[thurm_proto::CAP_CLIP_SPOOL],
                on_ev,
                on_disc,
            )
            .map(|c| (c, None))
            .map_err(|e| e.to_string())
        })
        .unwrap();

        let mut reassembled = Vec::new();
        let mut offset = 0u64;
        loop {
            match call_chunk(client, 7, 5, offset, 5) {
                ChunkOutcome::Ok {
                    data,
                    eof,
                    non_null_ptr,
                } => {
                    assert!(non_null_ptr);
                    offset += data.len() as u64;
                    reassembled.extend_from_slice(&data);
                    if eof {
                        break;
                    }
                }
                ChunkOutcome::Err(e) => panic!("unexpected chunk error: {e}"),
            }
        }
        assert_eq!(reassembled, payload);

        // Empty EOF slice still passes non-NULL data pointer when err == NULL.
        match call_chunk(client, 7, 5, payload.len() as u64, 0) {
            ChunkOutcome::Ok {
                data,
                eof,
                non_null_ptr,
            } => {
                assert!(non_null_ptr);
                assert!(data.is_empty());
                assert!(eof);
            }
            ChunkOutcome::Err(e) => panic!("unexpected empty eof error: {e}"),
        }

        // Expired/missing blob propagates daemon error.
        let expired = call_chunk(client, 7, 999, 0, 0);
        assert!(matches!(expired, ChunkOutcome::Err(ref s) if s.contains("expired")));

        unsafe { thurm_disconnect(client) };
        srv.join().unwrap();
    }

    #[test]
    fn subscribe_error_clears_subscribed_and_allows_recovery() {
        use std::io::BufReader;
        use std::os::unix::net::UnixStream;
        use thurm_proto::{Envelope, ServerMessage, codec};

        let (client_stream, server_stream) = UnixStream::pair().unwrap();
        let allow_panes = Arc::new(AtomicBool::new(false));
        let allow_srv = allow_panes.clone();
        let writer = Arc::new(Mutex::new(server_stream.try_clone().unwrap()));
        let writer_srv = writer.clone();
        let server = std::thread::spawn(move || {
            let mut r = BufReader::new(server_stream);
            while let Ok(Some(env)) = codec::read_message::<_, Envelope>(&mut r) {
                let mut w = writer_srv.lock();
                let resp = match env.request {
                    Request::Hello { .. } => Ok(Response::Hello {
                        version: thurm_proto::PROTOCOL_VERSION,
                        daemon_pid: 1,
                        restored: false,
                        build: String::new(),
                        capabilities: thurm_proto::CAPABILITIES
                            .iter()
                            .map(|c| (*c).to_owned())
                            .collect(),
                    }),
                    Request::Subscribe { pane } => {
                        if allow_srv.load(Ordering::Acquire) {
                            let attach = Event::Attach {
                                pane,
                                size: PaneSize {
                                    cols: 40,
                                    rows: 10,
                                    cell_width: 8,
                                    cell_height: 16,
                                },
                                state: format!("recovered-{pane}").into_bytes(),
                            };
                            let _ = codec::write_message(&mut *w, &ServerMessage::Event(attach));
                            Ok(Response::Ok)
                        } else {
                            Err(format!("no such pane: {pane}"))
                        }
                    }
                    _ => Ok(Response::Ok),
                };
                if env.id != 0 {
                    let _ = codec::write_message(
                        &mut *w,
                        &ServerMessage::Response {
                            id: env.id,
                            result: resp,
                        },
                    );
                }
            }
        });

        let callbacks = Arc::new(MockCallbacks {
            frames: Mutex::new(Vec::new()),
            disconnected: std::sync::atomic::AtomicBool::new(false),
        });
        let ctx_ptr = Arc::into_raw(callbacks.clone()) as *mut MockCallbacks;
        unsafe extern "C" fn on_event(ctx: *mut c_void, json: *const c_char) {
            let cbs = unsafe { &*(ctx as *const MockCallbacks) };
            if let Ok(s) = unsafe { CStr::from_ptr(json) }.to_str()
                && s == "\"Disconnected\""
            {
                cbs.disconnected.store(true, Ordering::Release);
            }
        }
        unsafe extern "C" fn on_frame(ctx: *mut c_void, pane: u64) {
            let cbs = unsafe { &*(ctx as *const MockCallbacks) };
            cbs.frames.lock().push(pane);
        }
        let client = new_connection(
            Some(on_event),
            Some(on_frame),
            ctx_ptr.cast(),
            |on_ev, on_disc| {
                Client::from_stream(client_stream, "test", true, &[], on_ev, on_disc)
                    .map(|c| (c, None))
                    .map_err(|e| e.to_string())
            },
        )
        .unwrap();

        unsafe { thurm_set_warm_limit(client, 4) };
        unsafe { thurm_subscribe(client, 77) };
        unsafe { thurm_prewarm_pane(client, 78) };

        let out = unsafe { thurm_request(client, c"\"ListPanes\"".as_ptr()) };
        assert!(!out.is_null());
        unsafe { thurm_string_free(out) };

        let shared = &unsafe { client_ref(client) }.unwrap().shared;
        {
            let subs = shared.subs.lock();
            assert!(!subs.subscribed.contains(&77));
            assert!(!subs.subscribed.contains(&78));
            assert!(!subs.pending_attach.contains(&77));
            assert!(!subs.pending_attach.contains(&78));
        }

        // Unsubscribe the failed active view (77), enable pane creation, and re-subscribe both.
        unsafe { thurm_unsubscribe(client, 77) };
        allow_panes.store(true, Ordering::Release);
        unsafe { thurm_subscribe(client, 77) };
        unsafe { thurm_prewarm_pane(client, 78) };

        let out = unsafe { thurm_request(client, c"\"ListPanes\"".as_ptr()) };
        assert!(!out.is_null());
        unsafe { thurm_string_free(out) };
        shared.wait_pending_replays();

        assert!(shared.local_entry(77).is_some());
        assert!(shared.local_entry(78).is_some());

        unsafe { thurm_disconnect(client) };
        let deadline = Instant::now() + std::time::Duration::from_secs(2);
        while !callbacks.disconnected.load(Ordering::Acquire) && Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        unsafe { drop(Arc::from_raw(ctx_ptr)) };
        server.join().unwrap();
    }

    #[test]
    fn bad_attach_chunk_does_not_leave_subscribed_stuck() {
        let d = MockDaemon::start(false);
        unsafe { thurm_set_warm_limit(d.client, 4) };
        unsafe { thurm_prewarm_pane(d.client, 55) };
        assert_eq!(d.take_ops(), vec![SubOp::Sub(55)]);

        // Invalid chunk (total == 0) must clear pending_attach and subscribed for inactive pane.
        d.push(Event::AttachChunk {
            pane: 55,
            size: PaneSize::default(),
            seq: 0,
            total: 0,
            data: b"corrupt".to_vec(),
        });
        d.sync();
        {
            let subs = unsafe { client_ref(d.client) }.unwrap().shared.subs.lock();
            assert!(!subs.subscribed.contains(&55));
            assert!(!subs.pending_attach.contains(&55));
        }

        // Subsequent subscribe recovers cleanly and sends Subscribe again.
        unsafe { thurm_subscribe(d.client, 55) };
        assert_eq!(d.take_ops(), vec![SubOp::Sub(55)]);
    }

    #[test]
    fn large_attach_replay_runs_off_reader_thread_and_preserves_trailing_output_and_delta_order() {
        let key = "test-worker-replay-order";
        let ck = CString::new(key).unwrap();
        unsafe { thurm_clear_retained(ck.as_ptr()) };

        let size = PaneSize {
            cols: 40,
            rows: 10,
            cell_width: 8,
            cell_height: 16,
        };
        let d = DeltaClient::connect(9100, all_caps(), Some(key));
        unsafe { thurm_subscribe(d.ptr(), 3) };
        assert_eq!(d.take_ops(), vec![DeltaOp::Sub(3)]);

        // Exceeds INLINE_ATTACH_MAX (4 KiB) so replay executes on AttachReplayWorker.
        let mut large_state = vec![b' '; 8 * 1024];
        large_state[..5].copy_from_slice(b"seed-");
        d.push(Event::Attach {
            pane: 3,
            size,
            state: large_state,
        });
        // Trailing AttachDelta anchor, Resized, and Output arrive immediately on reader thread
        // while worker replays the large state.
        d.push(Event::AttachDelta {
            pane: 3,
            seq: 100,
            data: Vec::new(),
        });
        d.push(Event::Resized {
            pane: 3,
            size: PaneSize { cols: 60, ..size },
        });
        let trailing = b"\x1b[H\x1b[2Ktrailing-live";
        d.push(Event::Output {
            pane: 3,
            data: trailing.to_vec(),
        });
        let deadline = Instant::now() + std::time::Duration::from_secs(2);
        while Instant::now() < deadline {
            d.sync();
            let in_sync = unsafe { client_ref(d.ptr()) }
                .unwrap()
                .shared
                .local_entry(3)
                .and_then(|e| e.pane.lock().as_ref().map(|l| l.term.in_sync()))
                .unwrap_or(true);
            if !in_sync {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }

        // Must NOT trigger spurious subscribe fallback during worker replay.
        assert_eq!(d.take_ops(), Vec::<DeltaOp>::new());
        assert_eq!(d.read_row0(3).as_deref(), Some("trailing-live"));
        let entry = unsafe { client_ref(d.ptr()) }
            .unwrap()
            .shared
            .local_entry(3)
            .unwrap();
        let guard = entry.pane.lock();
        let local = guard.as_ref().unwrap();
        assert_eq!(local.term.size().cols, 60);
        // 100 (anchor) + 1 (Resized) + trailing.len().
        assert_eq!(local.seq, Some(100 + 1 + trailing.len() as u64));
        drop(guard);

        d.disconnect();
        unsafe { thurm_clear_retained(ck.as_ptr()) };
    }

    #[test]
    fn newer_attach_supersedes_in_flight_worker_replay() {
        let d = MockDaemon::start(false);
        unsafe { thurm_subscribe(d.client, 14) };
        let _ = d.take_ops();

        let size = PaneSize {
            cols: 40,
            rows: 10,
            cell_width: 8,
            cell_height: 16,
        };
        let mut big_old = vec![b' '; 16 * 1024];
        big_old[..3].copy_from_slice(b"old");
        d.push(Event::Attach {
            pane: 14,
            size,
            state: big_old,
        });
        d.push(Event::Attach {
            pane: 14,
            size,
            state: b"new-winner".to_vec(),
        });
        d.sync();
        assert_eq!(d.read_row0(14), Some((40, 10, "new-winner".into())));
    }

    #[test]
    fn thurm_input_and_paste_skip_local_pane_lock_when_no_selection() {
        use std::os::unix::net::UnixStream;
        use thurm_proto::{Envelope, SelectionOp, ServerMessage, codec};

        let (client_stream, mut peer) = UnixStream::pair().unwrap();
        let (tx, rx) = std::sync::mpsc::channel::<Request>();
        let server = std::thread::spawn(move || {
            let hello: Envelope = codec::read_message(&mut peer).unwrap().unwrap();
            codec::write_message(
                &mut peer,
                &ServerMessage::Response {
                    id: hello.id,
                    result: Ok(Response::Hello {
                        version: thurm_proto::PROTOCOL_VERSION,
                        daemon_pid: 1,
                        restored: false,
                        build: String::new(),
                        capabilities: thurm_proto::CAPABILITIES
                            .iter()
                            .map(|c| (*c).to_owned())
                            .collect(),
                    }),
                },
            )
            .unwrap();
            while let Ok(Some(env)) = codec::read_message::<_, Envelope>(&mut peer) {
                if matches!(env.request, Request::Input { .. } | Request::Paste { .. }) {
                    let _ = tx.send(env.request);
                }
            }
        });

        let frames = Arc::new(Mutex::new(Vec::<PaneId>::new()));
        let frames_ptr = Arc::into_raw(frames.clone()) as *mut c_void;
        unsafe extern "C" fn on_frame(ctx: *mut c_void, pane: u64) {
            let list = unsafe { &*(ctx as *const Mutex<Vec<PaneId>>) };
            list.lock().push(pane);
        }
        unsafe extern "C" fn on_drop(ctx: *mut c_void) {
            unsafe { drop(Arc::from_raw(ctx as *const Mutex<Vec<PaneId>>)) };
        }

        let client = new_connection(None, Some(on_frame), frames_ptr, |on_ev, on_disc| {
            Client::from_stream(client_stream, "test", true, &[], on_ev, on_disc)
                .map(|c| (c, None))
                .map_err(|e| e.to_string())
        })
        .unwrap();
        unsafe { thurm_client_set_ctx_drop(client, Some(on_drop)) };

        let c = unsafe { client_ref(client) }.unwrap();
        let size = PaneSize {
            cols: 40,
            rows: 10,
            cell_width: 8,
            cell_height: 16,
        };
        let mut term = Terminal::new(size, EngineConfig::default());
        term.advance(b"hello");
        let entry = LocalEntry::new(LocalPane {
            term,
            view: ClientView::new(),
            seq: None,
        });
        c.shared.locals.lock().insert(1, entry.clone());
        assert_eq!(
            entry.key_state.load(Ordering::Acquire) & key_mode::HAS_SELECTION,
            0
        );
        assert!(!unsafe { thurm_has_selection(std::ptr::null_mut(), 1) });
        assert!(!unsafe { thurm_has_selection(client, 999) });
        assert!(!unsafe { thurm_has_selection(client, 1) });

        let held = entry.pane.lock();
        assert!(!unsafe { thurm_has_selection(client, 1) });
        unsafe { thurm_input(client, 1, b"abc".as_ptr(), 3) };
        unsafe { thurm_paste(client, 1, c"def".as_ptr()) };

        match rx.recv_timeout(std::time::Duration::from_secs(2)).unwrap() {
            Request::Input { pane: 1, data } => assert_eq!(data, b"abc"),
            other => panic!("expected Request::Input, got {other:?}"),
        }
        match rx.recv_timeout(std::time::Duration::from_secs(2)).unwrap() {
            Request::Paste { pane: 1, text } => assert_eq!(text, "def"),
            other => panic!("expected Request::Paste, got {other:?}"),
        }
        drop(held);

        let _ = c.local_request(Request::Selection {
            pane: 1,
            op: SelectionOp::SelectAll,
        });
        assert_ne!(
            entry.key_state.load(Ordering::Acquire) & key_mode::HAS_SELECTION,
            0
        );
        {
            let _held = entry.pane.lock();
            assert!(unsafe { thurm_has_selection(client, 1) });
        }
        frames.lock().clear();

        unsafe { thurm_input(client, 1, b"x".as_ptr(), 1) };
        match rx.recv_timeout(std::time::Duration::from_secs(2)).unwrap() {
            Request::Input { pane: 1, data } => assert_eq!(data, b"x"),
            other => panic!("expected Request::Input, got {other:?}"),
        }
        assert_eq!(
            entry.key_state.load(Ordering::Acquire) & key_mode::HAS_SELECTION,
            0
        );
        assert!(!unsafe { thurm_has_selection(client, 1) });
        assert_eq!(*frames.lock(), vec![1]);

        unsafe { thurm_disconnect(client) };
        server.join().unwrap();
    }

    #[test]
    fn warm_pane_output_does_not_block_reader_thread_for_active_pane() {
        let d = MockDaemon::start(true);
        unsafe { thurm_set_warm_limit(d.client, 4) };

        // Subscribe active pane 1 and prewarm pane 2.
        unsafe { thurm_subscribe(d.client, 1) };
        unsafe { thurm_prewarm_pane(d.client, 2) };
        d.sync();
        let _ = d.take_frames();

        // Hold warm pane 2's `pane` lock on the test thread so `WarmWorker` blocks on pane 2.
        let warm_entry = unsafe { client_ref(d.client) }
            .unwrap()
            .shared
            .local_entry(2)
            .unwrap();
        let held = warm_entry.pane.lock();

        d.push(Event::Output {
            pane: 2,
            data: b"\x1b[H\x1b[2Kwarm-burst".to_vec(),
        });
        d.push(Event::Output {
            pane: 1,
            data: b"\x1b[H\x1b[2Kactive-echo".to_vec(),
        });

        // Reader thread must deliver active pane 1's frame and answer `ListPanes` while pane 2 is locked!
        let deadline = Instant::now() + std::time::Duration::from_secs(2);
        while !d.callbacks.frames.lock().contains(&1) {
            assert!(
                Instant::now() < deadline,
                "active pane 1 frame blocked by locked warm pane 2"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let out = unsafe { thurm_request(d.client, c"\"ListPanes\"".as_ptr()) };
        assert!(!out.is_null());
        unsafe { thurm_string_free(out) };
        assert_eq!(d.read_row0(1), Some((40, 10, "active-echo".into())));

        // Release warm pane 2's lock, wait for background parsing to finish, and verify warm hit.
        drop(held);
        d.sync();
        let _ = d.take_frames();
        unsafe { thurm_subscribe(d.client, 2) };
        assert_eq!(d.take_frames(), vec![2]);
        assert_eq!(d.read_row0(2), Some((40, 10, "warm-burst".into())));
    }

    #[test]
    fn warm_pane_promotion_preserves_fifo_order_with_resize_and_delta() {
        let d = DeltaClient::connect(9200, all_caps(), None);
        unsafe { thurm_set_warm_limit(d.ptr(), 4) };

        unsafe { thurm_subscribe(d.ptr(), 2) };
        assert_eq!(d.take_ops(), vec![DeltaOp::Sub(2)]);
        let size = PaneSize {
            cols: 40,
            rows: 10,
            cell_width: 8,
            cell_height: 16,
        };
        d.push(Event::Attach {
            pane: 2,
            size,
            state: Vec::new(),
        });
        d.push(Event::AttachDelta {
            pane: 2,
            seq: 100,
            data: Vec::new(),
        });
        d.sync();

        // Park pane 2 warm and reset captured frames.
        unsafe { thurm_unsubscribe(d.ptr(), 2) };
        let _ = d.callbacks.frames.lock().drain(..);
        let entry2 = unsafe { client_ref(d.ptr()) }
            .unwrap()
            .shared
            .local_entry(2)
            .unwrap();

        // Hold `entry2.pane` so `WarmWorker` starts `"A"` (`in_flight == true`) and pauses there.
        let held = entry2.pane.lock();
        d.push(Event::Output {
            pane: 2,
            data: b"A".to_vec(),
        });
        let deadline = Instant::now() + std::time::Duration::from_secs(2);
        while !entry2.warm.lock().in_flight {
            assert!(Instant::now() < deadline, "WarmWorker did not start A");
            std::thread::sleep(std::time::Duration::from_millis(2));
        }

        // Queue Resized, Output, and AttachDelta while `"A"` is in flight on `WarmWorker`.
        d.push(Event::Resized {
            pane: 2,
            size: PaneSize {
                cols: 60,
                rows: 12,
                ..size
            },
        });
        d.push(Event::Output {
            pane: 2,
            data: b"B".to_vec(),
        });
        d.push(Event::AttachDelta {
            pane: 2,
            seq: 104,
            data: b"C".to_vec(),
        });
        // Round-trip `ListPanes` so the reader thread has queued all 3 ops into `entry2.warm`.
        let out = unsafe { thurm_request(d.ptr(), c"\"ListPanes\"".as_ptr()) };
        assert!(!out.is_null());
        unsafe { thurm_string_free(out) };

        // Promote pane 2 back to active while warm items are queued, then push `"D"`.
        unsafe { thurm_subscribe(d.ptr(), 2) };
        d.push(Event::Output {
            pane: 2,
            data: b"D".to_vec(),
        });
        let out = unsafe { thurm_request(d.ptr(), c"\"ListPanes\"".as_ptr()) };
        assert!(!out.is_null());
        unsafe { thurm_string_free(out) };

        // Release lock and wait for sync + resize sync timer if any.
        drop(held);
        let deadline = Instant::now() + std::time::Duration::from_secs(2);
        while Instant::now() < deadline {
            d.sync();
            let in_sync = entry2
                .pane
                .lock()
                .as_ref()
                .is_some_and(|l| l.term.in_sync());
            if !in_sync {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }

        // Must NOT trigger fallback Subscribe; strict FIFO order and seq continuity must hold.
        assert_eq!(d.take_ops(), Vec::<DeltaOp>::new());
        assert_eq!(d.read_grid_size_and_row0(2), Some((60, 12, "ABCD".into())));
        assert_eq!(entry2.pane.lock().as_ref().unwrap().seq, Some(105));
        assert!(d.callbacks.frames.lock().contains(&2));
    }

    #[test]
    fn warm_pane_overflow_evicts_cleanly_and_disconnect_cancels_warm_tasks() {
        use std::os::unix::net::UnixStream;
        use std::sync::atomic::AtomicUsize;
        use thurm_proto::{Envelope, ServerMessage, codec};

        // Part A: Runaway warm pane exceeding `MAX_WARM_PANE_BYTES` evicts cleanly and resets bytes.
        {
            let d = MockDaemon::start(true);
            unsafe { thurm_set_warm_limit(d.client, 4) };
            unsafe { thurm_subscribe(d.client, 2) };
            d.sync();
            // Publish a grid + block snapshot for pane 2 before parking it warm so we verify
            // warm-overflow eviction frees the serialized `published_blocks` payload immediately.
            assert_eq!(d.read_row0(2), Some((40, 10, "pane-2".into())));
            {
                let shared = &unsafe { client_ref(d.client) }.unwrap().shared;
                assert!(shared.published_blocks.lock().contains_key(&2));
            }
            let _ = d.take_ops();
            unsafe { thurm_unsubscribe(d.client, 2) };

            let entry2 = unsafe { client_ref(d.client) }
                .unwrap()
                .shared
                .local_entry(2)
                .unwrap();
            let held = entry2.pane.lock();
            d.push(Event::Output {
                pane: 2,
                data: b"trigger".to_vec(),
            });
            let deadline = Instant::now() + std::time::Duration::from_secs(2);
            while !entry2.warm.lock().in_flight {
                assert!(
                    Instant::now() < deadline,
                    "WarmWorker did not start trigger op"
                );
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            for _ in 0..5 {
                d.push(Event::Output {
                    pane: 2,
                    data: vec![b'z'; 1024 * 1024],
                });
            }
            // Round-trip `ListPanes` so reader thread hits the overflow and evicts pane 2.
            let out = unsafe { thurm_request(d.client, c"\"ListPanes\"".as_ptr()) };
            assert!(!out.is_null());
            unsafe { thurm_string_free(out) };
            drop(held);
            d.sync();

            assert_eq!(d.take_ops(), vec![SubOp::Unsub(2)]);
            let shared = &unsafe { client_ref(d.client) }.unwrap().shared;
            assert!(shared.local_entry(2).is_none());
            assert!(
                !shared.published_blocks.lock().contains_key(&2),
                "warm-overflow eviction must immediately free captured published_blocks JSON without another grid lock"
            );
            assert_eq!(shared.warm_queued_bytes.load(Ordering::Acquire), 0);

            // Re-subscribing after overflow eviction re-attaches cleanly.
            unsafe { thurm_subscribe(d.client, 2) };
            assert_eq!(d.take_ops(), vec![SubOp::Sub(2)]);
            assert_eq!(d.read_row0(2), Some((40, 10, "pane-2".into())));
        }

        // Part B: Disconnect cancels queued warm tasks without executing stale items or leaking `CallbackCtx`.
        let (client_stream, mut peer) = UnixStream::pair().unwrap();
        let (srv_tx, srv_rx) = std::sync::mpsc::channel::<()>();
        let server_writer = Arc::new(Mutex::new(peer.try_clone().unwrap()));
        let server = std::thread::spawn(move || {
            let hello: Envelope = codec::read_message(&mut peer).unwrap().unwrap();
            codec::write_message(
                &mut peer,
                &ServerMessage::Response {
                    id: hello.id,
                    result: Ok(Response::Hello {
                        version: thurm_proto::PROTOCOL_VERSION,
                        daemon_pid: 1,
                        restored: false,
                        build: String::new(),
                        capabilities: thurm_proto::CAPABILITIES
                            .iter()
                            .map(|c| (*c).to_owned())
                            .collect(),
                    }),
                },
            )
            .unwrap();
            while let Ok(Some(env)) = codec::read_message::<_, Envelope>(&mut peer) {
                if matches!(env.request, Request::ListPanes) {
                    let _ = codec::write_message(
                        &mut *server_writer.lock(),
                        &ServerMessage::Response {
                            id: env.id,
                            result: Ok(Response::Panes(vec![])),
                        },
                    );
                }
            }
            let _ = srv_tx.send(());
        });

        let drops = Arc::new(AtomicUsize::new(0));
        let raw = Arc::into_raw(drops.clone()) as *mut c_void;
        unsafe extern "C" fn on_drop(ctx: *mut c_void) {
            let counter = unsafe { Arc::from_raw(ctx as *const AtomicUsize) };
            counter.fetch_add(1, Ordering::SeqCst);
        }
        let client = new_connection(None, None, raw, |on_ev, on_disc| {
            Client::from_stream(client_stream, "test", true, &[], on_ev, on_disc)
                .map(|c| (c, None))
                .map_err(|e| e.to_string())
        })
        .unwrap();
        unsafe { thurm_client_set_ctx_drop(client, Some(on_drop)) };
        unsafe { thurm_set_warm_limit(client, 4) };

        let shared = unsafe { client_ref(client) }.unwrap().shared.clone();
        let size = PaneSize {
            cols: 40,
            rows: 10,
            cell_width: 8,
            cell_height: 16,
        };
        let entry2 = LocalEntry::new(LocalPane {
            term: Terminal::new(size, EngineConfig::default()),
            view: ClientView::new(),
            seq: None,
        });
        entry2.warm.lock().is_high = false;
        let entry3 = LocalEntry::new(LocalPane {
            term: Terminal::new(size, EngineConfig::default()),
            view: ClientView::new(),
            seq: None,
        });
        entry3.warm.lock().is_high = false;
        {
            let mut subs = shared.subs.lock();
            subs.subscribed.insert(2);
            subs.subscribed.insert(3);
            subs.warm_order.push_back(2);
            subs.warm_order.push_back(3);
        }
        shared.locals.lock().insert(2, entry2.clone());
        shared.locals.lock().insert(3, entry3.clone());

        // Block `WarmWorker` on pane 2 while queueing work for pane 3 behind it.
        let held2 = entry2.pane.lock();
        enqueue_or_run_warm(
            &shared,
            2,
            &entry2,
            WarmOp::Output(b"block".to_vec()),
            None,
            &unsafe { client_ref(client) }.unwrap().ctx,
        );
        let deadline = Instant::now() + std::time::Duration::from_secs(2);
        while !entry2.warm.lock().in_flight {
            assert!(
                Instant::now() < deadline,
                "WarmWorker did not pick up pane 2"
            );
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        enqueue_or_run_warm(
            &shared,
            3,
            &entry3,
            WarmOp::Output(b"should-not-parse".to_vec()),
            None,
            &unsafe { client_ref(client) }.unwrap().ctx,
        );
        assert!(shared.warm_queued_bytes.load(Ordering::Acquire) > 0);

        // Disconnect must return immediately, clear queued warm bytes, and cancel pane 3's task.
        unsafe { thurm_disconnect(client) };
        assert_eq!(shared.warm_queued_bytes.load(Ordering::Acquire), 0);
        assert!(entry3.is_warm_cancelled());

        drop(held2);
        shared.wait_warm_idle();
        drop(shared);
        let _ = srv_rx.recv_timeout(std::time::Duration::from_secs(2));
        server.join().unwrap();

        let deadline = Instant::now() + std::time::Duration::from_secs(2);
        while drops.load(Ordering::SeqCst) == 0 {
            assert!(
                Instant::now() < deadline,
                "ctx_drop was blocked by uncancelled warm tasks"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(drops.load(Ordering::SeqCst), 1);
        // Pane 3's queued op was cancelled before ever running `advance`.
        let mut g3 = entry3.pane.lock();
        let l3 = g3.as_mut().unwrap();
        let row0: String = l3
            .term
            .snapshot(3, &mut l3.view)
            .and_then(|s| s.frame.lines.into_iter().next())
            .map(|r| r.cells.into_iter().map(|c| c.ch).collect())
            .unwrap_or_default();
        assert_eq!(row0.trim_end_matches([' ', '\0']), "");
    }

    #[test]
    fn warm_pane_overflow_does_not_fallback_on_displaced_entry() {
        let d = MockDaemon::start(true);
        unsafe { thurm_set_warm_limit(d.client, 4) };

        // Subscribe and demote pane 2 so it holds an initial warm `LocalEntry`.
        unsafe { thurm_subscribe(d.client, 2) };
        d.sync();
        let _ = d.take_ops();
        unsafe { thurm_unsubscribe(d.client, 2) };

        let shared = unsafe { client_ref(d.client) }.unwrap().shared.clone();
        let entry_old = shared.local_entry(2).unwrap();

        // Evict and re-subscribe: simulates `thurm_evict_pane` + `thurm_subscribe`
        // racing with `evict_warm_overflow` for the displaced `entry_old`.
        unsafe { thurm_evict_pane(d.client, 2) };
        unsafe { thurm_subscribe(d.client, 2) };
        d.sync();
        assert_eq!(d.take_ops(), vec![SubOp::Unsub(2), SubOp::Sub(2)]);

        // Case 1: New `LocalEntry` is installed; stale `entry_old` must not trigger fallback.
        evict_warm_overflow(&shared, 2, &entry_old);
        assert!(d.take_ops().is_empty());
        assert!(!shared.subs.lock().fallback_sent.contains(&2));

        // Case 2: New subscription is still pending attach (`locals` has no entry); stale `entry_old`
        // must still not consume `fallback_sent` or emit a duplicate Subscribe.
        let entry_new = shared.locals.lock().remove(&2).unwrap();
        evict_warm_overflow(&shared, 2, &entry_old);
        assert!(d.take_ops().is_empty());
        assert!(!shared.subs.lock().fallback_sent.contains(&2));
        shared.locals.lock().insert(2, entry_new);

        // Case 3: Demote and promote the live entry (`warm_hit`); overflow for the matching
        // promoted entry MUST still trigger `trigger_subscribe_fallback`.
        unsafe { thurm_unsubscribe(d.client, 2) };
        let entry_cur = shared.local_entry(2).unwrap();
        unsafe { thurm_subscribe(d.client, 2) };
        let _ = d.take_ops();

        evict_warm_overflow(&shared, 2, &entry_cur);
        assert!(shared.subs.lock().fallback_sent.contains(&2));
        d.sync();
        assert_eq!(d.take_ops(), vec![SubOp::Sub(2)]);
    }

    #[test]
    fn thurm_connection_id_returns_zero_for_null_and_monotonic_id_for_clients() {
        assert_eq!(unsafe { thurm_connection_id(std::ptr::null()) }, 0);

        let d1 = MockDaemon::start(false);
        let d2 = MockDaemon::start(false);
        let id1 = unsafe { thurm_connection_id(d1.client) };
        let id2 = unsafe { thurm_connection_id(d2.client) };

        assert!(id1 > 0);
        assert!(id2 > id1);
        assert_eq!(id1, unsafe { client_ref(d1.client) }.unwrap().shared.id);
        assert_eq!(id2, unsafe { client_ref(d2.client) }.unwrap().shared.id);
        assert_eq!(unsafe { thurm_connection_id(d1.client) }, id1);
    }

    #[test]
    fn inline_attach_with_open_sync_update_flushes_on_deadline() {
        let d = MockDaemon::start(false);
        unsafe { thurm_subscribe(d.client, 7) };
        d.sync();
        let _ = d.take_frames();

        // Small state (<= INLINE_ATTACH_MAX) ending inside an open DEC 2026 sync update.
        d.push(Event::Attach {
            pane: 7,
            size: PaneSize {
                cols: 40,
                rows: 5,
                cell_width: 8,
                cell_height: 16,
            },
            state: b"\x1b[?2026hhello-after-sync".to_vec(),
        });
        d.sync();

        // The DEC 2026 sync deadline (~150 ms) must fire on_frame and expose the grid
        // without requiring subsequent PTY output or user input.
        let deadline = Instant::now() + std::time::Duration::from_secs(2);
        while !d.take_frames().contains(&7) {
            assert!(
                Instant::now() < deadline,
                "inline attach inside DEC 2026 sync never flushed on_frame"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }

        assert_eq!(d.read_row0(7), Some((40, 5, "hello-after-sync".into())));
    }

    #[test]
    fn ffi_close_pane_undoable_degrades_without_capability() {
        use std::os::unix::net::UnixStream;
        use thurm_proto::{Envelope, PaneInfo, ServerMessage, codec};

        let spawn_mock = |with_undo_cap: bool| {
            let (client_stream, mut peer) = UnixStream::pair().unwrap();
            let received = Arc::new(Mutex::new(Vec::<Request>::new()));
            let rec_clone = received.clone();
            let server = std::thread::spawn(move || {
                let hello: Envelope = codec::read_message(&mut peer).unwrap().unwrap();
                let caps: Vec<String> = thurm_proto::CAPABILITIES
                    .iter()
                    .filter(|&&c| with_undo_cap || c != thurm_proto::CAP_UNDO_CLOSE)
                    .map(|c| (*c).to_owned())
                    .collect();
                codec::write_message(
                    &mut peer,
                    &ServerMessage::Response {
                        id: hello.id,
                        result: Ok(Response::Hello {
                            version: thurm_proto::PROTOCOL_VERSION,
                            daemon_pid: 1,
                            restored: false,
                            build: String::new(),
                            capabilities: caps,
                        }),
                    },
                )
                .unwrap();
                while let Ok(Some(env)) = codec::read_message::<_, Envelope>(&mut peer) {
                    rec_clone.lock().push(env.request.clone());
                    let resp = match env.request {
                        Request::UndoClose => Ok(Response::UndoRestored {
                            panes: vec![PaneInfo {
                                id: 9,
                                title: "zsh".into(),
                                alive: true,
                                ..Default::default()
                            }],
                        }),
                        _ => Ok(Response::Ok),
                    };
                    let _ = codec::write_message(
                        &mut peer,
                        &ServerMessage::Response {
                            id: env.id,
                            result: resp,
                        },
                    );
                }
            });
            let c = new_connection(None, None, std::ptr::null_mut(), |on_ev, on_disc| {
                Client::from_stream(client_stream, "test", true, &[], on_ev, on_disc)
                    .map(|c| (c, None))
                    .map_err(|e| e.to_string())
            })
            .unwrap();
            (c, received, server)
        };

        // Older daemon without CAP_UNDO_CLOSE: ClosePaneUndoable degrades to ClosePane.
        let (legacy_c, legacy_reqs, legacy_srv) = spawn_mock(false);
        let req = std::ffi::CString::new(r#"{"ClosePaneUndoable":{"pane":9,"undoable_for_secs":60}}"#).unwrap();
        let resp_ptr = unsafe { thurm_request(legacy_c, req.as_ptr()) };
        let resp_str = unsafe { std::ffi::CStr::from_ptr(resp_ptr) }.to_str().unwrap().to_owned();
        unsafe { thurm_string_free(resp_ptr) };
        assert_eq!(resp_str, r#""Ok""#);

        let undo_req = std::ffi::CString::new(r#""UndoClose""#).unwrap();
        let undo_ptr = unsafe { thurm_request(legacy_c, undo_req.as_ptr()) };
        let undo_str = unsafe { std::ffi::CStr::from_ptr(undo_ptr) }.to_str().unwrap().to_owned();
        unsafe { thurm_string_free(undo_ptr) };
        assert!(undo_str.contains("error"), "{undo_str}");

        unsafe { thurm_disconnect(legacy_c) };
        legacy_srv.join().unwrap();
        let reqs = legacy_reqs.lock();
        assert_eq!(reqs.len(), 1);
        assert!(matches!(reqs[0], Request::ClosePane { pane: 9 }));

        // Modern daemon with CAP_UNDO_CLOSE: sends ClosePaneUndoable, ClosePanesUndoable, and UndoClose.
        let (modern_c, modern_reqs, modern_srv) = spawn_mock(true);
        for raw in [
            r#"{"ClosePaneUndoable":{"pane":9,"undoable_for_secs":60}}"#,
            r#"{"ClosePanesUndoable":{"panes":[9,10],"undoable_for_secs":60}}"#,
            r#""UndoClose""#,
        ] {
            let cs = std::ffi::CString::new(raw).unwrap();
            let ptr = unsafe { thurm_request(modern_c, cs.as_ptr()) };
            let out = unsafe { std::ffi::CStr::from_ptr(ptr) }.to_str().unwrap().to_owned();
            unsafe { thurm_string_free(ptr) };
            assert!(!out.contains("\"error\""), "unexpected error for {raw}: {out}");
            if raw == r#""UndoClose""# {
                assert!(out.contains("\"UndoRestored\""), "{out}");
            }
        }
        unsafe { thurm_disconnect(modern_c) };
        modern_srv.join().unwrap();
        let reqs = modern_reqs.lock();
        assert!(matches!(
            reqs.as_slice(),
            [
                Request::ClosePaneUndoable { pane: 9, undoable_for_secs: 60 },
                Request::ClosePanesUndoable { panes, undoable_for_secs: 60 },
                Request::UndoClose,
            ] if panes == &[9, 10]
        ));
    }

    #[test]
    fn ffi_undo_close_exports_validation_clamping_and_fallback() {
        use std::os::unix::net::UnixStream;
        use thurm_proto::{Envelope, PaneInfo, ServerMessage, codec};

        // NULL client / pointer / count validation must fail closed without dereferencing.
        unsafe {
            assert!(!thurm_supports_undo_close(std::ptr::null_mut()));
            assert!(!thurm_close_pane_undoable(std::ptr::null_mut(), 1, 120));
            assert!(!thurm_close_panes_undoable(std::ptr::null_mut(), [1u64].as_ptr(), 1, 120));
            assert!(thurm_undo_close(std::ptr::null_mut()).is_null());
        }

        let spawn_mock = |with_undo_cap: bool, undo_empty: bool| {
            let (client_stream, mut peer) = UnixStream::pair().unwrap();
            let received = Arc::new(Mutex::new(Vec::<Request>::new()));
            let rec_clone = received.clone();
            let server = std::thread::spawn(move || {
                let hello: Envelope = codec::read_message(&mut peer).unwrap().unwrap();
                let caps: Vec<String> = thurm_proto::CAPABILITIES
                    .iter()
                    .filter(|&&c| with_undo_cap || c != thurm_proto::CAP_UNDO_CLOSE)
                    .map(|c| (*c).to_owned())
                    .collect();
                codec::write_message(
                    &mut peer,
                    &ServerMessage::Response {
                        id: hello.id,
                        result: Ok(Response::Hello {
                            version: thurm_proto::PROTOCOL_VERSION,
                            daemon_pid: 1,
                            restored: false,
                            build: String::new(),
                            capabilities: caps,
                        }),
                    },
                )
                .unwrap();
                while let Ok(Some(env)) = codec::read_message::<_, Envelope>(&mut peer) {
                    rec_clone.lock().push(env.request.clone());
                    let resp = match env.request {
                        Request::UndoClose if undo_empty => Err("nothing to undo close".into()),
                        Request::UndoClose => Ok(Response::UndoRestored {
                            panes: vec![
                                PaneInfo {
                                    id: 11,
                                    title: "zsh".into(),
                                    alive: true,
                                    ..Default::default()
                                },
                                PaneInfo {
                                    id: 12,
                                    title: "nvim".into(),
                                    alive: true,
                                    ..Default::default()
                                },
                            ],
                        }),
                        _ => Ok(Response::Ok),
                    };
                    let _ = codec::write_message(
                        &mut peer,
                        &ServerMessage::Response {
                            id: env.id,
                            result: resp,
                        },
                    );
                }
            });
            let c = new_connection(None, None, std::ptr::null_mut(), |on_ev, on_disc| {
                Client::from_stream(client_stream, "test", true, &[], on_ev, on_disc)
                    .map(|c| (c, None))
                    .map_err(|e| e.to_string())
            })
            .unwrap();
            (c, received, server)
        };

        // Older daemon without CAP_UNDO_CLOSE degrades cleanly to ClosePane and returns NULL on undo.
        let (legacy_c, legacy_reqs, legacy_srv) = spawn_mock(false, false);
        unsafe {
            assert!(!thurm_supports_undo_close(legacy_c));
            assert!(thurm_close_pane_undoable(legacy_c, 7, 120));
            let batch = [8u64, 9u64];
            assert!(thurm_close_panes_undoable(legacy_c, batch.as_ptr(), batch.len(), 120));
            assert!(thurm_undo_close(legacy_c).is_null());
            thurm_disconnect(legacy_c);
        }
        legacy_srv.join().unwrap();
        assert!(matches!(
            legacy_reqs.lock().as_slice(),
            [
                Request::ClosePane { pane: 7 },
                Request::ClosePane { pane: 8 },
                Request::ClosePane { pane: 9 },
            ]
        ));

        // Modern daemon: bounds checks, TTL clamping, 0-TTL fallback, and JSON array return.
        let (modern_c, modern_reqs, modern_srv) = spawn_mock(true, false);
        unsafe {
            assert!(thurm_supports_undo_close(modern_c));
            assert!(!thurm_close_panes_undoable(modern_c, std::ptr::null(), 1, 120));
            let one = [1u64];
            assert!(!thurm_close_panes_undoable(modern_c, one.as_ptr(), 0, 120));
            let too_many: Vec<u64> = (1..=(thurm_proto::MAX_UNDO_GROUP_PANES as u64 + 1)).collect();
            assert!(!thurm_close_panes_undoable(
                modern_c,
                too_many.as_ptr(),
                too_many.len(),
                120
            ));
            let dup = [4u64, 4u64];
            assert!(!thurm_close_panes_undoable(modern_c, dup.as_ptr(), dup.len(), 120));

            // Clamped above MAX_UNDOABLE_FOR_SECS; 0 falls back to immediate ClosePane.
            assert!(thurm_close_pane_undoable(modern_c, 10, 9999));
            assert!(thurm_close_pane_undoable(modern_c, 10, 0));
            let pair = [11u64, 12u64];
            assert!(thurm_close_panes_undoable(modern_c, pair.as_ptr(), pair.len(), 9999));

            let ptr = thurm_undo_close(modern_c);
            assert!(!ptr.is_null());
            let json = std::ffi::CStr::from_ptr(ptr).to_str().unwrap().to_owned();
            thurm_string_free(ptr);
            let parsed: Vec<PaneInfo> = serde_json::from_str(&json).unwrap();
            assert_eq!(parsed.len(), 2);
            assert_eq!(parsed[0].id, 11);
            assert_eq!(parsed[1].id, 12);
            thurm_disconnect(modern_c);
        }
        modern_srv.join().unwrap();
        assert!(matches!(
            modern_reqs.lock().as_slice(),
            [
                Request::ClosePaneUndoable {
                    pane: 10,
                    undoable_for_secs
                },
                Request::ClosePane { pane: 10 },
                Request::ClosePanesUndoable {
                    panes,
                    undoable_for_secs: batch_secs
                },
                Request::UndoClose,
            ] if *undoable_for_secs == thurm_proto::MAX_UNDOABLE_FOR_SECS
                && *batch_secs == thurm_proto::MAX_UNDOABLE_FOR_SECS
                && panes == &[11, 12]
        ));

        // Empty daemon undo stack returns NULL cleanly.
        let (empty_c, _, empty_srv) = spawn_mock(true, true);
        unsafe {
            assert!(thurm_undo_close(empty_c).is_null());
            thurm_disconnect(empty_c);
        }
        empty_srv.join().unwrap();
    }

    #[test]
    fn ffi_undo_close_evicts_stale_warm_cache_and_delivers_subsequent_pane_closed() {
        use std::os::unix::net::UnixStream;
        use thurm_proto::{Envelope, Event, PaneInfo, PaneSize, ServerMessage, codec};

        let (client_stream, mut peer) = UnixStream::pair().unwrap();
        let events_seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let events_clone = events_seen.clone();

        let (stage_tx, stage_rx) = std::sync::mpsc::channel::<()>();
        let server = std::thread::spawn(move || {
            let hello: Envelope = codec::read_message(&mut peer).unwrap().unwrap();
            codec::write_message(
                &mut peer,
                &ServerMessage::Response {
                    id: hello.id,
                    result: Ok(Response::Hello {
                        version: thurm_proto::PROTOCOL_VERSION,
                        daemon_pid: 1,
                        restored: false,
                        build: String::new(),
                        capabilities: thurm_proto::CAPABILITIES
                            .iter()
                            .map(|c| (*c).to_owned())
                            .collect(),
                    }),
                },
            )
            .unwrap();

            let mut attach_count = 0usize;
            while let Ok(Some(env)) = codec::read_message::<_, Envelope>(&mut peer) {
                match env.request {
                    Request::Subscribe { pane } | Request::SubscribeSince { pane, .. } => {
                        attach_count += 1;
                        codec::write_message(
                            &mut peer,
                            &ServerMessage::Response {
                                id: env.id,
                                result: Ok(Response::Ok),
                            },
                        )
                        .unwrap();
                        let state = if attach_count == 1 {
                            b"BEFORE_CLOSE".to_vec()
                        } else {
                            b"RESTORED_LIVE".to_vec()
                        };
                        codec::write_message(
                            &mut peer,
                            &ServerMessage::Event(Event::Attach {
                                pane,
                                size: PaneSize {
                                    cols: 40,
                                    rows: 10,
                                    cell_width: 8,
                                    cell_height: 16,
                                },
                                state,
                            }),
                        )
                        .unwrap();
                        if attach_count == 2 {
                            codec::write_message(
                                &mut peer,
                                &ServerMessage::Event(Event::Output {
                                    pane,
                                    data: b"!".to_vec(),
                                }),
                            )
                            .unwrap();
                            let _ = stage_tx.send(());
                        }
                    }
                    Request::ClosePaneUndoable { .. } => {
                        // Intentionally omit Event::PaneClosed here so cache eviction on request
                        // dispatch is tested directly before UndoClose/re-subscribe.
                        codec::write_message(
                            &mut peer,
                            &ServerMessage::Response {
                                id: env.id,
                                result: Ok(Response::Ok),
                            },
                        )
                        .unwrap();
                    }
                    Request::UndoClose => {
                        codec::write_message(
                            &mut peer,
                            &ServerMessage::Response {
                                id: env.id,
                                result: Ok(Response::UndoRestored {
                                    panes: vec![PaneInfo {
                                        id: 5,
                                        title: "zsh".into(),
                                        alive: true,
                                        ..Default::default()
                                    }],
                                }),
                            },
                        )
                        .unwrap();
                    }
                    Request::ClosePane { pane } => {
                        codec::write_message(
                            &mut peer,
                            &ServerMessage::Response {
                                id: env.id,
                                result: Ok(Response::Ok),
                            },
                        )
                        .unwrap();
                        codec::write_message(
                            &mut peer,
                            &ServerMessage::Event(Event::PaneClosed { pane }),
                        )
                        .unwrap();
                    }
                    _ => {
                        codec::write_message(
                            &mut peer,
                            &ServerMessage::Response {
                                id: env.id,
                                result: Ok(Response::Ok),
                            },
                        )
                        .unwrap();
                    }
                }
            }
        });

        unsafe extern "C" fn on_ev(ctx: *mut c_void, json: *const c_char) {
            let log = unsafe { &*(ctx as *const Mutex<Vec<String>>) };
            let s = unsafe { CStr::from_ptr(json) }.to_string_lossy().into_owned();
            log.lock().push(s);
        }

        let ev_ctx = Arc::into_raw(events_clone) as *mut c_void;

        let c = new_connection(Some(on_ev), None, ev_ctx, |on_ev, on_disc| {
            Client::from_stream(client_stream, "test", true, &[], on_ev, on_disc)
                .map(|c| (c, None))
                .map_err(|e| e.to_string())
        })
        .unwrap();

        unsafe {
            thurm_set_warm_limit(c, 1);
            thurm_subscribe(c, 5);
            let mut info = std::mem::zeroed::<thurm_grid_info>();
            let mut cells: *const thurm_cell = std::ptr::null();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            while !thurm_grid_lock(c, 5, &mut info, &mut cells) {
                assert!(std::time::Instant::now() < deadline, "initial attach timeout");
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            thurm_grid_unlock(c, 5);

            // Async ClosePaneUndoable followed immediately by async UndoClose (tests requestAsync path too).
            let close_req = CString::new(r#"{"ClosePaneUndoable":{"pane":5,"undoable_for_secs":60}}"#).unwrap();
            let (done_tx, done_rx) = std::sync::mpsc::channel::<String>();
            unsafe extern "C" fn async_cb(ctx: *mut c_void, json: *mut c_char) {
                let tx = unsafe { Box::from_raw(ctx as *mut std::sync::mpsc::Sender<String>) };
                let s = unsafe { CStr::from_ptr(json) }.to_string_lossy().into_owned();
                unsafe { thurm_string_free(json) };
                let _ = tx.send(s);
            }
            thurm_request_async(
                c,
                close_req.as_ptr(),
                5000,
                Some(async_cb),
                Box::into_raw(Box::new(done_tx)) as *mut c_void,
            );
            assert_eq!(done_rx.recv_timeout(std::time::Duration::from_secs(2)).unwrap(), r#""Ok""#);

            // Local cache (active + warm) for pane 5 must already be evicted before UndoClose.
            assert!(!thurm_grid_lock(c, 5, &mut info, &mut cells));

            let undo_req = CString::new(r#""UndoClose""#).unwrap();
            let (undo_tx, undo_rx) = std::sync::mpsc::channel::<String>();
            thurm_request_async(
                c,
                undo_req.as_ptr(),
                5000,
                Some(async_cb),
                Box::into_raw(Box::new(undo_tx)) as *mut c_void,
            );
            let undo_resp = undo_rx.recv_timeout(std::time::Duration::from_secs(2)).unwrap();
            assert!(undo_resp.contains("UndoRestored"), "{undo_resp}");

            // Re-subscribe restored pane 5 and verify a fresh attach/output rather than stale warm_hit.
            thurm_subscribe(c, 5);
            stage_rx.recv_timeout(std::time::Duration::from_secs(2)).unwrap();
            let ping = CString::new(r#""Ping""#).unwrap();
            let ping_ptr = thurm_request_timeout(c, ping.as_ptr(), 5000);
            thurm_string_free(ping_ptr);

            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            loop {
                if thurm_grid_lock(c, 5, &mut info, &mut cells) {
                    let row0: String = (0..info.cols as usize)
                        .filter_map(|col| char::from_u32((*cells.add(col)).ch))
                        .collect();
                    thurm_grid_unlock(c, 5);
                    if row0.contains("RESTORED_LIVE!") {
                        break;
                    }
                }
                assert!(std::time::Instant::now() < deadline, "restored grid lost or missing output");
                std::thread::sleep(std::time::Duration::from_millis(5));
            }

            // A subsequent genuine ClosePane must deliver Event::PaneClosed normally and clear the grid.
            let close_now = CString::new(r#"{"ClosePane":{"pane":5}}"#).unwrap();
            let close_ptr = thurm_request_timeout(c, close_now.as_ptr(), 5000);
            thurm_string_free(close_ptr);
            let ping_ptr = thurm_request_timeout(c, ping.as_ptr(), 5000);
            thurm_string_free(ping_ptr);

            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            loop {
                let saw_closed = events_seen.lock().iter().any(|e| e.contains("PaneClosed"));
                if saw_closed {
                    if thurm_grid_lock(c, 5, &mut info, &mut cells) {
                        thurm_grid_unlock(c, 5);
                    } else {
                        break;
                    }
                }
                assert!(std::time::Instant::now() < deadline, "subsequent PaneClosed not delivered: {:?}", *events_seen.lock());
                std::thread::sleep(std::time::Duration::from_millis(5));
            }

            thurm_disconnect(c);
        }
        server.join().unwrap();
        drop(unsafe { Arc::from_raw(ev_ctx as *const Mutex<Vec<String>>) });

        // Verify fallback loop breaks on first Disconnected without attempting remaining panes.
        let (dc_stream, mut dc_peer) = UnixStream::pair().unwrap();
        let reqs = Arc::new(Mutex::new(Vec::<Request>::new()));
        let reqs_c = reqs.clone();
        let dc_srv = std::thread::spawn(move || {
            let hello: Envelope = codec::read_message(&mut dc_peer).unwrap().unwrap();
            let caps: Vec<String> = thurm_proto::CAPABILITIES
                .iter()
                .filter(|&&c| c != thurm_proto::CAP_UNDO_CLOSE)
                .map(|c| (*c).to_owned())
                .collect();
            codec::write_message(
                &mut dc_peer,
                &ServerMessage::Response {
                    id: hello.id,
                    result: Ok(Response::Hello {
                        version: thurm_proto::PROTOCOL_VERSION,
                        daemon_pid: 1,
                        restored: false,
                        build: String::new(),
                        capabilities: caps,
                    }),
                },
            )
            .unwrap();
            if let Ok(Some(env)) = codec::read_message::<_, Envelope>(&mut dc_peer) {
                reqs_c.lock().push(env.request);
            }
            drop(dc_peer);
        });
        let dc_c = new_connection(None, None, std::ptr::null_mut(), |on_ev, on_disc| {
            Client::from_stream(dc_stream, "test", true, &[], on_ev, on_disc)
                .map(|c| (c, None))
                .map_err(|e| e.to_string())
        })
        .unwrap();
        let batch = [1u64, 2, 3, 4];
        assert!(!unsafe { thurm_close_panes_undoable(dc_c, batch.as_ptr(), batch.len(), 120) });
        unsafe { thurm_disconnect(dc_c) };
        dc_srv.join().unwrap();
        assert_eq!(reqs.lock().len(), 1);
    }

    #[test]
    fn failed_undoable_close_preserves_live_pane_cache_and_output() {
        use std::ffi::{CStr, CString};
        use std::os::unix::net::UnixStream;
        use thurm_proto::{Envelope, Event, PaneSize, ServerMessage, codec};

        let (client_stream, mut peer) = UnixStream::pair().unwrap();
        let server = std::thread::spawn(move || {
            let hello: Envelope = codec::read_message(&mut peer).unwrap().unwrap();
            codec::write_message(
                &mut peer,
                &ServerMessage::Response {
                    id: hello.id,
                    result: Ok(Response::Hello {
                        version: thurm_proto::PROTOCOL_VERSION,
                        daemon_pid: 1,
                        restored: false,
                        build: String::new(),
                        capabilities: thurm_proto::CAPABILITIES
                            .iter()
                            .map(|c| (*c).to_owned())
                            .collect(),
                    }),
                },
            )
            .unwrap();
            let mut fail_count = 0usize;
            while let Ok(Some(env)) = codec::read_message::<_, Envelope>(&mut peer) {
                match env.request {
                    Request::Subscribe { pane } => {
                        codec::write_message(
                            &mut peer,
                            &ServerMessage::Response {
                                id: env.id,
                                result: Ok(Response::Ok),
                            },
                        )
                        .unwrap();
                        codec::write_message(
                            &mut peer,
                            &ServerMessage::Event(Event::Attach {
                                pane,
                                size: PaneSize {
                                    cols: 40,
                                    rows: 10,
                                    cell_width: 8,
                                    cell_height: 16,
                                },
                                state: b"LIVE_INIT".to_vec(),
                            }),
                        )
                        .unwrap();
                    }
                    Request::ClosePaneUndoable { pane, .. } => {
                        fail_count += 1;
                        codec::write_message(
                            &mut peer,
                            &ServerMessage::Response {
                                id: env.id,
                                result: Err("undo queue full".into()),
                            },
                        )
                        .unwrap();
                        // Pane stays alive on the daemon and emits fresh output.
                        let msg = format!("_OK{fail_count}");
                        codec::write_message(
                            &mut peer,
                            &ServerMessage::Event(Event::Output {
                                pane,
                                data: msg.into_bytes(),
                            }),
                        )
                        .unwrap();
                    }
                    _ => {
                        codec::write_message(
                            &mut peer,
                            &ServerMessage::Response {
                                id: env.id,
                                result: Ok(Response::Ok),
                            },
                        )
                        .unwrap();
                    }
                }
            }
        });

        let c = new_connection(None, None, std::ptr::null_mut(), |on_ev, on_disc| {
            Client::from_stream(client_stream, "test", true, &[], on_ev, on_disc)
                .map(|c| (c, None))
                .map_err(|e| e.to_string())
        })
        .unwrap();

        unsafe {
            thurm_subscribe(c, 5);
            let mut info = std::mem::zeroed::<thurm_grid_info>();
            let mut cells: *const thurm_cell = std::ptr::null();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            while !thurm_grid_lock(c, 5, &mut info, &mut cells) {
                assert!(std::time::Instant::now() < deadline, "initial attach timeout");
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            thurm_grid_unlock(c, 5);

            // 1. Sync thurm_close_pane_undoable fails -> local grid stays live and receives _OK1.
            assert!(!thurm_close_pane_undoable(c, 5, 60));

            // 2. Async thurm_request_async ClosePaneUndoable fails -> grid stays live and receives _OK2.
            let close_req = CString::new(r#"{"ClosePaneUndoable":{"pane":5,"undoable_for_secs":60}}"#).unwrap();
            let (done_tx, done_rx) = std::sync::mpsc::channel::<String>();
            unsafe extern "C" fn async_cb(ctx: *mut c_void, json: *mut c_char) {
                let tx = unsafe { Box::from_raw(ctx as *mut std::sync::mpsc::Sender<String>) };
                let s = unsafe { CStr::from_ptr(json) }.to_string_lossy().into_owned();
                unsafe { thurm_string_free(json) };
                let _ = tx.send(s);
            }
            thurm_request_async(
                c,
                close_req.as_ptr(),
                5000,
                Some(async_cb),
                Box::into_raw(Box::new(done_tx)) as *mut c_void,
            );
            let resp = done_rx.recv_timeout(std::time::Duration::from_secs(2)).unwrap();
            assert!(resp.contains("undo queue full"), "{resp}");

            // 3. Fire-and-forget thurm_send ClosePaneUndoable fails -> grid stays live and receives _OK3.
            thurm_send(c, close_req.as_ptr());

            let ping = CString::new(r#""Ping""#).unwrap();
            let ping_ptr = thurm_request_timeout(c, ping.as_ptr(), 5000);
            thurm_string_free(ping_ptr);

            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            loop {
                if thurm_grid_lock(c, 5, &mut info, &mut cells) {
                    let row0: String = (0..info.cols as usize)
                        .filter_map(|col| char::from_u32((*cells.add(col)).ch))
                        .collect();
                    thurm_grid_unlock(c, 5);
                    if row0.contains("LIVE_INIT_OK1_OK2_OK3") {
                        break;
                    }
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "failed undoable close evicted live pane cache or dropped output"
                );
                std::thread::sleep(std::time::Duration::from_millis(5));
            }

            thurm_disconnect(c);
        }
        server.join().unwrap();
    }

    #[test]
    fn copy_mode_ffi_lifecycle_search_yank_sgr8_null_safety_and_unlock_before_fire_frame() {
        use thurm_proto::{Envelope, ServerMessage, codec};
        // Null-pointer & missing-pane safety.
        unsafe {
            assert!(thurm_pane_copy_mode_enter(std::ptr::null_mut(), 1).is_null());
            assert!(!thurm_pane_copy_mode_exit(std::ptr::null_mut(), 1));
            assert!(thurm_pane_copy_mode_state(std::ptr::null_mut(), 1).is_null());
            assert!(
                thurm_pane_copy_mode_key(std::ptr::null_mut(), 1, c"{}".as_ptr()).is_null()
            );
        }

        let (client_stream, server_stream) = std::os::unix::net::UnixStream::pair().unwrap();
        let (req_tx, req_rx) = std::sync::mpsc::channel::<Request>();
        let server = std::thread::spawn(move || {
            let mut peer = server_stream;
            let hello: Envelope = codec::read_message(&mut peer).unwrap().unwrap();
            codec::write_message(
                &mut peer,
                &ServerMessage::Response {
                    id: hello.id,
                    result: Ok(Response::Hello {
                        version: thurm_proto::PROTOCOL_VERSION,
                        daemon_pid: 1,
                        restored: false,
                        build: String::new(),
                        capabilities: vec![thurm_proto::CAP_ACTIVE_SIZE.to_owned()],
                    }),
                },
            )
            .unwrap();
            while let Ok(Some(env)) = codec::read_message::<_, Envelope>(&mut peer) {
                let _ = req_tx.send(env.request);
            }
        });

        struct FrameProbe {
            shared: std::sync::Mutex<Option<Arc<Shared>>>,
            frames: Mutex<Vec<(PaneId, bool)>>,
        }
        unsafe extern "C" fn on_frame(ctx: *mut c_void, pane: u64) {
            let probe = unsafe { &*ctx.cast::<FrameProbe>() };
            let lock_free = probe
                .shared
                .lock()
                .unwrap()
                .as_ref()
                .and_then(|s| s.local_entry(pane))
                .is_some_and(|e| e.pane.try_lock().is_some());
            probe.frames.lock().push((pane, lock_free));
        }
        unsafe extern "C" fn on_drop(ctx: *mut c_void) {
            drop(unsafe { Box::from_raw(ctx.cast::<FrameProbe>()) });
        }

        let probe = Box::new(FrameProbe {
            shared: std::sync::Mutex::new(None),
            frames: Mutex::new(Vec::new()),
        });
        let probe_ptr: *mut FrameProbe = Box::into_raw(probe);
        let client = new_connection(None, Some(on_frame), probe_ptr.cast(), |on_ev, on_disc| {
            Client::from_stream(client_stream, "test", true, &[], on_ev, on_disc)
                .map(|c| (c, None))
                .map_err(|e| e.to_string())
        })
        .unwrap();
        unsafe { thurm_client_set_ctx_drop(client, Some(on_drop)) };

        let c = unsafe { client_ref(client) }.unwrap();
        unsafe {
            *(*probe_ptr).shared.lock().unwrap() = Some(Arc::clone(&c.shared));
        }

        // Null key_json / oversized key_json / invalid JSON / unknown pane return NULL or false.
        let oversized = std::ffi::CString::new(format!("{{\"key\":{{\"Char\":\"a\"}},\"text\":\"{}\"}}", "x".repeat(5000))).unwrap();
        unsafe {
            assert!(thurm_pane_copy_mode_enter(client, 99).is_null());
            assert!(!thurm_pane_copy_mode_exit(client, 99));
            assert!(thurm_pane_copy_mode_state(client, 99).is_null());
            assert!(thurm_pane_copy_mode_key(client, 1, std::ptr::null()).is_null());
            assert!(thurm_pane_copy_mode_key(client, 1, oversized.as_ptr()).is_null());
            assert!(thurm_pane_copy_mode_key(client, 1, c"not-json".as_ptr()).is_null());
        }

        let size = PaneSize {
            cols: 40,
            rows: 6,
            cell_width: 8,
            cell_height: 16,
        };
        let mut term = Terminal::new(size, EngineConfig::default());
        // Enable mouse reporting mode (1000) & scrollback lines, plus SGR 8 concealed text.
        for i in 0..8 {
            let line = format!("hist-{i}\r\n");
            term.advance(line.as_bytes());
        }
        term.advance(b"\x1b[?1000h");
        term.advance(b"alpha \x1b[8mSECRET\x1b[28m omega\r\n");
        term.advance(b"needle one needle two\r\n");
        let entry = LocalEntry::new(LocalPane {
            term,
            view: ClientView::new(),
            seq: None,
        });
        c.shared.locals.lock().insert(1, entry);

        // Inactive state returns NULL.
        assert!(unsafe { thurm_pane_copy_mode_state(client, 1) }.is_null());
        assert!(!unsafe { thurm_pane_copy_mode_exit(client, 1) });

        let take_json = |ptr: *mut c_char| -> serde_json::Value {
            assert!(!ptr.is_null());
            let s = unsafe { std::ffi::CStr::from_ptr(ptr) }
                .to_str()
                .unwrap()
                .to_owned();
            unsafe { thurm_string_free(ptr) };
            serde_json::from_str(&s).unwrap()
        };

        // Enter Copy Mode -> snapshot active, frame fired outside LocalPane lock.
        let enter = take_json(unsafe { thurm_pane_copy_mode_enter(client, 1) });
        assert_eq!(enter["active"], true);
        assert_eq!(enter["pending"], "none");
        assert!(enter["total_rows"].as_u64().unwrap() >= 6);
        let state = take_json(unsafe { thurm_pane_copy_mode_state(client, 1) });
        assert_eq!(state["cursor_row"], enter["cursor_row"]);

        let send_key = |json: &str| -> serde_json::Value {
            let cs = std::ffi::CString::new(json).unwrap();
            take_json(unsafe { thurm_pane_copy_mode_key(client, 1, cs.as_ptr()) })
        };

        // Incremental search `/needle` + Enter + `n`.
        let r = send_key(r#"{"key":{"Char":"/"},"mods":0,"action":"Press","text":"/","shifted":null,"base_layout":null}"#);
        assert_eq!(r["outcome"], "handled");
        assert_eq!(r["snapshot"]["pending"], "search_forward");
        for ch in ['n', 'e', 'e', 'd', 'l', 'e'] {
            let payload = serde_json::json!({
                "key": {"Char": ch.to_string()},
                "mods": 0,
                "action": "Press",
                "text": ch.to_string(),
                "shifted": serde_json::Value::Null,
                "base_layout": serde_json::Value::Null,
            });
            let r = send_key(&payload.to_string());
            assert_eq!(r["outcome"], "handled");
        }
        let r = send_key(r#"{"key":{"Named":"Enter"},"mods":0,"action":"Press","text":"","shifted":null,"base_layout":null}"#);
        assert_eq!(r["outcome"], "handled");
        assert_eq!(r["snapshot"]["pending"], "none");
        assert_eq!(r["snapshot"]["search_query"], "needle");
        assert_eq!(r["snapshot"]["match_count"], 2);
        assert_eq!(r["snapshot"]["focused_match_index"], 0);

        let r = send_key(r#"{"key":{"Char":"n"},"mods":0,"action":"Press","text":"n","shifted":null,"base_layout":null}"#);
        assert_eq!(r["outcome"], "handled");
        assert_eq!(r["snapshot"]["focused_match_index"], 1);

        // Start selection (`v`) + check `thurm_grid_lock` exposes block cursor &
        // SELECTED / SEARCH_MATCH / SEARCH_FOCUS cell flags end-to-end.
        let r = send_key(r#"{"key":{"Char":"v"},"mods":0,"action":"Press","text":"v","shifted":null,"base_layout":null}"#);
        assert_eq!(r["snapshot"]["selection_kind"], "char");
        let top_before_wheel = r["snapshot"]["viewport_top_row"].as_u64().unwrap();
        let mut grid_info = thurm_grid_info::default();
        let mut cells_ptr: *const thurm_cell = std::ptr::null();
        assert!(unsafe { thurm_grid_lock(client, 1, &mut grid_info, &mut cells_ptr) });
        let cells = unsafe {
            std::slice::from_raw_parts(cells_ptr, grid_info.cols as usize * grid_info.rows as usize)
        };
        assert_eq!(grid_info.cursor_shape, thurm_proto::CursorShape::Block as u8);
        assert!(cells.iter().any(|c| c.flags & thurm_proto::cell_flags::SELECTED != 0));
        assert!(cells.iter().any(|c| c.flags & thurm_proto::cell_flags::SEARCH_MATCH != 0));
        assert!(cells.iter().any(|c| c.flags & thurm_proto::cell_flags::SEARCH_FOCUS != 0));
        unsafe { thurm_grid_unlock(client, 1) };
        let _ = send_key(r#"{"key":{"Named":"Escape"},"mods":0,"action":"Press","text":"","shifted":null,"base_layout":null}"#);

        // Mouse and wheel while in Copy Mode: no PTY input bytes leaked, no VT selection started,
        // and wheel scrolls the local viewport.
        let mouse_ev = thurm_mouse_event {
            kind: 0,
            button: 0,
            mods: 0,
            clicks: 1,
            col: 2,
            row: 1,
            right_half: false,
            x: 16,
            y: 16,
        };
        unsafe { thurm_mouse(client, 1, &mouse_ev) };
        unsafe { thurm_wheel(client, 1, 2, 2, 1, 0) };
        let after_wheel = take_json(unsafe { thurm_pane_copy_mode_state(client, 1) });
        assert!(after_wheel["viewport_top_row"].as_u64().unwrap() < top_before_wheel);
        assert!(req_rx.try_recv().is_err(), "mouse/wheel in Copy Mode must not send PTY input");

        // Count + pending `3g`: check count and pending fields before second `g`.
        let r = send_key(r#"{"key":{"Char":"3"},"mods":0,"action":"Press","text":"3","shifted":null,"base_layout":null}"#);
        assert_eq!(r["snapshot"]["count"], 3);
        let r = send_key(r#"{"key":{"Char":"g"},"mods":0,"action":"Press","text":"g","shifted":null,"base_layout":null}"#);
        assert_eq!(r["snapshot"]["pending"], "g");
        let r = send_key(r#"{"key":{"Char":"g"},"mods":0,"action":"Press","text":"g","shifted":null,"base_layout":null}"#);
        assert_eq!(r["snapshot"]["pending"], "none");

        // Jump to line with `alpha`, select line (`V`), yank (`y`) -> blanks SGR 8 "SECRET".
        let _ = send_key(r#"{"key":{"Char":"9"},"mods":0,"action":"Press","text":"9","shifted":null,"base_layout":null}"#);
        let _ = send_key(r#"{"key":{"Char":"G"},"mods":1,"action":"Press","text":"G","shifted":"G","base_layout":null}"#);
        let r = send_key(r#"{"key":{"Char":"V"},"mods":1,"action":"Press","text":"V","shifted":"V","base_layout":null}"#);
        assert_eq!(r["snapshot"]["selection_kind"], "line");
        let r = send_key(r#"{"key":{"Char":"y"},"mods":0,"action":"Press","text":"y","shifted":null,"base_layout":null}"#);
        assert_eq!(r["outcome"], "yank");
        let yanked = r["yanked"].as_str().unwrap();
        assert!(yanked.contains("alpha"), "got {yanked:?}");
        assert!(yanked.contains("omega"), "got {yanked:?}");
        assert!(!yanked.contains("SECRET"), "SGR 8 concealed text leaked: {yanked:?}");
        assert!(unsafe { thurm_pane_copy_mode_state(client, 1) }.is_null());

        // Re-enter and exit explicitly.
        let _ = take_json(unsafe { thurm_pane_copy_mode_enter(client, 1) });
        assert!(unsafe { thurm_pane_copy_mode_exit(client, 1) });
        assert!(!unsafe { thurm_pane_copy_mode_exit(client, 1) });

        // Re-enter and exit via `q`.
        let _ = take_json(unsafe { thurm_pane_copy_mode_enter(client, 1) });
        let r = send_key(r#"{"key":{"Char":"q"},"mods":0,"action":"Press","text":"q","shifted":null,"base_layout":null}"#);
        assert_eq!(r["outcome"], "exit");
        assert!(unsafe { thurm_pane_copy_mode_state(client, 1) }.is_null());

        // Every fire_frame call observed `entry.pane` unlocked.
        let frames = unsafe { &*probe_ptr }.frames.lock().clone();
        assert!(!frames.is_empty());
        assert!(frames.iter().all(|(p, free)| *p == 1 && *free));

        unsafe { thurm_disconnect(client) };
        server.join().unwrap();
    }

    #[test]
    fn read_agent_media_async_validates_pointers_caps_and_delivers_raw_bytes() {
        use std::ffi::CStr;
        use std::os::unix::net::UnixStream;
        use std::sync::mpsc;
        use thurm_proto::{AgentMediaChunk, Envelope, ServerMessage, codec};

        #[derive(Debug)]
        struct Outcome {
            mime: Option<String>,
            data: Option<Vec<u8>>,
            total_len: u64,
            eof: bool,
            err: Option<String>,
        }

        unsafe extern "C" fn media_cb(
            mime: *const c_char,
            data: *const u8,
            data_len: usize,
            total_len: u64,
            eof: bool,
            err: *const c_char,
            ctx: *mut c_void,
        ) {
            let tx = unsafe { Box::from_raw(ctx as *mut mpsc::Sender<Outcome>) };
            let mime = (!mime.is_null())
                .then(|| unsafe { CStr::from_ptr(mime) }.to_string_lossy().into_owned());
            let data = (!data.is_null())
                .then(|| unsafe { std::slice::from_raw_parts(data, data_len) }.to_vec());
            let err = (!err.is_null())
                .then(|| unsafe { CStr::from_ptr(err) }.to_string_lossy().into_owned());
            let _ = tx.send(Outcome {
                mime,
                data,
                total_len,
                eof,
                err,
            });
        }

        let call = |client: *mut thurm_client, pane: u64, id: *const c_char, offset: u64, max_bytes: u32| -> Outcome {
            let (tx, rx) = mpsc::channel();
            let ctx = Box::into_raw(Box::new(tx)) as *mut c_void;
            unsafe { thurm_read_agent_media_async(client, pane, id, offset, max_bytes, Some(media_cb), ctx) };
            rx.recv_timeout(Duration::from_secs(3)).expect("media_cb must fire")
        };

        // 1. Null client fails cleanly via callback.
        let valid_id = CString::new("a".repeat(64)).unwrap();
        let o_null = call(std::ptr::null_mut(), 1, valid_id.as_ptr(), 0, 0);
        assert!(o_null.mime.is_none() && o_null.data.is_none());
        assert_eq!(o_null.err.as_deref(), Some("not connected"));

        // 2. Client without CAP_AGENT_MEDIA fails cleanly.
        let (c_stream, mut s_stream) = UnixStream::pair().unwrap();
        let server_no_cap = std::thread::spawn(move || {
            let hello: Envelope = codec::read_message(&mut s_stream).unwrap().unwrap();
            let caps: Vec<String> = thurm_proto::CAPABILITIES
                .iter()
                .copied()
                .filter(|&c| c != thurm_proto::CAP_AGENT_MEDIA)
                .map(str::to_owned)
                .collect();
            codec::write_message(
                &mut s_stream,
                &ServerMessage::Response {
                    id: hello.id,
                    result: Ok(Response::Hello {
                        version: thurm_proto::PROTOCOL_VERSION,
                        daemon_pid: 1,
                        restored: false,
                        build: "test".into(),
                        capabilities: caps,
                    }),
                },
            )
            .unwrap();
            let _ = codec::read_message::<_, Envelope>(&mut s_stream);
        });
        let c_no_cap = new_connection(None, None, std::ptr::null_mut(), |on_ev, on_disc| {
            let cl = Client::from_stream(c_stream, "ffi-test", false, &[], on_ev, on_disc)
                .map_err(|e| e.to_string())?;
            Ok((cl, None))
        })
        .unwrap();
        let o_null_id = call(c_no_cap, 1, std::ptr::null(), 0, 0);
        assert_eq!(o_null_id.err.as_deref(), Some("invalid media id"));
        let bad_utf8 = [0xffu8, 0];
        let o_bad_utf8 = call(c_no_cap, 1, bad_utf8.as_ptr().cast(), 0, 0);
        assert_eq!(o_bad_utf8.err.as_deref(), Some("invalid media id"));
        let o_no_cap = call(c_no_cap, 1, valid_id.as_ptr(), 0, 0);
        assert_eq!(
            o_no_cap.err.as_deref(),
            Some("daemon does not support agent-media")
        );
        unsafe { thurm_disconnect(c_no_cap) };
        server_no_cap.join().unwrap();

        // 3. Client with CAP_AGENT_MEDIA clamps max_bytes and delivers raw bytes + MIME.
        let (c_stream, mut s_stream) = UnixStream::pair().unwrap();
        let expected_bytes = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 1, 2, 3, 4];
        let server_bytes = expected_bytes.clone();
        let server_ok = std::thread::spawn(move || {
            let hello: Envelope = codec::read_message(&mut s_stream).unwrap().unwrap();
            assert!(
                hello_caps(&hello.request).contains(&thurm_proto::CAP_AGENT_MEDIA.to_owned())
            );
            codec::write_message(
                &mut s_stream,
                &ServerMessage::Response {
                    id: hello.id,
                    result: Ok(Response::Hello {
                        version: thurm_proto::PROTOCOL_VERSION,
                        daemon_pid: 1,
                        restored: false,
                        build: "test".into(),
                        capabilities: thurm_proto::CAPABILITIES
                            .iter()
                            .copied()
                            .map(str::to_owned)
                            .collect(),
                    }),
                },
            )
            .unwrap();
            let req_env: Envelope = codec::read_message(&mut s_stream).unwrap().unwrap();
            match req_env.request {
                Request::ReadAgentMedia {
                    pane,
                    id,
                    offset,
                    max_bytes,
                } => {
                    assert_eq!(pane, 7);
                    assert_eq!(id, "a".repeat(64));
                    assert_eq!(offset, 0);
                    assert_eq!(max_bytes, thurm_proto::AGENT_MEDIA_CHUNK_MAX);
                    codec::write_message(
                        &mut s_stream,
                        &ServerMessage::Response {
                            id: req_env.id,
                            result: Ok(Response::AgentMediaChunk(AgentMediaChunk {
                                mime: "image/png".into(),
                                data: server_bytes,
                                total_bytes: 12,
                                eof: true,
                            })),
                        },
                    )
                    .unwrap();
                }
                other => panic!("unexpected request: {other:?}"),
            }
            let _ = codec::read_message::<_, Envelope>(&mut s_stream);
        });
        let c_ok = new_connection(None, None, std::ptr::null_mut(), |on_ev, on_disc| {
            let cl = Client::from_stream(c_stream, "ffi-test", false, &[], on_ev, on_disc)
                .map_err(|e| e.to_string())?;
            Ok((cl, None))
        })
        .unwrap();
        let ok = call(c_ok, 7, valid_id.as_ptr(), 0, u32::MAX);
        assert!(ok.err.is_none(), "{ok:?}");
        assert_eq!(ok.mime.as_deref(), Some("image/png"));
        assert_eq!(ok.data.as_deref(), Some(expected_bytes.as_slice()));
        assert_eq!(ok.total_len, 12);
        assert!(ok.eof);
        unsafe { thurm_disconnect(c_ok) };
        server_ok.join().unwrap();
    }

    fn hello_caps(req: &Request) -> Vec<String> {
        match req {
            Request::Hello { capabilities, .. } => capabilities.clone(),
            other => panic!("expected Hello, got {other:?}"),
        }
    }

    #[test]
    fn permission_and_interrupt_parse_request_gating_and_sanitization() {
        let caps_all = RequestCaps {
            idempotency: true,
            undo_close: true,
            pending_prompt: true,
            permission_actions: true,
            agent_interrupt: true,
            git_diff: true,
            git_diff_scopes: true,
            agent_policy: true,
            nvim_open: true,
            #[cfg(feature = "desktop")]
            program_resume_v2: true,
            tailnet_discover: true,
            host_book_sync: true,
            replay: true,
            share: true,
            presence: true,
            agent_launcher: true,
        };
        let caps_none = RequestCaps::default();

        // Gating when capability is absent.
        assert!(parse_request_str(r#"{"GetPendingPrompt":{"pane":7}}"#, caps_none).is_err());
        assert!(
            parse_request_str(
                r#"{"AnswerPermissionWith":{"pane":7,"prompt":42,"action":"AllowOnce"}}"#,
                caps_none,
            )
            .is_err()
        );
        assert!(
            parse_request_str(
                r#"{"AnswerPermissionWith":{"pane":7,"prompt":42,"action":"AllowForSession"}}"#,
                caps_none,
            )
            .is_err()
        );
        assert!(
            parse_request_str(
                r#"{"AnswerPermissionWith":{"pane":7,"prompt":42,"action":{"DenyWithReason":{"reason":"use rg"}}}}"#,
                caps_none,
            )
            .is_err()
        );
        assert!(parse_request_str(r#"{"InterruptAgent":{"pane":7}}"#, caps_none).is_err());
        assert!(parse_request_str(r#"{"GetPolicyAudit":{}}"#, caps_none).is_err());
        assert!(parse_request_str(r#""ClearPolicyAudit""#, caps_none).is_err());
        assert!(parse_request_str(r#"{"GetPendingPromptV2":{"pane":7}}"#, caps_none).is_err());

        // Accepted when capability is present.
        assert!(matches!(
            parse_request_str(r#"{"GetPendingPrompt":{"pane":7}}"#, caps_all),
            Ok(Request::GetPendingPrompt { pane: 7 })
        ));
        assert!(matches!(
            parse_request_str(r#"{"GetPolicyAudit":{"pane":7,"decision":"deny","limit":20}}"#, caps_all),
            Ok(Request::GetPolicyAudit(thurm_proto::PolicyAuditQuery {
                pane: Some(7),
                decision: Some(thurm_proto::PolicyDecisionKind::Deny),
                limit: Some(20),
            }))
        ));
        assert!(matches!(
            parse_request_str(r#""ClearPolicyAudit""#, caps_all),
            Ok(Request::ClearPolicyAudit)
        ));
        assert!(matches!(
            parse_request_str(r#"{"GetPendingPromptV2":{"pane":7}}"#, caps_all),
            Ok(Request::GetPendingPromptV2 { pane: 7 })
        ));
        assert!(matches!(
            parse_request_str(r#"{"InterruptAgent":{"pane":7}}"#, caps_all),
            Ok(Request::InterruptAgent { pane: 7 })
        ));
        assert!(matches!(
            parse_request_str(
                r#"{"AnswerPermissionWith":{"pane":7,"prompt":42,"action":{"DenyWithReason":{"reason":"  line1\r\nline2\nline3  "}}}}"#,
                caps_all,
            ),
            Ok(Request::AnswerPermissionWith {
                pane: 7,
                prompt: 42,
                action: PermissionAction::DenyWithReason { reason },
            }) if reason == "line1 line2 line3"
        ));

        // Invalid denial reasons rejected: empty/whitespace, C0, DEL, C1, >4096 bytes.
        for bad in [
            "",
            "   \r\n ",
            "bad\x07bell",
            "bad\x1besc",
            "bad\x7fdel",
            "bad\u{0085}nel",
            &"a".repeat(4097),
        ] {
            let json = serde_json::json!({
                "AnswerPermissionWith": {
                    "pane": 7,
                    "prompt": 42,
                    "action": { "DenyWithReason": { "reason": bad } }
                }
            })
            .to_string();
            assert!(
                parse_request_str(&json, caps_all).is_err(),
                "expected rejection for {bad:?}"
            );
        }

        // Exact 4096-byte boundary accepted.
        let ok_4096 = "a".repeat(4096);
        let json = serde_json::json!({
            "AnswerPermissionWith": {
                "pane": 7,
                "prompt": 42,
                "action": { "DenyWithReason": { "reason": ok_4096 } }
            }
        })
        .to_string();
        assert!(parse_request_str(&json, caps_all).is_ok());
    }

    #[test]
    fn permission_and_interrupt_ffi_helpers_respect_capabilities_and_no_downgrade() {
        use std::os::unix::net::UnixStream;
        use thurm_proto::{Envelope, PendingPrompt, ServerMessage, codec};

        unsafe fn take_json(ptr: *mut c_char) -> serde_json::Value {
            assert!(!ptr.is_null());
            let s = unsafe { CStr::from_ptr(ptr) }.to_str().unwrap().to_owned();
            unsafe { thurm_string_free(ptr) };
            serde_json::from_str(&s).unwrap_or_else(|e| panic!("invalid JSON {s:?}: {e}"))
        }

        // 1. Null client contracts.
        assert!(!unsafe { thurm_supports_pending_prompt(std::ptr::null_mut()) });
        assert!(!unsafe { thurm_supports_permission_actions(std::ptr::null_mut()) });
        assert!(!unsafe { thurm_supports_agent_interrupt(std::ptr::null_mut()) });
        assert!(unsafe { thurm_get_pending_prompt(std::ptr::null_mut(), 1) }.is_null());
        assert!(
            unsafe {
                thurm_answer_permission_with(
                    std::ptr::null_mut(),
                    1,
                    2,
                    c"allow_once".as_ptr(),
                    std::ptr::null(),
                )
            }
            .is_null()
        );
        assert!(unsafe { thurm_interrupt_agent(std::ptr::null_mut(), 1) }.is_null());

        // 2. Legacy daemon lacking pending-prompt, permission-actions, agent-interrupt.
        let (c_stream, mut s_stream) = UnixStream::pair().unwrap();
        let legacy_reqs = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
        let legacy_log = legacy_reqs.clone();
        let legacy_server = std::thread::spawn(move || {
            while let Ok(Some(env)) = codec::read_message::<_, Envelope>(&mut s_stream) {
                let resp = match &env.request {
                    Request::Hello { .. } => Response::Hello {
                        version: thurm_proto::PROTOCOL_VERSION,
                        daemon_pid: 1,
                        restored: false,
                        build: "legacy".into(),
                        capabilities: vec![thurm_proto::CAP_ACTIVE_SIZE.to_owned()],
                    },
                    other => {
                        legacy_log
                            .lock()
                            .push(serde_json::to_value(other).unwrap());
                        Response::Ok
                    }
                };
                if codec::write_message(
                    &mut s_stream,
                    &ServerMessage::Response {
                        id: env.id,
                        result: Ok(resp),
                    },
                )
                .is_err()
                {
                    break;
                }
            }
        });
        let legacy_client = new_connection(None, None, std::ptr::null_mut(), |on_ev, on_disc| {
            let cl = Client::from_stream(c_stream, "ffi-legacy", false, &[], on_ev, on_disc)
                .map_err(|e| e.to_string())?;
            Ok((cl, None))
        })
        .unwrap();

        assert!(!unsafe { thurm_supports_pending_prompt(legacy_client) });
        assert!(!unsafe { thurm_supports_permission_actions(legacy_client) });
        assert!(!unsafe { thurm_supports_agent_interrupt(legacy_client) });

        // Capability errors must return lowercase {"error":...} WITHOUT sending wire frames.
        let v = unsafe { take_json(thurm_get_pending_prompt(legacy_client, 7)) };
        assert!(v.get("error").and_then(|e| e.as_str()).is_some(), "{v}");

        let v = unsafe {
            take_json(thurm_answer_permission_with(
                legacy_client,
                7,
                42,
                c"allow_for_session".as_ptr(),
                std::ptr::null(),
            ))
        };
        assert!(v.get("error").and_then(|e| e.as_str()).is_some(), "{v}");

        let v = unsafe {
            take_json(thurm_answer_permission_with(
                legacy_client,
                7,
                42,
                c"deny_with_reason".as_ptr(),
                c"use rg".as_ptr(),
            ))
        };
        assert!(v.get("error").and_then(|e| e.as_str()).is_some(), "{v}");

        let v = unsafe { take_json(thurm_interrupt_agent(legacy_client, 7)) };
        assert!(v.get("error").and_then(|e| e.as_str()).is_some(), "{v}");

        assert!(
            legacy_reqs.lock().is_empty(),
            "legacy capability refusals must not emit wire frames"
        );

        // Plain allow_once and deny fall back cleanly to legacy Request::AnswerPermission.
        let v = unsafe {
            take_json(thurm_answer_permission_with(
                legacy_client,
                7,
                42,
                c"allow_once".as_ptr(),
                std::ptr::null(),
            ))
        };
        assert_eq!(v, serde_json::json!("Ok"));
        let v = unsafe {
            take_json(thurm_answer_permission_with(
                legacy_client,
                7,
                43,
                c"deny".as_ptr(),
                std::ptr::null(),
            ))
        };
        assert_eq!(v, serde_json::json!("Ok"));
        assert_eq!(
            *legacy_reqs.lock(),
            vec![
                serde_json::json!({ "AnswerPermission": { "pane": 7, "prompt": 42, "allow": true } }),
                serde_json::json!({ "AnswerPermission": { "pane": 7, "prompt": 43, "allow": false } }),
            ]
        );
        unsafe { thurm_disconnect(legacy_client) };
        legacy_server.join().unwrap();

        // 3. Modern daemon with all capabilities.
        let (c_stream, mut s_stream) = UnixStream::pair().unwrap();
        let modern_reqs = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
        let modern_log = modern_reqs.clone();
        let modern_server = std::thread::spawn(move || {
            while let Ok(Some(env)) = codec::read_message::<_, Envelope>(&mut s_stream) {
                let result = match &env.request {
                    Request::Hello { .. } => {
                        let mut caps: Vec<String> = thurm_proto::CAPABILITIES
                            .iter()
                            .copied()
                            .map(str::to_owned)
                            .collect();
                        caps.push(thurm_proto::CAP_PENDING_PROMPT.to_owned());
                        Ok(Response::Hello {
                            version: thurm_proto::PROTOCOL_VERSION,
                            daemon_pid: 1,
                            restored: false,
                            build: "modern".into(),
                            capabilities: caps,
                        })
                    }
                    Request::GetPendingPrompt { pane: 7 } => {
                        modern_log
                            .lock()
                            .push(serde_json::to_value(&env.request).unwrap());
                        Ok(Response::PendingPrompt(Some(PendingPrompt {
                            pane: 7,
                            prompt: 42,
                            title: "Claude Code".into(),
                            body: "Run tool".into(),
                            request: Some("Bash: git status".into()),
                        })))
                    }
                    Request::GetPendingPrompt { .. } => {
                        modern_log
                            .lock()
                            .push(serde_json::to_value(&env.request).unwrap());
                        Ok(Response::PendingPrompt(None))
                    }
                    Request::AnswerPermissionWith { .. } | Request::InterruptAgent { .. } => {
                        modern_log
                            .lock()
                            .push(serde_json::to_value(&env.request).unwrap());
                        Ok(Response::Ok)
                    }
                    other => panic!("unexpected request: {other:?}"),
                };
                if codec::write_message(
                    &mut s_stream,
                    &ServerMessage::Response { id: env.id, result },
                )
                .is_err()
                {
                    break;
                }
            }
        });
        let modern_client = new_connection(None, None, std::ptr::null_mut(), |on_ev, on_disc| {
            let cl = Client::from_stream(c_stream, "ffi-modern", false, &[], on_ev, on_disc)
                .map_err(|e| e.to_string())?;
            Ok((cl, None))
        })
        .unwrap();

        assert!(unsafe { thurm_supports_pending_prompt(modern_client) });
        assert!(unsafe { thurm_supports_permission_actions(modern_client) });
        assert!(unsafe { thurm_supports_agent_interrupt(modern_client) });

        let v = unsafe { take_json(thurm_get_pending_prompt(modern_client, 7)) };
        assert_eq!(v["PendingPrompt"]["pane"], 7);
        assert_eq!(v["PendingPrompt"]["prompt"], 42);
        assert_eq!(v["PendingPrompt"]["request"], "Bash: git status");

        let v = unsafe { take_json(thurm_get_pending_prompt(modern_client, 8)) };
        assert_eq!(v, serde_json::json!({ "PendingPrompt": null }));

        // Invalid actions & denial reasons rejected without hitting the wire.
        let pre_len = modern_reqs.lock().len();
        let v = unsafe {
            take_json(thurm_answer_permission_with(
                modern_client,
                7,
                42,
                std::ptr::null(),
                std::ptr::null(),
            ))
        };
        assert!(v.get("error").is_some(), "{v}");
        let v = unsafe {
            take_json(thurm_answer_permission_with(
                modern_client,
                7,
                42,
                c"deny_with_reason".as_ptr(),
                c"bad\u{0085}reason".as_ptr(),
            ))
        };
        assert!(v.get("error").is_some(), "{v}");
        let v = unsafe {
            take_json(thurm_answer_permission_with(
                modern_client,
                7,
                42,
                c"deny_with_reason".as_ptr(),
                std::ptr::null(),
            ))
        };
        assert!(v.get("error").is_some(), "{v}");
        assert_eq!(modern_reqs.lock().len(), pre_len);

        // Valid extended actions normalize reason and emit AnswerPermissionWith.
        let v = unsafe {
            take_json(thurm_answer_permission_with(
                modern_client,
                7,
                42,
                c"allow_for_session".as_ptr(),
                std::ptr::null(),
            ))
        };
        assert_eq!(v, serde_json::json!("Ok"));
        let v = unsafe {
            take_json(thurm_answer_permission_with(
                modern_client,
                7,
                42,
                c"deny_with_reason".as_ptr(),
                c"  use\r\nrg instead  ".as_ptr(),
            ))
        };
        assert_eq!(v, serde_json::json!("Ok"));
        let v = unsafe { take_json(thurm_interrupt_agent(modern_client, 7)) };
        assert_eq!(v, serde_json::json!("Ok"));

        let sent = modern_reqs.lock().clone();
        assert_eq!(
            &sent[pre_len..],
            &[
                serde_json::json!({
                    "AnswerPermissionWith": {
                        "pane": 7,
                        "prompt": 42,
                        "action": "AllowForSession"
                    }
                }),
                serde_json::json!({
                    "AnswerPermissionWith": {
                        "pane": 7,
                        "prompt": 42,
                        "action": { "DenyWithReason": { "reason": "use rg instead" } }
                    }
                }),
                serde_json::json!({ "InterruptAgent": { "pane": 7 } }),
            ]
        );
        unsafe { thurm_disconnect(modern_client) };
        modern_server.join().unwrap();
    }

    #[test]
    fn git_diff_and_commits_parse_request_gating_and_commit_ref_validation() {
        let caps_all = RequestCaps {
            idempotency: true,
            undo_close: true,
            pending_prompt: true,
            permission_actions: true,
            agent_interrupt: true,
            git_diff: true,
            git_diff_scopes: true,
            agent_policy: true,
            nvim_open: true,
            #[cfg(feature = "desktop")]
            program_resume_v2: true,
            tailnet_discover: true,
            host_book_sync: true,
            replay: true,
            share: true,
            presence: true,
            agent_launcher: true,
        };
        let caps_legacy_diff = RequestCaps {
            git_diff_scopes: false,
            ..caps_all
        };
        let caps_none = RequestCaps::default();

        // Fail closed when capabilities are absent.
        assert!(parse_request_str(r#"{"GitDiff":{"pane":4}}"#, caps_none).is_err());
        assert!(
            parse_request_str(r#"{"GitDiffScoped":{"pane":4,"scope":"working"}}"#, caps_none)
                .is_err()
        );
        assert!(
            parse_request_str(
                r#"{"GitDiffScoped":{"pane":4,"scope":"working"}}"#,
                caps_legacy_diff
            )
            .is_err()
        );
        assert!(
            parse_request_str(
                r#"{"GitDiffScoped":{"pane":4,"scope":"staged"}}"#,
                caps_legacy_diff
            )
            .is_err()
        );
        assert!(parse_request_str(r#"{"GitCommits":{"pane":4,"limit":10}}"#, caps_none).is_err());
        assert!(
            parse_request_str(r#"{"GitCommits":{"pane":4,"limit":10}}"#, caps_legacy_diff).is_err()
        );

        // Legacy `git-diff` allows plain Request::GitDiff.
        assert!(matches!(
            parse_request_str(r#"{"GitDiff":{"pane":4}}"#, caps_legacy_diff),
            Ok(Request::GitDiff { pane: 4 })
        ));

        // Modern `git-diff-scopes` normalizes and validates commit refs.
        assert!(matches!(
            parse_request_str(
                r#"{"GitDiffScoped":{"pane":4,"scope":{"commit":{"rev":"  HEAD~1  "}}}}"#,
                caps_all
            ),
            Ok(Request::GitDiffScoped {
                pane: 4,
                scope: GitDiffScope::Commit { rev: Some(r) },
            }) if r == "HEAD~1"
        ));
        assert!(matches!(
            parse_request_str(
                r#"{"GitDiffScoped":{"pane":4,"scope":{"commit":{"rev":"   "}}}}"#,
                caps_all
            ),
            Ok(Request::GitDiffScoped {
                pane: 4,
                scope: GitDiffScope::Commit { rev: None },
            })
        ));
        assert!(matches!(
            parse_request_str(r#"{"GitCommits":{"pane":4,"limit":25}}"#, caps_all),
            Ok(Request::GitCommits {
                pane: 4,
                limit: Some(25),
            })
        ));

        // Reject dangerous / invalid commit refs.
        let long_ref = "a".repeat(257);
        for bad in [
            "--output=/tmp/x",
            "-n",
            "main..feature",
            "HEAD~1 extra",
            "HEAD\n--flag",
            "HEAD\x00",
            &long_ref,
        ] {
            let json = serde_json::json!({
                "GitDiffScoped": {
                    "pane": 4,
                    "scope": { "commit": { "rev": bad } }
                }
            })
            .to_string();
            let err = parse_request_str(&json, caps_all).unwrap_err();
            assert_eq!(err, "Invalid commit reference.", "for {bad:?}");
        }
    }

    #[test]
    fn git_diff_and_commits_ffi_exports_capability_fallback_and_async() {
        use std::os::unix::net::UnixStream;
        use thurm_proto::{Envelope, GitCommitInfo, GitDiff, GitDiffFile, GitFileStatus, ServerMessage, codec};

        unsafe fn take_json(ptr: *mut c_char) -> serde_json::Value {
            assert!(!ptr.is_null());
            let s = unsafe { CStr::from_ptr(ptr) }.to_str().unwrap().to_owned();
            unsafe { thurm_string_free(ptr) };
            serde_json::from_str(&s).unwrap_or_else(|e| panic!("invalid JSON {s:?}: {e}"))
        }

        unsafe extern "C" fn collect_cb(ctx: *mut c_void, json: *mut c_char) {
            let tx = unsafe { Box::from_raw(ctx as *mut std::sync::mpsc::Sender<serde_json::Value>) };
            let val = unsafe { take_json(json) };
            let _ = tx.send(val);
        }

        let call_diff_async = |c: *mut thurm_client, pane: u64, scope: Option<&CStr>, timeout_ms: u64| -> serde_json::Value {
            let (tx, rx) = std::sync::mpsc::channel();
            unsafe {
                thurm_git_diff_scoped_async(
                    c,
                    pane,
                    scope.map_or(std::ptr::null(), CStr::as_ptr),
                    timeout_ms,
                    Some(collect_cb),
                    Box::into_raw(Box::new(tx)) as *mut c_void,
                );
            }
            rx.recv_timeout(std::time::Duration::from_secs(2))
                .expect("async diff callback not invoked")
        };

        let call_commits_async = |c: *mut thurm_client, pane: u64, limit: u32, timeout_ms: u64| -> serde_json::Value {
            let (tx, rx) = std::sync::mpsc::channel();
            unsafe {
                thurm_git_commits_async(
                    c,
                    pane,
                    limit,
                    timeout_ms,
                    Some(collect_cb),
                    Box::into_raw(Box::new(tx)) as *mut c_void,
                );
            }
            rx.recv_timeout(std::time::Duration::from_secs(2))
                .expect("async commits callback not invoked")
        };

        // 1. Null client checks (sync + async).
        assert!(!unsafe { thurm_supports_git_diff(std::ptr::null_mut()) });
        assert!(!unsafe { thurm_supports_git_diff_scopes(std::ptr::null_mut()) });
        let v = unsafe { take_json(thurm_git_diff_scoped(std::ptr::null_mut(), 1, std::ptr::null())) };
        assert!(v.get("error").and_then(|e| e.as_str()).is_some(), "{v}");
        let v = unsafe { take_json(thurm_git_commits(std::ptr::null_mut(), 1, 20)) };
        assert!(v.get("error").and_then(|e| e.as_str()).is_some(), "{v}");
        let v = call_diff_async(std::ptr::null_mut(), 1, None, 0);
        assert!(v.get("error").and_then(|e| e.as_str()).is_some(), "{v}");
        let v = call_commits_async(std::ptr::null_mut(), 1, 20, 0);
        assert!(v.get("error").and_then(|e| e.as_str()).is_some(), "{v}");

        let spawn_mock = |caps: Vec<String>| {
            let (c_stream, mut s_stream) = UnixStream::pair().unwrap();
            let reqs = Arc::new(Mutex::new(Vec::<Request>::new()));
            let reqs_log = reqs.clone();
            let server = std::thread::spawn(move || {
                while let Ok(Some(env)) = codec::read_message::<_, Envelope>(&mut s_stream) {
                    let resp = match &env.request {
                        Request::Hello { .. } => Response::Hello {
                            version: thurm_proto::PROTOCOL_VERSION,
                            daemon_pid: 1,
                            restored: false,
                            build: "mock".into(),
                            capabilities: caps.clone(),
                        },
                        Request::GitDiff { .. } | Request::GitDiffScoped { .. } => {
                            reqs_log.lock().push(env.request.clone());
                            Response::GitDiff(GitDiff {
                                root: "/tmp/repo".into(),
                                branch: "main".into(),
                                files: vec![GitDiffFile {
                                    path: "src/lib.rs".into(),
                                    old_path: None,
                                    status: GitFileStatus::Modified,
                                    added: 2,
                                    removed: 1,
                                    patch: "@@ -1 +1,2 @@\n-a\n+a\n+b\n".into(),
                                    binary: false,
                                    truncated: false,
                                }],
                                truncated: false,
                            })
                        }
                        Request::GitCommits { .. } => {
                            reqs_log.lock().push(env.request.clone());
                            Response::GitCommits(vec![GitCommitInfo {
                                oid: "0123456789abcdef0123456789abcdef01234567".into(),
                                short_oid: "0123456".into(),
                                summary: "feat: diff".into(),
                                author: "Test".into(),
                                timestamp: 1_700_000_000,
                            }])
                        }
                        other => {
                            reqs_log.lock().push(other.clone());
                            Response::Ok
                        }
                    };
                    if codec::write_message(
                        &mut s_stream,
                        &ServerMessage::Response {
                            id: env.id,
                            result: Ok(resp),
                        },
                    )
                    .is_err()
                    {
                        break;
                    }
                }
            });
            let c = new_connection(None, None, std::ptr::null_mut(), |on_ev, on_disc| {
                let cl = Client::from_stream(c_stream, "ffi-diff", false, &[], on_ev, on_disc)
                    .map_err(|e| e.to_string())?;
                Ok((cl, None))
            })
            .unwrap();
            (c, reqs, server)
        };

        // 2. Legacy daemon without git-diff or git-diff-scopes.
        let (no_diff_c, no_diff_reqs, no_diff_srv) =
            spawn_mock(vec![thurm_proto::CAP_ACTIVE_SIZE.to_owned()]);
        assert!(!unsafe { thurm_supports_git_diff(no_diff_c) });
        assert!(!unsafe { thurm_supports_git_diff_scopes(no_diff_c) });
        let v = call_diff_async(no_diff_c, 7, None, 0);
        assert!(v.get("error").is_some(), "{v}");
        let v = call_commits_async(no_diff_c, 7, 20, 0);
        assert!(v.get("error").is_some(), "{v}");
        assert!(no_diff_reqs.lock().is_empty());
        unsafe { thurm_disconnect(no_diff_c) };
        no_diff_srv.join().unwrap();

        // 3. Legacy daemon with CAP_GIT_DIFF only (no CAP_GIT_DIFF_SCOPES).
        let (legacy_c, legacy_reqs, legacy_srv) = spawn_mock(vec![
            thurm_proto::CAP_ACTIVE_SIZE.to_owned(),
            thurm_proto::CAP_GIT_DIFF.to_owned(),
        ]);
        assert!(unsafe { thurm_supports_git_diff(legacy_c) });
        assert!(!unsafe { thurm_supports_git_diff_scopes(legacy_c) });

        // Working scope (NULL or "working") falls back to Request::GitDiff.
        let v = call_diff_async(legacy_c, 7, None, 0);
        assert_eq!(v["GitDiff"]["branch"], "main");
        let v = unsafe { take_json(thurm_git_diff_scoped(legacy_c, 8, c"\"working\"".as_ptr())) };
        assert_eq!(v["GitDiff"]["root"], "/tmp/repo");

        // Scoped diffs and commits fail closed without sending wire frames.
        for bad_scope in [c"\"staged\"", c"\"unstaged\"", c"{\"commit\":{}}"] {
            let v = call_diff_async(legacy_c, 7, Some(bad_scope), 0);
            assert!(v.get("error").is_some(), "{v}");
        }
        let v = call_commits_async(legacy_c, 7, 20, 0);
        assert!(v.get("error").is_some(), "{v}");
        assert!(matches!(
            legacy_reqs.lock().as_slice(),
            [Request::GitDiff { pane: 7 }, Request::GitDiff { pane: 8 }]
        ));
        unsafe { thurm_disconnect(legacy_c) };
        legacy_srv.join().unwrap();

        // 4. Modern daemon with CAP_GIT_DIFF + CAP_GIT_DIFF_SCOPES.
        let (modern_c, modern_reqs, modern_srv) = spawn_mock(
            thurm_proto::CAPABILITIES
                .iter()
                .map(|c| (*c).to_owned())
                .collect(),
        );
        assert!(unsafe { thurm_supports_git_diff(modern_c) });
        assert!(unsafe { thurm_supports_git_diff_scopes(modern_c) });

        // Invalid JSON / invalid commit refs fail closed before wire dispatch.
        assert!(call_diff_async(modern_c, 7, Some(c"not-json"), 0).get("error").is_some());
        assert!(
            call_diff_async(modern_c, 7, Some(c"{\"commit\":{\"rev\":\"--flag\"}}"), 0)
                .get("error")
                .is_some()
        );
        assert!(
            call_diff_async(modern_c, 7, Some(c"{\"commit\":{\"rev\":\"a..b\"}}"), 0)
                .get("error")
                .is_some()
        );
        assert!(modern_reqs.lock().is_empty());

        let v = call_diff_async(modern_c, 7, None, 0);
        assert_eq!(v["GitDiff"]["files"][0]["path"], "src/lib.rs");
        let v = call_diff_async(modern_c, 7, Some(c"\"staged\""), 5000);
        assert_eq!(v["GitDiff"]["branch"], "main");
        let v = call_diff_async(modern_c, 7, Some(c"\"unstaged\""), 0);
        assert_eq!(v["GitDiff"]["branch"], "main");
        let v = unsafe {
            take_json(thurm_git_diff_scoped(
                modern_c,
                7,
                c"{\"commit\":{\"rev\":\"  HEAD~1  \"}}".as_ptr(),
            ))
        };
        assert_eq!(v["GitDiff"]["branch"], "main");

        let v = call_commits_async(modern_c, 7, 0, 0);
        assert_eq!(v["GitCommits"][0]["short_oid"], "0123456");
        let v = unsafe { take_json(thurm_git_commits(modern_c, 7, 100)) };
        assert_eq!(v["GitCommits"][0]["oid"], "0123456789abcdef0123456789abcdef01234567");

        assert!(matches!(
            modern_reqs.lock().as_slice(),
            [
                Request::GitDiffScoped {
                    pane: 7,
                    scope: GitDiffScope::Working,
                },
                Request::GitDiffScoped {
                    pane: 7,
                    scope: GitDiffScope::Staged,
                },
                Request::GitDiffScoped {
                    pane: 7,
                    scope: GitDiffScope::Unstaged,
                },
                Request::GitDiffScoped {
                    pane: 7,
                    scope: GitDiffScope::Commit { rev: Some(r) },
                },
                Request::GitCommits {
                    pane: 7,
                    limit: None,
                },
                Request::GitCommits {
                    pane: 7,
                    limit: Some(50),
                },
            ] if r == "HEAD~1"
        ));
        unsafe { thurm_disconnect(modern_c) };
        modern_srv.join().unwrap();
    }

    #[test]
    fn connect_to_advertises_agent_policy_capability() {
        use std::os::unix::net::UnixListener;

        let dir = short_socket_dir("cp");
        let sock = dir.join("thurm.sock");
        let listener = UnixListener::bind(&sock).unwrap();

        let server = std::thread::spawn(move || {
            let (mut s_stream, _) = listener.accept().unwrap();
            let hello: thurm_proto::Envelope =
                thurm_proto::codec::read_message(&mut s_stream).unwrap().unwrap();
            let caps = hello_caps(&hello.request);
            assert_eq!(
                caps.iter()
                    .filter(|c| c.as_str() == thurm_proto::CAP_AGENT_POLICY)
                    .count(),
                1,
                "expected CAP_AGENT_POLICY once in Hello caps: {caps:?}"
            );
            assert!(caps.contains(&thurm_proto::CAP_PENDING_PROMPT.to_owned()));
            thurm_proto::codec::write_message(
                &mut s_stream,
                &thurm_proto::ServerMessage::Response {
                    id: hello.id,
                    result: Ok(Response::Hello {
                        version: thurm_proto::PROTOCOL_VERSION,
                        daemon_pid: 1,
                        restored: false,
                        build: "test".into(),
                        capabilities: thurm_proto::CAPABILITIES
                            .iter()
                            .copied()
                            .map(str::to_owned)
                            .collect(),
                    }),
                },
            )
            .unwrap();
            let _ = thurm_proto::codec::read_message::<_, thurm_proto::Envelope>(&mut s_stream);
        });

        let c_sock = CString::new(sock.to_str().unwrap()).unwrap();
        let mut err: *mut c_char = std::ptr::null_mut();
        let client = unsafe {
            thurm_connect_socket(
                c_sock.as_ptr(),
                std::ptr::null(),
                c"ffi-cap-test".as_ptr(),
                None,
                None,
                std::ptr::null_mut(),
                &mut err,
            )
        };
        assert!(!client.is_null());
        if !err.is_null() {
            unsafe { thurm_string_free(err) };
        }
        assert!(unsafe {
            thurm_has_capability(client, c"agent-policy".as_ptr())
        });
        unsafe { thurm_disconnect(client) };
        server.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn agent_policy_ffi_validates_pointers_and_mobile_stub() {
        let null_err = unsafe { thurm_agent_policy_save(std::ptr::null()) };
        assert!(!null_err.is_null());
        let null_msg = unsafe { CStr::from_ptr(null_err) }.to_str().unwrap().to_owned();
        unsafe { thurm_string_free(null_err) };
        #[cfg(feature = "mobile")]
        assert_eq!(null_msg, "unsupported on mobile");
        #[cfg(not(feature = "mobile"))]
        assert!(null_msg.contains("null"), "{null_msg}");

        let bad_utf8 = [0xffu8, 0];
        let utf8_err = unsafe { thurm_agent_policy_save(bad_utf8.as_ptr().cast()) };
        assert!(!utf8_err.is_null());
        let utf8_msg = unsafe { CStr::from_ptr(utf8_err) }.to_str().unwrap().to_owned();
        unsafe { thurm_string_free(utf8_err) };
        #[cfg(feature = "mobile")]
        assert_eq!(utf8_msg, "unsupported on mobile");
        #[cfg(not(feature = "mobile"))]
        assert!(utf8_msg.contains("UTF-8"), "{utf8_msg}");
    }

    #[cfg(not(feature = "mobile"))]
    #[test]
    fn agent_policy_json_and_save_enforce_validation_floor_and_symlinks() {
        let dir = std::env::temp_dir().join(format!("thurm-ffi-policy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cfg_path = dir.join("config.toml");
        let overlay_path = dir.join("settings.toml");

        std::fs::write(
            &cfg_path,
            r#"
[agents.policy]
default = "escalate"

[[agents.policy.rules]]
name = "deny-sudo"
action = "deny"
tools = ["Bash"]
command_glob = "sudo *"
"#,
        )
        .unwrap();

        let initial: serde_json::Value =
            serde_json::from_str(&agent_policy_json_for(&cfg_path)).unwrap();
        assert_eq!(initial["default"], "escalate");
        assert_eq!(initial["audit_enabled"], true);
        assert_eq!(initial["audit_max_entries"], 1000);
        assert_eq!(initial["source"], "file");
        assert_eq!(initial["locked_default"], "escalate");
        assert_eq!(initial["file_deny_rules"].as_array().unwrap().len(), 1);
        assert_eq!(initial["file_deny_rules"][0]["name"], "deny-sudo");
        assert!(initial["rules"].as_array().unwrap().is_empty());

        // Reject default = "allow", invalid regex, empty selector, unknown field, and relaxing floor.
        for bad_json in [
            r#"{"default":"allow","audit_enabled":true,"audit_max_entries":1000,"rules":[]}"#,
            r#"{"default":"escalate","audit_enabled":true,"audit_max_entries":1000,"rules":[{"name":"bad","action":"allow","tools":["Bash"],"command_regex":"["}]}"#,
            r#"{"default":"escalate","audit_enabled":true,"audit_max_entries":1000,"rules":[{"name":"empty","action":"ask"}]}"#,
            r#"{"default":"escalate","audit_enabled":true,"audit_max_entries":1000,"rules":[],"unknown_field":1}"#,
            r#"{"default":"ask","audit_enabled":true,"audit_max_entries":1000,"rules":[]}"#,
        ] {
            assert!(
                agent_policy_save_for(&cfg_path, bad_json).is_err(),
                "expected rejection for {bad_json}"
            );
        }
        assert!(!overlay_path.exists());

        // Valid save writes settings.toml privately (0o600) and surfaces overlay source + rules.
        let good_json = serde_json::json!({
            "default": "deny",
            "audit_enabled": false,
            "audit_max_entries": 250,
            "rules": [{
                "name": "allow-read",
                "action": "allow",
                "tools": ["Read"]
            }]
        })
        .to_string();
        agent_policy_save_for(&cfg_path, &good_json).unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&overlay_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        let after: serde_json::Value =
            serde_json::from_str(&agent_policy_json_for(&cfg_path)).unwrap();
        assert_eq!(after["default"], "deny");
        assert_eq!(after["audit_enabled"], false);
        assert_eq!(after["audit_max_entries"], 250);
        assert_eq!(after["source"], "overlay");
        assert_eq!(after["locked_default"], "escalate");
        assert_eq!(after["file_deny_rules"].as_array().unwrap().len(), 1);
        assert_eq!(after["file_deny_rules"][0]["name"], "deny-sudo");
        assert_eq!(after["rules"].as_array().unwrap().len(), 1);
        assert_eq!(after["rules"][0]["name"], "allow-read");

        // Symlinked settings.toml is refused by replace_file_private (O_NOFOLLOW).
        #[cfg(unix)]
        {
            let target = dir.join("elsewhere.toml");
            std::fs::write(&target, "").unwrap();
            std::fs::remove_file(&overlay_path).unwrap();
            std::os::unix::fs::symlink(&target, &overlay_path).unwrap();
            assert!(agent_policy_save_for(&cfg_path, &good_json).is_err());
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn command_blocks_ffi_null_safety_osc_lifecycle_fold_fire_frame_and_sgr8() {
        use thurm_proto::{Envelope, ServerMessage, codec};

        // 1. Null-pointer safety on all 5 command-block C ABI entrypoints.
        unsafe {
            assert!(thurm_pane_blocks_json(std::ptr::null_mut(), 1).is_null());
            assert_eq!(thurm_pane_block_toggle_fold(std::ptr::null_mut(), 1, 1), -1);
            assert!(!thurm_pane_block_set_folded(std::ptr::null_mut(), 1, 1, true));
            assert!(thurm_pane_block_output_text(std::ptr::null_mut(), 1, 1, 0).is_null());
            assert!(thurm_pane_block_failure_context_json(std::ptr::null_mut(), 1, 1).is_null());
            assert_eq!(thurm_pane_flow_generation(std::ptr::null_mut(), 1), 0);
            assert!(thurm_pane_flow_cards_json(std::ptr::null_mut(), 1).is_null());
        }

        let (client_stream, server_stream) = std::os::unix::net::UnixStream::pair().unwrap();
        let server = std::thread::spawn(move || {
            let mut peer = server_stream;
            let hello: Envelope = codec::read_message(&mut peer).unwrap().unwrap();
            codec::write_message(
                &mut peer,
                &ServerMessage::Response {
                    id: hello.id,
                    result: Ok(Response::Hello {
                        version: thurm_proto::PROTOCOL_VERSION,
                        daemon_pid: 1,
                        restored: false,
                        build: String::new(),
                        capabilities: vec![thurm_proto::CAP_ACTIVE_SIZE.to_owned()],
                    }),
                },
            )
            .unwrap();
            while let Ok(Some(_env)) = codec::read_message::<_, Envelope>(&mut peer) {}
        });

        struct FrameProbe {
            shared: std::sync::Mutex<Option<Arc<Shared>>>,
            frames: Mutex<Vec<(PaneId, bool)>>,
        }
        unsafe extern "C" fn on_frame(ctx: *mut c_void, pane: u64) {
            let probe = unsafe { &*ctx.cast::<FrameProbe>() };
            let lock_free = probe
                .shared
                .lock()
                .unwrap()
                .as_ref()
                .and_then(|s| s.local_entry(pane))
                .is_some_and(|e| e.pane.try_lock().is_some());
            probe.frames.lock().push((pane, lock_free));
        }
        unsafe extern "C" fn on_drop(ctx: *mut c_void) {
            drop(unsafe { Box::from_raw(ctx.cast::<FrameProbe>()) });
        }

        let probe_ptr: *mut FrameProbe = Box::into_raw(Box::new(FrameProbe {
            shared: std::sync::Mutex::new(None),
            frames: Mutex::new(Vec::new()),
        }));
        let client = new_connection(None, Some(on_frame), probe_ptr.cast(), |on_ev, on_disc| {
            Client::from_stream(client_stream, "test-blocks", true, &[], on_ev, on_disc)
                .map(|c| (c, None))
                .map_err(|e| e.to_string())
        })
        .unwrap();
        unsafe { thurm_client_set_ctx_drop(client, Some(on_drop)) };

        let c = unsafe { client_ref(client) }.unwrap();
        unsafe {
            *(*probe_ptr).shared.lock().unwrap() = Some(Arc::clone(&c.shared));
        }

        // Missing pane returns NULL / -1 / false.
        unsafe {
            assert!(thurm_pane_blocks_json(client, 99).is_null());
            assert_eq!(thurm_pane_block_toggle_fold(client, 99, 1), -1);
            assert!(!thurm_pane_block_set_folded(client, 99, 1, true));
            assert!(thurm_pane_block_output_text(client, 99, 1, 0).is_null());
            assert!(thurm_pane_block_failure_context_json(client, 99, 1).is_null());
        }

        let size = PaneSize {
            cols: 60,
            rows: 10,
            cell_width: 8,
            cell_height: 16,
        };
        let mut term = Terminal::new(size, EngineConfig::default());

        // Set cwd via OSC 7.
        term.advance(b"\x1b]7;file://localhost/tmp/work\x07");

        // Block 1: zero-output command `true` (exit 0).
        term.advance(b"\x1b]133;A\x07$ \x1b]133;B\x07true\r\n");
        term.advance(b"\x1b]633;E;true\x07\x1b]133;C\x07\x1b]133;D;0\x07");

        // Block 2: multi-line failed command with SGR 8 concealed output and bidi override in 633;E.
        term.advance(b"\x1b]133;A\x07$ \x1b]133;B\x07run-job\r\n");
        term.advance(b"\x1b]633;E;run-job \xe2\x80\xae--flag\x07\x1b]133;C\x07");
        term.advance(b"line1 \x1b[8mSECRET_OUT\x1b[28m tail1\r\n");
        term.advance(b"line2 error detail\r\n");
        term.advance(b"line3 final\r\n");
        term.advance(b"\x1b]133;D;2\x07");

        // Block 3: fallback command extraction without 633;E, containing SGR 8 in typed command + >120 lines output.
        term.advance(b"\x1b]133;A\x07$ \x1b]133;B\x07echo \x1b[8mSECRET_CMD\x1b[28m ok\r\n");
        term.advance(b"\x1b]133;C\x07");
        for i in 0..140 {
            term.advance(format!("row-{i}\r\n").as_bytes());
        }
        term.advance(b"\x1b]133;D;1\x07");

        let entry = LocalEntry::new(LocalPane {
            term,
            view: ClientView::new(),
            seq: None,
        });
        c.shared.locals.lock().insert(1, entry);

        let take_json = |ptr: *mut c_char| -> serde_json::Value {
            assert!(!ptr.is_null());
            let s = unsafe { CStr::from_ptr(ptr) }.to_str().unwrap().to_owned();
            unsafe { thurm_string_free(ptr) };
            serde_json::from_str(&s).unwrap()
        };
        let take_str = |ptr: *mut c_char| -> String {
            assert!(!ptr.is_null());
            let s = unsafe { CStr::from_ptr(ptr) }.to_str().unwrap().to_owned();
            unsafe { thurm_string_free(ptr) };
            s
        };

        // Verify unknown block_id returns -1 / false / NULL.
        unsafe {
            assert_eq!(thurm_pane_block_toggle_fold(client, 1, 999_999), -1);
            assert!(!thurm_pane_block_set_folded(client, 1, 999_999, true));
            assert!(thurm_pane_block_output_text(client, 1, 999_999, 0).is_null());
            assert!(thurm_pane_block_failure_context_json(client, 1, 999_999).is_null());
        }

        let blocks = take_json(unsafe { thurm_pane_blocks_json(client, 1) });
        let arr = blocks.as_array().unwrap();
        assert_eq!(arr.len(), 3, "got {blocks}");

        let b1 = &arr[0];
        let b1_id = b1["id"].as_u64().unwrap();
        assert_eq!(b1["phase"], "finished");
        assert_eq!(b1["command"], "true");
        assert_eq!(b1["exit_code"], 0);
        assert_eq!(b1["total_output_lines"], 0);
        assert_eq!(b1["hidden_output_lines"], 0);
        assert_eq!(b1["folded"], false);

        let b2 = &arr[1];
        let b2_id = b2["id"].as_u64().unwrap();
        assert_eq!(b2["phase"], "finished");
        assert_eq!(b2["command"], "run-job --flag");
        assert_eq!(b2["exit_code"], 2);
        assert!(b2["duration_ms"].as_u64().is_some());
        assert_eq!(b2["total_output_lines"], 3);
        assert_eq!(b2["hidden_output_lines"], 0);
        assert_eq!(b2["folded"], false);
        assert!(b2["prompt_abs_row"].as_u64().is_some());
        assert!(b2["command_abs_row"].as_u64().is_some());
        assert!(b2["output_abs_row"].as_u64().is_some());
        assert!(b2["end_abs_row"].as_u64().is_some());

        let b3 = &arr[2];
        let b3_id = b3["id"].as_u64().unwrap();
        let b3_cmd = b3["command"].as_str().unwrap();
        assert!(b3_cmd.contains("echo"), "got {b3_cmd:?}");
        assert!(b3_cmd.contains("ok"), "got {b3_cmd:?}");
        assert!(!b3_cmd.contains("SECRET_CMD"), "SGR 8 leaked in command: {b3_cmd:?}");
        assert_eq!(b3["exit_code"], 1);

        // Zero-output block cannot fold and does not fire frame.
        assert_eq!(unsafe { thurm_pane_block_toggle_fold(client, 1, b1_id) }, -1);
        assert!(!unsafe { thurm_pane_block_set_folded(client, 1, b2_id, false) });
        assert!(unsafe { &*probe_ptr }.frames.lock().is_empty());

        // Fold block 2 via toggle -> returns 1 and fires frame outside LocalPane lock.
        assert_eq!(unsafe { thurm_pane_block_toggle_fold(client, 1, b2_id) }, 1);
        let after_fold = take_json(unsafe { thurm_pane_blocks_json(client, 1) });
        assert_eq!(after_fold[1]["folded"], true);
        assert_eq!(after_fold[1]["total_output_lines"], 3);
        assert_eq!(after_fold[1]["hidden_output_lines"], 3);

        // Idempotent set_folded(true) returns false without extra frame; set_folded(false) unfolds.
        assert!(!unsafe { thurm_pane_block_set_folded(client, 1, b2_id, true) });
        assert!(unsafe { thurm_pane_block_set_folded(client, 1, b2_id, false) });
        let after_unfold = take_json(unsafe { thurm_pane_blocks_json(client, 1) });
        assert_eq!(after_unfold[1]["folded"], false);
        assert_eq!(after_unfold[1]["hidden_output_lines"], 0);

        // Output extraction blanks SGR 8 and respects max_bytes cap.
        let out_full = take_str(unsafe { thurm_pane_block_output_text(client, 1, b2_id, 0) });
        assert!(out_full.contains("line1"), "got {out_full:?}");
        assert!(out_full.contains("tail1"), "got {out_full:?}");
        assert!(out_full.contains("line2 error detail"), "got {out_full:?}");
        assert!(out_full.contains("line3 final"), "got {out_full:?}");
        assert!(!out_full.contains("SECRET_OUT"), "SGR 8 leaked in output: {out_full:?}");

        let out_capped = take_str(unsafe { thurm_pane_block_output_text(client, 1, b2_id, 10) });
        assert!(out_capped.len() <= 10, "cap violated: {out_capped:?}");

        // Failure context JSON blanks SGR 8, preserves exit_code/cwd, and sets truncated when >120 lines.
        let fail2 = take_json(unsafe { thurm_pane_block_failure_context_json(client, 1, b2_id) });
        assert_eq!(fail2["id"], b2_id);
        assert_eq!(fail2["command"], "run-job --flag");
        assert_eq!(fail2["exit_code"], 2);
        assert_eq!(fail2["cwd"], "/tmp/work");
        assert_eq!(fail2["truncated"], false);
        let tail2 = fail2["output_tail"].as_str().unwrap();
        assert!(tail2.contains("line2 error detail"), "got {tail2:?}");
        assert!(!tail2.contains("SECRET_OUT"), "SGR 8 leaked in failure context: {tail2:?}");

        let fail3 = take_json(unsafe { thurm_pane_block_failure_context_json(client, 1, b3_id) });
        assert_eq!(fail3["truncated"], true);
        let tail3 = fail3["output_tail"].as_str().unwrap();
        assert!(tail3.contains("row-139"), "got {tail3:?}");
        assert!(!tail3.contains("row-0\n"), "older rows should be truncated: {tail3:?}");
        assert!(!fail3["command"].as_str().unwrap().contains("SECRET_CMD"));

        // Emit a flow card through the production grid publish path (no manual sync calls).
        let publish_frame = || {
            let mut info = thurm_grid_info::default();
            let mut cells: *const thurm_cell = std::ptr::null();
            let locked = unsafe { thurm_grid_lock(client, 1, &mut info, &mut cells) };
            assert!(locked);
            unsafe { thurm_grid_unlock(client, 1) };
        };
        publish_frame();
        let flow_gen_before = unsafe { thurm_pane_flow_generation(client, 1) };
        {
            let local = c.shared.local_entry(1).unwrap();
            let mut guard = local.pane.lock();
            let flow_apc = thurm_term::encode_flow_apc_frame(
                br#"{"v":1,"id":"f1","title":"Check","icon":"checkmark.circle","nodes":[{"kind":"badge","text":"ok","tone":"success"}]}"#,
            );
            guard.as_mut().unwrap().term.advance(&flow_apc);
        }
        publish_frame();
        let flow_gen_with_card = unsafe { thurm_pane_flow_generation(client, 1) };
        assert_ne!(flow_gen_with_card, flow_gen_before);
        let flow_json = take_json(unsafe { thurm_pane_flow_cards_json(client, 1) });
        assert_eq!(flow_json.as_array().unwrap().len(), 1);
        assert_eq!(flow_json[0]["id"], "f1");
        assert_eq!(flow_json[0]["seq"], 1);
        assert_eq!(flow_json[0]["title"], "Check");
        assert_eq!(flow_json[0]["icon"], "checkmark.circle");
        assert_eq!(flow_json[0]["nodes"][0]["kind"], "badge");
        assert_eq!(flow_json[0]["nodes"][0]["text"], "ok");

        // A card emitted during DEC 2026 synchronized output must NOT be published until release.
        {
            let local = c.shared.local_entry(1).unwrap();
            let mut guard = local.pane.lock();
            let term = &mut guard.as_mut().unwrap().term;
            term.test_freeze_time();
            let mut sync_seq = b"\x1b[?2026h".to_vec();
            sync_seq.extend_from_slice(&thurm_term::encode_flow_apc_frame(
                br#"{"v":1,"id":"sync1","nodes":[{"kind":"text","text":"held"}]}"#,
            ));
            term.advance(&sync_seq);
        }
        publish_frame();
        assert_eq!(unsafe { thurm_pane_flow_generation(client, 1) }, flow_gen_with_card);
        let held_json = take_json(unsafe { thurm_pane_flow_cards_json(client, 1) });
        assert_eq!(held_json.as_array().unwrap().len(), 1);
        {
            let local = c.shared.local_entry(1).unwrap();
            let mut guard = local.pane.lock();
            guard.as_mut().unwrap().term.advance(b"\x1b[?2026l");
        }
        publish_frame();
        let released_json = take_json(unsafe { thurm_pane_flow_cards_json(client, 1) });
        assert_eq!(released_json.as_array().unwrap().len(), 2);

        // Alt-screen returns NULL / -1 / false; exiting alt-screen restores primary blocks & cards.
        {
            let local = c.shared.local_entry(1).unwrap();
            let mut guard = local.pane.lock();
            guard.as_mut().unwrap().term.advance(b"\x1b[?1049h");
        }
        publish_frame();
        unsafe {
            assert_eq!(thurm_pane_flow_generation(client, 1), 0);
            assert!(thurm_pane_flow_cards_json(client, 1).is_null());
            assert!(thurm_pane_blocks_json(client, 1).is_null());
            assert_eq!(thurm_pane_block_toggle_fold(client, 1, b2_id), -1);
            assert!(!thurm_pane_block_set_folded(client, 1, b2_id, true));
            assert!(thurm_pane_block_output_text(client, 1, b2_id, 0).is_null());
            assert!(thurm_pane_block_failure_context_json(client, 1, b2_id).is_null());
        }
        {
            let local = c.shared.local_entry(1).unwrap();
            let mut guard = local.pane.lock();
            guard.as_mut().unwrap().term.advance(b"\x1b[?1049l");
        }
        publish_frame();
        assert_ne!(unsafe { thurm_pane_flow_generation(client, 1) }, 0);
        assert_eq!(
            take_json(unsafe { thurm_pane_flow_cards_json(client, 1) })
                .as_array()
                .unwrap()
                .len(),
            2
        );
        let restored = take_json(unsafe { thurm_pane_blocks_json(client, 1) });
        assert_eq!(restored.as_array().unwrap().len(), 3);

        // Replacing the local terminal instance with one that has the exact same terminal-local
        // flow_generation() but different card JSON must still allocate a fresh publication token.
        let gen_before_replace = unsafe { thurm_pane_flow_generation(client, 1) };
        let (target_local_gen, target_cards_json) = {
            let local = c.shared.local_entry(1).unwrap();
            let guard = local.pane.lock();
            let term = &guard.as_ref().unwrap().term;
            (term.flow_generation(), term.flow_cards().len())
        };
        assert_eq!(target_cards_json, 2);
        {
            let mut replacement_term = thurm_term::Terminal::new(
                PaneSize {
                    cols: 80,
                    rows: 24,
                    cell_width: 8,
                    cell_height: 16,
                },
                thurm_term::EngineConfig::default(),
            );
            let mut step = 0usize;
            while replacement_term.flow_generation() < target_local_gen {
                replacement_term.advance(&thurm_term::encode_flow_apc_frame(
                    format!(r#"{{"v":1,"id":"rep{step}","nodes":[{{"kind":"text","text":"new"}}]}} "#)
                        .trim()
                        .as_bytes(),
                ));
                step += 1;
            }
            assert_eq!(replacement_term.flow_generation(), target_local_gen);
            let new_entry = LocalEntry::new(LocalPane {
                term: replacement_term,
                view: ClientView::new(),
                seq: None,
            });
            c.shared.locals.lock().insert(1, new_entry);
        }
        publish_frame();
        let gen_after_replace = unsafe { thurm_pane_flow_generation(client, 1) };
        assert_ne!(gen_after_replace, 0);
        assert_ne!(
            gen_after_replace, gen_before_replace,
            "full terminal replacement must invalidate the flow publication token"
        );
        let replaced_json = take_json(unsafe { thurm_pane_flow_cards_json(client, 1) });
        assert_eq!(replaced_json[0]["id"], "rep0");

        // Immediate unsubscribe at default warm limit (0) frees published_flow without a follow-up
        // grid lock.
        unsafe { thurm_unsubscribe(client, 1) };
        assert!(
            !c.shared.published_flow.lock().contains_key(&1),
            "published_flow must be cleared immediately on unsubscribe at warm_limit == 0"
        );

        // Every fire_frame call observed `entry.pane` unlocked.
        let frames = unsafe { &*probe_ptr }.frames.lock().clone();
        assert_eq!(frames.len(), 2, "expected 2 frame callbacks for fold + unfold, got {frames:?}");
        assert!(frames.iter().all(|(p, free)| *p == 1 && *free));

        unsafe { thurm_disconnect(client) };
        server.join().unwrap();
    }

    #[test]
    fn grid_lock_exposes_blocks_generation_and_ignores_same_line_output() {
        use thurm_proto::{Envelope, ServerMessage, codec};

        let (client_stream, server_stream) = std::os::unix::net::UnixStream::pair().unwrap();
        let server = std::thread::spawn(move || {
            let mut peer = server_stream;
            let hello: Envelope = codec::read_message(&mut peer).unwrap().unwrap();
            codec::write_message(
                &mut peer,
                &ServerMessage::Response {
                    id: hello.id,
                    result: Ok(Response::Hello {
                        version: thurm_proto::PROTOCOL_VERSION,
                        daemon_pid: 1,
                        restored: false,
                        build: String::new(),
                        capabilities: vec![thurm_proto::CAP_ACTIVE_SIZE.to_owned()],
                    }),
                },
            )
            .unwrap();
            while let Ok(Some(_env)) = codec::read_message::<_, Envelope>(&mut peer) {}
        });

        let client = new_connection(None, None, std::ptr::null_mut(), |on_ev, on_disc| {
            Client::from_stream(client_stream, "test-blocks-gen", true, &[], on_ev, on_disc)
                .map(|c| (c, None))
                .map_err(|e| e.to_string())
        })
        .unwrap();
        let c = unsafe { client_ref(client) }.unwrap();

        let size = PaneSize {
            cols: 60,
            rows: 10,
            cell_width: 8,
            cell_height: 16,
        };
        let entry = LocalEntry::new(LocalPane {
            term: Terminal::new(size, EngineConfig::default()),
            view: ClientView::new(),
            seq: None,
        });
        c.shared.locals.lock().insert(1, entry);

        let advance = |bytes: &[u8]| {
            let local = c.shared.local_entry(1).unwrap();
            let mut guard = local.pane.lock();
            guard.as_mut().unwrap().term.advance(bytes);
        };
        let lock_info = || -> thurm_grid_info {
            let mut info = thurm_grid_info::default();
            let mut cells: *const thurm_cell = std::ptr::null();
            let ok = unsafe { thurm_grid_lock(client, 1, &mut info, &mut cells) };
            assert!(ok);
            unsafe { thurm_grid_unlock(client, 1) };
            info
        };

        // Initial plain output without blocks advances `generation` but not `blocks_generation`.
        advance(b"hello world");
        let i0 = lock_info();
        assert_eq!(i0.blocks_generation, 0);
        advance(b" more text");
        let i1 = lock_info();
        assert!(i1.generation > i0.generation);
        assert_eq!(i1.blocks_generation, i0.blocks_generation);

        // OSC 133 A/B/C starts a running block and bumps `blocks_generation`.
        advance(b"\r\n\x1b]133;A\x07$ \x1b]133;B\x07cargo test\r\n\x1b]133;C\x07");
        let i2 = lock_info();
        assert!(i2.blocks_generation > i1.blocks_generation);

        // First output on the running line bumps `blocks_generation`; subsequent in-place
        // spinner updates on the same row advance `generation` without bumping `blocks_generation`.
        advance(b"progress 10%");
        let i3 = lock_info();
        assert!(i3.blocks_generation > i2.blocks_generation);
        advance(b"\rprogress 20%");
        let i4 = lock_info();
        assert!(i4.generation > i3.generation);
        assert_eq!(i4.blocks_generation, i3.blocks_generation);

        // New output line + finish + fold each bump `blocks_generation`.
        advance(b"\r\nline2\r\n\x1b]133;D;0\x07");
        let i5 = lock_info();
        assert!(i5.blocks_generation > i4.blocks_generation);

        let blocks_ptr = unsafe { thurm_pane_blocks_json(client, 1) };
        assert!(!blocks_ptr.is_null());
        let blocks_str = unsafe { CStr::from_ptr(blocks_ptr) }.to_str().unwrap().to_owned();
        unsafe { thurm_string_free(blocks_ptr) };
        let blocks: serde_json::Value = serde_json::from_str(&blocks_str).unwrap();
        let block_id = blocks[0]["id"].as_u64().unwrap();

        assert_eq!(unsafe { thurm_pane_block_toggle_fold(client, 1, block_id) }, 1);
        let i6 = lock_info();
        assert!(i6.blocks_generation > i5.blocks_generation);

        unsafe { thurm_disconnect(client) };
        server.join().unwrap();
    }

    #[test]
    fn grid_lock_blocks_generation_metadata_update_in_sync_and_local_replacement() {
        use thurm_proto::{Envelope, ServerMessage, codec};

        let (client_stream, server_stream) = std::os::unix::net::UnixStream::pair().unwrap();
        let server = std::thread::spawn(move || {
            let mut peer = server_stream;
            let hello: Envelope = codec::read_message(&mut peer).unwrap().unwrap();
            codec::write_message(
                &mut peer,
                &ServerMessage::Response {
                    id: hello.id,
                    result: Ok(Response::Hello {
                        version: thurm_proto::PROTOCOL_VERSION,
                        daemon_pid: 1,
                        restored: false,
                        build: String::new(),
                        capabilities: vec![thurm_proto::CAP_ACTIVE_SIZE.to_owned()],
                    }),
                },
            )
            .unwrap();
            while let Ok(Some(_env)) = codec::read_message::<_, Envelope>(&mut peer) {}
        });

        let client = new_connection(None, None, std::ptr::null_mut(), |on_ev, on_disc| {
            Client::from_stream(client_stream, "test-blocks-gen-edge", true, &[], on_ev, on_disc)
                .map(|c| (c, None))
                .map_err(|e| e.to_string())
        })
        .unwrap();
        let c = unsafe { client_ref(client) }.unwrap();

        let size = PaneSize {
            cols: 60,
            rows: 10,
            cell_width: 8,
            cell_height: 16,
        };
        let entry1 = LocalEntry::new(LocalPane {
            term: Terminal::new(size, EngineConfig::default()),
            view: ClientView::new(),
            seq: None,
        });
        c.shared.locals.lock().insert(1, entry1);

        let advance = |bytes: &[u8]| {
            let local = c.shared.local_entry(1).unwrap();
            let mut guard = local.pane.lock();
            guard.as_mut().unwrap().term.advance(bytes);
        };
        let lock_since = |last_gen: u64| -> thurm_grid_info {
            let mut info = thurm_grid_info::default();
            let mut cells: *const thurm_cell = std::ptr::null();
            let ok = unsafe { thurm_grid_lock_for(client, 1, last_gen, &mut info, &mut cells) };
            assert!(ok);
            unsafe { thurm_grid_unlock(client, 1) };
            info
        };

        // 1. Start a running block and settle the frame.
        advance(b"\x1b]133;A\x07$ \x1b]133;B\x07false\r\n\x1b]133;C\x07output\r\n");
        let settled = lock_since(0);
        assert!(settled.blocks_generation > 0);

        // Standalone OSC 133;D;1 after a settled frame changes no cells (snap is None) but
        // bumps blocks_generation and increments generation by 1 with zero dirty_rows/shift.
        advance(b"\x1b]133;D;1\x07");
        let after_d = lock_since(settled.generation);
        assert_eq!(after_d.blocks_generation, settled.blocks_generation + 1);
        assert_eq!(after_d.generation, settled.generation + 1);
        assert_eq!(after_d.dirty_rows, 0);
        assert_eq!(after_d.shift, 0);

        // 2. Block mutations inside synchronized update (DECSET ?2026h) must NOT advance
        // blocks_generation or generation, and thurm_pane_blocks_json_sync must defer (-1),
        // until DECRST ?2026l ends the sync block and the grid publishes the post-sync frame.
        // Freeze the terminal's monotonic clock so the 150 ms SYNC_TIMEOUT cannot expire due to
        // OS scheduler timing.
        {
            let local = c.shared.local_entry(1).unwrap();
            let mut guard = local.pane.lock();
            guard.as_mut().unwrap().term.test_freeze_time();
        }
        advance(
            b"\x1b[?2026h\x1b]133;A\x07$ \x1b]133;B\x07echo sync\r\n\x1b]133;C\x07line\r\n\x1b]133;D;0\x07",
        );
        let during_sync = lock_since(after_d.generation);
        assert_eq!(during_sync.blocks_generation, after_d.blocks_generation);
        assert_eq!(during_sync.generation, after_d.generation);
        let mut sync_json: *mut c_char = std::ptr::null_mut();
        assert_eq!(
            unsafe {
                thurm_pane_blocks_json_sync(
                    client,
                    1,
                    after_d.blocks_generation,
                    false,
                    &mut sync_json,
                )
            },
            -1
        );
        assert!(sync_json.is_null());

        // Live non-deferred block fetch (used by pinOutput) still sees the live terminal during
        // in_sync() so live output and metadata stay paired.
        let live_during_sync = unsafe { thurm_pane_blocks_json(client, 1) };
        assert!(!live_during_sync.is_null());
        let live_text = unsafe { CStr::from_ptr(live_during_sync) }
            .to_str()
            .unwrap()
            .to_owned();
        unsafe { thurm_string_free(live_during_sync) };
        assert!(live_text.contains("echo sync"));

        // Ending sync in the background without locking the grid yet must still defer elapsed-only
        // fetches so overlays never leap ahead of the displayed grid, while a paired-snapshot
        // fetch for `after_d.blocks_generation` still returns `after_d`'s pre-sync blocks.
        advance(b"\x1b[?2026l");
        let mut pre_publish_json: *mut c_char = std::ptr::null_mut();
        assert_eq!(
            unsafe {
                thurm_pane_blocks_json_sync(
                    client,
                    1,
                    after_d.blocks_generation,
                    false,
                    &mut pre_publish_json,
                )
            },
            -1
        );
        assert!(pre_publish_json.is_null());
        let mut pre_publish_paired_json: *mut c_char = std::ptr::null_mut();
        assert_eq!(
            unsafe {
                thurm_pane_blocks_json_sync(
                    client,
                    1,
                    after_d.blocks_generation,
                    true,
                    &mut pre_publish_paired_json,
                )
            },
            1
        );
        let pre_publish_paired_text = unsafe { CStr::from_ptr(pre_publish_paired_json) }
            .to_str()
            .unwrap()
            .to_owned();
        unsafe { thurm_string_free(pre_publish_paired_json) };
        assert!(!pre_publish_paired_text.contains("echo sync"));

        let after_sync = lock_since(after_d.generation);
        assert!(after_sync.blocks_generation > after_d.blocks_generation);
        assert!(after_sync.generation > after_d.generation);
        // A stale caller grid generation must still defer even after the grid has published.
        let mut stale_gen_json: *mut c_char = std::ptr::null_mut();
        assert_eq!(
            unsafe {
                thurm_pane_blocks_json_sync(
                    client,
                    1,
                    after_d.blocks_generation,
                    true,
                    &mut stale_gen_json,
                )
            },
            -1
        );
        assert!(stale_gen_json.is_null());
        let mut after_sync_json: *mut c_char = std::ptr::null_mut();
        assert_eq!(
            unsafe {
                thurm_pane_blocks_json_sync(
                    client,
                    1,
                    after_sync.blocks_generation,
                    true,
                    &mut after_sync_json,
                )
            },
            1
        );
        assert!(!after_sync_json.is_null());
        unsafe { thurm_string_free(after_sync_json) };

        // 2b. Key-changed fetch (`allow_cached_snapshot = true`) reuses the published capture
        // without re-collecting/re-serializing live state, while elapsed-only refresh (`false`)
        // recomputes live duration when unchanged and defers if background PTY moves ahead.
        advance(b"\x1b]133;A\x07$ \x1b]133;B\x07bg-finish\r\n\x1b]133;C\x07running\r\n");
        let running_grid = lock_since(after_sync.generation);
        assert!(running_grid.blocks_generation > after_sync.blocks_generation);

        // Advance the frozen clock by 5 s without changing blocks_generation: an elapsed-only
        // refresh (`allow_cached_snapshot = false`) splices the fresh live duration (>= 5000 ms),
        // and a subsequent key-change fetch (`allow_cached_snapshot = true`, as after returning to
        // a warm pane with unchanged layout/viewport) also splices the live duration (>= 7000 ms)
        // so the running timer never jumps backward, without re-collecting the block list.
        {
            let local = c.shared.local_entry(1).unwrap();
            let mut guard = local.pane.lock();
            guard
                .as_mut()
                .unwrap()
                .term
                .test_advance_time(Duration::from_secs(5));
        }
        let mut live_elapsed_json: *mut c_char = std::ptr::null_mut();
        assert_eq!(
            unsafe {
                thurm_pane_blocks_json_sync(
                    client,
                    1,
                    running_grid.blocks_generation,
                    false,
                    &mut live_elapsed_json,
                )
            },
            1
        );
        let live_elapsed_vals: Vec<serde_json::Value> = serde_json::from_str(
            unsafe { CStr::from_ptr(live_elapsed_json) }
                .to_str()
                .unwrap(),
        )
        .unwrap();
        unsafe { thurm_string_free(live_elapsed_json) };
        let live_elapsed_dur = live_elapsed_vals
            .iter()
            .find(|v| v["command"] == "bg-finish")
            .unwrap()["duration_ms"]
            .as_u64()
            .unwrap();
        assert!(
            live_elapsed_dur >= 5_000,
            "elapsed-only refresh must splice fresh live duration (got {live_elapsed_dur} ms)"
        );

        // Simulate returning to a warm pane 2 s later with no block/viewport change: the first
        // key-changed fetch (`allow_cached_snapshot = true`) must not jump backward to 0 ms.
        {
            let local = c.shared.local_entry(1).unwrap();
            let mut guard = local.pane.lock();
            guard
                .as_mut()
                .unwrap()
                .term
                .test_advance_time(Duration::from_secs(2));
        }
        let mut resub_running_json: *mut c_char = std::ptr::null_mut();
        assert_eq!(
            unsafe {
                thurm_pane_blocks_json_sync(
                    client,
                    1,
                    running_grid.blocks_generation,
                    true,
                    &mut resub_running_json,
                )
            },
            1
        );
        let resub_running_vals: Vec<serde_json::Value> = serde_json::from_str(
            unsafe { CStr::from_ptr(resub_running_json) }
                .to_str()
                .unwrap(),
        )
        .unwrap();
        unsafe { thurm_string_free(resub_running_json) };
        let resub_running_dur = resub_running_vals
            .iter()
            .find(|v| v["command"] == "bg-finish")
            .unwrap()["duration_ms"]
            .as_u64()
            .unwrap();
        assert!(
            resub_running_dur >= 7_000,
            "warm resubscribe key-change fetch must keep running timer monotonic (got {resub_running_dur} ms)"
        );

        // Even if the pane enters a synchronized-update hold before a warm resubscribe, returning
        // the cached snapshot must keep the highest already-served duration (>= 7000 ms) instead
        // of jumping backward to the initial capture (0 ms).
        advance(b"\x1b[?2026h");
        let _ = lock_since(running_grid.generation);
        let mut sync_resub_json: *mut c_char = std::ptr::null_mut();
        assert_eq!(
            unsafe {
                thurm_pane_blocks_json_sync(
                    client,
                    1,
                    running_grid.blocks_generation,
                    true,
                    &mut sync_resub_json,
                )
            },
            1
        );
        let sync_resub_vals: Vec<serde_json::Value> = serde_json::from_str(
            unsafe { CStr::from_ptr(sync_resub_json) }
                .to_str()
                .unwrap(),
        )
        .unwrap();
        unsafe { thurm_string_free(sync_resub_json) };
        let sync_resub_dur = sync_resub_vals
            .iter()
            .find(|v| v["command"] == "bg-finish")
            .unwrap()["duration_ms"]
            .as_u64()
            .unwrap();
        assert!(
            sync_resub_dur >= resub_running_dur,
            "warm resubscribe during sync hold must not jump running duration backward (got {sync_resub_dur} < {resub_running_dur})"
        );
        advance(b"\x1b[?2026l");
        let _ = lock_since(running_grid.generation);

        // Background PTY finishes `bg-finish` and scrolls a second command onto screen BEFORE
        // the caller consumes the blocks for `running_grid`.
        advance(
            b"\x1b]133;D;0\x07\x1b]133;A\x07$ \x1b]133;B\x07shifted-later\r\n\x1b]133;C\x07r1\r\nr2\r\nr3\r\n\x1b]133;D;0\x07",
        );
        let mut paired_running_json: *mut c_char = std::ptr::null_mut();
        assert_eq!(
            unsafe {
                thurm_pane_blocks_json_sync(
                    client,
                    1,
                    running_grid.blocks_generation,
                    true,
                    &mut paired_running_json,
                )
            },
            1
        );
        let paired_running_text = unsafe { CStr::from_ptr(paired_running_json) }
            .to_str()
            .unwrap()
            .to_owned();
        unsafe { thurm_string_free(paired_running_json) };
        assert!(
            paired_running_text.contains("\"phase\":\"running\""),
            "paired fetch must return running_grid's captured running block"
        );
        assert!(
            !paired_running_text.contains("shifted-later"),
            "paired fetch must not leak background blocks published after running_grid"
        );

        let mut bg_elapsed_json: *mut c_char = std::ptr::null_mut();
        assert_eq!(
            unsafe {
                thurm_pane_blocks_json_sync(
                    client,
                    1,
                    running_grid.blocks_generation,
                    false,
                    &mut bg_elapsed_json,
                )
            },
            -1
        );
        assert!(bg_elapsed_json.is_null());

        let finished_grid = lock_since(running_grid.generation);
        assert!(finished_grid.blocks_generation > running_grid.blocks_generation);
        let mut finished_json: *mut c_char = std::ptr::null_mut();
        assert_eq!(
            unsafe {
                thurm_pane_blocks_json_sync(
                    client,
                    1,
                    finished_grid.blocks_generation,
                    true,
                    &mut finished_json,
                )
            },
            1
        );
        let finished_text = unsafe { CStr::from_ptr(finished_json) }
            .to_str()
            .unwrap()
            .to_owned();
        unsafe { thurm_string_free(finished_json) };
        assert!(!finished_text.contains("\"phase\":\"running\""));
        assert!(finished_text.contains("shifted-later"));

        // 2c. Synchronized-update timeout (>150 ms) publishes the timed-out frame on the next
        // grid lock and allows thurm_pane_blocks_json_sync to refresh to match it.
        advance(b"\x1b]133;A\x07$ \x1b]133;B\x07timeout-sync\r\n\x1b]133;C\x07work\r\n");
        let before_timeout = lock_since(finished_grid.generation);
        advance(b"\x1b[?2026h\x1b]133;D;0\x07");
        let held_timeout = lock_since(before_timeout.generation);
        assert_eq!(held_timeout.blocks_generation, before_timeout.blocks_generation);
        let mut held_json: *mut c_char = std::ptr::null_mut();
        assert_eq!(
            unsafe {
                thurm_pane_blocks_json_sync(
                    client,
                    1,
                    before_timeout.blocks_generation,
                    false,
                    &mut held_json,
                )
            },
            -1
        );
        assert!(held_json.is_null());

        {
            let local = c.shared.local_entry(1).unwrap();
            let mut guard = local.pane.lock();
            guard
                .as_mut()
                .unwrap()
                .term
                .test_advance_time(Duration::from_millis(200));
        }
        // Still deferred until the timed-out frame is actually published by a grid lock.
        let mut expired_before_lock_json: *mut c_char = std::ptr::null_mut();
        assert_eq!(
            unsafe {
                thurm_pane_blocks_json_sync(
                    client,
                    1,
                    before_timeout.blocks_generation,
                    false,
                    &mut expired_before_lock_json,
                )
            },
            -1
        );
        assert!(expired_before_lock_json.is_null());

        let after_timeout = lock_since(before_timeout.generation);
        assert!(after_timeout.blocks_generation > before_timeout.blocks_generation);
        let mut after_timeout_json: *mut c_char = std::ptr::null_mut();
        assert_eq!(
            unsafe {
                thurm_pane_blocks_json_sync(
                    client,
                    1,
                    after_timeout.blocks_generation,
                    true,
                    &mut after_timeout_json,
                )
            },
            1
        );
        let timeout_text = unsafe { CStr::from_ptr(after_timeout_json) }
            .to_str()
            .unwrap()
            .to_owned();
        unsafe { thurm_string_free(after_timeout_json) };
        assert!(timeout_text.contains("timeout-sync"));
        assert!(!timeout_text.contains("\"phase\":\"running\""));

        // 3. Evicting a pane with cached blocks must invalidate blocks_generation and generation
        // once without dirtying rows, while returning NULL / 0 for block JSON before any
        // replacement attaches.
        unsafe { thurm_evict_pane(client, 1) };
        let after_evict = lock_since(after_timeout.generation);
        assert_eq!(
            after_evict.blocks_generation,
            after_timeout.blocks_generation + 1
        );
        assert_eq!(after_evict.generation, after_timeout.generation + 1);
        assert_eq!(after_evict.dirty_rows, 0);
        assert_eq!(after_evict.shift, 0);
        assert!(unsafe { thurm_pane_blocks_json(client, 1) }.is_null());
        let mut evict_json: *mut c_char = std::ptr::null_mut();
        assert_eq!(
            unsafe {
                thurm_pane_blocks_json_sync(
                    client,
                    1,
                    after_evict.blocks_generation,
                    true,
                    &mut evict_json,
                )
            },
            0
        );
        assert!(evict_json.is_null());

        // Subsequent locks while still evicted must not keep bumping counters.
        let still_evicted = lock_since(after_evict.generation);
        assert_eq!(still_evicted.blocks_generation, after_evict.blocks_generation);
        assert_eq!(still_evicted.generation, after_evict.generation);

        // 4. Reattaching a fresh LocalEntry with pre-existing blocks bumps blocks_generation
        // monotonically, and replacing a live LocalEntry with a plain Terminal also bumps it.
        let mut preloaded = Terminal::new(size, EngineConfig::default());
        preloaded.advance(b"\x1b]133;A\x07$ \x1b]133;B\x07ls\r\n\x1b]133;C\x07file\r\n\x1b]133;D;0\x07");
        let entry_reattach = LocalEntry::new(LocalPane {
            term: preloaded,
            view: ClientView::new(),
            seq: None,
        });
        c.shared.locals.lock().insert(1, entry_reattach);
        let after_reattach = lock_since(still_evicted.generation);
        assert!(after_reattach.blocks_generation > still_evicted.blocks_generation);

        let entry2 = LocalEntry::new(LocalPane {
            term: Terminal::new(size, EngineConfig::default()),
            view: ClientView::new(),
            seq: None,
        });
        c.shared.locals.lock().insert(1, entry2);
        advance(b"reconnected plain prompt");
        let after_replace = lock_since(after_reattach.generation);
        assert!(
            after_replace.blocks_generation > after_reattach.blocks_generation,
            "expected strictly monotonic blocks_generation after LocalEntry replacement: {} vs {}",
            after_replace.blocks_generation,
            after_reattach.blocks_generation
        );

        unsafe { thurm_disconnect(client) };
        server.join().unwrap();
    }

    #[test]
    fn grid_lock_blocks_generation_tracks_inline_tail_and_finished_wrap_extents() {
        use thurm_proto::{Envelope, ServerMessage, codec};

        let (client_stream, server_stream) = std::os::unix::net::UnixStream::pair().unwrap();
        let server = std::thread::spawn(move || {
            let mut peer = server_stream;
            let hello: Envelope = codec::read_message(&mut peer).unwrap().unwrap();
            codec::write_message(
                &mut peer,
                &ServerMessage::Response {
                    id: hello.id,
                    result: Ok(Response::Hello {
                        version: thurm_proto::PROTOCOL_VERSION,
                        daemon_pid: 1,
                        restored: false,
                        build: String::new(),
                        capabilities: vec![thurm_proto::CAP_ACTIVE_SIZE.to_owned()],
                    }),
                },
            )
            .unwrap();
            while let Ok(Some(_env)) = codec::read_message::<_, Envelope>(&mut peer) {}
        });

        let client = new_connection(None, None, std::ptr::null_mut(), |on_ev, on_disc| {
            Client::from_stream(client_stream, "test-blocks-inline-wrap", true, &[], on_ev, on_disc)
                .map(|c| (c, None))
                .map_err(|e| e.to_string())
        })
        .unwrap();
        let c = unsafe { client_ref(client) }.unwrap();

        let size = PaneSize {
            cols: 20,
            rows: 10,
            cell_width: 8,
            cell_height: 16,
        };
        let entry = LocalEntry::new(LocalPane {
            term: Terminal::new(size, EngineConfig::default()),
            view: ClientView::new(),
            seq: None,
        });
        c.shared.locals.lock().insert(1, entry);

        let advance = |bytes: &[u8]| {
            let local = c.shared.local_entry(1).unwrap();
            let mut guard = local.pane.lock();
            guard.as_mut().unwrap().term.advance(bytes);
        };
        let lock_info = || -> thurm_grid_info {
            let mut info = thurm_grid_info::default();
            let mut cells: *const thurm_cell = std::ptr::null();
            let ok = unsafe { thurm_grid_lock(client, 1, &mut info, &mut cells) };
            assert!(ok);
            unsafe { thurm_grid_unlock(client, 1) };
            info
        };
        let blocks_json = || -> serde_json::Value {
            let ptr = unsafe { thurm_pane_blocks_json(client, 1) };
            assert!(!ptr.is_null());
            let s = unsafe { CStr::from_ptr(ptr) }.to_str().unwrap().to_owned();
            unsafe { thurm_string_free(ptr) };
            serde_json::from_str(&s).unwrap()
        };

        // 1. Inline OSC 133;C on the prompt row, move to col 0 of the next row, lock.
        advance(b"\x1b]133;A\x07$ \x1b]133;B\x07run\x1b]133;C\x07\r\n");
        let before_inline = lock_info();
        let b0 = blocks_json();
        assert_eq!(b0[0]["total_output_lines"].as_u64(), Some(0));

        // Save cursor, move up to previous row past inline output col, write text, restore cursor.
        advance(b"\x1b7\x1b[1A\x1b[6Gtail\x1b8");
        let after_inline = lock_info();
        let b1 = blocks_json();
        assert_eq!(b1[0]["total_output_lines"].as_u64(), Some(1));
        assert!(
            after_inline.blocks_generation > before_inline.blocks_generation,
            "inline tail write behind restored cursor must bump blocks_generation"
        );

        // 2. Finish the block, then emit background output that wraps the finished block's
        // last row inside the viewport without scrolling or an OSC lifecycle change.
        advance(b"1234567890\x1b]133;D;0\x07");
        let before_wrap = lock_info();
        let b2 = blocks_json();
        let end_before = b2[0]["viewport_end_row"].as_i64().unwrap();

        advance(b"ABCDEFGHIJKLMNOP");
        let after_wrap = lock_info();
        let b3 = blocks_json();
        let end_after = b3[0]["viewport_end_row"].as_i64().unwrap();
        assert!(
            end_after > end_before,
            "expected finished block viewport_end_row to extend across wrap: {end_before} -> {end_after}"
        );
        assert!(
            after_wrap.blocks_generation > before_wrap.blocks_generation,
            "wrapped finished block extent must bump blocks_generation"
        );

        unsafe { thurm_disconnect(client) };
        server.join().unwrap();
    }

    #[test]
    fn program_resume_v2_parse_request_gating() {
        let caps_all = RequestCaps {
            idempotency: true,
            undo_close: true,
            pending_prompt: true,
            permission_actions: true,
            agent_interrupt: true,
            git_diff: true,
            git_diff_scopes: true,
            agent_policy: true,
            nvim_open: true,
            #[cfg(feature = "desktop")]
            program_resume_v2: true,
            tailnet_discover: true,
            host_book_sync: true,
            replay: true,
            share: true,
            presence: true,
            agent_launcher: true,
        };
        let caps_none = RequestCaps::default();

        #[cfg(not(feature = "desktop"))]
        {
            assert!(parse_request_str(r#"{"ResumeRecords":{"pane":3}}"#, caps_all).is_err());
            assert!(parse_request_str(r#"{"ResumeRecordsV2":{"pane":3}}"#, caps_all).is_err());
            assert!(parse_request_str(r#"{"ResumeRecordsV2":{"pane":null}}"#, caps_none).is_err());
        }
        #[cfg(feature = "desktop")]
        {
            assert!(parse_request_str(r#"{"ResumeRecordsV2":{"pane":3}}"#, caps_none).is_err());
            assert!(
                parse_request_str(r#"{"ResumeRecordsV2":{"pane":null}}"#, caps_none).is_err()
            );
            assert!(matches!(
                parse_request_str(r#"{"ResumeRecordsV2":{"pane":3}}"#, caps_all),
                Ok(Request::ResumeRecordsV2 { pane: Some(3) })
            ));
            assert!(matches!(
                parse_request_str(r#"{"ResumeRecordsV2":{"pane":null}}"#, caps_all),
                Ok(Request::ResumeRecordsV2 { pane: None })
            ));
        }
    }

    #[cfg(feature = "desktop")]
    #[test]
    fn program_resume_v2_ffi_exports_capability_sync_and_async() {
        use std::os::unix::net::UnixStream;
        use thurm_proto::{
            Envelope, PaneResumeRecordsV2, ResumeRecordInfoV2, ServerMessage, codec,
        };

        unsafe fn take_json(ptr: *mut c_char) -> serde_json::Value {
            assert!(!ptr.is_null());
            let s = unsafe { CStr::from_ptr(ptr) }.to_str().unwrap().to_owned();
            unsafe { thurm_string_free(ptr) };
            serde_json::from_str(&s).unwrap_or_else(|e| panic!("invalid JSON {s:?}: {e}"))
        }

        unsafe extern "C" fn collect_cb(ctx: *mut c_void, json: *mut c_char) {
            let tx = unsafe { Box::from_raw(ctx as *mut std::sync::mpsc::Sender<serde_json::Value>) };
            let val = unsafe { take_json(json) };
            let _ = tx.send(val);
        }

        let call_async = |c: *mut thurm_client, all_panes: bool, pane: u64, timeout_ms: u64| -> serde_json::Value {
            let (tx, rx) = std::sync::mpsc::channel();
            unsafe {
                thurm_resume_records_v2_async(
                    c,
                    all_panes,
                    pane,
                    timeout_ms,
                    Some(collect_cb),
                    Box::into_raw(Box::new(tx)) as *mut c_void,
                );
            }
            rx.recv_timeout(std::time::Duration::from_secs(2))
                .expect("async resume_records_v2 callback not invoked")
        };

        // 1. Null client checks.
        assert!(!unsafe { thurm_supports_program_resume_v2(std::ptr::null_mut()) });
        assert!(unsafe { thurm_resume_records_v2(std::ptr::null_mut(), true, 0) }.is_null());
        let v = call_async(std::ptr::null_mut(), false, 7, 0);
        assert!(v.get("error").and_then(|e| e.as_str()).is_some(), "{v}");

        let spawn_mock = |caps: Vec<String>| {
            let (c_stream, mut s_stream) = UnixStream::pair().unwrap();
            let reqs = Arc::new(Mutex::new(Vec::<Request>::new()));
            let reqs_log = reqs.clone();
            let server = std::thread::spawn(move || {
                while let Ok(Some(env)) = codec::read_message::<_, Envelope>(&mut s_stream) {
                    let resp = match &env.request {
                        Request::Hello { .. } => Response::Hello {
                            version: thurm_proto::PROTOCOL_VERSION,
                            daemon_pid: 1,
                            restored: false,
                            build: "mock".into(),
                            capabilities: caps.clone(),
                        },
                        Request::ResumeRecordsV2 { pane } => {
                            reqs_log.lock().push(env.request.clone());
                            Response::ResumeRecordsV2(vec![PaneResumeRecordsV2 {
                                pane: pane.unwrap_or(5),
                                records: vec![ResumeRecordInfoV2 {
                                    pid: 0,
                                    process_name: "nvim".into(),
                                    argv: vec!["nvim".into(), "src/lib.rs".into()],
                                    cwd: Some("/tmp/repo".into()),
                                    cwd_from_report: true,
                                    first_process: true,
                                    reported_at: 1_700_000_000,
                                    chosen: true,
                                    trusted: true,
                                    rule: Some("editors".into()),
                                    untrusted_reason: None,
                                    detected: false,
                                    env_keys: vec!["EDITOR".into()],
                                }],
                            }])
                        }
                        other => {
                            reqs_log.lock().push(other.clone());
                            Response::Ok
                        }
                    };
                    if codec::write_message(
                        &mut s_stream,
                        &ServerMessage::Response {
                            id: env.id,
                            result: Ok(resp),
                        },
                    )
                    .is_err()
                    {
                        break;
                    }
                }
            });
            let c = new_connection(None, None, std::ptr::null_mut(), |on_ev, on_disc| {
                let cl = Client::from_stream(c_stream, "ffi-resume", false, &[], on_ev, on_disc)
                    .map_err(|e| e.to_string())?;
                Ok((cl, None))
            })
            .unwrap();
            (c, reqs, server)
        };

        // 2. Legacy daemon without CAP_PROGRAM_RESUME_V2 fails closed without wire dispatch.
        let (legacy_c, legacy_reqs, legacy_srv) =
            spawn_mock(vec![thurm_proto::CAP_ACTIVE_SIZE.to_owned()]);
        assert!(!unsafe { thurm_supports_program_resume_v2(legacy_c) });
        let v = unsafe { take_json(thurm_resume_records_v2(legacy_c, true, 0)) };
        assert!(v.get("error").is_some(), "{v}");
        let v = call_async(legacy_c, false, 7, 0);
        assert!(v.get("error").is_some(), "{v}");
        assert!(legacy_reqs.lock().is_empty());
        unsafe { thurm_disconnect(legacy_c) };
        legacy_srv.join().unwrap();

        // 3. Modern daemon with CAP_PROGRAM_RESUME_V2 round-trips sync & async.
        let (modern_c, modern_reqs, modern_srv) = spawn_mock(
            thurm_proto::CAPABILITIES
                .iter()
                .map(|c| (*c).to_owned())
                .collect(),
        );
        assert!(unsafe { thurm_supports_program_resume_v2(modern_c) });

        let v = call_async(modern_c, false, 7, 0);
        assert_eq!(v["ResumeRecordsV2"][0]["pane"], 7);
        assert_eq!(v["ResumeRecordsV2"][0]["records"][0]["process_name"], "nvim");
        assert_eq!(v["ResumeRecordsV2"][0]["records"][0]["trusted"], true);
        assert_eq!(v["ResumeRecordsV2"][0]["records"][0]["env_keys"][0], "EDITOR");

        let v = unsafe { take_json(thurm_resume_records_v2(modern_c, true, 99)) };
        assert_eq!(v["ResumeRecordsV2"][0]["pane"], 5);

        assert!(matches!(
            modern_reqs.lock().as_slice(),
            [
                Request::ResumeRecordsV2 { pane: Some(7) },
                Request::ResumeRecordsV2 { pane: None },
            ]
        ));
        unsafe { thurm_disconnect(modern_c) };
        modern_srv.join().unwrap();
    }

    #[test]
    fn tailnet_discover_and_host_book_request_caps_and_event_serialization() {
        use std::os::unix::net::UnixStream;
        use thurm_proto::{Envelope, ServerMessage, SignedHostBook, codec};

        let caps_all = RequestCaps {
            tailnet_discover: true,
            host_book_sync: true,
            ..RequestCaps::default()
        };
        let caps_none = RequestCaps::default();

        let discover_json = r#"{"TailnetDiscover":{"include_non_thurm":true,"include_offline":false,"include_plain":false,"timeout_ms":2500}}"#;
        let get_json = r#""HostBookGet""#;
        let push_json = r#"{"HostBookSyncPush":{"book_id":"book-1","writer_pubkey":"pk","base_revision":1,"records":[],"signature":"sig"}}"#;
        let trust_json = r#"{"HostBookTrustWriter":{"writer":{"label":"iPhone","pubkey":"pk","added_at_ms":100}}}"#;
        let untrust_json = r#"{"HostBookUntrustWriter":{"pubkey":"pk"}}"#;
        let list_writers_json = r#""HostBookListWriters""#;

        // Fail closed when daemon lacks capabilities.
        for j in [
            discover_json,
            get_json,
            push_json,
            trust_json,
            untrust_json,
            list_writers_json,
        ] {
            assert!(
                parse_request_str(j, caps_none).is_err(),
                "expected capability refusal for {j}"
            );
        }

        // Cross-gating: discover cap alone does not unlock host book; host book alone does not unlock discover.
        let discover_only = RequestCaps {
            tailnet_discover: true,
            ..RequestCaps::default()
        };
        let host_book_only = RequestCaps {
            host_book_sync: true,
            ..RequestCaps::default()
        };
        assert!(matches!(
            parse_request_str(discover_json, discover_only),
            Ok(Request::TailnetDiscover(_))
        ));
        assert!(parse_request_str(get_json, discover_only).is_err());
        assert!(parse_request_str(discover_json, host_book_only).is_err());

        // Accepted when respective capability is advertised.
        assert!(matches!(
            parse_request_str(discover_json, caps_all),
            Ok(Request::TailnetDiscover(opts))
                if opts.include_non_thurm && !opts.include_plain && opts.timeout_ms == Some(2500)
        ));
        assert!(matches!(
            parse_request_str(get_json, caps_all),
            Ok(Request::HostBookGet)
        ));
        assert!(matches!(
            parse_request_str(push_json, caps_all),
            Ok(Request::HostBookSyncPush(_))
        ));
        assert!(matches!(
            parse_request_str(trust_json, caps_all),
            Ok(Request::HostBookTrustWriter { .. })
        ));
        assert!(matches!(
            parse_request_str(untrust_json, caps_all),
            Ok(Request::HostBookUntrustWriter { .. })
        ));
        assert!(matches!(
            parse_request_str(list_writers_json, caps_all),
            Ok(Request::HostBookListWriters)
        ));

        // RequestCaps::from_client + Event::HostBookUpdated JSON emission over live client.
        let (c_stream, mut s_stream) = UnixStream::pair().unwrap();
        let events = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
        let events_ctx = events.clone();

        extern "C" fn collect_event(ctx: *mut c_void, json: *const c_char) {
            let events = unsafe { &*(ctx as *const Mutex<Vec<serde_json::Value>>) };
            let s = unsafe { CStr::from_ptr(json) }.to_str().unwrap();
            events.lock().push(serde_json::from_str(s).unwrap());
        }

        let server = std::thread::spawn(move || {
            let book = SignedHostBook {
                book_id: "daemon-1".into(),
                revision: 3,
                updated_at_ms: 999,
                signing_pubkey: "BKtest==".into(),
                signature: "sig".into(),
                records: vec![],
            };
            while let Ok(Some(env)) = codec::read_message::<_, Envelope>(&mut s_stream) {
                match env.request {
                    Request::Hello { .. } => {
                        let _ = codec::write_message(
                            &mut s_stream,
                            &ServerMessage::Response {
                                id: env.id,
                                result: Ok(Response::Hello {
                                    version: thurm_proto::PROTOCOL_VERSION,
                                    daemon_pid: 1,
                                    restored: false,
                                    build: "test".into(),
                                    capabilities: vec![
                                        thurm_proto::CAP_ACTIVE_SIZE.to_owned(),
                                        thurm_proto::CAP_TAILNET_DISCOVER.to_owned(),
                                        thurm_proto::CAP_HOST_BOOK_SYNC.to_owned(),
                                    ],
                                }),
                            },
                        );
                        let _ = codec::write_message(
                            &mut s_stream,
                            &ServerMessage::Event(Event::HostBookUpdated(book.clone())),
                        );
                    }
                    Request::HostBookGet => {
                        let _ = codec::write_message(
                            &mut s_stream,
                            &ServerMessage::Response {
                                id: env.id,
                                result: Ok(Response::HostBook(book.clone())),
                            },
                        );
                    }
                    Request::HostBookListWriters => {
                        let _ = codec::write_message(
                            &mut s_stream,
                            &ServerMessage::Response {
                                id: env.id,
                                result: Ok(Response::HostBookWriters(vec![
                                    thurm_proto::HostBookWriterInfo {
                                        name: "iPhone 16".into(),
                                        pubkey: "Btest==".into(),
                                        added_at_ms: 4242,
                                    },
                                ])),
                            },
                        );
                    }
                    _ => break,
                }
            }
        });

        let client = new_connection(
            Some(collect_event),
            None,
            Arc::as_ptr(&events_ctx) as *mut c_void,
            |on_ev, on_disc| {
                let cl = Client::from_stream(c_stream, "ffi-hostbook", false, &[], on_ev, on_disc)
                    .map_err(|e| e.to_string())?;
                Ok((cl, None))
            },
        )
        .unwrap();

        let caps = unsafe { RequestCaps::from_client(&(*client).client) };
        assert!(caps.tailnet_discover);
        assert!(caps.host_book_sync);
        assert!(unsafe { thurm_has_capability(client, c"tailnet-discover".as_ptr()) });
        assert!(unsafe { thurm_has_capability(client, c"host-book-sync".as_ptr()) });

        let ptr = unsafe { thurm_request(client, c"\"HostBookGet\"".as_ptr()) };
        assert!(!ptr.is_null());
        let resp_str = unsafe { CStr::from_ptr(ptr) }.to_str().unwrap().to_owned();
        unsafe { thurm_string_free(ptr) };
        let resp: serde_json::Value = serde_json::from_str(&resp_str).unwrap();
        assert_eq!(resp["HostBook"]["book_id"], "daemon-1");
        assert_eq!(resp["HostBook"]["revision"], 3);

        let list_ptr = unsafe { thurm_request(client, c"\"HostBookListWriters\"".as_ptr()) };
        assert!(!list_ptr.is_null());
        let list_str = unsafe { CStr::from_ptr(list_ptr) }.to_str().unwrap().to_owned();
        unsafe { thurm_string_free(list_ptr) };
        let list_resp: serde_json::Value = serde_json::from_str(&list_str).unwrap();
        assert_eq!(list_resp["HostBookWriters"][0]["name"], "iPhone 16");
        assert_eq!(list_resp["HostBookWriters"][0]["pubkey"], "Btest==");
        assert_eq!(list_resp["HostBookWriters"][0]["added_at_ms"], 4242);

        // Poll briefly for the pushed Event::HostBookUpdated event to be dispatched.
        for _ in 0..50 {
            if events
                .lock()
                .iter()
                .any(|v| v.get("HostBookUpdated").is_some())
            {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let received = events.lock().clone();
        assert!(
            received
                .iter()
                .any(|v| v["HostBookUpdated"]["book_id"] == "daemon-1"
                    && v["HostBookUpdated"]["revision"] == 3),
            "expected Event::HostBookUpdated JSON, got {received:?}"
        );

        unsafe { thurm_disconnect(client) };
        server.join().unwrap();
    }

    #[test]
    fn nvim_open_and_split_parse_request_gating_and_validation() {
        let caps_all = RequestCaps {
            nvim_open: true,
            ..RequestCaps::default()
        };
        let caps_none = RequestCaps::default();

        // Gated on RequestCaps::nvim_open.
        assert!(parse_request_str(r#"{"NvimSplit":{"pane":3,"dir":"right"}}"#, caps_none).is_err());
        assert!(
            parse_request_str(
                r#"{"NvimOpen":{"pane":3,"path":"src/lib.rs","line":10,"dir":"right","cwd":"/tmp"}}"#,
                caps_none
            )
            .is_err()
        );

        // Accepted when capable and valid.
        assert!(matches!(
            parse_request_str(r#"{"NvimSplit":{"pane":3,"dir":"down"}}"#, caps_all),
            Ok(Request::NvimSplit {
                pane: 3,
                dir: thurm_proto::SplitDir::Down
            })
        ));
        assert!(matches!(
            parse_request_str(
                r#"{"NvimOpen":{"pane":3,"path":"src/lib.rs","line":10,"dir":"right","cwd":"~/repo"}}"#,
                caps_all
            ),
            Ok(Request::NvimOpen {
                pane: 3,
                ref path,
                line: Some(10),
                dir: thurm_proto::SplitDir::Right,
                cwd: Some(ref cwd),
            }) if path == "src/lib.rs" && cwd == "~/repo"
        ));

        // Rejects invalid path, line == 0, and invalid cwd.
        for bad in [
            r#"{"NvimOpen":{"pane":3,"path":"","line":null,"dir":"right","cwd":null}}"#,
            r#"{"NvimOpen":{"pane":3,"path":"a\u0000b","line":null,"dir":"right","cwd":null}}"#,
            r#"{"NvimOpen":{"pane":3,"path":"a\u202eb","line":null,"dir":"right","cwd":null}}"#,
            r#"{"NvimOpen":{"pane":3,"path":"a\nb","line":null,"dir":"right","cwd":null}}"#,
            r#"{"NvimOpen":{"pane":3,"path":"src/lib.rs","line":0,"dir":"right","cwd":null}}"#,
            r#"{"NvimOpen":{"pane":3,"path":"src/lib.rs","line":1,"dir":"right","cwd":"relative/dir"}}"#,
            r#"{"NvimOpen":{"pane":3,"path":"src/lib.rs","line":1,"dir":"right","cwd":"/tmp/\u0600bad"}}"#,
        ] {
            assert!(
                parse_request_str(bad, caps_all).is_err(),
                "expected err for {bad}"
            );
        }
    }

    #[test]
    fn export_replay_request_caps_and_roundtrip() {
        use std::os::unix::net::UnixStream;
        use thurm_proto::{Envelope, ReplayCast, ServerMessage, codec};

        let export_json = r#"{"ExportReplay":{"pane":7}}"#;
        let caps_none = RequestCaps::default();
        let err = parse_request_str(export_json, caps_none).unwrap_err();
        assert_eq!(err, "this daemon does not support session replay export");

        let caps_replay = RequestCaps {
            replay: true,
            ..RequestCaps::default()
        };
        assert!(matches!(
            parse_request_str(export_json, caps_replay),
            Ok(Request::ExportReplay { pane: 7 })
        ));

        let (c_stream, mut s_stream) = UnixStream::pair().unwrap();
        let server = std::thread::spawn(move || {
            while let Ok(Some(env)) = codec::read_message::<_, Envelope>(&mut s_stream) {
                match env.request {
                    Request::Hello { .. } => {
                        let _ = codec::write_message(
                            &mut s_stream,
                            &ServerMessage::Response {
                                id: env.id,
                                result: Ok(Response::Hello {
                                    version: thurm_proto::PROTOCOL_VERSION,
                                    daemon_pid: 1,
                                    restored: false,
                                    build: "test".into(),
                                    capabilities: vec![
                                        thurm_proto::CAP_ACTIVE_SIZE.to_owned(),
                                        thurm_proto::CAP_REPLAY.to_owned(),
                                    ],
                                }),
                            },
                        );
                    }
                    Request::ExportReplay { pane } => {
                        let _ = codec::write_message(
                            &mut s_stream,
                            &ServerMessage::Response {
                                id: env.id,
                                result: Ok(Response::ReplayCast(ReplayCast {
                                    pane,
                                    cast: "{\"version\":2,\"width\":80,\"height\":24}\n[0.1,\"o\",\"hi\"]\n".into(),
                                    truncated: true,
                                })),
                            },
                        );
                    }
                    _ => break,
                }
            }
        });

        let client = new_connection(
            None,
            None,
            std::ptr::null_mut(),
            |on_ev, on_disc| {
                let cl = Client::from_stream(c_stream, "ffi-replay", false, &[], on_ev, on_disc)
                    .map_err(|e| e.to_string())?;
                Ok((cl, None))
            },
        )
        .unwrap();

        let caps = unsafe { RequestCaps::from_client(&(*client).client) };
        assert!(caps.replay);
        assert!(unsafe { thurm_has_capability(client, c"replay".as_ptr()) });

        let ptr = unsafe { thurm_request(client, c"{\"ExportReplay\":{\"pane\":7}}".as_ptr()) };
        assert!(!ptr.is_null());
        let resp_str = unsafe { CStr::from_ptr(ptr) }.to_str().unwrap().to_owned();
        unsafe { thurm_string_free(ptr) };
        let resp: serde_json::Value = serde_json::from_str(&resp_str).unwrap();
        assert_eq!(resp["ReplayCast"]["pane"], 7);
        assert_eq!(resp["ReplayCast"]["truncated"], true);
        assert!(resp["ReplayCast"]["cast"].as_str().unwrap().contains("\"version\":2"));

        unsafe { thurm_disconnect(client) };
        server.join().unwrap();
    }

    #[test]
    fn share_and_presence_request_caps_validation_and_event_serialization() {
        use std::os::unix::net::UnixStream;
        use thurm_proto::{
            Envelope, ServerMessage, ShareControlRequest, ShareInfo, ShareMode, ShareScope,
            ShareSessionState, codec,
        };

        let share_id = "AbCdEf0123456789_-abcd";
        let secret = "0123456789abcdefghijklmnopqrstuvwxyz_-ABCDE";

        let caps_all = RequestCaps {
            share: true,
            presence: true,
            ..RequestCaps::default()
        };
        let caps_none = RequestCaps::default();
        let share_only = RequestCaps {
            share: true,
            ..RequestCaps::default()
        };
        let presence_only = RequestCaps {
            presence: true,
            ..RequestCaps::default()
        };

        let create_json = r#"{"CreateShare":{"scope":{"pane":7},"mode":"read_only","ttl_secs":1800,"label":"  pair  "}}"#;
        let list_json = r#""ListShares""#;
        let revoke_json = format!(r#"{{"RevokeShare":{{"share_id":"{share_id}"}}}}"#);
        let auth_json = format!(
            r#"{{"AuthenticateShare":{{"share_id":"{share_id}","secret":"{secret}"}}}}"#
        );
        let req_ctrl_json = r#"{"RequestShareControl":{"reason":"  need to\nrun tests  "}}"#;
        let ans_ctrl_json = r#"{"AnswerShareControl":{"request_id":42,"allow":true}}"#;
        let status_json = r#""ShareStatus""#;
        let presence_json = r#"{"UpdatePresence":{"pane":7,"col":12,"row":4}}"#;

        for j in [
            create_json,
            list_json,
            revoke_json.as_str(),
            auth_json.as_str(),
            req_ctrl_json,
            ans_ctrl_json,
            status_json,
            presence_json,
        ] {
            assert!(
                parse_request_str(j, caps_none).is_err(),
                "expected capability refusal for {j}"
            );
        }

        // Cross-gating between share and presence capabilities.
        assert!(parse_request_str(presence_json, share_only).is_err());
        assert!(parse_request_str(list_json, presence_only).is_err());
        assert!(matches!(
            parse_request_str(presence_json, presence_only),
            Ok(Request::UpdatePresence {
                pane: 7,
                col: Some(12),
                row: Some(4)
            })
        ));

        // Validation & normalization when CAP_SHARE is present.
        assert!(matches!(
            parse_request_str(create_json, caps_all),
            Ok(Request::CreateShare {
                scope: ShareScope::Pane(7),
                mode: ShareMode::ReadOnly,
                ttl_secs: 1800,
                label: Some(ref lbl),
            }) if lbl == "pair"
        ));
        assert!(matches!(
            parse_request_str(list_json, caps_all),
            Ok(Request::ListShares)
        ));
        assert!(matches!(
            parse_request_str(&revoke_json, caps_all),
            Ok(Request::RevokeShare { share_id: Some(ref id) }) if id == share_id
        ));
        assert!(matches!(
            parse_request_str(r#"{"RevokeShare":{}}"#, caps_all),
            Ok(Request::RevokeShare { share_id: None })
        ));
        assert!(matches!(
            parse_request_str(&auth_json, caps_all),
            Ok(Request::AuthenticateShare { share_id: ref id, secret: ref s })
                if id == share_id && s == secret
        ));
        assert!(matches!(
            parse_request_str(req_ctrl_json, caps_all),
            Ok(Request::RequestShareControl { reason: Some(ref r) })
                if r == "need to run tests"
        ));
        assert!(matches!(
            parse_request_str(ans_ctrl_json, caps_all),
            Ok(Request::AnswerShareControl {
                request_id: 42,
                allow: true
            })
        ));
        assert!(matches!(
            parse_request_str(status_json, caps_all),
            Ok(Request::ShareStatus)
        ));

        // Reject invalid TTL, labels, reasons, share IDs, and secrets.
        for bad in [
            r#"{"CreateShare":{"scope":{"pane":7},"mode":"read_only","ttl_secs":0}}"#,
            r#"{"CreateShare":{"scope":{"pane":7},"mode":"read_only","ttl_secs":9}}"#,
            r#"{"CreateShare":{"scope":{"pane":7},"mode":"read_only","ttl_secs":86401}}"#,
            r#"{"CreateShare":{"scope":{"pane":7},"mode":"read_only","ttl_secs":60,"label":"   "}}"#,
            r#"{"CreateShare":{"scope":{"pane":7},"mode":"read_only","ttl_secs":60,"label":"bad\nlabel"}}"#,
            &format!(
                r#"{{"CreateShare":{{"scope":{{"pane":7}},"mode":"read_only","ttl_secs":60,"label":"{}"}}}}"#,
                "x".repeat(129)
            ),
            r#"{"RevokeShare":{"share_id":"too-short"}}"#,
            r#"{"AuthenticateShare":{"share_id":"too-short","secret":"too-short"}}"#,
            &format!(
                r#"{{"AuthenticateShare":{{"share_id":"{share_id}","secret":"bad"}}}}"#
            ),
            r#"{"RequestShareControl":{"reason":"   "}}"#,
            r#"{"RequestShareControl":{"reason":"bad\u001b[31m"}}"#,
            &format!(
                r#"{{"RequestShareControl":{{"reason":"{}"}}}}"#,
                "r".repeat(161)
            ),
        ] {
            assert!(
                parse_request_str(bad, caps_all).is_err(),
                "expected validation error for {bad}"
            );
        }

        // RequestCaps::from_client + ShareControlRequested event dispatch over live stream.
        let (c_stream, mut s_stream) = UnixStream::pair().unwrap();
        let events = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
        let events_ctx = events.clone();

        extern "C" fn collect_share_event(ctx: *mut c_void, json: *const c_char) {
            let events = unsafe { &*(ctx as *const Mutex<Vec<serde_json::Value>>) };
            let s = unsafe { CStr::from_ptr(json) }.to_str().unwrap();
            events.lock().push(serde_json::from_str(s).unwrap());
        }

        let share_id_srv = share_id.to_owned();
        let server = std::thread::spawn(move || {
            let share_info = ShareInfo {
                id: share_id_srv.clone(),
                scope: ShareScope::Pane(7),
                mode: ShareMode::ReadOnly,
                label: Some("pair".into()),
                created_at_ms: 1_700_000_000_000,
                expires_at_ms: 1_700_001_800_000,
                peer_count: 1,
                pending_control_requests: vec![],
            };
            while let Ok(Some(env)) = codec::read_message::<_, Envelope>(&mut s_stream) {
                match env.request {
                    Request::Hello { .. } => {
                        let _ = codec::write_message(
                            &mut s_stream,
                            &ServerMessage::Response {
                                id: env.id,
                                result: Ok(Response::Hello {
                                    version: thurm_proto::PROTOCOL_VERSION,
                                    daemon_pid: 1,
                                    restored: false,
                                    build: "test".into(),
                                    capabilities: vec![
                                        thurm_proto::CAP_ACTIVE_SIZE.to_owned(),
                                        thurm_proto::CAP_SHARE.to_owned(),
                                        thurm_proto::CAP_PRESENCE.to_owned(),
                                    ],
                                }),
                            },
                        );
                        let _ = codec::write_message(
                            &mut s_stream,
                            &ServerMessage::Event(Event::ShareControlRequested(
                                ShareControlRequest {
                                    request_id: 99,
                                    share_id: share_id_srv.clone(),
                                    peer_id: 5,
                                    peer_display: "guest@example.com".into(),
                                    peer_node: Some("laptop".into()),
                                    reason: Some("let me type".into()),
                                    scope: ShareScope::Pane(7),
                                    requested_at_ms: 1_700_000_000_500,
                                },
                            )),
                        );
                    }
                    Request::ListShares => {
                        let _ = codec::write_message(
                            &mut s_stream,
                            &ServerMessage::Response {
                                id: env.id,
                                result: Ok(Response::Shares(vec![share_info.clone()])),
                            },
                        );
                    }
                    Request::ShareStatus => {
                        let _ = codec::write_message(
                            &mut s_stream,
                            &ServerMessage::Response {
                                id: env.id,
                                result: Ok(Response::ShareSession(ShareSessionState {
                                    is_share: false,
                                    share_id: None,
                                    peer_id: 1,
                                    scope: None,
                                    interactive: true,
                                    can_edit_layout: true,
                                    expires_at_ms: None,
                                    control_requested: false,
                                })),
                            },
                        );
                    }
                    _ => break,
                }
            }
        });

        let client = new_connection(
            Some(collect_share_event),
            None,
            Arc::as_ptr(&events_ctx) as *mut c_void,
            |on_ev, on_disc| {
                let cl = Client::from_stream(c_stream, "ffi-share", false, &[], on_ev, on_disc)
                    .map_err(|e| e.to_string())?;
                Ok((cl, None))
            },
        )
        .unwrap();

        let caps = unsafe { RequestCaps::from_client(&(*client).client) };
        assert!(caps.share);
        assert!(caps.presence);
        assert!(unsafe { thurm_has_capability(client, c"share".as_ptr()) });
        assert!(unsafe { thurm_has_capability(client, c"presence".as_ptr()) });

        let ptr = unsafe { thurm_request(client, c"\"ListShares\"".as_ptr()) };
        assert!(!ptr.is_null());
        let resp_str = unsafe { CStr::from_ptr(ptr) }.to_str().unwrap().to_owned();
        unsafe { thurm_string_free(ptr) };
        let resp: serde_json::Value = serde_json::from_str(&resp_str).unwrap();
        assert_eq!(resp["Shares"][0]["id"], share_id);

        for _ in 0..50 {
            if events
                .lock()
                .iter()
                .any(|v| v.get("ShareControlRequested").is_some())
            {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let received = events.lock().clone();
        assert!(
            received
                .iter()
                .any(|v| v["ShareControlRequested"]["request_id"] == 99
                    && v["ShareControlRequested"]["share_id"] == share_id),
            "expected Event::ShareControlRequested JSON, got {received:?}"
        );

        unsafe { thurm_disconnect(client) };
        server.join().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn ffi_entry_ignores_sigpipe_under_sig_dfl() {
        const SENTINEL: &str = "THURM_FFI_SIGPIPE_CHILD";
        if std::env::var_os(SENTINEL).as_deref() != Some(std::ffi::OsStr::new("1")) {
            use std::os::unix::process::ExitStatusExt;
            let exe = std::env::current_exe().expect("current_exe");
            let test_name = format!(
                "{}::ffi_entry_ignores_sigpipe_under_sig_dfl",
                module_path!().split_once("::").map_or("", |(_, rest)| rest)
            );
            let output = std::process::Command::new(exe)
                .args(["--exact", &test_name, "--nocapture"])
                .env(SENTINEL, "1")
                .output()
                .expect("run SIGPIPE FFI subprocess test");
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                output.status.success() && stdout.contains("1 passed"),
                "SIGPIPE FFI subprocess test failed (status={:?}, signal={:?})\nstdout:\n{stdout}\nstderr:\n{stderr}",
                output.status,
                output.status.signal()
            );
            return;
        }

        unsafe {
            assert_ne!(
                libc::signal(libc::SIGPIPE, libc::SIG_DFL),
                libc::SIG_ERR,
                "reset SIGPIPE to SIG_DFL"
            );
        }

        let missing = CString::new(format!(
            "/tmp/thurm-nonexistent-sigpipe-{}.sock",
            std::process::id()
        ))
        .unwrap();
        let client_name = CString::new("sigpipe-test").unwrap();
        let mut err: *mut c_char = std::ptr::null_mut();
        let client = unsafe {
            thurm_connect_socket(
                missing.as_ptr(),
                std::ptr::null(),
                client_name.as_ptr(),
                None,
                None,
                std::ptr::null_mut(),
                &mut err,
            )
        };
        assert!(client.is_null(), "nonexistent socket must not connect");
        if !err.is_null() {
            unsafe { thurm_string_free(err) };
        }

        let mut sa: libc::sigaction = unsafe { std::mem::zeroed() };
        let rc = unsafe { libc::sigaction(libc::SIGPIPE, std::ptr::null(), &mut sa) };
        assert_eq!(rc, 0, "sigaction(SIGPIPE) failed");
        assert_eq!(
            sa.sa_sigaction,
            libc::SIG_IGN,
            "thurm_connect_socket must install SIG_IGN for SIGPIPE"
        );
    }

    #[cfg(unix)]
    #[test]
    fn ffi_entry_preserves_custom_sigpipe_handler() {
        const SENTINEL: &str = "THURM_FFI_CUSTOM_SIGPIPE_CHILD";
        if std::env::var_os(SENTINEL).as_deref() != Some(std::ffi::OsStr::new("1")) {
            use std::os::unix::process::ExitStatusExt;
            let exe = std::env::current_exe().expect("current_exe");
            let test_name = format!(
                "{}::ffi_entry_preserves_custom_sigpipe_handler",
                module_path!().split_once("::").map_or("", |(_, rest)| rest)
            );
            let output = std::process::Command::new(exe)
                .args(["--exact", &test_name, "--nocapture"])
                .env(SENTINEL, "1")
                .output()
                .expect("run custom SIGPIPE FFI subprocess test");
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                output.status.success() && stdout.contains("1 passed"),
                "custom SIGPIPE FFI subprocess test failed (status={:?}, signal={:?})\nstdout:\n{stdout}\nstderr:\n{stderr}",
                output.status,
                output.status.signal()
            );
            return;
        }

        extern "C" fn custom_handler(_sig: libc::c_int) {}
        let handler_addr = custom_handler as *const () as libc::sighandler_t;
        unsafe {
            assert_ne!(
                libc::signal(libc::SIGPIPE, handler_addr),
                libc::SIG_ERR,
                "install custom SIGPIPE handler"
            );
        }

        let missing = CString::new(format!(
            "/tmp/thurm-nonexistent-custom-sigpipe-{}.sock",
            std::process::id()
        ))
        .unwrap();
        let client_name = CString::new("sigpipe-custom-test").unwrap();
        let mut err: *mut c_char = std::ptr::null_mut();
        let client = unsafe {
            thurm_connect_socket(
                missing.as_ptr(),
                std::ptr::null(),
                client_name.as_ptr(),
                None,
                None,
                std::ptr::null_mut(),
                &mut err,
            )
        };
        assert!(client.is_null(), "nonexistent socket must not connect");
        if !err.is_null() {
            unsafe { thurm_string_free(err) };
        }

        let mut sa: libc::sigaction = unsafe { std::mem::zeroed() };
        let rc = unsafe { libc::sigaction(libc::SIGPIPE, std::ptr::null(), &mut sa) };
        assert_eq!(rc, 0, "sigaction(SIGPIPE) failed");
        assert_eq!(
            sa.sa_sigaction, handler_addr,
            "thurm_connect_socket must preserve a preinstalled custom SIGPIPE handler"
        );
    }

    #[test]
    fn agent_launcher_capability_gating_json_roundtrip_and_desktop_hello() {
        let caps_all = RequestCaps {
            agent_launcher: true,
            ..RequestCaps::default()
        };
        let caps_none = RequestCaps::default();

        // Capability gating when daemon does not advertise CAP_AGENT_LAUNCHER.
        assert!(parse_request_str(r#""ListAgentLaunchOptions""#, caps_none).is_err());
        assert!(
            parse_request_str(
                r#"{"LaunchAgentPane":{"preset":"claude","mode":"standard"}}"#,
                caps_none,
            )
            .is_err()
        );

        // JSON parsing & validation when CAP_AGENT_LAUNCHER is present.
        assert!(matches!(
            parse_request_str(r#""ListAgentLaunchOptions""#, caps_all),
            Ok(Request::ListAgentLaunchOptions)
        ));
        let parsed = parse_request_str(
            r#"{"LaunchAgentPane":{"preset":"claude","cwd":"/tmp/work","inherit_cwd_from":7,"size":{"cols":100,"rows":30,"cell_width":8,"cell_height":16},"model":"sonnet","mode":"plan","initial_prompt":"Hello\r\nworld","idempotency_key":"k-launch-1"}}"#,
            caps_all,
        )
        .unwrap();
        assert!(matches!(
            parsed,
            Request::LaunchAgentPane {
                ref preset,
                ref cwd,
                inherit_cwd_from: Some(7),
                ref model,
                mode: thurm_proto::AgentLaunchMode::Plan,
                ref initial_prompt,
                ref idempotency_key,
                ..
            } if preset == "claude"
                && cwd.as_deref() == Some("/tmp/work")
                && model.as_deref() == Some("sonnet")
                && initial_prompt.as_deref() == Some("Hello\nworld")
                && idempotency_key.as_deref() == Some("k-launch-1")
        ));

        // Invalid model / control bytes in prompt / bad idempotency key rejected at FFI boundary.
        assert!(
            parse_request_str(
                r#"{"LaunchAgentPane":{"preset":"claude","model":"--exec=sh","mode":"standard"}}"#,
                caps_all,
            )
            .is_err()
        );
        assert!(
            parse_request_str(
                r#"{"LaunchAgentPane":{"preset":"claude","initial_prompt":"hi\u0000there","mode":"standard"}}"#,
                caps_all,
            )
            .is_err()
        );
        assert!(
            parse_request_str(
                r#"{"LaunchAgentPane":{"preset":"claude","idempotency_key":"   ","mode":"standard"}}"#,
                caps_all,
            )
            .is_err()
        );

        // Whitespace-only initial_prompt normalizes to None.
        assert!(matches!(
            parse_request_str(
                r#"{"LaunchAgentPane":{"preset":"codex","initial_prompt":"  \r\n\t ","mode":"standard"}}"#,
                caps_all,
            ),
            Ok(Request::LaunchAgentPane {
                initial_prompt: None,
                ..
            })
        ));

        // Response::AgentLaunchOptions JSON roundtrip.
        let resp = thurm_proto::Response::AgentLaunchOptions(vec![
            thurm_proto::AgentLaunchOption {
                kind: "claude".into(),
                name: "Claude Code".into(),
                preset: "claude".into(),
                available: true,
                default_model: None,
                models: vec!["sonnet".into(), "opus".into()],
                modes: vec![
                    thurm_proto::AgentLaunchMode::Standard,
                    thurm_proto::AgentLaunchMode::Plan,
                ],
            },
        ]);
        let resp_json = serde_json::to_string(&resp).unwrap();
        let decoded: thurm_proto::Response = serde_json::from_str(&resp_json).unwrap();
        assert_eq!(serde_json::to_string(&decoded).unwrap(), resp_json);

        // Desktop Hello advertises CAP_AGENT_LAUNCHER exactly once and populates RequestCaps.
        #[cfg(unix)]
        {
            use std::os::unix::net::UnixStream;
            use thurm_proto::{Envelope, Response, ServerMessage, codec};

            let (c_stream, mut s_stream) = UnixStream::pair().unwrap();
            let (caps_tx, caps_rx) = std::sync::mpsc::channel();
            let server = std::thread::spawn(move || {
                let hello: Envelope = codec::read_message(&mut s_stream).unwrap().unwrap();
                if let Request::Hello { capabilities, .. } = hello.request {
                    let _ = caps_tx.send(capabilities);
                }
                codec::write_message(
                    &mut s_stream,
                    &ServerMessage::Response {
                        id: hello.id,
                        result: Ok(Response::Hello {
                            version: thurm_proto::PROTOCOL_VERSION,
                            daemon_pid: 1,
                            restored: false,
                            build: String::new(),
                            capabilities: thurm_proto::CAPABILITIES
                                .iter()
                                .copied()
                                .map(str::to_owned)
                                .collect(),
                        }),
                    },
                )
                .unwrap();
                let _ = codec::read_message::<_, Envelope>(&mut s_stream);
            });

            let client = ::thurm_client::Client::from_stream(
                c_stream,
                "desktop-launcher-cap-test",
                true,
                remote_capabilities(),
                |_| {},
                || {},
            )
            .unwrap();
            let sent = caps_rx.recv_timeout(std::time::Duration::from_secs(2)).unwrap();
            assert_eq!(
                sent.iter()
                    .filter(|c| c.as_str() == thurm_proto::CAP_AGENT_LAUNCHER)
                    .count(),
                1
            );
            assert!(RequestCaps::from_client(&client).agent_launcher);
            drop(client);
            server.join().unwrap();

            // Old protocol-18 daemon without CAP_AGENT_LAUNCHER: exported `thurm_request` must
            // fail locally with an unsupported error and keep both launcher requests off the wire,
            // so the first request the peer sees after Hello is Ping.
            let (c_old, mut s_old) = UnixStream::pair().unwrap();
            let (seen_tx, seen_rx) = std::sync::mpsc::channel::<Request>();
            let old_server = std::thread::spawn(move || {
                while let Ok(Some(env)) = codec::read_message::<_, Envelope>(&mut s_old) {
                    match env.request {
                        Request::Hello { .. } => {
                            let _ = codec::write_message(
                                &mut s_old,
                                &ServerMessage::Response {
                                    id: env.id,
                                    result: Ok(Response::Hello {
                                        version: thurm_proto::PROTOCOL_VERSION,
                                        daemon_pid: 1,
                                        restored: false,
                                        build: "old".into(),
                                        capabilities: vec![thurm_proto::CAP_ACTIVE_SIZE.to_owned()],
                                    }),
                                },
                            );
                        }
                        Request::Ping => {
                            let _ = seen_tx.send(Request::Ping);
                            let _ = codec::write_message(
                                &mut s_old,
                                &ServerMessage::Response {
                                    id: env.id,
                                    result: Ok(Response::Ok),
                                },
                            );
                            break;
                        }
                        other => {
                            let _ = seen_tx.send(other);
                            break;
                        }
                    }
                }
            });

            let old_client = new_connection(None, None, std::ptr::null_mut(), |on_ev, on_disc| {
                let cl = Client::from_stream(
                    c_old,
                    "ffi-launcher-old-daemon",
                    false,
                    &[],
                    on_ev,
                    on_disc,
                )
                .map_err(|e| e.to_string())?;
                Ok((cl, None))
            })
            .unwrap();
            assert!(!unsafe { thurm_has_capability(old_client, c"agent-launcher".as_ptr()) });

            let valid_list = CString::new(r#""ListAgentLaunchOptions""#).unwrap();
            let valid_launch = CString::new(
                r#"{"LaunchAgentPane":{"preset":"claude","cwd":"/tmp/work","inherit_cwd_from":7,"size":{"cols":100,"rows":30,"cell_width":8,"cell_height":16},"model":"sonnet","mode":"plan","initial_prompt":"Hello\r\nworld","idempotency_key":"k-launch-1"}}"#,
            )
            .unwrap();
            for req_c in [&valid_list, &valid_launch] {
                let ptr = unsafe { thurm_request(old_client, req_c.as_ptr()) };
                assert!(!ptr.is_null());
                let resp_str = unsafe { CStr::from_ptr(ptr) }.to_str().unwrap().to_owned();
                unsafe { thurm_string_free(ptr) };
                let v: serde_json::Value = serde_json::from_str(&resp_str).unwrap();
                let err_msg = v["error"].as_str().unwrap_or("");
                assert!(
                    err_msg.contains("agent-launcher"),
                    "expected unsupported error, got {resp_str}"
                );
            }

            let ping_c = CString::new(r#""Ping""#).unwrap();
            let ptr = unsafe { thurm_request(old_client, ping_c.as_ptr()) };
            assert!(!ptr.is_null());
            let resp_str = unsafe { CStr::from_ptr(ptr) }.to_str().unwrap().to_owned();
            unsafe { thurm_string_free(ptr) };
            assert_eq!(resp_str, r#""Ok""#);

            let first_after_hello = seen_rx.recv_timeout(std::time::Duration::from_secs(2)).unwrap();
            assert!(
                matches!(first_after_hello, Request::Ping),
                "expected Ping as first request after Hello, got {first_after_hello:?}"
            );

            unsafe { thurm_disconnect(old_client) };
            old_server.join().unwrap();
        }
    }

    #[test]
    fn connect_with_flags_rejects_unknown_bits_and_undo_restored_with_identity_evicts_cache() {
        use thurm_proto::{Envelope, PROTOCOL_VERSION, PaneInfo, ServerMessage, codec};

        // 1. Unknown flag bits fail closed before connecting.
        let mut err: *mut c_char = std::ptr::null_mut();
        let bad = unsafe {
            thurm_connect_socket_with_flags(
                c"/nonexistent.sock".as_ptr(),
                std::ptr::null(),
                c"flag-test".as_ptr(),
                1u64 << 63,
                None,
                None,
                std::ptr::null_mut(),
                &mut err,
            )
        };
        assert!(bad.is_null());
        assert!(!err.is_null());
        let err_msg = unsafe { CStr::from_ptr(err) }.to_string_lossy().into_owned();
        unsafe { thurm_string_free(err) };
        assert!(err_msg.contains("unknown connect flags"), "{err_msg}");

        // 2. UndoRestoredWithIdentity evicts local pane cache and works through thurm_undo_close.
        let (c_stream, mut s_stream) = std::os::unix::net::UnixStream::pair().unwrap();
        let server = std::thread::spawn(move || {
            let env: Envelope = codec::read_message(&mut s_stream).unwrap().unwrap();
            let Request::Hello { .. } = env.request else {
                panic!("expected Hello");
            };
            codec::write_message(
                &mut s_stream,
                &ServerMessage::Response {
                    id: env.id,
                    result: Ok(Response::Hello {
                        version: PROTOCOL_VERSION,
                        daemon_pid: 1,
                        restored: false,
                        build: "test".into(),
                        capabilities: vec![
                            thurm_proto::CAP_ACTIVE_SIZE.into(),
                            thurm_proto::CAP_UNDO_CLOSE.into(),
                            thurm_proto::CAP_PANE_UID.into(),
                        ],
                    }),
                },
            )
            .unwrap();
            while let Ok(Some(env)) = codec::read_message::<_, Envelope>(&mut s_stream) {
                match env.request {
                    Request::UndoClose => {
                        let ident = thurm_proto::PaneIdentity::from_info(
                            PaneInfo {
                                id: 5,
                                title: "zsh".into(),
                                alive: false,
                                ..Default::default()
                            },
                            Some("done".into()),
                            "0123456789abcdef0123456789abcdef".into(),
                        );
                        codec::write_message(
                            &mut s_stream,
                            &ServerMessage::Response {
                                id: env.id,
                                result: Ok(Response::UndoRestoredWithIdentity {
                                    panes: vec![ident],
                                }),
                            },
                        )
                        .unwrap();
                    }
                    _ => {
                        codec::write_message(
                            &mut s_stream,
                            &ServerMessage::Response {
                                id: env.id,
                                result: Ok(Response::Ok),
                            },
                        )
                        .unwrap();
                    }
                }
            }
        });

        let client = new_connection(None, None, std::ptr::null_mut(), |on_ev, on_disc| {
            let cl = Client::from_stream(
                c_stream,
                "undo-ident-ffi",
                true,
                &[thurm_proto::CAP_PANE_UID],
                on_ev,
                on_disc,
            )
            .map_err(|e| e.to_string())?;
            Ok((cl, None))
        })
        .unwrap();

        let size = thurm_proto::PaneSize {
            cols: 40,
            rows: 10,
            cell_width: 8,
            cell_height: 16,
        };
        let entry = LocalEntry::new(LocalPane {
            term: thurm_term::Terminal::new(size, thurm_term::EngineConfig::default()),
            view: thurm_term::ClientView::new(),
            seq: None,
        });
        unsafe {
            let c_ref = &*client;
            c_ref.shared.locals.lock().insert(5, entry);
            let mut info = std::mem::zeroed::<thurm_grid_info>();
            let mut cells: *const thurm_cell = std::ptr::null();
            assert!(thurm_grid_lock(client, 5, &mut info, &mut cells));
            thurm_grid_unlock(client, 5);

            let req = CString::new(r#""UndoClose""#).unwrap();
            let raw = thurm_request_timeout(client, req.as_ptr(), 5000);
            assert!(!raw.is_null());
            let json = CStr::from_ptr(raw).to_str().unwrap().to_owned();
            thurm_string_free(raw);
            assert!(json.contains("UndoRestoredWithIdentity"), "{json}");
            assert!(json.contains("0123456789abcdef0123456789abcdef"), "{json}");
            assert!(
                !thurm_grid_lock(client, 5, &mut info, &mut cells),
                "UndoRestoredWithIdentity must evict stale local cache for restored pane"
            );

            // Legacy C helper `thurm_undo_close` also decodes UndoRestoredWithIdentity into [PaneInfo].
            let c_ptr = thurm_undo_close(client);
            assert!(!c_ptr.is_null());
            let c_json = CStr::from_ptr(c_ptr).to_str().unwrap().to_owned();
            thurm_string_free(c_ptr);
            let parsed: Vec<PaneInfo> = serde_json::from_str(&c_json).unwrap();
            assert_eq!(parsed.len(), 1);
            assert_eq!(parsed[0].id, 5);

            thurm_disconnect(client);
        }
        server.join().unwrap();
    }

    #[test]
    fn connect_socket_connectors_translate_pane_uid_flag_into_hello_capabilities() {
        use std::os::unix::net::UnixListener;
        use thurm_proto::{Envelope, Request, Response, ServerMessage, codec};

        let tmp = short_socket_dir("cf");
        let sock_path = tmp.join("d.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();

        let (caps_tx, caps_rx) = std::sync::mpsc::channel::<Vec<String>>();
        let server = std::thread::spawn(move || {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let env: Envelope = codec::read_message(&mut stream).unwrap().unwrap();
                let Request::Hello { capabilities, .. } = env.request else {
                    panic!("expected Hello, got {:?}", env.request);
                };
                let mut negotiated: Vec<String> = thurm_proto::CAPABILITIES
                    .iter()
                    .map(|c| (*c).to_owned())
                    .collect();
                if capabilities.iter().any(|c| c == thurm_proto::CAP_PANE_UID) {
                    negotiated.push(thurm_proto::CAP_PANE_UID.to_owned());
                }
                caps_tx.send(capabilities).unwrap();
                codec::write_message(
                    &mut stream,
                    &ServerMessage::Response {
                        id: env.id,
                        result: Ok(Response::Hello {
                            version: thurm_proto::PROTOCOL_VERSION,
                            daemon_pid: 1,
                            restored: false,
                            capabilities: negotiated,
                            build: String::new(),
                        }),
                    },
                )
                .unwrap();
                while let Ok(Some(req)) = codec::read_message::<_, Envelope>(&mut stream) {
                    let _ = codec::write_message(
                        &mut stream,
                        &ServerMessage::Response {
                            id: req.id,
                            result: Ok(Response::Ok),
                        },
                    );
                }
            }
        });

        let c_sock = CString::new(sock_path.to_str().unwrap()).unwrap();
        let c_name = CString::new("ffi-flag-test").unwrap();
        let c_cap = CString::new(thurm_proto::CAP_PANE_UID).unwrap();
        let c_status_cap = CString::new(thurm_proto::CAP_AGENT_STATUS_SINCE).unwrap();

        unsafe {
            // 1. Legacy zero-flags wrapper must NOT advertise CAP_PANE_UID or CAP_AGENT_STATUS_SINCE.
            let mut err: *mut c_char = std::ptr::null_mut();
            let legacy = thurm_connect_socket(
                c_sock.as_ptr(),
                std::ptr::null(),
                c_name.as_ptr(),
                None,
                None,
                std::ptr::null_mut(),
                &mut err,
            );
            assert!(err.is_null(), "legacy connect failed");
            assert!(!legacy.is_null());
            let legacy_caps = caps_rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
            assert!(
                !legacy_caps.iter().any(|c| c == thurm_proto::CAP_PANE_UID),
                "thurm_connect_socket must not advertise CAP_PANE_UID: {legacy_caps:?}"
            );
            assert!(
                !legacy_caps
                    .iter()
                    .any(|c| c == thurm_proto::CAP_AGENT_STATUS_SINCE),
                "thurm_connect_socket must not advertise CAP_AGENT_STATUS_SINCE: {legacy_caps:?}"
            );
            assert!(!thurm_has_capability(legacy, c_cap.as_ptr()));
            assert!(!thurm_has_capability(legacy, c_status_cap.as_ptr()));
            thurm_disconnect(legacy);

            // 2. Flag-aware connector with THURM_CONNECT_FLAG_PANE_UID | THURM_CONNECT_FLAG_AGENT_STATUS_SINCE
            //    MUST advertise both capabilities.
            let opted = thurm_connect_socket_with_flags(
                c_sock.as_ptr(),
                std::ptr::null(),
                c_name.as_ptr(),
                THURM_CONNECT_FLAG_PANE_UID | THURM_CONNECT_FLAG_AGENT_STATUS_SINCE,
                None,
                None,
                std::ptr::null_mut(),
                &mut err,
            );
            assert!(err.is_null(), "opted-in connect failed");
            assert!(!opted.is_null());
            let opted_caps = caps_rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
            assert!(
                opted_caps.iter().any(|c| c == thurm_proto::CAP_PANE_UID),
                "thurm_connect_socket_with_flags(THURM_CONNECT_FLAG_PANE_UID) must advertise CAP_PANE_UID: {opted_caps:?}"
            );
            assert!(
                opted_caps
                    .iter()
                    .any(|c| c == thurm_proto::CAP_AGENT_STATUS_SINCE),
                "thurm_connect_socket_with_flags(THURM_CONNECT_FLAG_AGENT_STATUS_SINCE) must advertise CAP_AGENT_STATUS_SINCE: {opted_caps:?}"
            );
            assert!(thurm_has_capability(opted, c_cap.as_ptr()));
            thurm_disconnect(opted);
        }

        server.join().unwrap();
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn blocks_capture_gate_skips_command_block_snapshots_until_enabled() {
        use thurm_proto::{Envelope, ServerMessage, codec};

        let (client_stream, server_stream) = std::os::unix::net::UnixStream::pair().unwrap();
        let server = std::thread::spawn(move || {
            let mut peer = server_stream;
            let hello: Envelope = codec::read_message(&mut peer).unwrap().unwrap();
            codec::write_message(
                &mut peer,
                &ServerMessage::Response {
                    id: hello.id,
                    result: Ok(Response::Hello {
                        version: thurm_proto::PROTOCOL_VERSION,
                        daemon_pid: 1,
                        restored: false,
                        build: String::new(),
                        capabilities: vec![thurm_proto::CAP_ACTIVE_SIZE.to_owned()],
                    }),
                },
            )
            .unwrap();
            while let Ok(Some(_env)) = codec::read_message::<_, Envelope>(&mut peer) {}
        });

        let client = new_connection(None, None, std::ptr::null_mut(), |on_ev, on_disc| {
            Client::from_stream(client_stream, "test-blocks-gate", true, &[], on_ev, on_disc)
                .map(|c| (c, None))
                .map_err(|e| e.to_string())
        })
        .unwrap();
        unsafe { thurm_set_blocks_capture_enabled(client, false) };

        let c = unsafe { client_ref(client) }.unwrap();
        let size = PaneSize {
            cols: 80,
            rows: 24,
            cell_width: 8,
            cell_height: 16,
        };
        let mut term = Terminal::new(size, EngineConfig::default());
        term.advance(b"\x1b]133;A\x07$ \x1b]133;B\x07echo ok\x1b]133;C\x07ok\r\n\x1b]133;D;0\x07");
        term.advance(&thurm_term::encode_flow_apc_frame(
            br#"{"v":1,"id":"f1","title":"Flow","icon":"checkmark.circle","nodes":[{"kind":"badge","text":"ok","tone":"success"}]}"#,
        ));
        let entry = LocalEntry::new(LocalPane {
            term,
            view: ClientView::new(),
            seq: None,
        });
        c.shared.locals.lock().insert(1, entry);

        let lock_info_for = |last_gen: u64| -> thurm_grid_info {
            let mut info = thurm_grid_info::default();
            let mut cells: *const thurm_cell = std::ptr::null();
            assert!(unsafe { thurm_grid_lock_for(client, 1, last_gen, &mut info, &mut cells) });
            unsafe { thurm_grid_unlock(client, 1) };
            info
        };
        let read_sync = |expected_gen: u64| -> (i32, Option<String>) {
            let mut ptr: *mut c_char = std::ptr::null_mut();
            let status =
                unsafe { thurm_pane_blocks_json_sync(client, 1, expected_gen, true, &mut ptr) };
            let text = if ptr.is_null() {
                None
            } else {
                let s = unsafe { CStr::from_ptr(ptr) }.to_string_lossy().into_owned();
                unsafe { thurm_string_free(ptr) };
                Some(s)
            };
            (status, text)
        };

        let info_off = lock_info_for(0);
        assert!(
            c.shared.published_blocks.lock().is_empty(),
            "disabled blocks capture must not populate published_blocks"
        );
        assert!(
            c.shared
                .grids
                .lock()
                .get(&1)
                .unwrap()
                .lock_arc()
                .last_captured_blocks_key
                .is_none()
        );
        assert_eq!(read_sync(info_off.blocks_generation), (0, None));
        let flow_ptr = unsafe { thurm_pane_flow_cards_json(client, 1) };
        assert!(!flow_ptr.is_null(), "flow cards must remain captured independently");
        let flow_json = unsafe { CStr::from_ptr(flow_ptr) }.to_string_lossy().into_owned();
        unsafe { thurm_string_free(flow_ptr) };
        assert!(flow_json.contains("\"Flow\""));

        // Re-enabling immediately backfills idle framed panes before the next grid lock.
        unsafe { thurm_set_blocks_capture_enabled(client, true) };
        let backfilled_gen = {
            let published = c.shared.published_blocks.lock();
            published
                .get(&1)
                .expect("re-enabling blocks capture must immediately backfill published_blocks")
                .grid_blocks_gen
        };
        assert!(backfilled_gen > info_off.blocks_generation);
        let (status, json) = read_sync(backfilled_gen);
        assert_eq!(status, 1);
        let parsed: serde_json::Value = serde_json::from_str(&json.unwrap()).unwrap();
        assert_eq!(parsed.as_array().unwrap().len(), 1);
        assert_eq!(parsed[0]["command"].as_str(), Some("echo ok"));

        // Generation-based readers see the idle backfill as a metadata-only update.
        let info_on = lock_info_for(info_off.generation);
        assert!(info_on.generation > info_off.generation);
        assert_eq!(info_on.blocks_generation, backfilled_gen);
        assert_eq!(info_on.dirty_rows, 0);

        // Disabling and re-enabling while a grid is locked must not self-deadlock, and the next
        // grid lock on the idle pane must advance both generations and publish the blocks.
        let mut held_info = thurm_grid_info::default();
        let mut held_cells: *const thurm_cell = std::ptr::null();
        assert!(unsafe { thurm_grid_lock(client, 1, &mut held_info, &mut held_cells) });
        unsafe { thurm_set_blocks_capture_enabled(client, false) };
        assert!(c.shared.published_blocks.lock().is_empty());
        assert_eq!(read_sync(info_on.blocks_generation), (0, None));
        unsafe { thurm_set_blocks_capture_enabled(client, true) };
        assert!(
            !c.shared.published_blocks.lock().contains_key(&1),
            "busy grid must defer backfill until next grid lock"
        );
        unsafe { thurm_grid_unlock(client, 1) };
        let info_after_busy = lock_info_for(info_on.generation);
        assert!(info_after_busy.generation > info_on.generation);
        assert!(info_after_busy.blocks_generation > info_on.blocks_generation);
        assert_eq!(info_after_busy.dirty_rows, 0);
        let (status, json) = read_sync(info_after_busy.blocks_generation);
        assert_eq!(status, 1);
        let parsed: serde_json::Value = serde_json::from_str(&json.unwrap()).unwrap();
        assert_eq!(parsed[0]["command"].as_str(), Some("echo ok"));

        // Output arriving while disabled followed by a synchronized update must defer backfill
        // so the older published grid never pairs with newer block coordinates.
        unsafe { thurm_set_blocks_capture_enabled(client, false) };
        {
            let local = c.shared.local_entry(1).unwrap();
            let mut guard = local.pane.lock();
            guard.as_mut().unwrap().term.advance(
                b"\x1b]133;A\x07$ \x1b]133;B\x07echo newer\x1b]133;C\x07newer\r\n\x1b]133;D;0\x07",
            );
        }
        unsafe { thurm_set_blocks_capture_enabled(client, true) };
        assert!(
            !c.shared.published_blocks.lock().contains_key(&1),
            "advanced terminal state must not backfill onto the old published grid"
        );
        {
            let local = c.shared.local_entry(1).unwrap();
            let mut guard = local.pane.lock();
            guard.as_mut().unwrap().term.advance(b"\x1b[?2026h");
        }
        let info_held = lock_info_for(info_after_busy.generation);
        assert_eq!(info_held.blocks_generation, info_after_busy.blocks_generation);
        assert_eq!(read_sync(info_held.blocks_generation), (-1, None));

        // Ending the synchronized update publishes the matching frame and blocks together.
        {
            let local = c.shared.local_entry(1).unwrap();
            let mut guard = local.pane.lock();
            guard.as_mut().unwrap().term.advance(b"\x1b[?2026l");
        }
        let info_synced = lock_info_for(info_held.generation);
        assert!(info_synced.blocks_generation > info_held.blocks_generation);
        let (status, json) = read_sync(info_synced.blocks_generation);
        assert_eq!(status, 1);
        let parsed: serde_json::Value = serde_json::from_str(&json.unwrap()).unwrap();
        assert_eq!(parsed.as_array().unwrap().len(), 2);
        assert_eq!(parsed[1]["command"].as_str(), Some("echo newer"));

        // Reapplying enabled=true is a no-op and keeps the cache intact.
        unsafe { thurm_set_blocks_capture_enabled(client, true) };
        assert!(c.shared.published_blocks.lock().contains_key(&1));

        // Disabling again immediately drops cached serialized payloads.
        unsafe { thurm_set_blocks_capture_enabled(client, false) };
        assert!(c.shared.published_blocks.lock().is_empty());
        assert_eq!(read_sync(info_synced.blocks_generation), (0, None));

        unsafe { thurm_disconnect(client) };
        server.join().unwrap();
    }

    #[test]
    fn grid_lock_does_not_cache_missing_payload_when_toggle_clears_during_capture() {
        use thurm_proto::{Envelope, ServerMessage, codec};

        let (client_stream, server_stream) = std::os::unix::net::UnixStream::pair().unwrap();
        let server = std::thread::spawn(move || {
            let mut peer = server_stream;
            let hello: Envelope = codec::read_message(&mut peer).unwrap().unwrap();
            codec::write_message(
                &mut peer,
                &ServerMessage::Response {
                    id: hello.id,
                    result: Ok(Response::Hello {
                        version: thurm_proto::PROTOCOL_VERSION,
                        daemon_pid: 1,
                        restored: false,
                        build: String::new(),
                        capabilities: vec![thurm_proto::CAP_ACTIVE_SIZE.to_owned()],
                    }),
                },
            )
            .unwrap();
            while let Ok(Some(_env)) = codec::read_message::<_, Envelope>(&mut peer) {}
        });

        let client = new_connection(None, None, std::ptr::null_mut(), |on_ev, on_disc| {
            Client::from_stream(client_stream, "test-blocks-race", true, &[], on_ev, on_disc)
                .map(|c| (c, None))
                .map_err(|e| e.to_string())
        })
        .unwrap();

        let c = unsafe { client_ref(client) }.unwrap();
        let size = PaneSize {
            cols: 80,
            rows: 24,
            cell_width: 8,
            cell_height: 16,
        };
        let mut term = Terminal::new(size, EngineConfig::default());
        term.advance(b"\x1b]133;A\x07$ \x1b]133;B\x07echo live\x1b]133;C\x07live\r\n\x1b]133;D;0\x07");
        let entry = LocalEntry::new(LocalPane {
            term,
            view: ClientView::new(),
            seq: None,
        });
        c.shared.locals.lock().insert(1, entry);

        let lock_info_for = |last_gen: u64| -> thurm_grid_info {
            let mut info = thurm_grid_info::default();
            let mut cells: *const thurm_cell = std::ptr::null();
            assert!(unsafe { thurm_grid_lock_for(client, 1, last_gen, &mut info, &mut cells) });
            unsafe { thurm_grid_unlock(client, 1) };
            info
        };
        let read_sync = |expected_gen: u64| -> (i32, Option<String>) {
            let mut ptr: *mut c_char = std::ptr::null_mut();
            let status =
                unsafe { thurm_pane_blocks_json_sync(client, 1, expected_gen, true, &mut ptr) };
            let text = if ptr.is_null() {
                None
            } else {
                let s = unsafe { CStr::from_ptr(ptr) }.to_string_lossy().into_owned();
                unsafe { thurm_string_free(ptr) };
                Some(s)
            };
            (status, text)
        };

        let first = lock_info_for(0);
        assert_eq!(read_sync(first.blocks_generation).0, 1);

        // Simulate a concurrent cache clear occurring after capture-key lookup while leaving the
        // old `last_captured_blocks_key` intact: a primary-screen `payload: None` entry must never
        // be reused or inserted as a placeholder.
        {
            let mut published = c.shared.published_blocks.lock();
            published.get_mut(&1).unwrap().payload = None;
        }
        let second = lock_info_for(first.generation);
        assert!(
            !c.shared.published_blocks.lock().contains_key(&1),
            "missing primary payload must be evicted instead of kept as a placeholder"
        );
        assert!(
            c.shared
                .grids
                .lock()
                .get(&1)
                .unwrap()
                .lock_arc()
                .last_captured_blocks_key
                .is_none()
        );
        let third = lock_info_for(second.generation);
        assert!(third.generation > second.generation);
        assert!(third.blocks_generation > second.blocks_generation);
        let (status, json) = read_sync(third.blocks_generation);
        assert_eq!(status, 1);
        let parsed: serde_json::Value = serde_json::from_str(&json.unwrap()).unwrap();
        assert_eq!(parsed[0]["command"].as_str(), Some("echo live"));

        unsafe { thurm_disconnect(client) };
        server.join().unwrap();
    }
}
