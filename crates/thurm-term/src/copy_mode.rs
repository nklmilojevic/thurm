//! Pure-Rust Vim-style keyboard Copy Mode engine.
//!
//! Operates over any [`CopyGrid`] (implemented by [`crate::Terminal`]) using an absolute row
//! coordinate space (`0` = oldest scrollback row, `total_rows - 1` = bottom active row) and
//! zero-based columns (`0..cols`), keeping cursor positions on leading cells of wide characters
//! and blanking SGR 8 (`A_HIDDEN`) concealed cells before any motion, search, or yank inspects
//! text.

use std::cmp::{max, min};

use thurm_proto::{Key, KeyAction, KeyEvent, NamedKey, mods};

/// Maximum numeric repeat count accepted by Copy Mode motions/commands.
pub const MAX_COUNT: usize = 100_000;

/// Maximum UTF-8 byte length of an incremental Copy Mode search query.
pub const MAX_SEARCH_QUERY_BYTES: usize = 1024;

/// Maximum number of search matches retained per query.
pub const MAX_SEARCH_MATCHES: usize = 10_000;

/// Maximum number of search matches projected into a single viewport frame.
pub const MAX_VIEWPORT_MATCHES: usize = 1000;

/// Maximum compiled regex size for Copy Mode search (bytes).
const MAX_REGEX_SIZE_BYTES: usize = 64 * 1024;

/// Grid cell width classification relevant to Copy Mode navigation and text extraction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CopyCellWidth {
    Narrow,
    Wide,
    /// Trailing half of a wide character.
    Spacer,
    /// Trailing spacer at the end of a row whose wide character wrapped to the next row.
    LeadingSpacer,
}

/// A single grid cell exposed to Copy Mode.
///
/// Concealed cells (SGR 8 / `A_HIDDEN`) MUST be constructed with `ch = ' '`, empty `zw`, and
/// `hidden = true` so concealed secrets can never be observed by motions, search, or yank.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CopyCell {
    pub ch: char,
    pub zw: Vec<char>,
    pub width: CopyCellWidth,
    pub hidden: bool,
}

impl CopyCell {
    /// Creates a plain narrow space cell.
    pub fn blank() -> Self {
        Self {
            ch: ' ',
            zw: Vec::new(),
            width: CopyCellWidth::Narrow,
            hidden: false,
        }
    }

    #[inline]
    pub fn is_spacer(&self) -> bool {
        matches!(
            self.width,
            CopyCellWidth::Spacer | CopyCellWidth::LeadingSpacer
        )
    }

    #[inline]
    fn is_blank_for_motion(&self) -> bool {
        self.hidden || self.is_spacer() || (self.zw.is_empty() && self.ch.is_whitespace())
    }

    fn push_text(&self, out: &mut String, wide_hidden_two_spaces: bool) {
        if self.hidden {
            if self.width == CopyCellWidth::Wide && wide_hidden_two_spaces {
                out.push_str("  ");
            } else {
                out.push(' ');
            }
            return;
        }
        out.push(self.ch);
        out.extend(self.zw.iter());
    }
}

/// A single row read from a [`CopyGrid`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CopyRow {
    pub cells: Vec<CopyCell>,
    /// True when this row soft-wraps into the following row.
    pub wrapped: bool,
}

impl CopyRow {
    /// Returns the column of the first non-blank, non-spacer leading cell, or `0` if blank.
    fn first_non_blank_col(&self) -> usize {
        self.cells
            .iter()
            .position(|c| !c.is_spacer() && !c.is_blank_for_motion())
            .unwrap_or(0)
    }

    /// Returns the column of the last non-blank, non-spacer leading cell, if any.
    fn last_non_blank_col(&self) -> Option<usize> {
        self.cells
            .iter()
            .rposition(|c| !c.is_spacer() && !c.is_blank_for_motion())
    }

    /// Exclusive end column after trimming trailing blank cells on unwrapped lines.
    fn trimmed_end_col(&self) -> usize {
        if self.wrapped {
            return self.cells.len();
        }
        match self.last_non_blank_col() {
            Some(col) => self.expand_wide_end(col),
            None => 0,
        }
    }

    /// Snaps `col` left onto its leading cell if it sits on a spacer.
    fn snap_leading_col(&self, col: usize) -> usize {
        if self.cells.is_empty() {
            return 0;
        }
        let mut c = col.min(self.cells.len() - 1);
        while c > 0 && self.cells[c].is_spacer() {
            c -= 1;
        }
        c
    }

    /// Expands a block-selection left boundary one cell left when it lands on the trailing
    /// `Spacer` half of a wide character (never snapping `LeadingSpacer`).
    fn expand_wide_start(&self, col: usize) -> usize {
        if col > 0
            && self
                .cells
                .get(col)
                .is_some_and(|c| c.width == CopyCellWidth::Spacer)
        {
            col - 1
        } else {
            col
        }
    }

    /// Exclusive end column that includes the trailing spacer when `col` is a wide leader.
    fn expand_wide_end(&self, col: usize) -> usize {
        if self.cells.is_empty() {
            return 0;
        }
        let c = col.min(self.cells.len() - 1);
        if self.cells[c].width == CopyCellWidth::Wide && c + 1 < self.cells.len() {
            c + 2
        } else {
            c + 1
        }
    }

    fn is_blank(&self) -> bool {
        self.last_non_blank_col().is_none()
    }

    /// Extracts plain text in `start_col..end_col` (exclusive), preserving block-edge spacers as
    /// single spaces and blanking any `hidden` cells.
    fn extract_slice(
        &self,
        start_col: usize,
        end_col: usize,
        trim_trailing_spaces: bool,
    ) -> String {
        let len = self.cells.len();
        let start = start_col.min(len);
        let end = end_col.min(len);
        if start >= end {
            return String::new();
        }
        let mut out = String::new();
        let mut col = start;
        while col < end {
            let cell = &self.cells[col];
            if cell.width == CopyCellWidth::Spacer {
                // Only possible at the left edge of a rectangular block selection.
                if col == start {
                    out.push(' ');
                }
                col += 1;
                continue;
            }
            if cell.width == CopyCellWidth::LeadingSpacer {
                col += 1;
                continue;
            }
            let wide_has_spacer = cell.width == CopyCellWidth::Wide && col + 1 < end;
            cell.push_text(&mut out, wide_has_spacer);
            col += 1;
        }
        if trim_trailing_spaces {
            let trimmed_len = out.trim_end_matches(' ').len();
            out.truncate(trimmed_len);
        }
        out
    }
}

/// Abstract terminal grid interface consumed by [`CopyMode`].
pub trait CopyGrid {
    fn cols(&self) -> usize;
    fn viewport_rows(&self) -> usize;
    fn total_rows(&self) -> usize;
    fn copy_row(&self, abs_row: usize) -> CopyRow;

    /// Populates `out` with the cells and wrap flag of `abs_row`, reusing `out.cells` capacity
    /// across scans. Implementations can override this to avoid per-row heap allocations.
    fn fill_copy_row(&self, abs_row: usize, out: &mut CopyRow) {
        *out = self.copy_row(abs_row);
    }

    /// Visits every row `0..self.total_rows()` in order until `f` returns `false`.
    /// Implementations can override this to batch grid-ref lookups across pages.
    fn for_each_copy_row(&self, mut f: impl FnMut(usize, &CopyRow) -> bool)
    where
        Self: Sized,
    {
        let total = self.total_rows();
        let mut row = CopyRow {
            cells: Vec::with_capacity(self.cols()),
            wrapped: false,
        };
        for abs_row in 0..total {
            self.fill_copy_row(abs_row, &mut row);
            if !f(abs_row, &row) {
                break;
            }
        }
    }
}

/// Absolute position in a [`CopyGrid`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CopyPoint {
    /// `0` = oldest scrollback row, `total_rows - 1` = bottom active row.
    pub row: usize,
    /// Zero-based column (`0..cols`).
    pub col: usize,
}

impl CopyPoint {
    pub const fn new(row: usize, col: usize) -> Self {
        Self { row, col }
    }
}

/// Visual selection mode in Copy Mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CopySelectionKind {
    /// Characterwise visual selection (`v`).
    Char,
    /// Linewise visual selection (`V`).
    Line,
    /// Rectangular blockwise visual selection (`Ctrl-v`).
    Block,
}

/// Highlighted column span on a single absolute row (`start_col..end_col`, exclusive).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct CopySelectionSpan {
    pub row: usize,
    pub start_col: usize,
    /// Exclusive upper bound (`start_col < end_col <= cols`).
    pub end_col: usize,
}

/// Inclusive range of a search match in Copy Mode coordinates.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct CopySearchMatch {
    pub start: CopyPoint,
    /// Leading cell of the last character in the match.
    pub end: CopyPoint,
    /// True when `end` is a wide (2-column) character whose spacer sits at `end.col + 1`.
    pub end_wide: bool,
}

/// Multi-key prefix or input mode currently awaiting completion.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PendingKey {
    #[default]
    None,
    /// Pressed `g`, waiting for second `g` (`gg`).
    G,
    /// Pressed `f`, `F`, `t`, or `T`, waiting for target character.
    Find { forward: bool, till: bool },
    /// Actively editing an incremental search query (`/` or `?`).
    Search { forward: bool },
}

/// Key input accepted by [`CopyMode::handle_key`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CopyKey {
    Char(char),
    Ctrl(char),
    Escape,
    Enter,
    Backspace,
    Left,
    Right,
    Up,
    Down,
    PageUp,
    PageDown,
    Home,
    End,
}

impl CopyKey {
    /// Converts a [`KeyEvent`] into a [`CopyKey`].
    ///
    /// Ignores key releases and OS-level shortcuts (`SUPER`, `HYPER`, `META`).
    pub fn from_key_event(ev: &KeyEvent) -> Option<Self> {
        if ev.action == KeyAction::Release {
            return None;
        }
        if ev.mods & (mods::SUPER | mods::HYPER | mods::META | mods::ALT) != 0 {
            return None;
        }
        let has_ctrl = ev.mods & mods::CTRL != 0;
        match ev.key {
            Key::Named(named) => {
                if has_ctrl {
                    return None;
                }
                match named {
                    NamedKey::Escape => Some(Self::Escape),
                    NamedKey::Enter | NamedKey::KpEnter => Some(Self::Enter),
                    NamedKey::Backspace => Some(Self::Backspace),
                    NamedKey::Left | NamedKey::KpLeft => Some(Self::Left),
                    NamedKey::Right | NamedKey::KpRight => Some(Self::Right),
                    NamedKey::Up | NamedKey::KpUp => Some(Self::Up),
                    NamedKey::Down | NamedKey::KpDown => Some(Self::Down),
                    NamedKey::PageUp | NamedKey::KpPageUp => Some(Self::PageUp),
                    NamedKey::PageDown | NamedKey::KpPageDown => Some(Self::PageDown),
                    NamedKey::Home | NamedKey::KpHome => Some(Self::Home),
                    NamedKey::End | NamedKey::KpEnd => Some(Self::End),
                    NamedKey::Kp0 => Some(Self::Char('0')),
                    NamedKey::Kp1 => Some(Self::Char('1')),
                    NamedKey::Kp2 => Some(Self::Char('2')),
                    NamedKey::Kp3 => Some(Self::Char('3')),
                    NamedKey::Kp4 => Some(Self::Char('4')),
                    NamedKey::Kp5 => Some(Self::Char('5')),
                    NamedKey::Kp6 => Some(Self::Char('6')),
                    NamedKey::Kp7 => Some(Self::Char('7')),
                    NamedKey::Kp8 => Some(Self::Char('8')),
                    NamedKey::Kp9 => Some(Self::Char('9')),
                    NamedKey::KpDecimal => Some(Self::Char('.')),
                    NamedKey::KpDivide => Some(Self::Char('/')),
                    NamedKey::KpMultiply => Some(Self::Char('*')),
                    NamedKey::KpSubtract => Some(Self::Char('-')),
                    NamedKey::KpAdd => Some(Self::Char('+')),
                    NamedKey::KpEqual => Some(Self::Char('=')),
                    NamedKey::KpSeparator => Some(Self::Char(',')),
                    _ => None,
                }
            }
            Key::Char(c) => {
                if has_ctrl {
                    let effective = if c.is_ascii() {
                        c
                    } else {
                        ev.base_layout.filter(|b| b.is_ascii()).unwrap_or(c)
                    };
                    if effective.is_ascii_alphabetic() && ev.mods & mods::SHIFT != 0 {
                        return None;
                    }
                    let lower = effective.to_ascii_lowercase();
                    return if lower == '[' {
                        Some(Self::Escape)
                    } else {
                        Some(Self::Ctrl(lower))
                    };
                }
                let ch = if let Some(t) = ev.text.chars().next()
                    && !t.is_control()
                {
                    t
                } else if ev.mods & mods::SHIFT != 0 {
                    ev.shifted.unwrap_or_else(|| {
                        if c.is_ascii_alphabetic() {
                            c.to_ascii_uppercase()
                        } else {
                            c
                        }
                    })
                } else {
                    c
                };
                if ch.is_control() {
                    None
                } else {
                    Some(Self::Char(ch))
                }
            }
        }
    }
}

/// Outcome returned after handling a key in Copy Mode.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CopyOutcome {
    /// Key was ignored (e.g. release event or unbound key).
    Ignored,
    /// Key was handled; remain in Copy Mode.
    Handled,
    /// Exited Copy Mode without copying text.
    Exit,
    /// Yanked text and exited Copy Mode.
    Yank(String),
}

/// Alias matching callers referring to Copy Mode outcomes as actions.
pub type CopyAction = CopyOutcome;

/// Renderer-focused projection of Copy Mode cursor, selection spans, and search matches.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CopyModeView {
    pub cursor: CopyPoint,
    /// `(col, vrow)` inside the current viewport, if visible.
    pub viewport_cursor: Option<(u16, u16)>,
    /// True when the cell under the copy cursor is a wide (2-column) character.
    pub cursor_wide: bool,
    pub viewport_top_row: usize,
    pub selection: Option<(CopyPoint, CopySelectionKind)>,
    /// Per-row highlight spans (`start_col..end_col`) for rows visible in the viewport.
    pub selection_spans: Vec<CopySelectionSpan>,
    /// Search matches visible in the viewport.
    pub visible_matches: Vec<CopySearchMatch>,
    /// Currently focused search match, if any.
    pub focused_match: Option<CopySearchMatch>,
}

