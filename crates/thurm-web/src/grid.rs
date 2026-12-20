//! A pane's screen as the page draws it: [`Frame`]s from `thurm-term` applied to a full grid,
//! as the apps' `Grid` does, and handed out as the rows that changed since the last draw.

use std::collections::HashMap;

use serde::Serialize;
use thurm_proto::{Cell, CursorShape, CursorState, Frame, FrameColors};

/// `u32`s per cell in [`Draw::cells`]: char, fg, bg, underline color, flags | link << 16.
pub const CELL_WORDS: usize = 5;

#[derive(Default)]
pub struct Grid {
    cols: usize,
    rows: usize,
    cells: Vec<Cell>,
    clusters: HashMap<(u16, u16), String>,
    links: Vec<String>,
    links_dirty: bool,
    dirty: Vec<bool>,
    pending_shift: i32,
    full_pending: bool,
    meta: Meta,
}

fn is_zero_u64(v: &u64) -> bool {
    *v == 0
}

/// Everything but the cells, for the page (JSON).
#[derive(Serialize, Clone, Default, Debug)]
pub struct Meta {
    pub cols: u16,
    pub rows: u16,
    pub cursor: CursorState,
    pub display_offset: u32,
    pub history_size: u32,
    pub modes: u32,
    pub colors: FrameColors,
    pub title: String,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub flow_generation: u64,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub attach_rev: u64,
}

/// What changed since the last [`Grid::take_draw`].
#[derive(Serialize, Default, Debug)]
pub struct Draw {
    #[serde(flatten)]
    pub meta: Meta,
    /// Rows the canvas can blit down (positive) or up (negative) before painting `dirty`.
    pub shift: i32,
    /// Rows to repaint, in order; their cells are in `cells`, `cols` cells each.
    pub dirty: Vec<u16>,
    /// `(row, col, text)` for cells of dirty rows whose grapheme is more than one `char`.
    pub clusters: Vec<(u16, u16, String)>,
    /// The replacement hyperlink table, sent on change, full frames, or invalidation.
    /// `None` means the page should keep its current table.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub links: Option<Vec<String>>,
    #[serde(skip)]
    pub cells: Vec<u32>,
}

impl Grid {
    pub fn apply(&mut self, f: Frame) {
        let (cols, rows) = (f.cols as usize, f.rows as usize);
        if f.full || cols != self.cols || rows != self.rows {
            self.cols = cols;
            self.rows = rows;
            self.cells = vec![Cell::default(); cols * rows];
            self.clusters.clear();
            self.dirty = vec![true; rows];
            self.pending_shift = 0;
            self.full_pending = true;
        }
        let mut blitted_shift = false;
        if f.shift != 0 && !f.full {
            // Row r now shows what row r - shift showed; exposed rows follow in `lines`.
            let n = (f.shift.unsigned_abs() as usize).min(rows);
            let keep = (rows - n) * cols;
            if f.shift > 0 {
                self.cells.copy_within(0..keep, n * cols);
                self.cells[..n * cols].fill(Cell::default());
            } else {
                self.cells.copy_within(n * cols.., 0);
                self.cells[keep..].fill(Cell::default());
            }
            let s = f.shift as i64;
            self.clusters = std::mem::take(&mut self.clusters)
                .into_iter()
                .filter_map(|((row, col), v)| {
                    let to = row as i64 + s;
                    (0..rows as i64)
                        .contains(&to)
                        .then_some(((to as u16, col), v))
                })
                .collect();

            let can_blit = !self.full_pending
                && self.pending_shift == 0
                && f.images.is_empty()
                && (f.shift.unsigned_abs() as usize) < rows;

            if can_blit {
                // Mark the previous cursor row before rotating so its blitted destination is
                // repainted cleanly without a ghost cursor.
                if self.meta.cursor.shape != CursorShape::Hidden
                    && let Some(d) = self.dirty.get_mut(self.meta.cursor.row as usize)
                {
                    *d = true;
                }
                if f.shift > 0 {
                    self.dirty.copy_within(0..rows - n, n);
                    self.dirty[..n].fill(true);
                } else {
                    self.dirty.copy_within(n..rows, 0);
                    self.dirty[rows - n..].fill(true);
                }
                if f.cursor.shape != CursorShape::Hidden
                    && let Some(d) = self.dirty.get_mut(f.cursor.row as usize)
                {
                    *d = true;
                }
                self.pending_shift = f.shift;
                blitted_shift = true;
            } else {
                self.dirty.fill(true);
                self.pending_shift = 0;
                self.full_pending = true;
            }
        } else if self.pending_shift != 0 {
            self.dirty.fill(true);
            self.pending_shift = 0;
            self.full_pending = true;
        }
        for line in f.lines {
            let r = line.row as usize;
            if r >= rows {
                continue;
            }
            self.clusters.retain(|(row, _), _| *row != line.row);
            for (c, cell) in line.cells.iter().enumerate().take(cols) {
                self.cells[r * cols + c] = *cell;
            }
            for (col, text) in line.clusters {
                self.clusters.insert((line.row, col), text);
            }
            self.dirty[r] = true;
        }
        if f.full || (!f.links.is_empty() && self.links != f.links) {
            self.links = f.links;
            self.links_dirty = true;
        }
        // The cursor and selection colors live in rows the frame may not resend.
        let m = &self.meta;
        if !blitted_shift
            && (m.cursor != f.cursor
                || m.colors.selection_bg != f.colors.selection_bg
                || m.colors.cursor != f.colors.cursor
                || m.colors.cursor_text != f.colors.cursor_text)
        {
            for row in [m.cursor.row as usize, f.cursor.row as usize] {
                if let Some(d) = self.dirty.get_mut(row) {
                    *d = true;
                }
            }
        }
        if m.colors.background != f.colors.background {
            self.dirty.fill(true);
            self.pending_shift = 0;
            self.full_pending = true;
        }
        self.meta = Meta {
            cols: f.cols,
            rows: f.rows,
            cursor: f.cursor,
            display_offset: f.display_offset,
            history_size: f.history_size,
            modes: f.modes,
            colors: f.colors,
            title: f.title,
            flow_generation: m.flow_generation,
            attach_rev: m.attach_rev,
        };
    }

