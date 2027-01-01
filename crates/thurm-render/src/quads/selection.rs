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

#[repr(C)]
#[derive(Default)]
pub(super) struct Band {
    top: usize,
    bottom: usize,
    left: usize,
    right: usize,
    offset_y: f32,
}

#[repr(C)]
pub(super) struct Pulse {
    row: isize,
    start: isize,
    end: isize,
}

#[derive(Default)]
pub(super) struct Extras<'a> {
    pub band: Band,
    pub edge_rows: &'a [isize],
    pub edge_cells: &'a [Cell],
    pub pulse: &'a [Pulse],
}

pub(super) struct Layers {
    pub main: Vec<Quad>,
    pub shifted: Vec<Quad>,
    pub bounds: Option<[f32; 4]>,
}

struct Layer<'a> {
    grid: &'a Grid,
    offset: f32,
    spans: Vec<Span>,
}

impl Layer<'_> {
    fn push(&mut self, row: isize, start: usize, end: usize) -> Option<()> {
        if start >= end {
            return Some(());
        }
        if self.spans.len() >= MAX_SPANS {
            return None;
        }
        // Bias signed viewport indices so a negative edge or peek row
        // stays adjacent to row zero without filling gaps with empty rows.
        let key = i32::try_from(row).ok()? as u32 ^ (1 << 31);
        self.spans.push(Span {
            row: key,
            x0: self.grid.pad_x + start as f32 * self.grid.width,
            x1: self.grid.pad_x + end as f32 * self.grid.width,
            y: self.grid.pad_y + row as f32 * self.grid.height + self.offset,
        });
        Some(())
    }

    fn scan(&mut self, row: isize, cells: &[Cell], left: usize, right: usize) -> Option<()> {
        let mut start = None;
        for (col, selected) in cells[left..right]
            .iter()
            .map(Cell::is_selected)
            .chain([false])
            .enumerate()
        {
            if selected {
                start.get_or_insert(left + col);
            } else if let Some(first) = start.take() {
                self.push(row, first, left + col)?;
            }
        }
        Some(())
    }

    fn finish(mut self, sort: bool, color: [f32; 4]) -> (Vec<Quad>, Option<[f32; 4]>) {
        if sort {
            sort_spans(&mut self.spans);
        }
        build_sorted(self.spans, self.grid.height, self.grid.radius, color)
    }
}

impl Grid {
    pub(super) fn build(
        &self,
        cells: &[Cell],
        peek: &[Cell],
        extra: Extras<'_>,
        color: [f32; 4],
    ) -> Option<Layers> {
        let Extras {
            band,
            edge_rows,
            edge_cells,
            pulse,
        } = extra;
        let active = band.bottom != 0;
        if !(1..=u16::MAX as usize).contains(&self.cols)
            || !(1..=u16::MAX as usize).contains(&self.rows)
            || self.cols * self.rows != cells.len()
            || (!peek.is_empty() && peek.len() != self.cols)
            || edge_rows.len().checked_mul(self.cols)? != edge_cells.len()
            || (!active && !edge_rows.is_empty())
            || (active
                && (band.top >= band.bottom
                    || band.bottom > self.rows
                    || band.left >= band.right
                    || band.right > self.cols
                    || self.scroll_y != 0.
                    || !peek.is_empty()))
            || ![
                self.width,
                self.height,
                self.pad_x,
                self.pad_y,
                self.scroll_y,
                self.radius,
                band.offset_y,
            ]
            .iter()
            .all(|x| x.is_finite())
            || self.width <= 0.
            || self.height <= 0.
        {
            return None;
        }

        let mut main = Layer {
            grid: self,
            offset: self.scroll_y,
            spans: Vec::new(),
        };
        let mut shifted = Layer {
            grid: self,
            offset: band.offset_y,
            spans: Vec::new(),
        };
        if !peek.is_empty() {
            main.scan(-1, peek, 0, self.cols)?;
        }
        // The last edge for an index replaces any earlier edge or live row.
        let edges: std::collections::BTreeMap<_, _> = edge_rows
            .iter()
            .copied()
            .zip(edge_cells.chunks_exact(self.cols))
            .collect();
        let in_band = band.top..band.bottom;
        let partial = band.left != 0 || band.right != self.cols;
        for (r, line) in cells.chunks_exact(self.cols).enumerate() {
            let row = r as isize;
            // Partial-width bands draw over an intact stationary grid.
            if !in_band.contains(&r) || partial {
                main.scan(row, line, 0, self.cols)?;
            }
            if in_band.contains(&r) && !edges.contains_key(&row) {
                shifted.scan(row, line, band.left, band.right)?;
            }
        }
        for (row, line) in edges {
            shifted.scan(row, line, band.left, band.right)?;
        }

        for &Pulse { row, start, end } in pulse {
            if row < 0 || row as usize >= self.rows {
                continue;
            }
            let start = start.clamp(0, self.cols as isize) as usize;
            let end = end.clamp(0, self.cols as isize) as usize;
            if in_band.contains(&(row as usize)) {
                shifted.push(row, start.max(band.left), end.min(band.right))?;
                main.push(row, start, end.min(band.left))?;
                main.push(row, start.max(band.right), end)?;
            } else {
                main.push(row, start, end)?;
            }
        }

        let (main, a) = main.finish(!pulse.is_empty(), color);
        let (shifted, b) = shifted.finish(!pulse.is_empty() || !edge_rows.is_empty(), color);
        let bounds = match (a, b) {
            (Some(a), Some(b)) => Some([
                a[0].min(b[0]),
                a[1].min(b[1]),
                a[2].max(b[2]),
                a[3].max(b[3]),
            ]),
            _ => a.or(b),
        };
        Some(Layers {
            main,
            shifted,
            bounds,
        })
    }
}