/// Complete Copy Mode state snapshot for UI status overlays and renderers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CopyModeSnapshot {
    pub cursor: CopyPoint,
    pub total_rows: usize,
    pub cols: usize,
    pub viewport_top_row: usize,
    pub viewport_rows: usize,
    pub selection_kind: Option<CopySelectionKind>,
    pub selection_anchor: Option<CopyPoint>,
    pub count: Option<usize>,
    pub pending: PendingKey,
    pub search_query: String,
    pub search_forward: bool,
    pub match_count: usize,
    pub focused_match_index: Option<usize>,
    pub view: CopyModeView,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SelectionState {
    anchor: CopyPoint,
    kind: CopySelectionKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct LastCharFind {
    ch: char,
    forward: bool,
    till: bool,
}

#[derive(Clone, Debug, Default)]
struct SearchState {
    query: String,
    compiled: Option<regex::Regex>,
    forward: bool,
    matches: Vec<CopySearchMatch>,
    focused_index: Option<usize>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CharClass {
    Whitespace,
    Word,
    Punct,
}

/// Pure-Rust Vim-style keyboard Copy Mode state machine.
#[derive(Clone, Debug)]
pub struct CopyMode {
    cursor: CopyPoint,
    /// Desired column preserved across vertical motions (`j`/`k`/`Ctrl-u`/`Ctrl-d`/etc.).
    preferred_col: usize,
    viewport_top_row: usize,
    selection: Option<SelectionState>,
    count: Option<usize>,
    pending: PendingKey,
    last_find: Option<LastCharFind>,
    search: SearchState,
    /// Snapshot of `search` saved when entering `/`/`?`, restored on `Escape`/`Ctrl-c`.
    search_backup: Option<SearchState>,
    /// Active query buffer while `PendingKey::Search` is active.
    search_input: String,
    /// Cursor position before typing `/`/`?`, restored on `Escape`.
    search_origin: Option<CopyPoint>,
    /// Viewport top before typing `/`/`?`, restored on `Escape`.
    search_origin_viewport_top: Option<usize>,
}

impl CopyMode {
    /// Creates a new Copy Mode session clamped to `grid` bounds.
    pub fn new(grid: &impl CopyGrid, initial_cursor: CopyPoint, viewport_top_row: usize) -> Self {
        let mut cm = Self {
            cursor: initial_cursor,
            preferred_col: initial_cursor.col,
            viewport_top_row,
            selection: None,
            count: None,
            pending: PendingKey::None,
            last_find: None,
            search: SearchState::default(),
            search_backup: None,
            search_input: String::new(),
            search_origin: None,
            search_origin_viewport_top: None,
        };
        cm.clamp_to_grid(grid);
        cm.sync_viewport(grid.total_rows(), grid.viewport_rows().max(1));
        cm
    }

    pub fn cursor(&self) -> CopyPoint {
        self.cursor
    }

    pub fn viewport_top_row(&self) -> usize {
        self.viewport_top_row
    }

    pub fn selection_kind(&self) -> Option<CopySelectionKind> {
        self.selection.map(|s| s.kind)
    }

    pub fn selection_anchor(&self) -> Option<CopyPoint> {
        self.selection.map(|s| s.anchor)
    }

    pub fn pending(&self) -> PendingKey {
        self.pending
    }

    pub fn count(&self) -> Option<usize> {
        self.count
    }

    pub fn search_query(&self) -> &str {
        if matches!(self.pending, PendingKey::Search { .. }) {
            &self.search_input
        } else {
            &self.search.query
        }
    }

    pub(crate) fn search_origin(&self) -> Option<CopyPoint> {
        self.search_origin
    }

    /// Updates `viewport_top_row` from an external scroll (`wheel()` / `scroll()`), clamped to
    /// valid scrollback bounds without snapping back to the cursor.
    pub fn set_viewport_top(&mut self, grid: &impl CopyGrid, viewport_top_row: usize) {
        let total = grid.total_rows();
        let vrows = grid.viewport_rows().max(1);
        let max_top = total.saturating_sub(vrows);
        self.viewport_top_row = viewport_top_row.min(max_top);
    }

    /// Re-anchors tracked coordinates after scrollback eviction, resize reflow, or config
    /// scrollback changes, optionally dropping an evicted selection and recomputing search.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn reanchor(
        &mut self,
        grid: &impl CopyGrid,
        cursor: CopyPoint,
        viewport_top_row: usize,
        anchor: Option<CopyPoint>,
        drop_selection: bool,
        search_origin: Option<CopyPoint>,
        recompute_search: bool,
    ) {
        if cursor != self.cursor {
            self.cursor = cursor;
            self.preferred_col = cursor.col;
        }
        self.viewport_top_row = viewport_top_row;
        if drop_selection {
            self.selection = None;
        } else if let (Some(sel), Some(new_anchor)) = (&mut self.selection, anchor) {
            sel.anchor = new_anchor;
        }
        if self.search_origin.is_some()
            && let Some(orig) = search_origin
        {
            self.search_origin = Some(orig);
        }
        self.clamp_to_grid(grid);
        if recompute_search {
            if let Some(re) = &self.search.compiled {
                self.search.matches = find_grid_matches_with_regex(grid, re);
                self.search.focused_index = self
                    .search
                    .matches
                    .iter()
                    .position(|m| m.start == self.cursor);
            } else {
                self.search.matches.clear();
                self.search.focused_index = None;
            }
            if let Some(backup) = &mut self.search_backup {
                if let Some(re) = &backup.compiled {
                    backup.matches = find_grid_matches_with_regex(grid, re);
                } else {
                    backup.matches.clear();
                }
                backup.focused_index = None;
            }
        }
    }

    /// Clamps cursor, anchor, search origin, and viewport to `grid`'s current bounds without
    /// pulling a wheel-scrolled viewport back to the cursor.
    pub fn clamp_to_grid(&mut self, grid: &impl CopyGrid) {
        let total = grid.total_rows();
        let cols = grid.cols();
        let vrows = grid.viewport_rows().max(1);
        if total == 0 || cols == 0 {
            self.cursor = CopyPoint::default();
            self.preferred_col = 0;
            self.viewport_top_row = 0;
            if let Some(sel) = &mut self.selection {
                sel.anchor = CopyPoint::default();
            }
            if let Some(orig) = &mut self.search_origin {
                *orig = CopyPoint::default();
            }
            self.search_origin_viewport_top = self.search_origin_viewport_top.map(|_| 0);
            self.search.matches.clear();
            self.search.focused_index = None;
            return;
        }
        self.cursor.row = self.cursor.row.min(total - 1);
        let row = grid.copy_row(self.cursor.row);
        self.cursor.col = row.snap_leading_col(self.cursor.col.min(cols - 1));
        self.preferred_col = self.preferred_col.min(cols - 1);

        if let Some(sel) = &mut self.selection {
            sel.anchor.row = sel.anchor.row.min(total - 1);
            let arow = grid.copy_row(sel.anchor.row);
            sel.anchor.col = arow.snap_leading_col(sel.anchor.col.min(cols - 1));
        }

        if let Some(orig) = &mut self.search_origin {
            orig.row = orig.row.min(total - 1);
            let orow = grid.copy_row(orig.row);
            orig.col = orow.snap_leading_col(orig.col.min(cols - 1));
        }

        self.search.matches.retain(|m| {
            m.start.row < total && m.end.row < total && m.start.col < cols && m.end.col < cols
        });
        if let Some(idx) = self.search.focused_index
            && idx >= self.search.matches.len()
        {
            self.search.focused_index = None;
        }

        let max_top = total.saturating_sub(vrows);
        self.viewport_top_row = self.viewport_top_row.min(max_top);
        if let Some(top) = &mut self.search_origin_viewport_top {
            *top = (*top).min(max_top);
        }
    }

    /// Processes a [`KeyEvent`] inside Copy Mode.
    pub fn handle_key_event(&mut self, grid: &impl CopyGrid, ev: &KeyEvent) -> CopyOutcome {
        let Some(key) = CopyKey::from_key_event(ev) else {
            return CopyOutcome::Ignored;
        };
        self.handle_key(grid, key)
    }

    /// Processes a [`CopyKey`] inside Copy Mode.
    pub fn handle_key(&mut self, grid: &impl CopyGrid, key: CopyKey) -> CopyOutcome {
        self.clamp_to_grid(grid);
        let total = grid.total_rows();
        let cols = grid.cols();
        if total == 0 || cols == 0 {
            return match key {
                CopyKey::Escape | CopyKey::Char('q') | CopyKey::Ctrl('c') => CopyOutcome::Exit,
                _ => CopyOutcome::Ignored,
            };
        }

        match self.pending {
            PendingKey::Search { forward } => return self.handle_search_key(grid, key, forward),
            PendingKey::Find { forward, till } => {
                return self.handle_find_key(grid, key, forward, till);
            }
            PendingKey::G => return self.handle_g_prefix_key(grid, key),
            PendingKey::None => {}
        }

        match key {
            CopyKey::Char(d @ '1'..='9') => {
                let next = self
                    .count
                    .unwrap_or(0)
                    .saturating_mul(10)
                    .saturating_add((d as u8 - b'0') as usize)
                    .min(MAX_COUNT);
                self.count = Some(next);
                CopyOutcome::Handled
            }
            CopyKey::Char('0') => {
                if let Some(cur) = self.count {
                    self.count = Some(cur.saturating_mul(10).min(MAX_COUNT));
                } else {
                    self.cursor.col = 0;
                    self.preferred_col = 0;
                }
                CopyOutcome::Handled
            }
            CopyKey::Escape => self.handle_escape(),
            CopyKey::Ctrl('c') | CopyKey::Char('q') => {
                self.count = None;
                CopyOutcome::Exit
            }
            CopyKey::Char('g') => {
                self.pending = PendingKey::G;
                CopyOutcome::Handled
            }
            CopyKey::Char('G') => {
                let target_row = match self.count.take() {
                    Some(n) => n.clamp(1, MAX_COUNT).saturating_sub(1).min(total - 1),
                    None => total - 1,
                };
                self.move_to_row_col_zero(grid, target_row);
                CopyOutcome::Handled
            }
            CopyKey::Char('f') => {
                self.pending = PendingKey::Find {
                    forward: true,
                    till: false,
                };
                CopyOutcome::Handled
            }
            CopyKey::Char('F') => {
                self.pending = PendingKey::Find {
                    forward: false,
                    till: false,
                };
                CopyOutcome::Handled
            }
            CopyKey::Char('t') => {
                self.pending = PendingKey::Find {
                    forward: true,
                    till: true,
                };
                CopyOutcome::Handled
            }
            CopyKey::Char('T') => {
                self.pending = PendingKey::Find {
                    forward: false,
                    till: true,
                };
                CopyOutcome::Handled
            }
            CopyKey::Char(';') => {
                let n = self.take_count();
                if let Some(last) = self.last_find {
                    self.run_char_find(grid, last.ch, last.forward, last.till, n, true);
                }
                CopyOutcome::Handled
            }
            CopyKey::Char(',') => {
                let n = self.take_count();
                if let Some(last) = self.last_find {
                    self.run_char_find(grid, last.ch, !last.forward, last.till, n, true);
                }
                CopyOutcome::Handled
            }
            CopyKey::Char('/') => {
                self.begin_search(true);
                CopyOutcome::Handled
            }
            CopyKey::Char('?') => {
                self.begin_search(false);
                CopyOutcome::Handled
            }
            CopyKey::Char('n') => {
                let n = self.take_count();
                if !self.search.query.is_empty() {
                    self.step_search(grid, self.search.forward, n);
                }
                CopyOutcome::Handled
            }
            CopyKey::Char('N') => {
                let n = self.take_count();
                if !self.search.query.is_empty() {
                    self.step_search(grid, !self.search.forward, n);
                }
                CopyOutcome::Handled
            }
            CopyKey::Char('h') | CopyKey::Left => {
                let n = self.take_count();
                self.move_left(grid, n);
                CopyOutcome::Handled
            }
            CopyKey::Char('l') | CopyKey::Right => {
                let n = self.take_count();
                self.move_right(grid, n);
                CopyOutcome::Handled
            }
            CopyKey::Char('k') | CopyKey::Up => {
                let n = self.take_count();
                self.move_vertical(grid, false, n);
                CopyOutcome::Handled
            }
            CopyKey::Char('j') | CopyKey::Down => {
                let n = self.take_count();
                self.move_vertical(grid, true, n);
                CopyOutcome::Handled
            }
            CopyKey::Char('^') => {
                self.count = None;
                let row = grid.copy_row(self.cursor.row);
                self.cursor.col = row.first_non_blank_col();
                self.preferred_col = self.cursor.col;
                CopyOutcome::Handled
            }
            CopyKey::Home => {
                self.count = None;
                self.cursor.col = 0;
                self.preferred_col = 0;
                CopyOutcome::Handled
            }
            CopyKey::Char('$') | CopyKey::End => {
                self.count = None;
                let row = grid.copy_row(self.cursor.row);
                self.cursor.col = row.last_non_blank_col().unwrap_or(0);
                self.preferred_col = self.cursor.col;
                CopyOutcome::Handled
            }
            CopyKey::Char('w') => {
                let n = self.take_count();
                self.move_word_forward(grid, n, false);
                CopyOutcome::Handled
            }
            CopyKey::Char('W') => {
                let n = self.take_count();
                self.move_word_forward(grid, n, true);
                CopyOutcome::Handled
            }
            CopyKey::Char('b') => {
                let n = self.take_count();
                self.move_word_backward(grid, n, false);
                CopyOutcome::Handled
            }
            CopyKey::Char('B') => {
                let n = self.take_count();
                self.move_word_backward(grid, n, true);
                CopyOutcome::Handled
            }
            CopyKey::Char('e') => {
                let n = self.take_count();
                self.move_word_end(grid, n, false);
                CopyOutcome::Handled
            }
            CopyKey::Char('E') => {
                let n = self.take_count();
                self.move_word_end(grid, n, true);
                CopyOutcome::Handled
            }
            CopyKey::Char('{') => {
                let n = self.take_count();
                self.move_paragraph_backward(grid, n);
                CopyOutcome::Handled
            }
            CopyKey::Char('}') => {
                let n = self.take_count();
                self.move_paragraph_forward(grid, n);
                CopyOutcome::Handled
            }
            CopyKey::Char('H') => {
                let n = self.take_count();
                let vrows = grid.viewport_rows().max(1);
                let bottom = (self.viewport_top_row + vrows - 1).min(total - 1);
                let target = self.viewport_top_row.saturating_add(n - 1).min(bottom);
                self.move_to_row_col_zero(grid, target);
                CopyOutcome::Handled
            }
            CopyKey::Char('M') => {
                self.count = None;
                let vrows = grid.viewport_rows().max(1);
                let bottom = (self.viewport_top_row + vrows - 1).min(total - 1);
                let mid = self.viewport_top_row + (bottom - self.viewport_top_row) / 2;
                self.move_to_row_col_zero(grid, mid);
                CopyOutcome::Handled
            }
            CopyKey::Char('L') => {
                let n = self.take_count();
                let vrows = grid.viewport_rows().max(1);
                let bottom = (self.viewport_top_row + vrows - 1).min(total - 1);
                let target = bottom.saturating_sub(n - 1).max(self.viewport_top_row);
                self.move_to_row_col_zero(grid, target);
                CopyOutcome::Handled
            }
            CopyKey::Ctrl('u') => {
                let n = self.take_count();
                let half = (grid.viewport_rows().max(1) / 2).max(1);
                self.scroll_viewport_and_cursor(grid, false, n.saturating_mul(half));
                CopyOutcome::Handled
            }
            CopyKey::Ctrl('d') => {
                let n = self.take_count();
                let half = (grid.viewport_rows().max(1) / 2).max(1);
                self.scroll_viewport_and_cursor(grid, true, n.saturating_mul(half));
                CopyOutcome::Handled
            }
            CopyKey::Ctrl('b') | CopyKey::PageUp => {
                let n = self.take_count();
                let page = grid.viewport_rows().max(1);
                self.scroll_viewport_and_cursor(grid, false, n.saturating_mul(page));
                CopyOutcome::Handled
            }
            CopyKey::Ctrl('f') | CopyKey::PageDown => {
                let n = self.take_count();
                let page = grid.viewport_rows().max(1);
                self.scroll_viewport_and_cursor(grid, true, n.saturating_mul(page));
                CopyOutcome::Handled
            }
            CopyKey::Char('v') => {
                self.count = None;
                self.toggle_selection(CopySelectionKind::Char);
                CopyOutcome::Handled
            }
            CopyKey::Char('V') => {
                self.count = None;
                self.toggle_selection(CopySelectionKind::Line);
                CopyOutcome::Handled
            }
            CopyKey::Ctrl('v') => {
                self.count = None;
                self.toggle_selection(CopySelectionKind::Block);
                CopyOutcome::Handled
            }
            CopyKey::Char('o' | 'O') => {
                self.count = None;
                if let Some(sel) = &mut self.selection {
                    std::mem::swap(&mut self.cursor, &mut sel.anchor);
                    self.preferred_col = self.cursor.col;
                    self.sync_viewport(total, grid.viewport_rows().max(1));
                }
                CopyOutcome::Handled
            }
            CopyKey::Char('y') => {
                self.count = None;
                if self.selection.is_some() {
                    let text = self.yank_selection(grid);
                    self.selection = None;
                    CopyOutcome::Yank(text)
                } else {
                    CopyOutcome::Handled
                }
            }
            CopyKey::Enter => {
                self.count = None;
                if self.selection.is_some() {
                    let text = self.yank_selection(grid);
                    self.selection = None;
                    CopyOutcome::Yank(text)
                } else {
                    CopyOutcome::Handled
                }
            }
            CopyKey::Char('Y') => {
                // Yank from copy cursor to end of line (matching Rex's `copy_to_line_end`),
                // blanking concealed SGR 8 cells.
                self.count = None;
                let text = self.yank_to_line_end(grid);
                self.selection = None;
                CopyOutcome::Yank(text)
            }
            _ => CopyOutcome::Ignored,
        }
    }

    /// Computes the renderer projection (`CopyModeView`) for the current state and `grid`.
    pub fn view(&self, grid: &impl CopyGrid) -> CopyModeView {
        let total = grid.total_rows();
        let cols = grid.cols();
        let vrows = grid.viewport_rows().max(1);

        let cursor_wide = if total > 0 && cols > 0 && self.cursor.row < total {
            let row = grid.copy_row(self.cursor.row);
            row.cells
                .get(self.cursor.col)
                .is_some_and(|c| c.width == CopyCellWidth::Wide)
        } else {
            false
        };

        let viewport_cursor = if total > 0
            && cols > 0
            && self.cursor.row < total
            && self.cursor.row >= self.viewport_top_row
            && self.cursor.row < self.viewport_top_row + vrows
        {
            Some((
                self.cursor.col.min(cols - 1) as u16,
                (self.cursor.row - self.viewport_top_row) as u16,
            ))
        } else {
            None
        };

        let selection = self.selection.map(|s| (s.anchor, s.kind));
        let selection_spans = self.viewport_selection_spans(grid);

        let vis_start = self.viewport_top_row;
        let vis_end = (self.viewport_top_row + vrows).min(total);
        let start_idx = self
            .search
            .matches
            .partition_point(|m| m.end.row < vis_start);
        let visible_matches = self.search.matches[start_idx..]
            .iter()
            .copied()
            .take_while(|m| m.start.row < vis_end)
            .take(MAX_VIEWPORT_MATCHES)
            .collect();
        let focused_match = self
            .search
            .focused_index
            .and_then(|i| self.search.matches.get(i).copied());

        CopyModeView {
            cursor: self.cursor,
            viewport_cursor,
            cursor_wide,
            viewport_top_row: self.viewport_top_row,
            selection,
            selection_spans,
            visible_matches,
            focused_match,
        }
    }

    /// Returns a complete UI/renderer snapshot of Copy Mode.
    pub fn snapshot(&self, grid: &impl CopyGrid) -> CopyModeSnapshot {
        CopyModeSnapshot {
            cursor: self.cursor,
            total_rows: grid.total_rows(),
            cols: grid.cols(),
            viewport_top_row: self.viewport_top_row,
            viewport_rows: grid.viewport_rows().max(1),
            selection_kind: self.selection.map(|s| s.kind),
            selection_anchor: self.selection.map(|s| s.anchor),
            count: self.count,
            pending: self.pending,
            search_query: self.search_query().to_owned(),
            search_forward: match self.pending {
                PendingKey::Search { forward } => forward,
                _ => self.search.forward,
            },
            match_count: self.search.matches.len(),
            focused_match_index: self.search.focused_index,
            view: self.view(grid),
        }
    }

    /// Returns the selection span for `abs_row`, if any, across the entire grid.
    pub fn selection_span_for_row(
        &self,
        grid: &impl CopyGrid,
        abs_row: usize,
    ) -> Option<CopySelectionSpan> {
        let sel = self.selection?;
        let cols = grid.cols();
        if cols == 0 || abs_row >= grid.total_rows() {
            return None;
        }
        let (a, b) = if sel.anchor <= self.cursor {
            (sel.anchor, self.cursor)
        } else {
            (self.cursor, sel.anchor)
        };
        match sel.kind {
            CopySelectionKind::Char => {
                if abs_row < a.row || abs_row > b.row {
                    return None;
                }
                let start_col = if abs_row == a.row { a.col } else { 0 };
                let end_col = if abs_row == b.row {
                    grid.copy_row(abs_row).expand_wide_end(b.col)
                } else {
                    cols
                };
                (start_col < end_col).then_some(CopySelectionSpan {
                    row: abs_row,
                    start_col,
                    end_col,
                })
            }
            CopySelectionKind::Line => {
                let min_row = min(sel.anchor.row, self.cursor.row);
                let max_row = max(sel.anchor.row, self.cursor.row);
                if abs_row < min_row || abs_row > max_row {
                    return None;
                }
                Some(CopySelectionSpan {
                    row: abs_row,
                    start_col: 0,
                    end_col: cols,
                })
            }
            CopySelectionKind::Block => {
                let min_row = min(sel.anchor.row, self.cursor.row);
                let max_row = max(sel.anchor.row, self.cursor.row);
                if abs_row < min_row || abs_row > max_row {
                    return None;
                }
                let min_col = min(sel.anchor.col, self.cursor.col);
                let max_col = max(sel.anchor.col, self.cursor.col);
                let row = grid.copy_row(abs_row);
                let start_col = row.expand_wide_start(min_col);
                let end_col = row.expand_wide_end(max_col);
                (start_col < end_col).then_some(CopySelectionSpan {
                    row: abs_row,
                    start_col,
                    end_col,
                })
            }
        }
    }

    /// Returns search matches overlapping `abs_row` (capped at [`MAX_VIEWPORT_MATCHES`]).
    pub fn matches_for_row(&self, abs_row: usize) -> Vec<CopySearchMatch> {
        let start_idx = self.search.matches.partition_point(|m| m.end.row < abs_row);
        self.search.matches[start_idx..]
            .iter()
            .copied()
            .take_while(|m| m.start.row <= abs_row)
            .take(MAX_VIEWPORT_MATCHES)
            .collect()
    }

    /// Returns selection highlight spans for every selected row currently visible in the viewport.
    fn viewport_selection_spans(&self, grid: &impl CopyGrid) -> Vec<CopySelectionSpan> {
        let Some(sel) = self.selection else {
            return Vec::new();
        };
        let total = grid.total_rows();
        let vrows = grid.viewport_rows().max(1);
        let vis_start = self.viewport_top_row;
        let vis_end = (self.viewport_top_row + vrows).min(total);
        let min_row = min(sel.anchor.row, self.cursor.row).max(vis_start);
        let max_row = max(sel.anchor.row, self.cursor.row).min(vis_end.saturating_sub(1));
        if min_row > max_row || vis_start >= vis_end {
            return Vec::new();
        }
        (min_row..=max_row)
            .filter_map(|r| self.selection_span_for_row(grid, r))
            .collect()
    }

    fn take_count(&mut self) -> usize {
        self.count.take().unwrap_or(1).clamp(1, MAX_COUNT)
    }

    fn handle_escape(&mut self) -> CopyOutcome {
        if self.count.take().is_some() {
            return CopyOutcome::Handled;
        }
        if self.selection.take().is_some() {
            return CopyOutcome::Handled;
        }
        CopyOutcome::Exit
    }

    fn handle_g_prefix_key(&mut self, grid: &impl CopyGrid, key: CopyKey) -> CopyOutcome {
        self.pending = PendingKey::None;
        let total = grid.total_rows();
        match key {
            CopyKey::Char('g') => {
                let target_row = match self.count.take() {
                    Some(n) => n.clamp(1, MAX_COUNT).saturating_sub(1).min(total - 1),
                    None => 0,
                };
                self.move_to_row_col_zero(grid, target_row);
                CopyOutcome::Handled
            }
            CopyKey::Escape | CopyKey::Ctrl('c') => {
                self.count = None;
                CopyOutcome::Handled
            }
            _ => {
                self.count = None;
                CopyOutcome::Handled
            }
        }
    }

    fn handle_find_key(
        &mut self,
        grid: &impl CopyGrid,
        key: CopyKey,
        forward: bool,
        till: bool,
    ) -> CopyOutcome {
        self.pending = PendingKey::None;
        match key {
            CopyKey::Char(ch) => {
                let n = self.take_count();
                self.last_find = Some(LastCharFind { ch, forward, till });
                self.run_char_find(grid, ch, forward, till, n, false);
                CopyOutcome::Handled
            }
            CopyKey::Escape | CopyKey::Ctrl('c') => {
                self.count = None;
                CopyOutcome::Handled
            }
            _ => {
                self.count = None;
                CopyOutcome::Handled
            }
        }
    }

    fn begin_search(&mut self, forward: bool) {
        self.count = None;
        self.pending = PendingKey::Search { forward };
        self.search_input.clear();
        self.search_backup = Some(self.search.clone());
        self.search_origin = Some(self.cursor);
        self.search_origin_viewport_top = Some(self.viewport_top_row);
    }

    fn handle_search_key(
        &mut self,
        grid: &impl CopyGrid,
        key: CopyKey,
        forward: bool,
    ) -> CopyOutcome {
        match key {
            CopyKey::Escape | CopyKey::Ctrl('c') => {
                self.pending = PendingKey::None;
                self.search_input.clear();
                self.search = self.search_backup.take().unwrap_or_default();
                if let Some(origin) = self.search_origin.take() {
                    self.cursor = origin;
                    self.preferred_col = origin.col;
                }
                if let Some(top) = self.search_origin_viewport_top.take() {
                    self.viewport_top_row = top;
                }
                self.clamp_to_grid(grid);
                CopyOutcome::Handled
            }
            CopyKey::Enter => {
                self.pending = PendingKey::None;
                let query = std::mem::take(&mut self.search_input);
                self.search_backup = None;
                self.search_origin = None;
                self.search_origin_viewport_top = None;
                if query.is_empty() {
                    self.search = SearchState::default();
                } else if self.search.query != query {
                    self.apply_search_query(grid, &query, forward, self.cursor, true);
                }
                CopyOutcome::Handled
            }
            CopyKey::Backspace => {
                self.search_input.pop();
                if self.search_input.is_empty() {
                    self.search.query.clear();
                    self.search.compiled = None;
                    self.search.matches.clear();
                    self.search.focused_index = None;
                    if let Some(origin) = self.search_origin {
                        self.cursor = origin;
                        self.preferred_col = origin.col;
                    }
                    if let Some(top) = self.search_origin_viewport_top {
                        self.viewport_top_row = top;
                    }
                    self.clamp_to_grid(grid);
                } else {
                    let origin = self.search_origin.unwrap_or(self.cursor);
                    let query = self.search_input.clone();
                    self.apply_search_query(grid, &query, forward, origin, true);
                }
                CopyOutcome::Handled
            }
            CopyKey::Char(ch) => {
                if !ch.is_control()
                    && self.search_input.len() + ch.len_utf8() <= MAX_SEARCH_QUERY_BYTES
                {
                    self.search_input.push(ch);
                    let origin = self.search_origin.unwrap_or(self.cursor);
                    let query = self.search_input.clone();
                    self.apply_search_query(grid, &query, forward, origin, true);
                }
                CopyOutcome::Handled
            }
            _ => CopyOutcome::Ignored,
        }
    }

    fn toggle_selection(&mut self, kind: CopySelectionKind) {
        match self.selection {
            Some(sel) if sel.kind == kind => self.selection = None,
            Some(mut sel) => {
                sel.kind = kind;
                self.selection = Some(sel);
            }
            None => {
                self.selection = Some(SelectionState {
                    anchor: self.cursor,
                    kind,
                });
            }
        }
    }

    fn sync_viewport(&mut self, total_rows: usize, viewport_rows: usize) {
        let max_top = total_rows.saturating_sub(viewport_rows);
        if self.cursor.row < self.viewport_top_row {
            self.viewport_top_row = self.cursor.row;
        } else if self.cursor.row >= self.viewport_top_row + viewport_rows {
            self.viewport_top_row = self.cursor.row + 1 - viewport_rows;
        }
        self.viewport_top_row = self.viewport_top_row.min(max_top);
    }

    fn move_to_row_col_zero(&mut self, grid: &impl CopyGrid, row: usize) {
        let total = grid.total_rows();
        let vrows = grid.viewport_rows().max(1);
        self.cursor.row = row.min(total - 1);
        self.cursor.col = 0;
        self.preferred_col = 0;
        self.sync_viewport(total, vrows);
    }

    fn move_left(&mut self, grid: &impl CopyGrid, count: usize) {
        let row = grid.copy_row(self.cursor.row);
        let mut col = self.cursor.col;
        let steps = count.min(row.cells.len());
        for _ in 0..steps {
            if col == 0 {
                break;
            }
            col = row.snap_leading_col(col - 1);
        }
        self.cursor.col = col;
        self.preferred_col = col;
    }

    fn move_right(&mut self, grid: &impl CopyGrid, count: usize) {
        let row = grid.copy_row(self.cursor.row);
        let cols = row.cells.len();
        if cols == 0 {
            return;
        }
        let mut col = self.cursor.col;
        let steps = count.min(cols);
        for _ in 0..steps {
            let step = if row.cells[col].width == CopyCellWidth::Wide {
                2
            } else {
                1
            };
            let next = col + step;
            if next >= cols || row.cells[next].width == CopyCellWidth::LeadingSpacer {
                break;
            }
            col = row.snap_leading_col(next);
        }
        self.cursor.col = col;
        self.preferred_col = col;
    }

    fn move_vertical(&mut self, grid: &impl CopyGrid, down: bool, lines: usize) {
        let total = grid.total_rows();
        let cols = grid.cols();
        let vrows = grid.viewport_rows().max(1);
        let target_row = if down {
            self.cursor.row.saturating_add(lines).min(total - 1)
        } else {
            self.cursor.row.saturating_sub(lines)
        };
        self.cursor.row = target_row;
        let row = grid.copy_row(target_row);
        self.cursor.col = row.snap_leading_col(self.preferred_col.min(cols - 1));
        self.sync_viewport(total, vrows);
    }

    fn scroll_viewport_and_cursor(&mut self, grid: &impl CopyGrid, down: bool, lines: usize) {
        let total = grid.total_rows();
        let cols = grid.cols();
        let vrows = grid.viewport_rows().max(1);
        let max_top = total.saturating_sub(vrows);

        if down {
            self.viewport_top_row = self.viewport_top_row.saturating_add(lines).min(max_top);
            self.cursor.row = self.cursor.row.saturating_add(lines).min(total - 1);
        } else {
            self.viewport_top_row = self.viewport_top_row.saturating_sub(lines);
            self.cursor.row = self.cursor.row.saturating_sub(lines);
        }
        let row = grid.copy_row(self.cursor.row);
        self.cursor.col = row.snap_leading_col(self.preferred_col.min(cols - 1));
        self.sync_viewport(total, vrows);
    }

    fn run_char_find(
        &mut self,
        grid: &impl CopyGrid,
        target: char,
        forward: bool,
        till: bool,
        count: usize,
        is_repeat: bool,
    ) {
        let row = grid.copy_row(self.cursor.row);
        let cols = row.cells.len();
        if cols == 0 {
            return;
        }
        let mut remaining = count;
        if forward {
            let mut start_col = self.cursor.col;
            if is_repeat
                && till
                && let Some(adj) = next_leading_col_in_row(&row, start_col)
                && !row.cells[adj].hidden
                && row.cells[adj].ch == target
            {
                start_col = adj;
            }
            let mut found_col = None;
            for (col, c) in row.cells.iter().enumerate().take(cols).skip(start_col + 1) {
                if c.is_spacer() || c.hidden {
                    continue;
                }
                if c.ch == target {
                    remaining -= 1;
                    if remaining == 0 {
                        found_col = Some(col);
                        break;
                    }
                }
            }
            if let Some(hit) = found_col {
                let dest = if till {
                    prev_leading_col_in_row(&row, hit).unwrap_or(self.cursor.col)
                } else {
                    hit
                };
                self.cursor.col = dest;
                self.preferred_col = dest;
            }
        } else {
            let mut start_col = self.cursor.col;
            if is_repeat
                && till
                && let Some(adj) = prev_leading_col_in_row(&row, start_col)
                && !row.cells[adj].hidden
                && row.cells[adj].ch == target
            {
                start_col = adj;
            }
            let mut found_col = None;
            for col in (0..start_col).rev() {
                let c = &row.cells[col];
                if c.is_spacer() || c.hidden {
                    continue;
                }
                if c.ch == target {
                    remaining -= 1;
                    if remaining == 0 {
                        found_col = Some(col);
                        break;
                    }
                }
            }
            if let Some(hit) = found_col {
                let dest = if till {
                    next_leading_col_in_row(&row, hit).unwrap_or(self.cursor.col)
                } else {
                    hit
                };
                self.cursor.col = dest;
                self.preferred_col = dest;
            }
        }
    }

    fn move_paragraph_forward(&mut self, grid: &impl CopyGrid, count: usize) {
        let total = grid.total_rows();
        let vrows = grid.viewport_rows().max(1);
        let mut row = self.cursor.row;
        for _ in 0..count {
            if row + 1 >= total {
                break;
            }
            while row + 1 < total && grid.copy_row(row).is_blank() {
                row += 1;
            }
            while row + 1 < total && !grid.copy_row(row).is_blank() {
                row += 1;
            }
        }
        self.cursor = CopyPoint::new(row, 0);
        self.preferred_col = 0;
        self.sync_viewport(total, vrows);
    }

    fn move_paragraph_backward(&mut self, grid: &impl CopyGrid, count: usize) {
        let total = grid.total_rows();
        let vrows = grid.viewport_rows().max(1);
        let mut row = self.cursor.row;
        for _ in 0..count {
            if row == 0 {
                break;
            }
            while row > 0 && grid.copy_row(row).is_blank() {
                row -= 1;
            }
            while row > 0 && !grid.copy_row(row).is_blank() {
                row -= 1;
            }
        }
        self.cursor = CopyPoint::new(row, 0);
        self.preferred_col = 0;
        self.sync_viewport(total, vrows);
    }

    fn move_word_forward(&mut self, grid: &impl CopyGrid, count: usize, big_word: bool) {
        let mut walker = RowWalker::new(grid);
        let mut pos = self.cursor;
        for _ in 0..count {
            let Some(next) = walker.next_word_start(pos, big_word) else {
                break;
            };
            if next == pos {
                break;
            }
            pos = next;
        }
        self.cursor = pos;
        self.preferred_col = pos.col;
        self.sync_viewport(grid.total_rows(), grid.viewport_rows().max(1));
    }

    fn move_word_backward(&mut self, grid: &impl CopyGrid, count: usize, big_word: bool) {
        let mut walker = RowWalker::new(grid);
        let mut pos = self.cursor;
        for _ in 0..count {
            let Some(prev) = walker.prev_word_start(pos, big_word) else {
                break;
            };
            if prev == pos {
                break;
            }
            pos = prev;
        }
        self.cursor = pos;
        self.preferred_col = pos.col;
        self.sync_viewport(grid.total_rows(), grid.viewport_rows().max(1));
    }

    fn move_word_end(&mut self, grid: &impl CopyGrid, count: usize, big_word: bool) {
        let mut walker = RowWalker::new(grid);
        let mut pos = self.cursor;
        for _ in 0..count {
            let Some(end) = walker.next_word_end(pos, big_word) else {
                break;
            };
            if end == pos {
                break;
            }
            pos = end;
        }
        self.cursor = pos;
        self.preferred_col = pos.col;
        self.sync_viewport(grid.total_rows(), grid.viewport_rows().max(1));
    }

    fn apply_search_query(
        &mut self,
        grid: &impl CopyGrid,
        query: &str,
        forward: bool,
        origin: CopyPoint,
        inclusive_origin: bool,
    ) {
        self.search.query = query.to_owned();
        self.search.forward = forward;
        self.search.compiled = build_search_regex(query);
        self.search.matches = self
            .search
            .compiled
            .as_ref()
            .map_or_else(Vec::new, |re| find_grid_matches_with_regex(grid, re));
        self.search.focused_index = None;

        if self.search.matches.is_empty() {
            return;
        }

        let idx = pick_match_index(&self.search.matches, origin, forward, inclusive_origin);
        self.focus_match(grid, idx);
    }

    fn step_search(&mut self, grid: &impl CopyGrid, forward: bool, count: usize) {
        if self.search.matches.is_empty() {
            return;
        }
        let len = self.search.matches.len();
        let step = count % len;
        let idx = if let Some(cur) = self.search.focused_index
            && self
                .search
                .matches
                .get(cur)
                .is_some_and(|m| m.start == self.cursor)
        {
            if forward {
                (cur + step) % len
            } else {
                (cur + len - step) % len
            }
        } else {
            let base = pick_match_index(&self.search.matches, self.cursor, forward, false);
            let extra = count.saturating_sub(1) % len;
            if forward {
                (base + extra) % len
            } else {
                (base + len - extra) % len
            }
        };
        self.focus_match(grid, idx);
    }

    fn focus_match(&mut self, grid: &impl CopyGrid, idx: usize) {
        if let Some(m) = self.search.matches.get(idx).copied() {
            self.search.focused_index = Some(idx);
            let row = grid.copy_row(m.start.row);
            self.cursor = CopyPoint::new(m.start.row, row.snap_leading_col(m.start.col));
            self.preferred_col = self.cursor.col;
            self.sync_viewport(grid.total_rows(), grid.viewport_rows().max(1));
        }
    }

    fn yank_selection(&self, grid: &impl CopyGrid) -> String {
        let Some(sel) = self.selection else {
            return String::new();
        };
        let cols = grid.cols();
        let total = grid.total_rows();
        if cols == 0 || total == 0 {
            return String::new();
        }
        match sel.kind {
            CopySelectionKind::Char => {
                let (a, b) = if sel.anchor <= self.cursor {
                    (sel.anchor, self.cursor)
                } else {
                    (self.cursor, sel.anchor)
                };
                let mut out = String::new();
                for r in a.row..=b.row.min(total - 1) {
                    let row = grid.copy_row(r);
                    let start = if r == a.row { a.col } else { 0 };
                    let raw_end = if r == b.row {
                        row.expand_wide_end(b.col)
                    } else {
                        cols
                    };
                    let end = if row.wrapped {
                        raw_end
                    } else {
                        raw_end.min(row.trimmed_end_col())
                    };
                    if start < end {
                        out.push_str(&row.extract_slice(start, end, false));
                    }
                    if r < b.row && !row.wrapped {
                        out.push('\n');
                    }
                }
                out
            }
            CopySelectionKind::Line => {
                let min_row = min(sel.anchor.row, self.cursor.row);
                let max_row = max(sel.anchor.row, self.cursor.row).min(total - 1);
                let mut out = String::new();
                for r in min_row..=max_row {
                    let row = grid.copy_row(r);
                    out.push_str(&row.extract_slice(0, cols, !row.wrapped));
                    if r < max_row && !row.wrapped {
                        out.push('\n');
                    }
                }
                out
            }
            CopySelectionKind::Block => {
                let min_row = min(sel.anchor.row, self.cursor.row);
                let max_row = max(sel.anchor.row, self.cursor.row).min(total - 1);
                let min_col = min(sel.anchor.col, self.cursor.col);
                let max_col = max(sel.anchor.col, self.cursor.col);
                let mut lines = Vec::with_capacity(max_row - min_row + 1);
                for r in min_row..=max_row {
                    let row = grid.copy_row(r);
                    let start = row.expand_wide_start(min_col);
                    let end = row.expand_wide_end(max_col);
                    lines.push(row.extract_slice(start, end, true));
                }
                lines.join("\n")
            }
        }
    }

    fn yank_to_line_end(&self, grid: &impl CopyGrid) -> String {
        let total = grid.total_rows();
        let cols = grid.cols();
        if total == 0 || cols == 0 {
            return String::new();
        }
        let mut r = self.cursor.row.min(total - 1);
        let mut out = String::new();
        let mut first_row = true;
        loop {
            let row = grid.copy_row(r);
            let start = if first_row { self.cursor.col } else { 0 };
            let end = if row.wrapped {
                cols
            } else {
                row.trimmed_end_col()
            };
            if start < end {
                out.push_str(&row.extract_slice(start, end, false));
            }
            if !row.wrapped || r + 1 >= total {
                if !row.wrapped {
                    let trimmed_len = out.trim_end_matches(' ').len();
                    out.truncate(trimmed_len);
                }
                break;
            }
            first_row = false;
            r += 1;
        }
        out
    }
}

fn next_leading_col_in_row(row: &CopyRow, col: usize) -> Option<usize> {
    ((col + 1)..row.cells.len()).find(|&c| !row.cells[c].is_spacer())
}

fn prev_leading_col_in_row(row: &CopyRow, col: usize) -> Option<usize> {
    (0..col).rev().find(|&c| !row.cells[c].is_spacer())
}

fn classify_cell(cell: &CopyCell, big_word: bool) -> CharClass {
    if cell.is_blank_for_motion() {
        return CharClass::Whitespace;
    }
    if big_word {
        return CharClass::Word;
    }
    if cell.ch.is_alphanumeric() || cell.ch == '_' {
        CharClass::Word
    } else {
        CharClass::Punct
    }
}

struct RowWalker<'a, G: CopyGrid> {
    grid: &'a G,
    total_rows: usize,
    cols: usize,
    cached: Option<(usize, CopyRow)>,
}