    /// Marks every row for repainting (the page lost its canvas, or changed its font).
    pub fn invalidate(&mut self) {
        self.dirty.fill(true);
        self.pending_shift = 0;
        self.full_pending = true;
        self.links_dirty = true;
    }

    pub fn take_draw(&mut self) -> Draw {
        let all_dirty = self.dirty.iter().all(|&d| d);
        let shift = if all_dirty || self.full_pending {
            0
        } else {
            self.pending_shift
        };
        self.pending_shift = 0;
        self.full_pending = false;
        let links = std::mem::take(&mut self.links_dirty).then(|| self.links.clone());

        let mut draw = Draw {
            meta: self.meta.clone(),
            shift,
            links,
            ..Default::default()
        };
        for (r, dirty) in self.dirty.iter_mut().enumerate() {
            if !std::mem::take(dirty) {
                continue;
            }
            draw.dirty.push(r as u16);
            for cell in &self.cells[r * self.cols..(r + 1) * self.cols] {
                draw.cells.extend_from_slice(&[
                    cell.ch as u32,
                    cell.fg,
                    cell.bg,
                    cell.ul,
                    cell.flags as u32 | (cell.link as u32) << 16,
                ]);
            }
        }
        let mut clusters: Vec<_> = self
            .clusters
            .iter()
            .filter(|((row, _), _)| draw.dirty.binary_search(row).is_ok())
            .map(|(&(row, col), text)| (row, col, text.clone()))
            .collect();
        clusters.sort();
        draw.clusters = clusters;
        draw
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use thurm_proto::FrameRow;

    fn cell(ch: char) -> Cell {
        Cell {
            ch,
            ..Default::default()
        }
    }

    fn row(r: u16, text: &str) -> FrameRow {
        FrameRow {
            row: r,
            cells: text.chars().map(cell).collect(),
            clusters: Vec::new(),
        }
    }

    fn frame(full: bool, shift: i32, lines: Vec<FrameRow>) -> Frame {
        Frame {
            cols: 3,
            rows: 3,
            full,
            shift,
            lines,
            ..Default::default()
        }
    }

    fn text(draw: &Draw, i: usize) -> String {
        draw.cells[i * 3 * CELL_WORDS..(i + 1) * 3 * CELL_WORDS]
            .chunks(CELL_WORDS)
            .map(|c| char::from_u32(c[0]).unwrap_or('?'))
            .collect()
    }

    #[test]
    fn full_then_partial_frames() {
        let mut g = Grid::default();
        g.apply(frame(
            true,
            0,
            vec![row(0, "abc"), row(1, "def"), row(2, "ghi")],
        ));
        let d = g.take_draw();
        assert_eq!(d.dirty, [0, 1, 2]);
        assert_eq!(text(&d, 1), "def");
        assert!(g.take_draw().dirty.is_empty());
        g.apply(frame(false, 0, vec![row(1, "xyz")]));
        let d = g.take_draw();
        assert_eq!(d.dirty, [1]);
        assert_eq!(text(&d, 0), "xyz");
    }

    #[test]
    fn shifts_preserve_shift_and_only_dirty_exposed_and_cursor_rows() {
        let mut g = Grid::default();
        let mut f0 = Frame {
            cols: 3,
            rows: 5,
            full: true,
            lines: vec![
                row(0, "aaa"),
                row(1, "bbb"),
                row(2, "ccc"),
                row(3, "ddd"),
                row(4, "eee"),
            ],
            ..Default::default()
        };
        f0.cursor.shape = CursorShape::Hidden;
        g.apply(f0);
        let d0 = g.take_draw();
        assert_eq!(d0.shift, 0);
        assert_eq!(d0.dirty, [0, 1, 2, 3, 4]);

        // Scrolled back one line with hidden cursor: only row 0 is dirty, shift = 1.
        let mut f1 = Frame {
            cols: 3,
            rows: 5,
            full: false,
            shift: 1,
            lines: vec![row(0, "new")],
            ..Default::default()
        };
        f1.cursor.shape = CursorShape::Hidden;
        g.apply(f1);
        let d1 = g.take_draw();
        assert_eq!(d1.shift, 1);
        assert_eq!(d1.dirty, [0]);
        assert_eq!(text(&d1, 0), "new");

        // Verify internal grid rows shifted accurately via invalidate().
        g.invalidate();
        let all = g.take_draw();
        assert_eq!(all.shift, 0);
        assert_eq!(
            (
                text(&all, 0),
                text(&all, 1),
                text(&all, 2),
                text(&all, 3),
                text(&all, 4)
            ),
            (
                "new".into(),
                "aaa".into(),
                "bbb".into(),
                "ccc".into(),
                "ddd".into()
            )
        );
    }

    #[test]
    fn shifts_erase_ghost_cursor_and_repaint_new_cursor_row() {
        let mut g = Grid::default();
        let mut f0 = Frame {
            cols: 3,
            rows: 5,
            full: true,
            lines: vec![
                row(0, "aaa"),
                row(1, "bbb"),
                row(2, "ccc"),
                row(3, "ddd"),
                row(4, "eee"),
            ],
            ..Default::default()
        };
        f0.cursor = CursorState {
            col: 1,
            row: 3,
            shape: CursorShape::Block,
            ..Default::default()
        };
        g.apply(f0);
        g.take_draw();

        // Scroll up 1 line (shift = -1), cursor stays at row 3:
        // Old row 3's pixels (with cursor) blit to row 2 -> row 2 must be dirty to erase ghost.
        // Row 3 now holds old row 4 -> row 3 must be dirty to draw new cursor.
        // Row 4 is newly exposed -> row 4 is dirty.
        // Rows 0 and 1 are cleanly blitted!
        let mut f1 = Frame {
            cols: 3,
            rows: 5,
            full: false,
            shift: -1,
            lines: vec![row(4, "fff")],
            ..Default::default()
        };
        f1.cursor = CursorState {
            col: 1,
            row: 3,
            shape: CursorShape::Block,
            ..Default::default()
        };
        g.apply(f1);
        let d = g.take_draw();
        assert_eq!(d.shift, -1);
        assert_eq!(d.dirty, [2, 3, 4]);
        assert_eq!(text(&d, 0), "ddd");
        assert_eq!(text(&d, 1), "eee");
        assert_eq!(text(&d, 2), "fff");
    }

    #[test]
    fn shifts_fallback_on_invalidate_overflow_or_images() {
        let make_full = || {
            let mut f = Frame {
                cols: 3,
                rows: 5,
                full: true,
                lines: vec![
                    row(0, "r00"),
                    row(1, "r01"),
                    row(2, "r02"),
                    row(3, "r03"),
                    row(4, "r04"),
                ],
                ..Default::default()
            };
            f.cursor.shape = CursorShape::Hidden;
            f
        };
        let make_shift = |shift: i32, lines: Vec<FrameRow>| {
            let mut f = Frame {
                cols: 3,
                rows: 5,
                full: false,
                shift,
                lines,
                ..Default::default()
            };
            f.cursor.shape = CursorShape::Hidden;
            f
        };

        // Invalidated baseline cannot blit: falls back to full dirty, shift = 0.
        let mut g = Grid::default();
        g.apply(make_full());
        g.take_draw();
        g.invalidate();
        g.apply(make_shift(-1, vec![row(4, "r05")]));
        let d = g.take_draw();
        assert_eq!(d.shift, 0);
        assert_eq!(d.dirty, [0, 1, 2, 3, 4]);
        assert_eq!(text(&d, 4), "r05");

        // Oversized shift (|shift| >= rows) falls back to full dirty, shift = 0.
        g.apply(make_shift(
            -5,
            vec![
                row(0, "a  "),
                row(1, "b  "),
                row(2, "c  "),
                row(3, "d  "),
                row(4, "e  "),
            ],
        ));
        let d = g.take_draw();
        assert_eq!(d.shift, 0);
        assert_eq!(d.dirty, [0, 1, 2, 3, 4]);
        assert_eq!(text(&d, 0), "a  ");
        assert_eq!(text(&d, 4), "e  ");

        // Non-empty images falls back to full dirty, shift = 0.
        let mut img_frame = make_shift(-1, vec![row(4, "img")]);
        img_frame.images.push(thurm_proto::ImagePlacement {
            image: 1,
            placement: 1,
            row: 0,
            col: 0,
            x_offset: 0,
            y_offset: 0,
            src_x: 0,
            src_y: 0,
            src_w: 10,
            src_h: 10,
            cols: 1,
            rows: 1,
            z: 0,
            dst_w: 0,
            dst_h: 0,
        });
        g.apply(img_frame);
        let d = g.take_draw();
        assert_eq!(d.shift, 0);
        assert_eq!(d.dirty, [0, 1, 2, 3, 4]);
    }

    #[test]
    fn links_are_omitted_when_unchanged_and_resent_on_change_or_invalidate() {
        let mut g = Grid::default();
        let mut f0 = frame(true, 0, vec![row(0, "abc"), row(1, "def"), row(2, "ghi")]);
        f0.links = vec!["https://thurm.sh".into()];
        g.apply(f0);
        let d0 = g.take_draw();
        assert_eq!(d0.links.as_deref(), Some(&["https://thurm.sh".to_string()][..]));

        // Subsequent partial frame with omitted (empty) links omits `links` from Draw and JSON.
        g.apply(frame(false, 0, vec![row(1, "xyz")]));
        let d1 = g.take_draw();
        assert!(d1.links.is_none());
        let json = serde_json::to_value(&d1).unwrap();
        assert!(json.get("links").is_none());

        // Partial frame repeating the same nonempty link table also omits `links`.
        let mut f_same = frame(false, 0, vec![row(0, "qrs")]);
        f_same.links = vec!["https://thurm.sh".into()];
        g.apply(f_same);
        let d_same = g.take_draw();
        assert!(d_same.links.is_none());

        // Updated links table is emitted.
        let mut f2 = frame(false, 0, vec![row(2, "url")]);
        f2.links = vec!["https://thurm.sh".into(), "https://example.com".into()];
        g.apply(f2);
        let d2 = g.take_draw();
        assert_eq!(
            d2.links.as_deref(),
            Some(&["https://thurm.sh".to_string(), "https://example.com".to_string()][..])
        );

        // Invalidate forces resending links.
        g.invalidate();
        let d3 = g.take_draw();
        assert_eq!(d3.links.as_ref().map(Vec::len), Some(2));
    }

    #[test]
    fn full_frame_with_empty_links_always_marks_links_dirty() {
        let mut g = Grid::default();
        g.apply(frame(
            true,
            0,
            vec![row(0, "abc"), row(1, "def"), row(2, "ghi")],
        ));
        let d0 = g.take_draw();
        assert_eq!(d0.links.as_deref(), Some(&[][..]));

        // Subsequent partial frame with unchanged empty links omits links.
        g.apply(frame(false, 0, vec![row(1, "xyz")]));
        let d1 = g.take_draw();
        assert!(d1.links.is_none());

        // Another full frame with empty links still emits Some([]) to synchronize clients.
        g.apply(frame(
            true,
            0,
            vec![row(0, "abc"), row(1, "def"), row(2, "ghi")],
        ));
        let d2 = g.take_draw();
        assert_eq!(d2.links.as_deref(), Some(&[][..]));
    }

    #[test]
    fn a_new_cursor_color_repaints_the_cursor_row() {
        let mut g = Grid::default();
        g.apply(frame(
            true,
            0,
            vec![row(0, "abc"), row(1, "def"), row(2, "ghi")],
        ));
        g.take_draw();
        let mut f = frame(false, 0, vec![]);
        f.colors.cursor = 0xff0000;
        g.apply(f);
        assert_eq!(g.take_draw().dirty, [0]);
    }

    #[test]
    fn clusters_follow_their_rows() {
        let mut g = Grid::default();
        let mut r = row(0, "e  ");
        r.clusters.push((0, "e\u{301}".into()));
        g.apply(frame(true, 0, vec![r, row(1, "   "), row(2, "   ")]));
        assert_eq!(g.take_draw().clusters, [(0, 0, "e\u{301}".to_owned())]);
        g.apply(frame(false, 1, vec![row(0, "   ")]));
        assert_eq!(g.take_draw().clusters, [(1, 0, "e\u{301}".to_owned())]);
        g.apply(frame(false, 0, vec![row(1, "x  ")]));
        assert!(g.take_draw().clusters.is_empty());
    }
}
