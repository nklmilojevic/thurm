//! Split each selected span where the visible top or bottom edge changes.
use super::{Cell, Quad};

pub(super) const MAX_SPANS: usize = 262_144;

#[repr(C)]
pub(super) struct Grid {
    cols: usize,
    rows: usize,
    width: f32,
    height: f32,
    pad_x: f32,
    pad_y: f32,
    scroll_y: f32,
    radius: f32,
}

impl Grid {
    pub(super) fn build(
        &self,
        cells: &[Cell],
        peek: &[Cell],
        color: [f32; 4],
    ) -> Option<(Vec<Quad>, Option<[f32; 4]>)> {
        if !(1..=u16::MAX as usize).contains(&self.cols)
            || !(1..=u16::MAX as usize).contains(&self.rows)
            || self.cols * self.rows != cells.len()
            || (!peek.is_empty() && peek.len() != self.cols)
            || ![
                self.width,
                self.height,
                self.pad_x,
                self.pad_y,
                self.scroll_y,
                self.radius,
            ]
            .iter()
            .all(|x| x.is_finite())
            || self.width <= 0.
            || self.height <= 0.
        {
            return None;
        }

        // Scanning in display order yields sorted spans, including the optional
        // preceding row. Keep empty rows in the numbering to avoid false joins.
        let mut spans = Vec::new();
        let rows = peek
            .chunks_exact(self.cols)
            .chain(cells.chunks_exact(self.cols));
        for (row, line) in rows.enumerate() {
            let index = row as i32 - i32::from(!peek.is_empty());
            let y = self.pad_y + index as f32 * self.height + self.scroll_y;
            let mut start = None;
            for (col, selected) in line
                .iter()
                .map(Cell::is_selected)
                .chain([false])
                .enumerate()
            {
                if selected {
                    start.get_or_insert(col);
                } else if let Some(first) = start.take() {
                    if spans.len() >= MAX_SPANS {
                        return None;
                    }
                    spans.push(Span {
                        row: row as u32,
                        x0: self.pad_x + first as f32 * self.width,
                        x1: self.pad_x + col as f32 * self.width,
                        y,
                    });
                }
            }
        }
        Some(build_sorted(spans, self.height, self.radius, color))
    }
}

const EPS: f32 = 1e-4;
#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct Span {
    row: u32,
    x0: f32,
    x1: f32,
    y: f32,
}

#[derive(Default)]
struct Edge {
    covered: Vec<[f32; 2]>,
    joined: [bool; 2],
    fillet: [f32; 2],
}

impl Edge {
    fn open(&self, x0: f32, x1: f32) -> bool {
        let i = self.covered.partition_point(|s| s[1] <= x0 + EPS);
        !self
            .covered
            .get(i)
            .is_some_and(|s| s[0] <= x0 + EPS && x1 <= s[1] + EPS)
    }
}

pub(super) fn build(
    spans: &[Span],
    height: f32,
    radius: f32,
    color: [f32; 4],
) -> (Vec<Quad>, Option<[f32; 4]>) {
    let mut sorted = spans.to_vec();
    sorted.sort_unstable_by(|a, b| a.row.cmp(&b.row).then(a.x0.total_cmp(&b.x0)));
    build_sorted(sorted, height, radius, color)
}