impl<'a, G: CopyGrid> RowWalker<'a, G> {
    fn new(grid: &'a G) -> Self {
        Self {
            grid,
            total_rows: grid.total_rows(),
            cols: grid.cols(),
            cached: None,
        }
    }

    fn row(&mut self, abs_row: usize) -> &CopyRow {
        if self.cached.as_ref().is_none_or(|(r, _)| *r != abs_row) {
            self.cached = Some((abs_row, self.grid.copy_row(abs_row)));
        }
        &self.cached.as_ref().expect("cached above").1
    }

    fn cell_class(&mut self, p: CopyPoint, big_word: bool) -> CharClass {
        let cell = &self.row(p.row).cells[p.col];
        classify_cell(cell, big_word)
    }

    /// Next non-spacer cell and whether a hard newline separated `p` from the returned cell.
    fn next_cell(&mut self, p: CopyPoint) -> Option<(CopyPoint, bool)> {
        let cols = self.cols;
        let total_rows = self.total_rows;
        let mut col = p.col + 1;
        let row_ref = self.row(p.row);
        while col < cols {
            if !row_ref.cells[col].is_spacer() {
                return Some((CopyPoint::new(p.row, col), false));
            }
            col += 1;
        }
        let hard_break = !row_ref.wrapped;
        let mut r = p.row + 1;
        while r < total_rows {
            let next_row = self.row(r);
            if let Some(c) = (0..cols).find(|&c| !next_row.cells[c].is_spacer()) {
                return Some((CopyPoint::new(r, c), hard_break || r > p.row + 1));
            }
            r += 1;
        }
        None
    }

