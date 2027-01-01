//! Solid edge extensions. Smooth scrolling exposes the peek row, while
//! bottom anchoring leaves the space above the first visible row unpainted.
use super::{Cell, Colors, DEFAULT_BG, Params, Quad, SPACER, rgba};
use std::{mem::MaybeUninit, slice};

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct Padding {
    width: f32,
    height: f32,
    cell_w: f32,
    cell_h: f32,
    pad_x: f32,
    pad_y: f32,
    anchor_y: f32,
    scroll_y: f32,
    foreground: u32,
    background: u32,
    fill: u32,
    cols: u16,
    rows: u16,
    dominant: bool,
    blend: bool,
    p3: bool,
}

fn runs(
    len: usize,
    mut color: impl FnMut(usize) -> Option<u32>,
    mut emit: impl FnMut(usize, usize, u32),
) {
    let mut start = 0;
    let mut current = None;
    for index in 0..len {
        let next = color(index);
        if next != current {
            if let Some(rgb) = current {
                emit(start, index, rgb);
            }
            current = next;
            start = index;
        }
    }
    if let Some(rgb) = current {
        emit(start, len, rgb);
    }
}

impl Padding {
    fn build(
        self,
        cells: &[Cell],
        peek: &[Cell],
        palette: &[u32],
        out: &mut [MaybeUninit<Quad>],
    ) -> Option<usize> {
        let (cols, rows) = (self.cols as usize, self.rows as usize);
        let (w, h, cw, ch) = (self.width, self.height, self.cell_w, self.cell_h);
        let (x, y, anchor, scroll) = (self.pad_x, self.pad_y, self.anchor_y, self.scroll_y);
        if cols == 0
            || rows == 0
            || cells.len() < cols * rows
            || !(w > 0. && h > 0. && cw > 0. && ch > 0.)
            || ![w, h, cw, ch, x, y, anchor, scroll]
                .into_iter()
                .all(f32::is_finite)
        {
            return None;
        }
        let right = x + cols as f32 * cw;
        let top = y + anchor;
        let bottom = y + rows as f32 * ch;
        let visible = rows - ((anchor / ch.max(1.)).round() as usize).min(rows - 1);
        let has_peek = scroll > 0. && peek.len() == cols;
        let mut n = 0;
        let mut append = |x: f32, y: f32, width: f32, height: f32, rgb: u32| {
            let x1 = (x + width).clamp(0., w);
            let y1 = (y + height).clamp(0., h);
            let (x0, y0) = (x.clamp(0., w), y.clamp(0., h));
            if x1 > x0 && y1 > y0 {
                if let Some(slot) = out.get_mut(n) {
                    slot.write(Quad {
                        rect: [x0, y0, x1 - x0, y1 - y0],
                        color: rgba(rgb),
                        ..Quad::default()
                    });
                }
                n += 1;
            }
        };
        let sides = [(0, 0., x), (cols - 1, right, w - right)];
        let bands = [
            (0., if anchor <= 0. { top } else { 0. }),
            (bottom, h - bottom),
        ];
        if self.dominant {
            // The host caches the strict-majority color for the visible grid.
            let (lo, hi) = (top.max(0.), bottom.min(h));
            if hi <= lo {
                return Some(0);
            }
            for (y, height) in bands {
                append(0., y, w, height, self.fill);
            }
            for (_, x, width) in sides {
                append(x, lo, width, hi - lo, self.fill);
            }
            return (n <= out.len()).then_some(n);
        }

        let params = Params {
            background: self.background,
            foreground: self.foreground,
            blend: self.blend,
            p3: self.p3,
            ..Params::default()
        };
        let colors = Colors::new(&params, palette);
        let color = |row: &[Cell], col: usize| {
            let cell = if col > 0 && row[col].has(SPACER) {
                &row[col - 1]
            } else {
                &row[col]
            };
            // Search and selection highlights do not extend into padding.
            colors.background(&Cell {
                bg: cell.bg,
                flags: cell.flags & DEFAULT_BG,
                ..Cell::default()
            })
        };
        let edges = [
            if has_peek { peek } else { &cells[..cols] },
            &cells[(visible - 1) * cols..visible * cols],
        ];
        for ((y, height), row) in bands.into_iter().zip(edges) {
            if height > 0. {
                runs(
                    cols,
                    |c| color(row, c),
                    |start, end, rgb| {
                        append(
                            x + start as f32 * cw,
                            y,
                            (end - start) as f32 * cw,
                            height,
                            rgb,
                        )
                    },
                );
            }
        }
        for (col, x, width) in sides {
            if width <= 0. {
                continue;
            }
            let (lo, hi) = if scroll > 0. {
                (top.max(0.), bottom.min(h))
            } else {
                (top, bottom)
            };
            let mut edge = |start: f32, end: f32, rgb| {
                let y = start.max(lo);
                append(x, y, width, end.min(hi) - y, rgb);
            };
            if has_peek && let Some(rgb) = color(peek, col) {
                edge(top - ch + scroll, top + scroll, rgb);
            }
            runs(
                visible,
                |r| color(&cells[r * cols..], col),
                |start, end, rgb| {
                    edge(
                        top + start as f32 * ch + scroll,
                        top + end as f32 * ch + scroll,
                        rgb,
                    )
                },
            );
        }
        for ((y, height), row) in bands.into_iter().zip(edges) {
            if height <= 0. {
                continue;
            }
            for (col, x, width) in sides {
                if width > 0.
                    && let Some(rgb) = color(row, col)
                {
                    append(x, y, width, height, rgb);
                }
            }
        }
        (n <= out.len()).then_some(n)
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn thurm_padding_quads(
    p: Padding,
    cells: *const Cell,
    count: usize,
    peek: *const Cell,
    peek_count: usize,
    palette: *const u32,
    palette_count: usize,
    output: *mut MaybeUninit<Quad>,
    capacity: usize,
) -> isize {
    let (cols, rows) = (p.cols as usize, p.rows as usize);
    if count < cols * rows
        || cells.is_null()
        || !cells.is_aligned()
        || peek_count > cols
        || (peek_count > 0 && (peek.is_null() || !peek.is_aligned()))
        || palette_count > 256
        || (palette_count > 0 && (palette.is_null() || !palette.is_aligned()))
        || output.is_null()
        || !output.is_aligned()
        || capacity > 2 * (cols + rows) + 6
    {
        return -1;
    }
    // SAFETY: Swift lends disjoint readable inputs and exclusive raw quad
    // storage. Grid dimensions are u16 on 64-bit Apple platforms. Each edge
    // emits at most one quad per cell, plus two peek strips and four corners.
    unsafe {
        p.build(
            slice::from_raw_parts(cells, cols * rows),
            if peek_count == 0 {
                &[]
            } else {
                slice::from_raw_parts(peek, peek_count)
            },
            if palette_count == 0 {
                &[]
            } else {
                slice::from_raw_parts(palette, palette_count)
            },
            slice::from_raw_parts_mut(output, capacity),
        )
    }
    .map_or(-1, |count| count as isize)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grid() -> Padding {
        Padding {
            width: 26.,
            height: 30.,
            cell_w: 10.,
            cell_h: 12.,
            pad_x: 3.,
            pad_y: 3.,
            cols: 2,
            rows: 2,
            ..Padding::default()
        }
    }

    fn cell(bg: u32) -> Cell {
        Cell {
            bg,
            ..Cell::default()
        }
    }

    fn quads(p: Padding, cells: &[Cell], peek: &[Cell]) -> Vec<Quad> {
        let mut out = [MaybeUninit::uninit(); 14];
        let n = p.build(cells, peek, &[], &mut out).unwrap();
        // SAFETY: build initializes exactly the returned prefix.
        out[..n]
            .iter()
            .map(|q| unsafe { q.assume_init() })
            .collect()
    }

    #[test]
    fn merges_bands_resolves_spacers_and_ignores_highlights() {
        let mut cells = [cell(1), cell(2), cell(1), cell(3)];
        cells[0].flags = super::super::SEARCH_FOCUS;
        cells[1].flags = SPACER | DEFAULT_BG;
        cells[3].flags = DEFAULT_BG;
        let q = quads(grid(), &cells, &[]);
        assert!(q.iter().all(|v| v.color == rgba(1) && v.kind == 0));
        assert_eq!(
            q.iter().map(|v| v.rect).collect::<Vec<_>>(),
            [
                [3., 0., 20., 3.],
                [3., 27., 10., 3.],
                [0., 3., 3., 24.],
                [23., 3., 3., 12.],
                [0., 0., 3., 3.],
                [23., 0., 3., 3.],
                [0., 27., 3., 3.]
            ]
        );
    }

    #[test]
    fn peek_and_fractional_scroll_clip_at_grid_edges() {
        let p = Padding {
            scroll_y: 2.5,
            ..grid()
        };
        let cells = [cell(1), cell(2), cell(3), cell(4)];
        let peek = [cell(5), cell(6)];
        let q = quads(p, &cells, &peek);
        assert_eq!(q.len(), 14);
        assert_eq!(q[0].color, rgba(5));
        assert_eq!(q[4].rect, [0., 3., 3., 2.5]);
        assert_eq!(q[6].rect, [0., 17.5, 3., 9.5]);
        assert_eq!(q[11].color, rgba(6));
        assert!(
            p.build(&cells, &peek, &[], &mut [MaybeUninit::uninit(); 13])
                .is_none()
        );
    }

    #[test]
    fn anchored_content_leaves_top_empty_and_uses_last_visible_row() {
        let p = Padding {
            anchor_y: 12.,
            pad_x: -2.,
            ..grid()
        };
        let q = quads(p, &[cell(1), cell(1), cell(2), cell(2)], &[]);
        assert!(q.iter().all(|v| v.color == rgba(1) && v.rect[1] >= 15.));
        assert_eq!(q[0].rect, [0., 27., 18., 3.]);
        let solid = Padding {
            dominant: true,
            fill: 7,
            ..p
        };
        let q = quads(solid, &[cell(1), cell(1), cell(2), cell(2)], &[]);
        assert_eq!(q.len(), 2);
        assert_eq!(q[0].rect, [0., 27., 26., 3.]);
        assert_eq!(q[1].rect, [18., 15., 8., 12.]);
        assert!(q.iter().all(|v| v.color == rgba(7)));
    }
}
