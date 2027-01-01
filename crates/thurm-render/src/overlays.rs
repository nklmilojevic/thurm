//! Fixed-size batches of solid rectangles for the cursor and screen overlays.
//! All FFI inputs and outputs are passed by value.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Rect {
    fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Band {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
    pub offset_y: f32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Cursor {
    pub cell_w: f32,
    pub cell_h: f32,
    pub pad_x: f32,
    pub pad_y: f32,
    pub scroll_y: f32,
    pub anchor_y: f32,
    pub thickness: f32,
    pub col: i32,
    pub row: i32,
    pub band: Band,
    pub override_rect: Rect,
    pub shape: u8,
    pub wide: bool,
}

const BLOCK: u8 = 0;
const UNDERLINE: u8 = 1;
const BEAM: u8 = 2;
const HIDDEN: u8 = 4;

#[repr(C)]
#[derive(Default)]
pub struct CursorBatch {
    pub rects: [Rect; 20],
    pub active: Rect,
    pub band_active: Rect,
    pub band_mask: u32,
    pub count: u8,
    pub under: bool,
}

impl CursorBatch {
    fn push(&mut self, rect: Rect, in_band: bool) {
        self.rects[self.count as usize] = rect;
        if in_band {
            self.band_mask |= 1 << self.count
        }
        self.count += 1;
    }

    // An animated cursor can straddle the moving band's clip. The four
    // disjoint outside strips preserve Swift's top, bottom, left, right order.
    fn split(&mut self, rect: Rect, [left, top, right, bottom]: [f32; 4]) {
        let Rect { x, y, w, h } = rect;
        let (end_x, end_y) = (x + w, y + h);
        if end_x <= x || end_y <= y {
            return;
        }
        let (x0, y0) = (x.max(left), y.max(top));
        let (x1, y1) = (end_x.min(right), end_y.min(bottom));
        if x1 <= x0 || y1 <= y0 {
            self.push(rect, false);
            return;
        }
        self.push(Rect::new(x0, y0, x1 - x0, y1 - y0), true);
        if y < y0 {
            self.push(Rect::new(x, y, end_x - x, y0 - y), false)
        }
        if y1 < end_y {
            self.push(Rect::new(x, y1, end_x - x, end_y - y1), false)
        }
        if x < x0 {
            self.push(Rect::new(x, y0, x0 - x, y1 - y0), false)
        }
        if x1 < end_x {
            self.push(Rect::new(x1, y0, end_x - x1, y1 - y0), false)
        }
    }
}

#[unsafe(export_name = "thurm_cursor_overlays")]
pub extern "C" fn cursor(c: Cursor) -> CursorBatch {
    let mut out = CursorBatch::default();
    if c.shape == HIDDEN {
        return out;
    }
    let b = c.band;
    let in_band = (b.left..b.right).contains(&c.col) && (b.top..b.bottom).contains(&c.row);
    let col_x = |col: i32| c.pad_x + col as f32 * c.cell_w;
    let row_y = |row: i32| c.pad_y + row as f32 * c.cell_h;
    let x = col_x(c.col);
    let y = row_y(c.row) + c.scroll_y + c.anchor_y + if in_band { b.offset_y } else { 0. };
    let w = if c.wide { c.cell_w * 2. } else { c.cell_w };
    let h = c.cell_h;
    let t = c.thickness.max(1.);
    let o = c.override_rect;
    let animated = o.w > 0. && o.h > 0. && [o.x, o.y, o.w, o.h].into_iter().all(f32::is_finite);
    let rect = if animated {
        o
    } else {
        match c.shape {
            BEAM => Rect::new(x, y, t, h),
            UNDERLINE => Rect::new(x, y + h - t, w, t),
            _ => Rect::new(x, y, w, h),
        }
    };
    let mut emit = |r| {
        if animated && b.left < b.right && b.top < b.bottom {
            out.split(
                r,
                [
                    col_x(b.left),
                    row_y(b.top) + c.anchor_y,
                    col_x(b.right),
                    row_y(b.bottom) + c.anchor_y,
                ],
            );
        } else {
            out.push(r, in_band)
        }
    };
    match c.shape {
        BLOCK => {
            emit(rect);
            out.under = true;
            // For block cursors the inside rectangle is always first. The
            // non-band pass uses the whole cursor for glyph recoloring and
            // its scissor excludes the band's pixels.
            let has_inside = out.band_mask != 0;
            if has_inside {
                out.band_active = out.rects[0]
            }
            if out.count > u8::from(has_inside) {
                out.active = rect
            }
        }
        UNDERLINE | BEAM => emit(rect),
        _ => {
            let Rect { x, y, w, h } = rect;
            let stroke = (t / 2.).round().max(1.);
            let s = if animated {
                stroke.min(w.min(h) * 0.5)
            } else {
                stroke
            };
            emit(Rect::new(x, y, w, s));
            emit(Rect::new(x, y + h - s, w, s));
            emit(Rect::new(x, y, s, h));
            emit(Rect::new(x + w - s, y, s, h));
        }
    }
    out
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Color {
    pub r: f32,
    pub g: f32,
    pub b: f32,
    pub a: f32,
}

impl Color {
    fn fill(rgb: u32, alpha: f32, gain: f32) -> Self {
        let channel = |shift: u32| ((rgb >> shift) & 255) as f32 / 255. * gain;
        Self {
            r: channel(16),
            g: channel(8),
            b: channel(0),
            a: alpha,
        }
    }
}

#[repr(C)]
pub struct ScreenBatch {
    pub rect: Rect,
    pub dim: Color,
    pub flash: Color,
}

#[unsafe(export_name = "thurm_screen_overlays")]
pub extern "C" fn screen(
    width: f32,
    height: f32,
    bg: u32,
    fg: u32,
    dim: f32,
    dim_fill: f32,
    flash: f32,
) -> ScreenBatch {
    ScreenBatch {
        rect: Rect::new(0., 0., width, height),
        dim: if dim > 0.001 {
            Color::fill(bg, dim, dim_fill)
        } else {
            Color::default()
        },
        flash: if flash > 0.001 {
            Color::fill(fg, 0.22 * flash, 1.)
        } else {
            Color::default()
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grid() -> Cursor {
        Cursor {
            cell_w: 10.,
            cell_h: 20.,
            pad_x: 3.,
            pad_y: 5.,
            scroll_y: 2.5,
            anchor_y: 1.,
            row: 1,
            col: 2,
            thickness: 3.,
            wide: true,
            band: Band {
                left: 2,
                top: 1,
                right: 3,
                bottom: 2,
                offset_y: -4.,
            },
            ..Cursor::default()
        }
    }

    #[test]
    fn usual_position_tracks_the_scrolling_cell_including_wide_blocks() {
        let c = grid();
        let block = cursor(c);
        assert_eq!((block.count, block.band_mask, block.under), (1, 1, true));
        assert_eq!(block.rects[0], Rect::new(23., 24.5, 20., 20.));
        assert_eq!(block.band_active, block.rects[0]);
        assert_eq!(block.active, Rect::default());

        let outside = cursor(Cursor { col: 3, ..c });
        assert_eq!(outside.active, Rect::new(33., 28.5, 20., 20.));
        assert_eq!(outside.band_active, Rect::default());
        assert_eq!(outside.band_mask, 0);
        assert_eq!(cursor(Cursor { shape: HIDDEN, ..c }).count, 0);
    }

    #[test]
    fn single_strokes_cover_the_cell_or_use_the_override_verbatim() {
        for (shape, expected) in [
            (BEAM, Rect::new(23., 24.5, 3., 20.)),
            (UNDERLINE, Rect::new(23., 41.5, 20., 3.)),
        ] {
            let c = Cursor { shape, ..grid() };
            let solid = cursor(c);
            assert_eq!(solid.rects[0], expected);
            assert!(!solid.under);
            assert_eq!(
                (solid.active, solid.band_active),
                (Rect::default(), Rect::default())
            );
            let override_rect = Rect::new(1., 1., 8., 7.);
            let animated = cursor(Cursor { override_rect, ..c });
            assert_eq!((animated.count, animated.band_mask), (1, 0));
            assert_eq!(animated.rects[0], override_rect);
        }
        let beam = cursor(Cursor {
            shape: BEAM,
            thickness: 0.,
            override_rect: Rect::new(f32::NAN, 0., 1., 1.),
            ..grid()
        });
        assert_eq!(beam.rects[0].w, 1.);
    }

    #[test]
    fn animated_block_clips_to_stationary_band_and_sets_both_active_rects() {
        let override_rect = Rect::new(21., 25., 16., 26.);
        let out = cursor(Cursor {
            override_rect,
            ..grid()
        });
        assert_eq!((out.count, out.band_mask, out.under), (5, 1, true));
        assert_eq!(out.active, override_rect);
        assert_eq!(out.band_active, Rect::new(23., 26., 10., 20.));
        assert_eq!(
            &out.rects[..5],
            &[
                out.band_active,
                Rect::new(21., 25., 16., 1.),
                Rect::new(21., 46., 16., 5.),
                Rect::new(21., 26., 2., 20.),
                Rect::new(33., 26., 4., 20.)
            ]
        );
        let inside = cursor(Cursor {
            override_rect: out.band_active,
            col: 0,
            ..grid()
        });
        assert_eq!((inside.count, inside.band_mask), (1, 1));
        assert_eq!(inside.active, Rect::default());
        assert_eq!(inside.band_active, out.band_active);
    }

    #[test]
    fn hollow_strokes_round_and_shrink_to_half_the_override() {
        let hollow = cursor(Cursor { shape: 3, ..grid() });
        assert_eq!(
            (hollow.count, hollow.band_mask, hollow.under),
            (4, 15, false)
        );
        assert_eq!(hollow.rects[0].h, 2.);
        let small = cursor(Cursor {
            shape: 3,
            override_rect: Rect::new(1., 2., 1., 4.),
            ..grid()
        });
        assert_eq!(
            &small.rects[..4],
            &[
                Rect::new(1., 2., 1., 0.5),
                Rect::new(1., 5.5, 1., 0.5),
                Rect::new(1., 2., 0.5, 4.),
                Rect::new(1.5, 2., 0.5, 4.)
            ]
        );
        let split = cursor(Cursor {
            shape: 3,
            override_rect: Rect::new(22., 25., 12., 22.),
            ..grid()
        });
        assert_eq!(split.count, 16);
        assert_eq!(split.band_mask, 0x1111);
        assert_eq!(
            (split.active, split.band_active),
            (Rect::default(), Rect::default())
        );
    }

    #[test]
    fn dim_scales_only_rgb_and_flash_scales_only_alpha() {
        let off = screen(80., 24., 0xffffff, 0xffffff, 0.001, 1., 0.001);
        assert_eq!((off.dim, off.flash), (Color::default(), Color::default()));
        let on = screen(80., 24., 0xff8000, 0x0080ff, 0.4, 0.5, 0.5);
        assert_eq!(on.rect, Rect::new(0., 0., 80., 24.));
        assert_eq!(
            on.dim,
            Color {
                r: 0.5,
                g: 64. / 255.,
                b: 0.,
                a: 0.4
            }
        );
        assert_eq!(
            on.flash,
            Color {
                r: 0.,
                g: 128. / 255.,
                b: 1.,
                a: 0.11
            }
        );
    }
}