    /// Previous non-spacer cell and whether a hard newline separated `p` from the returned cell.
    fn prev_cell(&mut self, p: CopyPoint) -> Option<(CopyPoint, bool)> {
        let cols = self.cols;
        if p.col > 0 {
            let row_ref = self.row(p.row);
            if let Some(c) = (0..p.col).rev().find(|&c| !row_ref.cells[c].is_spacer()) {
                return Some((CopyPoint::new(p.row, c), false));
            }
        }
        let mut r = p.row;
        while r > 0 {
            r -= 1;
            let prev_row = self.row(r);
            let hard_break = !prev_row.wrapped || r + 1 < p.row;
            if let Some(c) = (0..cols).rev().find(|&c| !prev_row.cells[c].is_spacer()) {
                return Some((CopyPoint::new(r, c), hard_break));
            }
        }
        None
    }

    fn next_word_start(&mut self, start: CopyPoint, big_word: bool) -> Option<CopyPoint> {
        let cls0 = self.cell_class(start, big_word);
        let mut cur = start;
        let mut crossed_hard_break = false;
        let mut last_non_ws = (cls0 != CharClass::Whitespace).then_some(start);

        if cls0 != CharClass::Whitespace {
            while let Some((next, hard)) = self.next_cell(cur) {
                if hard {
                    cur = next;
                    crossed_hard_break = true;
                    break;
                }
                let cls = self.cell_class(next, big_word);
                if cls != cls0 {
                    cur = next;
                    break;
                }
                last_non_ws = Some(next);
                cur = next;
            }
            if cur == start && !crossed_hard_break {
                return None;
            }
            // If we never left the starting run because we hit EOF, land on its last cell.
            if self.next_cell(cur).is_none()
                && !crossed_hard_break
                && self.cell_class(cur, big_word) == cls0
            {
                return last_non_ws;
            }
        } else {
            let (next, _) = self.next_cell(cur)?;
            cur = next;
        }

        loop {
            let cls = self.cell_class(cur, big_word);
            if cls != CharClass::Whitespace {
                return Some(cur);
            }
            match self.next_cell(cur) {
                Some((next, _)) => cur = next,
                None => return last_non_ws,
            }
        }
    }