fn sort_spans(spans: &mut [Span]) {
    spans.sort_unstable_by(|a, b| a.row.cmp(&b.row).then(a.x0.total_cmp(&b.x0)));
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
    sort_spans(&mut sorted);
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

    impl Grid {
        fn ordinary(
            &self,
            cells: &[Cell],
            peek: &[Cell],
            color: [f32; 4],
        ) -> Option<(Vec<Quad>, Option<[f32; 4]>)> {
            let layers = self.build(cells, peek, Extras::default(), color)?;
            assert!(layers.shifted.is_empty());
            Some((layers.main, layers.bounds))
        }
    }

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
                grid().ordinary(&cells, visible, color).unwrap(),
                build(expected, 12., 3., color)
            );
        }
    }

    #[test]
    fn empty_rows_break_joins_and_invalid_counts_are_rejected() {
        let mut cells: [Cell; 8] = Default::default();
        assert_eq!(grid().ordinary(&cells, &[], [1.; 4]), Some((vec![], None)));
        assert!(grid().ordinary(&cells[..7], &[], [1.; 4]).is_none());
        assert!(grid().ordinary(&cells, &cells[..3], [1.; 4]).is_none());
        assert!(
            Grid { cols: 0, ..grid() }
                .ordinary(&[], &[], [1.; 4])
                .is_none()
        );
        cells[4] = selected(0);
        let (quads, bounds) = grid().ordinary(&cells, &cells[4..], [1.; 4]).unwrap();
        assert_eq!(bounds, Some([1., -6.5, 9., 29.5]));
        assert_eq!(quads.len(), 2);
        assert!(quads.iter().all(|q| q.pad0 == 15 && q.uv == [3.; 4]));
    }

    #[test]
    fn partial_band_splits_pulses_and_keeps_the_live_selection_underneath() {
        let grid = Grid {
            scroll_y: 0.,
            ..grid()
        };
        let mut cells: [Cell; 8] = Default::default();
        cells[5] = selected(0);
        let pulse = [
            Pulse {
                row: 0,
                start: isize::MIN,
                end: isize::MAX,
            },
            Pulse {
                row: 0,
                start: 2,
                end: 1,
            },
            Pulse {
                row: -1,
                start: 0,
                end: 4,
            },
            Pulse {
                row: 2,
                start: 0,
                end: 4,
            },
        ];
        let extra = Extras {
            band: Band {
                top: 0,
                bottom: 2,
                left: 1,
                right: 3,
                offset_y: 5.,
            },
            pulse: &pulse,
            ..Extras::default()
        };
        let color = [0.25; 4];
        let layers = grid.build(&cells, &[], extra, color).unwrap();
        let main = [
            Span {
                row: 0,
                x0: 1.,
                x1: 9.,
                y: 2.,
            },
            Span {
                row: 0,
                x0: 25.,
                x1: 33.,
                y: 2.,
            },
            Span {
                row: 1,
                x0: 9.,
                x1: 17.,
                y: 14.,
            },
        ];
        let shifted = [
            Span {
                row: 0,
                x0: 9.,
                x1: 25.,
                y: 7.,
            },
            Span {
                row: 1,
                x0: 9.,
                x1: 17.,
                y: 19.,
            },
        ];
        assert_eq!(layers.main, build(&main, 12., 3., color).0);
        assert_eq!(layers.shifted, build(&shifted, 12., 3., color).0);
        assert_eq!(layers.bounds, Some([1., 2., 33., 31.]));
    }

    #[test]
    fn full_band_replaces_live_rows_and_joins_negative_edges() {
        let grid = Grid {
            scroll_y: 0.,
            ..grid()
        };
        let mut cells: [Cell; 8] = Default::default();
        cells[3] = selected(0);
        let mut edges: [Cell; 12] = Default::default();
        edges[0] = selected(0);
        edges[5] = selected(0);
        edges[8] = selected(0);
        let extra = Extras {
            band: Band {
                top: 0,
                bottom: 2,
                left: 0,
                right: 4,
                offset_y: 4.,
            },
            edge_rows: &[-1, 0, 0],
            edge_cells: &edges,
            pulse: &[Pulse {
                row: 0,
                start: 0,
                end: 1,
            }],
        };
        let layers = grid.build(&cells, &[], extra, [1.; 4]).unwrap();
        assert!(layers.main.is_empty());
        assert_eq!(layers.bounds, Some([1., -6., 9., 18.]));
        assert_eq!(layers.shifted.len(), 2);
        assert_eq!(layers.shifted[0].pad0, 7);
        assert_eq!(layers.shifted[1].pad0, 11);
    }

    #[test]
    fn malformed_edge_buffers_and_band_ranges_fail_before_indexing() {
        let grid = Grid {
            scroll_y: 0.,
            ..grid()
        };
        let cells: [Cell; 8] = Default::default();
        for (right, count) in [(5, 4), (0, 4), (4, 3)] {
            let extra = Extras {
                band: Band {
                    top: 0,
                    bottom: 2,
                    left: 0,
                    right,
                    offset_y: 4.,
                },
                edge_rows: &[-1],
                edge_cells: &cells[..count],
                ..Extras::default()
            };
            assert!(grid.build(&cells, &[], extra, [1.; 4]).is_none());
        }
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
