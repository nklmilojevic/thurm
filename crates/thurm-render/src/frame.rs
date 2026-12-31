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

#[repr(u32)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum Source {
    #[default]
    Padding,
    Backgrounds,
    Direct,
    Selection,
    CursorUnder,
    ImagesBelow,
    Glyphs,
    Decorations,
    ImagesAbove,
    CursorOver,
    BlockBackgrounds,
    BlockGlyphs,
    Overlay,
}

#[repr(C)]
#[derive(Default, Clone, Copy, Debug, PartialEq)]
struct Layers {
    backgrounds: usize,
    glyphs: usize,
    decorations: usize,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct Counts {
    host: Layers,
    direct: Layers,
    selection: usize,
    cursor_under: usize,
    cursor_over: usize,
    below: usize,
    above: usize,
}

#[repr(C)]
#[derive(Default)]
pub struct Input {
    padding: usize,
    block_backgrounds: usize,
    block_glyphs: usize,
    overlay: usize,
    grid: Counts,
    band: Counts,
    viewport_w: isize,
    viewport_h: isize,
    target_w: isize,
    target_h: isize,
    pad_x: isize,
    pad_y: isize,
    cell_w: isize,
    cell_h: isize,
    rows: isize,
    left: isize,
    right: isize,
    top: isize,
    bottom: isize,
    anchor_y: isize,
    scroll_y: f32,
    pulse_progress: f32,
    pulse_intensity: f32,
    cursor: Rect,
    band_cursor: Rect,
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq)]
struct Run {
    start: usize,
    count: usize,
    source: Source,
    clip: u32,
    kind: u32,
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
#[derive(Default)]
pub struct Plan {
    runs: [Run; 26],
    run_count: usize,
    segments: usize,
    quads: usize,
    grid_starts: Layers,
    band_starts: Layers,
    full: Clip,
    grid: Clip,
    band: Clip,
    cursor: Rect,
    band_cursor: Rect,
    pulse: bool,
    valid: bool,
}

const FULL: u32 = 0;
const GRID: u32 = 1;
const BAND: u32 = 2;

impl Plan {
    fn append(&mut self, source: Source, count: usize, clip: u32) -> Option<usize> {
        let start = self.quads;
        if count == 0 {
            return Some(start);
        }
        let segments = match source {
            Source::ImagesBelow | Source::ImagesAbove => count,
            _ => 1,
        };
        self.segments = self.segments.checked_add(segments)?;
        self.quads = start.checked_add(count)?;
        // The encoder accepts 65536 segments. Leave room for the host's
        // 50% buffer growth when converting instances to byte lengths.
        if self.segments > 65536 || self.quads > isize::MAX as usize / 96 {
            return None;
        }
        let kind = match source {
            Source::Selection => 1,
            Source::Overlay => 2,
            _ => 0,
        };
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

    // Reserve even zero-length direct ranges at their logical position.
    // The host copies Swift quads into the gaps around these three ranges.
    fn layers(&mut self, c: Counts, clip: u32) -> Option<Layers> {
        use Source::*;
        self.append(Backgrounds, c.host.backgrounds, clip)?;
        let backgrounds = self.append(Direct, c.direct.backgrounds, clip)?;
        self.append(Selection, c.selection, clip)?;
        self.append(CursorUnder, c.cursor_under, clip)?;
        self.append(ImagesBelow, c.below, clip)?;
        self.append(Glyphs, c.host.glyphs, clip)?;
        let glyphs = self.append(Direct, c.direct.glyphs, clip)?;
        self.append(Decorations, c.host.decorations, clip)?;
        let decorations = self.append(Direct, c.direct.decorations, clip)?;
        self.append(ImagesAbove, c.above, clip)?;
        self.append(CursorOver, c.cursor_over, clip)?;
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
    fn plan(self) -> Option<Plan> {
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
        let mut p = Plan {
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
                && (self.grid.selection > 0 || self.band.selection > 0),
            ..Plan::default()
        };
        p.append(Source::Padding, self.padding, FULL)?;
        p.grid_starts = p.layers(self.grid, GRID)?;
        p.band_starts = p.layers(
            if has_band {
                self.band
            } else {
                Counts::default()
            },
            BAND,
        )?;
        p.append(Source::BlockBackgrounds, self.block_backgrounds, GRID)?;
        p.append(Source::BlockGlyphs, self.block_glyphs, GRID)?;
        p.append(Source::Overlay, self.overlay, FULL)?;
        p.valid = true;
        Some(p)
    }
}

#[unsafe(export_name = "thurm_plan_frame")]
pub extern "C" fn frame(input: Input) -> Plan {
    input.plan().unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grid_then_band_then_commands_then_overlay() {
        use Source::*;
        let all = Layers {
            backgrounds: 1,
            glyphs: 1,
            decorations: 1,
        };
        let layers = Counts {
            host: all,
            direct: all,
            selection: 1,
            cursor_under: 1,
            cursor_over: 1,
            below: 3,
            above: 2,
        };
        let p = frame(Input {
            padding: 1,
            grid: layers,
            band: layers,
            right: 1,
            bottom: 1,
            block_backgrounds: 1,
            block_glyphs: 1,
            overlay: 2,
            pulse_progress: 0.2,
            pulse_intensity: 1.,
            ..Input::default()
        });
        assert!(p.valid && p.pulse);
        assert_eq!((p.run_count, p.segments, p.quads), (26, 32, 33));
        assert_eq!(
            p.runs[0],
            Run {
                start: 0,
                count: 1,
                source: Padding,
                clip: FULL,
                kind: 0
            }
        );
        assert_eq!(
            p.grid_starts,
            Layers {
                backgrounds: 2,
                glyphs: 9,
                decorations: 11
            }
        );
        assert_eq!(
            p.band_starts,
            Layers {
                backgrounds: 16,
                glyphs: 23,
                decorations: 25
            }
        );
        let layers = [
            Backgrounds,
            Direct,
            Selection,
            CursorUnder,
            ImagesBelow,
            Glyphs,
            Direct,
            Decorations,
            Direct,
            ImagesAbove,
            CursorOver,
        ];
        for (i, source) in layers.into_iter().enumerate() {
            for (first, clip) in [(1, GRID), (12, BAND)] {
                let r = p.runs[first + i];
                assert_eq!(
                    (r.source, r.clip, r.kind),
                    (source, clip, u32::from(source == Selection))
                );
            }
        }
        assert_eq!(p.runs[23].source, BlockBackgrounds);
        assert_eq!(p.runs[24].source, BlockGlyphs);
        assert_eq!(
            p.runs[25],
            Run {
                start: 31,
                count: 2,
                source: Overlay,
                clip: FULL,
                kind: 2
            }
        );
        for pair in p.runs.windows(2) {
            assert_eq!(pair[0].start + pair[0].count, pair[1].start);
        }
    }

    #[test]
    fn sparse_layers_reserve_empty_ranges_before_overlays() {
        let p = frame(Input {
            padding: 2,
            grid: Counts {
                selection: 3,
                direct: Layers {
                    glyphs: 8,
                    ..Layers::default()
                },
                ..Counts::default()
            },
            overlay: 1,
            ..Input::default()
        });
        assert!(p.valid);
        assert_eq!(
            p.grid_starts,
            Layers {
                backgrounds: 2,
                glyphs: 5,
                decorations: 13
            }
        );
        assert_eq!(
            p.band_starts,
            Layers {
                backgrounds: 13,
                glyphs: 13,
                decorations: 13
            }
        );
        assert_eq!((p.run_count, p.segments, p.quads), (4, 4, 14));
        assert!(!p.pulse);
        let blank = frame(Input::default());
        assert!(blank.valid);
        assert_eq!((blank.run_count, blank.quads), (0, 0));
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
                padding: usize::MAX,
                ..Input::default()
            })
            .valid
        );
        assert!(
            !frame(Input {
                grid: Counts {
                    above: 65537,
                    ..Counts::default()
                },
                ..Input::default()
            })
            .valid
        );
        let p = frame(Input {
            padding: 1,
            grid: Counts {
                below: usize::MAX,
                ..Counts::default()
            },
            ..Input::default()
        });
        assert!(!p.valid);
        assert_eq!(p.run_count, 0);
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