    fn next_word_end(&mut self, start: CopyPoint, big_word: bool) -> Option<CopyPoint> {
        let (mut cur, _) = self.next_cell(start)?;
        while self.cell_class(cur, big_word) == CharClass::Whitespace {
            cur = self.next_cell(cur)?.0;
        }
        let target_cls = self.cell_class(cur, big_word);
        while let Some((next, hard)) = self.next_cell(cur) {
            if hard || self.cell_class(next, big_word) != target_cls {
                break;
            }
            cur = next;
        }
        Some(cur)
    }

    fn prev_word_start(&mut self, start: CopyPoint, big_word: bool) -> Option<CopyPoint> {
        let (mut cur, _) = self.prev_cell(start)?;
        while self.cell_class(cur, big_word) == CharClass::Whitespace {
            cur = match self.prev_cell(cur) {
                Some((prev, _)) => prev,
                None => return Some(CopyPoint::new(0, 0)),
            };
        }
        let target_cls = self.cell_class(cur, big_word);
        while let Some((prev, hard)) = self.prev_cell(cur) {
            if hard || self.cell_class(prev, big_word) != target_cls {
                break;
            }
            cur = prev;
        }
        Some(cur)
    }
}

fn build_search_regex(query: &str) -> Option<regex::Regex> {
    if query.is_empty() || query.len() > MAX_SEARCH_QUERY_BYTES {
        return None;
    }
    let has_upper = query.chars().any(char::is_uppercase);
    let compile = |pat: &str| {
        regex::RegexBuilder::new(pat)
            .case_insensitive(!has_upper)
            .size_limit(MAX_REGEX_SIZE_BYTES)
            .dfa_size_limit(MAX_REGEX_SIZE_BYTES)
            .build()
    };
    match compile(query) {
        Ok(re) => Some(re),
        Err(regex::Error::Syntax(_)) => compile(&regex::escape(query)).ok(),
        Err(_) => None,
    }
}

fn find_grid_matches_with_regex(grid: &impl CopyGrid, re: &regex::Regex) -> Vec<CopySearchMatch> {
    let total = grid.total_rows();
    let mut out = Vec::new();
    let mut text = String::new();
    let mut at: Vec<(usize, CopyPoint, bool)> = Vec::new();

    grid.for_each_copy_row(|abs_row, row| {
        for (col, c) in row.cells.iter().enumerate() {
            if c.is_spacer() {
                continue;
            }
            at.push((
                text.len(),
                CopyPoint::new(abs_row, col),
                c.width == CopyCellWidth::Wide,
            ));
            c.push_text(&mut text, true);
        }
        if row.wrapped && abs_row + 1 < total {
            return true;
        }
        if !at.is_empty() {
            let point_at = |byte: usize| -> (CopyPoint, bool) {
                let i = at.partition_point(|(b, _, _)| *b <= byte).saturating_sub(1);
                (at[i].1, at[i].2)
            };
            for m in re.find_iter(&text) {
                if m.start() == m.end() {
                    continue;
                }
                let (start, _) = point_at(m.start());
                let (end, end_wide) = point_at(m.end() - 1);
                out.push(CopySearchMatch {
                    start,
                    end,
                    end_wide,
                });
                if out.len() >= MAX_SEARCH_MATCHES {
                    break;
                }
            }
        }
        text.clear();
        at.clear();
        out.len() < MAX_SEARCH_MATCHES
    });
    out
}

