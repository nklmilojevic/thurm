//! A single terminal: libghostty-vt's terminal plus everything Thurm layers on top of it.

use std::collections::{HashMap, VecDeque};
use std::hash::{Hash, Hasher};
use std::time::Duration;

use thurm_config::{Config, Osc52Mode, Theme};
use thurm_proto::{
    self as proto, CaptureOpts, CursorShape, CursorState, Frame, FrameColors, FrameRow,
    ImagePlacement, KeyEvent, MouseButton, MouseEvent, MouseKind, PaneSize, ScrollCmd,
    SearchDirection, SelectionKind, SelectionOp, cell_flags as cf, mods,
};
use web_time::Instant;

use crate::blocks::{
    BlockFailureContext, BlockLensLine, BlockLensLink, BlockPhase, CommandBlock, CommandBlockView,
    CommandLensSnapshot, FoldProjection, MAX_BLOCK_EXTRACT_BYTES, MAX_COMMAND_BLOCKS,
    MAX_COMMAND_LINE_BYTES, MAX_FAILURE_CONTEXT_BYTES, MAX_FAILURE_CONTEXT_LINES, ProjectedRow,
    TabSpan, sanitize_command_line, sanitize_command_line_preserve_trailing, sanitize_failure_text,
    sanitize_single_line, split_tab_fields, truncate_utf8, truncate_utf8_tail,
};

use crate::copy_mode::{
    CopyCell, CopyCellWidth, CopyGrid, CopyKey, CopyMode, CopyModeSnapshot, CopyModeView,
    CopyOutcome, CopyPoint, CopyRow, CopySearchMatch, CopySelectionSpan,
};
use crate::filter::{Chunk, FormatChange, MouseFormat, StreamFilter};
#[cfg(feature = "flow-cards")]
use crate::flow::{
    CapturedFlowCard, FLOW_ANCHOR_APC_PREFIX, FLOW_APC_PREFIX, FLOW_MAX_CARDS,
    FLOW_META_APC_PREFIX, FlowCard, encode_flow_anchor_apc_frame, encode_flow_apc_frame,
    encode_flow_meta_apc_frame, parse_flow_anchor_payload, parse_flow_meta_payload,
};
#[cfg(not(feature = "flow-cards"))]
use crate::flow::{
    FLOW_ANCHOR_APC_PREFIX, FLOW_APC_PREFIX, FLOW_MAX_CARDS, FLOW_META_APC_PREFIX, PlainFlowCard,
    parse_flow_anchor_payload, parse_flow_meta_payload,
};
use crate::flow::{FlowCardView, PlainFlowCardView};
use crate::keys;
use crate::kitty::{Image, Media, MediaReader};
pub use crate::mode::TermMode;
use crate::osc::{OscEvent, OscState};
use crate::program_status::ProgramStatus;
use crate::vt::{self, GridRef, KittyPlacement, Vt};

// libghostty-vt mode identifiers.
const M_APP_CURSOR: u16 = vt::mode(1, false);
const M_ORIGIN: u16 = vt::mode(6, false);
const M_WRAP: u16 = vt::mode(7, false);
const M_X10_MOUSE: u16 = vt::mode(9, false);
const M_SHOW_CURSOR: u16 = vt::mode(25, false);
const M_APP_KEYPAD: u16 = vt::mode(66, false);
const M_MOUSE_CLICK: u16 = vt::mode(1000, false);
const M_MOUSE_DRAG: u16 = vt::mode(1002, false);
const M_MOUSE_MOTION: u16 = vt::mode(1003, false);
const M_FOCUS: u16 = vt::mode(1004, false);
const M_UTF8_MOUSE: u16 = vt::mode(1005, false);
const M_SGR_MOUSE: u16 = vt::mode(1006, false);
const M_URXVT_MOUSE: u16 = vt::mode(1015, false);
const M_SGR_PIXELS_MOUSE: u16 = vt::mode(1016, false);
/// The mouse report format modes, with the format each selects.
const MOUSE_FORMATS: [(MouseFormat, u16, &str); 4] = [
    (MouseFormat::Utf8, M_UTF8_MOUSE, "1005"),
    (MouseFormat::Sgr, M_SGR_MOUSE, "1006"),
    (MouseFormat::Urxvt, M_URXVT_MOUSE, "1015"),
    (MouseFormat::SgrPixels, M_SGR_PIXELS_MOUSE, "1016"),
];
const M_ALT_SCROLL: u16 = vt::mode(1007, false);
const M_BRACKETED_PASTE: u16 = vt::mode(2004, false);
const M_SYNC: u16 = vt::mode(2026, false);
const M_INSERT: u16 = vt::mode(4, true);
const M_LINE_FEED: u16 = vt::mode(20, true);

/// After a resize: show the next frame once the program's redraw has been quiet this long...
const RESIZE_SETTLE: Duration = Duration::from_millis(10);
/// ...and at most this long after the resize (a program that doesn't redraw).
const RESIZE_HOLD: Duration = Duration::from_millis(100);
/// Longest a synchronized update (DEC mode 2026) may hold frames back.
const SYNC_TIMEOUT: Duration = Duration::from_millis(150);

/// Engine settings derived from [`Config`].
#[derive(Clone, Debug)]
pub struct EngineConfig {
    pub theme: Theme,
    pub bold_is_bright: bool,
    pub scrollback: usize,
    pub kitty_keyboard: bool,
    pub kitty_graphics: bool,
    pub osc52: Osc52Mode,
    pub image_memory: usize,
    pub word_separators: String,
    /// Cursor before a program sets one (DECSCUSR), and after it resets it.
    pub cursor_style: thurm_config::CursorStyle,
    pub cursor_blink: bool,
    /// Dark appearance (color scheme reports, CSI ? 996 n).
    pub dark: bool,
}

impl EngineConfig {
    /// `dark`: the system appearance, which picks the theme when it follows it.
    pub fn from_config(c: &Config, dark: bool) -> Self {
        Self {
            theme: c.theme_for(dark),
            bold_is_bright: c.colors.bold_is_bright,
            scrollback: c.terminal.scrollback,
            kitty_keyboard: c.terminal.kitty_keyboard,
            kitty_graphics: c.terminal.kitty_graphics,
            osc52: c.terminal.osc52,
            image_memory: c.terminal.image_memory_mib * 1024 * 1024,
            word_separators: c.terminal.word_separators.clone(),
            cursor_style: c.cursor.style,
            cursor_blink: c.cursor.blink,
            dark,
        }
    }

    /// The theme's 256-color palette (the xterm cube and gray ramp past the 16 it defines).
    fn palette(&self) -> [u32; 256] {
        let t = &self.theme;
        std::array::from_fn(|index| match index {
            0..=15 => t.palette[index],
            16..=231 => {
                let i = index - 16;
                let v = |x: usize| if x == 0 { 0 } else { 55 + 40 * x as u32 };
                (v(i / 36) << 16) | (v((i / 6) % 6) << 8) | v(i % 6)
            }
            _ => {
                let g = 8 + 10 * (index as u32 - 232);
                (g << 16) | (g << 8) | g
            }
        })
    }
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self::from_config(&Config::default(), true)
    }
}

/// Things the embedding (the daemon) has to act on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TermEvent {
    /// Bytes to write back to the PTY (terminal responses).
    PtyWrite(Vec<u8>),
    Title(Option<String>),
    Bell,
    ClipboardStore(String),
    /// The program wants the clipboard; answer with [`Terminal::clipboard_reply`].
    ClipboardLoad,
    Notify {
        title: String,
        body: String,
    },
    Cwd(String),
    PromptStart,
    CommandStart,
    CommandFinished(Option<i32>),
    /// Concealed-blanked command lens snapshot captured at the exact `CommandFinished` boundary.
    CommandLensReady(Box<CommandLensSnapshot>),
    CommandLine(String),
    Progress(Option<proto::Progress>),
    /// The program status records (OSC 7501) changed; these are all of them now.
    ProgramStatus(Vec<proto::ProgramRecord>),
    /// A Program Resume Protocol (OSC 7577) report received whole (daemon-only).
    ProgramResume { body: Vec<u8>, total_len: usize },
    ImageFreed(u32),
}

/// A grid position: `line` 0 is the top of the active area, negative lines are scrollback.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct Point {
    line: i32,
    col: usize,
}

impl Point {
    fn new(line: i32, col: usize) -> Self {
        Self { line, col }
    }
}

/// A cell color as stored (before resolving against the palette).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Color {
    Default,
    Indexed(u8),
    Rgb(u32),
}

impl Color {
    fn from_style(c: &vt::StyleColor) -> Self {
        match c.tag {
            vt::COLOR_PALETTE => Color::Indexed(unsafe { c.value.palette }),
            vt::COLOR_RGB => Color::Rgb(vt::from_rgb(unsafe { c.value.rgb })),
            _ => Color::Default,
        }
    }
}

const A_BOLD: u16 = 1;
const A_ITALIC: u16 = 1 << 1;
const A_DIM: u16 = 1 << 2;
const A_INVERSE: u16 = 1 << 3;
const A_HIDDEN: u16 = 1 << 4;
const A_STRIKE: u16 = 1 << 5;

/// Underline styles (SGR 4:n).
const UL_NONE: u8 = 0;
const UL_SINGLE: u8 = 1;
const UL_DOUBLE: u8 = 2;
const UL_CURLY: u8 = 3;
const UL_DOTTED: u8 = 4;
const UL_DASHED: u8 = 5;

/// SGR state of a cell.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct Pen {
    fg: Color,
    bg: Color,
    ul_color: Option<Color>,
    attrs: u16,
    underline: u8,
}

impl Default for Pen {
    fn default() -> Self {
        Self {
            fg: Color::Default,
            bg: Color::Default,
            ul_color: None,
            attrs: 0,
            underline: UL_NONE,
        }
    }
}

impl Pen {
    fn from_style(s: &vt::Style) -> Self {
        let mut attrs = 0;
        for (flag, a) in [
            (ghostty_vt_rs_sys::STYLE_FLAG_BOLD, A_BOLD),
            (ghostty_vt_rs_sys::STYLE_FLAG_ITALIC, A_ITALIC),
            (ghostty_vt_rs_sys::STYLE_FLAG_FAINT, A_DIM),
            (ghostty_vt_rs_sys::STYLE_FLAG_INVERSE, A_INVERSE),
            (ghostty_vt_rs_sys::STYLE_FLAG_INVISIBLE, A_HIDDEN),
            (ghostty_vt_rs_sys::STYLE_FLAG_STRIKETHROUGH, A_STRIKE),
        ] {
            if s.flags & flag != 0 {
                attrs |= a;
            }
        }
        let ul_color = match Color::from_style(&s.underline_color) {
            Color::Default => None,
            c => Some(c),
        };
        Self {
            fg: Color::from_style(&s.fg_color),
            bg: Color::from_style(&s.bg_color),
            ul_color,
            attrs,
            underline: ((s.flags & ghostty_vt_rs_sys::STYLE_UNDERLINE_MASK)
                >> ghostty_vt_rs_sys::STYLE_UNDERLINE_SHIFT)
                .min(5) as u8,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Width {
    Narrow,
    Wide,
    /// Second half of a wide character.
    Spacer,
    /// End of a line whose wide character didn't fit and moved to the next line.
    LeadingSpacer,
}

#[derive(Clone, Debug)]
struct GCell {
    ch: char,
    /// Combining characters after `ch`.
    zw: Vec<char>,
    wide: Width,
    pen: Pen,
    link: Option<String>,
}

impl GCell {
    fn blank() -> Self {
        Self {
            ch: ' ',
            zw: Vec::new(),
            wide: Width::Narrow,
            pen: Pen::default(),
            link: None,
        }
    }

    fn is_spacer(&self) -> bool {
        matches!(self.wide, Width::Spacer | Width::LeadingSpacer)
    }
}

struct Row {
    cells: Vec<GCell>,
    /// Soft-wraps into the next row.
    wrapped: bool,
}

/// A viewport row from the render state, and its encoding (cells, clusters, hash) for the
/// decoration (selection, search matches, colors) of `Terminal::frame_deco`.
struct CachedRow {
    row: Row,
    encoded: Option<EncodedRow>,
}

/// A row as sent to clients: cells, grapheme clusters by column, and a hash of both.
type EncodedRow = (Vec<proto::Cell>, Vec<(u16, String)>, u64);

/// Rows read on demand, for walks over the grid.
struct Rows<'a> {
    t: &'a Terminal,
    current: Option<(i32, Row)>,
}

impl<'a> Rows<'a> {
    fn new(t: &'a Terminal) -> Self {
        Self { t, current: None }
    }

    fn row(&mut self, line: i32) -> &Row {
        if self.current.as_ref().is_none_or(|(l, _)| *l != line) {
            self.current = Some((line, self.t.read_row(line)));
        }
        &self.current.as_ref().unwrap().1
    }

    fn cell(&mut self, p: Point) -> &GCell {
        let cols = self.t.cols;
        &self.row(p.line).cells[p.col.min(cols - 1)]
    }

    fn next(&self, p: Point) -> Option<Point> {
        self.t.next_point(p)
    }
}

/// Most hyperlinks the table holds before it starts over (far more than a screen shows).
const MAX_LINKS: usize = 4096;

/// Per-client state for incremental frames.
#[derive(Default, Debug)]
pub struct ClientView {
    row_hashes: Vec<u64>,
    cols: u16,
    rows: u16,
    links_sent: usize,
    /// The `Terminal::links_gen` of the link table the client has.
    links_gen: u64,
    /// Images the client has, with the generation it has of each.
    images_sent: HashMap<u32, u64>,
    last: Option<FrameMeta>,
    /// Hash of the last `Frame::peek` sent (0 = none).
    peek_hash: u64,
    /// Client is in an active trackpad smooth-scroll gesture (needs peek row even at offset 0).
    pub smooth_scrolling: bool,
    /// Sequence number of the last `ScrollHint` delivered to this client view.
    last_scroll_hint_seq: u64,
    /// `Terminal::fold_generation` last observed by this client view.
    fold_gen: u64,
}

#[derive(Debug, PartialEq, Clone)]
struct FrameMeta {
    cursor: CursorState,
    display_offset: u32,
    history_size: u32,
    modes: u32,
    colors: FrameColors,
    images: Vec<ImagePlacement>,
    title: String,
    has_peek: bool,
}

impl ClientView {
    pub fn new() -> Self {
        Self::default()
    }

    /// Forget everything so the next snapshot is a full frame.
    pub fn invalidate(&mut self) {
        *self = Self {
            images_sent: std::mem::take(&mut self.images_sent),
            smooth_scrolling: self.smooth_scrolling,
            ..Self::default()
        };
    }
}

/// Explicit sub-region scroll hint reported by a cooperative TUI (e.g. `thurm-nvim` via
/// private OSC 7502) so GPU renderers can smooth-ease the exact viewport without heuristics.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ScrollHint {
    pub seq: u64,
    /// Half-open row band `[top, bottom)` in grid coordinates.
    pub top: u16,
    pub bottom: u16,
    /// Half-open column band `[left, right)` in grid coordinates.
    pub left: u16,
    pub right: u16,
    /// Signed row delta: positive = content moved down (scrolled up), negative = up.
    pub delta: i16,
}

/// Result of [`Terminal::snapshot`].
pub struct Snapshot {
    pub frame: Frame,
    /// Images referenced by the frame that the client hasn't received yet.
    pub new_images: Vec<Image>,
    /// Optional explicit TUI scroll-region hint (OSC 7502) attached to this snapshot.
    pub scroll_hint: Option<ScrollHint>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseOutcome {
    None,
    /// Bytes were produced for the PTY (returned separately).
    Reported,
    SelectionChanged,
    /// A selection finished (mouse released); carries whether it's non-empty.
    SelectionDone,
}

/// A selection being made with the mouse.
#[derive(Clone, Copy, Debug)]
enum Drag {
    /// libghostty-vt's selection gesture; `rect`: a rectangle.
    Gesture { rect: bool },
    /// Shift-click: moving the end of the existing selection.
    Extend,
}

/// A resolved selection: `start..=end`, or the rectangle they span.
#[derive(Clone, Copy, Debug)]
struct SelRange {
    start: Point,
    end: Point,
    block: bool,
}

impl SelRange {
    fn contains(&self, p: Point) -> bool {
        if self.block {
            p.line >= self.start.line
                && p.line <= self.end.line
                && p.col >= self.start.col
                && p.col <= self.end.col
        } else {
            p >= self.start && p <= self.end
        }
    }
}

/// A search match, `start..=end`.
type Match = (Point, Point);

fn match_contains(m: &Match, p: Point) -> bool {
    p >= m.0 && p <= m.1
}

struct SearchState {
    query: String,
    regex: regex::Regex,
    focused: Option<Match>,
}

struct CopyModeSession {
    mode: CopyMode,
    cursor_pin: Option<vt::Tracked>,
    viewport_pin: Option<vt::Tracked>,
    anchor_pin: Option<vt::Tracked>,
    search_origin_pin: Option<vt::Tracked>,
    /// Tracks a stable reference row prior to a VT mutation so top-eviction count is known even
    /// when libghostty-vt clamps pinned cells on row 0 (`scrollback: 0`).
    ref_pin: Option<vt::Tracked>,
    ref_row: Option<usize>,
    last_cols: usize,
    last_rows: usize,
    last_total_rows: usize,
}

/// Resolved colors for a frame.
struct Colors {
    palette: [u32; 256],
    fg: u32,
    bg: u32,
}

/// Optional callback that turns a raw `thurm;flow;` JSON payload into sanitized plain text
/// when the `flow-cards` overlay feature is disabled (e.g. in the browser client).
pub type FlowPlainFallback = fn(&[u8]) -> Option<Vec<u8>>;

struct ReplayFlowCtx {
    origin_pin: Option<vt::Tracked>,
    origin_row_offset: usize,
    base_fallback: usize,
    merge_existing: bool,
    reassign_seq: bool,
}

pub struct Terminal {
    vt: Vt,
    cols: usize,
    rows: usize,
    filter: StreamFilter,
    osc: OscState,
    /// libghostty-vt's key and mouse encoders.
    enc: keys::Encoders,
    /// libghostty-vt's render state of the viewport, and the rows read from it (with their
    /// encoding for clients, while the decoration they were encoded with holds).
    render: vt::Render,
    frame_rows: Vec<Option<CachedRow>>,
    frame_deco: u64,
    /// Cache key for `frame_rows` while fold projection is active:
    /// `(generation, fold_generation, display_offset, deco, links_gen)`.
    folded_cache_key: Option<(u64, u64, usize, u64, u64)>,
    /// Bumped when the engine configuration changes (it affects how rows are encoded).
    cfg_gen: u64,
    /// File / shared memory kitty graphics transmissions, read by Thurm itself.
    media: MediaReader,
    /// Kitty images converted for clients, by id, with their libghostty-vt generation.
    images: HashMap<u32, (u64, Image)>,
    /// libghostty-vt's kitty graphics generation when `images` was last checked.
    kitty_generation: u64,
    /// While `advance_forward` runs: the stream to forward to clients' copies of this pane.
    forward: Option<Vec<u8>>,
    /// DECSTBM scroll region (1-based top, bottom) when not the whole screen, so attach
    /// snapshots can restore it.
    scroll_region: Option<(u16, u16)>,
    /// The mouse report format libghostty-vt uses, so attach snapshots can restore it: the
    /// format modes don't say which one was set last, nor that one was reset since.
    mouse_format: MouseFormat,
    /// `$PATH` as the shell last reported it (shell integration).
    shell_path: Option<String>,
    /// The token the pane's shell integration puts in front of its `$PATH` report.
    shell_token: Option<String>,
    /// Where the current prompt's input starts (OSC 133;B).
    input_start: Option<vt::Tracked>,
    /// Where the current prompt began (OSC 133;A), and whether the shell is still at it (no
    /// command started since, OSC 133;C).
    prompt_start: Option<vt::Tracked>,
    at_prompt: bool,
    /// Whether the shell redraws its prompt on resize. Default to true, as Ghostty does.
    /// An explicit OSC 133 redraw option stays in effect until the shell changes it.
    shell_redraws: bool,
    /// Frames held after a resize until the program redraws: (latest end, current end).
    /// A new grid size alone still contains the old layout or an erased prompt.
    resize_hold: Option<(Instant, Instant)>,
    /// For a marked prompt, wait for the shell's input-start mark before settling. Other
    /// programs can settle after any output; shells without integration work this way too.
    resize_redraw_ready: bool,
    /// When the current synchronized update (DEC mode 2026) began.
    sync_since: Option<Instant>,
    alt_screen: bool,
    events: Vec<TermEvent>,
    /// Selection selector of a pending OSC 52 clipboard read.
    clipboard_load: Option<char>,
    /// What programs reported about themselves (OSC 7501).
    programs: ProgramStatus,
    size: PaneSize,
    cfg: EngineConfig,
    links: HashMap<String, u16>,
    link_list: Vec<String>,
    /// Bumped when the link table starts over (see `MAX_LINKS`).
    links_gen: u64,
    search: Option<SearchState>,
    title: Option<String>,
    focused: bool,
    /// Selection in progress with the left button held: a libghostty-vt gesture, or (Shift)
    /// moving the end of the existing selection; `rect`: a rectangle (Alt).
    selecting: Option<Drag>,
    /// Last time bytes were fed.
    pub last_output: Instant,
    titles: crate::filter::TitleScan,
    /// Frame counter bumped whenever the screen may have changed.
    generation: u64,
    /// Monotonic counter bumped on non-title PTY output fed via [`Self::advance`].
    output_generation: u64,
    /// Monotonic counter bumped on geometry changes via [`Self::resize`].
    resize_generation: u64,
    /// Latest explicit TUI scroll-region hint received via OSC 7502.
    scroll_hint: Option<ScrollHint>,
    /// Monotonic sequence number for `scroll_hint` (0 = none).
    scroll_hint_seq: u64,
    /// Active keyboard Copy Mode session, if entered.
    copy_mode: Option<CopyModeSession>,
    /// Latched when `\x1b[3J` (ED 3) or `\x1bc` (RIS) is processed via PTY output or reset.
    scrollback_cleared: bool,
    /// True after `discard_scrollback` while primary row 0 could still be the intact soft-wrap
    /// continuation of the last discarded scrollback row.
    scrollback_join_intact: bool,
    /// Tracked semantic command blocks (OSC 133/633, primary screen only).
    blocks: VecDeque<CommandBlock>,
    /// Monotonic non-zero block identifier counter.
    next_block_id: u64,
    /// True when `next_block_id` and blocks have been synchronized from an authoritative daemon
    /// attach snapshot (`block_sync`).
    remote_block_ids_synced: bool,
    /// True only while replaying a trusted snapshot (`replay` / `restore_scrollback`), gating
    /// `thurm=replay` block-sync OSCs and `FLOW_META_APC_PREFIX` / `FLOW_ANCHOR_APC_PREFIX` frames.
    in_replay: bool,
    /// When true, `CommandFinished` emits `TermEvent::CommandLensReady` with a bounded snapshot.
    lens_capture_enabled: bool,
    /// Sanitized command line received from OSC 633;E ahead of OSC 133;C.
    pending_command_line: Option<String>,
    /// Sanitized command line preserving trailing spaces for lens matching (e.g. `rg foo\ `).
    pending_lens_command_line: Option<String>,
    /// Projected viewport scroll offset when `fold_projection_active()` is true.
    folded_display_offset: Option<usize>,
    /// Bumped whenever command block fold state or fold visibility changes.
    fold_generation: u64,
    /// Monotonic counter bumped whenever `command_blocks()` output can change (block lifecycle,
    /// folding, eviction, reflow, alt-screen/copy-mode fold toggle, scrollback shift, viewport
    /// scroll, or a running block's cursor row changing). Note: a running block's `duration_ms`
    /// is wall-clock time computed on read and does not bump this counter.
    blocks_generation: u64,
    /// Last observed block layout state for detecting block-coordinate, inline-output, and
    /// active-screen wrap/scroll-region changes without scanning scrollback blocks.
    blocks_layout_state: BlocksLayoutState,
    /// Smallest `CommandBlock::id` among blocks whose `fully_in_scrollback` is `false`
    /// (`u64::MAX` when no blocks remain on the active screen).
    active_block_start_id: u64,
    /// Pin on screen row 0 (`(0, 0)`) when `cfg.scrollback > 0` and `!blocks.is_empty()`.
    /// While `has_value()` stays true (and no resize/clear/config shrink occurred), no scrollback
    /// page has been pruned, so `reconcile_blocks_after_vt_change` exits in O(1).
    scrollback_top_pin: Option<vt::Tracked>,
    /// Reference row pin at the bottom of active screen when `cfg.scrollback == 0`.
    zero_scrollback_ref: Option<(usize, vt::Tracked)>,
    /// Cumulative lines scrolled off top while `cfg.scrollback == 0`.
    zero_sb_scrolled_total: u64,
    /// Fire-and-forget in-band rich flow output cards anchored to primary screen rows.
    #[cfg(feature = "flow-cards")]
    flow_cards: VecDeque<FlowCard>,
    /// Monotonic sequence counter assigned to accepted flow cards (starts at 1).
    #[cfg(feature = "flow-cards")]
    next_flow_seq: u64,
    /// Pin on screen row 0 (`(0, 0)`) when `cfg.scrollback > 0` and `!flow_cards.is_empty()`.
    /// Invalidates `flow_layout_state` when a scrollback page prune shifts surviving cards
    /// without changing `vt.history()`.
    #[cfg(feature = "flow-cards")]
    flow_scrollback_top_pin: Option<vt::Tracked>,
    /// Bumped whenever `flow_scrollback_top_pin` is lost on a scrollback page prune.
    #[cfg(feature = "flow-cards")]
    flow_prune_epoch: u64,
    /// Diagnostic counter of dropped/invalid/oversized/alt-screen flow card frames.
    flow_dropped: u64,
    /// Monotonic counter bumped whenever `flow_cards()` output can change.
    #[cfg(feature = "flow-cards")]
    flow_generation: u64,
    /// Last observed flow card layout state for detecting scrollback/viewport/fold/resize shifts.
    #[cfg(feature = "flow-cards")]
    flow_layout_state: FlowLayoutState,
    /// Pending `(row, ord)` metadata for the next flow APC frame within a replay segment.
    pending_replay_flow_meta: Option<(usize, u64)>,
    /// Pending `row_count` from a `FLOW_ANCHOR_APC_PREFIX` frame waiting to flush inside `advance`.
    pending_replay_anchor: Option<usize>,
    /// Replay-segment anchoring parameters active while `in_replay` is true.
    replay_flow_ctx: Option<ReplayFlowCtx>,
    /// Deferred flow cards accumulated during `replay_segment` so wide-char soft wraps and
    /// deferred wrapping cannot displace anchors.
    #[cfg(feature = "flow-cards")]
    pending_replay_flow_cards: Vec<(usize, u64, thurm_proto::ext::FlowCardSpec, String, Vec<u8>)>,
    /// Optional sanitized plain-text fallback callback used by non-overlay builds (e.g. browser).
    #[cfg(not(feature = "flow-cards"))]
    flow_plain_fallback: Option<FlowPlainFallback>,
    /// Anchored plain-text fallback cards stored outside the VT grid when `flow-cards` is off.
    #[cfg(not(feature = "flow-cards"))]
    flow_plain_cards: VecDeque<PlainFlowCard>,
    #[cfg(not(feature = "flow-cards"))]
    next_plain_flow_seq: u64,
    #[cfg(not(feature = "flow-cards"))]
    flow_plain_generation: u64,
    #[cfg(not(feature = "flow-cards"))]
    flow_plain_layout_state: FlowPlainLayoutState,
    #[cfg(not(feature = "flow-cards"))]
    flow_plain_scrollback_top_pin: Option<vt::Tracked>,
    #[cfg(not(feature = "flow-cards"))]
    flow_plain_prune_epoch: u64,
    #[cfg(not(feature = "flow-cards"))]
    pending_replay_plain_cards: Vec<(usize, u64, String)>,
    #[cfg(any(test, feature = "testing"))]
    clock_override: Option<Instant>,
    #[cfg(test)]
    folded_row_rebuilds: usize,
}

struct AttachRow {
    row: Row,
    marks: Vec<(usize, char)>,
}

struct AttachPrompt {
    start_row: usize,
    redraws: bool,
    input: Option<(u16, usize)>,
    at_prompt: bool,
}

/// Captured terminal state for off-lock serialization into an [`Event::Attach`] byte stream.
struct AttachBlock {
    id: u64,
    prompt_row: usize,
    cmd_end_row: usize,
    cmd_end_col: usize,
    output_row: usize,
    end_row: usize,
    inline_output_col: Option<usize>,
    has_output: bool,
    exit_code: Option<i32>,
}

/// Active (Prompt/Running) command block captured independently of on-screen `AttachPrompt` so
/// clients attaching after a long-running command scrolls its prompt off screen still receive
/// the authoritative block identity and phase.
struct AttachActiveBlock {
    id: u64,
    phase: BlockPhase,
    prompt_row: Option<usize>,
    cmd_end: Option<(usize, usize)>,
    output_row: Option<usize>,
    inline_output_col: Option<usize>,
    pre_c_tail_hash: Option<u64>,
    command_line: Option<String>,
    has_output: bool,
    used_alt_screen: bool,
}

fn encode_replay_command_line(cmd: &str) -> String {
    use base64::Engine;
    if cmd.is_empty() {
        return String::new();
    }
    base64::engine::general_purpose::STANDARD.encode(cmd.as_bytes())
}

fn decode_replay_command_line(encoded: &str) -> Option<String> {
    use base64::Engine;
    const MAX_ENCODED_LEN: usize = MAX_COMMAND_LINE_BYTES.div_ceil(3) * 4;
    if encoded.is_empty() || encoded.len() > MAX_ENCODED_LEN {
        return None;
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .ok()?;
    let raw = String::from_utf8(bytes).ok()?;
    let clean = sanitize_command_line(&raw);
    (!clean.is_empty()).then_some(clean)
}

pub struct AttachSnapshot {
    alt_rows: Option<Vec<Row>>,
    primary_rows: Vec<AttachRow>,
    clustered: bool,
    total_rows: usize,
    prompt: Option<AttachPrompt>,
    next_block_id: u64,
    active_block: Option<AttachActiveBlock>,
    replay_blocks: Vec<AttachBlock>,
    primary_cursor: Point,
    scroll_region: Option<(u16, u16)>,
    mode: TermMode,
    cursor: Point,
    cursor_style_pen: Pen,
    mouse_format: MouseFormat,
    mouse_modes: [bool; 4],
    cursor_style_code: u8,
    palette_overrides: Vec<(usize, u32)>,
    color_overrides: Vec<(u8, u32)>,
    title: Option<String>,
    #[cfg(feature = "flow-cards")]
    flow_cards: Vec<CapturedFlowCard>,
}

impl AttachSnapshot {
    /// Serializes this snapshot into the exact VT replay stream expected by [`Terminal::replay`],
    /// budgeting flow-card APC frames so the result stays within `MAX_ATTACH_BYTES` whenever the
    /// ordinary text snapshot fits. Pure CPU/string formatting with no [`Terminal`] or
    /// `pane.state` references.
    pub fn serialize(self) -> Vec<u8> {
        self.serialize_with_max_bytes(proto::codec::MAX_ATTACH_BYTES)
    }

    /// Like [`AttachSnapshot::serialize`], but drops whole excess flow-card frames (oldest first)
    /// so the serialized stream stays within `max_bytes` whenever the non-flow snapshot fits.
    pub fn serialize_with_max_bytes(self, max_bytes: usize) -> Vec<u8> {
        self.serialize_with_options(max_bytes, true)
    }

    /// Like [`AttachSnapshot::serialize_with_max_bytes`], optionally omitting the active block's
    /// OSC `633;E` command label (used for read-only share guest snapshots).
    pub fn serialize_with_options(
        self,
        max_bytes: usize,
        include_active_command_label: bool,
    ) -> Vec<u8> {
        let (bytes, _) = self.serialize_impl(max_bytes, include_active_command_label);
        bytes
    }

    /// Serializes snapshots for owner and/or share targets in a single pass.
    ///
    /// When both `need_owner` and `need_share` are requested, the base stream is built once with
    /// the owner command label and the share copy removes only that exact encoded label range.
    pub fn serialize_for_targets(
        self,
        max_bytes: usize,
        need_owner: bool,
        need_share: bool,
    ) -> (Option<Vec<u8>>, Option<Vec<u8>>) {
        match (need_owner, need_share) {
            (false, false) => (None, None),
            (true, false) => (Some(self.serialize_with_options(max_bytes, true)), None),
            (false, true) => (None, Some(self.serialize_with_options(max_bytes, false))),
            (true, true) => {
                let (owner, cmd_tail) = self.serialize_impl(max_bytes, true);
                let mut share = owner.clone();
                if let Some((cmd_len, tail_len)) = cmd_tail
                    && owner.len() >= cmd_len + tail_len
                {
                    let end = share.len() - tail_len;
                    let start = end - cmd_len;
                    share.drain(start..end);
                }
                (Some(owner), Some(share))
            }
        }
    }

    /// Returns `(serialized_bytes, Some((encoded_cmd_len, trailing_bytes_after_cmd)))` when an
    /// active command label was emitted.
    fn serialize_impl(
        self,
        max_bytes: usize,
        include_active_command_label: bool,
    ) -> (Vec<u8>, Option<(usize, usize)>) {
        let mut out = String::new();
        let mut sgr = SgrState::default();
        #[cfg(feature = "flow-cards")]
        let flow_cards = self.flow_cards;
        #[cfg(not(feature = "flow-cards"))]
        let flow_cards: Vec<()> = Vec::new();
        #[cfg(feature = "flow-cards")]
        let mut insert_offsets: Vec<(usize, usize)> = Vec::new();
        #[cfg(feature = "flow-cards")]
        let row_count = self.primary_rows.len();
        #[cfg(feature = "flow-cards")]
        {
            let mut card_idx = 0usize;
            let mut prev_wrapped = false;
            for (i, AttachRow { row, marks }) in self.primary_rows.into_iter().enumerate() {
                let wrapped = row.wrapped;
                let exported = exported_cells(&row);
                // After a soft wrap, a blank continuation row emits no printable cell to trigger
                // the deferred wrap; advance explicitly so row-end anchors stay aligned.
                if prev_wrapped && exported == 0 {
                    out.push_str("\r\n");
                }
                let emits_wrap = wrapped && exported > 0;
                let mut text = format_styled_row(&row, &mut sgr);
                for (col, kind) in marks.into_iter().rev() {
                    let at = byte_offset_of_column(&text, col, self.clustered);
                    text.insert_str(
                        at,
                        &format!("\x1b]133;{kind};{}\x07", crate::osc::REPLAY_MARK),
                    );
                }
                out.push_str(&text);
                while card_idx < flow_cards.len() && flow_cards[card_idx].row <= i {
                    insert_offsets.push((card_idx, out.len()));
                    card_idx += 1;
                }
                if !emits_wrap && i + 1 < row_count {
                    out.push_str("\r\n");
                }
                prev_wrapped = emits_wrap;
            }
            while card_idx < flow_cards.len() {
                insert_offsets.push((card_idx, out.len()));
                card_idx += 1;
            }
        }
        #[cfg(not(feature = "flow-cards"))]
        {
            let _ = flow_cards;
            format_attach_rows_into(
                self.primary_rows,
                self.clustered,
                false,
                &mut sgr,
                &mut out,
            );
        }
        out.push_str("\x1b[0m");
        #[cfg(feature = "flow-cards")]
        let primary_end_off = out.len();
        let opt_usize = |v: Option<usize>| v.map_or_else(String::new, |n| n.to_string());
        for blk in &self.replay_blocks {
            let exit_s = blk
                .exit_code
                .map_or_else(String::new, |c| c.to_string());
            out.push_str(&format!(
                "\x1b]133;P;{};block_done={};{};{};{};{};{};{};{};{};{}\x07",
                crate::osc::REPLAY_MARK,
                blk.id,
                blk.prompt_row,
                blk.cmd_end_row,
                blk.cmd_end_col,
                blk.output_row,
                blk.end_row,
                u8::from(blk.has_output),
                exit_s,
                opt_usize(blk.inline_output_col),
                self.total_rows,
            ));
        }
        let rm = crate::osc::REPLAY_MARK;
        let mut active_cmd_range: Option<std::ops::Range<usize>> = None;
        let emit_active_block = |out: &mut String,
                                 active: &AttachActiveBlock,
                                 total_rows: usize,
                                 cmd_range: &mut Option<std::ops::Range<usize>>| {
            let phase_num = match active.phase {
                BlockPhase::Prompt => 0u8,
                BlockPhase::Running => 1u8,
                BlockPhase::Finished => 2u8,
            };
            let (ce_row, ce_col) = match active.cmd_end {
                Some((r, c)) => (r.to_string(), c.to_string()),
                None => (String::new(), String::new()),
            };
            let pre_hash_s = active
                .pre_c_tail_hash
                .map_or_else(String::new, |h| h.to_string());
            let cmd_s = if include_active_command_label {
                active
                    .command_line
                    .as_deref()
                    .map(encode_replay_command_line)
                    .unwrap_or_default()
            } else {
                String::new()
            };
            out.push_str(&format!(
                "\x1b]133;P;{rm};block_active={};{};{};{};{};{};{};{};{};{};{};",
                active.id,
                phase_num,
                opt_usize(active.prompt_row),
                ce_row,
                ce_col,
                opt_usize(active.output_row),
                opt_usize(active.inline_output_col),
                total_rows,
                u8::from(active.has_output),
                u8::from(active.used_alt_screen),
                pre_hash_s,
            ));
            if !cmd_s.is_empty() {
                let start = out.len();
                out.push_str(&cmd_s);
                *cmd_range = Some(start..out.len());
            }
            out.push('\x07');
        };
        if let Some(prompt) = self.prompt {
            let redraw = if prompt.redraws {
                ";redraw=1"
            } else {
                ";redraw=0"
            };
            match &self.active_block {
                Some(active) if active.phase == BlockPhase::Prompt => {
                    out.push_str(&format!("\x1b]133;P;{rm};block_sync={}\x07", active.id));
                    out.push_str(&format!(
                        "\x1b[{};1H\x1b]133;A{redraw}\x07",
                        prompt.start_row + 1
                    ));
                    if let Some((x, row)) = prompt.input {
                        out.push_str(&format!("\x1b[{};{}H\x1b]133;B\x07", row + 1, x + 1));
                    }
                    if !prompt.at_prompt {
                        out.push_str("\x1b]133;C\x07");
                    }
                }
                Some(active) => {
                    emit_active_block(&mut out, active, self.total_rows, &mut active_cmd_range);
                    out.push_str(&format!(
                        "\x1b[{};1H\x1b]133;A{redraw};{rm}\x07",
                        prompt.start_row + 1
                    ));
                    if let Some((x, row)) = prompt.input {
                        out.push_str(&format!("\x1b[{};{}H\x1b]133;B;{rm}\x07", row + 1, x + 1));
                    }
                    if !prompt.at_prompt {
                        out.push_str(&format!("\x1b]133;C;{rm}\x07"));
                    }
                }
                None => {
                    out.push_str(&format!(
                        "\x1b[{};1H\x1b]133;A{redraw};{rm}\x07",
                        prompt.start_row + 1
                    ));
                    if let Some((x, row)) = prompt.input {
                        out.push_str(&format!("\x1b[{};{}H\x1b]133;B;{rm}\x07", row + 1, x + 1));
                    }
                    if !prompt.at_prompt {
                        out.push_str(&format!("\x1b]133;C;{rm}\x07"));
                    }
                }
            }
        } else if let Some(active) = &self.active_block {
            emit_active_block(&mut out, active, self.total_rows, &mut active_cmd_range);
        }
        out.push_str(&format!(
            "\x1b]133;P;{rm};block_sync={}\x07",
            self.next_block_id.max(1),
        ));
        if let Some(alt_rows) = self.alt_rows {
            out.push_str(&format!(
                "\x1b[{};{}H",
                self.primary_cursor.line + 1,
                self.primary_cursor.col + 1
            ));
            out.push_str("\x1b[?1049h");
            let mut alt_sgr = SgrState::default();
            for (r, row) in alt_rows.iter().enumerate() {
                let text = format_styled_row(row, &mut alt_sgr);
                out.push_str(&format!("\x1b[{};1H", r + 1));
                out.push_str(&text);
                out.push_str("\x1b[0m");
            }
        }
        if let Some((top, bottom)) = self.scroll_region {
            out.push_str(&format!("\x1b[{top};{bottom}r"));
        }
        let set = |out: &mut String, on: bool, code: &str| {
            if on {
                out.push_str(&format!("\x1b[?{code}h"));
            }
        };
        set(&mut out, self.mode.contains(TermMode::ORIGIN), "6");
        let origin_top = if self.mode.contains(TermMode::ORIGIN) {
            self.scroll_region.map_or(1, |(t, _)| t as i32)
        } else {
            1
        };
        out.push_str(&format!(
            "\x1b[{};{}H",
            self.cursor.line + 2 - origin_top,
            self.cursor.col + 1
        ));
        SgrState::default().transition(&self.cursor_style_pen, &mut out);
        set(&mut out, self.mode.contains(TermMode::APP_CURSOR), "1");
        set(
            &mut out,
            self.mode.contains(TermMode::MOUSE_REPORT_CLICK),
            "1000",
        );
        set(&mut out, self.mode.contains(TermMode::MOUSE_DRAG), "1002");
        set(&mut out, self.mode.contains(TermMode::MOUSE_MOTION), "1003");
        set(&mut out, self.mode.contains(TermMode::FOCUS_IN_OUT), "1004");
        for (i, &(f, _, code)) in MOUSE_FORMATS.iter().enumerate() {
            set(&mut out, f != self.mouse_format && self.mouse_modes[i], code);
        }
        match MOUSE_FORMATS
            .iter()
            .enumerate()
            .find(|&(_, &(f, ..))| f == self.mouse_format)
        {
            Some((i, &(_, _, code))) => set(&mut out, self.mouse_modes[i], code),
            None => {
                if self.mouse_modes.iter().any(|&on| on)
                    && let Some((_, &(_, _, code))) = MOUSE_FORMATS
                        .iter()
                        .enumerate()
                        .find(|&(i, _)| !self.mouse_modes[i])
                {
                    out.push_str(&format!("\x1b[?{code}l"));
                }
            }
        }
        set(
            &mut out,
            self.mode.contains(TermMode::BRACKETED_PASTE),
            "2004",
        );
        if !self.mode.contains(TermMode::ALTERNATE_SCROLL) {
            out.push_str("\x1b[?1007l");
        }
        if !self.mode.contains(TermMode::LINE_WRAP) {
            out.push_str("\x1b[?7l");
        }
        if !self.mode.contains(TermMode::SHOW_CURSOR) {
            out.push_str("\x1b[?25l");
        }
        if self.mode.contains(TermMode::APP_KEYPAD) {
            out.push_str("\x1b=");
        }
        if self.mode.contains(TermMode::INSERT) {
            out.push_str("\x1b[4h");
        }
        if self.mode.contains(TermMode::LINE_FEED_NEW_LINE) {
            out.push_str("\x1b[20h");
        }
        let kitty = [
            (TermMode::DISAMBIGUATE_ESC_CODES, 1),
            (TermMode::REPORT_EVENT_TYPES, 2),
            (TermMode::REPORT_ALTERNATE_KEYS, 4),
            (TermMode::REPORT_ALL_KEYS_AS_ESC, 8),
            (TermMode::REPORT_ASSOCIATED_TEXT, 16),
        ]
        .iter()
        .filter(|(m, _)| self.mode.contains(*m))
        .map(|(_, v)| v)
        .sum::<u32>();
        if kitty != 0 {
            out.push_str(&format!("\x1b[={kitty};1u"));
        }
        out.push_str(&format!("\x1b[{} q", self.cursor_style_code));
        for (i, c) in self.palette_overrides {
            out.push_str(&format!(
                "\x1b]4;{i};rgb:{:02x}/{:02x}/{:02x}\x07",
                (c >> 16) & 0xff,
                (c >> 8) & 0xff,
                c & 0xff
            ));
        }
        for (osc, c) in self.color_overrides {
            out.push_str(&format!(
                "\x1b]{osc};rgb:{:02x}/{:02x}/{:02x}\x07",
                (c >> 16) & 0xff,
                (c >> 8) & 0xff,
                c & 0xff
            ));
        }
        if let Some(title) = self.title {
            out.push_str(&format!(
                "\x1b]2;{}\x07",
                title.replace(['\x07', '\x1b'], "")
            ));
        }
        let cmd_tail = active_cmd_range.map(|r| (r.end - r.start, out.len() - r.end));
        #[cfg(feature = "flow-cards")]
        {
            if insert_offsets.is_empty() {
                return (out.into_bytes(), cmd_tail);
            }
            let base = out.into_bytes();
            let mut frames: Vec<Vec<u8>> = Vec::with_capacity(flow_cards.len());
            for card in &flow_cards {
                let mut f = encode_flow_meta_apc_frame(card.row, card.ord);
                f.extend_from_slice(&encode_flow_apc_frame(&card.canonical_json));
                frames.push(f);
            }
            // Select newest cards first so tight attach budgets preserve the most recent output.
            let anchor_frame = encode_flow_anchor_apc_frame(row_count);
            let mut by_ord_desc: Vec<usize> = (0..flow_cards.len()).collect();
            by_ord_desc.sort_by_key(|&idx| std::cmp::Reverse(flow_cards[idx].ord));
            let mut remaining = max_bytes
                .saturating_sub(base.len())
                .saturating_sub(anchor_frame.len());
            let mut keep = vec![false; flow_cards.len()];
            let mut added = 0usize;
            for idx in by_ord_desc {
                let flen = frames[idx].len();
                if flen <= remaining {
                    keep[idx] = true;
                    remaining -= flen;
                    added += flen;
                }
            }
            if added == 0 {
                return (base, cmd_tail);
            }
            let mut result = Vec::with_capacity(base.len() + added + anchor_frame.len());
            let mut cursor = 0usize;
            for (idx, off) in insert_offsets {
                if !keep[idx] {
                    continue;
                }
                if off > cursor {
                    result.extend_from_slice(&base[cursor..off]);
                    cursor = off;
                }
                result.extend_from_slice(&frames[idx]);
            }
            if primary_end_off > cursor {
                result.extend_from_slice(&base[cursor..primary_end_off]);
                cursor = primary_end_off;
            }
            result.extend_from_slice(&anchor_frame);
            if cursor < base.len() {
                result.extend_from_slice(&base[cursor..]);
            }
            (result, cmd_tail)
        }
        #[cfg(not(feature = "flow-cards"))]
        {
            let _ = max_bytes;
            (out.into_bytes(), cmd_tail)
        }
    }
}

#[cfg(not(feature = "flow-cards"))]
fn format_attach_rows_into(
    rows: Vec<AttachRow>,
    clustered: bool,
    trailing_newline_when_unwrapped: bool,
    sgr: &mut SgrState,
    out: &mut String,
) {
    let count = rows.len();
    let mut prev_wrapped = false;
    for (i, AttachRow { row, marks }) in rows.into_iter().enumerate() {
        let wrapped = row.wrapped;
        let exported = exported_cells(&row);
        if prev_wrapped && exported == 0 {
            out.push_str("\r\n");
        }
        let emits_wrap = wrapped && exported > 0;
        let mut text = format_styled_row(&row, sgr);
        for (col, kind) in marks.into_iter().rev() {
            let at = byte_offset_of_column(&text, col, clustered);
            text.insert_str(
                at,
                &format!("\x1b]133;{kind};{}\x07", crate::osc::REPLAY_MARK),
            );
        }
        out.push_str(&text);
        if !emits_wrap && (i + 1 < count || trailing_newline_when_unwrapped) {
            out.push_str("\r\n");
        }
        prev_wrapped = emits_wrap;
    }
}

#[cfg(all(not(target_arch = "wasm32"), feature = "flow-cards"))]
fn format_scrollback_rows_into(
    rows: Vec<AttachRow>,
    flow_cards: &[CapturedFlowCard],
    clustered: bool,
    trailing_newline_when_unwrapped: bool,
    sgr: &mut SgrState,
    out: &mut String,
) {
    let count = rows.len();
    let mut flow_idx = 0usize;
    let mut prev_wrapped = false;
    for (i, AttachRow { row, marks }) in rows.into_iter().enumerate() {
        let wrapped = row.wrapped;
        let exported = exported_cells(&row);
        if prev_wrapped && exported == 0 {
            out.push_str("\r\n");
        }
        let emits_wrap = wrapped && exported > 0;
        let mut text = format_styled_row(&row, sgr);
        for (col, kind) in marks.into_iter().rev() {
            let at = byte_offset_of_column(&text, col, clustered);
            text.insert_str(
                at,
                &format!("\x1b]133;{kind};{}\x07", crate::osc::REPLAY_MARK),
            );
        }
        out.push_str(&text);
        while flow_idx < flow_cards.len() && flow_cards[flow_idx].row <= i {
            let meta = encode_flow_meta_apc_frame(flow_cards[flow_idx].row, flow_cards[flow_idx].ord);
            let frame = encode_flow_apc_frame(&flow_cards[flow_idx].canonical_json);
            if let (Ok(meta_str), Ok(frame_str)) =
                (std::str::from_utf8(&meta), std::str::from_utf8(&frame))
            {
                out.push_str(meta_str);
                out.push_str(frame_str);
            }
            flow_idx += 1;
        }
        if !flow_cards.is_empty() && i + 1 == count {
            let anchor = encode_flow_anchor_apc_frame(count);
            if let Ok(anchor_str) = std::str::from_utf8(&anchor) {
                out.push_str(anchor_str);
            }
        }
        if !emits_wrap && (i + 1 < count || trailing_newline_when_unwrapped) {
            out.push_str("\r\n");
        }
        prev_wrapped = emits_wrap;
    }
    while flow_idx < flow_cards.len() {
        let meta = encode_flow_meta_apc_frame(flow_cards[flow_idx].row, flow_cards[flow_idx].ord);
        let frame = encode_flow_apc_frame(&flow_cards[flow_idx].canonical_json);
        if let (Ok(meta_str), Ok(frame_str)) =
            (std::str::from_utf8(&meta), std::str::from_utf8(&frame))
        {
            out.push_str(meta_str);
            out.push_str(frame_str);
        }
        flow_idx += 1;
    }
}

#[cfg(not(target_arch = "wasm32"))]
const SCROLLBACK_SNAP_MAGIC: &[u8; 4] = b"THSB";
#[cfg(not(target_arch = "wasm32"))]
const SCROLLBACK_SNAP_VERSION: u16 = 1;
#[cfg(not(target_arch = "wasm32"))]
const SCROLLBACK_SNAP_HEADER_LEN: usize = 11;

/// Captured primary scrollback rows for off-lock serialization and encrypted suspension.
#[cfg(not(target_arch = "wasm32"))]
pub struct ScrollbackSnapshot {
    rows: Vec<AttachRow>,
    #[cfg(feature = "flow-cards")]
    flow_cards: Vec<CapturedFlowCard>,
    clustered: bool,
    ended_non_output: bool,
    cols: u16,
    screen_rows: u16,
}

#[cfg(not(target_arch = "wasm32"))]
impl ScrollbackSnapshot {
    pub fn row_count(&self) -> usize {
        self.rows.len()
    }

    /// Serializes this scrollback snapshot into a self-contained header + VT replay stream.
    /// Pure CPU/string formatting with no [`Terminal`] or `pane.state` references.
    pub fn serialize(self) -> Vec<u8> {
        let last_wrapped = self.rows.last().is_some_and(|r| r.row.wrapped);
        let last_ended_leading_spacer = self.rows.last().is_some_and(|r| {
            r.row.wrapped
                && r.row
                    .cells
                    .last()
                    .is_some_and(|c| c.wide == Width::LeadingSpacer)
        });
        let flags = u8::from(last_wrapped)
            | (u8::from(last_ended_leading_spacer) << 1)
            | (u8::from(self.clustered) << 2);
        let mut body = String::new();
        let mut sgr = SgrState::default();
        #[cfg(feature = "flow-cards")]
        format_scrollback_rows_into(
            self.rows,
            &self.flow_cards,
            self.clustered,
            true,
            &mut sgr,
            &mut body,
        );
        #[cfg(not(feature = "flow-cards"))]
        format_attach_rows_into(self.rows, self.clustered, true, &mut sgr, &mut body);
        if self.ended_non_output {
            body.push_str(&format!("\x1b]133;C;{}\x07", crate::osc::REPLAY_MARK));
        }
        body.push_str("\x1b[0m");

        let mut out = Vec::with_capacity(SCROLLBACK_SNAP_HEADER_LEN + body.len());
        out.extend_from_slice(SCROLLBACK_SNAP_MAGIC);
        out.extend_from_slice(&SCROLLBACK_SNAP_VERSION.to_le_bytes());
        out.extend_from_slice(&self.cols.to_le_bytes());
        out.extend_from_slice(&self.screen_rows.to_le_bytes());
        out.push(flags);
        out.extend_from_slice(body.as_bytes());
        out
    }
}

fn format_styled_row(row: &Row, sgr: &mut SgrState) -> String {
    let wrapped = row.wrapped;
    let mut text = String::new();
    let mut active_link: Option<&str> = None;
    for c in &row.cells[..exported_cells(row)] {
        if c.is_spacer() {
            continue;
        }
        let link = c.link.as_deref();
        if link != active_link {
            match link {
                Some(uri) => {
                    let clean: String = uri
                        .chars()
                        .filter(|&ch| !ch.is_control() && ch != '\x1b' && ch != '\x07')
                        .collect();
                    text.push_str(&format!("\x1b]8;;{clean}\x07"));
                }
                None => text.push_str("\x1b]8;;\x07"),
            }
            active_link = link;
        }
        sgr.transition(&c.pen, &mut text);
        text.push(c.ch);
        text.extend(c.zw.iter());
    }
    if active_link.is_some() {
        text.push_str("\x1b]8;;\x07");
    }
    if !wrapped && sgr.has_bg() {
        // Don't let a background color bleed into the next line on replay.
        text.push_str("\x1b[49m");
        if let Some(p) = &mut sgr.pen {
            p.bg = Color::Default;
        }
    }
    text
}

impl Terminal {
    pub fn new(size: PaneSize, cfg: EngineConfig) -> Self {
        let cols = size.cols.max(2);
        let rows = size.rows.max(1);
        let mut vt = Vt::new(cols, rows, cfg.scrollback);
        vt.resize(cols, rows, size.cell_width as u32, size.cell_height as u32);
        let mut t = Self {
            vt,
            cols: cols as usize,
            rows: rows as usize,
            filter: StreamFilter::new(),
            osc: OscState::default(),
            enc: keys::Encoders::new(),
            render: vt::Render::new(),
            frame_rows: Vec::new(),
            frame_deco: 0,
            folded_cache_key: None,
            cfg_gen: 0,
            media: MediaReader::default(),
            images: HashMap::new(),
            kitty_generation: 0,
            forward: None,
            scroll_region: None,
            mouse_format: MouseFormat::X10,
            shell_path: None,
            shell_token: None,
            input_start: None,
            prompt_start: None,
            at_prompt: false,
            shell_redraws: true,
            resize_hold: None,
            resize_redraw_ready: false,
            sync_since: None,
            alt_screen: false,
            events: Vec::new(),
            clipboard_load: None,
            programs: ProgramStatus::default(),
            size,
            links: HashMap::new(),
            link_list: Vec::new(),
            links_gen: 0,
            search: None,
            title: None,
            focused: true,
            selecting: None,
            last_output: Instant::now(),
            titles: Default::default(),
            generation: 0,
            output_generation: 0,
            resize_generation: 0,
            scroll_hint: None,
            scroll_hint_seq: 0,
            copy_mode: None,
            scrollback_cleared: false,
            scrollback_join_intact: false,
            blocks: VecDeque::new(),
            next_block_id: 1,
            remote_block_ids_synced: false,
            in_replay: false,
            lens_capture_enabled: false,
            pending_command_line: None,
            pending_lens_command_line: None,
            folded_display_offset: None,
            fold_generation: 0,
            blocks_generation: 0,
            blocks_layout_state: BlocksLayoutState::empty(rows as usize),
            active_block_start_id: u64::MAX,
            scrollback_top_pin: None,
            zero_scrollback_ref: None,
            zero_sb_scrolled_total: 0,
            #[cfg(feature = "flow-cards")]
            flow_cards: VecDeque::new(),
            #[cfg(feature = "flow-cards")]
            next_flow_seq: 1,
            #[cfg(feature = "flow-cards")]
            flow_scrollback_top_pin: None,
            #[cfg(feature = "flow-cards")]
            flow_prune_epoch: 0,
            flow_dropped: 0,
            #[cfg(feature = "flow-cards")]
            flow_generation: 0,
            #[cfg(feature = "flow-cards")]
            flow_layout_state: FlowLayoutState::empty(cols as usize, rows as usize),
            pending_replay_flow_meta: None,
            pending_replay_anchor: None,
            replay_flow_ctx: None,
            #[cfg(feature = "flow-cards")]
            pending_replay_flow_cards: Vec::new(),
            #[cfg(not(feature = "flow-cards"))]
            flow_plain_fallback: None,
            #[cfg(not(feature = "flow-cards"))]
            flow_plain_cards: VecDeque::new(),
            #[cfg(not(feature = "flow-cards"))]
            next_plain_flow_seq: 1,
            #[cfg(not(feature = "flow-cards"))]
            flow_plain_generation: 0,
            #[cfg(not(feature = "flow-cards"))]
            flow_plain_layout_state: FlowPlainLayoutState::empty(cols as usize, rows as usize),
            #[cfg(not(feature = "flow-cards"))]
            flow_plain_scrollback_top_pin: None,
            #[cfg(not(feature = "flow-cards"))]
            flow_plain_prune_epoch: 0,
            #[cfg(not(feature = "flow-cards"))]
            pending_replay_plain_cards: Vec::new(),
            #[cfg(any(test, feature = "testing"))]
            clock_override: None,
            #[cfg(test)]
            folded_row_rebuilds: 0,
            cfg,
        };
        t.apply_theme();
        t.apply_cursor();
        t.apply_graphics();
        t
    }

    /// Kitty graphics on (with the configured image memory) or off.
    fn apply_graphics(&mut self) {
        let on = self.cfg.kitty_graphics;
        self.vt
            .set_kitty_graphics(if on { self.cfg.image_memory as u64 } else { 0 });
        self.filter.all_apc = !on;
        self.media.set_max_bytes(self.cfg.image_memory);
    }

    /// For a copy of a pane's terminal fed a stream the daemon already filtered (the app's):
    /// file, temporary file and shared memory transmissions are dropped rather than read on
    /// this machine.
    pub fn set_reads_media(&mut self, reads: bool) {
        self.media.set_enabled(reads);
    }

    fn apply_cursor(&mut self) {
        let style = match self.cfg.cursor_style {
            thurm_config::CursorStyle::Block => vt::CursorStyle::BLOCK,
            thurm_config::CursorStyle::Beam => vt::CursorStyle::BAR,
            thurm_config::CursorStyle::Underline => vt::CursorStyle::UNDERLINE,
        };
        self.vt.set_default_cursor(style, self.cfg.cursor_blink);
    }

    /// Whether the cursor (now drawn as `shown`) follows the configured one rather than a
    /// program's DECSCUSR, even one that chose the same cursor. libghostty-vt doesn't say, but
    /// it moves only a cursor that follows the default to a new default: so one is tried, and
    /// the configured one put back.
    fn cursor_follows_default(&mut self, shown: vt::CursorVisual::Type) -> bool {
        let probe = if shown == vt::CursorVisual::BLOCK {
            vt::CursorStyle::UNDERLINE
        } else {
            vt::CursorStyle::BLOCK
        };
        self.vt.set_default_cursor(probe, self.cfg.cursor_blink);
        self.render.update(&self.vt);
        let follows = self.render.cursor().style != shown;
        self.apply_cursor();
        self.render.update(&self.vt);
        follows
    }

    fn apply_theme(&mut self) {
        self.vt.effects().dark = self.cfg.dark;
        self.vt.effects().copy_allowed =
            matches!(self.cfg.osc52, Osc52Mode::Copy | Osc52Mode::CopyPaste);
        let t = &self.cfg.theme;
        let palette = self.cfg.palette();
        self.vt
            .set_default_colors(t.foreground, t.background, t.cursor, &palette);
    }

    pub fn size(&self) -> PaneSize {
        self.size
    }

    pub fn mode(&self) -> TermMode {
        let v = &self.vt;
        let mut m = TermMode::empty();
        for (on, bit) in [
            (v.mode(M_SHOW_CURSOR), TermMode::SHOW_CURSOR),
            (v.mode(M_APP_CURSOR), TermMode::APP_CURSOR),
            (v.mode(M_APP_KEYPAD), TermMode::APP_KEYPAD),
            (
                v.mode(M_MOUSE_CLICK) || v.mode(M_X10_MOUSE),
                TermMode::MOUSE_REPORT_CLICK,
            ),
            (v.mode(M_BRACKETED_PASTE), TermMode::BRACKETED_PASTE),
            (v.mode(M_SGR_MOUSE), TermMode::SGR_MOUSE),
            (v.mode(M_MOUSE_MOTION), TermMode::MOUSE_MOTION),
            (v.mode(M_WRAP), TermMode::LINE_WRAP),
            (v.mode(M_LINE_FEED), TermMode::LINE_FEED_NEW_LINE),
            (v.mode(M_ORIGIN), TermMode::ORIGIN),
            (v.mode(M_INSERT), TermMode::INSERT),
            (v.mode(M_FOCUS), TermMode::FOCUS_IN_OUT),
            (v.is_alt_screen(), TermMode::ALT_SCREEN),
            (v.mode(M_MOUSE_DRAG), TermMode::MOUSE_DRAG),
            (v.mode(M_UTF8_MOUSE), TermMode::UTF8_MOUSE),
            (v.mode(M_ALT_SCROLL), TermMode::ALTERNATE_SCROLL),
        ] {
            m.set(bit, on);
        }
        if self.cfg.kitty_keyboard {
            let k = v.kitty_flags();
            for (flag, bit) in [
                (1, TermMode::DISAMBIGUATE_ESC_CODES),
                (2, TermMode::REPORT_EVENT_TYPES),
                (4, TermMode::REPORT_ALTERNATE_KEYS),
                (8, TermMode::REPORT_ALL_KEYS_AS_ESC),
                (16, TermMode::REPORT_ASSOCIATED_TEXT),
            ] {
                m.set(bit, k & flag != 0);
            }
        }
        m
    }

    pub fn title(&self) -> Option<&str> {
        self.title.as_deref()
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn output_generation(&self) -> u64 {
        self.output_generation
    }

    pub fn resize_generation(&self) -> u64 {
        self.resize_generation
    }

    pub fn blocks_generation(&self) -> u64 {
        self.blocks_generation
    }

    pub fn flow_generation(&self) -> u64 {
        #[cfg(feature = "flow-cards")]
        {
            self.flow_generation
        }
        #[cfg(not(feature = "flow-cards"))]
        {
            self.flow_plain_generation
        }
    }

    pub fn flow_cards_dropped(&self) -> u64 {
        self.flow_dropped
    }

    #[cfg(feature = "flow-cards")]
    fn bump_flow_generation(&mut self) {
        self.flow_generation = self.flow_generation.wrapping_add(1);
    }

    #[cfg(not(feature = "flow-cards"))]
    fn bump_plain_flow_generation(&mut self) {
        self.flow_plain_generation = self.flow_plain_generation.wrapping_add(1);
    }

    pub fn set_flow_plain_fallback(&mut self, fallback: Option<FlowPlainFallback>) {
        #[cfg(not(feature = "flow-cards"))]
        {
            self.flow_plain_fallback = fallback;
        }
        #[cfg(feature = "flow-cards")]
        {
            let _ = fallback;
        }
    }

    #[cfg(all(not(target_arch = "wasm32"), feature = "flow-cards"))]
    fn max_live_flow_card_abs_row(&self) -> Option<usize> {
        self.flow_cards
            .iter()
            .filter_map(|c| c.anchor.screen_point().map(|(_, y)| y as usize))
            .max()
    }

    #[cfg(feature = "flow-cards")]
    fn capture_primary_flow_cards(&self, max_rows: usize) -> Vec<CapturedFlowCard> {
        if self.flow_cards.is_empty() || max_rows == 0 {
            return Vec::new();
        }
        let mut cards = Vec::with_capacity(self.flow_cards.len());
        for card in &self.flow_cards {
            if let Some((_, y)) = card.anchor.screen_point() {
                let row = y as usize;
                if row < max_rows {
                    cards.push(CapturedFlowCard {
                        row,
                        ord: card.seq,
                        canonical_json: card.canonical_json.clone(),
                    });
                }
            }
        }
        cards.sort_by_key(|c| (c.row, c.ord));
        cards
    }

    #[cfg(feature = "flow-cards")]
    fn current_flow_layout_state(&self) -> FlowLayoutState {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        for card in self.flow_cards.iter().take(FLOW_MAX_CARDS) {
            card.seq.hash(&mut h);
            card.anchor.has_value().hash(&mut h);
            card.anchor.active_point().map(|(_, y)| y).hash(&mut h);
        }
        FlowLayoutState {
            history: self.vt.history(),
            cols: self.cols,
            rows: self.rows,
            fold_generation: self.fold_generation,
            display_offset: self.display_offset(),
            prune_epoch: self.flow_prune_epoch,
            active_positions_digest: h.finish(),
        }
    }

    #[cfg(not(feature = "flow-cards"))]
    fn current_plain_flow_layout_state(&self) -> FlowPlainLayoutState {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        for card in self.flow_plain_cards.iter().take(FLOW_MAX_CARDS) {
            card.seq.hash(&mut h);
            card.anchor.has_value().hash(&mut h);
            card.anchor.active_point().map(|(_, y)| y).hash(&mut h);
        }
        FlowPlainLayoutState {
            history: self.vt.history(),
            cols: self.cols,
            rows: self.rows,
            display_offset: self.display_offset(),
            prune_epoch: self.flow_plain_prune_epoch,
            active_positions_digest: h.finish(),
        }
    }

    #[cfg(feature = "flow-cards")]
    fn sync_flow_layout_generation(&mut self) {
        if self.flow_cards.is_empty() || self.alt_screen {
            return;
        }
        let state = self.current_flow_layout_state();
        if state != self.flow_layout_state {
            self.flow_layout_state = state;
            self.bump_flow_generation();
        }
    }

    #[cfg(not(feature = "flow-cards"))]
    fn sync_flow_layout_generation(&mut self) {
        if self.flow_plain_cards.is_empty() || self.alt_screen {
            return;
        }
        let state = self.current_plain_flow_layout_state();
        if state != self.flow_plain_layout_state {
            self.flow_plain_layout_state = state;
            self.bump_plain_flow_generation();
        }
    }

    #[cfg(feature = "flow-cards")]
    fn clear_flow_cards(&mut self) {
        self.flow_scrollback_top_pin = None;
        self.flow_layout_state = FlowLayoutState::empty(self.cols, self.rows);
        if !self.flow_cards.is_empty() {
            self.flow_cards.clear();
            self.bump_flow_generation();
        }
    }

    #[cfg(not(feature = "flow-cards"))]
    fn clear_flow_cards(&mut self) {
        self.flow_plain_scrollback_top_pin = None;
        self.flow_plain_layout_state = FlowPlainLayoutState::empty(self.cols, self.rows);
        if !self.flow_plain_cards.is_empty() {
            self.flow_plain_cards.clear();
            self.bump_plain_flow_generation();
        }
    }

    #[cfg(feature = "flow-cards")]
    fn reconcile_flow_cards(&mut self) {
        if self.flow_cards.is_empty() {
            self.flow_scrollback_top_pin = None;
            return;
        }
        let mut pruned = false;
        if self.cfg.scrollback > 0 {
            let pin_lost = self
                .flow_scrollback_top_pin
                .as_ref()
                .is_some_and(|p| !p.has_value());
            if pin_lost {
                self.flow_prune_epoch = self.flow_prune_epoch.wrapping_add(1);
                pruned = true;
            }
            if pin_lost || self.flow_scrollback_top_pin.is_none() {
                self.flow_scrollback_top_pin = self.vt.track(0, 0);
            }
        } else {
            self.flow_scrollback_top_pin = None;
        }
        let before = self.flow_cards.len();
        self.flow_cards.retain(|c| c.anchor.has_value());
        if self.flow_cards.is_empty() {
            self.flow_scrollback_top_pin = None;
        }
        if self.flow_cards.len() != before || pruned {
            self.flow_layout_state = self.current_flow_layout_state();
            self.bump_flow_generation();
        }
    }

    #[cfg(not(feature = "flow-cards"))]
    fn reconcile_flow_cards(&mut self) {
        if self.flow_plain_cards.is_empty() {
            self.flow_plain_scrollback_top_pin = None;
            return;
        }
        let mut pruned = false;
        if self.cfg.scrollback > 0 {
            let pin_lost = self
                .flow_plain_scrollback_top_pin
                .as_ref()
                .is_some_and(|p| !p.has_value());
            if pin_lost {
                self.flow_plain_prune_epoch = self.flow_plain_prune_epoch.wrapping_add(1);
                pruned = true;
            }
            if pin_lost || self.flow_plain_scrollback_top_pin.is_none() {
                self.flow_plain_scrollback_top_pin = self.vt.track(0, 0);
            }
        } else {
            self.flow_plain_scrollback_top_pin = None;
        }
        let before = self.flow_plain_cards.len();
        self.flow_plain_cards.retain(|c| c.anchor.has_value());
        if self.flow_plain_cards.is_empty() {
            self.flow_plain_scrollback_top_pin = None;
        }
        if self.flow_plain_cards.len() != before || pruned {
            self.flow_plain_layout_state = self.current_plain_flow_layout_state();
            self.bump_plain_flow_generation();
        }
    }

    /// Resolved views of all live anchored plain-text fallback cards (non-`flow-cards` builds).
    #[cfg(not(feature = "flow-cards"))]
    pub fn plain_flow_cards(&self) -> Vec<PlainFlowCardView> {
        if self.is_alt_screen() || self.flow_plain_cards.is_empty() {
            return Vec::new();
        }
        let history = self.vt.history();
        let viewport_top = history.saturating_sub(self.display_offset());
        let mut out = Vec::with_capacity(self.flow_plain_cards.len());
        for card in &self.flow_plain_cards {
            let Some((_, y)) = card.anchor.screen_point() else {
                continue;
            };
            let phys_abs = y as usize;
            let viewport_row = i32::try_from(phys_abs as i64 - viewport_top as i64).ok();
            out.push(PlainFlowCardView {
                seq: card.seq,
                abs_row: phys_abs,
                viewport_row,
                text: card.text.clone(),
            });
        }
        out
    }

    #[cfg(not(feature = "flow-cards"))]
    pub fn plain_flow_cards_viewport(&self) -> (Vec<u64>, Vec<PlainFlowCardView>) {
        if self.is_alt_screen() || self.flow_plain_cards.is_empty() {
            return (Vec::new(), Vec::new());
        }
        let history = self.vt.history();
        let viewport_top = history.saturating_sub(self.display_offset());
        let rows = self.rows as i64;
        let mut live_seqs = Vec::with_capacity(self.flow_plain_cards.len());
        let mut visible = Vec::new();
        for card in &self.flow_plain_cards {
            let Some((_, y)) = card.anchor.screen_point() else {
                continue;
            };
            live_seqs.push(card.seq);
            let phys_abs = y as usize;
            let vp_i64 = phys_abs as i64 - viewport_top as i64;
            if vp_i64 >= 0 && vp_i64 < rows {
                visible.push(PlainFlowCardView {
                    seq: card.seq,
                    abs_row: phys_abs,
                    viewport_row: i32::try_from(vp_i64).ok(),
                    text: card.text.clone(),
                });
            }
        }
        (live_seqs, visible)
    }

    #[cfg(feature = "flow-cards")]
    pub fn plain_flow_cards_viewport(&self) -> (Vec<u64>, Vec<PlainFlowCardView>) {
        (Vec::new(), Vec::new())
    }

    #[cfg(feature = "flow-cards")]
    pub fn plain_flow_cards(&self) -> Vec<PlainFlowCardView> {
        Vec::new()
    }

    /// Resolved views of all live anchored flow cards on the primary screen.
    #[cfg(feature = "flow-cards")]
    pub fn flow_cards(&self) -> Vec<FlowCardView> {
        if self.is_alt_screen() || self.flow_cards.is_empty() {
            return Vec::new();
        }
        let history = self.vt.history();
        let fold_active = self.fold_projection_active();
        let projection = fold_active.then(|| self.fold_projection());
        let viewport_top = if let Some(proj) = &projection {
            proj.projected_history(self.rows)
                .saturating_sub(self.display_offset_with(Some(proj)))
        } else {
            history.saturating_sub(self.display_offset_with(None))
        };
        let mut out = Vec::with_capacity(self.flow_cards.len());
        for card in &self.flow_cards {
            let Some((_, y)) = card.anchor.screen_point() else {
                continue;
            };
            let phys_abs = y as usize;
            let (abs_row, viewport_row) = if let Some(p) = &projection {
                let projected = p.physical_to_projected(phys_abs);
                let vp = if matches!(p.row_at(projected), ProjectedRow::Summary { .. }) {
                    None
                } else {
                    i32::try_from(projected as i64 - viewport_top as i64).ok()
                };
                (projected, vp)
            } else {
                (
                    phys_abs,
                    i32::try_from(phys_abs as i64 - viewport_top as i64).ok(),
                )
            };
            out.push(FlowCardView {
                id: card.id.clone(),
                seq: card.seq,
                title: card.title.clone(),
                icon: card.icon.clone(),
                nodes_json: card.nodes_json.clone(),
                abs_row,
                viewport_row,
            });
        }
        out
    }

    /// Resolved views of all live anchored flow cards on the primary screen.
    #[cfg(not(feature = "flow-cards"))]
    pub fn flow_cards(&self) -> Vec<FlowCardView> {
        Vec::new()
    }

    /// Returns `(block_id, elapsed_ms)` for the currently running command block, if any, in O(1)
    /// without scanning or cloning the block list.
    pub fn running_block_duration_ms(&self) -> Option<(u64, u64)> {
        if self.is_alt_screen() {
            return None;
        }
        let block = self.blocks.back()?;
        if block.phase != BlockPhase::Running {
            return None;
        }
        let started = block.started_at?;
        Some((
            block.id,
            self.now().saturating_duration_since(started).as_millis() as u64,
        ))
    }

    fn bump_blocks_generation(&mut self) {
        self.blocks_generation = self.blocks_generation.wrapping_add(1);
    }

    fn reset_active_block_tracking(&mut self) {
        for b in &mut self.blocks {
            b.fully_in_scrollback = false;
        }
        self.active_block_start_id = self.blocks.front().map_or(u64::MAX, |b| b.id);
    }

    fn active_top_continues_wrap(&self) -> bool {
        self.vt.history() > 0
            && self
                .vt
                .active_ref(0, 0)
                .is_some_and(|r| vt::row_wrap_continuation(&r))
    }

    fn refresh_active_block_tracking(&mut self) {
        if self.blocks.is_empty() {
            self.active_block_start_id = u64::MAX;
            return;
        }
        let history = self.vt.history();
        let can_archive = self.cfg.scrollback > 0 && history > 0;
        let active_continues_wrap = can_archive && self.active_top_continues_wrap();
        let mut min_active_id = u64::MAX;
        for idx in 0..self.blocks.len() {
            if self.blocks[idx].fully_in_scrollback {
                continue;
            }
            let block_id = self.blocks[idx].id;
            if can_archive && self.blocks[idx].phase == BlockPhase::Finished {
                let b = &self.blocks[idx];
                let any_on_active = [
                    &b.prompt_anchor,
                    &b.command_end_anchor,
                    &b.output_anchor,
                    &b.end_anchor,
                ]
                .iter()
                .any(|a| a.as_ref().is_some_and(|t| t.active_point().is_some()));
                if !any_on_active {
                    // Never walk historical rows on the write path. A finished block whose anchors
                    // have all moved into history can only continue growing on the active screen
                    // while active row 0 is still a wrap continuation of history.
                    let may_wrap_into_active = b.has_output
                        && b.end_anchor.as_ref().is_some_and(vt::Tracked::has_value)
                        && active_continues_wrap;
                    if !may_wrap_into_active {
                        self.blocks[idx].fully_in_scrollback = true;
                        continue;
                    }
                }
            }
            min_active_id = min_active_id.min(block_id);
        }
        self.active_block_start_id = min_active_id;
    }

    fn running_inline_tail_changed(
        &self,
        block: &CommandBlock,
        output_abs: usize,
        history: usize,
    ) -> bool {
        let Some(start_col) = block.inline_output_col else {
            return false;
        };
        self.row_tail_hash(output_abs as i32 - history as i32, start_col)
            != block.pre_c_tail_hash.unwrap_or(0)
    }

    fn running_block_has_output(
        &self,
        block: &CommandBlock,
        res: &crate::blocks::ResolvedAnchors,
        history: usize,
        cursor: Point,
    ) -> bool {
        let cursor_abs = (history as i64 + cursor.line as i64).max(0) as usize;
        if let Some(start_col) = block.inline_output_col
            && res.command_end_alive
        {
            cursor_abs > res.output_abs + 1
                || (cursor_abs == res.output_abs + 1 && cursor.col > 0)
                || (cursor_abs == res.output_abs + 1
                    && cursor.col == 0
                    && self.running_inline_tail_changed(block, res.output_abs, history))
                || (cursor_abs == res.output_abs && cursor.col > start_col)
        } else {
            cursor_abs > res.output_abs || (cursor_abs == res.output_abs && cursor.col > 0)
        }
    }

    fn current_blocks_layout_state(&self) -> BlocksLayoutState {
        let history = self.vt.history();
        let running_cursor = self
            .blocks
            .back()
            .filter(|b| b.phase == BlockPhase::Running)
            .map(|b| {
                let (cx, cy) = self.vt.cursor();
                let col_key = if b.inline_output_col.is_some() {
                    cx
                } else {
                    u16::from(cx > 0)
                };
                let inline_tail_changed = if b.inline_output_col.is_some() && cx == 0 {
                    let cursor_abs = history + usize::from(cy);
                    b.resolve_anchors(self.total_rows()).is_some_and(|res| {
                        res.command_end_alive
                            && cursor_abs == res.output_abs + 1
                            && self.running_inline_tail_changed(b, res.output_abs, history)
                    })
                } else {
                    false
                };
                (cy, col_key, inline_tail_changed)
            });
        let mut h = std::collections::hash_map::DefaultHasher::new();
        let anchor_key = |a: &Option<vt::Tracked>| {
            a.as_ref()
                .map(|t| (t.has_value(), t.active_point().map(|(_, y)| y)))
        };
        let mut historical_active_wrap_end: Option<Option<usize>> = None;
        for b in self
            .blocks
            .iter()
            .rev()
            .take_while(|b| b.id >= self.active_block_start_id)
        {
            if b.fully_in_scrollback {
                continue;
            }
            b.id.hash(&mut h);
            anchor_key(&b.prompt_anchor).hash(&mut h);
            anchor_key(&b.command_end_anchor).hash(&mut h);
            anchor_key(&b.output_anchor).hash(&mut h);
            if b.phase == BlockPhase::Finished && b.has_output {
                let end_key = anchor_key(&b.end_anchor);
                let wrapped_end_abs = match end_key {
                    Some((true, Some(ey))) => {
                        Some(self.extend_end_abs_across_wraps(history + ey as usize))
                    }
                    // Anchor is in scrollback: avoid walking historical rows on writes. If active
                    // row 0 still continues a wrap from history, track only the O(active_rows)
                    // active-screen wrap tail; exact historical resolution stays deferred to
                    // metadata readers.
                    Some((true, None)) => *historical_active_wrap_end.get_or_insert_with(|| {
                        self.active_top_continues_wrap()
                            .then(|| self.extend_end_abs_across_wraps(history))
                    }),
                    _ => None,
                };
                (end_key, wrapped_end_abs).hash(&mut h);
            }
        }
        BlocksLayoutState {
            history,
            zero_sb_scrolled_total: self.zero_sb_scrolled_total,
            rows: self.rows,
            running_cursor,
            active_blocks_digest: h.finish(),
        }
    }

    fn sync_blocks_layout_generation(&mut self) {
        if self.blocks.is_empty() || self.alt_screen {
            return;
        }
        if self.vt.history() != self.blocks_layout_state.history {
            self.refresh_active_block_tracking();
        }
        let state = self.current_blocks_layout_state();
        if state != self.blocks_layout_state {
            self.blocks_layout_state = state;
            self.bump_blocks_generation();
        }
    }

    /// Takes and clears the latched scrollback-clear flag (`\x1b[3J` or `\x1bc`).
    pub fn take_scrollback_cleared(&mut self) -> bool {
        std::mem::take(&mut self.scrollback_cleared)
    }

    /// Whether feeding `incoming` could initiate or continue a Kitty graphics APC sequence.
    pub fn may_receive_kitty_apc(&self, incoming: &[u8]) -> bool {
        self.cfg.kitty_graphics && self.filter.may_receive_kitty_apc(incoming)
    }

    /// Whether the terminal currently holds any Kitty graphics images or placements.
    pub fn has_kitty_graphics(&self) -> bool {
        !self.images.is_empty() || !self.vt.kitty_placements().is_empty()
    }

    pub fn set_config(&mut self, cfg: EngineConfig) {
        let graphics = (cfg.kitty_graphics, cfg.image_memory);
        let changed = graphics != (self.cfg.kitty_graphics, self.cfg.image_memory);
        let scheme_changed = cfg.dark != self.cfg.dark;
        let scrollback_changed = cfg.scrollback != self.cfg.scrollback;
        let old_scrollback = self.cfg.scrollback;
        self.cfg = cfg;
        if scrollback_changed {
            self.vt.set_scrollback(self.cfg.scrollback);
            self.sync_copy_mode_after_vt_change();
            if self.cfg.scrollback < old_scrollback || self.cfg.scrollback == 0 {
                self.scrollback_top_pin = None;
                #[cfg(feature = "flow-cards")]
                {
                    self.flow_scrollback_top_pin = None;
                }
                #[cfg(not(feature = "flow-cards"))]
                {
                    self.flow_plain_scrollback_top_pin = None;
                }
                if self.cfg.scrollback == 0 {
                    self.zero_scrollback_ref = None;
                    let total = self.total_rows();
                    for b in &mut self.blocks {
                        if let Some(res) = b.resolve_anchors(total) {
                            b.last_end_row = res.end_abs;
                            b.zero_sb_anchor_scroll = self.zero_sb_scrolled_total;
                        }
                    }
                }
                self.reconcile_blocks_after_vt_change();
                self.reconcile_flow_cards();
            } else if old_scrollback == 0
                && !self.blocks.is_empty()
                && !self.is_alt_screen()
                && self.scrollback_top_pin.is_none()
            {
                self.scrollback_top_pin = self.vt.track(0, 0);
            }
            self.reset_active_block_tracking();
            self.refresh_active_block_tracking();
            self.sync_blocks_layout_generation();
            self.sync_flow_layout_generation();
        }
        // Programs that asked (mode 2031) hear about appearance changes.
        if scheme_changed && self.vt.mode(vt::mode(2031, false)) {
            let n = if self.cfg.dark { 1 } else { 2 };
            self.events
                .push(TermEvent::PtyWrite(format!("\x1b[?997;{n}n").into_bytes()));
        }
        self.cfg_gen += 1;
        self.apply_theme();
        self.apply_cursor();
        if changed {
            self.apply_graphics();
        }
        self.generation += 1;
    }

    /// Feed PTY output.
    pub fn advance(&mut self, bytes: &[u8]) {
        let title_only = self.titles.only_titles(bytes);
        if !title_only {
            self.last_output = self.now();
            if !bytes.is_empty() {
                self.output_generation += 1;
            }
        }
        self.generation += 1;
        let pre_fold_pin = if self.fold_projection_active() {
            let cur_off = self.folded_display_offset.unwrap_or(0);
            if cur_off == 0 {
                let proj = self.fold_projection();
                Some((proj.projected_history(self.rows), 0, None))
            } else {
                let proj = self.fold_projection();
                let proj_hist = proj.projected_history(self.rows);
                let clamped_off = cur_off.min(proj_hist);
                let proj_top = proj_hist.saturating_sub(clamped_off);
                let phys_top = match proj.row_at(proj_top) {
                    ProjectedRow::Physical(p) => p,
                    ProjectedRow::Summary {
                        physical_first_hidden,
                        ..
                    } => physical_first_hidden,
                    ProjectedRow::Blank => self.vt.history(),
                };
                let pin = u32::try_from(phys_top)
                    .ok()
                    .and_then(|y| self.vt.track(0, y));
                Some((proj_hist, clamped_off, pin))
            }
        } else {
            None
        };
        let was_alt = self.is_alt_screen();
        let mut chunks = Vec::new();
        self.filter.feed(bytes, &mut chunks);
        if let Some(region) = self.filter.take_scroll_region() {
            self.scroll_region = region;
        }
        let mut primary_cleared = false;
        for chunk in chunks {
            match chunk {
                Chunk::Pass(b) => {
                    self.write_pass_tracking_tabs(&b);
                    if self.vt.is_alt_screen() || self.has_active_interactive_mode() {
                        self.mark_running_block_alt_screen();
                    }
                    self.collect_events();
                    if let Some(f) = &mut self.forward {
                        f.extend_from_slice(&b);
                    }
                }
                Chunk::ModeEnter => {
                    self.mark_running_block_alt_screen();
                }
                Chunk::Apc(body) => {
                    if body.starts_with(b"thurm;") {
                        if let Some(fwd) = self.handle_flow_apc(&body)
                            && let Some(f) = &mut self.forward
                        {
                            f.extend_from_slice(&fwd);
                        }
                        if let Some(row_count) = self.pending_replay_anchor.take() {
                            self.flush_replay_flow_cards(Some(row_count));
                        }
                    } else if let Some(direct) = self.handle_apc(&body) {
                        self.vt.write(&direct);
                        if self.vt.is_alt_screen() {
                            self.mark_running_block_alt_screen();
                        }
                        self.collect_events();
                        if let Some(f) = &mut self.forward {
                            f.extend_from_slice(&direct);
                        }
                    }
                }
                Chunk::Private(b) => {
                    self.vt.write(&b);
                    if self.vt.is_alt_screen() {
                        self.mark_running_block_alt_screen();
                    }
                    self.collect_events();
                }
                Chunk::ProgramResume { body, total_len } => {
                    self.events
                        .push(TermEvent::ProgramResume { body, total_len });
                }
                Chunk::Osc(body) => {
                    self.handle_osc(&body);
                    if let Some(f) = &mut self.forward
                        && !body.starts_with(b"52;")
                        && !body.starts_with(b"5522;")
                        && !body.starts_with(b"133;P;thurm=replay;")
                    {
                        f.extend_from_slice(b"\x1b]");
                        f.extend_from_slice(&body);
                        f.push(0x07);
                    }
                }
                Chunk::ClearScrollback { full_reset } => {
                    if full_reset {
                        self.blocks.clear();
                        self.active_block_start_id = u64::MAX;
                        self.pending_command_line = None;
                        self.pending_lens_command_line = None;
                        self.scrollback_top_pin = None;
                        self.blocks_layout_state = BlocksLayoutState::empty(self.rows);
                        self.events
                            .retain(|e| !matches!(e, TermEvent::CommandLensReady(_)));
                        self.bump_blocks_generation();
                    }
                    if full_reset || !self.is_alt_screen() {
                        primary_cleared = true;
                        self.clear_flow_cards();
                    }
                }
            }
        }
        let dropped = self.filter.take_flow_dropped();
        if dropped > 0 {
            self.flow_dropped = self.flow_dropped.saturating_add(dropped);
        }
        // RIS cleanup already ran at the exact Chunk::ClearScrollback { full_reset: true } boundary above.
        let _ = self.filter.take_scrollback_cleared();
        if primary_cleared {
            self.scrollback_cleared = true;
            self.scrollback_join_intact = false;
            self.scrollback_top_pin = None;
            if !self.blocks.is_empty() {
                self.bump_blocks_generation();
            }
        }
        if self.filter.take_broke_scroll_boundary() && (!was_alt || !self.is_alt_screen()) {
            self.scrollback_join_intact = false;
        }
        if self.cfg.scrollback == 0 || self.vt.history() >= self.cfg.scrollback.saturating_sub(1) {
            self.scrollback_join_intact = false;
        }
        // Resolved once the whole feed is written: a restored mode's value is known then.
        if let Some(change) = self.filter.take_mouse_format() {
            self.mouse_format = match change {
                FormatChange::To(f) => f,
                FormatChange::Restored(f) => MOUSE_FORMATS
                    .iter()
                    .find(|&&(m, mode, _)| m == f && self.vt.mode(mode))
                    .map_or(MouseFormat::X10, |&(m, ..)| m),
            };
        }
        self.after_write_with_prev_fold(pre_fold_pin);
        self.check_images();
        // Debounce redraws split across PTY reads. At a marked prompt, settings and title
        // updates can arrive first: wait for the input-start mark before starting this timer.
        if self.resize_redraw_ready
            && !bytes.is_empty()
            && !title_only
            && let Some((latest, end)) = &mut self.resize_hold
        {
            *end = (self.last_output + RESIZE_SETTLE).min(*latest);
        }
    }

    /// Bookkeeping after the terminal processed output: synchronized updates and screen
    /// switches.
    fn after_write(&mut self) {
        self.after_write_with_prev_fold(None);
    }

    fn after_write_with_prev_fold(
        &mut self,
        pre_fold_pin: Option<(usize, usize, Option<vt::Tracked>)>,
    ) {
        if self.vt.mode(M_SYNC) {
            let now = self.now();
            self.sync_since.get_or_insert(now);
        } else {
            self.sync_since = None;
        }
        let alt = self.vt.is_alt_screen();
        if alt {
            self.mark_running_block_alt_screen();
        }
        let fold_reconciled = if !alt {
            self.reconcile_flow_cards();
            self.reconcile_blocks_after_vt_change()
        } else {
            false
        };
        if alt != self.alt_screen {
            // Selections and matches belong to the screen they were made on.
            self.alt_screen = alt;
            self.scroll_hint = None;
            self.vt.set_selection(None);
            let had_copy = self.copy_mode.take().is_some();
            if let Some(s) = &mut self.search {
                s.focused = None;
            }
            #[cfg(feature = "flow-cards")]
            if !self.flow_cards.is_empty() {
                self.bump_flow_generation();
                if !alt {
                    self.flow_layout_state = self.current_flow_layout_state();
                }
            }
            #[cfg(not(feature = "flow-cards"))]
            if !self.flow_plain_cards.is_empty() {
                self.bump_plain_flow_generation();
                if !alt {
                    self.flow_plain_layout_state = self.current_plain_flow_layout_state();
                }
            }
            if !self.blocks.is_empty() {
                self.bump_blocks_generation();
                if !alt {
                    self.blocks_layout_state = self.current_blocks_layout_state();
                }
            }
            if had_copy || self.blocks.iter().any(|b| b.folded) {
                self.fold_generation = self.fold_generation.wrapping_add(1);
                self.frame_rows.clear();
                self.folded_cache_key = None;
            }
            if !alt && self.fold_projection_active() {
                let proj_hist = self.fold_projection().projected_history(self.rows);
                self.folded_display_offset =
                    Some(self.folded_display_offset.unwrap_or(0).min(proj_hist));
            }
        } else {
            self.sync_copy_mode_after_vt_change();
            if self.fold_projection_active() {
                let new_proj_hist = self.fold_projection().projected_history(self.rows);
                self.folded_display_offset = Some(match self.folded_display_offset {
                    None | Some(0) => 0,
                    Some(old_off) => {
                        if let Some((old_hist, _, _)) = &pre_fold_pin
                            && new_proj_hist >= *old_hist
                        {
                            (old_off + (new_proj_hist - *old_hist)).min(new_proj_hist)
                        } else {
                            old_off.min(new_proj_hist)
                        }
                    }
                });
                if fold_reconciled {
                    self.frame_rows.clear();
                    self.folded_cache_key = None;
                }
            } else if let Some(old_off) = self.folded_display_offset.take() {
                if old_off > 0 && self.copy_mode.is_none() && !self.is_alt_screen() {
                    let target_vt_offset = if let Some((_, _, Some(pin))) = &pre_fold_pin
                        && let Some((_, new_phys_top)) = pin.screen_point()
                    {
                        self.vt.history().saturating_sub(new_phys_top as usize)
                    } else {
                        old_off.min(self.vt.history())
                    };
                    self.set_vt_display_offset(target_vt_offset as i64);
                }
                self.fold_generation = self.fold_generation.wrapping_add(1);
                self.frame_rows.clear();
                self.folded_cache_key = None;
            }
            self.sync_blocks_layout_generation();
            self.sync_flow_layout_generation();
        }
    }

    /// Like [`Terminal::advance`], and returns the bytes to forward to other copies of this
    /// terminal (the apps' local ones): the same stream, except that image transmissions this
    /// terminal consumed (files, shared memory) are rewritten as direct ones.
    pub fn advance_forward(&mut self, bytes: &[u8]) -> Vec<u8> {
        self.forward = Some(Vec::with_capacity(bytes.len()));
        self.advance(bytes);
        self.forward.take().unwrap_or_default()
    }

    /// When frames held back end: a synchronized update (DEC mode 2026) timing out, or
    /// a redraw after a resize settling. `None` when nothing is held.
    pub fn sync_deadline(&self) -> Option<Instant> {
        let sync = self.sync_since.map(|s| s + SYNC_TIMEOUT);
        let resize = self.resize_hold.map(|(_, end)| end);
        match (sync, resize) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    /// Finish whatever held frames and whose deadline expired.
    pub fn flush_sync(&mut self) {
        let now = self.now();
        if self.resize_hold.is_some_and(|(_, end)| end <= now) {
            self.resize_hold = None;
        }
        if self.sync_since.is_some_and(|s| s + SYNC_TIMEOUT <= now) {
            self.vt.set_mode(M_SYNC, false);
            self.sync_since = None;
        }
        self.generation += 1;
        self.collect_events();
    }

    /// Whether frames should be held back (a synchronized update, or a resize redraw).
    pub fn in_sync(&self) -> bool {
        self.sync_since.is_some() || self.resize_hold.is_some()
    }

    pub fn drain_events(&mut self) -> Vec<TermEvent> {
        std::mem::take(&mut self.events)
    }

    fn collect_events(&mut self) {
        let fx = self.vt.effects();
        let pty = std::mem::take(&mut fx.pty);
        let bell = std::mem::take(&mut fx.bell);
        let title_changed = std::mem::take(&mut fx.title_changed);
        let pwd_changed = std::mem::take(&mut fx.pwd_changed);
        let clipboard = std::mem::take(&mut fx.clipboard);
        let notifications = std::mem::take(&mut fx.notifications);
        let progress = std::mem::take(&mut fx.progress);
        let programs = std::mem::take(&mut fx.programs);
        for b in pty {
            self.events.push(TermEvent::PtyWrite(b));
        }
        if bell {
            self.events.push(TermEvent::Bell);
        }
        if pwd_changed {
            let pwd = self.vt.pwd();
            let dir = if pwd.starts_with("file:") {
                crate::osc::parse_file_url(&pwd)
            } else {
                (!pwd.is_empty()).then_some(pwd)
            };
            if let Some(dir) = dir {
                self.events.push(TermEvent::Cwd(dir));
            }
        }
        for (title, body) in notifications {
            self.events.push(TermEvent::Notify { title, body });
        }
        for p in progress {
            self.events.push(TermEvent::Progress(p));
        }
        let mut programs_changed = false;
        for report in programs {
            programs_changed |= self.programs.apply(report);
        }
        if programs_changed {
            self.program_status_changed();
        }
        for text in clipboard {
            self.events.push(TermEvent::ClipboardStore(text));
        }
        if title_changed {
            let t = self.vt.title();
            self.title = (!t.is_empty()).then_some(t);
            self.events.push(TermEvent::Title(self.title.clone()));
        }
    }

    pub fn clipboard_reply(&mut self, text: &str) {
        use base64::Engine;
        if let Some(sel) = self.clipboard_load.take() {
            let data = base64::engine::general_purpose::STANDARD.encode(text);
            self.events.push(TermEvent::PtyWrite(
                format!("\x1b]52;{sel};{data}\x07").into_bytes(),
            ));
        }
    }

    pub fn clear_clipboard_load(&mut self) {
        self.clipboard_load = None;
    }

    pub fn resize(&mut self, size: PaneSize) {
        if size == self.size {
            return;
        }
        self.resize_generation += 1;
        self.scrollback_join_intact = false;
        self.size = size;
        self.scroll_hint = None;
        let fold_was_active = self.fold_projection_active();
        let raw_fold_off = if fold_was_active {
            self.folded_display_offset.unwrap_or(0)
        } else {
            0
        };
        let was_at_bottom = fold_was_active && raw_fold_off == 0;
        let top_pin = if fold_was_active && !was_at_bottom {
            let proj = self.fold_projection();
            let proj_hist = proj.projected_history(self.rows);
            let cur_off = raw_fold_off.min(proj_hist);
            let proj_top = proj_hist.saturating_sub(cur_off);
            let phys_top = match proj.row_at(proj_top) {
                ProjectedRow::Physical(p) => p,
                ProjectedRow::Summary {
                    physical_first_hidden,
                    ..
                } => physical_first_hidden,
                ProjectedRow::Blank => self.vt.history(),
            };
            u32::try_from(phys_top)
                .ok()
                .and_then(|y| self.vt.track(0, y))
        } else {
            None
        };
        let cols = size.cols.max(2);
        let rows = size.rows.max(1);
        // libghostty-vt clears a prompt the shell redraws (OSC 133;A;redraw=1).
        let prompt = self.at_prompt && self.shell_redraws && !self.is_alt_screen();
        if prompt {
            self.clear_prompt_before_resize();
        }
        // Resizing the grid precedes the program's SIGWINCH redraw. Keep the previous
        // image until that redraw settles, rather than publishing old-width content in a
        // new-width frame first. The deadline also releases silent programs and dead peers.
        let latest = self.now() + RESIZE_HOLD;
        self.resize_hold = Some((latest, latest));
        self.resize_redraw_ready = !prompt;
        self.sample_zero_sb_scroll();
        self.scrollback_top_pin = None;
        #[cfg(feature = "flow-cards")]
        {
            self.flow_scrollback_top_pin = None;
        }
        #[cfg(not(feature = "flow-cards"))]
        {
            self.flow_plain_scrollback_top_pin = None;
        }
        self.zero_scrollback_ref = None;
        self.vt
            .resize(cols, rows, size.cell_width as u32, size.cell_height as u32);
        self.cols = cols as usize;
        self.rows = rows as usize;
        // Resizing resets the scroll region (and ends a synchronized update).
        self.scroll_region = None;
        self.after_write();
        if !self.blocks.is_empty() {
            self.reset_active_block_tracking();
            self.refresh_active_block_tracking();
            self.blocks_layout_state = self.current_blocks_layout_state();
            self.bump_blocks_generation();
        }
        if self.cfg.scrollback == 0 {
            let total = self.total_rows();
            for b in &mut self.blocks {
                if let Some(res) = b.resolve_anchors(total) {
                    b.last_end_row = res.end_abs;
                    b.zero_sb_anchor_scroll = self.zero_sb_scrolled_total;
                }
            }
        }
        if self.fold_projection_active() {
            let new_proj = self.fold_projection();
            let new_proj_hist = new_proj.projected_history(self.rows);
            self.folded_display_offset = Some(if was_at_bottom {
                0
            } else if let Some((_, y)) = top_pin.as_ref().and_then(|p| p.screen_point()) {
                let new_proj_top = new_proj.physical_to_projected(y as usize);
                new_proj_hist.saturating_sub(new_proj_top).min(new_proj_hist)
            } else {
                0
            });
            self.fold_generation = self.fold_generation.wrapping_add(1);
            self.frame_rows.clear();
            self.folded_cache_key = None;
        }
        self.sync_flow_layout_generation();
        self.collect_events();
        self.generation += 1;
    }

    /// Erase the prompt (from its first row down) before the resize reflows it, the cursor
    /// staying put. libghostty-vt clears it too, but after reflowing, which leaves the rows a
    /// padded right prompt wrapped into. Terminal state decides, so every copy does the same.
    fn clear_prompt_before_resize(&mut self) {
        let history = self.vt.history();
        let cursor = history + self.vt.cursor().1 as usize;
        let Some(start) = Self::tracked_row(&self.prompt_start) else {
            return;
        };
        // On screen, above or at the cursor, and not implausibly tall.
        if start < history || start > cursor || cursor - start > 8 {
            return;
        }
        let origin = self.vt.mode(M_ORIGIN);
        let mut seq = String::from("\x1b7");
        if origin {
            seq.push_str("\x1b[?6l");
        }
        seq.push_str(&format!("\x1b[{};1H\x1b[J", start - history + 1));
        if origin {
            seq.push_str("\x1b[?6h");
        }
        seq.push_str("\x1b8");
        self.vt.write(seq.as_bytes());
    }

    // -----------------------------------------------------------------------------------------
    // Grid access
    // -----------------------------------------------------------------------------------------

    fn cursor_point(&self) -> Point {
        let (x, y) = self.vt.cursor();
        Point::new(y as i32, x as usize)
    }

    /// Reference to the first cell of `line`.
    fn row_ref(&self, line: i32) -> Option<GridRef> {
        if line >= 0 {
            self.vt.active_ref(0, line as u32)
        } else {
            let y = self.vt.history() as i32 + line;
            (y >= 0).then(|| self.vt.screen_ref(0, y as u32)).flatten()
        }
    }

    /// Batched grid references for `top..=bottom` (`-history..rows`). Active-screen rows use
    /// active-relative lookups (`active_row_refs`); history rows use batched page-boundary probes
    /// (`row_refs`, O(P^2) in scrollback page count until libghostty-vt exposes a page iterator).
    fn line_refs(&self, top: i32, bottom: i32) -> Option<Vec<GridRef>> {
        if top > bottom {
            return Some(Vec::new());
        }
        if top >= 0 {
            let sy = u32::try_from(top).ok()?;
            let ey = u32::try_from(bottom).ok()?;
            return self.vt.active_row_refs(sy, ey);
        }
        let history = self.vt.history() as i64;
        let sy = u32::try_from(history + i64::from(top)).ok()?;
        let ey = u32::try_from(history + i64::from(bottom)).ok()?;
        self.vt.row_refs(sy, ey)
    }

    fn row_wrapped(&self, line: i32) -> bool {
        self.row_ref(line).is_some_and(|r| vt::row_wrapped(&r))
    }

    fn next_point(&self, p: Point) -> Option<Point> {
        if p.col + 1 < self.cols {
            Some(Point::new(p.line, p.col + 1))
        } else if p.line < self.rows as i32 - 1 {
            Some(Point::new(p.line + 1, 0))
        } else {
            None
        }
    }

    fn prev_point(&self, p: Point, top: i32) -> Option<Point> {
        if p.col > 0 {
            Some(Point::new(p.line, p.col - 1))
        } else if p.line > top {
            Some(Point::new(p.line - 1, self.cols - 1))
        } else {
            None
        }
    }

    fn read_row(&self, line: i32) -> Row {
        match self.row_ref(line) {
            Some(r) => self.read_row_at(&r),
            None => Row {
                cells: vec![GCell::blank(); self.cols],
                wrapped: false,
            },
        }
    }

    fn read_row_at(&self, r0: &GridRef) -> Row {
        let mut styles: Vec<(u16, Pen)> = Vec::new();
        let mut cells = Vec::with_capacity(self.cols);
        for x in 0..self.cols {
            let r = GridRef { x: x as u16, ..*r0 };
            let c = vt::cell(&r);
            let pen = if c.has_styling {
                match styles.iter().find(|(id, _)| *id == c.style_id) {
                    Some((_, p)) => *p,
                    None => {
                        let p = Pen::from_style(&vt::style(&r));
                        styles.push((c.style_id, p));
                        p
                    }
                }
            } else {
                Pen::default()
            };
            let graphemes = if c.tag == vt::TAG_GRAPHEME {
                vt::graphemes(&r)
            } else {
                Vec::new()
            };
            let link = if c.has_hyperlink {
                vt::hyperlink(&r)
            } else {
                None
            };
            cells.push(gcell(&c, pen, &graphemes, link));
        }
        Row {
            cells,
            wrapped: vt::row_wrapped(r0),
        }
    }

    /// Populates `out` from render-state cells (hyperlinks looked up on the grid), reusing
    /// `out.cells` capacity and caching consecutive identical `style_id`s.
    fn fill_render_row_from_vt(
        vt: &Vt,
        cols: usize,
        display_offset: usize,
        vrow: usize,
        wrapped: bool,
        cells: &[vt::RenderCell],
        out: &mut Row,
    ) {
        let line = vrow as i32 - display_offset as i32;
        let r0 = cells
            .iter()
            .any(|c| c.raw.has_hyperlink)
            .then(|| {
                if line >= 0 {
                    vt.active_ref(0, line as u32)
                } else {
                    let y = vt.history() as i32 + line;
                    (y >= 0).then(|| vt.screen_ref(0, y as u32)).flatten()
                }
            })
            .flatten();
        out.cells.clear();
        if out.cells.capacity() < cols {
            out.cells.reserve(cols - out.cells.len());
        }
        let mut last_pen: Option<(u16, Pen)> = None;
        for (x, c) in cells.iter().enumerate() {
            let pen = if let Some(style) = c.style.as_ref() {
                if c.raw.style_id != 0 {
                    if let Some((id, p)) = last_pen
                        && id == c.raw.style_id
                    {
                        p
                    } else {
                        let p = Pen::from_style(style);
                        last_pen = Some((c.raw.style_id, p));
                        p
                    }
                } else {
                    Pen::from_style(style)
                }
            } else {
                Pen::default()
            };
            let link = r0
                .filter(|_| c.raw.has_hyperlink)
                .and_then(|r0| vt::hyperlink(&GridRef { x: x as u16, ..r0 }));
            out.cells.push(gcell(&c.raw, pen, &c.graphemes, link));
        }
        out.cells.resize(cols, GCell::blank());
        out.wrapped = wrapped;
    }

    fn fold_projection_active(&self) -> bool {
        !self.is_alt_screen()
            && self.copy_mode.is_none()
            && self.blocks.iter().any(|b| b.folded)
    }

    fn extend_end_abs_across_wraps(&self, mut abs_row: usize) -> usize {
        let history = self.vt.history() as i32;
        let max_abs = self.total_rows().saturating_sub(1);
        let Some(mut cur) = self.row_ref(abs_row as i32 - history) else {
            return abs_row;
        };
        while abs_row < max_abs && vt::row_wrapped(&cur) {
            let Some(next) = self.row_ref(abs_row as i32 + 1 - history) else {
                break;
            };
            if !vt::row_wrap_continuation(&next) {
                break;
            }
            abs_row += 1;
            cur = next;
        }
        abs_row
    }

    fn fold_projection(&self) -> FoldProjection {
        FoldProjection::build(&self.blocks, self.total_rows(), |abs_row| {
            self.extend_end_abs_across_wraps(abs_row)
        })
    }

    fn vt_display_offset(&self) -> usize {
        let sb = self.vt.scrollbar();
        sb.total.saturating_sub(sb.len).saturating_sub(sb.offset) as usize
    }

    fn set_vt_display_offset(&mut self, offset: i64) {
        let current = self.vt_display_offset() as i64;
        let target = offset.clamp(0, self.vt.history() as i64);
        if target != current {
            self.vt.scroll_delta((current - target) as isize);
            if !self.is_alt_screen() {
                self.sync_flow_layout_generation();
                if !self.blocks.is_empty() {
                    self.bump_blocks_generation();
                }
            }
        }
    }

    fn display_offset_with(&self, proj: Option<&FoldProjection>) -> usize {
        if let Some(p) = proj {
            let raw = self.folded_display_offset.unwrap_or(0);
            if raw == 0 {
                0
            } else {
                raw.min(p.projected_history(self.rows))
            }
        } else {
            self.vt_display_offset()
        }
    }

    fn set_display_offset_with(&mut self, proj: Option<&FoldProjection>, offset: i64) {
        if let Some(p) = proj {
            let max_off = p.projected_history(self.rows) as i64;
            let current = self.display_offset_with(Some(p));
            let target = offset.clamp(0, max_off) as usize;
            self.folded_display_offset = Some(target);
            if target != current && !self.is_alt_screen() {
                self.sync_flow_layout_generation();
                if !self.blocks.is_empty() {
                    self.bump_blocks_generation();
                }
            }
        } else {
            self.set_vt_display_offset(offset);
        }
    }

    pub fn display_offset(&self) -> usize {
        if self.fold_projection_active() {
            let raw = self.folded_display_offset.unwrap_or(0);
            if raw == 0 {
                return 0;
            }
            let max_off = self.fold_projection().projected_history(self.rows);
            raw.min(max_off)
        } else {
            self.vt_display_offset()
        }
    }

    fn set_display_offset(&mut self, offset: i64) {
        let proj = self.fold_projection_active().then(|| self.fold_projection());
        self.set_display_offset_with(proj.as_ref(), offset);
    }

    /// Scrolls the viewport by `lines` (positive: into the scrollback).
    fn scroll_lines(&mut self, lines: i64) {
        let proj = self.fold_projection_active().then(|| self.fold_projection());
        let cur = self.display_offset_with(proj.as_ref()) as i64;
        self.set_display_offset_with(proj.as_ref(), cur + lines);
    }

    fn now(&self) -> Instant {
        #[cfg(any(test, feature = "testing"))]
        if let Some(t) = self.clock_override {
            return t;
        }
        Instant::now()
    }

    #[cfg(any(test, feature = "testing"))]
    #[doc(hidden)]
    pub fn test_freeze_time(&mut self) {
        self.clock_override = Some(self.now());
    }

    #[cfg(any(test, feature = "testing"))]
    #[doc(hidden)]
    pub fn test_advance_time(&mut self, delta: Duration) {
        let base = self.now();
        self.clock_override = Some(base + delta);
    }

    // -----------------------------------------------------------------------------------------
    // OSC / APC
    // -----------------------------------------------------------------------------------------

    fn handle_osc(&mut self, body: &[u8]) {
        if let Some(rest) = body.strip_prefix(b"52;") {
            self.handle_osc52(rest);
            return;
        }
        if let Some(rest) = body.strip_prefix(b"7502;") {
            self.handle_osc7502(rest);
            return;
        }
        if let Some(rest) = body.strip_prefix(b"133;P;thurm=replay;") {
            if self.in_replay {
                self.handle_replay_block_sync(rest);
            }
            return;
        }
        let ev = self.osc.parse(body);
        if let Some(OscEvent::PromptStart { redraw: Some(r) }) = ev {
            self.shell_redraws = r;
        }
        // Prompt marks are libghostty-vt's too (prompt and input cells, clearing the prompt on
        // resize); it gets them first, as a prompt start moves to a fresh line.
        if let Some(mark) = self.semantic_mark(body) {
            self.vt.write(&mark);
            self.collect_events();
        }
        let Some(ev) = ev else {
            return;
        };
        match ev {
            OscEvent::Cwd(d) => self.events.push(TermEvent::Cwd(d)),
            OscEvent::Notify { title, body } => self.events.push(TermEvent::Notify { title, body }),
            OscEvent::PromptStart { .. } => {
                self.prompt_start = self.track(Point::new(self.cursor_point().line, 0));
                self.at_prompt = !self.is_alt_screen();
                if !self.is_alt_screen() {
                    self.on_block_prompt_start();
                }
                self.events.push(TermEvent::PromptStart);
                if self.programs.prompt_started() {
                    self.program_status_changed();
                }
            }
            OscEvent::InputStart => {
                self.mark_prompt();
                if !self.is_alt_screen() {
                    self.on_block_input_start();
                }
                self.resize_redraw_ready = true;
            }
            OscEvent::ShellPath(p) => {
                // Only the pane's own shell knows the token: program output (`cat`, a remote
                // host) must not choose which programs tab completion runs.
                if let Some(path) = self
                    .shell_token
                    .as_deref()
                    .and_then(|t| p.strip_prefix(t)?.strip_prefix(':'))
                {
                    self.shell_path = Some(absolute_path_entries(path));
                }
            }
            OscEvent::CommandStart => {
                self.at_prompt = false;
                if !self.is_alt_screen() {
                    self.on_block_command_start();
                }
                self.events.push(TermEvent::CommandStart);
            }
            OscEvent::CommandFinished(code) => {
                let finalized_id = if !self.is_alt_screen() {
                    self.on_block_command_finished(code)
                } else {
                    None
                };
                if let Some(block_id) = finalized_id {
                    if self.lens_capture_enabled
                        && let Some(snap) = self.capture_block_lens_snapshot(block_id)
                    {
                        self.events
                            .push(TermEvent::CommandLensReady(Box::new(snap)));
                    }
                    self.clear_block_tab_spans(block_id);
                }
                self.events.push(TermEvent::CommandFinished(code));
            }
            OscEvent::CommandLine(c) => {
                if !self.is_alt_screen() {
                    self.on_block_command_line(&c);
                }
                self.events.push(TermEvent::CommandLine(c));
            }
        }
    }

    // -----------------------------------------------------------------------------------------
    // Semantic Command Blocks & Folding
    // -----------------------------------------------------------------------------------------

    fn alloc_block_id(&mut self) -> u64 {
        let id = self.next_block_id.max(1);
        self.next_block_id = id.wrapping_add(1).max(1);
        id
    }

    fn push_block(&mut self, block: CommandBlock) {
        self.active_block_start_id = self.active_block_start_id.min(block.id);
        self.blocks.push_back(block);
        let mut fold_dropped = false;
        while self.blocks.len() > MAX_COMMAND_BLOCKS {
            if let Some(old) = self.blocks.pop_front()
                && old.folded
            {
                fold_dropped = true;
            }
        }
        self.blocks_layout_state = self.current_blocks_layout_state();
        self.bump_blocks_generation();
        if fold_dropped {
            self.fold_generation = self.fold_generation.wrapping_add(1);
            self.frame_rows.clear();
            self.folded_cache_key = None;
            self.sync_flow_layout_generation();
        }
    }

    fn on_block_command_line(&mut self, cmd: &str) {
        let clean = sanitize_command_line(cmd);
        let lens_clean = sanitize_command_line_preserve_trailing(cmd);
        if let Some(last) = self.blocks.back_mut()
            && last.phase == BlockPhase::Running
            && (last.command_line.as_ref().is_none_or(String::is_empty)
                || last.lens_command_from_grid)
            && !lens_clean.is_empty()
        {
            let mut updated_display = false;
            if !clean.is_empty() && last.command_line.as_ref().is_none_or(String::is_empty) {
                last.command_line = Some(clean);
                updated_display = true;
            }
            last.lens_command_line = Some(lens_clean);
            last.lens_command_from_grid = false;
            if updated_display {
                self.bump_blocks_generation();
            }
            return;
        }
        self.pending_command_line = Some(clean);
        self.pending_lens_command_line = Some(lens_clean);
    }

    fn sample_zero_sb_scroll(&mut self) {
        if self.cfg.scrollback != 0 || self.is_alt_screen() {
            self.zero_scrollback_ref = None;
            return;
        }
        let bottom = self.rows.saturating_sub(1);
        if let Some((old_r, pin)) = self.zero_scrollback_ref.take()
            && let Some((_, new_y)) = pin.screen_point()
        {
            let delta = old_r.saturating_sub(new_y as usize);
            self.zero_sb_scrolled_total = self.zero_sb_scrolled_total.saturating_add(delta as u64);
        }
        self.zero_scrollback_ref = self
            .vt
            .track(0, bottom as u32)
            .map(|p| (bottom, p));
    }

    fn row_tail_hash(&self, line: i32, start_col: usize) -> u64 {
        let row = self.read_row(line);
        let mut h = std::collections::hash_map::DefaultHasher::new();
        for c in row.cells.iter().skip(start_col) {
            c.ch.hash(&mut h);
            c.zw.hash(&mut h);
            (c.pen.attrs & A_HIDDEN).hash(&mut h);
        }
        h.finish()
    }

    fn on_block_prompt_start(&mut self) {
        self.sample_zero_sb_scroll();
        let now = self.now();
        let cursor = self.cursor_point();
        let history = self.vt.history();
        if self
            .blocks
            .back()
            .is_some_and(|b| b.phase == BlockPhase::Running)
            && let Some(prev_id) = self.finalize_running_block(None, now)
        {
            self.clear_block_tab_spans(prev_id);
        }
        self.pending_command_line = None;
        self.pending_lens_command_line = None;
        let prompt_anchor = self.track(Point::new(cursor.line, 0));
        let prompt_abs = (history as i64 + cursor.line as i64).max(0) as usize;
        if let Some(last) = self.blocks.back_mut()
            && last.phase == BlockPhase::Prompt
        {
            last.prompt_anchor = prompt_anchor;
            last.input_anchor = None;
            last.command_end_anchor = None;
            last.command_line = None;
            last.lens_command_line = None;
            last.lens_command_from_grid = false;
            last.tab_spans.clear();
            last.inline_output_col = None;
            last.pre_c_tail_hash = None;
            last.last_end_row = prompt_abs;
            last.end_col = 0;
            last.zero_sb_anchor_scroll = self.zero_sb_scrolled_total;
            last.fully_in_scrollback = false;
            let last_id = last.id;
            self.active_block_start_id = self.active_block_start_id.min(last_id);
            self.blocks_layout_state = self.current_blocks_layout_state();
            self.bump_blocks_generation();
            return;
        }
        let id = self.alloc_block_id();
        let daemon_id = self.remote_block_ids_synced.then_some(id);
        self.push_block(CommandBlock {
            id,
            daemon_id,
            phase: BlockPhase::Prompt,
            command_line: None,
            lens_command_line: None,
            lens_command_from_grid: false,
            exit_code: None,
            started_at: None,
            finished_at: None,
            duration_ms: None,
            folded: false,
            has_output: false,
            used_alt_screen: false,
            output_below_prompt: false,
            inline_output_col: None,
            pre_c_tail_hash: None,
            last_end_row: prompt_abs,
            end_col: 0,
            zero_sb_anchor_scroll: self.zero_sb_scrolled_total,
            fully_in_scrollback: false,
            prompt_anchor,
            input_anchor: None,
            command_end_anchor: None,
            output_anchor: None,
            end_anchor: None,
            tab_spans: Vec::new(),
        });
    }

    fn on_block_input_start(&mut self) {
        if self
            .blocks
            .back()
            .is_some_and(|b| b.phase == BlockPhase::Prompt)
        {
            let anchor = self.track(self.cursor_point());
            if let Some(last) = self.blocks.back_mut() {
                last.input_anchor = anchor;
                self.bump_blocks_generation();
            }
        }
    }

    fn on_block_command_start(&mut self) {
        self.sample_zero_sb_scroll();
        let now = self.now();
        let cursor = self.cursor_point();
        let history = self.vt.history();
        if self
            .blocks
            .back()
            .is_some_and(|b| b.phase == BlockPhase::Running)
            && let Some(prev_id) = self.finalize_running_block(None, now)
        {
            self.clear_block_tab_spans(prev_id);
        }
        if !self
            .blocks
            .back()
            .is_some_and(|b| b.phase == BlockPhase::Prompt)
        {
            let input_line = self
                .input_start
                .as_ref()
                .and_then(|t| t.screen_point())
                .map(|(_, y)| y as i32 - history as i32);
            let prompt_line = input_line.unwrap_or_else(|| {
                if self.pending_command_line.is_some() && cursor.col == 0 && cursor.line > 0 {
                    cursor.line - 1
                } else {
                    cursor.line
                }
            });
            let id = self.alloc_block_id();
            let daemon_id = self.remote_block_ids_synced.then_some(id);
            let prompt_anchor = self.track(Point::new(prompt_line, 0));
            let prompt_abs = (history as i64 + prompt_line as i64).max(0) as usize;
            let input_anchor = self
                .input_start
                .as_ref()
                .and_then(|t| t.screen_point())
                .and_then(|(x, y)| self.vt.track(x, y));
            self.push_block(CommandBlock {
                id,
                daemon_id,
                phase: BlockPhase::Prompt,
                command_line: None,
                lens_command_line: None,
                lens_command_from_grid: false,
                exit_code: None,
                started_at: None,
                finished_at: None,
                duration_ms: None,
                folded: false,
                has_output: false,
                used_alt_screen: false,
                output_below_prompt: false,
                inline_output_col: None,
                pre_c_tail_hash: None,
                last_end_row: prompt_abs,
                end_col: 0,
                zero_sb_anchor_scroll: self.zero_sb_scrolled_total,
                fully_in_scrollback: false,
                prompt_anchor,
                input_anchor,
                command_end_anchor: None,
                output_anchor: None,
                end_anchor: None,
                tab_spans: Vec::new(),
            });
        }

        let pending = self
            .pending_command_line
            .take()
            .filter(|s| !s.is_empty());
        let pending_lens = self
            .pending_lens_command_line
            .take()
            .filter(|s| !s.is_empty());

        let (input_pt, prompt_line) = {
            let last = self.blocks.back().expect("prompt block ensured above");
            let in_pt = last
                .input_anchor
                .as_ref()
                .or(self.input_start.as_ref())
                .and_then(|t| t.screen_point());
            let pr_line = last
                .prompt_anchor
                .as_ref()
                .and_then(|t| t.screen_point())
                .map_or(cursor.line, |(_, y)| y as i32 - history as i32);
            (in_pt, pr_line)
        };

        let (fallback, lens_fallback) = if pending.is_none() {
            input_pt
                .and_then(|(ix, iy)| {
                    let start = Point::new(
                        iy as i32 - history as i32,
                        (ix as usize).min(self.cols - 1),
                    );
                    if start <= cursor && cursor.line - start.line <= 8 {
                        let raw = text_between(&mut Rows::new(self), start, cursor, true);
                        let clean = sanitize_command_line(raw.trim_end());
                        if clean.is_empty() {
                            return None;
                        }
                        let lens_clean = sanitize_command_line_preserve_trailing(&raw);
                        Some((Some(clean), (!lens_clean.is_empty()).then_some(lens_clean)))
                    } else {
                        None
                    }
                })
                .unwrap_or((None, None))
        } else {
            (None, None)
        };

        let post_newline_c = cursor.col == 0 && cursor.line > prompt_line;
        let cmd_end_pt = if post_newline_c {
            let prev_line = cursor.line - 1;
            let row = self.read_row(prev_line);
            let last_col = exported_cells(&row).saturating_sub(1);
            Point::new(prev_line, last_col)
        } else {
            Point::new(cursor.line, cursor.col.saturating_sub(1))
        };
        let (inline_output_col, pre_c_tail_hash) = if post_newline_c {
            (None, None)
        } else {
            (
                Some(cursor.col),
                Some(self.row_tail_hash(cursor.line, cursor.col)),
            )
        };
        let cmd_end_anchor = self.track(cmd_end_pt);
        let output_anchor = self.track(Point::new(cursor.line, 0));
        let output_below_prompt = cursor.line > prompt_line;
        let output_abs = (history as i64 + cursor.line as i64).max(0) as usize;

        if let Some(last) = self.blocks.back_mut() {
            let from_grid = pending_lens.is_none() && lens_fallback.is_some();
            let cmd = pending.or(fallback);
            last.lens_command_line = pending_lens.or(lens_fallback).or_else(|| cmd.clone());
            last.lens_command_from_grid = from_grid;
            last.command_line = cmd;
            last.tab_spans.clear();
            last.command_end_anchor = cmd_end_anchor;
            last.output_anchor = output_anchor;
            last.output_below_prompt = output_below_prompt;
            last.inline_output_col = inline_output_col;
            last.pre_c_tail_hash = pre_c_tail_hash;
            last.last_end_row = output_abs;
            last.end_col = 0;
            last.zero_sb_anchor_scroll = self.zero_sb_scrolled_total;
            last.phase = BlockPhase::Running;
            last.started_at = Some(now);
            last.has_output = false;
            last.used_alt_screen = false;
            last.fully_in_scrollback = false;
            let last_id = last.id;
            self.active_block_start_id = self.active_block_start_id.min(last_id);
            self.blocks_layout_state = self.current_blocks_layout_state();
            self.bump_blocks_generation();
        }
    }

    fn has_active_interactive_mode(&self) -> bool {
        MOUSE_FORMATS.iter().any(|&(_, m, _)| self.vt.mode(m))
            || self.vt.mode(M_X10_MOUSE)
            || self.vt.mode(M_APP_KEYPAD)
            || self.vt.mode(vt::mode(1000, false))
            || self.vt.mode(vt::mode(1002, false))
            || self.vt.mode(vt::mode(1003, false))
    }

    fn write_pass_tracking_tabs(&mut self, bytes: &[u8]) {
        if !self.lens_capture_enabled
            || self.is_alt_screen()
            || memchr::memchr(b'\t', bytes).is_none()
            || !self
                .blocks
                .back()
                .is_some_and(|b| b.phase == BlockPhase::Running && !b.used_alt_screen)
        {
            self.vt.write(bytes);
            return;
        }
        const MAX_TAB_SPANS_PER_BLOCK: usize = 256 * 32;
        #[derive(Clone, Copy, PartialEq, Eq)]
        enum ScanState {
            Ground,
            Esc,
            Csi,
            Str,
            StrEsc,
        }
        let mut esc = ScanState::Ground;
        let mut seg_start = 0usize;
        for (i, &b) in bytes.iter().enumerate() {
            match esc {
                ScanState::Ground => match b {
                    0x1b => esc = ScanState::Esc,
                    b'\t' => {
                        if i > seg_start {
                            self.vt.write(&bytes[seg_start..i]);
                        }
                        let before = self.cursor_point();
                        let before_abs = self.vt.history() as i32 + before.line;
                        self.vt.write(b"\t");
                        let after = self.cursor_point();
                        let after_abs = self.vt.history() as i32 + after.line;
                        if after_abs == before_abs && after.col > before.col {
                            let width = after.col - before.col;
                            let start_pin = self.track(Point::new(before.line, before.col));
                            let last_pin = self.track(Point::new(before.line, after.col - 1));
                            if let (Some(start), Some(last)) = (start_pin, last_pin)
                                && let Some(block) = self.blocks.back_mut()
                                && block.phase == BlockPhase::Running
                                && !block.used_alt_screen
                                && block.tab_spans.len() < MAX_TAB_SPANS_PER_BLOCK
                            {
                                block.tab_spans.push(TabSpan { start, last, width });
                            }
                        }
                        seg_start = i + 1;
                    }
                    _ => {}
                },
                ScanState::Esc => {
                    esc = match b {
                        b'[' => ScanState::Csi,
                        b']' | b'P' | b'X' | b'^' | b'_' => ScanState::Str,
                        0x1b => ScanState::Esc,
                        _ => ScanState::Ground,
                    };
                }
                ScanState::Csi => {
                    if (0x40..=0x7e).contains(&b) {
                        esc = ScanState::Ground;
                    } else if b == 0x1b {
                        esc = ScanState::Esc;
                    }
                }
                ScanState::Str => match b {
                    0x07 => esc = ScanState::Ground,
                    0x1b => esc = ScanState::StrEsc,
                    _ => {}
                },
                ScanState::StrEsc => {
                    esc = match b {
                        b'\\' => ScanState::Ground,
                        0x1b => ScanState::StrEsc,
                        _ => ScanState::Str,
                    };
                }
            }
        }
        if seg_start < bytes.len() {
            self.vt.write(&bytes[seg_start..]);
        }
    }

    /// Controls whether `CommandFinished` emits `TermEvent::CommandLensReady` snapshots.
    pub fn set_lens_capture_enabled(&mut self, enabled: bool) {
        self.lens_capture_enabled = enabled;
    }

    /// Returns IDs of all currently tracked command blocks.
    pub fn command_block_ids(&self) -> Vec<u64> {
        self.blocks.iter().map(|b| b.id).collect()
    }

    fn handle_replay_block_sync(&mut self, rest: &[u8]) {
        let Ok(text) = std::str::from_utf8(rest) else {
            return;
        };
        if let Some(id_str) = text.strip_prefix("block_sync=") {
            if let Ok(next_id) = id_str.parse::<u64>()
                && next_id >= 1
            {
                self.next_block_id = next_id;
                self.remote_block_ids_synced = true;
                self.bump_blocks_generation();
            }
            return;
        }
        if let Some(payload) = text.strip_prefix("block_done=") {
            let mut parts = payload.split(';');
            let (Some(id), Some(p_row), Some(ce_row), Some(ce_col), Some(o_row), Some(e_row), Some(has_out)) = (
                parts.next().and_then(|s| s.parse::<u64>().ok()).filter(|&n| n >= 1),
                parts.next().and_then(|s| s.parse::<usize>().ok()),
                parts.next().and_then(|s| s.parse::<usize>().ok()),
                parts.next().and_then(|s| s.parse::<usize>().ok()),
                parts.next().and_then(|s| s.parse::<usize>().ok()),
                parts.next().and_then(|s| s.parse::<usize>().ok()),
                parts.next().and_then(|s| s.parse::<u8>().ok()).map(|v| v != 0),
            ) else {
                return;
            };
            let exit_code = parts
                .next()
                .filter(|s| !s.is_empty())
                .and_then(|s| s.parse::<i32>().ok());
            let inline_output_col_raw = parts
                .next()
                .filter(|s| !s.is_empty())
                .and_then(|s| s.parse::<usize>().ok());
            let source_total = parts
                .next()
                .filter(|s| !s.is_empty())
                .and_then(|s| s.parse::<usize>().ok());
            if self.blocks.iter().any(|b| b.id == id) {
                return;
            }
            let total = self.total_rows();
            if total == 0 {
                return;
            }
            let history = self.vt.history() as i32;
            let delta = source_total.map_or(0isize, |st| st as isize - total as isize);
            let rebase_row = |row: usize| -> Option<usize> {
                if source_total.is_some() {
                    let mapped = row as isize - delta;
                    (mapped >= 0 && mapped < total as isize).then_some(mapped as usize)
                } else {
                    Some(row.min(total - 1))
                }
            };
            let track_abs = |row: usize, col: usize| -> Option<vt::Tracked> {
                let mapped = rebase_row(row)?;
                let line = mapped as i32 - history;
                self.track(Point::new(line, col.min(self.cols.saturating_sub(1))))
            };
            let rebased_end = rebase_row(e_row);
            let rebased_out = rebase_row(o_row);
            if source_total.is_some() {
                if rebased_end.is_none() {
                    return;
                }
                if has_out && (o_row as isize - delta) >= total as isize {
                    return;
                }
            }
            let prompt_anchor = track_abs(p_row, 0);
            let command_end_anchor = track_abs(ce_row, ce_col);
            let output_anchor = track_abs(o_row, 0);
            let end_anchor = has_out
                .then(|| track_abs(e_row, self.cols.saturating_sub(1)))
                .flatten();
            let inline_output_col = if rebased_out.is_some() {
                inline_output_col_raw.map(|c| c.min(self.cols.saturating_sub(1)))
            } else {
                None
            };
            self.remote_block_ids_synced = true;
            if id >= self.next_block_id {
                self.next_block_id = id.wrapping_add(1).max(1);
            }
            let end_row_val = rebased_end.unwrap_or(total - 1);
            self.push_block(CommandBlock {
                id,
                daemon_id: Some(id),
                phase: BlockPhase::Finished,
                command_line: None,
                lens_command_line: None,
                lens_command_from_grid: false,
                exit_code,
                started_at: None,
                finished_at: None,
                duration_ms: None,
                folded: false,
                has_output: has_out,
                used_alt_screen: false,
                output_below_prompt: o_row > ce_row,
                inline_output_col,
                pre_c_tail_hash: None,
                last_end_row: end_row_val,
                end_col: self.cols.saturating_sub(1),
                zero_sb_anchor_scroll: self.zero_sb_scrolled_total,
                fully_in_scrollback: false,
                prompt_anchor,
                input_anchor: None,
                command_end_anchor,
                output_anchor,
                end_anchor,
                tab_spans: Vec::new(),
            });
            return;
        }
        if let Some(payload) = text.strip_prefix("block_active=") {
            let mut parts = payload.split(';');
            let (Some(id), Some(phase_num)) = (
                parts.next().and_then(|s| s.parse::<u64>().ok()).filter(|&n| n >= 1),
                parts.next().and_then(|s| s.parse::<u8>().ok()),
            ) else {
                return;
            };
            let phase = match phase_num {
                0 => BlockPhase::Prompt,
                1 => BlockPhase::Running,
                _ => return,
            };
            let parse_opt = |s: Option<&str>| s.filter(|v| !v.is_empty()).and_then(|v| v.parse::<usize>().ok());
            let p_row = parse_opt(parts.next());
            let ce_row = parse_opt(parts.next());
            let ce_col = parse_opt(parts.next());
            let o_row = parse_opt(parts.next());
            let inline_col_raw = parse_opt(parts.next());
            let source_total = parse_opt(parts.next());
            let has_out = parts.next().and_then(|s| s.parse::<u8>().ok()).is_some_and(|v| v != 0);
            let used_alt = parts.next().and_then(|s| s.parse::<u8>().ok()).is_some_and(|v| v != 0);
            let pre_c_tail_hash_raw = parts
                .next()
                .filter(|v| !v.is_empty())
                .and_then(|v| v.parse::<u64>().ok());
            let command_line = parts
                .next()
                .filter(|v| !v.is_empty())
                .and_then(decode_replay_command_line);
            if self.blocks.iter().any(|b| b.id == id) {
                return;
            }
            let total = self.total_rows();
            if total == 0 {
                return;
            }
            let history = self.vt.history() as i32;
            let delta = source_total.map_or(0isize, |st| st as isize - total as isize);
            let rebase_row = |row: usize| -> Option<usize> {
                if source_total.is_some() {
                    let mapped = row as isize - delta;
                    (mapped >= 0 && mapped < total as isize).then_some(mapped as usize)
                } else {
                    Some(row.min(total - 1))
                }
            };
            let track_abs = |row: usize, col: usize| -> Option<vt::Tracked> {
                let mapped = rebase_row(row)?;
                let line = mapped as i32 - history;
                self.track(Point::new(line, col.min(self.cols.saturating_sub(1))))
            };
            let prompt_anchor = p_row.and_then(|r| track_abs(r, 0));
            let command_end_anchor = match (ce_row, ce_col) {
                (Some(r), Some(c)) => track_abs(r, c),
                _ => None,
            };
            let (rebased_out, out_evicted_head) = match (o_row, source_total) {
                (Some(r), Some(_)) => {
                    let mapped = r as isize - delta;
                    if mapped < 0 {
                        (Some(0), true)
                    } else if mapped < total as isize {
                        (Some(mapped as usize), false)
                    } else {
                        (None, false)
                    }
                }
                (Some(r), None) => (Some(r.min(total - 1)), false),
                (None, _) => (None, false),
            };
            let output_anchor = rebased_out.and_then(|mapped| {
                let line = mapped as i32 - history;
                self.track(Point::new(line, 0))
            });
            let (inline_output_col, pre_c_tail_hash) = if rebased_out.is_some() && !out_evicted_head
            {
                let col = inline_col_raw.map(|c| c.min(self.cols.saturating_sub(1)));
                let hash = col.and(pre_c_tail_hash_raw);
                (col, hash)
            } else {
                (None, None)
            };
            let output_below_prompt = match (o_row, ce_row) {
                (Some(o), Some(ce)) => o > ce,
                _ => false,
            };
            self.remote_block_ids_synced = true;
            if id >= self.next_block_id {
                self.next_block_id = id.wrapping_add(1).max(1);
            }
            let last_end_row = rebased_out
                .or_else(|| p_row.and_then(rebase_row))
                .unwrap_or(total - 1);
            self.push_block(CommandBlock {
                id,
                daemon_id: Some(id),
                phase,
                command_line,
                lens_command_line: None,
                lens_command_from_grid: false,
                exit_code: None,
                started_at: None,
                finished_at: None,
                duration_ms: None,
                folded: false,
                has_output: has_out,
                used_alt_screen: used_alt,
                output_below_prompt,
                inline_output_col,
                pre_c_tail_hash,
                last_end_row,
                end_col: 0,
                zero_sb_anchor_scroll: self.zero_sb_scrolled_total,
                fully_in_scrollback: false,
                prompt_anchor,
                input_anchor: None,
                command_end_anchor,
                output_anchor,
                end_anchor: None,
                tab_spans: Vec::new(),
            });
        }
    }

    fn clear_block_tab_spans(&mut self, block_id: u64) {
        if let Some(block) = self.blocks.iter_mut().rev().find(|b| b.id == block_id) {
            block.tab_spans.clear();
            block.tab_spans.shrink_to_fit();
        }
    }

    #[cfg(test)]
    pub(crate) fn block_tab_span_count(&self, block_id: u64) -> usize {
        self.blocks
            .iter()
            .find(|b| b.id == block_id)
            .map_or(0, |b| b.tab_spans.len())
    }

    fn mark_running_block_alt_screen(&mut self) {
        if let Some(block) = self
            .blocks
            .iter_mut()
            .rev()
            .find(|b| b.phase == BlockPhase::Running)
        {
            block.used_alt_screen = true;
            block.tab_spans.clear();
            block.tab_spans.shrink_to_fit();
        }
    }

    fn on_block_command_finished(&mut self, code: Option<i32>) -> Option<u64> {
        self.sample_zero_sb_scroll();
        let now = self.now();
        self.finalize_running_block(code, now)
    }

    fn finalize_running_block(&mut self, code: Option<i32>, now: Instant) -> Option<u64> {
        let idx = self
            .blocks
            .iter()
            .rposition(|b| b.phase == BlockPhase::Running)?;
        let cursor = self.cursor_point();
        let history = self.vt.history() as i32;
        let output_row = self.blocks[idx]
            .output_anchor
            .as_ref()
            .and_then(|t| t.screen_point())
            .map_or(cursor.line, |(_, y)| y as i32 - history);
        let inline_col = self.blocks[idx].inline_output_col;
        let pre_hash = self.blocks[idx].pre_c_tail_hash;

        let has_output = if let Some(start_col) = inline_col {
            if cursor.line > output_row + 1 || (cursor.line == output_row + 1 && cursor.col > 0) {
                true
            } else if cursor.line == output_row + 1 && cursor.col == 0 {
                self.row_tail_hash(output_row, start_col) != pre_hash.unwrap_or(0)
            } else if cursor.line == output_row {
                cursor.col > start_col
            } else {
                false
            }
        } else {
            cursor.line > output_row || (cursor.line == output_row && cursor.col > 0)
        };

        let (end_anchor, end_abs, end_col) = if has_output {
            let end_line = if cursor.col == 0 && cursor.line > output_row {
                cursor.line - 1
            } else {
                cursor.line
            }
            .max(output_row);
            let row = self.read_row(end_line);
            let col = exported_cells(&row).saturating_sub(1);
            let anchor = self.track(Point::new(end_line, col));
            let abs = (history + end_line).max(0) as usize;
            (anchor, abs, col)
        } else {
            let cmd_end_abs = self.blocks[idx]
                .command_end_anchor
                .as_ref()
                .and_then(|t| t.screen_point())
                .map_or_else(
                    || (history + output_row).max(0) as usize,
                    |(_, y)| y as usize,
                );
            (None, cmd_end_abs, 0)
        };
        let block = &mut self.blocks[idx];
        block.has_output = has_output;
        let missing_end_anchor = has_output && end_anchor.is_none();
        block.end_anchor = end_anchor;
        block.last_end_row = end_abs;
        block.end_col = end_col;
        block.zero_sb_anchor_scroll = self.zero_sb_scrolled_total;
        block.phase = BlockPhase::Finished;
        block.exit_code = code;
        block.finished_at = Some(now);
        block.duration_ms = block
            .started_at
            .map(|s| now.saturating_duration_since(s).as_millis() as u64);
        block.fully_in_scrollback = false;
        let block_id = block.id;
        self.active_block_start_id = self.active_block_start_id.min(block_id);
        if missing_end_anchor {
            self.scrollback_top_pin = None;
        }
        self.refresh_active_block_tracking();
        self.blocks_layout_state = self.current_blocks_layout_state();
        self.bump_blocks_generation();
        Some(block_id)
    }

    fn reconcile_blocks_after_vt_change(&mut self) -> bool {
        if self.is_alt_screen() {
            return false;
        }
        self.sample_zero_sb_scroll();
        if self.blocks.is_empty() {
            self.scrollback_top_pin = None;
            return false;
        }
        let mut fold_changed = false;
        let mut blocks_changed = false;
        let zero_scrollback = self.cfg.scrollback == 0;

        if !zero_scrollback {
            let pin_lost = self
                .scrollback_top_pin
                .as_ref()
                .is_some_and(|p| !p.has_value());
            let active_needs_reconcile = self
                .blocks
                .iter()
                .rev()
                .take_while(|b| b.id >= self.active_block_start_id)
                .any(|b| {
                    !b.fully_in_scrollback && {
                        let (evicted, prompt_lost) = block_eviction_status(b);
                        evicted || (prompt_lost && b.folded)
                    }
                });
            if self.blocks.len() <= MAX_COMMAND_BLOCKS
                && self
                    .scrollback_top_pin
                    .as_ref()
                    .is_some_and(vt::Tracked::has_value)
                && !active_needs_reconcile
            {
                return false;
            }
            if pin_lost {
                blocks_changed = true;
            }
            self.blocks.retain_mut(|block| {
                let (evicted, prompt_lost) = block_eviction_status(block);
                if evicted {
                    blocks_changed = true;
                    if block.folded {
                        fold_changed = true;
                    }
                    return false;
                }
                if prompt_lost && block.folded {
                    block.folded = false;
                    blocks_changed = true;
                    fold_changed = true;
                }
                true
            });
        } else {
            let scrolled_total = self.zero_sb_scrolled_total;
            let mut prompt_at_zero: Vec<bool> = Vec::with_capacity(self.blocks.len());
            let mut at_zero_count = 0usize;
            let mut last_at_zero = 0usize;

            self.blocks.retain_mut(|block| {
                let prompt_pt = block
                    .prompt_anchor
                    .as_ref()
                    .and_then(|t| t.screen_point());
                let output_pt = block
                    .output_anchor
                    .as_ref()
                    .and_then(|t| t.screen_point());
                let end_pt = block.end_anchor.as_ref().and_then(|t| t.screen_point());

                let delta = scrolled_total.saturating_sub(block.zero_sb_anchor_scroll) as usize;
                let pushed_past = delta > block.last_end_row;
                let clamped_end = block.phase == BlockPhase::Finished
                    && block.has_output
                    && block.end_col > 0
                    && end_pt == Some((0, 0));
                if !pushed_past {
                    block.last_end_row -= delta;
                    block.zero_sb_anchor_scroll = scrolled_total;
                }
                let zero_sb_evicted = pushed_past || clamped_end;

                let evicted = zero_sb_evicted
                    || match block.phase {
                        BlockPhase::Prompt => block.prompt_anchor.is_some() && prompt_pt.is_none(),
                        BlockPhase::Running => {
                            block.prompt_anchor.is_some()
                                && prompt_pt.is_none()
                                && block.output_anchor.is_some()
                                && output_pt.is_none()
                        }
                        BlockPhase::Finished => {
                            if block.has_output {
                                end_pt.is_none()
                                    || matches!((output_pt, end_pt), (Some((_, oy)), Some((_, ey))) if ey < oy)
                            } else if block.output_anchor.is_some() {
                                output_pt.is_none()
                            } else {
                                block.prompt_anchor.is_some() && prompt_pt.is_none()
                            }
                        }
                    };
                if evicted {
                    blocks_changed = true;
                    if block.folded {
                        fold_changed = true;
                    }
                    return false;
                }

                let prompt_lost = prompt_pt.is_none()
                    || (block.output_below_prompt
                        && matches!((prompt_pt, output_pt), (Some((_, 0)), Some((_, 0)))));
                if prompt_lost && block.folded {
                    block.folded = false;
                    blocks_changed = true;
                    fold_changed = true;
                }

                let is_zero = matches!(prompt_pt, Some((_, 0)));
                if is_zero {
                    at_zero_count += 1;
                    last_at_zero = prompt_at_zero.len();
                }
                prompt_at_zero.push(is_zero);
                true
            });

            if at_zero_count > 1 {
                // Detect (0, 0) clamping stacking when scrollback == 0 in a single O(B) pass:
                // if a newer block's prompt sits at row 0, any older finished block whose prompt
                // also clamped to row 0 was pushed off the top.
                let mut idx = 0usize;
                self.blocks.retain(|block| {
                    let cur = idx;
                    idx += 1;
                    if cur < last_at_zero
                        && prompt_at_zero[cur]
                        && block.phase == BlockPhase::Finished
                    {
                        blocks_changed = true;
                        if block.folded {
                            fold_changed = true;
                        }
                        false
                    } else {
                        true
                    }
                });
            }
        }

        while self.blocks.len() > MAX_COMMAND_BLOCKS {
            if let Some(old) = self.blocks.pop_front() {
                blocks_changed = true;
                if old.folded {
                    fold_changed = true;
                }
            }
        }
        self.scrollback_top_pin = if !zero_scrollback && !self.blocks.is_empty() {
            self.vt.track(0, 0)
        } else {
            None
        };

        if blocks_changed {
            self.refresh_active_block_tracking();
            self.bump_blocks_generation();
        }
        if fold_changed {
            self.fold_generation = self.fold_generation.wrapping_add(1);
            self.frame_rows.clear();
            self.folded_cache_key = None;
        }
        fold_changed
    }

    fn resolve_block_output_range(&self, block: &CommandBlock) -> Option<(i32, i32, Option<usize>)> {
        let physical_total_rows = self.total_rows();
        let res = block.resolve_anchors(physical_total_rows)?;
        let history = self.vt.history() as i32;
        match block.phase {
            BlockPhase::Prompt => None,
            BlockPhase::Running => {
                let cursor = self.cursor_point();
                let cursor_abs = (history + cursor.line).max(0) as usize;
                let has_out = self.running_block_has_output(block, &res, history as usize, cursor);
                if !has_out {
                    return None;
                }
                let end_abs = if cursor.col == 0 && cursor_abs > res.output_abs {
                    cursor_abs - 1
                } else {
                    cursor_abs
                };
                if res.command_end_alive && block.inline_output_col == Some(0) {
                    Some((
                        res.output_abs as i32 - history,
                        end_abs as i32 - history,
                        None,
                    ))
                } else if res.command_end_alive
                    && res.output_abs == res.command_end_abs
                    && end_abs == res.command_end_abs
                {
                    Some((
                        res.output_abs as i32 - history,
                        end_abs as i32 - history,
                        block.inline_output_col,
                    ))
                } else if res.first_hidden_abs > end_abs {
                    None
                } else {
                    Some((
                        res.first_hidden_abs as i32 - history,
                        end_abs as i32 - history,
                        None,
                    ))
                }
            }
            BlockPhase::Finished => {
                if !block.has_output {
                    return None;
                }
                let end_abs = self.extend_end_abs_across_wraps(res.end_abs);
                if res.command_end_alive && block.inline_output_col == Some(0) {
                    Some((
                        res.output_abs as i32 - history,
                        end_abs as i32 - history,
                        None,
                    ))
                } else if res.command_end_alive
                    && res.output_abs == res.command_end_abs
                    && end_abs == res.command_end_abs
                {
                    Some((
                        res.output_abs as i32 - history,
                        end_abs as i32 - history,
                        block.inline_output_col,
                    ))
                } else if res.first_hidden_abs > end_abs {
                    None
                } else {
                    Some((
                        res.first_hidden_abs as i32 - history,
                        end_abs as i32 - history,
                        None,
                    ))
                }
            }
        }
    }

    pub fn command_blocks(&self) -> Vec<CommandBlockView> {
        if self.is_alt_screen() {
            return Vec::new();
        }
        let physical_total_rows = self.total_rows();
        let history = self.vt.history();
        let fold_active = self.fold_projection_active();
        let projection = fold_active.then(|| self.fold_projection());
        let viewport_top = if let Some(proj) = &projection {
            proj.projected_history(self.rows)
                .saturating_sub(self.display_offset_with(Some(proj)))
        } else {
            history.saturating_sub(self.display_offset_with(None))
        };
        let now = self.now();
        let cursor = self.cursor_point();
        let cursor_abs = (history as i64 + cursor.line as i64).max(0) as usize;

        let mut out = Vec::with_capacity(self.blocks.len());
        for block in &self.blocks {
            let Some(res) = block.resolve_anchors(physical_total_rows) else {
                continue;
            };
            let (total_output_lines, hidden_output_lines, phys_end_abs, phys_output_abs) =
                match block.phase {
                    BlockPhase::Prompt => (0, 0, res.prompt_abs, res.prompt_abs),
                    BlockPhase::Running => {
                        let has_out = self.running_block_has_output(block, &res, history, cursor);
                        if !has_out {
                            (0, 0, res.output_abs, res.output_abs)
                        } else {
                            let eff_end = if cursor.col == 0 && cursor_abs > res.output_abs {
                                cursor_abs - 1
                            } else {
                                cursor_abs
                            };
                            if res.command_end_alive && block.inline_output_col == Some(0) {
                                let total = u32::try_from(eff_end.saturating_sub(res.output_abs) + 1)
                                    .unwrap_or(u32::MAX);
                                (total, 0, eff_end.max(res.output_abs), res.output_abs)
                            } else if res.command_end_alive
                                && res.output_abs == res.command_end_abs
                                && eff_end == res.command_end_abs
                            {
                                (1, 0, eff_end, res.output_abs)
                            } else if eff_end >= res.first_hidden_abs {
                                let total = u32::try_from(eff_end - res.first_hidden_abs + 1)
                                    .unwrap_or(u32::MAX);
                                (total, 0, eff_end, res.first_hidden_abs)
                            } else {
                                (0, 0, eff_end.max(res.output_abs), res.output_abs)
                            }
                        }
                    }
                    BlockPhase::Finished => {
                        if !block.has_output {
                            (0, 0, res.command_end_abs, res.command_end_abs)
                        } else {
                            let end_abs = self.extend_end_abs_across_wraps(res.end_abs);
                            let foldable = res.prompt_alive && res.first_hidden_abs <= end_abs;
                            if res.command_end_alive && block.inline_output_col == Some(0) {
                                let total =
                                    u32::try_from(end_abs.saturating_sub(res.output_abs) + 1)
                                        .unwrap_or(u32::MAX);
                                let hidden = if fold_active && block.folded && foldable {
                                    u32::try_from(end_abs.saturating_sub(res.first_hidden_abs) + 1)
                                        .unwrap_or(u32::MAX)
                                } else {
                                    0
                                };
                                (total, hidden, end_abs, res.output_abs)
                            } else if res.command_end_alive
                                && res.output_abs == res.command_end_abs
                                && end_abs == res.command_end_abs
                            {
                                (1, 0, end_abs, res.output_abs)
                            } else if end_abs >= res.first_hidden_abs {
                                let total = u32::try_from(end_abs - res.first_hidden_abs + 1)
                                    .unwrap_or(u32::MAX);
                                let hidden = if fold_active && block.folded && foldable {
                                    total
                                } else {
                                    0
                                };
                                (total, hidden, end_abs, res.first_hidden_abs)
                            } else {
                                (0, 0, end_abs, res.output_abs)
                            }
                        }
                    }
                };

            let map_row = |abs: usize| -> usize {
                projection
                    .as_ref()
                    .map_or(abs, |p| p.physical_to_projected(abs))
            };
            let prompt_abs_row = map_row(res.prompt_abs);
            let command_abs_row = map_row(res.command_end_abs);
            let output_abs_row = map_row(phys_output_abs);
            let end_abs_row = map_row(phys_end_abs);
            let viewport_prompt_row =
                i32::try_from(prompt_abs_row as i64 - viewport_top as i64).ok();
            let viewport_end_row = i32::try_from(end_abs_row as i64 - viewport_top as i64).ok();
            let duration_ms = match block.phase {
                BlockPhase::Prompt => None,
                BlockPhase::Running => block
                    .started_at
                    .map(|s| now.saturating_duration_since(s).as_millis() as u64),
                BlockPhase::Finished => block.duration_ms,
            };
            let is_folded = fold_active
                && block.folded
                && block.phase == BlockPhase::Finished
                && block.has_output
                && res.prompt_alive
                && res.first_hidden_abs <= self.extend_end_abs_across_wraps(res.end_abs);

            out.push(CommandBlockView {
                id: block.id,
                daemon_id: block.daemon_id,
                phase: block.phase,
                command: block.command_line.clone().unwrap_or_default(),
                exit_code: block.exit_code,
                duration_ms,
                folded: is_folded,
                total_output_lines,
                hidden_output_lines,
                prompt_abs_row,
                command_abs_row,
                output_abs_row,
                end_abs_row,
                viewport_prompt_row,
                viewport_end_row,
            });
        }
        out
    }

    fn apply_block_fold(&mut self, block_id: u64, folded: bool) -> Option<bool> {
        if self.is_alt_screen() || self.copy_mode.is_some() {
            return None;
        }
        let physical_total_rows = self.total_rows();
        let idx = self.blocks.iter().position(|b| b.id == block_id)?;
        let res = self.blocks[idx].resolve_anchors(physical_total_rows)?;
        let end_abs = self.extend_end_abs_across_wraps(res.end_abs);
        let foldable = self.blocks[idx].phase == BlockPhase::Finished
            && self.blocks[idx].has_output
            && res.prompt_alive
            && res.first_hidden_abs <= end_abs;
        if !foldable {
            return None;
        }
        if self.blocks[idx].folded == folded {
            return Some(folded);
        }

        // Capture current physical viewport anchor before mutating fold state.
        let was_active = self.fold_projection_active();
        let phys_top = if was_active {
            let raw_off = self.folded_display_offset.unwrap_or(0);
            if raw_off == 0 {
                None
            } else {
                let old_proj = self.fold_projection();
                let old_proj_hist = old_proj.projected_history(self.rows);
                let cur_off = raw_off.min(old_proj_hist);
                let old_proj_top = old_proj_hist.saturating_sub(cur_off);
                Some(match old_proj.row_at(old_proj_top) {
                    ProjectedRow::Physical(p) => p,
                    ProjectedRow::Summary {
                        physical_first_hidden,
                        ..
                    } => physical_first_hidden,
                    ProjectedRow::Blank => self.vt.history(),
                })
            }
        } else {
            let cur_off = self.vt_display_offset();
            (cur_off > 0).then(|| self.vt.history().saturating_sub(cur_off))
        };
        let was_at_bottom = phys_top.is_none();
        let phys_top = phys_top.unwrap_or_else(|| self.vt.history());

        self.blocks[idx].folded = folded;
        self.fold_generation = self.fold_generation.wrapping_add(1);
        self.bump_blocks_generation();
        self.frame_rows.clear();
        self.folded_cache_key = None;
        self.generation += 1;

        if self.fold_projection_active() {
            let new_proj = self.fold_projection();
            let new_proj_hist = new_proj.projected_history(self.rows);
            self.folded_display_offset = Some(if was_at_bottom {
                0
            } else {
                let new_proj_top = new_proj.physical_to_projected(phys_top);
                new_proj_hist.saturating_sub(new_proj_top).min(new_proj_hist)
            });
        } else {
            self.folded_display_offset = None;
            if was_at_bottom {
                self.vt.scroll_bottom();
            } else {
                let vt_offset = self.vt.history().saturating_sub(phys_top);
                self.set_vt_display_offset(vt_offset as i64);
            }
        }
        self.sync_flow_layout_generation();
        Some(folded)
    }

    pub fn toggle_block_fold(&mut self, block_id: u64) -> Option<bool> {
        if self.is_alt_screen() || self.copy_mode.is_some() {
            return None;
        }
        let current = self.blocks.iter().find(|b| b.id == block_id)?.folded;
        self.apply_block_fold(block_id, !current)
    }

    pub fn set_block_folded(&mut self, block_id: u64, folded: bool) -> bool {
        if self.is_alt_screen() || self.copy_mode.is_some() {
            return false;
        }
        let Some(current) = self.blocks.iter().find(|b| b.id == block_id).map(|b| b.folded) else {
            return false;
        };
        if current == folded {
            return false;
        }
        self.apply_block_fold(block_id, folded).is_some()
    }

    fn unfold_blocks_overlapping(&mut self, start_line: i32, end_line: i32) {
        if !self.fold_projection_active() {
            return;
        }
        let proj = self.fold_projection();
        let ids = proj.blocks_overlapping_lines(start_line, end_line, self.vt.history());
        for id in ids {
            let _ = self.apply_block_fold(id, false);
        }
    }

    #[cfg(test)]
    fn extract_row_plain(&self, line: i32, start_col: usize) -> (String, bool) {
        let Some(r0) = self.row_ref(line) else {
            return (String::new(), false);
        };
        let mut styles = PageStyleCache::new();
        self.extract_row_plain_at(&r0, start_col, &mut styles)
    }

    fn extract_row_plain_at(
        &self,
        r0: &GridRef,
        start_col: usize,
        styles: &mut PageStyleCache<PlainStyleInfo>,
    ) -> (String, bool) {
        styles.reset_if_page_changed(r0.node);
        let wrapped = vt::row_wrapped(r0);
        let mut text = String::new();
        let mut first_hidden_start: Option<usize> = None;
        let mut last_non_blank_len = 0usize;
        let mut last_raw = None;
        for x in start_col..self.cols {
            let r = GridRef { x: x as u16, ..*r0 };
            let c = match vt::raw_cell(&r) {
                Some(raw) => match last_raw {
                    Some((prev, decoded)) if prev == raw => decoded,
                    _ => {
                        let decoded = vt::decode_plain_cell(raw);
                        last_raw = Some((raw, decoded));
                        decoded
                    }
                },
                None => vt::PlainCell::default(),
            };
            if c.wide == vt::SPACER_TAIL || c.wide == vt::SPACER_HEAD {
                continue;
            }
            let style_info = if c.has_styling {
                styles.get_or_insert_with(c.style_id, || PlainStyleInfo::from_style(&vt::style(&r)))
            } else {
                PlainStyleInfo::default()
            };
            let keeps_trailing = style_info.keeps_trailing_space
                || c.tag == vt::TAG_BG_PALETTE
                || c.tag == vt::TAG_BG_RGB;
            let raw_ch = if style_info.hidden {
                first_hidden_start.get_or_insert(text.len());
                text.push_str(if c.wide == vt::WIDE { "  " } else { " " });
                if c.codepoint == 0 {
                    ' '
                } else {
                    char::from_u32(c.codepoint).unwrap_or(' ')
                }
            } else if c.tag == vt::TAG_GRAPHEME {
                vt::push_graphemes(&r, c.codepoint, &mut text)
            } else {
                let ch = if c.codepoint == 0 {
                    ' '
                } else {
                    char::from_u32(c.codepoint).unwrap_or(' ')
                };
                text.push(ch);
                ch
            };
            if raw_ch != ' ' || keeps_trailing {
                last_non_blank_len = text.len();
            }
        }
        if !wrapped {
            text.truncate(last_non_blank_len);
            let blanked = first_hidden_start.is_some_and(|pos| pos < last_non_blank_len);
            if blanked {
                let kept = text.trim_end_matches(' ').len();
                text.truncate(kept);
            }
        }
        (text, wrapped)
    }

    /// Returns a concealed-blanked lens snapshot for a specific finished block, preserving
    /// visible OSC 8 hyperlink spans (never over `A_HIDDEN` cells).
    pub fn capture_block_lens_snapshot(&self, block_id: u64) -> Option<CommandLensSnapshot> {
        if self.is_alt_screen() {
            return None;
        }
        let block = self.blocks.iter().find(|b| b.id == block_id)?;
        if block.phase != BlockPhase::Finished || block.used_alt_screen {
            return None;
        }
        let lines = self.block_lens_lines(block_id, MAX_BLOCK_EXTRACT_BYTES)?;
        Some(CommandLensSnapshot {
            block_id: block.id,
            command_line: block
                .lens_command_line
                .clone()
                .or_else(|| block.command_line.clone()),
            exit_code: block.exit_code,
            lines,
        })
    }

    /// Extracts logical lines with visible OSC 8 hyperlink spans (blanking and unlinking `A_HIDDEN`
    /// cells) and unoverwritten tab field boundaries for a command block, maintaining character
    /// offsets across soft wraps and bounding hyperlink metadata bytes per snapshot.
    pub fn block_lens_lines(&self, block_id: u64, max_bytes: usize) -> Option<Vec<BlockLensLine>> {
        if self.is_alt_screen() {
            return None;
        }
        let block = self.blocks.iter().find(|b| b.id == block_id)?;
        let Some((start_line, end_line, inline_start_col)) = self.resolve_block_output_range(block)
        else {
            return Some(Vec::new());
        };
        let capped_max = if max_bytes == 0 {
            MAX_BLOCK_EXTRACT_BYTES
        } else {
            max_bytes.min(MAX_BLOCK_EXTRACT_BYTES)
        };
        const MAX_LINKS_PER_LINE: usize = 64;
        const MAX_LENS_LINKS_BYTES: usize = 128 * 1024;
        const MAX_LENS_LINK_SPANS: usize = 1024;
        #[derive(Clone, Copy)]
        struct WrappedTabStart {
            start_col: usize,
            end_row: i32,
            end_col: usize,
            width: usize,
        }
        struct PendingWrappedTab {
            start_char: usize,
            end_row: i32,
            end_col: usize,
            expected_cells: usize,
            seen_cells: usize,
        }
        let history = self.vt.history() as i32;
        let mut tab_map: std::collections::BTreeMap<i32, Vec<(usize, usize)>> =
            std::collections::BTreeMap::new();
        let mut wrapped_tab_starts: std::collections::BTreeMap<i32, Vec<WrappedTabStart>> =
            std::collections::BTreeMap::new();
        let mut invalid_tab_rows: std::collections::BTreeSet<i32> =
            std::collections::BTreeSet::new();
        for span in &block.tab_spans {
            match (span.start.screen_point(), span.last.screen_point()) {
                (Some((sx, sy)), Some((lx, ly))) => {
                    let s_row = sy as i32 - history;
                    let l_row = ly as i32 - history;
                    let sx_u = usize::from(sx);
                    let lx_u = usize::from(lx);
                    if s_row == l_row {
                        if lx_u >= sx_u && (lx_u - sx_u + 1) == span.width {
                            tab_map.entry(s_row).or_default().push((sx_u, lx_u + 1));
                        } else {
                            invalid_tab_rows.insert(s_row);
                        }
                    } else if s_row < l_row
                        && span.width > 0
                        && (l_row - s_row) as usize <= span.width
                    {
                        wrapped_tab_starts.entry(s_row).or_default().push(
                            WrappedTabStart {
                                start_col: sx_u,
                                end_row: l_row,
                                end_col: lx_u,
                                width: span.width,
                            },
                        );
                    } else {
                        invalid_tab_rows.insert(s_row);
                        invalid_tab_rows.insert(l_row);
                    }
                }
                (Some((_, sy)), None) => {
                    invalid_tab_rows.insert(sy as i32 - history);
                }
                (None, Some((_, ly))) => {
                    invalid_tab_rows.insert(ly as i32 - history);
                }
                (None, None) => {}
            }
        }
        let batch_rows = i64::try_from(capped_max.clamp(16, 256)).unwrap_or(256);
        let mut plain_styles = PageStyleCache::new();
        let mut lines: Vec<BlockLensLine> = Vec::new();
        let mut current = BlockLensLine::default();
        let mut current_tabs: Vec<(usize, usize)> = Vec::new();
        let mut pending_wrapped_tabs: Vec<PendingWrappedTab> = Vec::new();
        let mut current_tabs_invalid = false;
        let mut bytes_used = 0usize;
        let mut link_bytes_left = MAX_LENS_LINKS_BYTES;
        let mut link_spans_left = MAX_LENS_LINK_SPANS;
        let mut first_row = true;
        let mut batch_start = i64::from(start_line);
        let end_i64 = i64::from(end_line);
        let finalize_tabs = |line: &mut BlockLensLine,
                             tabs: &mut Vec<(usize, usize)>,
                             pending: &mut Vec<PendingWrappedTab>,
                             invalid: &mut bool| {
            if !pending.is_empty() {
                *invalid = true;
                pending.clear();
            }
            if !*invalid && !tabs.is_empty() {
                tabs.sort_unstable();
                tabs.dedup();
                line.tab_fields = split_tab_fields(&line.text, tabs);
            }
            tabs.clear();
            *invalid = false;
        };
        let validate_cell_range = |tt: &[(usize, usize, bool)],
                                   ts: usize,
                                   te: usize,
                                   start_col: usize|
         -> Option<(usize, usize)> {
            if ts < start_col || te <= ts {
                return None;
            }
            let expected = te - ts;
            let mut count = 0usize;
            let mut s_char = None;
            for &(cell_x, cell_c, ok) in tt {
                if cell_x >= ts && cell_x < te {
                    if s_char.is_none() {
                        s_char = Some(cell_c);
                    }
                    if !ok {
                        return None;
                    }
                    count += 1;
                }
            }
            (count == expected).then_some((s_char?, expected))
        };
        'outer: while batch_start <= end_i64 {
            let batch_end = (batch_start + batch_rows - 1).min(end_i64);
            let batch_refs = self.line_refs(batch_start as i32, batch_end as i32);
            for (offset, line_i64) in (batch_start..=batch_end).enumerate() {
                let line = line_i64 as i32;
                let col0 = if first_row {
                    first_row = false;
                    inline_start_col.unwrap_or(0)
                } else {
                    0
                };
                if invalid_tab_rows.contains(&line) {
                    current_tabs_invalid = true;
                }
                let row_single_tabs = tab_map.get(&line).map_or(&[][..], Vec::as_slice);
                let row_wrapped_starts = wrapped_tab_starts
                    .get(&line)
                    .map_or(&[][..], Vec::as_slice);
                let need_raw_tab_cells =
                    !pending_wrapped_tabs.is_empty() || !row_wrapped_starts.is_empty();
                let mut combined_tab_ranges: Vec<(usize, usize)> = Vec::new();
                let row_tab_spans: &[(usize, usize)] = if need_raw_tab_cells {
                    combined_tab_ranges.extend_from_slice(row_single_tabs);
                    for p in &pending_wrapped_tabs {
                        let end_excl = if line < p.end_row {
                            self.cols
                        } else {
                            p.end_col.saturating_add(1).min(self.cols)
                        };
                        if end_excl > 0 {
                            combined_tab_ranges.push((0, end_excl));
                        }
                    }
                    for w in row_wrapped_starts {
                        if w.start_col < self.cols {
                            combined_tab_ranges.push((w.start_col, self.cols));
                        }
                    }
                    &combined_tab_ranges
                } else {
                    row_single_tabs
                };
                let r0 = batch_refs
                    .as_ref()
                    .and_then(|refs| refs.get(offset))
                    .copied()
                    .or_else(|| self.row_ref(line));
                let (row_text, row_links, row_tabs, had_invalid_tab, wrapped, raw_track_tabs) =
                    match r0 {
                        Some(r0) => self.extract_row_lens_at(
                            &r0,
                            col0,
                            &mut plain_styles,
                            row_single_tabs,
                            need_raw_tab_cells && !row_tab_spans.is_empty(),
                            &mut link_bytes_left,
                            &mut link_spans_left,
                        ),
                        None => (
                            String::new(),
                            Vec::new(),
                            Vec::new(),
                            !row_tab_spans.is_empty(),
                            false,
                            None,
                        ),
                    };
                if had_invalid_tab {
                    current_tabs_invalid = true;
                }
                let remaining = capped_max.saturating_sub(bytes_used);
                if row_text.len() > remaining {
                    let prefix = truncate_utf8(&row_text, remaining);
                    let offset_chars = current.text.chars().count();
                    let prefix_chars = prefix.chars().count();
                    current.text.push_str(prefix);
                    for mut lnk in row_links {
                        if lnk.start_col >= prefix_chars || current.links.len() >= MAX_LINKS_PER_LINE
                        {
                            continue;
                        }
                        lnk.end_col = lnk.end_col.min(prefix_chars);
                        lnk.start_col += offset_chars;
                        lnk.end_col += offset_chars;
                        current.links.push(lnk);
                    }
                    for (s, e) in row_tabs {
                        if e <= prefix_chars {
                            current_tabs.push((s + offset_chars, e + offset_chars));
                        } else {
                            current_tabs_invalid = true;
                        }
                    }
                    if need_raw_tab_cells || wrapped {
                        current_tabs_invalid = true;
                    }
                    finalize_tabs(
                        &mut current,
                        &mut current_tabs,
                        &mut pending_wrapped_tabs,
                        &mut current_tabs_invalid,
                    );
                    lines.push(std::mem::take(&mut current));
                    break 'outer;
                }
                let offset_chars = current.text.chars().count();
                let row_chars = row_text.chars().count();
                bytes_used += row_text.len();
                current.text.push_str(&row_text);
                for mut lnk in row_links {
                    if current.links.len() >= MAX_LINKS_PER_LINE {
                        break;
                    }
                    lnk.start_col += offset_chars;
                    lnk.end_col += offset_chars;
                    if let Some(prev) = current.links.last_mut()
                        && prev.url == lnk.url
                        && prev.end_col == lnk.start_col
                    {
                        prev.end_col = lnk.end_col;
                    } else {
                        current.links.push(lnk);
                    }
                }
                for (s, e) in row_tabs {
                    current_tabs.push((s + offset_chars, e + offset_chars));
                }
                if need_raw_tab_cells {
                    let tt = raw_track_tabs.as_deref().unwrap_or(&[]);
                    let mut still_pending = Vec::new();
                    for mut p in pending_wrapped_tabs.drain(..) {
                        if line < p.end_row {
                            if wrapped
                                && let Some((_, count)) =
                                    validate_cell_range(tt, 0, self.cols, col0)
                            {
                                p.seen_cells = p.seen_cells.saturating_add(count);
                                if p.seen_cells <= p.expected_cells {
                                    still_pending.push(p);
                                } else {
                                    current_tabs_invalid = true;
                                }
                            } else {
                                current_tabs_invalid = true;
                            }
                        } else if line == p.end_row {
                            let end_excl = p.end_col.saturating_add(1);
                            if let Some((sc, count)) = validate_cell_range(tt, 0, end_excl, col0)
                                && p.seen_cells.saturating_add(count) == p.expected_cells
                                && sc + count <= row_chars
                            {
                                current_tabs
                                    .push((p.start_char, p.start_char + p.expected_cells));
                            } else {
                                current_tabs_invalid = true;
                            }
                        } else {
                            current_tabs_invalid = true;
                        }
                    }
                    pending_wrapped_tabs = still_pending;
                    for w in row_wrapped_starts {
                        if wrapped
                            && w.end_row > line
                            && w.end_col < self.cols
                            && let Some((sc, count)) =
                                validate_cell_range(tt, w.start_col, self.cols, col0)
                            && count <= w.width
                        {
                            pending_wrapped_tabs.push(PendingWrappedTab {
                                start_char: offset_chars + sc,
                                end_row: w.end_row,
                                end_col: w.end_col,
                                expected_cells: w.width,
                                seen_cells: count,
                            });
                        } else {
                            current_tabs_invalid = true;
                        }
                    }
                }
                if !wrapped {
                    finalize_tabs(
                        &mut current,
                        &mut current_tabs,
                        &mut pending_wrapped_tabs,
                        &mut current_tabs_invalid,
                    );
                    lines.push(std::mem::take(&mut current));
                    bytes_used = bytes_used.saturating_add(1);
                    if bytes_used >= capped_max {
                        break 'outer;
                    }
                }
            }
            batch_start = batch_end + 1;
        }
        if !current.text.is_empty() {
            finalize_tabs(
                &mut current,
                &mut current_tabs,
                &mut pending_wrapped_tabs,
                &mut current_tabs_invalid,
            );
            lines.push(current);
        }
        while lines.last().is_some_and(|l| l.text.trim().is_empty()) {
            lines.pop();
        }
        Some(lines)
    }

    #[allow(clippy::type_complexity, clippy::too_many_arguments)]
    fn extract_row_lens_at(
        &self,
        r0: &GridRef,
        start_col: usize,
        styles: &mut PageStyleCache<PlainStyleInfo>,
        row_tab_spans: &[(usize, usize)],
        return_raw_tab_cells: bool,
        link_bytes_left: &mut usize,
        link_spans_left: &mut usize,
    ) -> (
        String,
        Vec<BlockLensLink>,
        Vec<(usize, usize)>,
        bool,
        bool,
        Option<Vec<(usize, usize, bool)>>,
    ) {
        let links_enabled =
            vt::row_has_hyperlink(r0) && *link_bytes_left > 0 && *link_spans_left > 0;
        let track_tab_cells = !row_tab_spans.is_empty() || return_raw_tab_cells;
        if !links_enabled && !track_tab_cells {
            let (text, wrapped) = self.extract_row_plain_at(r0, start_col, styles);
            return (text, Vec::new(), Vec::new(), false, wrapped, None);
        }
        const MAX_LINKS_PER_LINE: usize = 64;
        const LINK_SPAN_OVERHEAD: usize = 32;
        styles.reset_if_page_changed(r0.node);
        let wrapped = vt::row_wrapped(r0);
        let mut text = String::new();
        let mut char_col = 0usize;
        let mut first_hidden_start: Option<usize> = None;
        let mut last_non_blank_len = 0usize;
        let mut links: Vec<BlockLensLink> = Vec::new();
        let mut active_link: Option<(String, usize)> = None;
        let mut track_tabs: Option<Vec<(usize, usize, bool)>> = track_tab_cells
            .then(|| Vec::with_capacity(self.cols.saturating_sub(start_col)));

        let close_link = |active: &mut Option<(String, usize)>,
                          end_col: usize,
                          out: &mut Vec<BlockLensLink>,
                          bytes_left: &mut usize,
                          spans_left: &mut usize| {
            if let Some((url, start)) = active.take()
                && end_col > start
                && out.len() < MAX_LINKS_PER_LINE
                && *spans_left > 0
            {
                let cost = url.len().saturating_add(LINK_SPAN_OVERHEAD);
                if cost <= *bytes_left {
                    *bytes_left -= cost;
                    *spans_left -= 1;
                    out.push(BlockLensLink {
                        url,
                        start_col: start,
                        end_col,
                    });
                } else {
                    *bytes_left = 0;
                }
            }
        };

        for x in start_col..self.cols {
            let r = GridRef { x: x as u16, ..*r0 };
            let c = vt::cell(&r);
            if c.wide == vt::SPACER_TAIL || c.wide == vt::SPACER_HEAD {
                continue;
            }
            let style_info = if c.has_styling {
                styles.get_or_insert_with(c.style_id, || PlainStyleInfo::from_style(&vt::style(&r)))
            } else {
                PlainStyleInfo::default()
            };
            let keeps_trailing = style_info.keeps_trailing_space
                || c.tag == vt::TAG_BG_PALETTE
                || c.tag == vt::TAG_BG_RGB;
            let cell_start_col = char_col;
            let cell_link = if links_enabled
                && *link_bytes_left > 0
                && *link_spans_left > 0
                && !style_info.hidden
                && c.has_hyperlink
            {
                vt::hyperlink(&r)
            } else {
                None
            };
            match (active_link.as_ref().map(|(u, _)| u.as_str()), cell_link.as_deref()) {
                (Some(prev), Some(next)) if prev == next => {}
                (Some(_), Some(next)) => {
                    close_link(
                        &mut active_link,
                        cell_start_col,
                        &mut links,
                        link_bytes_left,
                        link_spans_left,
                    );
                    if *link_bytes_left > 0 && *link_spans_left > 0 {
                        active_link = Some((next.to_owned(), cell_start_col));
                    }
                }
                (Some(_), None) => {
                    close_link(
                        &mut active_link,
                        cell_start_col,
                        &mut links,
                        link_bytes_left,
                        link_spans_left,
                    );
                }
                (None, Some(next)) => {
                    active_link = Some((next.to_owned(), cell_start_col));
                }
                (None, None) => {}
            }
            let raw_ch = if style_info.hidden {
                first_hidden_start.get_or_insert(text.len());
                let pad = if c.wide == vt::WIDE { "  " } else { " " };
                text.push_str(pad);
                char_col += pad.len();
                if c.codepoint == 0 {
                    ' '
                } else {
                    char::from_u32(c.codepoint).unwrap_or(' ')
                }
            } else if c.tag == vt::TAG_GRAPHEME {
                let before = text.len();
                let ch = vt::push_graphemes(&r, c.codepoint, &mut text);
                char_col += text[before..].chars().count();
                ch
            } else {
                let ch = if c.codepoint == 0 {
                    ' '
                } else {
                    char::from_u32(c.codepoint).unwrap_or(' ')
                };
                text.push(ch);
                char_col += 1;
                ch
            };
            if let Some(ref mut tt) = track_tabs {
                let is_unhidden_blank = !style_info.hidden
                    && (c.codepoint == 0 || c.codepoint == b' ' as u32)
                    && c.tag != vt::TAG_GRAPHEME
                    && c.wide != vt::WIDE;
                tt.push((x, cell_start_col, is_unhidden_blank));
            }
            if raw_ch != ' ' || keeps_trailing {
                last_non_blank_len = text.len();
            }
        }
        close_link(
            &mut active_link,
            char_col,
            &mut links,
            link_bytes_left,
            link_spans_left,
        );
        if !wrapped {
            text.truncate(last_non_blank_len);
            let blanked = first_hidden_start.is_some_and(|pos| pos < last_non_blank_len);
            if blanked {
                let kept = text.trim_end_matches(' ').len();
                text.truncate(kept);
            }
            let max_chars = text.chars().count();
            links.retain(|l| l.start_col < max_chars);
            for l in &mut links {
                l.end_col = l.end_col.min(max_chars);
            }
        }
        let max_chars = text.chars().count();
        let mut accepted_tabs = Vec::new();
        let mut had_invalid_tab = false;
        if let Some(ref tt) = track_tabs {
            for &(ts, te) in row_tab_spans {
                if ts < start_col || te <= ts {
                    had_invalid_tab = true;
                    continue;
                }
                let expected = te - ts;
                let mut count = 0usize;
                let mut all_ok = true;
                let mut s_char = None;
                for &(cell_x, cell_c, ok) in tt {
                    if cell_x >= ts && cell_x < te {
                        if s_char.is_none() {
                            s_char = Some(cell_c);
                        }
                        if !ok {
                            all_ok = false;
                            break;
                        }
                        count += 1;
                    }
                }
                if all_ok && count == expected && let Some(sc) = s_char {
                    let ec = sc + expected;
                    if ec <= max_chars {
                        accepted_tabs.push((sc, ec));
                    } else {
                        had_invalid_tab = true;
                    }
                } else {
                    had_invalid_tab = true;
                }
            }
        }
        let raw_out = if return_raw_tab_cells {
            track_tabs
        } else {
            None
        };
        (text, links, accepted_tabs, had_invalid_tab, wrapped, raw_out)
    }

    /// Returns `(block_id, command_line, exit_code, concealed_blanked_output)` for the most
    /// recently finished command block in O(1) lookup, or `None` on alt-screen / when absent.
    pub fn last_finished_block_snapshot(
        &self,
        max_bytes: usize,
    ) -> Option<(u64, Option<String>, Option<i32>, String)> {
        if self.is_alt_screen() {
            return None;
        }
        let block = self
            .blocks
            .iter()
            .rev()
            .find(|b| b.phase == BlockPhase::Finished)?;
        if block.used_alt_screen {
            return None;
        }
        let id = block.id;
        let cmd = block.command_line.clone();
        let exit_code = block.exit_code;
        let output = self.block_output_text(id, max_bytes)?;
        Some((id, cmd, exit_code, output))
    }

    pub fn block_output_text(&self, block_id: u64, max_bytes: usize) -> Option<String> {
        if self.is_alt_screen() {
            return None;
        }
        let block = self.blocks.iter().find(|b| b.id == block_id)?;
        let Some((start_line, end_line, inline_start_col)) = self.resolve_block_output_range(block)
        else {
            return Some(String::new());
        };
        let capped_max = if max_bytes == 0 {
            MAX_BLOCK_EXTRACT_BYTES
        } else {
            max_bytes.min(MAX_BLOCK_EXTRACT_BYTES)
        };
        let batch_rows = i64::try_from(capped_max.clamp(16, 256)).unwrap_or(256);
        let mut plain_styles = PageStyleCache::new();
        let mut out = String::new();
        let mut pending_newline = false;
        let mut first_row = true;
        let mut batch_start = i64::from(start_line);
        let end_i64 = i64::from(end_line);
        'outer: while batch_start <= end_i64 {
            let batch_end = (batch_start + batch_rows - 1).min(end_i64);
            let batch_refs = self.line_refs(batch_start as i32, batch_end as i32);
            for (offset, line_i64) in (batch_start..=batch_end).enumerate() {
                let line = line_i64 as i32;
                let col0 = if first_row {
                    first_row = false;
                    inline_start_col.unwrap_or(0)
                } else {
                    0
                };
                let r0 = batch_refs
                    .as_ref()
                    .and_then(|refs| refs.get(offset))
                    .copied()
                    .or_else(|| self.row_ref(line));
                let (row_text, wrapped) = match r0 {
                    Some(r0) => self.extract_row_plain_at(&r0, col0, &mut plain_styles),
                    None => (String::new(), false),
                };
                if pending_newline {
                    if out.len() >= capped_max {
                        break 'outer;
                    }
                    out.push('\n');
                }
                let remaining = capped_max.saturating_sub(out.len());
                if row_text.len() > remaining {
                    out.push_str(truncate_utf8(&row_text, remaining));
                    break 'outer;
                }
                out.push_str(&row_text);
                if out.len() >= capped_max {
                    break 'outer;
                }
                pending_newline = !wrapped;
            }
            batch_start = batch_end + 1;
        }
        while let Some(last_nl) = out.rfind('\n') {
            if out[last_nl + 1..].trim().is_empty() {
                out.truncate(last_nl);
            } else {
                break;
            }
        }
        if out.trim().is_empty() {
            out.clear();
        }
        Some(out)
    }

    pub fn block_failure_context(&self, block_id: u64) -> Option<BlockFailureContext> {
        if self.is_alt_screen() {
            return None;
        }
        let block = self.blocks.iter().find(|b| b.id == block_id)?;
        let command = sanitize_command_line(block.command_line.as_deref().unwrap_or(""));
        let now = self.now();
        let duration_ms = match block.phase {
            BlockPhase::Prompt => None,
            BlockPhase::Running => block
                .started_at
                .map(|s| now.saturating_duration_since(s).as_millis() as u64),
            BlockPhase::Finished => block.duration_ms,
        };
        let pwd = self.vt.pwd();
        let cwd = if pwd.starts_with("file:") {
            crate::osc::parse_file_url(&pwd)
        } else {
            (!pwd.is_empty()).then_some(pwd)
        }
        .map(|s| sanitize_single_line(&s))
        .filter(|s| !s.is_empty());

        let (output_tail, truncated) = match self.resolve_block_output_range(block) {
            None => (String::new(), false),
            Some((start_line, end_line, inline_start_col)) => {
                let scan_start =
                    (end_line + 1 - MAX_FAILURE_CONTEXT_LINES as i32).max(start_line);
                let line_truncated = scan_start > start_line;
                let batch_refs = self.line_refs(scan_start, end_line);
                let mut plain_styles = PageStyleCache::new();
                let mut raw_tail = String::new();
                let mut pending_newline = false;
                for (idx, line) in (scan_start..=end_line).enumerate() {
                    let col0 = if idx == 0 && !line_truncated {
                        inline_start_col.unwrap_or(0)
                    } else {
                        0
                    };
                    let r0 = batch_refs
                        .as_ref()
                        .and_then(|refs| refs.get(idx))
                        .copied()
                        .or_else(|| self.row_ref(line));
                    let (row_text, wrapped) = match r0 {
                        Some(r0) => self.extract_row_plain_at(&r0, col0, &mut plain_styles),
                        None => (String::new(), false),
                    };
                    let clean_row = sanitize_failure_text(&row_text);
                    if pending_newline {
                        raw_tail.push('\n');
                    }
                    raw_tail.push_str(&clean_row);
                    pending_newline = !wrapped;
                }
                while let Some(last_nl) = raw_tail.rfind('\n') {
                    if raw_tail[last_nl + 1..].trim().is_empty() {
                        raw_tail.truncate(last_nl);
                    } else {
                        break;
                    }
                }
                if raw_tail.trim().is_empty() {
                    raw_tail.clear();
                }
                let byte_capped = raw_tail.len() > MAX_FAILURE_CONTEXT_BYTES;
                let tail = if byte_capped {
                    truncate_utf8_tail(&raw_tail, MAX_FAILURE_CONTEXT_BYTES).to_owned()
                } else {
                    raw_tail
                };
                (tail, line_truncated || byte_capped)
            }
        };

        Some(BlockFailureContext {
            id: block.id,
            command,
            exit_code: block.exit_code,
            duration_ms,
            cwd,
            output_tail,
            truncated,
        })
    }

    /// Parses private OSC 7502 scroll hints:
    /// `scroll;<top>;<bottom>;<left>;<right>;<delta>[;<flags>]`
    fn handle_osc7502(&mut self, rest: &[u8]) {
        const MAX_OSC_7502: usize = 256;
        if rest.len() > MAX_OSC_7502 {
            return;
        }
        let Ok(text) = std::str::from_utf8(rest) else {
            return;
        };
        let mut parts = text.split(';');
        if parts.next() != Some("scroll") {
            return;
        }
        let (Some(top), Some(bottom), Some(left), Some(right), Some(delta)) = (
            parts.next().and_then(|s| s.parse::<u16>().ok()),
            parts.next().and_then(|s| s.parse::<u16>().ok()),
            parts.next().and_then(|s| s.parse::<u16>().ok()),
            parts.next().and_then(|s| s.parse::<u16>().ok()),
            parts.next().and_then(|s| s.parse::<i16>().ok()),
        ) else {
            return;
        };
        if delta == 0 {
            return;
        }
        let max_cols = self.size.cols.max(2);
        let max_rows = self.size.rows.max(1);
        let top = top.min(max_rows);
        let bottom = bottom.min(max_rows);
        let left = left.min(max_cols);
        let right = right.min(max_cols);
        if top >= bottom || left >= right {
            return;
        }
        self.scroll_hint_seq = self.scroll_hint_seq.wrapping_add(1).max(1);
        self.scroll_hint = Some(ScrollHint {
            seq: self.scroll_hint_seq,
            top,
            bottom,
            left,
            right,
            delta,
        });
    }

    fn program_status_changed(&mut self) {
        self.events
            .push(TermEvent::ProgramStatus(self.programs.records()));
    }

    /// What programs reported about themselves (OSC 7501), least recently updated first.
    pub fn program_status(&self) -> Vec<proto::ProgramRecord> {
        self.programs.records()
    }

    /// The records as reported, for [`Terminal::restore_program_status`] in another terminal.
    pub fn program_status_handoff(&self) -> Vec<proto::ProgramRecord> {
        self.programs.stored().to_vec()
    }

    pub fn restore_program_status(&mut self, records: Vec<proto::ProgramRecord>) {
        self.programs.restore(records);
    }

    /// The process attached to the terminal exited: what it was doing is over. Returns
    /// whether the records changed.
    pub fn program_exited(&mut self) -> bool {
        self.programs.process_exited()
    }

    /// The shell has the terminal back from a program it started, and no prompt mark said so
    /// (a shell without integration): what the program reported is over. Returns whether the
    /// records changed.
    pub fn foreground_returned(&mut self) -> bool {
        self.programs.prompt_started()
    }

    /// The user came back to the terminal: reported results are no longer news. Returns
    /// whether the records changed.
    pub fn acknowledge_program_status(&mut self) -> bool {
        self.programs.acknowledge()
    }

    /// `OSC 52 ; selection ; ?`: paste, as the config allows.
    fn handle_osc52(&mut self, rest: &[u8]) {
        let Some(split) = rest.iter().position(|&b| b == b';') else {
            return;
        };
        let (sel, data) = (&rest[..split], &rest[split + 1..]);
        let sel = sel.first().copied().unwrap_or(b'c');
        if !matches!(sel, b'c' | b'p' | b's') {
            return;
        }
        // Writes are libghostty-vt's (see `collect_events`).
        if data == b"?" && matches!(self.cfg.osc52, Osc52Mode::Paste | Osc52Mode::CopyPaste) {
            self.clipboard_load = Some(sel as char);
            self.events.push(TermEvent::ClipboardLoad);
        }
    }

    /// The shell's `$PATH`, when its integration reported it.
    pub fn shell_path(&self) -> Option<&str> {
        self.shell_path.as_deref()
    }

    /// Accept `$PATH` reports carrying `token` (see `OscEvent::ShellPath`).
    pub fn set_shell_token(&mut self, token: Option<String>) {
        self.shell_token = token;
    }

    /// See [`StreamFilter::osc_7577_discard`]: for an in-place upgrade.
    pub fn osc_7577_discard(&self) -> u8 {
        self.filter.osc_7577_discard()
    }

    /// See [`StreamFilter::restore_osc_7577_discard`]: after the replay, before new output.
    pub fn restore_osc_7577_discard(&mut self, state: u8) {
        self.filter.restore_osc_7577_discard(state);
    }

    pub fn shell_token(&self) -> Option<&str> {
        self.shell_token.as_deref()
    }

    /// Restores a `$PATH` reported before (an in-place upgrade).
    pub fn set_shell_path(&mut self, path: Option<String>) {
        self.shell_path = path.map(|p| absolute_path_entries(&p));
    }

    /// The command line being typed: text from the prompt's input start (OSC 133;B) to the
    /// cursor, across wrapped lines. None when not at a prompt with shell integration.
    pub fn input_line(&self) -> Option<String> {
        let cursor = self.cursor_point();
        let (x, y) = self.input_start.as_ref()?.screen_point()?;
        let start = Point::new(
            y as i32 - self.vt.history() as i32,
            (x as usize).min(self.cols - 1),
        );
        if start > cursor || cursor.line - start.line > 8 {
            return None;
        }
        Some(text_between(&mut Rows::new(self), start, cursor, true))
    }

    /// Remember where the prompt's input starts (it follows the text as it scrolls and
    /// reflows).
    fn mark_prompt(&mut self) {
        self.input_start = self.track(self.cursor_point());
    }

    /// OSC 133 / 633 prompt marks as libghostty-vt gets them: VS Code's as their OSC 133
    /// equivalents, with the current redraw setting on prompt-start marks.
    fn semantic_mark(&self, body: &[u8]) -> Option<Vec<u8>> {
        let (num, rest) = body.split_at(memchr::memchr(b';', body)?);
        let rest = &rest[1..];
        let kind = *rest.first()?;
        let mut mark = match (num, kind) {
            (b"133", _) => rest.to_vec(),
            (b"633", b'A' | b'B' | b'C' | b'D') => rest.to_vec(),
            _ => return None,
        };
        if kind == b'A' && !rest.windows(7).any(|w| w == b"redraw=") {
            mark.extend_from_slice(if self.shell_redraws {
                b";redraw=1"
            } else {
                b";redraw=0"
            });
        }
        let mut out = b"\x1b]133;".to_vec();
        out.append(&mut mark);
        out.push(0x07);
        Some(out)
    }

    /// Processes an intercepted `ESC _ thurm;... ESC \` APC frame. Fire-and-forget: never
    /// echoes to the PTY and never writes to the VT grid. Returns canonical APC bytes to forward
    /// through `self.forward` when accepted on the primary screen.
    #[cfg(feature = "flow-cards")]
    fn handle_flow_apc(&mut self, body: &[u8]) -> Option<Vec<u8>> {
        if let Some(anchor_payload) = body.strip_prefix(FLOW_ANCHOR_APC_PREFIX) {
            if self.in_replay {
                self.pending_replay_anchor = parse_flow_anchor_payload(anchor_payload);
            }
            return None;
        }
        if let Some(meta_payload) = body.strip_prefix(FLOW_META_APC_PREFIX) {
            if self.in_replay {
                self.pending_replay_flow_meta = parse_flow_meta_payload(meta_payload);
            }
            return None;
        }
        let payload = body.strip_prefix(FLOW_APC_PREFIX)?;
        let replay_meta = if self.in_replay {
            self.pending_replay_flow_meta.take()
        } else {
            None
        };
        if self.is_alt_screen() {
            self.flow_dropped = self.flow_dropped.saturating_add(1);
            return None;
        }
        let Ok((spec, nodes_json, canonical)) =
            thurm_proto::ext::parse_and_validate_flow_card(payload)
        else {
            self.flow_dropped = self.flow_dropped.saturating_add(1);
            return None;
        };
        if let Some((row, ord)) = replay_meta {
            self.pending_replay_flow_cards
                .push((row, ord, spec, nodes_json, canonical));
            return None;
        }
        let (_, cursor_row) = self.vt.cursor();
        let abs_y = self.vt.history().saturating_add(cursor_row as usize);
        let Some(anchor) = u32::try_from(abs_y).ok().and_then(|y| self.vt.track(0, y)) else {
            self.flow_dropped = self.flow_dropped.saturating_add(1);
            return None;
        };
        while self.flow_cards.len() >= FLOW_MAX_CARDS {
            self.flow_cards.pop_front();
        }
        let seq = self.next_flow_seq;
        self.next_flow_seq = self.next_flow_seq.saturating_add(1);
        self.flow_cards.push_back(FlowCard {
            seq,
            id: spec.id,
            title: spec.title,
            icon: spec.icon,
            nodes_json,
            canonical_json: canonical.clone(),
            anchor,
        });
        if self.cfg.scrollback > 0 && self.flow_scrollback_top_pin.is_none() {
            self.flow_scrollback_top_pin = self.vt.track(0, 0);
        }
        self.flow_layout_state = self.current_flow_layout_state();
        self.bump_flow_generation();
        self.forward
            .is_some()
            .then(|| encode_flow_apc_frame(&canonical))
    }

    #[cfg(not(feature = "flow-cards"))]
    fn handle_flow_apc(&mut self, body: &[u8]) -> Option<Vec<u8>> {
        if let Some(anchor_payload) = body.strip_prefix(FLOW_ANCHOR_APC_PREFIX) {
            if self.in_replay {
                self.pending_replay_anchor = parse_flow_anchor_payload(anchor_payload);
            }
            return None;
        }
        if let Some(meta_payload) = body.strip_prefix(FLOW_META_APC_PREFIX) {
            if self.in_replay {
                self.pending_replay_flow_meta = parse_flow_meta_payload(meta_payload);
            }
            return None;
        }
        let payload = body.strip_prefix(FLOW_APC_PREFIX)?;
        let replay_meta = if self.in_replay {
            self.pending_replay_flow_meta.take()
        } else {
            None
        };
        if self.is_alt_screen() {
            self.flow_dropped = self.flow_dropped.saturating_add(1);
            return None;
        }
        let Some(fb) = self.flow_plain_fallback else {
            self.flow_dropped = self.flow_dropped.saturating_add(1);
            return None;
        };
        let Some(mut plain) = fb(payload) else {
            self.flow_dropped = self.flow_dropped.saturating_add(1);
            return None;
        };
        plain.retain(|&b| matches!(b, b'\n' | b'\t') || (b >= 0x20 && b != 0x7f));
        let Ok(text) = String::from_utf8(plain) else {
            self.flow_dropped = self.flow_dropped.saturating_add(1);
            return None;
        };
        if text.trim().is_empty() {
            return None;
        }
        if let Some((row, ord)) = replay_meta {
            self.pending_replay_plain_cards.push((row, ord, text));
            return None;
        }
        let (_, cursor_row) = self.vt.cursor();
        let abs_y = self.vt.history().saturating_add(cursor_row as usize);
        let Some(anchor) = u32::try_from(abs_y).ok().and_then(|y| self.vt.track(0, y)) else {
            self.flow_dropped = self.flow_dropped.saturating_add(1);
            return None;
        };
        while self.flow_plain_cards.len() >= FLOW_MAX_CARDS {
            self.flow_plain_cards.pop_front();
        }
        let seq = self.next_plain_flow_seq;
        self.next_plain_flow_seq = self.next_plain_flow_seq.saturating_add(1);
        self.flow_plain_cards.push_back(PlainFlowCard { seq, text, anchor });
        if self.cfg.scrollback > 0 && self.flow_plain_scrollback_top_pin.is_none() {
            self.flow_plain_scrollback_top_pin = self.vt.track(0, 0);
        }
        self.flow_plain_layout_state = self.current_plain_flow_layout_state();
        self.bump_plain_flow_generation();
        None
    }

    /// A kitty graphics transmission taken out of the stream (from a file or shared memory,
    /// or any APC with graphics off): what to feed instead.
    fn handle_apc(&mut self, body: &[u8]) -> Option<Vec<u8>> {
        if !self.cfg.kitty_graphics {
            return None;
        }
        match self.media.handle(body) {
            Media::Direct(bytes) => Some(bytes),
            Media::Reply(reply) => {
                self.events.push(TermEvent::PtyWrite(reply));
                None
            }
            Media::Wait | Media::Drop => None,
        }
    }

    /// After kitty graphics changed: forget converted images that were replaced, and report
    /// the ones that are gone.
    fn check_images(&mut self) {
        let generation = self.vt.kitty_generation();
        if generation == self.kitty_generation {
            return;
        }
        self.kitty_generation = generation;
        self.generation += 1;
        let vt = &self.vt;
        let mut freed = Vec::new();
        self.images
            .retain(|&id, (g, _)| match vt.kitty_image_generation(id) {
                Some(now) => now == *g,
                None => {
                    freed.push(id);
                    false
                }
            });
        for id in freed {
            self.events.push(TermEvent::ImageFreed(id));
        }
    }

    /// Kitty image `id` for clients, with its generation.
    fn client_image(&mut self, id: u32) -> Option<(u64, Image)> {
        let generation = self.vt.kitty_image_generation(id)?;
        if let Some((g, img)) = self.images.get(&id)
            && *g == generation
        {
            return Some((*g, img.clone()));
        }
        let (width, height, rgba) = self.vt.kitty_image(id)?;
        let img = Image {
            id,
            width,
            height,
            rgba: std::sync::Arc::new(rgba),
        };
        self.images.insert(id, (generation, img.clone()));
        Some((generation, img))
    }

    pub fn image(&mut self, id: u32) -> Option<Image> {
        self.client_image(id).map(|(_, img)| img)
    }

    // -----------------------------------------------------------------------------------------
    // Colors
    // -----------------------------------------------------------------------------------------

    fn colors(&self) -> Colors {
        let t = &self.cfg.theme;
        Colors {
            palette: self.vt.palette(),
            fg: self.vt.fg().unwrap_or(t.foreground),
            bg: self.vt.bg().unwrap_or(t.background),
        }
    }

    fn color(c: Color, default: u32, colors: &Colors) -> u32 {
        match c {
            Color::Default => default,
            Color::Indexed(i) => colors.palette[i as usize],
            Color::Rgb(v) => v,
        }
    }

    fn fg_color(&self, c: Color, attrs: u16, colors: &Colors) -> u32 {
        let bold = attrs & A_BOLD != 0;
        let v = match c {
            Color::Indexed(i) if bold && self.cfg.bold_is_bright && i < 8 => {
                colors.palette[i as usize + 8]
            }
            other => Self::color(other, colors.fg, colors),
        };
        if attrs & A_DIM != 0 { dim(v) } else { v }
    }

    fn frame_colors(&self, colors: &Colors) -> FrameColors {
        let t = &self.cfg.theme;
        FrameColors {
            foreground: colors.fg,
            background: colors.bg,
            cursor: self.vt.cursor_color().unwrap_or(t.cursor),
            cursor_text: t.cursor_text,
            selection_fg: t.selection_foreground,
            selection_bg: t.selection_background,
        }
    }

    // -----------------------------------------------------------------------------------------
    // Frames
    // -----------------------------------------------------------------------------------------

    fn link_id(&mut self, uri: &str) -> u16 {
        if let Some(&id) = self.links.get(uri) {
            return id;
        }
        if self.link_list.len() >= u16::MAX as usize - 1 {
            return 0;
        }
        self.link_list.push(uri.to_owned());
        let id = self.link_list.len() as u16;
        self.links.insert(uri.to_owned(), id);
        id
    }

    /// Build a frame for a client, containing only what changed since the last frame that
    /// client received. Returns `None` when nothing changed.
    pub fn snapshot(&mut self, pane: proto::PaneId, view: &mut ClientView) -> Option<Snapshot> {
        // The renderer can poll for a frame independently of output notifications (a
        // resize or cursor blink). It must not expose a partially redrawn screen then.
        if self.sync_deadline().is_some_and(|d| d <= self.now()) {
            self.flush_sync();
        }
        if self.in_sync() {
            return None;
        }
        // Hyperlink ids are handed out as rows are drawn, and every new one grew the table
        // every client gets (`ls --hyperlink` on a big directory ran it out of ids). Past
        // MAX_LINKS it starts over: rows are encoded again with new ids, and clients get the
        // new table with them.
        if self.link_list.len() > MAX_LINKS {
            self.links.clear();
            self.link_list.clear();
            self.links_gen += 1;
            self.folded_cache_key = None;
            for r in self.frame_rows.iter_mut().flatten() {
                r.encoded = None;
            }
        }
        let cols = self.cols;
        let rows = self.rows;
        let fold_active = self.fold_projection_active();
        let fold_changed = view.fold_gen != self.fold_generation;
        let full = view.cols as usize != cols
            || view.rows as usize != rows
            || view.last.is_none()
            || fold_changed;
        if full {
            view.row_hashes = vec![0; rows];
            view.cols = cols as u16;
            view.rows = rows as u16;
            view.fold_gen = self.fold_generation;
        }

        let history = self.vt.history();
        let projection = fold_active.then(|| self.fold_projection());
        let effective_history = projection
            .as_ref()
            .map_or(history, |p| p.projected_history(rows));
        let display_offset = self.display_offset_with(projection.as_ref());
        let has_peek =
            (display_offset > 0 || view.smooth_scrolling) && display_offset < effective_history;
        let copy_view = self.copy_mode.as_ref().map(|s| s.mode.view(self));
        let (selection, matches, focused_match, copy_spans) = if let Some(cv) = &copy_view {
            let mut spans = cv.selection_spans.clone();
            let conv = |m: CopySearchMatch| -> Match {
                let start_line = m.start.row as i32 - history as i32;
                let end_line = m.end.row as i32 - history as i32;
                let end_col = if m.end_wide && m.end.col + 1 < cols {
                    m.end.col + 1
                } else {
                    m.end.col
                };
                (
                    Point::new(start_line, m.start.col),
                    Point::new(end_line, end_col),
                )
            };
            let mut m: Vec<Match> = cv.visible_matches.iter().copied().map(conv).collect();
            if has_peek && let Some(session) = &self.copy_mode {
                let peek_line = -(display_offset as i32) - 1;
                if let Ok(abs_peek) = usize::try_from(history as i64 + peek_line as i64) {
                    if let Some(span) = session.mode.selection_span_for_row(self, abs_peek) {
                        spans.push(span);
                    }
                    for pm in session.mode.matches_for_row(abs_peek) {
                        let converted = conv(pm);
                        if !m.contains(&converted) {
                            m.push(converted);
                        }
                    }
                }
            }
            let fm = cv.focused_match.map(conv);
            if let Some(fm_val) = fm
                && !m.contains(&fm_val)
            {
                m.push(fm_val);
            }
            (None, m, fm, spans)
        } else {
            let fm = self.search.as_ref().and_then(|s| s.focused).and_then(|m| {
                if let Some(proj) = &projection {
                    if proj.overlaps_hidden_lines(m.0.line, m.1.line, history) {
                        None
                    } else {
                        Some((
                            Point::new(
                                proj.physical_to_projected_line(m.0.line, history, rows),
                                m.0.col,
                            ),
                            Point::new(
                                proj.physical_to_projected_line(m.1.line, history, rows),
                                m.1.col,
                            ),
                        ))
                    }
                } else {
                    Some(m)
                }
            });
            (
                self.selection_range(),
                self.visible_matches_with(projection.as_ref(), display_offset),
                fm,
                Vec::new(),
            )
        };
        let colors = self.colors();

        // Scrollback moved: rows the client already has move with it, so only newly exposed
        // rows are sent (instead of the whole screen for every line scrolled).
        let mut shift = 0i32;
        if !full && let Some(last) = &view.last {
            let d = display_offset as i64 - last.display_offset as i64;
            if d != 0 && d.unsigned_abs() < rows as u64 {
                let old = std::mem::take(&mut view.row_hashes);
                view.row_hashes = (0..rows as i64)
                    .map(|r| {
                        usize::try_from(r - d)
                            .ok()
                            .and_then(|s| old.get(s).copied())
                            .unwrap_or(0)
                    })
                    .collect();
                shift = d as i32;
            }
        }

        // Rows from libghostty-vt's render state: only the ones it rebuilt are read again, and
        // only those (or all, when the decoration changed) are encoded again.
        let deco = {
            let mut h = std::collections::hash_map::DefaultHasher::new();
            (
                selection.map(|s| (s.start, s.end, s.block)),
                &copy_spans,
                &matches,
                focused_match,
                copy_view.is_some(),
            )
                .hash(&mut h);
            (colors.palette, colors.fg, colors.bg).hash(&mut h);
            (self.cfg_gen, self.fold_generation, display_offset, cols, rows).hash(&mut h);
            h.finish()
        };
        if self.frame_deco != deco {
            self.frame_deco = deco;
            self.folded_cache_key = None;
            for r in self.frame_rows.iter_mut().flatten() {
                r.encoded = None;
            }
        }
        let render_full = self.render.update(&self.vt) == vt::RenderDirty::FULL;
        let hl = FrameHighlight {
            history,
            selection: selection.as_ref(),
            copy_spans: &copy_spans,
            matches: &matches,
            focused_match: focused_match.as_ref(),
        };
        let mut lines = Vec::new();
        let frame_cache: Vec<Option<CachedRow>>;

        if let Some(proj) = &projection {
            let fold_key = (
                self.generation,
                self.fold_generation,
                display_offset,
                deco,
                self.links_gen,
            );
            let cache_hit = self.folded_cache_key == Some(fold_key)
                && self.frame_rows.len() == rows
                && self.frame_rows.iter().all(Option::is_some);
            if !cache_hit {
                #[cfg(test)]
                {
                    self.folded_row_rebuilds += 1;
                }
                let viewport_top_proj = effective_history.saturating_sub(display_offset);
                let mut projected: Vec<ProjectedRow> = Vec::with_capacity(rows);
                for vrow in 0..rows {
                    projected.push(proj.row_at(viewport_top_proj + vrow));
                }
                let mut phys_refs: Vec<Option<GridRef>> = vec![None; rows];
                let mut i = 0;
                while i < rows {
                    if let ProjectedRow::Physical(start_abs) = projected[i] {
                        let mut j = i + 1;
                        while j < rows
                            && matches!(projected[j], ProjectedRow::Physical(a) if a == start_abs + (j - i))
                        {
                            j += 1;
                        }
                        let end_abs = start_abs + (j - i) - 1;
                        let refs = if start_abs >= history {
                            u32::try_from(start_abs - history)
                                .ok()
                                .zip(u32::try_from(end_abs - history).ok())
                                .and_then(|(sy, ey)| self.vt.active_row_refs(sy, ey))
                        } else {
                            u32::try_from(start_abs)
                                .ok()
                                .zip(u32::try_from(end_abs).ok())
                                .and_then(|(sy, ey)| self.vt.row_refs(sy, ey))
                        };
                        if let Some(refs) = refs {
                            for (k, r) in refs.into_iter().enumerate() {
                                phys_refs[i + k] = Some(r);
                            }
                        }
                        i = j;
                    } else {
                        i += 1;
                    }
                }
                self.frame_rows.clear();
                self.frame_rows.reserve(rows);
                for vrow in 0..rows {
                    let proj_line = vrow as i32 - display_offset as i32;
                    let (row, phys_line) = match projected[vrow] {
                        ProjectedRow::Physical(phys_abs) => {
                            let pl = phys_abs as i32 - history as i32;
                            let row = match phys_refs[vrow] {
                                Some(r) => self.read_row_at(&r),
                                None => self.read_row(pl),
                            };
                            (row, Some(pl))
                        }
                        ProjectedRow::Summary { .. } | ProjectedRow::Blank => (
                            Row {
                                cells: vec![GCell::blank(); cols],
                                wrapped: false,
                            },
                            None,
                        ),
                    };
                    let encoded = self.frame_row(&row, phys_line, proj_line, &colors, &hl);
                    self.frame_rows.push(Some(CachedRow {
                        row,
                        encoded: Some(encoded),
                    }));
                }
                self.folded_cache_key = Some(fold_key);
            }
            for (vrow, row_hash) in view.row_hashes.iter_mut().enumerate().take(rows) {
                let cached = self.frame_rows[vrow].as_ref().expect("filled above");
                if let Some((cells, clusters, hash)) = &cached.encoded
                    && (full || *row_hash != *hash)
                {
                    *row_hash = *hash;
                    lines.push(FrameRow {
                        row: vrow as u16,
                        cells: cells.clone(),
                        clusters: clusters.clone(),
                    });
                }
            }
            frame_cache = std::mem::take(&mut self.frame_rows);
        } else {
            let force_all = self.folded_cache_key.take().is_some()
                || render_full
                || self.frame_rows.len() != rows;
            if self.frame_rows.len() != rows {
                self.frame_rows = (0..rows).map(|_| None).collect();
            }
            let vt = &self.vt;
            let frame_rows = &mut self.frame_rows;
            let mut visited = 0usize;
            self.render.for_each_row_with(
                frame_rows,
                |frame_rows, y, dirty| {
                    force_all || dirty || frame_rows.get(y).is_none_or(Option::is_none)
                },
                |frame_rows, y, _, wrapped, cells| {
                    visited = visited.max(y + 1);
                    if let Some(cells) = cells
                        && y < rows
                    {
                        if let Some(existing) = &mut frame_rows[y] {
                            Self::fill_render_row_from_vt(
                                vt,
                                cols,
                                display_offset,
                                y,
                                wrapped,
                                cells,
                                &mut existing.row,
                            );
                            existing.encoded = None;
                        } else {
                            let mut row = Row {
                                cells: Vec::with_capacity(cols),
                                wrapped: false,
                            };
                            Self::fill_render_row_from_vt(
                                vt,
                                cols,
                                display_offset,
                                y,
                                wrapped,
                                cells,
                                &mut row,
                            );
                            frame_rows[y] = Some(CachedRow { row, encoded: None });
                        }
                    }
                },
            );
            if force_all && visited < rows {
                for slot in &mut self.frame_rows[visited..] {
                    *slot = None;
                }
            }
            for vrow in 0..rows {
                let line = vrow as i32 - display_offset as i32;
                let mut cached = self.frame_rows[vrow].take().unwrap_or_else(|| CachedRow {
                    row: self.read_row(line),
                    encoded: None,
                });
                if cached.encoded.is_none() {
                    cached.encoded =
                        Some(self.frame_row(&cached.row, Some(line), line, &colors, &hl));
                }
                // Only rows the client doesn't have yet are cloned out of the cache.
                if let Some((cells, clusters, hash)) = &cached.encoded
                    && (full || view.row_hashes[vrow] != *hash)
                {
                    view.row_hashes[vrow] = *hash;
                    lines.push(FrameRow {
                        row: vrow as u16,
                        cells: cells.clone(),
                        clusters: clusters.clone(),
                    });
                }
                self.frame_rows[vrow] = Some(cached);
            }
            frame_cache = std::mem::take(&mut self.frame_rows);
        }

        let screen: Vec<&Row> = frame_cache
            .iter()
            .map(|c| &c.as_ref().expect("filled above").row)
            .collect();

        let mut peek = None;
        if has_peek {
            let (cells, clusters, hash) = if let Some(proj) = &projection {
                let viewport_top_proj = effective_history.saturating_sub(display_offset);
                let peek_proj_abs = viewport_top_proj - 1;
                let proj_line = -(display_offset as i32) - 1;
                match proj.row_at(peek_proj_abs) {
                    ProjectedRow::Physical(phys_abs) => {
                        let pl = phys_abs as i32 - history as i32;
                        let row = self.read_row(pl);
                        self.frame_row(&row, Some(pl), proj_line, &colors, &hl)
                    }
                    ProjectedRow::Summary { .. } | ProjectedRow::Blank => {
                        let blank = Row {
                            cells: vec![GCell::blank(); cols],
                            wrapped: false,
                        };
                        self.frame_row(&blank, None, proj_line, &colors, &hl)
                    }
                }
            } else {
                let line = -(display_offset as i32) - 1;
                let row = self.read_row(line);
                self.frame_row(&row, Some(line), line, &colors, &hl)
            };
            if full || view.peek_hash != hash {
                view.peek_hash = hash;
                peek = Some(FrameRow {
                    row: u16::MAX,
                    cells,
                    clusters,
                });
            }
        } else {
            view.peek_hash = 0;
        }

        // Cursor.
        let mode = self.mode();
        let cursor = if let Some(cv) = &copy_view {
            let (col, row, shape) = match cv.viewport_cursor {
                Some((c, r)) => (c, r, CursorShape::Block),
                None => (0, 0, CursorShape::Hidden),
            };
            CursorState {
                col,
                row,
                shape,
                blinking: false,
                wide: cv.cursor_wide,
            }
        } else {
            let mut cpoint = self.cursor_point();
            let (crow, cursor_hidden_by_fold) = if let Some(proj) = &projection {
                let abs_cursor = (history as i64 + cpoint.line as i64).max(0) as usize;
                let proj_cursor = proj.physical_to_projected(abs_cursor);
                let viewport_top_proj = effective_history.saturating_sub(display_offset);
                (
                    proj_cursor as i32 - viewport_top_proj as i32,
                    proj.is_physical_hidden(abs_cursor).is_some(),
                )
            } else {
                (cpoint.line + display_offset as i32, false)
            };
            let cursor_row = (0..rows as i32)
                .contains(&crow)
                .then(|| &screen[crow as usize]);
            if cursor_row.is_some_and(|r| r.cells[cpoint.col].wide == Width::Spacer)
                && cpoint.col > 0
            {
                cpoint.col -= 1;
            }
            let rc = self.render.cursor();
            let blinking = rc.blinking;
            let mut shape = if rc.visible && !cursor_hidden_by_fold {
                match rc.style {
                    vt::CursorVisual::BAR => CursorShape::Beam,
                    vt::CursorVisual::UNDERLINE => CursorShape::Underline,
                    vt::CursorVisual::BLOCK_HOLLOW => CursorShape::HollowBlock,
                    _ => CursorShape::Block,
                }
            } else {
                CursorShape::Hidden
            };
            if crow < 0 || crow >= rows as i32 {
                shape = CursorShape::Hidden;
            }
            CursorState {
                col: cpoint.col as u16,
                row: crow.clamp(0, rows as i32 - 1) as u16,
                shape,
                blinking,
                wide: cursor_row.is_some_and(|r| r.cells[cpoint.col].wide == Width::Wide),
            }
        };

        // Images.
        let mut images = Vec::new();
        let mut new_images = Vec::new();
        if self.kitty_generation != 0 {
            let placements = self.vt.kitty_placements();
            images = self.placeholder_images(&screen, &placements);
            for p in &placements {
                let Some(r) = p.render else { continue };
                images.push(ImagePlacement {
                    image: p.image,
                    placement: p.placement,
                    row: r.viewport_row,
                    col: r.viewport_col,
                    x_offset: p.x_offset,
                    y_offset: p.y_offset,
                    src_x: r.source_x,
                    src_y: r.source_y,
                    src_w: r.source_width,
                    src_h: r.source_height,
                    cols: r.grid_cols,
                    rows: r.grid_rows,
                    z: p.z,
                    dst_w: r.pixel_width,
                    dst_h: r.pixel_height,
                });
            }
            // A stable order, so unchanged frames compare equal.
            images.sort_by_key(|p| (p.z, p.image, p.placement, p.row, p.col));
            let mut ids: Vec<u32> = images.iter().map(|p| p.image).collect();
            ids.dedup();
            for id in ids {
                if let Some((g, img)) = self.client_image(id)
                    && view.images_sent.insert(id, g) != Some(g)
                {
                    new_images.push(img);
                }
            }
        }

        drop(screen);
        self.frame_rows = frame_cache;

        let meta = FrameMeta {
            cursor,
            display_offset: display_offset as u32,
            history_size: effective_history as u32,
            modes: mode.bits(),
            colors: self.frame_colors(&colors),
            images,
            title: self.title.clone().unwrap_or_default(),
            has_peek,
        };
        let links =
            if self.link_list.len() > view.links_sent || full || view.links_gen != self.links_gen {
                view.links_sent = self.link_list.len();
                view.links_gen = self.links_gen;
                self.link_list.clone()
            } else {
                Vec::new()
            };
        let scroll_hint = if !full {
            self.scroll_hint
                .filter(|h| h.seq != view.last_scroll_hint_seq)
        } else {
            // Full refreshes sync the view's baseline without triggering an animation.
            view.last_scroll_hint_seq = self.scroll_hint_seq;
            None
        };
        if !full
            && lines.is_empty()
            && peek.is_none()
            && links.is_empty()
            && scroll_hint.is_none()
            && view.last.as_ref() == Some(&meta)
        {
            return None;
        }
        if let Some(h) = scroll_hint {
            view.last_scroll_hint_seq = h.seq;
        }
        view.last = Some(meta.clone());
        Some(Snapshot {
            frame: Frame {
                pane,
                cols: cols as u16,
                rows: rows as u16,
                full,
                shift,
                lines,
                peek,
                has_peek,
                cursor: meta.cursor,
                display_offset: meta.display_offset,
                history_size: meta.history_size,
                modes: meta.modes,
                colors: meta.colors,
                links,
                images: meta.images,
                title: meta.title,
            },
            new_images,
            scroll_hint,
        })
    }

    /// Image slices for the Unicode placeholders on screen (libghostty-vt stores virtual
    /// placements; drawing them is up to the renderer).
    fn placeholder_images(
        &self,
        screen: &[&Row],
        placements: &[KittyPlacement],
    ) -> Vec<ImagePlacement> {
        use crate::placeholder::{PLACEHOLDER, decode_row};
        let mut slices = Vec::new();
        if !placements.iter().any(|p| p.is_virtual) {
            return slices;
        }
        let cols = self.cols;
        let cw = self.size.cell_width.max(1) as f64;
        let ch = self.size.cell_height.max(1) as f64;
        let color_id = |c: &Color| -> u32 {
            match c {
                Color::Rgb(v) => *v,
                Color::Indexed(i) => *i as u32,
                Color::Default => 0,
            }
        };
        for (vrow, row) in screen.iter().enumerate() {
            let raw: Vec<Option<(u32, u32, Vec<char>)>> = row
                .cells
                .iter()
                .map(|cell| {
                    (cell.ch == PLACEHOLDER).then(|| {
                        let ul = cell.pen.ul_color.map(|u| color_id(&u)).unwrap_or(0);
                        (color_id(&cell.pen.fg), ul, cell.zw.clone())
                    })
                })
                .collect();
            if raw.iter().all(Option::is_none) {
                continue;
            }
            let decoded = decode_row(&raw);
            // Runs of consecutive columns of the same placement row.
            let mut c = 0;
            while c < cols {
                let Some(first) = decoded[c] else {
                    c += 1;
                    continue;
                };
                let mut end = c + 1;
                while end < cols
                    && decoded[end].is_some_and(|d| {
                        d.image == first.image
                            && d.placement == first.placement
                            && d.row == first.row
                            && d.col == first.col + (end - c) as u32
                    })
                {
                    end += 1;
                }
                let found = placements.iter().find(|p| {
                    p.is_virtual
                        && p.image == first.image
                        && (first.placement == 0 || p.placement == first.placement)
                });
                if let Some(p) = found
                    && let Some((iw, ih)) = self.vt.kitty_image_size(p.image)
                {
                    let (src_x, src_y, src_w, src_h) = p.source;
                    let src_w = if src_w == 0 {
                        iw.saturating_sub(src_x)
                    } else {
                        src_w
                    };
                    let src_h = if src_h == 0 {
                        ih.saturating_sub(src_y)
                    } else {
                        src_h
                    };
                    let (sw, sh) = (src_w.max(1) as f64, src_h.max(1) as f64);
                    let bcols = if p.cols > 0 {
                        p.cols as f64
                    } else {
                        (sw / cw).ceil()
                    };
                    let brows = if p.rows > 0 {
                        p.rows as f64
                    } else {
                        (sh / ch).ceil()
                    };
                    // Fit into the placement's box keeping the aspect ratio, centered.
                    let (bw, bh) = (bcols * cw, brows * ch);
                    let scale = (bw / sw).min(bh / sh);
                    let (fw, fh) = (sw * scale, sh * scale);
                    let (ox, oy) = ((bw - fw) / 2.0, (bh - fh) / 2.0);
                    // This run's cells in box pixels, clipped to the fitted image.
                    let x0 = (first.col as f64 * cw).max(ox);
                    let x1 = ((first.col as f64 + (end - c) as f64) * cw).min(ox + fw);
                    let y0 = (first.row as f64 * ch).max(oy);
                    let y1 = ((first.row as f64 + 1.0) * ch).min(oy + fh);
                    if x1 > x0 && y1 > y0 {
                        slices.push(ImagePlacement {
                            image: p.image,
                            placement: p.placement,
                            row: vrow as i32,
                            col: c as i32,
                            x_offset: (x0 - first.col as f64 * cw).round() as u32,
                            y_offset: (y0 - first.row as f64 * ch).round() as u32,
                            src_x: src_x + ((x0 - ox) / scale) as u32,
                            src_y: src_y + ((y0 - oy) / scale) as u32,
                            src_w: (((x1 - x0) / scale).round() as u32).max(1),
                            src_h: (((y1 - y0) / scale).round() as u32).max(1),
                            cols: 0,
                            rows: 0,
                            z: p.z,
                            dst_w: (x1 - x0).round() as u32,
                            dst_h: (y1 - y0).round() as u32,
                        });
                    }
                }
                c = end;
            }
        }
        slices
    }

    /// Cells, clusters and change hash of one grid line as sent to clients.
    fn frame_row(
        &mut self,
        row: &Row,
        phys_line: Option<i32>,
        proj_line: i32,
        colors: &Colors,
        hl: &FrameHighlight<'_>,
    ) -> EncodedRow {
        let abs_row = phys_line.and_then(|l| usize::try_from(hl.history as i64 + l as i64).ok());
        let copy_span = abs_row.and_then(|r| hl.copy_spans.iter().find(|s| s.row == r));
        let row_matches: Vec<&Match> = if phys_line.is_some() {
            hl.matches
                .iter()
                .filter(|m| m.0.line <= proj_line && m.1.line >= proj_line)
                .collect()
        } else {
            Vec::new()
        };
        let mut cells = Vec::with_capacity(row.cells.len());
        let mut clusters = Vec::new();
        for (col, cell) in row.cells.iter().enumerate() {
            let mut out = self.convert_cell(cell, colors);
            if cell.ch == crate::placeholder::PLACEHOLDER {
                // An image slice is drawn here instead (see `placeholder_images`).
                out.ch = ' ';
                cells.push(out);
                continue;
            }
            if phys_line
                .is_some_and(|pl| hl.selection.is_some_and(|s| s.contains(Point::new(pl, col))))
                || copy_span.is_some_and(|s| col >= s.start_col && col < s.end_col)
            {
                out.flags |= cf::SELECTED;
            }
            let match_pt = Point::new(proj_line, col);
            if row_matches.iter().any(|m| match_contains(m, match_pt)) {
                out.flags |= cf::SEARCH_MATCH;
                if phys_line.is_some()
                    && hl.focused_match.is_some_and(|m| match_contains(m, match_pt))
                {
                    out.flags |= cf::SEARCH_FOCUS;
                }
            }
            if let Some(link) = &cell.link {
                out.link = self.link_id(link);
            }
            if !cell.zw.is_empty() {
                let mut s = String::new();
                s.push(cell.ch);
                s.extend(cell.zw.iter());
                clusters.push((col as u16, s));
            }
            cells.push(out);
        }
        let mut h = std::collections::hash_map::DefaultHasher::new();
        cells.hash(&mut h);
        clusters.hash(&mut h);
        (cells, clusters, h.finish() | 1)
    }

    fn convert_cell(&self, cell: &GCell, colors: &Colors) -> proto::Cell {
        let pen = &cell.pen;
        let mut fg = self.fg_color(pen.fg, pen.attrs, colors);
        let mut bg = Self::color(pen.bg, colors.bg, colors);
        let mut flags = 0u16;
        if pen.attrs & A_INVERSE != 0 {
            std::mem::swap(&mut fg, &mut bg);
        } else if pen.bg == Color::Default {
            flags |= cf::DEFAULT_BG;
        }
        for (a, b) in [
            (A_BOLD, cf::BOLD),
            (A_ITALIC, cf::ITALIC),
            (A_STRIKE, cf::STRIKEOUT),
            (A_HIDDEN, cf::HIDDEN),
            (A_DIM, cf::DIM),
        ] {
            if pen.attrs & a != 0 {
                flags |= b;
            }
        }
        flags |= match pen.underline {
            UL_SINGLE => cf::UNDERLINE,
            UL_DOUBLE => cf::DOUBLE_UNDERLINE,
            UL_CURLY => cf::UNDERCURL,
            UL_DOTTED => cf::DOTTED_UNDERLINE,
            UL_DASHED => cf::DASHED_UNDERLINE,
            _ => 0,
        };
        flags |= match cell.wide {
            Width::Wide => cf::WIDE,
            Width::Spacer | Width::LeadingSpacer => cf::WIDE_SPACER,
            Width::Narrow => 0,
        };
        let ul = pen
            .ul_color
            .map(|c| Self::color(c, colors.fg, colors))
            .unwrap_or(proto::NO_COLOR);
        proto::Cell {
            ch: cell.ch,
            fg,
            bg,
            ul,
            flags,
            link: 0,
        }
    }

    // -----------------------------------------------------------------------------------------
    // Input
    // -----------------------------------------------------------------------------------------

    /// Encode a key for the PTY. Scrolls back to the bottom when bytes are produced.
    pub fn key(&mut self, ev: &KeyEvent) -> Vec<u8> {
        let bytes = self.enc.key(&self.vt, ev, self.cfg.kitty_keyboard);
        if !bytes.is_empty() {
            self.scroll_to_bottom();
            if keys::types_input(ev) {
                self.clear_selection();
            }
        }
        bytes
    }

    pub fn key_state_bits(&mut self) -> u32 {
        use keys::key_mode as km;
        let flags = if self.cfg.kitty_keyboard {
            self.vt.kitty_flags() & 0x1F
        } else {
            0
        };
        let mut bits = u32::from(flags);
        if self.vt.mode(M_APP_CURSOR) {
            bits |= km::APP_CURSOR;
        }
        if self.vt.mode(M_APP_KEYPAD) {
            bits |= km::APP_KEYPAD;
        }
        if self.vt.mode(vt::mode(1035, false)) {
            bits |= km::IGNORE_KEYPAD_WITH_NUMLOCK;
        }
        if self.vt.mode(vt::mode(1036, false)) {
            bits |= km::ALT_ESC_PREFIX;
        }
        if flags == 0 && self.vt.modify_other_keys_2() {
            bits |= km::MODIFY_OTHER_KEYS_2;
        }
        if self.vt.mode(vt::mode(67, false)) {
            bits |= km::BACKARROW_KEY_MODE;
        }
        if self.vt.mode(M_LINE_FEED) {
            bits |= km::LINE_FEED_NEW_LINE;
        }
        if self.has_selection() {
            bits |= km::HAS_SELECTION;
        }
        if self.display_offset() != 0 {
            bits |= km::SCROLLED_BACK;
        }
        bits
    }

    pub fn compression_activity(&self) -> u64 {
        self.vt.compression_activity()
    }

    pub fn compress_incremental(&mut self) -> vt::CompressOutcome {
        self.vt.compress_step(false)
    }

    pub fn paste(&mut self, text: &str) -> Vec<u8> {
        self.scroll_to_bottom();
        self.clear_selection();
        keys::paste(text, self.mode().contains(TermMode::BRACKETED_PASTE))
    }

    pub fn focus(&mut self, focused: bool) -> Option<Vec<u8>> {
        self.focused = focused;
        self.generation += 1;
        self.mode()
            .contains(TermMode::FOCUS_IN_OUT)
            .then(|| keys::focus(focused))
    }

    /// Grid geometry for mouse positions.
    fn grid(&self) -> keys::Grid {
        keys::Grid {
            cols: self.cols as u16,
            rows: self.rows as u16,
            cell_width: self.size.cell_width as u32,
            cell_height: self.size.cell_height as u32,
        }
    }

    pub fn scroll_to_bottom_if_needed(&mut self) -> bool {
        if self.display_offset() != 0 {
            if self.fold_projection_active() {
                self.folded_display_offset = Some(0);
            }
            self.vt.scroll_bottom();
            if !self.blocks.is_empty() && !self.is_alt_screen() {
                self.bump_blocks_generation();
            }
            self.sync_flow_layout_generation();
            self.sync_copy_mode_viewport_from_vt();
            self.generation += 1;
            true
        } else {
            false
        }
    }

    fn scroll_to_bottom(&mut self) {
        self.scroll_to_bottom_if_needed();
    }

    fn viewport_point(&self, col: u16, row: u16) -> Point {
        let offset = self.display_offset() as i32;
        let line = (row as i32).min(self.rows as i32 - 1) - offset;
        let col = (col as usize).min(self.cols - 1);
        Point::new(line, col)
    }

    /// Mouse press/release/motion: reported to the application when it grabbed the mouse
    /// (unless Shift is held), otherwise used for selection.
    pub fn mouse(&mut self, ev: &MouseEvent) -> (MouseOutcome, Vec<u8>) {
        let mode = self.mode();
        if mode.intersects(TermMode::MOUSE_MODE) && ev.mods & mods::SHIFT == 0 {
            if (ev.kind, ev.button) == (MouseKind::Press, MouseButton::Left) {
                self.clear_selection();
            }
            return match self.enc.mouse(&self.vt, ev, self.grid()) {
                Some(b) => (MouseOutcome::Reported, b),
                None => (MouseOutcome::None, Vec::new()),
            };
        }
        let ptr = self.pointer(ev.col, ev.row, ev.right_half, Some((ev.x, ev.y)));
        if (ev.kind, ev.button) == (MouseKind::Release, MouseButton::Left)
            && self.selecting.is_some()
        {
            self.selecting = None;
            if let Some(at) = ptr {
                self.vt.gesture_release(at);
            }
            if self.vt.selection().is_none() {
                self.generation += 1;
                return (MouseOutcome::SelectionChanged, Vec::new());
            }
            return (MouseOutcome::SelectionDone, Vec::new());
        }
        let Some(at) = ptr else {
            return (MouseOutcome::None, Vec::new());
        };
        match (ev.kind, ev.button) {
            (MouseKind::Press, MouseButton::Left) => {
                if ev.mods & mods::SHIFT != 0
                    && let Some(sel) = self.vt.selection()
                {
                    self.vt.set_selection(Some(vt::Sel {
                        end: at.cell,
                        ..sel
                    }));
                    self.selecting = Some(Drag::Extend);
                } else {
                    let by = match ev.clicks {
                        2 => vt::SelectBy::WORD,
                        3.. => vt::SelectBy::LINE,
                        _ => vt::SelectBy::CELL,
                    };
                    let rect = ev.clicks < 2 && ev.mods & mods::ALT != 0;
                    self.press_selection(at, by);
                    self.selecting = Some(Drag::Gesture { rect });
                }
                self.generation += 1;
                (MouseOutcome::SelectionChanged, Vec::new())
            }
            (MouseKind::Move, _) if self.selecting.is_some() => {
                self.drag_selection(at);
                self.generation += 1;
                (MouseOutcome::SelectionChanged, Vec::new())
            }
            _ => (MouseOutcome::None, Vec::new()),
        }
    }

    /// Wheel scrolling. Returns bytes for the PTY when the app consumes the wheel.
    pub fn wheel(&mut self, lines: i32, col: u16, row: u16, m: u8) -> Vec<u8> {
        let grabbed = self.mode().intersects(TermMode::MOUSE_MODE) && m & mods::SHIFT == 0;
        if (grabbed || self.is_alt_screen())
            && let Some(b) = self.enc.wheel(
                &self.vt,
                lines,
                col,
                row,
                m,
                self.grid(),
                self.cfg.kitty_keyboard,
            )
        {
            return b;
        }
        self.scroll_lines(lines as i64);
        self.sync_flow_layout_generation();
        self.sync_copy_mode_viewport_from_vt();
        self.generation += 1;
        Vec::new()
    }

    pub fn scroll(&mut self, cmd: ScrollCmd) {
        let page = self.rows as i64;
        match cmd {
            ScrollCmd::Lines(n) => self.scroll_lines(n as i64),
            ScrollCmd::PageUp => self.scroll_lines(page),
            ScrollCmd::PageDown => self.scroll_lines(-page),
            ScrollCmd::Top => {
                if self.fold_projection_active() {
                    let proj = self.fold_projection();
                    let max_off = proj.projected_history(self.rows) as i64;
                    self.set_display_offset_with(Some(&proj), max_off);
                } else {
                    let before = self.vt_display_offset();
                    self.vt.scroll_top();
                    if self.vt_display_offset() != before
                        && !self.blocks.is_empty()
                        && !self.is_alt_screen()
                    {
                        self.bump_blocks_generation();
                    }
                }
            }
            ScrollCmd::Bottom => {
                let before = self.display_offset();
                if self.fold_projection_active() {
                    self.folded_display_offset = Some(0);
                }
                self.vt.scroll_bottom();
                if before != 0 && !self.blocks.is_empty() && !self.is_alt_screen() {
                    self.bump_blocks_generation();
                }
            }
            ScrollCmd::PrevPrompt => self.jump_prompt(true),
            ScrollCmd::NextPrompt => self.jump_prompt(false),
            ScrollCmd::Offset(n) => self.set_display_offset(n as i64),
        }
        self.sync_flow_layout_generation();
        self.sync_copy_mode_viewport_from_vt();
        self.generation += 1;
    }

    /// Lines where prompts begin (libghostty-vt's OSC 133 prompt rows).
    fn prompt_lines(&self) -> Vec<i32> {
        let history = self.vt.history();
        let total = history + self.rows;
        if total == 0 {
            return Vec::new();
        }
        let top = -i32::try_from(history).unwrap_or(i32::MAX);
        if let Ok(last_y) = u32::try_from(total - 1)
            && let Some(refs) = self.vt.row_refs(0, last_y)
        {
            return refs
                .iter()
                .enumerate()
                .filter_map(|(i, r)| {
                    (vt::row_prompt(r) == vt::RowPrompt::PROMPT).then_some(top + i as i32)
                })
                .collect();
        }
        (top..self.rows as i32)
            .filter(|&line| {
                self.row_ref(line)
                    .is_some_and(|r| vt::row_prompt(&r) == vt::RowPrompt::PROMPT)
            })
            .collect()
    }

    /// The last finished command (its prompt line and output, up to the current prompt) as
    /// plain text, keeping the last `max_lines` lines. Needs shell integration's prompt marks.
    pub fn last_command(&self, max_lines: usize) -> Option<String> {
        let prompts = self.prompt_lines();
        let [.., start, end] = prompts[..] else {
            return None;
        };
        let max_lines = i32::try_from(max_lines).unwrap_or(i32::MAX);
        let top = start.max(end.saturating_sub(max_lines));
        let lines: Vec<String> = self
            .export_lines(top, end - 1, false)
            .into_iter()
            .map(|(t, _)| t)
            .collect();
        let text = lines.join("\n");
        let text = text.trim_end();
        (!text.is_empty()).then(|| text.to_owned())
    }

    /// Row (from the top of the history) of a tracked position.
    fn tracked_row(t: &Option<vt::Tracked>) -> Option<usize> {
        t.as_ref()?.screen_point().map(|(_, y)| y as usize)
    }

    fn jump_prompt(&mut self, up: bool) {
        let proj = self.fold_projection_active().then(|| self.fold_projection());
        let offset = self.display_offset_with(proj.as_ref()) as i32;
        let top_visible = -offset;
        let mut prompts = self.prompt_lines();
        if let Some(proj) = &proj {
            let history = self.vt.history();
            let rows = self.rows;
            for p in &mut prompts {
                *p = proj.physical_to_projected_line(*p, history, rows);
            }
            prompts.dedup();
        }
        let target = if up {
            prompts.into_iter().rev().find(|&l| l < top_visible)
        } else {
            prompts.into_iter().find(|&l| l > top_visible)
        };
        if let Some(line) = target {
            self.set_display_offset_with(proj.as_ref(), (-line).max(0) as i64);
        } else if !up {
            if proj.is_some() {
                self.folded_display_offset = Some(0);
            }
            self.vt.scroll_bottom();
            if offset != 0 && !self.is_alt_screen() {
                self.sync_flow_layout_generation();
                if !self.blocks.is_empty() {
                    self.bump_blocks_generation();
                }
            }
        }
    }

    // -----------------------------------------------------------------------------------------
    // Selection & search
    // -----------------------------------------------------------------------------------------

    fn track(&self, p: Point) -> Option<vt::Tracked> {
        let y = self.vt.history() as i32 + p.line;
        (y >= 0)
            .then(|| self.vt.track(p.col as u16, y as u32))
            .flatten()
    }

    /// The pointer for a selection gesture at a viewport cell: its pixel position is `px`
    /// when that is inside the cell, else a point on the half `right_half` says.
    fn pointer(
        &self,
        col: u16,
        row: u16,
        right_half: bool,
        px: Option<(u32, u32)>,
    ) -> Option<vt::Pointer> {
        let (col_idx, y) = if self.fold_projection_active() {
            let proj = self.fold_projection();
            let proj_hist = proj.projected_history(self.rows);
            let viewport_top_proj = proj_hist.saturating_sub(self.display_offset_with(Some(&proj)));
            let vrow = (row as usize).min(self.rows.saturating_sub(1));
            match proj.row_at(viewport_top_proj + vrow) {
                ProjectedRow::Physical(phys_abs) => {
                    ((col as usize).min(self.cols - 1), phys_abs as i32)
                }
                ProjectedRow::Summary { .. } | ProjectedRow::Blank => return None,
            }
        } else {
            let p = self.viewport_point(col, row);
            (p.col, self.vt.history() as i32 + p.line)
        };
        if y < 0 {
            return None;
        }
        let (cw, ch) = (
            self.size.cell_width.max(1) as u32,
            self.size.cell_height.max(1) as u32,
        );
        let (x0, y0) = (
            col_idx as u32 * cw,
            (row as u32).min(self.rows as u32 - 1) * ch,
        );
        let x = match px {
            Some((x, _)) if (x0..x0 + cw).contains(&x) => x,
            _ => x0 + if right_half { cw * 3 / 4 } else { cw / 4 },
        };
        let py = match px {
            Some((_, y)) if (y0..y0 + ch).contains(&y) => y,
            _ => y0 + ch / 2,
        };
        Some(vt::Pointer {
            cell: (col_idx as u16, y as u32),
            px: (x as f64, py as f64),
        })
    }

    fn word_boundaries(&self) -> Vec<u32> {
        self.cfg.word_separators.chars().map(u32::from).collect()
    }

    /// Start a selection gesture (libghostty-vt's: a word or line right away, cells once
    /// dragged).
    fn press_selection(&mut self, at: vt::Pointer, by: vt::SelectBy::Type) {
        let words = self.word_boundaries();
        let sel = self.vt.gesture_press(at, by, &words);
        self.vt.set_selection(sel);
    }

    fn drag_selection(&mut self, at: vt::Pointer) {
        match self.selecting {
            Some(Drag::Extend) => {
                if let Some(sel) = self.vt.selection() {
                    self.vt.set_selection(Some(vt::Sel {
                        end: at.cell,
                        ..sel
                    }));
                }
            }
            Some(Drag::Gesture { rect }) => {
                let geometry = vt::SelectGeometry {
                    columns: self.cols as u32,
                    cell_width: self.size.cell_width.max(1) as u32,
                    padding_left: 0,
                    screen_height: self.rows as u32 * self.size.cell_height.max(1) as u32,
                };
                let words = self.word_boundaries();
                if let Some(sel) = self.vt.gesture_drag(at, geometry, rect, &words) {
                    self.vt.set_selection(Some(sel));
                }
            }
            None => {}
        }
    }

    /// The selection in grid points, ordered.
    fn selection_range(&self) -> Option<SelRange> {
        let sel = self.vt.selection()?;
        let history = self.vt.history() as i32;
        let point = |(x, y): (u16, u32)| Point::new(y as i32 - history, x as usize);
        let (a, b) = (point(sel.start), point(sel.end));
        Some(if sel.rectangle {
            SelRange {
                start: Point::new(a.line.min(b.line), a.col.min(b.col)),
                end: Point::new(a.line.max(b.line), a.col.max(b.col)),
                block: true,
            }
        } else {
            let (start, end) = if a <= b { (a, b) } else { (b, a) };
            SelRange {
                start,
                end,
                block: false,
            }
        })
    }

    pub fn selection(&mut self, op: SelectionOp) {
        match op {
            SelectionOp::Start {
                col,
                row,
                right_half,
                kind,
            } => {
                let by = match kind {
                    SelectionKind::Simple | SelectionKind::Block => vt::SelectBy::CELL,
                    SelectionKind::Word => vt::SelectBy::WORD,
                    SelectionKind::Line => vt::SelectBy::LINE,
                };
                if let Some(at) = self.pointer(col, row, right_half, None) {
                    self.press_selection(at, by);
                    self.selecting = Some(Drag::Gesture {
                        rect: kind == SelectionKind::Block,
                    });
                }
            }
            SelectionOp::Update {
                col,
                row,
                right_half,
            } => {
                if let Some(at) = self.pointer(col, row, right_half, None) {
                    self.drag_selection(at);
                }
            }
            SelectionOp::Clear => {
                self.clear_selection();
            }
            SelectionOp::SelectAll => self.vt.select_all(),
        }
        self.generation += 1;
    }

    pub fn has_selection(&self) -> bool {
        self.vt.selection().is_some()
    }

    pub fn clear_selection(&mut self) -> bool {
        self.selecting = None;
        if !self.has_selection() {
            return false;
        }
        self.vt.set_selection(None);
        self.generation += 1;
        true
    }

    pub fn selection_text(&self) -> String {
        self.vt.selection_text()
    }

    /// Search towards older (`Backward`) or newer output; returns whether a match was found.
    pub fn search(&mut self, query: Option<&str>, dir: SearchDirection) -> bool {
        self.generation += 1;
        let Some(query) = query.filter(|q| !q.is_empty()) else {
            self.search = None;
            return false;
        };
        // Smart case: case-insensitive unless the query has uppercase letters.
        let has_upper = query.chars().any(char::is_uppercase);
        let Ok(regex) = regex::RegexBuilder::new(&regex_escape_if_invalid(query))
            .case_insensitive(!has_upper)
            .build()
        else {
            self.search = None;
            return false;
        };
        // Repeating the same query continues from the current match; a new query starts from
        // the newest output (Backward) or the oldest scrollback (Forward).
        let mut state = match self.search.take() {
            Some(mut s) if s.query == query => {
                s.regex = regex;
                s
            }
            _ => SearchState {
                query: query.to_owned(),
                regex,
                focused: None,
            },
        };
        let top = -i32::try_from(self.vt.history()).unwrap_or(i32::MAX);
        let bottom = self.rows as i32 - 1;
        let found = match dir {
            SearchDirection::Backward => {
                let origin = state
                    .focused
                    .and_then(|m| self.prev_point(m.0, top))
                    .unwrap_or(Point::new(bottom, self.cols - 1));
                let mut before = None;
                let mut last = None;
                for_each_match(self, &state.regex, top, bottom, |m| {
                    if m.0 <= origin {
                        before = Some(m);
                    } else if before.is_some() {
                        return false;
                    }
                    last = Some(m);
                    true
                });
                before.or(last)
            }
            SearchDirection::Forward => {
                let origin = state
                    .focused
                    .and_then(|m| self.next_point(m.1))
                    .unwrap_or(Point::new(top, 0));
                let mut first = None;
                let mut after = None;
                for_each_match(self, &state.regex, top, bottom, |m| {
                    if first.is_none() {
                        first = Some(m);
                    }
                    if m.0 >= origin {
                        after = Some(m);
                        return false;
                    }
                    true
                });
                after.or(first)
            }
        };
        if let Some(m) = &found {
            self.unfold_blocks_overlapping(m.0.line, m.1.line);
            self.scroll_to_point(m.0);
        }
        state.focused = found;
        self.search = Some(state);
        found.is_some()
    }

    /// Scroll just enough to show `p`.
    fn scroll_to_point(&mut self, p: Point) {
        let proj = self.fold_projection_active().then(|| self.fold_projection());
        let target_line = if let Some(proj) = &proj {
            proj.physical_to_projected_line(p.line, self.vt.history(), self.rows)
        } else {
            p.line
        };
        let offset = self.display_offset_with(proj.as_ref()) as i32;
        let screen = self.rows as i32;
        if target_line < -offset {
            self.set_display_offset_with(proj.as_ref(), -target_line as i64);
        } else if target_line >= screen - offset {
            self.set_display_offset_with(proj.as_ref(), (screen - target_line - 1).max(0) as i64);
        }
    }

    #[cfg(test)]
    fn visible_matches(&self) -> Vec<Match> {
        let proj = self.fold_projection_active().then(|| self.fold_projection());
        let offset = self.display_offset_with(proj.as_ref());
        self.visible_matches_with(proj.as_ref(), offset)
    }

    fn visible_matches_with(
        &self,
        proj: Option<&FoldProjection>,
        display_offset: usize,
    ) -> Vec<Match> {
        let Some(state) = self.search.as_ref() else {
            return Vec::new();
        };
        let Some(proj) = proj else {
            let offset = display_offset as i32;
            let top = -offset;
            let bottom = self.rows as i32 - 1 - offset;
            return find_matches(self, &state.regex, top, bottom, 1000);
        };
        let history = self.vt.history();
        let proj_hist = proj.projected_history(self.rows);
        let viewport_top = proj_hist.saturating_sub(display_offset);
        let mut first_phys: Option<usize> = None;
        let mut last_phys: Option<usize> = None;
        for vrow in 0..self.rows {
            if let ProjectedRow::Physical(p) = proj.row_at(viewport_top + vrow) {
                first_phys.get_or_insert(p);
                last_phys = Some(p);
            }
        }
        let (Some(top_abs), Some(bot_abs)) = (first_phys, last_phys) else {
            return Vec::new();
        };
        let top_line = top_abs as i32 - history as i32;
        let bot_line = bot_abs as i32 - history as i32;
        let mut out = Vec::new();
        for_each_match(self, &state.regex, top_line, bot_line, |m| {
            if !proj.overlaps_hidden_lines(m.0.line, m.1.line, history) {
                out.push((
                    Point::new(
                        proj.physical_to_projected_line(m.0.line, history, self.rows),
                        m.0.col,
                    ),
                    Point::new(
                        proj.physical_to_projected_line(m.1.line, history, self.rows),
                        m.1.col,
                    ),
                ));
            }
            out.len() < 1000
        });
        out
    }

    // -----------------------------------------------------------------------------------------
    // Text export
    // -----------------------------------------------------------------------------------------

    pub fn clear_scrollback(&mut self) {
        let had_copy = self.copy_mode.is_some();
        self.vt.write(b"\x1b[3J");
        self.collect_events();
        self.vt.set_selection(None);
        self.copy_mode = None;
        self.scrollback_top_pin = None;
        self.clear_flow_cards();
        self.reconcile_blocks_after_vt_change();
        self.sync_blocks_layout_generation();
        if self.fold_projection_active() {
            let proj_hist = self.fold_projection().projected_history(self.rows);
            self.folded_display_offset =
                Some(self.folded_display_offset.unwrap_or(0).min(proj_hist));
            if had_copy {
                self.fold_generation = self.fold_generation.wrapping_add(1);
                self.bump_blocks_generation();
                self.frame_rows.clear();
                self.folded_cache_key = None;
            }
        } else if self.folded_display_offset.take().is_some() || had_copy {
            self.fold_generation = self.fold_generation.wrapping_add(1);
            if !self.blocks.is_empty() {
                self.bump_blocks_generation();
            }
            self.frame_rows.clear();
            self.folded_cache_key = None;
        }
        self.generation += 1;
    }

    /// Cmd+K: clear the screen and the scrollback, like Terminal.app and Ghostty. At a shell
    /// prompt the prompt (with what's typed so far) moves to the top; otherwise the cursor's
    /// line does. A full-screen program keeps its screen: only the scrollback goes.
    pub fn clear_screen(&mut self) {
        if !self.is_alt_screen() {
            let history = self.vt.history();
            let cursor = self.vt.cursor().1 as usize;
            let top = Self::tracked_row(&self.prompt_start)
                .filter(|_| self.at_prompt)
                .and_then(|s| s.checked_sub(history))
                .filter(|&row| row <= cursor)
                .unwrap_or(cursor);
            if top > 0 {
                // Scroll the rows above into history (cleared below), cursor along with them.
                let seq = format!("\x1b[{top}S\x1b[{top}A");
                self.vt.write(seq.as_bytes());
                if !self.blocks.is_empty() {
                    self.bump_blocks_generation();
                }
            }
        }
        self.clear_scrollback();
    }

    pub fn reset(&mut self) {
        // libghostty-vt reports the program status records cleared.
        self.vt.write(b"\x1bc");
        self.collect_events();
        self.filter.take_scroll_region();
        self.scroll_region = None;
        self.filter.take_mouse_format();
        self.mouse_format = MouseFormat::X10;
        self.vt.set_selection(None);
        self.copy_mode = None;
        self.prompt_start = None;
        self.input_start = None;
        self.at_prompt = false;
        self.blocks.clear();
        self.clear_flow_cards();
        self.active_block_start_id = u64::MAX;
        self.pending_command_line = None;
        self.pending_lens_command_line = None;
        self.folded_display_offset = None;
        self.scrollback_top_pin = None;
        #[cfg(feature = "flow-cards")]
        {
            self.flow_scrollback_top_pin = None;
        }
        #[cfg(not(feature = "flow-cards"))]
        {
            self.flow_plain_scrollback_top_pin = None;
        }
        self.zero_scrollback_ref = None;
        self.zero_sb_scrolled_total = 0;
        self.fold_generation = self.fold_generation.wrapping_add(1);
        self.bump_blocks_generation();
        self.blocks_layout_state = BlocksLayoutState::empty(self.rows);
        self.frame_rows.clear();
        self.folded_cache_key = None;
        self.scrollback_cleared = true;
        self.scrollback_join_intact = false;
        self.after_write();
        self.check_images();
        self.generation += 1;
    }

    pub fn is_alt_screen(&self) -> bool {
        self.vt.is_alt_screen()
    }

    /// Text of the screen / scrollback as requested by `opts`.
    pub fn capture(&self, opts: &CaptureOpts) -> String {
        let screen = self.rows as i32;
        let history = i32::try_from(self.vt.history()).unwrap_or(i32::MAX);
        let top = match (opts.lines, opts.scrollback) {
            (Some(n), _) => {
                let n = i32::try_from(n).unwrap_or(i32::MAX);
                screen.saturating_sub(n).max(-history)
            }
            (None, true) => -history,
            (None, false) => 0,
        };
        // Plain text keeps rows as they are on screen; ANSI output rejoins soft wraps.
        let text = self.format_lines(top, screen - 1, opts.ansi, opts.ansi);
        let sep = if opts.ansi { "\r\n" } else { "\n" };
        let mut lines: Vec<&str> = text.split(sep).collect();
        while lines.last().is_some_and(|l| strip_sgr(l).trim().is_empty()) {
            lines.pop();
        }
        let mut out = String::new();
        for line in lines {
            out.push_str(line);
            out.push('\n');
        }
        if opts.ansi {
            out.push_str("\x1b[0m");
        }
        out
    }

    /// Lines `top..=bottom` by libghostty-vt's formatter: VT sequences or plain text, soft
    /// wraps joined or not, trailing blanks trimmed.
    fn format_lines(&self, top: i32, bottom: i32, vt: bool, unwrap: bool) -> String {
        let history = i32::try_from(self.vt.history()).unwrap_or(i32::MAX);
        let (top, bottom) = (top.saturating_add(history), bottom.saturating_add(history));
        if top > bottom || top < 0 {
            return String::new();
        }
        let range = vt::Sel {
            start: (0, top as u32),
            end: (self.cols as u16 - 1, bottom as u32),
            rectangle: false,
        };
        if vt {
            let bytes =
                self.vt
                    .format(true, unwrap, true, vt::FormatExtras::default(), Some(range));
            String::from_utf8_lossy(&bytes).into_owned()
        } else {
            self.vt.format_plain(unwrap, Some(range))
        }
    }

    /// Lines `top..=bottom` as (text, soft-wrapped) with optional SGR attributes.
    fn export_lines(&self, top: i32, bottom: i32, ansi: bool) -> Vec<(String, bool)> {
        if top > bottom {
            return Vec::new();
        }
        let count = (bottom - top + 1) as usize;
        let mut out = Vec::with_capacity(count);
        let batch_refs = self.line_refs(top, bottom);
        if !ansi {
            let mut plain_styles = PageStyleCache::new();
            for (idx, line) in (top..=bottom).enumerate() {
                let r0 = batch_refs
                    .as_ref()
                    .and_then(|refs| refs.get(idx))
                    .copied()
                    .or_else(|| self.row_ref(line));
                let pair = match r0 {
                    Some(r0) => self.extract_row_plain_at(&r0, 0, &mut plain_styles),
                    None => (String::new(), false),
                };
                out.push(pair);
            }
            return out;
        }
        let mut sgr = SgrState::default();
        for (idx, line) in (top..=bottom).enumerate() {
            let r0 = batch_refs
                .as_ref()
                .and_then(|refs| refs.get(idx))
                .copied()
                .or_else(|| self.row_ref(line));
            let row = match r0 {
                Some(r0) => self.read_row_at(&r0),
                None => Row {
                    cells: vec![GCell::blank(); self.cols],
                    wrapped: false,
                },
            };
            let wrapped = row.wrapped;
            let mut text = String::new();
            for c in &row.cells[..exported_cells(&row)] {
                if c.is_spacer() {
                    continue;
                }
                sgr.transition(&c.pen, &mut text);
                text.push(c.ch);
                text.extend(c.zw.iter());
            }
            if !wrapped && sgr.has_bg() {
                // Don't let a background color bleed into the next line on replay.
                text.push_str("\x1b[49m");
                if let Some(p) = &mut sgr.pen {
                    p.bg = Color::Default;
                }
            }
            out.push((text, wrapped));
        }
        out
    }

    /// Everything needed to rebuild this terminal elsewhere (an app attaching to the pane):
    /// scrollback and screen (both screens while a full-screen app runs), cursor, modes, kitty
    /// keyboard flags, scroll region, cursor style, palette overrides, title and prompt marks.
    /// Feed it to a fresh `Terminal` of the same size with [`Terminal::replay`].
    pub fn serialize_state(&mut self) -> Vec<u8> {
        self.capture_attach_snapshot().serialize()
    }

    /// Captures the terminal's raw grid and state in a single pass so [`AttachSnapshot::serialize`]
    /// can format the replay stream without holding `pane.state`.
    /// Reads `row_count` rows starting at `start_line` (e.g. `-(history as i32)`) from the active
    /// primary grid, preserving OSC 133 semantic marks.
    fn capture_primary_rows(&self, start_line: i32, row_count: usize) -> (Vec<AttachRow>, bool) {
        use vt::Semantic;

        if row_count == 0 {
            return (Vec::new(), false);
        }
        let history = self.vt.history() as i32;
        let row_refs = if start_line >= 0 {
            u32::try_from(start_line)
                .ok()
                .zip(u32::try_from(start_line + row_count as i32 - 1).ok())
                .and_then(|(sy, ey)| self.vt.active_row_refs(sy, ey))
        } else {
            let first_screen_row = (history + start_line).max(0) as u32;
            let last_screen_row = first_screen_row + row_count as u32 - 1;
            self.vt.row_refs(first_screen_row, last_screen_row)
        };
        let mut out = Vec::with_capacity(row_count);
        let mut current = Semantic::OUTPUT;
        for i in 0..row_count {
            let line = start_line + i as i32;
            let r0 = row_refs
                .as_ref()
                .and_then(|refs| refs.get(i))
                .copied()
                .or_else(|| self.row_ref(line));
            let Some(r0) = r0 else {
                out.push(AttachRow {
                    row: Row {
                        cells: vec![GCell::blank(); self.cols],
                        wrapped: false,
                    },
                    marks: Vec::new(),
                });
                continue;
            };
            let row = self.read_row_at(&r0);
            let row_prompt = vt::row_prompt(&r0);
            let mut marks = Vec::new();
            if !(row_prompt == vt::RowPrompt::NONE && current == Semantic::OUTPUT) {
                let end = exported_cells(&row);
                for x in 0..self.cols.min(end + 1) {
                    let s = vt::cell_semantic(&GridRef { x: x as u16, ..r0 });
                    let starts_prompt =
                        x == 0 && row_prompt == vt::RowPrompt::PROMPT && s == Semantic::PROMPT;
                    if s != current || starts_prompt {
                        let kind = match s {
                            Semantic::PROMPT => 'P',
                            Semantic::INPUT => 'B',
                            _ => 'C',
                        };
                        marks.push((x, kind));
                        current = s;
                    }
                }
            }
            out.push(AttachRow { row, marks });
        }
        (out, current != Semantic::OUTPUT)
    }

    /// Captures primary scrollback rows (`0..history`) for off-lock compression and encrypted
    /// suspension without altering live terminal state. Returns `None` if scrollback has fewer
    /// than `min_rows` lines, if Copy Mode is active, or if Kitty graphics are present.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn capture_scrollback_snapshot(&mut self, min_rows: usize) -> Option<ScrollbackSnapshot> {
        if self.copy_mode.is_some()
            || !self.images.is_empty()
            || !self.vt.kitty_placements().is_empty()
        {
            return None;
        }
        let alt = self.is_alt_screen();
        if alt {
            self.vt.write(b"\x1b[?47l");
        }
        let history = self.vt.history();
        if history == 0 || history < min_rows {
            if alt {
                self.vt.write(b"\x1b[?47h");
            }
            self.collect_events();
            return None;
        }
        let (rows, ended_non_output) = self.capture_primary_rows(-(history as i32), history);
        #[cfg(feature = "flow-cards")]
        let flow_cards = self.capture_primary_flow_cards(history);
        let clustered = self.vt.mode(vt::mode(2027, false));
        if alt {
            self.vt.write(b"\x1b[?47h");
        }
        self.collect_events();
        Some(ScrollbackSnapshot {
            rows,
            #[cfg(feature = "flow-cards")]
            flow_cards,
            clustered,
            ended_non_output,
            cols: self.cols as u16,
            screen_rows: self.rows as u16,
        })
    }

    /// Captures all primary scrollback rows plus non-empty primary screen rows for encrypted
    /// cross-reboot persistence. Unlike [`Terminal::capture_scrollback_snapshot`], this captures
    /// even when `history == 0` (as long as the primary screen has non-empty rows), when Copy
    /// Mode is active, or when Kitty graphics are present, preserving text, SGR (including SGR 8
    /// `A_HIDDEN`), OSC 8 hyperlinks, and OSC 133 marks.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn capture_persistent_scrollback_snapshot(&mut self) -> Option<ScrollbackSnapshot> {
        let alt = self.is_alt_screen();
        if alt {
            self.vt.write(b"\x1b[?47l");
        }
        let history = self.vt.history();
        let trimmed_screen_rows = (0..self.rows)
            .rev()
            .find(|&r| exported_cells(&self.read_row(r as i32)) > 0)
            .map_or(0, |r| r + 1);
        #[cfg_attr(not(feature = "flow-cards"), allow(unused_mut))]
        let mut total_rows = history.saturating_add(trimmed_screen_rows);
        #[cfg(feature = "flow-cards")]
        if let Some(max_card_abs) = self.max_live_flow_card_abs_row() {
            total_rows = total_rows
                .max(max_card_abs.saturating_add(1))
                .min(history.saturating_add(self.rows));
        }
        if total_rows == 0 {
            if alt {
                self.vt.write(b"\x1b[?47h");
            }
            self.collect_events();
            return None;
        }
        let (rows, ended_non_output) = self.capture_primary_rows(-(history as i32), total_rows);
        #[cfg(feature = "flow-cards")]
        let flow_cards = self.capture_primary_flow_cards(total_rows);
        let clustered = self.vt.mode(vt::mode(2027, false));
        if alt {
            self.vt.write(b"\x1b[?47h");
        }
        self.collect_events();
        Some(ScrollbackSnapshot {
            rows,
            #[cfg(feature = "flow-cards")]
            flow_cards,
            clustered,
            ended_non_output,
            cols: self.cols as u16,
            screen_rows: self.rows as u16,
        })
    }

    /// Drops primary scrollback from memory while keeping the live active screen, alt screen,
    /// cursor, modes, prompt marks, and `last_output` intact.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn discard_scrollback(&mut self) {
        let saved_last_output = self.last_output;
        let had_copy = self.copy_mode.is_some();
        let alt = self.is_alt_screen();
        if alt {
            self.vt.write(b"\x1b[?47l");
        }
        self.vt.write(b"\x1b[3J");
        if alt {
            self.vt.write(b"\x1b[?47h");
        }
        self.collect_events();
        self.vt.set_selection(None);
        self.copy_mode = None;
        self.scrollback_top_pin = None;
        // ED 3 dropped parked scrollback pins while preserving live active-screen pins.
        self.reconcile_flow_cards();
        self.sync_flow_layout_generation();
        self.reconcile_blocks_after_vt_change();
        self.sync_blocks_layout_generation();
        if self.fold_projection_active() {
            let proj_hist = self.fold_projection().projected_history(self.rows);
            self.folded_display_offset =
                Some(self.folded_display_offset.unwrap_or(0).min(proj_hist));
            if had_copy {
                self.fold_generation = self.fold_generation.wrapping_add(1);
                self.bump_blocks_generation();
            }
        } else if self.folded_display_offset.take().is_some() || had_copy {
            self.fold_generation = self.fold_generation.wrapping_add(1);
            if !self.blocks.is_empty() {
                self.bump_blocks_generation();
            }
        }
        self.frame_rows.clear();
        self.folded_cache_key = None;
        self.frame_rows.shrink_to_fit();
        self.scrollback_join_intact = true;
        self.generation += 1;
        self.last_output = saved_last_output;
    }

    /// Resident bytes currently held by `libghostty-vt` for the primary screen & scrollback.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn primary_resident_bytes(&self) -> u64 {
        self.vt.memory_usage().primary_resident_bytes
    }

    /// Number of scrollback lines currently in primary history (not including active screen).
    #[cfg(not(target_arch = "wasm32"))]
    pub fn scrollback_rows(&self) -> usize {
        self.vt.history()
    }

    /// Restores previously suspended scrollback (`ScrollbackSnapshot::serialize`) ahead of any
    /// live scrollback and active screen state that accumulated while parked.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn restore_scrollback(&mut self, data: &[u8]) -> Result<(), String> {
        if data.len() < SCROLLBACK_SNAP_HEADER_LEN {
            return Err("suspended scrollback header truncated".into());
        }
        if &data[..4] != SCROLLBACK_SNAP_MAGIC {
            return Err("invalid suspended scrollback magic".into());
        }
        let version = u16::from_le_bytes([data[4], data[5]]);
        if version != SCROLLBACK_SNAP_VERSION {
            return Err(format!("unsupported suspended scrollback version {version}"));
        }
        let suspend_cols = u16::from_le_bytes([data[6], data[7]]).clamp(2, 2000);
        let suspend_rows = u16::from_le_bytes([data[8], data[9]]).clamp(1, 1000);
        let last_wrapped = data[10] & 1 != 0;
        let last_ended_leading_spacer = data[10] & 2 != 0;
        let snap_clustered = data[10] & 4 != 0;
        let vt_bytes = &data[SCROLLBACK_SNAP_HEADER_LEN..];

        let saved_last_output = self.last_output;
        let saved_pwd = self.vt.pwd();
        let saved_mode_2031 = self.vt.mode(vt::mode(2031, false));
        let saved_mode_2027 = self.vt.mode(vt::mode(2027, false));
        let saved_mode_2026 = self.vt.mode(M_SYNC);
        let saved_events = std::mem::take(&mut self.events);
        let saved_filter = std::mem::take(&mut self.filter);
        let saved_osc = std::mem::take(&mut self.osc);
        let saved_scroll_hint = self.scroll_hint.take();
        let saved_scroll_hint_seq = self.scroll_hint_seq;
        let saved_programs = std::mem::take(&mut self.programs);
        let saved_shell_path = self.shell_path.take();
        let saved_shell_token = self.shell_token.take();
        let saved_clipboard_load = self.clipboard_load.take();
        let saved_modify_other_keys_2 = self.vt.modify_other_keys_2();
        let saved_sync_since = self.sync_since.take();
        let saved_resize_hold = self.resize_hold.take();
        let saved_resize_redraw_ready = self.resize_redraw_ready;
        let saved_focused = self.focused;
        let saved_search = self.search.take();
        let saved_title = self.title.clone();
        let saved_titles = std::mem::take(&mut self.titles);

        let live_snap = self.capture_attach_snapshot();
        #[cfg(feature = "flow-cards")]
        let saved_next_flow_seq = self.next_flow_seq;
        #[cfg(not(feature = "flow-cards"))]
        let saved_next_plain_flow_seq = self.next_plain_flow_seq;
        let live_row0 = live_snap.primary_rows.first();
        let live_row0_empty =
            live_row0.is_none_or(|r| !r.row.wrapped && exported_cells(&r.row) == 0);
        let live_row0_starts_wide = live_row0
            .and_then(|r| r.row.cells.first())
            .is_some_and(|c| c.wide == Width::Wide);
        let target_cols = self.size.cols.max(2);
        let target_rows = self.size.rows.max(1);
        let size_changed = (suspend_cols, suspend_rows) != (target_cols, target_rows);
        let need_join_break = last_wrapped
            && (size_changed
                || !self.scrollback_join_intact
                || live_row0_empty
                || (last_ended_leading_spacer && !live_row0_starts_wide));
        let live_bytes = live_snap.serialize();

        // Drop all `vt::Tracked` handles strictly before replacing `self.vt` so they
        // never outlive the `Vt` instance they reference (UAF safety invariant).
        self.blocks.clear();
        self.clear_flow_cards();
        self.active_block_start_id = u64::MAX;
        self.pending_command_line = None;
        self.pending_lens_command_line = None;
        self.folded_display_offset = None;
        self.scrollback_top_pin = None;
        #[cfg(feature = "flow-cards")]
        {
            self.flow_scrollback_top_pin = None;
        }
        #[cfg(not(feature = "flow-cards"))]
        {
            self.flow_plain_scrollback_top_pin = None;
        }
        self.zero_scrollback_ref = None;
        self.zero_sb_scrolled_total = 0;
        self.fold_generation = self.fold_generation.wrapping_add(1);
        self.bump_blocks_generation();
        self.blocks_layout_state = BlocksLayoutState::empty(self.rows);
        self.folded_cache_key = None;
        self.prompt_start = None;
        self.input_start = None;

        let mut new_vt = Vt::new(suspend_cols, suspend_rows, self.cfg.scrollback);
        new_vt.resize(
            suspend_cols,
            suspend_rows,
            self.size.cell_width as u32,
            self.size.cell_height as u32,
        );
        self.vt = new_vt;
        self.cols = suspend_cols as usize;
        self.rows = suspend_rows as usize;
        self.apply_theme();
        self.apply_cursor();
        self.apply_graphics();
        self.filter = StreamFilter::new();
        self.scroll_region = None;
        self.mouse_format = MouseFormat::X10;
        self.at_prompt = false;
        self.alt_screen = false;

        self.vt.write(if snap_clustered {
            b"\x1b[?2027h"
        } else {
            b"\x1b[?2027l"
        });
        self.replay_segment(vt_bytes, None, 0, false, false);
        if size_changed {
            self.vt.resize(
                target_cols,
                target_rows,
                self.size.cell_width as u32,
                self.size.cell_height as u32,
            );
            self.cols = target_cols as usize;
            self.rows = target_rows as usize;
        }
        if need_join_break {
            self.advance(b"\r\n");
        }
        if saved_mode_2027 != snap_clustered {
            self.vt
                .write(if saved_mode_2027 { b"\x1b[?2027h" } else { b"\x1b[?2027l" });
        }
        let live_origin = u32::try_from(
            self.vt
                .history()
                .saturating_add(self.vt.cursor().1 as usize),
        )
        .ok()
        .and_then(|y| self.vt.track(0, y));
        // For an intact soft-wrap or leading-spacer wide-char join, live row 0 materializes on
        // the row after the pinned last parked row.
        let live_origin_row_offset = usize::from(last_wrapped && !need_join_break);
        self.replay_segment(&live_bytes, live_origin, live_origin_row_offset, true, false);
        #[cfg(feature = "flow-cards")]
        {
            let max_seq = self.flow_cards.iter().map(|c| c.seq).max().unwrap_or(0);
            self.next_flow_seq = saved_next_flow_seq.max(max_seq.saturating_add(1));
        }
        #[cfg(not(feature = "flow-cards"))]
        {
            let max_seq = self.flow_plain_cards.iter().map(|c| c.seq).max().unwrap_or(0);
            self.next_plain_flow_seq = saved_next_plain_flow_seq.max(max_seq.saturating_add(1));
        }

        self.blocks.clear();
        self.active_block_start_id = u64::MAX;
        self.pending_command_line = None;
        self.pending_lens_command_line = None;
        self.folded_display_offset = None;
        self.scrollback_top_pin = None;
        self.last_output = saved_last_output;
        self.filter = saved_filter;
        self.osc = saved_osc;
        self.scroll_hint = saved_scroll_hint;
        self.scroll_hint_seq = saved_scroll_hint_seq;
        self.programs = saved_programs;
        self.shell_path = saved_shell_path;
        self.shell_token = saved_shell_token;
        self.clipboard_load = saved_clipboard_load;
        self.resize_hold = saved_resize_hold;
        self.resize_redraw_ready = saved_resize_redraw_ready;
        self.focused = saved_focused;
        self.search = saved_search.map(|mut s| {
            s.focused = None;
            s
        });
        self.title = saved_title;
        self.titles = saved_titles;
        self.events = saved_events;

        if !saved_pwd.is_empty() {
            let clean_pwd = saved_pwd.replace(['\x07', '\x1b'], "");
            self.vt.write(format!("\x1b]7;{clean_pwd}\x07").as_bytes());
        }
        if saved_modify_other_keys_2 {
            self.vt.write(b"\x1b[>4;2m");
        }
        if saved_mode_2031 {
            self.vt.write(b"\x1b[?2031h");
        }
        self.vt.write(if saved_mode_2027 {
            b"\x1b[?2027h"
        } else {
            b"\x1b[?2027l"
        });
        if saved_mode_2026 {
            self.vt.write(b"\x1b[?2026h");
        }
        self.sync_since = if self.vt.mode(M_SYNC) {
            saved_sync_since
        } else {
            None
        };
        let _ = std::mem::take(self.vt.effects());

        self.scrollback_cleared = false;
        self.scrollback_join_intact = false;
        let _ = self.filter.take_scrollback_cleared();
        let _ = self.filter.take_broke_scroll_boundary();
        self.render = vt::Render::new();
        self.frame_rows.clear();
        self.alt_screen = self.vt.is_alt_screen();
        self.reconcile_flow_cards();
        self.sync_flow_layout_generation();
        self.generation += 1;
        Ok(())
    }

    pub fn capture_attach_snapshot(&mut self) -> AttachSnapshot {
        let alt = self.is_alt_screen();
        let alt_rows =
            alt.then(|| (0..self.rows as i32).map(|line| self.read_row(line)).collect());
        let saved_cursor = alt.then(|| self.vt.saved_primary_cursor()).flatten();
        if alt {
            // Look at the primary screen (mode 47 switches screens without clearing either; it
            // carries the cursor across, and back unchanged).
            self.vt.write(b"\x1b[?47l");
        }
        let history = self.vt.history();
        let screen = self.rows;
        let total_rows = history + screen;
        let top = -(history as i32);
        let (primary_rows, _) = self.capture_primary_rows(top, total_rows);
        #[cfg(feature = "flow-cards")]
        let flow_cards = self.capture_primary_flow_cards(total_rows);
        let clustered = self.vt.mode(vt::mode(2027, false));
        let on_screen = |row: usize| (row >= history && row - history < screen).then(|| row - history);
        let prompt = Self::tracked_row(&self.prompt_start)
            .and_then(on_screen)
            .map(|start_row| AttachPrompt {
                start_row,
                redraws: self.shell_redraws,
                input: self
                    .input_start
                    .as_ref()
                    .and_then(|t| t.screen_point())
                    .and_then(|(x, y)| on_screen(y as usize).map(|row| (x, row))),
                at_prompt: self.at_prompt,
            });
        let primary_cursor = saved_cursor
            .map(|(col, row)| Point::new(row as i32, col as usize))
            .unwrap_or_else(|| self.cursor_point());
        if alt {
            self.vt.write(b"\x1b[?47h");
        }
        self.collect_events();
        let mode = self.mode();
        let cursor = self.cursor_point();
        let scroll_region = self.scroll_region;
        let cursor_style_pen = Pen::from_style(&self.vt.cursor_style());
        let mouse_format = self.mouse_format;
        let mouse_modes = MOUSE_FORMATS.map(|(_, m, _)| self.vt.mode(m));
        self.render.update(&self.vt);
        let rc = self.render.cursor();
        let cursor_style_code = if self.cursor_follows_default(rc.style) {
            0
        } else {
            let steady = match rc.style {
                vt::CursorVisual::BAR => 6,
                vt::CursorVisual::UNDERLINE => 4,
                _ => 2,
            };
            steady - u8::from(rc.blinking)
        };
        let (palette, defaults) = (self.vt.palette(), self.vt.default_palette());
        let mut palette_overrides = Vec::new();
        for i in 0..256usize {
            if palette[i] != defaults[i] {
                palette_overrides.push((i, palette[i]));
            }
        }
        let mut color_overrides = Vec::new();
        for (current, default, osc) in [
            (self.vt.fg(), self.vt.default_fg(), 10u8),
            (self.vt.bg(), self.vt.default_bg(), 11u8),
            (self.vt.cursor_color(), self.vt.default_cursor_color(), 12u8),
        ] {
            if let Some(c) = current
                && current != default
            {
                color_overrides.push((osc, c));
            }
        }
        let title = self.title.clone();
        let active_block = self
            .blocks
            .iter()
            .rev()
            .find(|b| b.phase != BlockPhase::Finished)
            .map(|b| AttachActiveBlock {
                id: b.id,
                phase: b.phase,
                prompt_row: b
                    .prompt_anchor
                    .as_ref()
                    .and_then(|t| t.screen_point())
                    .map(|(_, y)| y as usize),
                cmd_end: b
                    .command_end_anchor
                    .as_ref()
                    .and_then(|t| t.screen_point())
                    .map(|(x, y)| (y as usize, x as usize)),
                output_row: b
                    .output_anchor
                    .as_ref()
                    .and_then(|t| t.screen_point())
                    .map(|(_, y)| y as usize),
                inline_output_col: b.inline_output_col,
                pre_c_tail_hash: b.pre_c_tail_hash,
                command_line: b.command_line.clone(),
                has_output: b.has_output,
                used_alt_screen: b.used_alt_screen,
            });
        let replay_blocks: Vec<AttachBlock> = self
            .blocks
            .iter()
            .filter(|b| b.phase == BlockPhase::Finished)
            .filter_map(|b| {
                let res = b.resolve_anchors(total_rows)?;
                Some(AttachBlock {
                    id: b.id,
                    prompt_row: res.prompt_abs,
                    cmd_end_row: res.command_end_abs,
                    cmd_end_col: res.command_end_col,
                    output_row: res.output_abs,
                    end_row: res.end_abs,
                    inline_output_col: b.inline_output_col,
                    has_output: b.has_output,
                    exit_code: b.exit_code,
                })
            })
            .collect();
        AttachSnapshot {
            alt_rows,
            primary_rows,
            clustered,
            total_rows,
            prompt,
            next_block_id: self.next_block_id.max(1),
            active_block,
            replay_blocks,
            primary_cursor,
            scroll_region,
            mode,
            cursor,
            cursor_style_pen,
            mouse_format,
            mouse_modes,
            cursor_style_code,
            palette_overrides,
            color_overrides,
            title,
            #[cfg(feature = "flow-cards")]
            flow_cards,
        }
    }

    /// Replay previously serialized history (session restore / attach snapshot).
    pub fn replay(&mut self, bytes: &[u8]) {
        // Through the stream filter, so prompt marks (OSC 133) and the scroll region apply.
        let idle_since = self.last_output;
        self.replay_segment(bytes, None, 0, false, true);
        self.last_output = idle_since;
        // Responses to queries embedded in old output must not reach the new shell.
        self.events.retain(|e| !matches!(e, TermEvent::PtyWrite(_)));
        self.generation += 1;
    }

    /// Replay previously serialized state while preserving captured flow-card ordinals and
    /// advancing `next_flow_seq` beyond the retained maximum (used when merging live and parked
    /// snapshots during persistent scrollback autosave).
    pub fn replay_preserving_flow_seq(&mut self, bytes: &[u8]) {
        let idle_since = self.last_output;
        self.replay_segment(bytes, None, 0, false, false);
        self.last_output = idle_since;
        self.events.retain(|e| !matches!(e, TermEvent::PtyWrite(_)));
        self.generation += 1;
    }

    fn replay_segment(
        &mut self,
        bytes: &[u8],
        origin_pin: Option<vt::Tracked>,
        origin_row_offset: usize,
        merge_existing: bool,
        reassign_seq: bool,
    ) {
        let base_fallback = self.vt.history();
        self.in_replay = true;
        self.pending_replay_flow_meta = None;
        self.pending_replay_anchor = None;
        self.replay_flow_ctx = Some(ReplayFlowCtx {
            origin_pin,
            origin_row_offset,
            base_fallback,
            merge_existing,
            reassign_seq,
        });
        #[cfg(feature = "flow-cards")]
        self.pending_replay_flow_cards.clear();
        #[cfg(not(feature = "flow-cards"))]
        self.pending_replay_plain_cards.clear();

        self.advance(bytes);

        self.flush_replay_flow_cards(None);
        self.in_replay = false;
        self.pending_replay_flow_meta = None;
        self.pending_replay_anchor = None;
        self.replay_flow_ctx = None;
    }

    fn flush_replay_flow_cards(&mut self, anchor_row_count: Option<usize>) {
        let (base_y, merge_existing, reassign_seq) = match self.replay_flow_ctx.as_ref() {
            Some(ctx) => (
                ctx.origin_pin
                    .as_ref()
                    .and_then(vt::Tracked::screen_point)
                    .map_or(ctx.base_fallback, |(_, y)| {
                        (y as usize).saturating_add(ctx.origin_row_offset)
                    }),
                ctx.merge_existing,
                ctx.reassign_seq,
            ),
            None => (self.vt.history(), false, true),
        };

        #[cfg(feature = "flow-cards")]
        {
            let mut deferred = std::mem::take(&mut self.pending_replay_flow_cards);
            if deferred.is_empty() {
                return;
            }
            deferred.sort_by_key(|(_, ord, ..)| *ord);
            let alt = self.is_alt_screen();
            if alt {
                self.vt.write(b"\x1b[?47l");
            }
            let last_abs_y = self.vt.history().saturating_add(self.vt.cursor().1 as usize);
            let max_valid_y = self.total_rows().saturating_sub(1);
            let mut anchored = Vec::with_capacity(deferred.len());
            for (row, ord, spec, nodes_json, canonical) in deferred {
                let abs_y = if let Some(total_src_rows) = anchor_row_count {
                    if total_src_rows == 0 {
                        continue;
                    }
                    let Some(dist_from_end) = (total_src_rows - 1).checked_sub(row) else {
                        continue;
                    };
                    let Some(mapped) = last_abs_y.checked_sub(dist_from_end) else {
                        continue;
                    };
                    mapped.min(max_valid_y)
                } else {
                    base_y.saturating_add(row).min(max_valid_y)
                };
                let Some(anchor) = u32::try_from(abs_y).ok().and_then(|y| self.vt.track(0, y))
                else {
                    continue;
                };
                anchored.push(FlowCard {
                    seq: ord,
                    id: spec.id,
                    title: spec.title,
                    icon: spec.icon,
                    nodes_json,
                    canonical_json: canonical,
                    anchor,
                });
            }
            if merge_existing || !self.flow_cards.is_empty() {
                self.flow_cards.retain(|c| c.anchor.has_value());
                for c in anchored {
                    self.flow_cards.push_back(c);
                }
                let mut all: Vec<FlowCard> = self.flow_cards.drain(..).collect();
                all.sort_by_key(|c| c.seq);
                while all.len() > FLOW_MAX_CARDS {
                    all.remove(0);
                }
                self.flow_cards = all.into();
            } else {
                while anchored.len() > FLOW_MAX_CARDS {
                    anchored.remove(0);
                }
                self.flow_cards = anchored.into();
            }
            if reassign_seq {
                let mut next = 1u64;
                for c in &mut self.flow_cards {
                    c.seq = next;
                    next = next.saturating_add(1);
                }
                self.next_flow_seq = next;
            } else {
                let max_seq = self.flow_cards.iter().map(|c| c.seq).max().unwrap_or(0);
                self.next_flow_seq = self.next_flow_seq.max(max_seq.saturating_add(1));
            }
            // Capture the primary history head pin before returning to the alternate screen.
            if !self.flow_cards.is_empty() && self.cfg.scrollback > 0 {
                self.flow_scrollback_top_pin = self.vt.track(0, 0);
            } else {
                self.flow_scrollback_top_pin = None;
            }
            if alt {
                self.vt.write(b"\x1b[?47h");
            }
            self.collect_events();
            if !alt {
                self.flow_layout_state = self.current_flow_layout_state();
            }
            self.bump_flow_generation();
        }

        #[cfg(not(feature = "flow-cards"))]
        {
            let mut deferred = std::mem::take(&mut self.pending_replay_plain_cards);
            if deferred.is_empty() {
                return;
            }
            deferred.sort_by_key(|(_, ord, _)| *ord);
            let alt = self.is_alt_screen();
            if alt {
                self.vt.write(b"\x1b[?47l");
            }
            let last_abs_y = self.vt.history().saturating_add(self.vt.cursor().1 as usize);
            let max_valid_y = self.total_rows().saturating_sub(1);
            let mut anchored = Vec::with_capacity(deferred.len());
            for (row, ord, text) in deferred {
                let abs_y = if let Some(total_src_rows) = anchor_row_count {
                    if total_src_rows == 0 {
                        continue;
                    }
                    let Some(dist_from_end) = (total_src_rows - 1).checked_sub(row) else {
                        continue;
                    };
                    let Some(mapped) = last_abs_y.checked_sub(dist_from_end) else {
                        continue;
                    };
                    mapped.min(max_valid_y)
                } else {
                    base_y.saturating_add(row).min(max_valid_y)
                };
                let Some(anchor) = u32::try_from(abs_y).ok().and_then(|y| self.vt.track(0, y))
                else {
                    continue;
                };
                anchored.push(PlainFlowCard {
                    seq: ord,
                    text,
                    anchor,
                });
            }
            if merge_existing || !self.flow_plain_cards.is_empty() {
                self.flow_plain_cards.retain(|c| c.anchor.has_value());
                for c in anchored {
                    self.flow_plain_cards.push_back(c);
                }
                let mut all: Vec<PlainFlowCard> = self.flow_plain_cards.drain(..).collect();
                all.sort_by_key(|c| c.seq);
                while all.len() > FLOW_MAX_CARDS {
                    all.remove(0);
                }
                self.flow_plain_cards = all.into();
            } else {
                while anchored.len() > FLOW_MAX_CARDS {
                    anchored.remove(0);
                }
                self.flow_plain_cards = anchored.into();
            }
            if reassign_seq {
                let mut next = 1u64;
                for c in &mut self.flow_plain_cards {
                    c.seq = next;
                    next = next.saturating_add(1);
                }
                self.next_plain_flow_seq = next;
            } else {
                let max_seq = self.flow_plain_cards.iter().map(|c| c.seq).max().unwrap_or(0);
                self.next_plain_flow_seq = self.next_plain_flow_seq.max(max_seq.saturating_add(1));
            }
            // Capture the primary history head pin before returning to the alternate screen.
            if !self.flow_plain_cards.is_empty() && self.cfg.scrollback > 0 {
                self.flow_plain_scrollback_top_pin = self.vt.track(0, 0);
            } else {
                self.flow_plain_scrollback_top_pin = None;
            }
            if alt {
                self.vt.write(b"\x1b[?47h");
            }
            self.collect_events();
            if !alt {
                self.flow_plain_layout_state = self.current_plain_flow_layout_state();
            }
            self.bump_plain_flow_generation();
        }
    }

    /// Screen text (visible lines), used for agent detection.
    pub fn screen_text(&self) -> String {
        self.export_lines(0, self.rows as i32 - 1, false)
            .into_iter()
            .map(|(t, _)| t)
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Returns `true` when any cell on the visible screen has SGR 8 (`A_HIDDEN`) set.
    pub fn has_concealed_cells(&self) -> bool {
        for line in 0..self.rows as i32 {
            let row = self.read_row(line);
            if row.cells.iter().any(|c| c.pen.attrs & A_HIDDEN != 0) {
                return true;
            }
        }
        false
    }

    /// Write text directly into the terminal as if the program printed it.
    pub fn print(&mut self, text: &str) {
        self.vt.write(text.as_bytes());
        self.collect_events();
        self.after_write();
        self.generation += 1;
    }

    // -----------------------------------------------------------------------------------------
    // Copy Mode
    // -----------------------------------------------------------------------------------------

    fn track_copy_point(&self, p: CopyPoint) -> Option<vt::Tracked> {
        let x = u16::try_from(p.col).ok()?;
        let y = u32::try_from(p.row).ok()?;
        self.vt.track(x, y)
    }

    fn build_copy_session(&self, mode: CopyMode) -> CopyModeSession {
        let total = self.total_rows();
        let history = self.vt.history();
        let ref_row = if history > 0 {
            Some(history - 1)
        } else if self.scroll_region.is_none() {
            total.checked_sub(1)
        } else {
            None
        };
        let ref_pin = ref_row.and_then(|r| self.track_copy_point(CopyPoint::new(r, 0)));
        CopyModeSession {
            cursor_pin: self.track_copy_point(mode.cursor()),
            viewport_pin: self.track_copy_point(CopyPoint::new(mode.viewport_top_row(), 0)),
            anchor_pin: mode.selection_anchor().and_then(|a| self.track_copy_point(a)),
            search_origin_pin: mode.search_origin().and_then(|o| self.track_copy_point(o)),
            ref_pin,
            ref_row,
            last_cols: self.cols,
            last_rows: self.rows,
            last_total_rows: total,
            mode,
        }
    }

    fn sync_copy_mode_viewport_from_vt(&mut self) {
        let history = self.vt.history();
        let top = history.saturating_sub(self.display_offset());
        if let Some(mut session) = self.copy_mode.take() {
            session.mode.set_viewport_top(self, top);
            session.viewport_pin =
                self.track_copy_point(CopyPoint::new(session.mode.viewport_top_row(), 0));
            self.copy_mode = Some(session);
        }
    }

    fn sync_copy_mode_after_vt_change(&mut self) {
        let Some(mut session) = self.copy_mode.take() else {
            return;
        };
        let old_cursor = session.mode.cursor();
        let old_top = session.mode.viewport_top_row();
        let old_anchor = session.mode.selection_anchor();
        let new_total = self.total_rows();
        let evicted = if self.cols == session.last_cols
            && self.rows == session.last_rows
            && let Some(old_ref) = session.ref_row
        {
            match session.ref_pin.as_ref().and_then(|p| p.screen_point()) {
                Some((_, y)) => old_ref.saturating_sub(y as usize),
                None => old_ref + 1,
            }
        } else {
            0
        };

        let (new_cursor, cursor_changed) = match session
            .cursor_pin
            .as_ref()
            .and_then(|p| p.screen_point())
        {
            Some((x, y)) => {
                let p = CopyPoint::new(y as usize, x as usize);
                (p, p != old_cursor)
            }
            None => (CopyPoint::new(0, 0), true),
        };
        let (new_top, top_changed) = match session
            .viewport_pin
            .as_ref()
            .and_then(|p| p.screen_point())
        {
            Some((_, y)) => {
                let t = y as usize;
                (t, t != old_top)
            }
            None => (0, true),
        };
        let (new_anchor, drop_selection, anchor_changed) = if let Some(prev_a) = old_anchor {
            if prev_a.row < evicted {
                (None, true, true)
            } else {
                match session
                    .anchor_pin
                    .as_ref()
                    .and_then(|p| p.screen_point())
                {
                    Some((x, y)) => {
                        let a = CopyPoint::new(y as usize, x as usize);
                        (Some(a), false, a != prev_a)
                    }
                    None => (None, true, true),
                }
            }
        } else {
            (None, false, false)
        };
        let new_search_origin = if session.mode.search_origin().is_some() {
            Some(
                session
                    .search_origin_pin
                    .as_ref()
                    .and_then(|p| p.screen_point())
                    .map_or(CopyPoint::new(0, 0), |(x, y)| {
                        CopyPoint::new(y as usize, x as usize)
                    }),
            )
        } else {
            None
        };

        let recompute_search = self.cols != session.last_cols
            || self.rows != session.last_rows
            || new_total != session.last_total_rows
            || evicted > 0
            || cursor_changed
            || top_changed
            || anchor_changed;

        session.mode.reanchor(
            self,
            new_cursor,
            new_top,
            new_anchor,
            drop_selection,
            new_search_origin,
            recompute_search,
        );
        let target_offset = self.vt.history().saturating_sub(session.mode.viewport_top_row());
        self.set_display_offset(target_offset as i64);
        self.copy_mode = Some(self.build_copy_session(session.mode));
    }

    /// Enters keyboard Copy Mode (or returns the current snapshot if already active), placing
    /// the copy cursor at the terminal cursor when visible or at the bottom of the viewport.
    pub fn enter_copy_mode(&mut self) -> CopyModeSnapshot {
        if let Some(mut session) = self.copy_mode.take() {
            session.mode.clamp_to_grid(self);
            let target_offset = self.vt.history().saturating_sub(session.mode.viewport_top_row());
            self.set_display_offset(target_offset as i64);
            let snap = session.mode.snapshot(self);
            self.copy_mode = Some(self.build_copy_session(session.mode));
            return snap;
        }
        if self.fold_projection_active() {
            let cur_off = self.folded_display_offset.unwrap_or(0);
            let phys_top = if cur_off == 0 {
                self.vt.history()
            } else {
                let proj = self.fold_projection();
                let proj_hist = proj.projected_history(self.rows);
                let clamped_off = cur_off.min(proj_hist);
                let proj_top = proj_hist.saturating_sub(clamped_off);
                match proj.row_at(proj_top) {
                    ProjectedRow::Physical(p) => p,
                    ProjectedRow::Summary {
                        physical_first_hidden,
                        ..
                    } => physical_first_hidden,
                    ProjectedRow::Blank => self.vt.history(),
                }
            };
            self.folded_display_offset = None;
            let vt_offset = self.vt.history().saturating_sub(phys_top);
            self.set_vt_display_offset(vt_offset as i64);
            self.fold_generation = self.fold_generation.wrapping_add(1);
            self.bump_blocks_generation();
            self.frame_rows.clear();
            self.folded_cache_key = None;
        }
        let history = self.vt.history();
        let offset = self.vt_display_offset();
        let viewport_top = history.saturating_sub(offset);
        let cpoint = self.cursor_point();
        let abs_cursor_row = (history as i64 + cpoint.line as i64).max(0) as usize;
        let vis_end = viewport_top + self.rows.max(1);
        let initial_row = if (viewport_top..vis_end).contains(&abs_cursor_row) {
            abs_cursor_row
        } else {
            vis_end.saturating_sub(1)
        };
        let cm = CopyMode::new(self, CopyPoint::new(initial_row, cpoint.col), viewport_top);
        let target_offset = history.saturating_sub(cm.viewport_top_row());
        self.set_vt_display_offset(target_offset as i64);
        self.sync_flow_layout_generation();
        let snap = cm.snapshot(self);
        self.copy_mode = Some(self.build_copy_session(cm));
        self.generation += 1;
        snap
    }

    fn resume_fold_after_copy_mode(&mut self) {
        if self.fold_projection_active() {
            let vt_offset = self.vt_display_offset();
            let proj = self.fold_projection();
            let proj_hist = proj.projected_history(self.rows);
            self.folded_display_offset = Some(if vt_offset == 0 {
                0
            } else {
                let phys_top = self.vt.history().saturating_sub(vt_offset);
                let proj_top = proj.physical_to_projected(phys_top);
                proj_hist.saturating_sub(proj_top).min(proj_hist)
            });
            self.fold_generation = self.fold_generation.wrapping_add(1);
            self.bump_blocks_generation();
            self.frame_rows.clear();
            self.folded_cache_key = None;
            self.sync_flow_layout_generation();
        }
    }

    /// Exits Copy Mode if active. Returns whether it was active.
    pub fn exit_copy_mode(&mut self) -> bool {
        if self.copy_mode.take().is_some() {
            self.resume_fold_after_copy_mode();
            self.generation += 1;
            true
        } else {
            false
        }
    }

    pub fn is_copy_mode(&self) -> bool {
        self.copy_mode.is_some()
    }

    pub fn copy_mode(&self) -> Option<&CopyMode> {
        self.copy_mode.as_ref().map(|s| &s.mode)
    }

    pub fn copy_mode_view(&self) -> Option<CopyModeView> {
        self.copy_mode.as_ref().map(|s| s.mode.view(self))
    }

    pub fn copy_mode_snapshot(&self) -> Option<CopyModeSnapshot> {
        self.copy_mode.as_ref().map(|s| s.mode.snapshot(self))
    }

    /// Dispatches a [`CopyKey`] to the active Copy Mode session and syncs viewport scroll.
    pub fn copy_mode_key(&mut self, key: CopyKey) -> CopyOutcome {
        let Some(mut session) = self.copy_mode.take() else {
            return CopyOutcome::Ignored;
        };
        let outcome = session.mode.handle_key(self, key);
        match &outcome {
            CopyOutcome::Ignored => {
                self.copy_mode = Some(session);
            }
            CopyOutcome::Handled => {
                let history = self.vt.history();
                let target_offset = history.saturating_sub(session.mode.viewport_top_row());
                self.set_display_offset(target_offset as i64);
                self.copy_mode = Some(self.build_copy_session(session.mode));
                self.generation += 1;
            }
            CopyOutcome::Exit | CopyOutcome::Yank(_) => {
                self.resume_fold_after_copy_mode();
                self.generation += 1;
            }
        }
        outcome
    }

    /// Dispatches a [`KeyEvent`] to the active Copy Mode session and syncs viewport scroll.
    pub fn copy_mode_key_event(&mut self, ev: &KeyEvent) -> CopyOutcome {
        match CopyKey::from_key_event(ev) {
            Some(k) => self.copy_mode_key(k),
            None => CopyOutcome::Ignored,
        }
    }
}

impl CopyGrid for Terminal {
    fn cols(&self) -> usize {
        self.cols
    }

    fn viewport_rows(&self) -> usize {
        self.rows
    }

    fn total_rows(&self) -> usize {
        self.vt.history() + self.rows
    }

    fn copy_row(&self, abs_row: usize) -> CopyRow {
        let mut out = CopyRow {
            cells: Vec::with_capacity(self.cols),
            wrapped: false,
        };
        self.fill_copy_row(abs_row, &mut out);
        out
    }

    fn fill_copy_row(&self, abs_row: usize, out: &mut CopyRow) {
        let Some(r0) = u32::try_from(abs_row)
            .ok()
            .and_then(|y| self.vt.screen_ref(0, y))
        else {
            out.cells.clear();
            out.cells.resize_with(self.cols, CopyCell::blank);
            out.wrapped = false;
            return;
        };
        let mut hidden_styles = PageStyleCache::new();
        self.fill_copy_row_at(&r0, out, &mut hidden_styles);
    }

    fn for_each_copy_row(&self, mut f: impl FnMut(usize, &CopyRow) -> bool) {
        let total = self.total_rows();
        if total == 0 {
            return;
        }
        const COPY_ROW_BATCH: usize = 256;
        let history = self.vt.history();
        let mut row = CopyRow {
            cells: Vec::with_capacity(self.cols),
            wrapped: false,
        };
        let mut hidden_styles = PageStyleCache::new();
        let mut batch_start = 0usize;
        while batch_start < total {
            let batch_end = (batch_start + COPY_ROW_BATCH).min(total);
            let batch_refs = if batch_start >= history {
                u32::try_from(batch_start - history)
                    .ok()
                    .zip(u32::try_from(batch_end - 1 - history).ok())
                    .and_then(|(sy, ey)| self.vt.active_row_refs(sy, ey))
            } else {
                u32::try_from(batch_start)
                    .ok()
                    .zip(u32::try_from(batch_end - 1).ok())
                    .and_then(|(sy, ey)| self.vt.row_refs(sy, ey))
            };
            for (offset, abs_row) in (batch_start..batch_end).enumerate() {
                let r0 = batch_refs
                    .as_ref()
                    .and_then(|refs| refs.get(offset))
                    .copied()
                    .or_else(|| {
                        if abs_row >= history {
                            u32::try_from(abs_row - history)
                                .ok()
                                .and_then(|y| self.vt.active_ref(0, y))
                        } else {
                            u32::try_from(abs_row)
                                .ok()
                                .and_then(|y| self.vt.screen_ref(0, y))
                        }
                    });
                match r0 {
                    Some(r0) => self.fill_copy_row_at(&r0, &mut row, &mut hidden_styles),
                    None => {
                        row.cells.clear();
                        row.cells.resize_with(self.cols, CopyCell::blank);
                        row.wrapped = false;
                    }
                }
                if !f(abs_row, &row) {
                    return;
                }
            }
            batch_start = batch_end;
        }
    }
}

impl Terminal {
    fn fill_copy_row_at(
        &self,
        r0: &GridRef,
        out: &mut CopyRow,
        hidden_styles: &mut PageStyleCache<bool>,
    ) {
        hidden_styles.reset_if_page_changed(r0.node);
        out.cells.clear();
        out.cells.reserve(self.cols);
        let mut last_raw = None;
        for x in 0..self.cols {
            let r = GridRef { x: x as u16, ..*r0 };
            let c = match vt::raw_cell(&r) {
                Some(raw) => match last_raw {
                    Some((prev, decoded)) if prev == raw => decoded,
                    _ => {
                        let decoded = vt::decode_plain_cell(raw);
                        last_raw = Some((raw, decoded));
                        decoded
                    }
                },
                None => vt::PlainCell::default(),
            };
            let hidden = if c.has_styling {
                hidden_styles.get_or_insert_with(c.style_id, || {
                    vt::style(&r).flags & ghostty_vt_rs_sys::STYLE_FLAG_INVISIBLE != 0
                })
            } else {
                false
            };
            // Blank concealed (SGR 8) and image-placeholder cells before Copy Mode sees them.
            let (ch, zw) = if hidden {
                (' ', Vec::new())
            } else if c.tag == vt::TAG_GRAPHEME {
                let graphemes = vt::graphemes(&r);
                let base = graphemes
                    .first()
                    .copied()
                    .or_else(|| char::from_u32(c.codepoint))
                    .unwrap_or(' ');
                let ch = if c.codepoint == 0 { ' ' } else { base };
                if ch == crate::placeholder::PLACEHOLDER {
                    (' ', Vec::new())
                } else {
                    (
                        ch,
                        graphemes.get(1..).map(<[char]>::to_vec).unwrap_or_default(),
                    )
                }
            } else {
                let ch = if c.codepoint == 0 {
                    ' '
                } else {
                    char::from_u32(c.codepoint).unwrap_or(' ')
                };
                if ch == crate::placeholder::PLACEHOLDER {
                    (' ', Vec::new())
                } else {
                    (ch, Vec::new())
                }
            };
            out.cells.push(CopyCell {
                ch,
                zw,
                width: match c.wide {
                    vt::WIDE => CopyCellWidth::Wide,
                    vt::SPACER_TAIL => CopyCellWidth::Spacer,
                    vt::SPACER_HEAD => CopyCellWidth::LeadingSpacer,
                    _ => CopyCellWidth::Narrow,
                },
                hidden,
            });
        }
        out.wrapped = vt::row_wrapped(r0);
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct BlocksLayoutState {
    history: usize,
    zero_sb_scrolled_total: u64,
    rows: usize,
    running_cursor: Option<(u16, u16, bool)>,
    active_blocks_digest: u64,
}

impl BlocksLayoutState {
    fn empty(rows: usize) -> Self {
        Self {
            history: 0,
            zero_sb_scrolled_total: 0,
            rows,
            running_cursor: None,
            active_blocks_digest: 0,
        }
    }
}

#[cfg(feature = "flow-cards")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct FlowLayoutState {
    history: usize,
    cols: usize,
    rows: usize,
    fold_generation: u64,
    display_offset: usize,
    prune_epoch: u64,
    active_positions_digest: u64,
}

#[cfg(feature = "flow-cards")]
impl FlowLayoutState {
    fn empty(cols: usize, rows: usize) -> Self {
        Self {
            history: 0,
            cols,
            rows,
            fold_generation: 0,
            display_offset: 0,
            prune_epoch: 0,
            active_positions_digest: 0,
        }
    }
}

#[cfg(not(feature = "flow-cards"))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct FlowPlainLayoutState {
    history: usize,
    cols: usize,
    rows: usize,
    display_offset: usize,
    prune_epoch: u64,
    active_positions_digest: u64,
}

#[cfg(not(feature = "flow-cards"))]
impl FlowPlainLayoutState {
    fn empty(cols: usize, rows: usize) -> Self {
        Self {
            history: 0,
            cols,
            rows,
            display_offset: 0,
            prune_epoch: 0,
            active_positions_digest: 0,
        }
    }
}

fn block_eviction_status(block: &CommandBlock) -> (bool, bool) {
    match block.phase {
        BlockPhase::Prompt => {
            let prompt_alive = block
                .prompt_anchor
                .as_ref()
                .is_some_and(vt::Tracked::has_value);
            (block.prompt_anchor.is_some() && !prompt_alive, !prompt_alive)
        }
        BlockPhase::Running => {
            let prompt_alive = block
                .prompt_anchor
                .as_ref()
                .is_some_and(vt::Tracked::has_value);
            let evicted = block.prompt_anchor.is_some()
                && !prompt_alive
                && block
                    .output_anchor
                    .as_ref()
                    .is_some_and(|t| !t.has_value());
            (evicted, !prompt_alive)
        }
        BlockPhase::Finished => {
            let evicted = if block.has_output {
                !block.end_anchor.as_ref().is_some_and(vt::Tracked::has_value)
            } else if let Some(out) = &block.output_anchor {
                !out.has_value()
            } else {
                block
                    .prompt_anchor
                    .as_ref()
                    .is_some_and(|t| !t.has_value())
            };
            let prompt_lost = !evicted
                && block.folded
                && !block
                    .prompt_anchor
                    .as_ref()
                    .is_some_and(vt::Tracked::has_value);
            (evicted, prompt_lost)
        }
    }
}

const PAGE_STYLE_CACHE_LEN: usize = 64;

/// Stack-allocated direct-mapped per-page style cache (`style_id` is local to each Ghostty page).
struct PageStyleCache<T: Copy + Default> {
    page: Option<*mut std::ffi::c_void>,
    epoch: u32,
    last: Option<(u16, T)>,
    slots: [(u32, u16, T); PAGE_STYLE_CACHE_LEN],
}

impl<T: Copy + Default> PageStyleCache<T> {
    #[inline]
    fn new() -> Self {
        Self {
            page: None,
            epoch: 1,
            last: None,
            slots: [(0, 0, T::default()); PAGE_STYLE_CACHE_LEN],
        }
    }

    #[inline]
    fn reset_if_page_changed(&mut self, node: *mut std::ffi::c_void) {
        if self.page != Some(node) {
            self.page = Some(node);
            self.last = None;
            self.epoch = self.epoch.wrapping_add(1);
            if self.epoch == 0 {
                for slot in &mut self.slots {
                    slot.0 = 0;
                }
                self.epoch = 1;
            }
        }
    }

    #[inline]
    fn get_or_insert_with(&mut self, style_id: u16, fetch: impl FnOnce() -> T) -> T {
        if style_id == 0 {
            return fetch();
        }
        if let Some((id, val)) = self.last
            && id == style_id
        {
            return val;
        }
        let slot = &mut self.slots[(style_id as usize) & (PAGE_STYLE_CACHE_LEN - 1)];
        if slot.0 == self.epoch && slot.1 == style_id {
            self.last = Some((style_id, slot.2));
            return slot.2;
        }
        let val = fetch();
        *slot = (self.epoch, style_id, val);
        self.last = Some((style_id, val));
        val
    }
}

#[derive(Clone, Copy, Default)]
struct PlainStyleInfo {
    hidden: bool,
    keeps_trailing_space: bool,
}

impl PlainStyleInfo {
    fn from_style(s: &vt::Style) -> Self {
        let hidden = s.flags & ghostty_vt_rs_sys::STYLE_FLAG_INVISIBLE != 0;
        let keeps_trailing_space = s.bg_color.tag != vt::COLOR_NONE
            || s.flags & ghostty_vt_rs_sys::STYLE_FLAG_INVERSE != 0
            || (s.flags & ghostty_vt_rs_sys::STYLE_UNDERLINE_MASK) != 0;
        Self {
            hidden,
            keeps_trailing_space,
        }
    }
}

struct FrameHighlight<'a> {
    history: usize,
    selection: Option<&'a SelRange>,
    copy_spans: &'a [CopySelectionSpan],
    matches: &'a [Match],
    focused_match: Option<&'a Match>,
}

/// How many of `row`'s cells an export writes: all of a soft-wrapped row, else up to the
/// trailing blank default cells.
fn exported_cells(row: &Row) -> usize {
    if row.wrapped {
        return row.cells.len();
    }
    let blank = |c: &GCell| {
        c.ch == ' '
            && c.pen.bg == Color::Default
            && c.pen.attrs & A_INVERSE == 0
            && c.pen.underline == UL_NONE
    };
    row.cells
        .iter()
        .rposition(|c| !blank(c))
        .map_or(0, |i| i + 1)
}

/// Text of the cells from `start` up to (not including) `end`.
fn text_between(rows: &mut Rows, start: Point, end: Point, zw: bool) -> String {
    let mut text = String::new();
    let mut p = start;
    while p < end {
        let cell = rows.cell(p);
        if cell.wide != Width::Spacer {
            if cell.pen.attrs & A_HIDDEN != 0 {
                text.push_str(if cell.wide == Width::Wide { "  " } else { " " });
            } else {
                text.push(cell.ch);
                if zw {
                    text.extend(cell.zw.iter());
                }
            }
        }
        match rows.next(p) {
            Some(n) => p = n,
            None => break,
        }
    }
    text
}

const MAX_VISIBLE_MATCHES: usize = 10_000;

/// Streams matches of `regex` in the logical lines overlapping `top..=bottom` (soft-wrapped
/// lines are searched as one), in order, without caching scrollback rows; stops when `on_match`
/// returns `false`.
fn for_each_match(
    t: &Terminal,
    regex: &regex::Regex,
    top: i32,
    bottom: i32,
    mut on_match: impl FnMut(Match) -> bool,
) {
    let top_limit = -i32::try_from(t.vt.history()).unwrap_or(i32::MAX);
    let last_line = t.rows as i32 - 1;
    let end = bottom.min(last_line);
    if top > end {
        return;
    }
    let mut line = top.max(top_limit);
    while line > top_limit && t.row_wrapped(line - 1) {
        line -= 1;
    }
    let base_line = line;
    let total_rows = (i64::from(end) - i64::from(base_line) + 1) as usize;
    let mut text = String::new();
    let mut at: Vec<(usize, Point)> = Vec::new();
    let mut hidden_styles = PageStyleCache::new();
    let mut last_raw = None;

    let mut scan_logical_line =
        |mut cur_line: i32, ref_base: i32, chunk_refs: Option<&[GridRef]>| -> (i32, bool) {
            text.clear();
            at.clear();
            loop {
                let r0 = chunk_refs
                    .and_then(|refs| {
                        usize::try_from(cur_line - ref_base)
                            .ok()
                            .and_then(|i| refs.get(i))
                    })
                    .copied()
                    .or_else(|| t.row_ref(cur_line));
                let wrapped = if let Some(r0) = r0 {
                    hidden_styles.reset_if_page_changed(r0.node);
                    for col in 0..t.cols {
                        let r = GridRef { x: col as u16, ..r0 };
                        let c = match vt::raw_cell(&r) {
                            Some(raw) => match last_raw {
                                Some((prev, decoded)) if prev == raw => decoded,
                                _ => {
                                    let decoded = vt::decode_plain_cell(raw);
                                    last_raw = Some((raw, decoded));
                                    decoded
                                }
                            },
                            None => vt::PlainCell::default(),
                        };
                        if c.wide == vt::SPACER_TAIL || c.wide == vt::SPACER_HEAD {
                            continue;
                        }
                        at.push((text.len(), Point::new(cur_line, col)));
                        let hidden = if c.has_styling {
                            hidden_styles.get_or_insert_with(c.style_id, || {
                                vt::style(&r).flags & ghostty_vt_rs_sys::STYLE_FLAG_INVISIBLE != 0
                            })
                        } else {
                            false
                        };
                        if hidden {
                            text.push_str(if c.wide == vt::WIDE { "  " } else { " " });
                        } else if c.tag == vt::TAG_GRAPHEME {
                            vt::push_graphemes(&r, c.codepoint, &mut text);
                        } else {
                            let ch = if c.codepoint == 0 {
                                ' '
                            } else {
                                char::from_u32(c.codepoint).unwrap_or(' ')
                            };
                            text.push(ch);
                        }
                    }
                    vt::row_wrapped(&r0)
                } else {
                    for col in 0..t.cols {
                        at.push((text.len(), Point::new(cur_line, col)));
                        text.push(' ');
                    }
                    false
                };
                cur_line += 1;
                if !wrapped || cur_line > last_line {
                    break;
                }
            }
            let point_at = |byte: usize| -> Point {
                let i = at.partition_point(|(b, _)| *b <= byte).saturating_sub(1);
                at[i].1
            };
            for m in regex.find_iter(&text) {
                if m.start() == m.end() {
                    continue;
                }
                let (s, e) = (point_at(m.start()), point_at(m.end() - 1));
                if e.line < top || s.line > bottom {
                    continue;
                }
                if !on_match((s, e)) {
                    return (cur_line, false);
                }
            }
            (cur_line, true)
        };

    if total_rows >= 32 {
        const CHUNK_ROWS: i64 = 2048;
        const WRAP_EXT_BATCH: i64 = 64;
        let mut scan_batch =
            |batch_start: i32, batch_end: i32, batch_refs: Option<&[GridRef]>| -> (i32, bool) {
                if let Some(refs) = batch_refs
                    && refs.len() >= 32
                    && let Some(candidates) = t.vt.search_candidate_lines(refs, regex, t.cols)
                {
                    for rel in candidates {
                        let (_, keep_going) =
                            scan_logical_line(batch_start + rel as i32, batch_start, Some(refs));
                        if !keep_going {
                            return (batch_end + 1, false);
                        }
                    }
                    return (batch_end + 1, true);
                }
                let mut cur = batch_start;
                while cur <= batch_end {
                    let (next_line, keep_going) =
                        scan_logical_line(cur, batch_start, batch_refs);
                    if !keep_going {
                        return (next_line, false);
                    }
                    cur = next_line;
                }
                (cur, true)
            };

        let mut chunk_start = i64::from(base_line);
        let end_i64 = i64::from(end);
        while chunk_start <= end_i64 {
            let mut chunk_end = (chunk_start + CHUNK_ROWS - 1).min(end_i64);
            let chunk_refs = t.line_refs(chunk_start as i32, chunk_end as i32);

            let has_split_wrap = chunk_end < end_i64
                && chunk_refs
                    .as_deref()
                    .and_then(|refs| refs.last())
                    .is_some_and(vt::row_wrapped);

            if has_split_wrap {
                let mut refs = chunk_refs.expect("checked Some above");
                // Find the first row of the trailing soft-wrapped logical line crossing `chunk_end`.
                let mut tail_start_idx = refs.len() - 1;
                while tail_start_idx > 0 && vt::row_wrapped(&refs[tail_start_idx - 1]) {
                    tail_start_idx -= 1;
                }
                // Scan all complete logical lines strictly before the trailing wrap first so an
                // early match terminates without extending across `chunk_end`.
                if tail_start_idx > 0 {
                    let prefix_end = (chunk_start + tail_start_idx as i64 - 1) as i32;
                    let (_, keep_going) = scan_batch(
                        chunk_start as i32,
                        prefix_end,
                        Some(&refs[..tail_start_idx]),
                    );
                    if !keep_going {
                        return;
                    }
                }
                // Lazily extend the trailing soft-wrapped logical line across `chunk_end` in
                // bounded batches only after earlier lines did not stop the scan.
                let tail_start = chunk_start + tail_start_idx as i64;
                let mut tail_refs = Some(refs.split_off(tail_start_idx));
                if let Some(trefs) = &mut tail_refs {
                    while chunk_end < end_i64 && trefs.last().is_some_and(vt::row_wrapped) {
                        let ext_start = chunk_end + 1;
                        let ext_end = (ext_start + WRAP_EXT_BATCH - 1).min(end_i64);
                        let Some(ext_refs) = t.line_refs(ext_start as i32, ext_end as i32) else {
                            tail_refs = None;
                            break;
                        };
                        let mut pushed = 0i64;
                        for r in ext_refs {
                            let wrapped = vt::row_wrapped(&r);
                            trefs.push(r);
                            pushed += 1;
                            if !wrapped {
                                break;
                            }
                        }
                        chunk_end += pushed;
                        if pushed == 0 {
                            break;
                        }
                    }
                }
                let (next_line, keep_going) =
                    scan_batch(tail_start as i32, chunk_end as i32, tail_refs.as_deref());
                if !keep_going {
                    return;
                }
                chunk_start = i64::from(next_line);
            } else {
                let (next_line, keep_going) = scan_batch(
                    chunk_start as i32,
                    chunk_end as i32,
                    chunk_refs.as_deref(),
                );
                if !keep_going {
                    return;
                }
                chunk_start = i64::from(next_line);
            }
        }
        return;
    }

    let small_refs = t.line_refs(base_line, end);
    while line <= end {
        let (next_line, keep_going) = scan_logical_line(line, base_line, small_refs.as_deref());
        if !keep_going {
            return;
        }
        line = next_line;
    }
}

/// Matches of `regex` in the lines overlapping `top..=bottom` (soft-wrapped lines are searched
/// as one), in order, at most `limit`.
fn find_matches(
    t: &Terminal,
    regex: &regex::Regex,
    top: i32,
    bottom: i32,
    limit: usize,
) -> Vec<Match> {
    let cap = limit.min(MAX_VISIBLE_MATCHES);
    if cap == 0 {
        return Vec::new();
    }
    let mut out = Vec::new();
    for_each_match(t, regex, top, bottom, |m| {
        out.push(m);
        out.len() < cap
    });
    out
}

/// A grid cell from libghostty-vt's cell data, style and grapheme cluster.
fn gcell(c: &vt::RawCell, mut pen: Pen, graphemes: &[char], link: Option<String>) -> GCell {
    match c.tag {
        vt::TAG_BG_PALETTE => pen.bg = Color::Indexed(c.bg_palette),
        vt::TAG_BG_RGB => pen.bg = Color::Rgb(vt::from_rgb(c.bg_rgb)),
        _ => {}
    }
    let (ch, zw) = if c.tag == vt::TAG_GRAPHEME {
        let base = graphemes
            .first()
            .copied()
            .or_else(|| char::from_u32(c.codepoint))
            .unwrap_or(' ');
        (
            base,
            graphemes.get(1..).map(<[char]>::to_vec).unwrap_or_default(),
        )
    } else {
        (char::from_u32(c.codepoint).unwrap_or(' '), Vec::new())
    };
    GCell {
        ch: if c.codepoint == 0 { ' ' } else { ch },
        zw,
        wide: match c.wide {
            vt::WIDE => Width::Wide,
            vt::SPACER_TAIL => Width::Spacer,
            vt::SPACER_HEAD => Width::LeadingSpacer,
            _ => Width::Narrow,
        },
        pen,
        link,
    }
}

/// `text` without its CSI sequences.
fn strip_sgr(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            for d in chars.by_ref() {
                if d.is_ascii_alphabetic() {
                    break;
                }
            }
            continue;
        }
        out.push(c);
    }
    out
}

/// Byte offset in an exported line (text with SGR escapes) where display column `col` starts,
/// with the terminal's own character widths (`clustered`: mode 2027).
fn byte_offset_of_column(text: &str, col: usize, clustered: bool) -> usize {
    let mut column = 0;
    let mut chars = text.char_indices().peekable();
    let mut run: Vec<(usize, u32)> = Vec::new();
    loop {
        // A run of text up to the next escape (or the end), measured cluster by cluster.
        run.clear();
        while let Some(&(i, c)) = chars.peek() {
            if c == '\x1b' {
                break;
            }
            run.push((i, c as u32));
            chars.next();
        }
        let cps: Vec<u32> = run.iter().map(|&(_, c)| c).collect();
        let mut k = 0;
        while k < cps.len() {
            let (n, width) = vt::cluster_width(&cps[k..], clustered);
            if width > 0 && column >= col {
                return run[k].0;
            }
            column += width;
            k += n;
        }
        match chars.next() {
            Some(_) => match chars.peek().copied() {
                Some((_, ']')) => {
                    // Skip OSC (`ESC ] ... BEL` or `ESC ] ... ESC \`).
                    chars.next();
                    while let Some((_, d)) = chars.next() {
                        if d == '\x07' {
                            break;
                        }
                        if d == '\x1b' && chars.peek().is_some_and(|&(_, n)| n == '\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                Some((_, '[')) => {
                    // Skip CSI (`ESC [ <params/intermediates> <0x40..=0x7e>`).
                    chars.next();
                    for (_, d) in chars.by_ref() {
                        if ('\x40'..='\x7e').contains(&d) {
                            break;
                        }
                    }
                }
                Some(_) => {
                    // Other 2-byte ESC sequence.
                    chars.next();
                }
                None => return text.len(),
            },
            None => return text.len(),
        }
    }
}

#[derive(Default)]
struct SgrState {
    /// What the last emitted SGR set (`None`: nothing emitted yet).
    pen: Option<Pen>,
}

impl SgrState {
    fn has_bg(&self) -> bool {
        self.pen.is_some_and(|p| p.bg != Color::Default)
    }

    fn transition(&mut self, pen: &Pen, out: &mut String) {
        if self.pen.as_ref() == Some(pen) {
            return;
        }
        self.force(pen, out);
    }

    fn force(&mut self, pen: &Pen, out: &mut String) {
        let mut params: Vec<String> = vec!["0".into()];
        for (a, p) in [(A_BOLD, "1"), (A_DIM, "2"), (A_ITALIC, "3")] {
            if pen.attrs & a != 0 {
                params.push(p.into());
            }
        }
        match pen.underline {
            UL_SINGLE => params.push("4".into()),
            UL_DOUBLE => params.push("4:2".into()),
            UL_CURLY => params.push("4:3".into()),
            UL_DOTTED => params.push("4:4".into()),
            UL_DASHED => params.push("4:5".into()),
            _ => {}
        }
        for (a, p) in [(A_INVERSE, "7"), (A_HIDDEN, "8"), (A_STRIKE, "9")] {
            if pen.attrs & a != 0 {
                params.push(p.into());
            }
        }
        if let Some(p) = color_param(pen.fg, false) {
            params.push(p);
        }
        if let Some(p) = color_param(pen.bg, true) {
            params.push(p);
        }
        match pen.ul_color {
            Some(Color::Rgb(v)) => params.push(format!(
                "58:2::{}:{}:{}",
                (v >> 16) & 0xff,
                (v >> 8) & 0xff,
                v & 0xff
            )),
            Some(Color::Indexed(i)) => params.push(format!("58:5:{i}")),
            _ => {}
        }
        out.push_str("\x1b[");
        out.push_str(&params.join(";"));
        out.push('m');
        self.pen = Some(*pen);
    }
}

fn color_param(c: Color, bg: bool) -> Option<String> {
    let base = if bg { 40 } else { 30 };
    match c {
        Color::Default => None,
        Color::Indexed(n @ 0..=7) => Some(format!("{}", base + n as u32)),
        Color::Indexed(n @ 8..=15) => Some(format!("{}", base + 60 + n as u32 - 8)),
        Color::Indexed(i) => Some(format!("{};5;{i}", base + 8)),
        Color::Rgb(v) => Some(format!(
            "{};2;{};{};{}",
            base + 8,
            (v >> 16) & 0xff,
            (v >> 8) & 0xff,
            v & 0xff
        )),
    }
}

fn dim(c: u32) -> u32 {
    let f = |v: u32| (v as f32 * 0.66) as u32;
    f((c >> 16) & 0xff) << 16 | f((c >> 8) & 0xff) << 8 | f(c & 0xff)
}

/// Treat queries that aren't valid regexes as literal text.
fn regex_escape_if_invalid(q: &str) -> String {
    if regex::Regex::new(q).is_ok() {
        q.to_owned()
    } else {
        regex::escape(q)
    }
}

/// `path` without relative entries (`.`, `bin`, empty): a program found through one depends
/// on the directory the shell happens to be in.
fn absolute_path_entries(path: &str) -> String {
    path.split(':')
        .filter(|e| e.starts_with('/'))
        .collect::<Vec<_>>()
        .join(":")
}

#[cfg(test)]
mod tests;
