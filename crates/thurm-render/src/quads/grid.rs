//! Each terminal owns its grid. Only the font shaper and its atlas can be shared.
mod bridge;
mod pack;
#[cfg(test)]
mod tests;

use super::{
    Batch, Cell, Colors, INVERTIBLE, NO_COLOR, Params, Quad, Rows, echo,
    ffi::{Cluster, shape_input},
    rgba,
};
use crate::{
    frame::{Layers, Plan},
    invalidation::{CachedRow, PendingRows, RowEffects, Update},
    scroll::{self, Band, Placement},
};
use std::rc::Rc;

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct Input {
    style: Params,
    effects: RowEffects,
    band: Band,
    cols: usize,
    rows: usize,
    echo_cursor: isize,
    selected_bg: u32,
    scroll_y: f32,
    echo_wide: bool,
    peek: bool,
}

#[repr(u32)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
enum Source {
    #[default]
    Done,
    Row,
    Peek,
    Edge,
    Invalid,
}

#[repr(C)]
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
struct Request {
    row: isize,
    index: usize,
    source: Source,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct Summary {
    rebuilt: usize,
    selected: bool,
    retry: bool,
    valid: bool,
}

#[derive(Default)]
struct Grid {
    input: Input,
    pending: PendingRows,
    fonts: Option<Rc<()>>,
    epochs: [u64; 2],
    palette: Vec<u32>,
    echo: Vec<echo::Edit>,
    metadata: Vec<CachedRow>,
    updates: Vec<Update>,
    batches: Vec<Batch>,
    placements: Vec<Placement>,
    requests: Vec<Request>,
    next: usize,
    summary: Summary,
    layers: [Layers; 2],
    plan: Option<Plan>,
}

impl Grid {
    fn begin(
        &mut self,
        fonts: &Rows,
        input: Input,
        palette: &[u32],
        edits: &[echo::Edit],
        edges: &[isize],
    ) -> Option<Request> {
        let n = input.rows;
        let band = input.band;
        let scrolling_band = band.bottom != 0;
        if !(1..=u16::MAX as usize).contains(&n)
            || !(1..=u16::MAX as usize).contains(&input.cols)
            || input.style.width == 0
            || input.style.height == 0
            || !input.scroll_y.is_finite()
            || !band.pad_y.is_finite()
            || !band.anchor_y.is_finite()
            || (scrolling_band && input.scroll_y != 0.)
            || (!scrolling_band && !edges.is_empty())
            || (input.peek && input.scroll_y <= 0.)
            || edits.len() > input.cols
            || edits.last().is_some_and(|e| e.col as usize >= input.cols)
            || edits.windows(2).any(|pair| pair[0].col >= pair[1].col)
        {
            return None;
        }
        let epochs = [
            fonts.atlas.cache.epoch(false),
            fonts.atlas.cache.epoch(true),
        ];
        let prev = &self.input;
        let mut pending = std::mem::take(&mut self.pending);
        let fractional = input.scroll_y.fract() != 0.;
        pending.full_rebuild |= !self.summary.valid
            || fractional
            || self
                .fonts
                .as_ref()
                .is_none_or(|f| !Rc::ptr_eq(f, &fonts.identity))
            || epochs != self.epochs
            || self.palette != palette
            || prev.scroll_y.fract() != 0.
            || prev.rows != n
            || prev.cols != input.cols
            || prev.style != input.style
            || prev.selected_bg != input.selected_bg;

        if !pending.full_rebuild
            && let Some(old) = self.metadata.get_mut(prev.effects.echo_row as usize)
        {
            old.echo_matches = prev.effects.echo_row == input.effects.echo_row
                && prev.echo_cursor == input.echo_cursor
                && prev.echo_wide == input.echo_wide
                && self.echo == edits;
        }
        self.metadata.resize(n, CachedRow::default());
        self.updates.resize(n, Update::default());
        if !input
            .effects
            .plan(pending, &self.metadata, &mut self.updates)
        {
            return None;
        }
        let total = n + usize::from(input.peek) + edges.len();
        self.batches.resize_with(total, Batch::default);
        self.placements.resize(total, Placement::default());
        let height = f32::from(input.style.height);
        if scrolling_band {
            if !scroll::plan(band, &mut self.placements[..n]) {
                return None;
            }
        } else {
            for (r, placement) in self.placements[..n].iter_mut().enumerate() {
                let y = band.pad_y + r as f32 * height + input.scroll_y + band.anchor_y;
                if !y.is_finite() {
                    return None;
                }
                *placement = Placement {
                    grid: true,
                    grid_y: if fractional { 0. } else { y },
                    ..Placement::default()
                };
            }
        }

        // Move from the far end. A source must still be in its original slot.
        if pending.shift != 0 && !pending.full_rebuild {
            for i in 0..n {
                let dest = if pending.shift > 0 { n - 1 - i } else { i };
                if let Ok(src) = usize::try_from(self.updates[dest].source) {
                    self.batches.swap(src, dest);
                    self.metadata.swap(src, dest);
                }
            }
        }
        self.requests.clear();
        if input.peek {
            self.placements[n] = Placement {
                grid: true,
                ..Placement::default()
            };
            self.requests.push(Request {
                source: Source::Peek,
                row: -1,
                index: 0,
            });
        }
        let mut rebuilt = 0;
        for (r, update) in self.updates.iter().enumerate() {
            if update.dirty {
                self.requests.push(Request {
                    source: Source::Row,
                    row: r as isize,
                    index: r,
                });
                rebuilt += 1;
            }
        }
        for (index, &row) in edges.iter().enumerate() {
            self.placements[n + index] = Placement {
                band: true,
                ..Placement::default()
            };
            self.requests.push(Request {
                source: Source::Edge,
                row,
                index,
            });
        }
        self.plan = None;
        self.summary = Summary {
            rebuilt,
            ..Summary::default()
        };
        self.next = 0;
        self.input = input;
        self.fonts = Some(fonts.identity.clone());
        self.epochs = epochs;
        self.palette.clear();
        self.palette.extend_from_slice(palette);
        self.echo.clear();
        self.echo.extend_from_slice(edits);
        Some(self.request())
    }