fn pick_match_index(
    matches: &[CopySearchMatch],
    origin: CopyPoint,
    forward: bool,
    inclusive_origin: bool,
) -> usize {
    if forward {
        matches
            .iter()
            .position(|m| {
                if inclusive_origin {
                    m.start >= origin
                } else {
                    m.start > origin
                }
            })
            .unwrap_or(0)
    } else {
        matches
            .iter()
            .rposition(|m| {
                if inclusive_origin {
                    m.start <= origin
                } else {
                    m.start < origin
                }
            })
            .unwrap_or(matches.len() - 1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MockGrid {
        cols: usize,
        viewport_rows: usize,
        rows: Vec<CopyRow>,
    }

    impl MockGrid {
        fn from_lines(cols: usize, viewport_rows: usize, lines: &[&str]) -> Self {
            let rows = lines
                .iter()
                .map(|line| {
                    let mut cells = vec![CopyCell::blank(); cols];
                    for (col, ch) in line.chars().enumerate() {
                        if col >= cols {
                            break;
                        }
                        cells[col] = CopyCell {
                            ch,
                            zw: Vec::new(),
                            width: CopyCellWidth::Narrow,
                            hidden: false,
                        };
                    }
                    CopyRow {
                        cells,
                        wrapped: false,
                    }
                })
                .collect();
            Self {
                cols,
                viewport_rows,
                rows,
            }
        }
    }

    impl CopyGrid for MockGrid {
        fn cols(&self) -> usize {
            self.cols
        }

        fn viewport_rows(&self) -> usize {
            self.viewport_rows
        }

        fn total_rows(&self) -> usize {
            self.rows.len()
        }

        fn copy_row(&self, abs_row: usize) -> CopyRow {
            self.rows[abs_row].clone()
        }
    }

    fn feed(cm: &mut CopyMode, grid: &MockGrid, keys: &[CopyKey]) -> CopyOutcome {
        let mut last = CopyOutcome::Ignored;
        for &k in keys {
            last = cm.handle_key(grid, k);
        }
        last
    }

    fn chars(s: &str) -> Vec<CopyKey> {
        s.chars().map(CopyKey::Char).collect()
    }

    #[test]
    fn basic_motions_and_clamping() {
        let grid = MockGrid::from_lines(10, 4, &["  alpha", "beta", "gamma", "delta", "epsilon"]);
        let mut cm = CopyMode::new(&grid, CopyPoint::new(4, 3), 1);
        assert_eq!(cm.cursor(), CopyPoint::new(4, 3));

        feed(&mut cm, &grid, &chars("hh"));
        assert_eq!(cm.cursor(), CopyPoint::new(4, 1));
        feed(&mut cm, &grid, &chars("ll"));
        assert_eq!(cm.cursor(), CopyPoint::new(4, 3));
        feed(&mut cm, &grid, &chars("kkkk"));
        assert_eq!(cm.cursor(), CopyPoint::new(0, 3));
        // Scrollback viewport synced to 0 when cursor moved above row 1.
        assert_eq!(cm.viewport_top_row(), 0);
        feed(&mut cm, &grid, &chars("0"));
        assert_eq!(cm.cursor(), CopyPoint::new(0, 0));
        feed(&mut cm, &grid, &chars("^"));
        assert_eq!(cm.cursor(), CopyPoint::new(0, 2));
        feed(&mut cm, &grid, &chars("$"));
        assert_eq!(cm.cursor(), CopyPoint::new(0, 6));
    }

    #[test]
    fn numeric_counts_and_overflow_clamping() {
        let grid = MockGrid::from_lines(20, 4, &["one", "two", "three", "four", "five", "six"]);
        let mut cm = CopyMode::new(&grid, CopyPoint::new(0, 0), 0);

        feed(&mut cm, &grid, &chars("3j"));
        assert_eq!(cm.cursor(), CopyPoint::new(3, 0));
        assert_eq!(cm.count(), None);

        // Huge count is clamped to MAX_COUNT and grid bounds without slow looping.
        feed(&mut cm, &grid, &chars("999999999"));
        assert_eq!(cm.count(), Some(MAX_COUNT));
        feed(&mut cm, &grid, &chars("j"));
        assert_eq!(cm.cursor(), CopyPoint::new(5, 0));
        assert_eq!(cm.count(), None);

        // 0 after a digit extends the count (10 -> row 10 clamped to 5), Escape clears count.
        feed(&mut cm, &grid, &chars("10"));
        assert_eq!(cm.count(), Some(10));
        assert_eq!(cm.handle_key(&grid, CopyKey::Escape), CopyOutcome::Handled);
        assert_eq!(cm.count(), None);
        assert_eq!(cm.handle_key(&grid, CopyKey::Escape), CopyOutcome::Exit);
    }

    #[test]
    fn word_and_big_word_motions() {
        let grid = MockGrid::from_lines(30, 3, &["foo.bar_1  baz-qux", "  next"]);
        let mut cm = CopyMode::new(&grid, CopyPoint::new(0, 0), 0);

        feed(&mut cm, &grid, &chars("w"));
        assert_eq!(cm.cursor(), CopyPoint::new(0, 3)); // '.'
        feed(&mut cm, &grid, &chars("w"));
        assert_eq!(cm.cursor(), CopyPoint::new(0, 4)); // 'bar_1'
        feed(&mut cm, &grid, &chars("w"));
        assert_eq!(cm.cursor(), CopyPoint::new(0, 11)); // 'baz'
        feed(&mut cm, &grid, &chars("e"));
        assert_eq!(cm.cursor(), CopyPoint::new(0, 13)); // 'z'
        feed(&mut cm, &grid, &chars("E"));
        assert_eq!(cm.cursor(), CopyPoint::new(0, 17)); // 'x'
        feed(&mut cm, &grid, &chars("W"));
        assert_eq!(cm.cursor(), CopyPoint::new(1, 2)); // 'next'
        feed(&mut cm, &grid, &chars("B"));
        assert_eq!(cm.cursor(), CopyPoint::new(0, 11)); // 'baz-qux'
        feed(&mut cm, &grid, &chars("b"));
        assert_eq!(cm.cursor(), CopyPoint::new(0, 4)); // 'bar_1'
    }

    #[test]
    fn viewport_scroll_and_paragraph_motions() {
        let lines = [
            "p1 a", "p1 b", "", "p2 a", "p2 b", "", "p3 a", "p3 b", "p3 c", "p3 d",
        ];
        let grid = MockGrid::from_lines(10, 4, &lines);
        let mut cm = CopyMode::new(&grid, CopyPoint::new(0, 0), 0);

        feed(&mut cm, &grid, &chars("}"));
        assert_eq!(cm.cursor(), CopyPoint::new(2, 0));
        feed(&mut cm, &grid, &chars("}"));
        assert_eq!(cm.cursor(), CopyPoint::new(5, 0));
        feed(&mut cm, &grid, &chars("{"));
        assert_eq!(cm.cursor(), CopyPoint::new(2, 0));
        feed(&mut cm, &grid, &chars("G"));
        assert_eq!(cm.cursor(), CopyPoint::new(9, 0));
        assert_eq!(cm.viewport_top_row(), 6);
        feed(&mut cm, &grid, &chars("H"));
        assert_eq!(cm.cursor(), CopyPoint::new(6, 0));
        feed(&mut cm, &grid, &chars("M"));
        assert_eq!(cm.cursor(), CopyPoint::new(7, 0));
        feed(&mut cm, &grid, &chars("L"));
        assert_eq!(cm.cursor(), CopyPoint::new(9, 0));
        feed(&mut cm, &grid, &chars("gg"));
        assert_eq!(cm.cursor(), CopyPoint::new(0, 0));
        assert_eq!(cm.viewport_top_row(), 0);
        feed(&mut cm, &grid, &chars("4G"));
        assert_eq!(cm.cursor(), CopyPoint::new(3, 0));
        feed(&mut cm, &grid, &chars("2gg"));
        assert_eq!(cm.cursor(), CopyPoint::new(1, 0));

        assert_eq!(
            cm.handle_key(&grid, CopyKey::Ctrl('d')),
            CopyOutcome::Handled
        );
        assert_eq!(cm.viewport_top_row(), 2);
        assert_eq!(cm.cursor().row, 3);
        assert_eq!(
            cm.handle_key(&grid, CopyKey::Ctrl('f')),
            CopyOutcome::Handled
        );
        assert_eq!(cm.viewport_top_row(), 6);
        assert_eq!(
            cm.handle_key(&grid, CopyKey::Ctrl('b')),
            CopyOutcome::Handled
        );
        assert_eq!(cm.viewport_top_row(), 2);
        assert_eq!(
            cm.handle_key(&grid, CopyKey::Ctrl('u')),
            CopyOutcome::Handled
        );
        assert_eq!(cm.viewport_top_row(), 0);
    }

    #[test]
    fn char_find_and_repeat() {
        let grid = MockGrid::from_lines(20, 2, &["abxcdxefx"]);
        let mut cm = CopyMode::new(&grid, CopyPoint::new(0, 0), 0);

        feed(&mut cm, &grid, &chars("f"));
        assert_eq!(
            cm.pending(),
            PendingKey::Find {
                forward: true,
                till: false
            }
        );
        feed(&mut cm, &grid, &chars("x"));
        assert_eq!(cm.pending(), PendingKey::None);
        assert_eq!(cm.cursor().col, 2);
        feed(&mut cm, &grid, &chars(";"));
        assert_eq!(cm.cursor().col, 5);
        feed(&mut cm, &grid, &chars(","));
        assert_eq!(cm.cursor().col, 2);

        feed(&mut cm, &grid, &chars("0tx"));
        assert_eq!(cm.cursor().col, 1);
        feed(&mut cm, &grid, &chars(";"));
        assert_eq!(cm.cursor().col, 4);
        feed(&mut cm, &grid, &chars("Tx"));
        assert_eq!(cm.cursor().col, 3);
        feed(&mut cm, &grid, &chars("Fx"));
        assert_eq!(cm.cursor().col, 2);
    }

    #[test]
    fn visual_selections_swap_and_yank() {
        let grid = MockGrid::from_lines(10, 4, &["abcd", "efgh", "ijkl"]);
        let mut cm = CopyMode::new(&grid, CopyPoint::new(0, 1), 0);

        // Characterwise + o swap
        feed(&mut cm, &grid, &chars("vjl"));
        assert_eq!(cm.selection_kind(), Some(CopySelectionKind::Char));
        assert_eq!(cm.selection_anchor(), Some(CopyPoint::new(0, 1)));
        assert_eq!(cm.cursor(), CopyPoint::new(1, 2));
        feed(&mut cm, &grid, &chars("o"));
        assert_eq!(cm.cursor(), CopyPoint::new(0, 1));
        assert_eq!(cm.selection_anchor(), Some(CopyPoint::new(1, 2)));
        assert_eq!(
            cm.handle_key(&grid, CopyKey::Char('y')),
            CopyOutcome::Yank("bcd\nefg".to_owned())
        );

        // Linewise
        let mut cm = CopyMode::new(&grid, CopyPoint::new(0, 2), 0);
        feed(&mut cm, &grid, &chars("Vj"));
        assert_eq!(
            cm.handle_key(&grid, CopyKey::Enter),
            CopyOutcome::Yank("abcd\nefgh".to_owned())
        );

        // Blockwise
        let mut cm = CopyMode::new(&grid, CopyPoint::new(0, 1), 0);
        cm.handle_key(&grid, CopyKey::Ctrl('v'));
        feed(&mut cm, &grid, &chars("jjl"));
        let view = cm.view(&grid);
        assert_eq!(
            view.selection_spans,
            vec![
                CopySelectionSpan {
                    row: 0,
                    start_col: 1,
                    end_col: 3,
                },
                CopySelectionSpan {
                    row: 1,
                    start_col: 1,
                    end_col: 3,
                },
                CopySelectionSpan {
                    row: 2,
                    start_col: 1,
                    end_col: 3,
                },
            ]
        );
        assert_eq!(
            cm.handle_key(&grid, CopyKey::Char('y')),
            CopyOutcome::Yank("bc\nfg\njk".to_owned())
        );

        // Y yanks cursor to EOL
        let mut cm = CopyMode::new(&grid, CopyPoint::new(1, 1), 0);
        assert_eq!(
            cm.handle_key(&grid, CopyKey::Char('Y')),
            CopyOutcome::Yank("fgh".to_owned())
        );
    }

    #[test]
    fn key_event_mapping_handles_modifiers_and_releases() {
        let release = KeyEvent {
            key: Key::Char('j'),
            mods: 0,
            action: KeyAction::Release,
            text: "j".into(),
            shifted: None,
            base_layout: None,
        };
        assert_eq!(CopyKey::from_key_event(&release), None);

        let ctrl_v = KeyEvent {
            key: Key::Char('v'),
            mods: mods::CTRL,
            action: KeyAction::Press,
            text: "".into(),
            shifted: None,
            base_layout: None,
        };
        assert_eq!(CopyKey::from_key_event(&ctrl_v), Some(CopyKey::Ctrl('v')));

        let shift_g = KeyEvent {
            key: Key::Char('g'),
            mods: mods::SHIFT,
            action: KeyAction::Press,
            text: "G".into(),
            shifted: Some('G'),
            base_layout: None,
        };
        assert_eq!(CopyKey::from_key_event(&shift_g), Some(CopyKey::Char('G')));

        let cmd_c = KeyEvent {
            key: Key::Char('c'),
            mods: mods::SUPER,
            action: KeyAction::Press,
            text: "c".into(),
            shifted: None,
            base_layout: None,
        };
        assert_eq!(CopyKey::from_key_event(&cmd_c), None);
    }

    fn term(cols: u16, rows: u16) -> crate::Terminal {
        crate::Terminal::new(
            thurm_proto::PaneSize {
                cols,
                rows,
                cell_width: 10,
                cell_height: 20,
            },
            crate::EngineConfig::default(),
        )
    }

    fn feed_term(t: &mut crate::Terminal, keys: &[CopyKey]) -> CopyOutcome {
        let mut last = CopyOutcome::Ignored;
        for &k in keys {
            last = t.copy_mode_key(k);
        }
        last
    }

    #[test]
    fn terminal_scrollback_search_incremental_wrap_and_cancel() {
        let mut t = term(12, 3);
        for i in 0..10 {
            t.advance(format!("line{i:02} needle-tail\r\n").as_bytes());
        }
        t.advance(b"bottom");

        let snap = t.enter_copy_mode();
        assert!(t.is_copy_mode());
        let total = snap.total_rows;
        assert!(total >= 11);

        // Incremental backward search across soft-wrapped lines in scrollback.
        feed_term(&mut t, &chars("?"));
        assert_eq!(
            t.copy_mode().unwrap().pending(),
            PendingKey::Search { forward: false }
        );
        feed_term(&mut t, &chars("needle-"));
        let mid_snap = t.copy_mode_snapshot().unwrap();
        assert_eq!(mid_snap.search_query, "needle-");
        assert_eq!(mid_snap.match_count, 10);
        // Backspace edits query cleanly.
        assert_eq!(t.copy_mode_key(CopyKey::Backspace), CopyOutcome::Handled);
        assert_eq!(t.copy_mode_snapshot().unwrap().search_query, "needle");

        // Escape restores pre-search cursor & viewport.
        let origin_cursor = snap.cursor;
        let origin_top = snap.viewport_top_row;
        assert_eq!(t.copy_mode_key(CopyKey::Escape), CopyOutcome::Handled);
        let after_esc = t.copy_mode_snapshot().unwrap();
        assert_eq!(after_esc.pending, PendingKey::None);
        assert_eq!(after_esc.cursor, origin_cursor);
        assert_eq!(after_esc.viewport_top_row, origin_top);

        // Commit forward search from top of scrollback, then step with n / N and wrap.
        feed_term(&mut t, &chars("gg/needle-tail"));
        assert_eq!(t.copy_mode_key(CopyKey::Enter), CopyOutcome::Handled);
        let first = t.copy_mode_snapshot().unwrap();
        assert_eq!(first.pending, PendingKey::None);
        assert_eq!(first.focused_match_index, Some(0));
        assert_eq!(first.cursor, CopyPoint::new(0, 7));

        feed_term(&mut t, &chars("n"));
        assert_eq!(t.copy_mode_snapshot().unwrap().focused_match_index, Some(1));
        feed_term(&mut t, &chars("N"));
        assert_eq!(t.copy_mode_snapshot().unwrap().focused_match_index, Some(0));
        feed_term(&mut t, &chars("N"));
        // Wraps backward to the newest match.
        assert_eq!(t.copy_mode_snapshot().unwrap().focused_match_index, Some(9));
        feed_term(&mut t, &chars("n"));
        // Wraps forward back to match 0.
        assert_eq!(t.copy_mode_snapshot().unwrap().focused_match_index, Some(0));

        // Snapshot exposes SEARCH_MATCH / SEARCH_FOCUS cell flags and Copy cursor.
        let mut client = crate::ClientView::new();
        let frame = t.snapshot(1, &mut client).unwrap().frame;
        assert_eq!(frame.cursor.shape, thurm_proto::CursorShape::Block);
        let focused_chars: String = frame.lines[0]
            .cells
            .iter()
            .filter(|c| c.flags & thurm_proto::cell_flags::SEARCH_FOCUS != 0)
            .map(|c| c.ch)
            .collect();
        assert_eq!(focused_chars, "needl");
    }

    #[test]
    fn search_query_is_bounded_to_1024_bytes() {
        let mut t = term(20, 3);
        t.advance(b"hello world");
        t.enter_copy_mode();
        feed_term(&mut t, &chars("/"));
        for _ in 0..1200 {
            t.copy_mode_key(CopyKey::Char('a'));
        }
        assert_eq!(
            t.copy_mode().unwrap().search_query().len(),
            MAX_SEARCH_QUERY_BYTES
        );
    }

    #[test]
    fn wide_chars_and_emoji_navigation_selection_and_snapshot() {
        let mut t = term(20, 3);
        // "a" (0), "中" (1..=2), "文" (3..=4), "b" (5)
        t.advance("a中文b\r\nabcdef".as_bytes());
        t.enter_copy_mode();

        // Jump to row 0 col 0, step right over wide char spacers.
        feed_term(&mut t, &chars("gg"));
        assert_eq!(t.copy_mode().unwrap().cursor(), CopyPoint::new(0, 0));
        feed_term(&mut t, &chars("l"));
        assert_eq!(t.copy_mode().unwrap().cursor(), CopyPoint::new(0, 1));
        assert!(t.copy_mode_view().unwrap().cursor_wide);
        feed_term(&mut t, &chars("l"));
        assert_eq!(t.copy_mode().unwrap().cursor(), CopyPoint::new(0, 3));
        feed_term(&mut t, &chars("l"));
        assert_eq!(t.copy_mode().unwrap().cursor(), CopyPoint::new(0, 5));
        feed_term(&mut t, &chars("h"));
        assert_eq!(t.copy_mode().unwrap().cursor(), CopyPoint::new(0, 3));

        // Vertical motion onto spacer column snaps left, then restores preferred_col below.
        feed_term(&mut t, &chars("j04lk"));
        // Row 1 col 4 ('e') -> up: preferred_col is 4, row 0 col 4 is Spacer -> snaps to col 3.
        assert_eq!(t.copy_mode().unwrap().cursor(), CopyPoint::new(0, 3));
        feed_term(&mut t, &chars("j"));
        assert_eq!(t.copy_mode().unwrap().cursor(), CopyPoint::new(1, 4));

        // Select wide chars and verify both halves get SELECTED flag in snapshot & clean yank.
        feed_term(&mut t, &chars("kvh"));
        let view = t.copy_mode_view().unwrap();
        assert_eq!(
            view.selection_spans,
            vec![CopySelectionSpan {
                row: 0,
                start_col: 1,
                end_col: 5,
            }]
        );
        let mut client = crate::ClientView::new();
        let frame = t.snapshot(1, &mut client).unwrap().frame;
        let selected_cols: Vec<usize> = frame.lines[0]
            .cells
            .iter()
            .enumerate()
            .filter(|(_, c)| c.flags & thurm_proto::cell_flags::SELECTED != 0)
            .map(|(i, _)| i)
            .collect();
        assert_eq!(selected_cols, vec![1, 2, 3, 4]);
        assert_eq!(
            t.copy_mode_key(CopyKey::Char('y')),
            CopyOutcome::Yank("中文".to_owned())
        );
        assert!(!t.is_copy_mode());
    }

    #[test]
    fn sgr8_concealed_text_is_blanked_on_yank_search_and_motions() {
        let mut t = term(30, 4);
        t.advance("user \x1b[8mhunter2 秘\x1b[m ok\r\n".as_bytes());
        t.advance("\x1b[8msecret\x1b[m visible".as_bytes());

        t.enter_copy_mode();

        // 1. Search MUST NOT match inside concealed text, while visible text after it matches.
        feed_term(&mut t, &chars("gg/hunter2"));
        assert_eq!(t.copy_mode_key(CopyKey::Enter), CopyOutcome::Handled);
        assert_eq!(t.copy_mode_snapshot().unwrap().match_count, 0);

        feed_term(&mut t, &chars("/秘"));
        assert_eq!(t.copy_mode_key(CopyKey::Enter), CopyOutcome::Handled);
        assert_eq!(t.copy_mode_snapshot().unwrap().match_count, 0);

        feed_term(&mut t, &chars("/secret"));
        assert_eq!(t.copy_mode_key(CopyKey::Enter), CopyOutcome::Handled);
        assert_eq!(t.copy_mode_snapshot().unwrap().match_count, 0);

        feed_term(&mut t, &chars("/ok"));
        assert_eq!(t.copy_mode_key(CopyKey::Enter), CopyOutcome::Handled);
        assert_eq!(t.copy_mode_snapshot().unwrap().match_count, 1);
        // "user " (5) + "hunter2 " (8) + "秘" (2) + " " (1) = col 16
        assert_eq!(t.copy_mode().unwrap().cursor(), CopyPoint::new(0, 16));

        // 2. Character find & ^ must NOT observe concealed characters.
        feed_term(&mut t, &chars("ggfh"));
        assert_eq!(t.copy_mode().unwrap().cursor(), CopyPoint::new(0, 0));
        feed_term(&mut t, &chars("j^"));
        // Leading concealed "secret" is blanked, so `^` jumps to 'v' of "visible" (col 7).
        assert_eq!(t.copy_mode().unwrap().cursor(), CopyPoint::new(1, 7));

        // 3. Y (yank to EOL) must blank concealed text.
        feed_term(&mut t, &chars("gg"));
        assert_eq!(
            t.copy_mode_key(CopyKey::Char('Y')),
            CopyOutcome::Yank("user            ok".to_owned())
        );

        // 4. Visual Char, Line, and Block yanks must ALL blank concealed text.
        t.enter_copy_mode();
        assert_eq!(
            feed_term(&mut t, &chars("ggv$y")),
            CopyOutcome::Yank("user            ok".to_owned())
        );
        t.enter_copy_mode();
        feed_term(&mut t, &chars("ggvj$"));
        assert_eq!(
            t.copy_mode_key(CopyKey::Char('y')),
            CopyOutcome::Yank("user            ok\n       visible".to_owned())
        );

        t.enter_copy_mode();
        feed_term(&mut t, &chars("ggVj"));
        assert_eq!(
            t.copy_mode_key(CopyKey::Char('y')),
            CopyOutcome::Yank("user            ok\n       visible".to_owned())
        );

        t.enter_copy_mode();
        feed_term(&mut t, &chars("gg03l"));
        assert_eq!(t.copy_mode_key(CopyKey::Ctrl('v')), CopyOutcome::Handled);
        feed_term(&mut t, &chars("j5l"));
        assert_eq!(
            t.copy_mode_key(CopyKey::Char('y')),
            CopyOutcome::Yank("r\n    vi".to_owned())
        );
    }

    #[test]
    fn named_keys_scrollback_sync_and_resize_clamping() {
        let mut t = term(15, 3);
        for i in 0..8 {
            t.advance(format!("row-{i}\r\n").as_bytes());
        }
        t.advance(b"end");
        t.enter_copy_mode();

        assert_eq!(t.copy_mode_key(CopyKey::PageUp), CopyOutcome::Handled);
        assert_eq!(t.copy_mode_key(CopyKey::PageUp), CopyOutcome::Handled);
        assert_eq!(t.copy_mode_key(CopyKey::Up), CopyOutcome::Handled);
        assert_eq!(t.copy_mode_key(CopyKey::End), CopyOutcome::Handled);
        assert_eq!(t.copy_mode_key(CopyKey::Home), CopyOutcome::Handled);
        assert_eq!(t.copy_mode_key(CopyKey::PageDown), CopyOutcome::Handled);

        // Resize smaller while in Copy Mode: coordinates stay clamped and valid.
        t.resize(thurm_proto::PaneSize {
            cols: 6,
            rows: 2,
            cell_width: 10,
            cell_height: 20,
        });
        let snap = t.copy_mode_snapshot().unwrap();
        assert!(snap.cursor.row < snap.total_rows);
        assert!(snap.cursor.col < snap.cols);

        // Esc clears visual selection first, then exits Copy Mode; q exits directly.
        feed_term(&mut t, &chars("v"));
        assert!(t.copy_mode().unwrap().selection_kind().is_some());
        assert_eq!(t.copy_mode_key(CopyKey::Escape), CopyOutcome::Handled);
        assert!(t.is_copy_mode());
        assert!(t.copy_mode().unwrap().selection_kind().is_none());
        assert_eq!(t.copy_mode_key(CopyKey::Char('q')), CopyOutcome::Exit);
        assert!(!t.is_copy_mode());
    }

    #[test]
    fn key_event_rejects_alt_and_ctrl_shift_and_maps_keypad() {
        let alt_q = KeyEvent {
            key: Key::Char('q'),
            mods: mods::ALT,
            action: KeyAction::Press,
            text: "q".into(),
            shifted: None,
            base_layout: None,
        };
        assert_eq!(CopyKey::from_key_event(&alt_q), None);

        let ctrl_shift_c = KeyEvent {
            key: Key::Char('c'),
            mods: mods::CTRL | mods::SHIFT,
            action: KeyAction::Press,
            text: "".into(),
            shifted: Some('C'),
            base_layout: None,
        };
        assert_eq!(CopyKey::from_key_event(&ctrl_shift_c), None);

        let ctrl_shift_v = KeyEvent {
            key: Key::Char('v'),
            mods: mods::CTRL | mods::SHIFT,
            action: KeyAction::Press,
            text: "".into(),
            shifted: Some('V'),
            base_layout: None,
        };
        assert_eq!(CopyKey::from_key_event(&ctrl_shift_v), None);

        for (named, expected) in [
            (NamedKey::Kp0, '0'),
            (NamedKey::Kp1, '1'),
            (NamedKey::Kp2, '2'),
            (NamedKey::Kp3, '3'),
            (NamedKey::Kp4, '4'),
            (NamedKey::Kp5, '5'),
            (NamedKey::Kp6, '6'),
            (NamedKey::Kp7, '7'),
            (NamedKey::Kp8, '8'),
            (NamedKey::Kp9, '9'),
            (NamedKey::KpDivide, '/'),
            (NamedKey::KpMultiply, '*'),
            (NamedKey::KpSubtract, '-'),
            (NamedKey::KpAdd, '+'),
            (NamedKey::KpDecimal, '.'),
            (NamedKey::KpEqual, '='),
            (NamedKey::KpSeparator, ','),
        ] {
            let ev = KeyEvent {
                key: Key::Named(named),
                mods: 0,
                action: KeyAction::Press,
                text: "".into(),
                shifted: None,
                base_layout: None,
            };
            assert_eq!(
                CopyKey::from_key_event(&ev),
                Some(CopyKey::Char(expected)),
                "{named:?}"
            );
        }
    }

    #[test]
    fn block_selection_straddles_wide_chars_on_left_and_right() {
        let mut t = term(12, 3);
        t.advance("abcd\r\na中b".as_bytes());
        t.enter_copy_mode();

        // Anchor on row 0 col 2 ('c'), move to row 1 col 3 ('b').
        // Row 1 col 2 is the Spacer half of '中' at col 1 -> left edge expands to col 1!
        feed_term(&mut t, &chars("gg02l"));
        assert_eq!(t.copy_mode_key(CopyKey::Ctrl('v')), CopyOutcome::Handled);
        feed_term(&mut t, &chars("j$"));

        let view = t.copy_mode_view().unwrap();
        assert_eq!(
            view.selection_spans,
            vec![
                CopySelectionSpan {
                    row: 0,
                    start_col: 2,
                    end_col: 4,
                },
                CopySelectionSpan {
                    row: 1,
                    start_col: 1,
                    end_col: 4,
                },
            ]
        );
        let mut client = crate::ClientView::new();
        let frame = t.snapshot(1, &mut client).unwrap().frame;
        let row1_sel: Vec<usize> = frame.lines[1]
            .cells
            .iter()
            .enumerate()
            .filter(|(_, c)| c.flags & thurm_proto::cell_flags::SELECTED != 0)
            .map(|(i, _)| i)
            .collect();
        assert_eq!(row1_sel, vec![1, 2, 3]);

        assert_eq!(
            t.copy_mode_key(CopyKey::Char('y')),
            CopyOutcome::Yank("cd\n中b".to_owned())
        );

        // Also test right boundary landing on a wide leader: anchor (0, 0), cursor (1, 1) -> 'ab' / 'a中'.
        t.enter_copy_mode();
        feed_term(&mut t, &chars("gg"));
        assert_eq!(t.copy_mode_key(CopyKey::Ctrl('v')), CopyOutcome::Handled);
        feed_term(&mut t, &chars("jl"));
        assert_eq!(
            t.copy_mode_key(CopyKey::Char('y')),
            CopyOutcome::Yank("ab\na中".to_owned())
        );
    }

    #[test]
    fn incremental_search_cancel_backspace_regex_limits_and_literal_fallback() {
        let mut t = term(30, 3);
        t.advance(b"alpha foo[ bar\r\nbeta");
        t.enter_copy_mode();

        // Esc cancels incremental search, clearing search_query & match_count.
        feed_term(&mut t, &chars("gg/alpha"));
        assert_eq!(t.copy_mode_snapshot().unwrap().match_count, 1);
        assert_eq!(t.copy_mode_key(CopyKey::Escape), CopyOutcome::Handled);
        let after_esc = t.copy_mode_snapshot().unwrap();
        assert!(after_esc.search_query.is_empty());
        assert_eq!(after_esc.match_count, 0);

        // Ctrl-c cancels incremental search too.
        feed_term(&mut t, &chars("?beta"));
        assert_eq!(t.copy_mode_snapshot().unwrap().match_count, 1);
        assert_eq!(t.copy_mode_key(CopyKey::Ctrl('c')), CopyOutcome::Handled);
        let after_ctrl_c = t.copy_mode_snapshot().unwrap();
        assert!(after_ctrl_c.search_query.is_empty());
        assert_eq!(after_ctrl_c.match_count, 0);

        // Backspace to empty clears search state, and Enter with empty query keeps it cleared.
        feed_term(&mut t, &chars("/b"));
        assert_eq!(t.copy_mode_snapshot().unwrap().match_count, 2);
        assert_eq!(t.copy_mode_key(CopyKey::Backspace), CopyOutcome::Handled);
        assert!(t.copy_mode_snapshot().unwrap().search_query.is_empty());
        assert_eq!(t.copy_mode_snapshot().unwrap().match_count, 0);
        assert_eq!(t.copy_mode_key(CopyKey::Enter), CopyOutcome::Handled);
        assert!(t.copy_mode_snapshot().unwrap().search_query.is_empty());
        assert_eq!(t.copy_mode_snapshot().unwrap().match_count, 0);

        // Invalid regex syntax falls back to literal match.
        feed_term(&mut t, &chars("gg/foo["));
        assert_eq!(t.copy_mode_key(CopyKey::Enter), CopyOutcome::Handled);
        let lit = t.copy_mode_snapshot().unwrap();
        assert_eq!(lit.match_count, 1);
        assert_eq!(lit.cursor, CopyPoint::new(0, 6));

        // CompiledTooBig regex is rejected cleanly (never treated as literal).
        let mut t2 = term(30, 3);
        t2.advance(b"a{1000}{1000} normal");
        t2.enter_copy_mode();
        feed_term(&mut t2, &chars("gg/a{1000}{1000}"));
        assert_eq!(t2.copy_mode_key(CopyKey::Enter), CopyOutcome::Handled);
        assert_eq!(t2.copy_mode_snapshot().unwrap().match_count, 0);
    }

    #[test]
    fn yank_to_line_end_follows_soft_wraps_and_trims_final_row() {
        let mut t = term(10, 4);
        t.advance(b"hello-world-wrap   \r\nnext");
        t.enter_copy_mode();
        feed_term(&mut t, &chars("gg06l"));
        assert_eq!(
            t.copy_mode_key(CopyKey::Char('Y')),
            CopyOutcome::Yank("world-wrap".to_owned())
        );
    }

    #[test]
    fn pending_prefix_cancel_returns_handled_and_bumps_generation() {
        let mut t = term(20, 3);
        t.advance(b"abc");
        t.enter_copy_mode();

        let gen0 = t.generation();
        assert_eq!(t.copy_mode_key(CopyKey::Char('g')), CopyOutcome::Handled);
        assert_eq!(t.copy_mode().unwrap().pending(), PendingKey::G);
        assert_eq!(t.copy_mode_key(CopyKey::Escape), CopyOutcome::Handled);
        assert_eq!(t.copy_mode().unwrap().pending(), PendingKey::None);
        assert!(t.generation() > gen0);

        let gen1 = t.generation();
        assert_eq!(t.copy_mode_key(CopyKey::Char('f')), CopyOutcome::Handled);
        assert_eq!(t.copy_mode_key(CopyKey::Ctrl('c')), CopyOutcome::Handled);
        assert_eq!(t.copy_mode().unwrap().pending(), PendingKey::None);
        assert!(t.generation() > gen1);

        let gen2 = t.generation();
        assert_eq!(t.copy_mode_key(CopyKey::Char('f')), CopyOutcome::Handled);
        assert_eq!(t.copy_mode_key(CopyKey::Enter), CopyOutcome::Handled);
        assert_eq!(t.copy_mode().unwrap().pending(), PendingKey::None);
        assert!(t.generation() > gen2);
    }

    #[test]
    fn scrollback_eviction_and_set_config_reanchor_cursor_selection_and_search() {
        // 1. scrollback: 0 eviction drops selection if anchor evicted, shifts cursor & search.
        let cfg = crate::EngineConfig {
            scrollback: 0,
            ..Default::default()
        };
        let mut t = crate::Terminal::new(
            thurm_proto::PaneSize {
                cols: 20,
                rows: 3,
                cell_width: 10,
                cell_height: 20,
            },
            cfg,
        );
        t.advance(b"zero\r\none-needle\r\ntwo");
        t.enter_copy_mode();
        feed_term(&mut t, &chars("gg/needle"));
        assert_eq!(t.copy_mode_key(CopyKey::Enter), CopyOutcome::Handled);
        assert_eq!(t.copy_mode().unwrap().cursor(), CopyPoint::new(1, 4));
        // Anchor on row 0, cursor on row 1.
        feed_term(&mut t, &chars("ggvjl"));
        assert!(t.copy_mode().unwrap().selection_kind().is_some());

        // Evict row 0 off the top (`scrollback: 0`).
        t.advance(b"\r\nthree");
        let snap = t.copy_mode_snapshot().unwrap();
        // Selection anchor was on row 0 (evicted), so selection must drop cleanly.
        assert_eq!(snap.selection_kind, None);
        // Cursor moved up from row 1 -> row 0 (tracking "one-needle"), search recomputed!
        assert_eq!(snap.cursor, CopyPoint::new(0, 1));
        assert_eq!(snap.match_count, 1);
        assert_eq!(snap.view.visible_matches[0].start, CopyPoint::new(0, 4));

        // 2. Full scrollback prune & set_config scrollback reduction.
        let mut cfg2 = crate::EngineConfig {
            scrollback: 5,
            ..Default::default()
        };
        let mut t2 = crate::Terminal::new(
            thurm_proto::PaneSize {
                cols: 20,
                rows: 3,
                cell_width: 10,
                cell_height: 20,
            },
            cfg2.clone(),
        );
        for i in 0..8 {
            t2.advance(format!("hit-{i:02}\r\n").as_bytes());
        }
        t2.enter_copy_mode();
        feed_term(&mut t2, &chars("ggj/hit-"));
        assert_eq!(t2.copy_mode_key(CopyKey::Enter), CopyOutcome::Handled);
        let before = t2.copy_mode_snapshot().unwrap();
        assert_eq!(before.cursor.row, 1);

        // Append more lines, pruning oldest scrollback rows while Copy Mode is active.
        for i in 0..800 {
            t2.advance(format!("more-{i:04}\r\n").as_bytes());
        }
        let after_prune = t2.copy_mode_snapshot().unwrap();
        assert!(after_prune.cursor.row < after_prune.total_rows);
        assert_eq!(after_prune.viewport_top_row, 0);

        // Reduce scrollback to 0 via set_config: coordinates clamp cleanly.
        cfg2.scrollback = 0;
        t2.set_config(cfg2);
        let after_shrink = t2.copy_mode_snapshot().unwrap();
        assert!(after_shrink.cursor.row < after_shrink.total_rows);
        assert!(after_shrink.viewport_top_row <= after_shrink.total_rows.saturating_sub(3));
    }

    #[test]
    fn wheel_scroll_alt_screen_clear_reset_resize_reflow_and_clusters() {
        let mut t = term(12, 3);
        for i in 0..8 {
            t.advance(format!("hit-{i:02} end\r\n").as_bytes());
        }
        t.advance(b"tail");

        // Normal selection & search are preserved across enter -> exit Copy Mode.
        t.selection(thurm_proto::SelectionOp::Start {
            col: 0,
            row: 0,
            right_half: false,
            kind: thurm_proto::SelectionKind::Line,
        });
        assert!(t.has_selection());
        let saved_sel = t.selection_text();
        t.search(Some("hit-00"), thurm_proto::SearchDirection::Forward);
        t.enter_copy_mode();
        // Search for `hit-`, jump to bottom (`G`), then wheel up 2 lines so `0 < display_offset < history`
        // and the peek row is emitted with SEARCH_MATCH highlights.
        feed_term(&mut t, &chars("/hit-"));
        assert_eq!(t.copy_mode_key(CopyKey::Enter), CopyOutcome::Handled);
        feed_term(&mut t, &chars("G"));
        t.wheel(2, 0, 0, 0);
        assert!(t.copy_mode_view().unwrap().viewport_cursor.is_none());
        let mut client = crate::ClientView::new();
        let snap_peek = t.snapshot(1, &mut client).unwrap();
        assert!(snap_peek.frame.has_peek);
        let peek = snap_peek.frame.peek.expect("peek frame");
        assert!(
            peek.cells
                .iter()
                .any(|c| c.flags & thurm_proto::cell_flags::SEARCH_MATCH != 0),
            "peek row should highlight Copy Mode search match"
        );

        // scroll_to_bottom_if_needed syncs Copy Mode viewport_top_row back to bottom.
        assert!(t.scroll_to_bottom_if_needed());
        assert_eq!(
            t.copy_mode().unwrap().viewport_top_row(),
            t.total_rows() - 3
        );

        // Scrolling via ScrollCmd syncs Copy Mode viewport_top_row too.
        t.scroll(thurm_proto::ScrollCmd::Top);
        assert_eq!(t.copy_mode().unwrap().viewport_top_row(), 0);

        // h/j/k/l movement without selection keeps frame_deco unchanged (metadata-only update).
        feed_term(&mut t, &chars("H"));
        let _ = t.snapshot(1, &mut client);
        feed_term(&mut t, &chars("l"));
        let step_snap = t.snapshot(1, &mut client).unwrap();
        assert!(step_snap.frame.lines.is_empty());

        // Exiting Copy Mode preserves pre-existing normal Terminal search and selection.
        assert!(t.exit_copy_mode());
        assert!(t.has_selection());
        assert_eq!(t.selection_text(), saved_sel);
        let after_exit = t.snapshot(1, &mut client).unwrap();
        assert!(
            after_exit.frame.lines[0]
                .cells
                .iter()
                .any(|c| c.flags & thurm_proto::cell_flags::SEARCH_FOCUS != 0),
            "normal Terminal search focus should be preserved after exiting Copy Mode"
        );
        t.scroll_to_bottom_if_needed();
        let at_bottom = t.snapshot(1, &mut client).unwrap();
        assert_ne!(
            at_bottom.frame.cursor.shape,
            thurm_proto::CursorShape::Hidden
        );

        // Resize reflow recomputes active search matches accurately.
        t.enter_copy_mode();
        feed_term(&mut t, &chars("/hit-"));
        assert_eq!(t.copy_mode_key(CopyKey::Enter), CopyOutcome::Handled);
        t.resize(thurm_proto::PaneSize {
            cols: 6,
            rows: 3,
            cell_width: 10,
            cell_height: 20,
        });
        assert!(t.copy_mode_snapshot().unwrap().match_count >= 8);
        assert!(t.exit_copy_mode());

        // Alt-screen transition exits Copy Mode cleanly.
        t.enter_copy_mode();
        t.advance(b"\x1b[?1049h");
        assert!(!t.is_copy_mode());
        t.advance(b"\x1b[?1049l");

        // clear_scrollback and reset exit Copy Mode cleanly.
        t.enter_copy_mode();
        t.clear_scrollback();
        assert!(!t.is_copy_mode());
        t.enter_copy_mode();
        t.reset();
        assert!(!t.is_copy_mode());

        // Combining marks / ZWJ emoji clusters extract cleanly via Copy Mode.
        let mut tc = term(20, 2);
        tc.advance("e\u{0301} 👍🏽 ok".as_bytes());
        tc.enter_copy_mode();
        assert_eq!(
            feed_term(&mut tc, &chars("ggv$y")),
            CopyOutcome::Yank("e\u{0301} 👍🏽 ok".to_owned())
        );
    }

    #[test]
    fn vertical_resize_shrink_preserves_selection_and_zero_scrollback_eviction_updates_search() {
        // 1. Vertical-only resize shrink (same cols) must NOT drop an untouched selection on row 0.
        let mut t = term(20, 10);
        t.advance(b"keep-me\r\nsecond");
        t.enter_copy_mode();
        feed_term(&mut t, &chars("gg0v3l"));
        assert!(t.copy_mode().unwrap().selection_kind().is_some());
        t.resize(thurm_proto::PaneSize {
            cols: 20,
            rows: 5,
            cell_width: 10,
            cell_height: 20,
        });
        assert!(
            t.copy_mode().unwrap().selection_kind().is_some(),
            "vertical-only shrink must keep untouched row-0 selection"
        );
        assert_eq!(
            t.copy_mode_key(CopyKey::Char('y')),
            CopyOutcome::Yank("keep".to_owned())
        );

        // 2. With scrollback: 0 and cursor anchored at row 0, evicting row 0 must still recompute
        // active search matches so row 1's match shifts onto row 0 instead of staying stale.
        let cfg = crate::EngineConfig {
            scrollback: 0,
            ..Default::default()
        };
        let mut t0 = crate::Terminal::new(
            thurm_proto::PaneSize {
                cols: 20,
                rows: 3,
                cell_width: 10,
                cell_height: 20,
            },
            cfg,
        );
        t0.advance(b"top\r\nbar-hit\r\nend");
        t0.enter_copy_mode();
        feed_term(&mut t0, &chars("/bar"));
        assert_eq!(t0.copy_mode_key(CopyKey::Enter), CopyOutcome::Handled);
        feed_term(&mut t0, &chars("gg0"));
        assert_eq!(t0.copy_mode().unwrap().cursor(), CopyPoint::new(0, 0));
        assert_eq!(t0.copy_mode_view().unwrap().visible_matches[0].start.row, 1);

        t0.advance(b"\r\nnew");
        let view = t0.copy_mode_view().unwrap();
        assert_eq!(view.visible_matches.len(), 1);
        assert_eq!(view.visible_matches[0].start.row, 0);
    }

    #[test]
    fn non_latin_ctrl_keys_fall_back_to_base_layout() {
        let ctrl_c = KeyEvent {
            key: Key::Char('с'), // Cyrillic es on 'c' key
            mods: mods::CTRL,
            action: KeyAction::Press,
            text: String::new(),
            shifted: None,
            base_layout: Some('c'),
        };
        assert_eq!(CopyKey::from_key_event(&ctrl_c), Some(CopyKey::Ctrl('c')));

        let ctrl_u = KeyEvent {
            key: Key::Char('г'), // Cyrillic ghe on 'u' key
            mods: mods::CTRL,
            action: KeyAction::Press,
            text: String::new(),
            shifted: None,
            base_layout: Some('u'),
        };
        assert_eq!(CopyKey::from_key_event(&ctrl_u), Some(CopyKey::Ctrl('u')));

        let ctrl_esc = KeyEvent {
            key: Key::Char('х'), // Cyrillic ha on '[' key
            mods: mods::CTRL,
            action: KeyAction::Press,
            text: String::new(),
            shifted: None,
            base_layout: Some('['),
        };
        assert_eq!(CopyKey::from_key_event(&ctrl_esc), Some(CopyKey::Escape));

        let ctrl_shift_c = KeyEvent {
            key: Key::Char('с'),
            mods: mods::CTRL | mods::SHIFT,
            action: KeyAction::Press,
            text: String::new(),
            shifted: None,
            base_layout: Some('c'),
        };
        assert_eq!(CopyKey::from_key_event(&ctrl_shift_c), None);
    }

    #[test]
    fn default_for_each_copy_row_handles_trailing_wrap_and_stops_at_max_matches() {
        use std::cell::Cell;

        struct CountingGrid {
            inner: MockGrid,
            visited: Cell<usize>,
        }

        impl CopyGrid for CountingGrid {
            fn cols(&self) -> usize {
                self.inner.cols()
            }

            fn viewport_rows(&self) -> usize {
                self.inner.viewport_rows()
            }

            fn total_rows(&self) -> usize {
                self.inner.total_rows()
            }

            fn copy_row(&self, abs_row: usize) -> CopyRow {
                self.visited.set(self.visited.get() + 1);
                self.inner.copy_row(abs_row)
            }
        }

        // 1. Default `for_each_copy_row` joins soft-wrapped rows and flushes a trailing
        // `wrapped: true` last row cleanly.
        let mut inner = MockGrid::from_lines(10, 4, &["prefixWRAP", "SPLIT mid ", "tail_wrap!"]);
        inner.rows[0].wrapped = true;
        inner.rows[2].wrapped = true;
        let grid = CountingGrid {
            inner,
            visited: Cell::new(0),
        };
        let re_wrap = build_search_regex("WRAPSPLIT").unwrap();
        let wrap_matches = find_grid_matches_with_regex(&grid, &re_wrap);
        assert_eq!(wrap_matches.len(), 1);
        assert_eq!(wrap_matches[0].start, CopyPoint::new(0, 6));
        assert_eq!(wrap_matches[0].end, CopyPoint::new(1, 4));
        assert_eq!(grid.visited.get(), 3);

        // Trailing `wrapped: true` final row is still matched through CopyMode search.
        let mut cm = CopyMode::new(&grid, CopyPoint::new(0, 0), 0);
        for k in [
            CopyKey::Char('/'),
            CopyKey::Char('t'),
            CopyKey::Char('a'),
            CopyKey::Char('i'),
            CopyKey::Char('l'),
            CopyKey::Char('_'),
            CopyKey::Char('w'),
            CopyKey::Char('r'),
            CopyKey::Char('a'),
            CopyKey::Char('p'),
            CopyKey::Char('!'),
            CopyKey::Enter,
        ] {
            cm.handle_key(&grid, k);
        }
        assert_eq!(cm.snapshot(&grid).match_count, 1);

        // 2. Row iteration stops early once `MAX_SEARCH_MATCHES` is reached.
        let cols = 21usize;
        let matches_per_row = cols;
        let needed_rows = MAX_SEARCH_MATCHES.div_ceil(matches_per_row);
        let total_rows = needed_rows + 100;
        let line = "a".repeat(cols);
        let line_refs: Vec<&str> = vec![line.as_str(); total_rows];
        let big = CountingGrid {
            inner: MockGrid::from_lines(cols, 10, &line_refs),
            visited: Cell::new(0),
        };
        let re = build_search_regex("a").unwrap();
        let found = find_grid_matches_with_regex(&big, &re);
        assert_eq!(found.len(), MAX_SEARCH_MATCHES);
        assert_eq!(
            big.visited.get(),
            needed_rows,
            "default for_each_copy_row must stop iterating once MAX_SEARCH_MATCHES is hit"
        );
    }
}
