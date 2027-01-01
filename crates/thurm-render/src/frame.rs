//! Plan paint order and resize work before the host borrows any Metal resources.
use crate::overlays::Rect;

#[repr(C)]
pub struct DrawInput {
    progress: f32,
    scroll_y: f32,
    valid: bool,
    alternate: bool,
    previous_width: isize,
    previous_height: isize,
    revision: u64,
    cached_revision: u64,
    has_signatures: bool,
}

#[repr(C)]
pub struct DrawPlan {
    resize: bool,
    capture_previous: bool,
    refresh_matches: bool,
}

#[unsafe(export_name = "thurm_plan_draw")]
pub extern "C" fn draw(p: DrawInput) -> DrawPlan {
    let resize = (0.0..1.0).contains(&p.progress) && p.scroll_y == 0. && p.valid && !p.alternate;
    DrawPlan {
        resize,
        capture_previous: resize && p.previous_width > 0 && p.previous_height > 0,
        refresh_matches: resize && (!p.has_signatures || p.revision != p.cached_revision),
    }
}

#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub struct Layers {
    pub backgrounds: usize,
    pub glyphs: usize,
    pub decorations: usize,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
pub struct Span {
    pub offset: usize,
    pub count: usize,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
pub(crate) struct Images {
    pub(crate) quads: Span,
    pub(crate) first_texture: usize,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
pub(crate) struct Extras {
    pub(crate) background: Span,
    pub(crate) selection: Span,
    pub(crate) cursor_under: Span,
    pub(crate) cursor_over: Span,
    pub(crate) below: Images,
    pub(crate) above: Images,
}

#[repr(C)]
#[derive(Default)]
pub struct Input {
    pub(crate) padding: Span,
    pub(crate) block_backgrounds: Span,
    pub(crate) block_glyphs: Span,
    pub(crate) overlay: Span,
    pub(crate) grid: Extras,
    pub(crate) band: Extras,
    pub(crate) viewport_w: isize,
    pub(crate) viewport_h: isize,
    pub(crate) target_w: isize,
    pub(crate) target_h: isize,
    pub(crate) pad_x: isize,
    pub(crate) pad_y: isize,
    pub(crate) cell_w: isize,
    pub(crate) cell_h: isize,
    pub(crate) rows: isize,
    pub(crate) left: isize,
    pub(crate) right: isize,
    pub(crate) top: isize,
    pub(crate) bottom: isize,
    pub(crate) anchor_y: isize,
    pub(crate) scroll_y: f32,
    pub(crate) pulse_progress: f32,
    pub(crate) pulse_intensity: f32,
    pub(crate) cursor: Rect,
    pub(crate) band_cursor: Rect,
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub enum Source {
    #[default]
    Rows,
    Host(usize),
    Images {
        offset: usize,
        texture: usize,
    },
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct Run {
    pub start: usize,
    pub count: usize,
    pub source: Source,
    pub clip: u32,
    pub kind: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq)]
struct Clip {
    x: usize,
    y: usize,
    w: usize,
    h: usize,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
pub struct Info {
    pub segments: usize,
    pub quads: usize,
    full: Clip,
    grid: Clip,
    band: Clip,
    cursor: Rect,
    band_cursor: Rect,
    pulse: bool,
    valid: bool,
}

#[derive(Default)]
pub struct Plan {
    // Four fixed layers and up to nine runs for each of two clips.
    runs: [Run; 22],
    run_count: usize,
    pub starts: [Layers; 2],
    pub info: Info,
}

const FULL: u32 = 0;
const GRID: u32 = 1;
const BAND: u32 = 2;
const NORMAL: u32 = 0;
const SELECTION: u32 = 1;
const OVERLAY: u32 = 2;

impl Plan {
    pub fn runs(&self) -> &[Run] {
        &self.runs[..self.run_count]
    }