    fn request(&self) -> Request {
        self.requests.get(self.next).copied().unwrap_or_default()
    }

    fn params(&self, job: Request) -> Params {
        let input = &self.input;
        let effects = input.effects;
        let band = input.band;
        let mut p = input.style;
        let h = f32::from(p.height);
        p.y = match job.source {
            Source::Peek => band.pad_y - h + input.scroll_y,
            Source::Edge => band.pad_y + job.row as f32 * h + band.anchor_y + band.offset_y,
            Source::Row if input.scroll_y.fract() != 0. => {
                band.pad_y + job.row as f32 * h + input.scroll_y + band.anchor_y
            }
            _ => 0.,
        };
        let column = |v: isize| v.clamp(i32::MIN as isize, i32::MAX as isize) as i32;
        p.cursor = if job.source == Source::Row && effects.cursor_row == job.row {
            column(effects.cursor_col)
        } else {
            -1
        };
        p.hover_link = if job.source == Source::Edge {
            0
        } else {
            effects.hover_link
        };
        (p.hover_start, p.hover_end) = if job.source == Source::Row && effects.span_row == job.row {
            (column(effects.span_start), column(effects.span_end))
        } else {
            (-1, -1)
        };
        p
    }

    fn build(
        &mut self,
        fonts: &mut Rows,
        row: Option<(&[Cell], &[Cluster], &[u8])>,
    ) -> Option<Request> {
        let job = *self.requests.get(self.next)?;
        if !Rc::ptr_eq(self.fonts.as_ref()?, &fonts.identity) {
            return None;
        }
        let p = self.params(job);
        let ch = self.input.effects;
        let regular = job.source == Source::Row;
        let echo = regular && ch.echo_row == job.row;
        let index = if regular {
            job.index
        } else {
            self.input.rows + job.index
        };
        let batch = &mut self.batches[index];
        // Do not retain a large row's unused storage after it leaves the grid.
        if batch.backgrounds.capacity() + batch.glyphs.capacity() + batch.decorations.capacity()
            > 1024
        {
            *batch = Batch::default();
        }
        let built = row.is_some_and(|(cells, clusters, bytes)| {
            if cells.len() != self.input.cols {
                return false;
            }
            let mut local;
            let mut cleared = Vec::new();
            let cells = if echo && !self.echo.is_empty() {
                local = cells.to_vec();
                cleared.resize(cells.len(), 0);
                if !echo::apply(
                    &mut local,
                    &mut cleared,
                    &self.echo,
                    p.foreground,
                    p.background,
                ) {
                    return false;
                }
                &local[..]
            } else {
                cells
            };
            let Some(mut input) = shape_input(cells, clusters, bytes) else {
                return false;
            };
            for (cell, mask) in input.iter_mut().zip(cleared) {
                if mask != 0 {
                    cell.cluster = None;
                }
            }
            let result = batch.build(
                &mut fonts.shaper,
                &mut fonts.atlas,
                &p,
                cells,
                &input,
                &self.palette,
            );
            if echo && result.is_ok() {
                batch.underline_echo(&self.echo, cells, &p, &self.palette, self.input.echo_wide);
            }
            result.is_ok()
        });
        if !built {
            *batch = Batch {
                retry: true,
                ..Batch::default()
            };
        }
        if regular {
            self.metadata[index] = CachedRow {
                valid: !batch.retry,
                has_link: batch.has_link,
                hover_link: ch.hover_link,
                cursor_col: p.cursor as isize,
                has_span: ch.span_row == job.row,
                span_start: ch.span_start,
                span_end: ch.span_end,
                has_echo: echo,
                echo_matches: false,
            };
        }
        self.next += 1;
        Some(self.request())
    }