fn build_sorted(
    mut merged: Vec<Span>,
    height: f32,
    radius: f32,
    color: [f32; 4],
) -> (Vec<Quad>, Option<[f32; 4]>) {
    merged.retain(|s| s.x1 > s.x0);
    merged.dedup_by(|s, last| {
        if last.row == s.row && s.x0 <= last.x1 + EPS {
            last.x1 = last.x1.max(s.x1);
            true
        } else {
            false
        }
    });

    let max_radius = radius.min(height * 0.5).max(0.);
    let mut quads = Vec::new();
    let mut bounds: Option<[f32; 4]> = None;
    for &Span { row, x0, x1, y } in &merged {
        let mut fillets = Vec::new();
        let mut scan = |neighbor: Option<u32>, above: bool| {
            let mut edge = Edge::default();
            let Some(n) = neighbor else { return edge };
            let i = merged.partition_point(|s| s.row < n || (s.row == n && s.x1 <= x0));
            for s in merged[i..].iter().take_while(|s| s.row == n && s.x0 < x1) {
                edge.joined[0] |= s.x0 <= x0;
                edge.joined[1] |= s.x1 >= x1;
                let mut cover = [s.x0.max(x0), s.x1.min(x1)];
                // A step into a wider neighbor needs a concave corner. On
                // the wider side, extend the covered edge under that corner.
                for (side, (x, a)) in [(x0, s.x0), (x1, s.x1)].into_iter().enumerate() {
                    if s.x0 < x && x < s.x1 && max_radius > 0. {
                        let r = max_radius.min(x - s.x0).min(s.x1 - x);
                        edge.fillet[side] = r;
                        fillets.push(Quad {
                            rect: [
                                if side == 0 { x - r } else { x },
                                if above { y } else { y + height - r },
                                r,
                                r,
                            ],
                            uv: [
                                r,
                                if side == 0 { 0. } else { r },
                                if above { r } else { 0. },
                                0.,
                            ],
                            color,
                            kind: 9,
                            ..Quad::default()
                        });
                    } else if x0 < a && a < x1 {
                        let r = max_radius.min(a - x0).min(x1 - a);
                        cover[side] = if side == 0 { a - r } else { a + r };
                    }
                }
                if cover[1] <= cover[0] + EPS {
                    continue;
                }
                if let Some(last) = edge.covered.last_mut()
                    && cover[0] <= last[1] + EPS
                {
                    last[1] = last[1].max(cover[1]);
                } else {
                    edge.covered.push(cover)
                }
            }
            edge
        };
        let top = scan(row.checked_sub(1), true);
        let bottom = scan(row.checked_add(1), false);
        let mut splits = vec![x0];
        splits.extend(
            top.covered
                .iter()
                .chain(&bottom.covered)
                .flatten()
                .copied()
                .filter(|&x| x > x0 + EPS && x < x1 - EPS),
        );
        splits.sort_unstable_by(f32::total_cmp);
        splits.dedup_by(|a, b| *a <= *b + EPS);
        splits.push(x1);
        let r = max_radius.min((x1 - x0) * 0.5);
        for seg in splits.windows(2) {
            let (a, b) = (seg[0], seg[1]);
            if b <= a + EPS {
                continue;
            }
            let left = a == x0;
            let right = b == x1;
            let mut mask = left as u32
                | (right as u32) << 1
                | (top.open(a, b) as u32) << 2
                | (bottom.open(a, b) as u32) << 3;
            let mut uv = [0.; 4];
            let mut radii = [0u8; 4];
            for (k, (edge, side, outer)) in [
                (&top, 0, left),
                (&top, 1, right),
                (&bottom, 1, right),
                (&bottom, 0, left),
            ]
            .into_iter()
            .enumerate()
            {
                if !outer {
                    continue;
                }
                if !edge.joined[side] {
                    uv[k] = r
                }
                if edge.fillet[side] > 0. {
                    mask |= 1 << (4 + k);
                    radii[k] = (edge.fillet[side] * 4.).round() as u8;
                }
            }
            quads.push(Quad {
                rect: [a, y, b - a, height],
                uv,
                color,
                kind: 8,
                pad0: mask,
                pad1: u32::from_le_bytes(radii),
                ..Quad::default()
            });
        }
        quads.extend(fillets);
        bounds = Some(match bounds {
            Some([l, t, r, b]) => [l.min(x0), t.min(y), r.max(x1), b.max(y + height)],
            None => [x0, y, x1, y + height],
        });
    }
    (quads, bounds)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::quads::{SEARCH_FOCUS, SEARCH_MATCH, SELECTED};

    fn grid() -> Grid {
        Grid {
            cols: 4,
            rows: 2,
            width: 8.,
            height: 12.,
            pad_x: 1.,
            pad_y: 2.,
            scroll_y: 3.5,
            radius: 3.,
        }
    }

    fn selected(flags: u16) -> Cell {
        Cell {
            flags: flags | SELECTED,
            ..Cell::default()
        }
    }

    #[test]
    fn grid_matches_spans_with_search_holes_and_fractional_peek() {
        let cells = [
            selected(SEARCH_FOCUS),
            selected(0),
            selected(SEARCH_MATCH),
            selected(0),
            Cell::default(),
            Cell::default(),
            selected(0),
            selected(0),
        ];
        let peek = std::array::from_fn::<_, 4, _>(|_| selected(0));
        let spans = [
            Span {
                row: 0,
                x0: 1.,
                x1: 33.,
                y: -6.5,
            },
            Span {
                row: 1,
                x0: 9.,
                x1: 17.,
                y: 5.5,
            },
            Span {
                row: 1,
                x0: 25.,
                x1: 33.,
                y: 5.5,
            },
            Span {
                row: 2,
                x0: 17.,
                x1: 33.,
                y: 17.5,
            },
        ];
        let color = [0.2, 0.3, 0.4, 1.];
        for (visible, expected) in [(&peek[..], &spans[..]), (&[][..], &spans[1..])] {
            assert_eq!(
                grid().build(&cells, visible, color).unwrap(),
                build(expected, 12., 3., color)
            );
        }
    }

    #[test]
    fn empty_rows_break_joins_and_invalid_counts_request_fallback() {
        let mut cells: [Cell; 8] = Default::default();
        assert_eq!(grid().build(&cells, &[], [1.; 4]), Some((vec![], None)));
        assert!(grid().build(&cells[..7], &[], [1.; 4]).is_none());
        assert!(grid().build(&cells, &cells[..3], [1.; 4]).is_none());
        assert!(
            Grid { cols: 0, ..grid() }
                .build(&[], &[], [1.; 4])
                .is_none()
        );
        cells[4] = selected(0);
        let (quads, bounds) = grid().build(&cells, &cells[4..], [1.; 4]).unwrap();
        assert_eq!(bounds, Some([1., -6.5, 9., 29.5]));
        assert_eq!(quads.len(), 2);
        assert!(quads.iter().all(|q| q.pad0 == 15 && q.uv == [3.; 4]));
    }

    #[test]
    fn joined_rows_split_edges_and_pack_corner_radii() {
        let spans = [
            Span {
                row: 0,
                x0: 12.,
                x1: 30.,
                y: 0.,
            },
            Span {
                row: 1,
                x0: 10.,
                x1: 20.,
                y: 10.,
            },
            Span {
                row: 0,
                x0: 0.,
                x1: 12.,
                y: 0.,
            },
        ];
        let (q, bounds) = build(&spans, 10., 3., [1.; 4]);
        assert_eq!(bounds, Some([0., 0., 30., 20.]));
        assert_eq!(q.len(), 6);
        assert_eq!(q[1].rect, [7., 0., 16., 10.]);
        assert_eq!(q[1].pad0, 4);
        assert_eq!(q[3].uv, [0., 0., 3., 3.]);
        assert_eq!(q[3].pad0, 1 | 2 | 8 | 16 | 32);
        assert_eq!(q[3].pad1, 0x0c0c);
        assert_eq!(q[4].rect, [7., 10., 3., 3.]);
        assert_eq!(q[5].uv, [3., 3., 3., 0.]);
    }
}