    fn append(&mut self, source: Source, count: usize, clip: u32, kind: u32) -> Option<usize> {
        let start = self.info.quads;
        if count == 0 {
            return Some(start);
        }
        let segments = if matches!(source, Source::Images { .. }) {
            count
        } else {
            1
        };
        self.info.segments = self.info.segments.checked_add(segments)?;
        self.info.quads = start.checked_add(count)?;
        // The encoder accepts 65536 segments. Leave room for 50% buffer growth.
        if self.info.segments > 65536 || self.info.quads > isize::MAX as usize / 96 {
            return None;
        }
        *self.runs.get_mut(self.run_count)? = Run {
            start,
            count,
            source,
            clip,
            kind,
        };
        self.run_count += 1;
        Some(start)
    }

    fn host(&mut self, span: Span, clip: u32, kind: u32) -> Option<usize> {
        self.append(Source::Host(span.offset), span.count, clip, kind)
    }

    fn images(&mut self, images: Images, clip: u32) -> Option<usize> {
        self.append(
            Source::Images {
                offset: images.quads.offset,
                texture: images.first_texture,
            },
            images.quads.count,
            clip,
            NORMAL,
        )
    }

    fn layers(&mut self, host: Extras, rows: Layers, clip: u32) -> Option<Layers> {
        self.host(host.background, clip, NORMAL)?;
        let backgrounds = self.append(Source::Rows, rows.backgrounds, clip, NORMAL)?;
        self.host(host.selection, clip, SELECTION)?;
        self.host(host.cursor_under, clip, NORMAL)?;
        self.images(host.below, clip)?;
        let glyphs = self.append(Source::Rows, rows.glyphs, clip, NORMAL)?;
        let decorations = self.append(Source::Rows, rows.decorations, clip, NORMAL)?;
        self.images(host.above, clip)?;
        self.host(host.cursor_over, clip, NORMAL)?;
        Some(Layers {
            backgrounds,
            glyphs,
            decorations,
        })
    }
}

impl Clip {
    fn intersect(self, r: Rect) -> Rect {
        let x = r.x.max(self.x as f32);
        let y = r.y.max(self.y as f32);
        let w = (r.x + r.w).min((self.x + self.w) as f32) - x;
        let h = (r.y + r.h).min((self.y + self.h) as f32) - y;
        if r.w > 0. && r.h > 0. && w > 0. && h > 0. {
            Rect { x, y, w, h }
        } else {
            Rect::default()
        }
    }
}

impl Input {
    pub fn plan(self, rows: [Layers; 2]) -> Option<Plan> {
        let w = self.viewport_w.min(self.target_w).max(0);
        let h = self.viewport_h.min(self.target_h).max(0);
        let full = Clip {
            x: 0,
            y: 0,
            w: w as usize,
            h: h as usize,
        };
        let grid = if self.scroll_y > 0. {
            let top = self.pad_y.clamp(0, h);
            let height = self.rows.saturating_mul(self.cell_h).max(0);
            let bottom = self.pad_y.saturating_add(height).clamp(top, h);
            Clip {
                y: top as usize,
                h: (bottom - top) as usize,
                ..full
            }
        } else {
            full
        };
        let has_band = self.left < self.right && self.top < self.bottom;
        let band = if !has_band {
            grid
        } else if self.cell_w <= 0 || self.cell_h <= 0 {
            Clip::default()
        } else {
            let x = |i: isize| {
                self.pad_x
                    .saturating_add(i.saturating_mul(self.cell_w))
                    .clamp(0, w) as usize
            };
            let y = |i: isize| {
                self.pad_y
                    .saturating_add(self.anchor_y)
                    .saturating_add(i.saturating_mul(self.cell_h))
                    .clamp(0, h) as usize
            };
            let (left, top) = (x(self.left), y(self.top));
            Clip {
                x: left,
                y: top,
                w: x(self.right) - left,
                h: y(self.bottom) - top,
            }
        };
        if !has_band && rows[1] != Layers::default() {
            return None;
        }
        let info = Info {
            full,
            grid,
            band,
            cursor: grid.intersect(self.cursor),
            band_cursor: if has_band {
                band.intersect(self.band_cursor)
            } else {
                Rect::default()
            },
            pulse: (0.0..1.0).contains(&self.pulse_progress)
                && self.pulse_intensity > 0.
                && (self.grid.selection.count > 0 || self.band.selection.count > 0),
            valid: true,
            ..Info::default()
        };
        let mut p = Plan {
            info,
            ..Plan::default()
        };
        p.host(self.padding, FULL, NORMAL)?;
        p.starts[0] = p.layers(self.grid, rows[0], GRID)?;
        p.starts[1] = p.layers(
            if has_band {
                self.band
            } else {
                Extras::default()
            },
            rows[1],
            BAND,
        )?;
        p.host(self.block_backgrounds, GRID, NORMAL)?;
        p.host(self.block_glyphs, GRID, NORMAL)?;
        p.host(self.overlay, FULL, OVERLAY)?;
        Some(p)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(input: Input) -> Info {
        input
            .plan([Layers::default(); 2])
            .map(|p| p.info)
            .unwrap_or_default()
    }

    fn span(offset: usize, count: usize) -> Span {
        Span { offset, count }
    }

    #[test]
    fn grid_then_band_then_commands_then_overlay() {
        let rows = Layers {
            backgrounds: 1,
            glyphs: 1,
            decorations: 1,
        };
        let extras = Extras {
            background: span(1, 1),
            selection: span(2, 1),
            cursor_under: span(3, 1),
            below: Images {
                quads: span(4, 3),
                first_texture: 0,
            },
            above: Images {
                quads: span(7, 2),
                first_texture: 3,
            },
            cursor_over: span(9, 1),
        };
        let p = Input {
            padding: span(0, 1),
            grid: extras,
            band: extras,
            right: 1,
            bottom: 1,
            block_backgrounds: span(10, 1),
            block_glyphs: span(11, 1),
            overlay: span(12, 2),
            pulse_progress: 0.2,
            pulse_intensity: 1.,
            ..Input::default()
        }
        .plan([rows; 2])
        .unwrap();
        assert!(p.info.valid && p.info.pulse);
        assert_eq!((p.run_count, p.info.segments, p.info.quads), (22, 28, 29));
        assert_eq!(
            p.starts,
            [
                Layers {
                    backgrounds: 2,
                    glyphs: 8,
                    decorations: 9
                },
                Layers {
                    backgrounds: 14,
                    glyphs: 20,
                    decorations: 21
                },
            ]
        );
        let expected = [
            Source::Host(1),
            Source::Rows,
            Source::Host(2),
            Source::Host(3),
            Source::Images {
                offset: 4,
                texture: 0,
            },
            Source::Rows,
            Source::Rows,
            Source::Images {
                offset: 7,
                texture: 3,
            },
            Source::Host(9),
        ];
        assert_eq!(p.runs[0].source, Source::Host(0));
        for (i, source) in expected.into_iter().enumerate() {
            for (first, clip) in [(1, GRID), (10, BAND)] {
                let r = p.runs[first + i];
                assert_eq!(
                    (r.source, r.clip, r.kind),
                    (source, clip, u32::from(i == 2))
                );
            }
        }
        assert_eq!(p.runs[19].source, Source::Host(10));
        assert_eq!(p.runs[20].source, Source::Host(11));
        assert_eq!(
            p.runs[21],
            Run {
                start: 27,
                count: 2,
                source: Source::Host(12),
                clip: FULL,
                kind: OVERLAY
            }
        );
        for pair in p.runs().windows(2) {
            assert_eq!(pair[0].start + pair[0].count, pair[1].start);
        }
    }

    #[test]
    fn sparse_layers_reserve_empty_ranges_before_overlays() {
        let grid = Layers {
            glyphs: 8,
            ..Layers::default()
        };
        let p = Input {
            padding: span(0, 2),
            grid: Extras {
                selection: span(2, 3),
                ..Extras::default()
            },
            overlay: span(5, 1),
            ..Input::default()
        }
        .plan([grid, Layers::default()])
        .unwrap();
        assert_eq!(
            p.starts[0],
            Layers {
                backgrounds: 2,
                glyphs: 5,
                decorations: 13
            }
        );
        assert_eq!(
            p.starts[1],
            Layers {
                backgrounds: 13,
                glyphs: 13,
                decorations: 13
            }
        );
        assert_eq!((p.run_count, p.info.segments, p.info.quads), (4, 4, 14));
        assert!(!p.info.pulse);
        let blank = frame(Input::default());
        assert!(blank.valid);
        assert_eq!((blank.segments, blank.quads), (0, 0));
        assert!(Input::default().plan([grid; 2]).is_none());
    }

    #[test]
    fn clip_and_cursor_intersections_respect_target_and_anchor() {
        let cursor = Rect {
            x: -4.,
            y: 21.,
            w: 90.,
            h: 90.,
        };
        let p = frame(Input {
            viewport_w: 100,
            viewport_h: 80,
            target_w: 72,
            target_h: 90,
            pad_x: -4,
            pad_y: 8,
            rows: 5,
            cell_w: 10,
            cell_h: 20,
            left: 2,
            right: 10,
            top: 1,
            bottom: 2,
            anchor_y: 3,
            cursor,
            band_cursor: cursor,
            ..Input::default()
        });
        assert_eq!(
            p.full,
            Clip {
                x: 0,
                y: 0,
                w: 72,
                h: 80
            }
        );
        assert_eq!(p.grid, p.full);
        assert_eq!(
            p.band,
            Clip {
                x: 16,
                y: 31,
                w: 56,
                h: 20
            }
        );
        assert_eq!(
            p.cursor,
            Rect {
                x: 0.,
                y: 21.,
                w: 72.,
                h: 59.
            }
        );
        assert_eq!(
            p.band_cursor,
            Rect {
                x: 16.,
                y: 31.,
                w: 56.,
                h: 20.
            }
        );
        let p = frame(Input {
            viewport_w: 100,
            viewport_h: 80,
            target_w: 72,
            target_h: 90,
            pad_y: -5,
            rows: 3,
            cell_h: 20,
            scroll_y: 0.5,
            cursor,
            ..Input::default()
        });
        assert_eq!(
            p.grid,
            Clip {
                x: 0,
                y: 0,
                w: 72,
                h: 55
            }
        );
        assert_eq!(p.cursor.h, 34.);
        assert_eq!(p.band, p.grid);
    }

    #[test]
    fn invalid_lengths_never_reach_the_encoder() {
        assert!(
            !frame(Input {
                padding: span(0, usize::MAX),
                ..Input::default()
            })
            .valid
        );
        for count in [65537, usize::MAX] {
            let info = frame(Input {
                padding: span(0, 1),
                grid: Extras {
                    above: Images {
                        quads: span(1, count),
                        first_texture: 0,
                    },
                    ..Extras::default()
                },
                ..Input::default()
            });
            assert!(!info.valid);
            assert_eq!(info.segments, 0);
        }
    }

    #[test]
    fn resize_skips_alt_screen_and_reuses_current_matches() {
        let input = || DrawInput {
            progress: 0.5,
            scroll_y: 0.,
            valid: true,
            alternate: false,
            previous_width: 100,
            previous_height: 50,
            revision: 11,
            cached_revision: 11,
            has_signatures: true,
        };
        let plan = draw(input());
        assert!(plan.resize && plan.capture_previous && !plan.refresh_matches);
        assert!(
            draw(DrawInput {
                revision: 12,
                ..input()
            })
            .refresh_matches
        );
        assert!(
            draw(DrawInput {
                has_signatures: false,
                ..input()
            })
            .refresh_matches
        );
        assert!(
            !draw(DrawInput {
                previous_height: 0,
                ..input()
            })
            .capture_previous
        );
        for disabled in [
            DrawInput {
                alternate: true,
                ..input()
            },
            DrawInput {
                valid: false,
                ..input()
            },
            DrawInput {
                scroll_y: 0.5,
                ..input()
            },
            DrawInput {
                progress: 1.,
                ..input()
            },
            DrawInput {
                progress: f32::NAN,
                ..input()
            },
        ] {
            let plan = draw(disabled);
            assert!(!plan.resize && !plan.capture_previous && !plan.refresh_matches);
        }
    }
}