    fn finish(&mut self) -> Summary {
        if self.next != self.requests.len() || self.fonts.is_none() {
            return Summary::default();
        }
        self.layers = [Layers::default(); 2];
        for (batch, placement) in self.batches.iter().zip(&self.placements) {
            self.summary.selected |= batch.has_selection;
            self.summary.retry |= batch.retry;
            if placement.grid {
                self.layers[0].add(batch);
            }
            if placement.band {
                self.layers[1].add(batch);
            }
        }
        self.summary.valid = true;
        self.summary
    }
}

impl Batch {
    fn underline_echo(
        &mut self,
        edits: &[echo::Edit],
        cells: &[Cell],
        p: &Params,
        palette: &[u32],
        wide: bool,
    ) {
        let colors = Colors::new(p, palette);
        let t = f32::from(p.thickness.max(1));
        let y = (f32::from(p.baseline) + p.underline as f32).min(f32::from(p.height) - t);
        let width = f32::from(p.width);
        for e in edits.iter().filter(|e| e.underlined && e.scalar != 0) {
            let col = e.col as i32;
            let rgb = if p.cursor >= 0 && (col == p.cursor || (wide && col - 1 == p.cursor)) {
                if p.cursor_text & NO_COLOR != 0 {
                    p.background
                } else {
                    p.cursor_text
                }
            } else {
                colors.foreground(&cells[e.col as usize])
            };
            let mut color = rgba(rgb);
            color[3] = 0.42;
            self.decorations.push(Quad {
                rect: [p.x + col as f32 * width, y, width, t],
                color,
                pad0: INVERTIBLE,
                ..Quad::default()
            });
        }
    }
}

impl Layers {
    fn add(&mut self, batch: &Batch) {
        self.backgrounds += batch.backgrounds.len();
        self.glyphs += batch.glyphs.len();
        self.decorations += batch.decorations.len();
    }
}
