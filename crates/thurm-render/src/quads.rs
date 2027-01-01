//! Build the three ordered batches consumed by the terminal Metal pass.
mod colors;
mod echo;
mod ffi;
mod grid;
mod labels;
mod padding;
mod selection;

use crate::{
    atlas::{CellBox, GlyphCache, GlyphEntry},
    box_drawing,
    shaping::{self, RowCache},
};
use colors::{Colors, rgba};
use objc2_core_foundation::{CFRetained, Type};
use objc2_core_text::CTFont;
use std::collections::HashMap;

const UNDERLINE: u16 = 1 << 2;
const DOUBLE: u16 = 1 << 3;
const CURL: u16 = 1 << 4;
const DOTTED: u16 = 1 << 5;
const DASHED: u16 = 1 << 6;
const STRIKE: u16 = 1 << 7;
const WIDE: u16 = 1 << 8;
const SPACER: u16 = 1 << 9;
const HIDDEN: u16 = 1 << 10;
const SELECTED: u16 = 1 << 11;
const SEARCH_MATCH: u16 = 1 << 12;
const DEFAULT_BG: u16 = 1 << 13;
const DIM: u16 = 1 << 14;
const SEARCH_FOCUS: u16 = 1 << 15;
const NO_COLOR: u32 = 0xff00_0000;
const INVERTIBLE: u32 = 1 << 8;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Cell {
    ch: u32,
    fg: u32,
    bg: u32,
    ul: u32,
    flags: u16,
    link: u16,
}
impl Cell {
    fn is_selected(&self) -> bool {
        self.has(SELECTED) && !self.has(SEARCH_MATCH | SEARCH_FOCUS)
    }

    fn has(&self, flags: u16) -> bool {
        self.flags & flags != 0
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default, PartialEq)]
struct Params {
    width: u16,
    height: u16,
    baseline: u16,
    thickness: u16,
    underline: i32,
    strike: i32,
    x: f32,
    y: f32,
    cursor: i32,
    hover_start: i32,
    hover_end: i32,
    hover_link: u16,
    foreground: u32,
    background: u32,
    selected_fg: u32,
    cursor_text: u32,
    contrast: f64,
    blend: bool,
    map_text: bool,
    p3: bool,
}

#[repr(C, align(16))]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Quad {
    rect: [f32; 4],
    uv: [f32; 4],
    color: [f32; 4],
    kind: u32,
    pad0: u32,
    pad1: u32,
    pad2: u32,
}
const _: () = assert!(size_of::<Quad>() == 64 && size_of::<Cell>() == 20);

impl Quad {
    fn glyph(entry: GlyphEntry, x: f32, baseline: f32, color: [f32; 4]) -> Self {
        Self {
            rect: [
                (x + entry.left).round(),
                (baseline - entry.top).round(),
                entry.w,
                entry.h,
            ],
            uv: [entry.x, entry.y, entry.x + entry.w, entry.y + entry.h],
            color: if entry.color {
                [1., 1., 1., color[3]]
            } else {
                color
            },
            kind: if entry.color { 2 } else { 1 },
            ..Self::default()
        }
    }
}

struct Atlas {
    cache: GlyphCache,
    // Each retained face pins its address. Never recycle an ID after dropping
    // fallback fonts: the corresponding glyphs can still be in either texture.
    fonts: HashMap<*const CTFont, (CFRetained<CTFont>, usize)>,
    next_id: usize,
}
impl Atlas {
    fn lookup(
        &mut self,
        font: &CTFont,
        glyph: u16,
        color: bool,
        span: u8,
        cell: Option<CellBox>,
    ) -> Option<GlyphEntry> {
        let id = self.font_id(font)?;
        self.cache.lookup(id, font, glyph, color, span, cell)
    }

    fn font_id(&mut self, font: &CTFont) -> Option<usize> {
        let key = std::ptr::from_ref(font);
        if let Some((_, id)) = self.fonts.get(&key) {
            return Some(*id);
        }
        if self.fonts.len() >= 1024 {
            self.fonts.clear();
        }
        self.next_id = self.next_id.checked_add(1)?;
        self.fonts.insert(key, (font.retain(), self.next_id));
        Some(self.next_id)
    }
}

struct Rows {
    shaper: RowCache,
    atlas: Atlas,
    batch: Batch,
    identity: std::rc::Rc<()>,
}

#[derive(Default)]
struct Batch {
    backgrounds: Vec<Quad>,
    glyphs: Vec<Quad>,
    decorations: Vec<Quad>,
    has_link: bool,
    has_selection: bool,
    retry: bool,
}

impl Batch {
    fn build(
        &mut self,
        shaper: &mut RowCache,
        atlas: &mut Atlas,
        p: &Params,
        cells: &[Cell],
        input: &[shaping::Cell<'_>],
        palette: &[u32],
    ) -> Result<(), shaping::ShapeError> {
        let shaped = shaper.shape(input)?;
        let colors = Colors::new(p, palette);
        self.backgrounds.clear();
        self.glyphs.clear();
        self.decorations.clear();
        self.has_link = false;
        self.has_selection = false;
        self.retry = false;
        self.backgrounds(cells, &colors);
        let fit = CellBox {
            width: p.width,
            height: p.height,
            baseline: p.baseline,
        };
        // The shaped row retains each face throughout the loop. Resolve
        // its atlas ID once per contiguous run, including fallback runs.
        let mut last_font = std::ptr::null();
        let mut font_id = 0;
        for g in shaped {
            let Some(c) = cells.get(g.col) else { continue };
            if c.has(HIDDEN) {
                continue;
            }
            let font = std::ptr::from_ref(&*g.font);
            if font != last_font {
                let Some(id) = atlas.font_id(&g.font) else {
                    self.retry = true;
                    continue;
                };
                last_font = font;
                font_id = id;
            }
            let Some(e) = atlas
                .cache
                .lookup(font_id, &g.font, g.glyph, g.color, g.span, Some(fit))
            else {
                self.retry = true;
                continue;
            };
            if e.w <= 0. || e.h <= 0. {
                continue;
            }
            let x = p.x + g.col as f32 * p.width as f32 + g.x.round();
            let y = p.y + p.baseline as f32 - g.y.round();
            let color = if e.color {
                [1.; 4]
            } else {
                rgba(colors.foreground(c))
            };
            self.glyphs.push(Quad::glyph(e, x, y, color));
        }
        for (col, (c, s)) in cells.iter().zip(input).enumerate() {
            self.decorate(c, col as i32, s.cluster.is_some(), &colors);
        }
        Ok(())
    }

    fn backgrounds(&mut self, cells: &[Cell], colors: &Colors<'_>) {
        let p = colors.p;
        let w = p.width as f32;
        let mut run = None;
        for col in 0..=cells.len() {
            let color = cells.get(col).and_then(|c| {
                self.has_selection |= c.is_selected();
                colors.background(c)
            });
            if let Some((start, bg)) = run {
                if Some(bg) == color {
                    continue;
                }
                self.backgrounds.push(Quad {
                    rect: [
                        p.x + start as f32 * w,
                        p.y,
                        (col - start) as f32 * w,
                        p.height as f32,
                    ],
                    color: rgba(bg),
                    ..Quad::default()
                });
            }
            run = color.map(|bg| (col, bg));
        }
    }

    fn decorate(&mut self, c: &Cell, col: i32, cluster: bool, colors: &Colors<'_>) {
        if c.has(SPACER) {
            return;
        }
        self.has_link |= c.link != 0;
        let p = colors.p;
        let procedural = !c.has(HIDDEN) && !cluster && box_drawing::is_procedural(c.ch);
        let hover = (p.hover_link != 0 && c.link == p.hover_link)
            || (p.hover_start..=p.hover_end).contains(&col);
        let underline = hover || c.has(UNDERLINE | CURL | DOUBLE | DOTTED | DASHED);
        if !procedural && !underline && !c.has(STRIKE) {
            return;
        }
        let fg = if p.cursor == col {
            if p.cursor_text & NO_COLOR != 0 {
                p.background
            } else {
                p.cursor_text
            }
        } else {
            colors.foreground(c)
        };
        let cw = p.width as f32;
        let x = p.x + col as f32 * cw;
        if procedural {
            for b in box_drawing::rects(c.ch, p.width, p.height, p.thickness) {
                let mut color = rgba(fg);
                color[3] = b.alpha;
                self.glyphs.push(Quad {
                    rect: [x + b.x as f32, p.y + b.y as f32, b.w as f32, b.h as f32],
                    uv: b.arc.unwrap_or_default(),
                    color,
                    kind: if b.arc.is_some() { 7 } else { 0 },
                    pad0: INVERTIBLE,
                    ..Quad::default()
                });
            }
        }
        let width = if c.has(WIDE) { cw * 2. } else { cw };
        let t = p.thickness as f32;
        let baseline = p.y + p.baseline as f32;
        if underline {
            let bottom = p.y + p.height as f32;
            let y = (baseline + p.underline as f32).min(bottom - t);
            let implicit = c.ul & NO_COLOR != 0;
            let mut q = Quad {
                rect: [x, y, width, t],
                color: rgba(if implicit { fg } else { c.ul }),
                pad0: if implicit { INVERTIBLE } else { 0 },
                ..Quad::default()
            };
            if c.has(CURL) {
                let h = (3. * t).max((p.height as f32 * 0.2).min(5. * t));
                q.rect = [x, (y - h / 2. + t / 2.).min(bottom - h), width, h];
                q.kind = 3;
                q.uv = [t, cw, x, 0.];
            } else if c.has(DOUBLE) {
                let second = (y + t * 2.).min(bottom - t);
                self.decorations.push(Quad {
                    rect: [x, p.y.max(second - 2. * t), width, t],
                    ..q
                });
                q.rect[1] = second;
            } else if c.has(DOTTED | DASHED) {
                q.kind = if c.has(DOTTED) { 5 } else { 6 };
                q.uv = [
                    t,
                    if c.has(DOTTED) {
                        0.
                    } else {
                        (cw * 0.4).max(2.)
                    },
                    x,
                    0.,
                ];
            }
            self.decorations.push(q);
        }
        if c.has(STRIKE) {
            self.decorations.push(Quad {
                rect: [x, (baseline - p.strike as f32 - t / 2.).round(), width, t],
                color: rgba(fg),
                pad0: INVERTIBLE,
                ..Quad::default()
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "macos")]
    #[test]
    fn contiguous_glyphs_and_returning_fonts_share_only_their_own_ids() {
        use objc2_core_foundation::CFString;
        use objc2_metal::MTLCreateSystemDefaultDevice;
        let Some(device) = MTLCreateSystemDefaultDevice() else {
            eprintln!("Metal unavailable");
            return;
        };
        // SAFETY: The names are live and null selects the identity transform.
        let face =
            |name| unsafe { CTFont::with_name(&CFString::from_str(name), 15., std::ptr::null()) };
        let regular = face("Menlo-Regular");
        let bold = face("Menlo-Bold");
        let mut rows = Rows {
            shaper: RowCache::new([&regular, &bold, &regular, &bold]),
            atlas: Atlas {
                cache: GlyphCache::new(&device, None).unwrap(),
                fonts: HashMap::new(),
                next_id: 0,
            },
            batch: Batch::default(),
            identity: Default::default(),
        };
        let cells = [0, 0, 1, 1, 0].map(|flags| Cell {
            ch: 'M' as u32,
            flags,
            ..Cell::default()
        });
        let input: Vec<_> = cells
            .iter()
            .map(|c| shaping::Cell {
                ch: c.ch,
                flags: c.flags,
                cluster: None,
            })
            .collect();
        rows.batch
            .build(
                &mut rows.shaper,
                &mut rows.atlas,
                &metrics(),
                &cells,
                &input,
                &[],
            )
            .unwrap();
        let glyphs = &rows.batch.glyphs;
        assert_eq!(glyphs.len(), 5);
        assert_eq!(glyphs[0].uv, glyphs[1].uv);
        assert_ne!(glyphs[1].uv, glyphs[2].uv);
        assert_eq!(glyphs[2].uv, glyphs[3].uv);
        assert_eq!(glyphs[0].uv, glyphs[4].uv);
        let old_id = rows.atlas.font_id(&regular).unwrap();
        rows.atlas.fonts.clear();
        assert!(rows.atlas.font_id(&regular).unwrap() > old_id);
    }

    fn metrics() -> Params {
        Params {
            width: 10,
            height: 20,
            baseline: 15,
            thickness: 2,
            underline: 1,
            strike: 5,
            x: 1.,
            y: 2.,
            cursor: -1,
            hover_start: -1,
            hover_end: -1,
            selected_fg: 0x123456,
            ..Params::default()
        }
    }

    #[test]
    fn backgrounds_merge_under_selection_and_search_wins() {
        let p = metrics();
        let colors = Colors::new(&p, &[]);
        let cell = |flags| Cell {
            bg: 0x101010,
            flags,
            ..Cell::default()
        };
        let mut batch = Batch::default();
        let cells = [
            cell(0),
            cell(SELECTED),
            cell(DEFAULT_BG),
            cell(SELECTED | SEARCH_MATCH | SEARCH_FOCUS),
        ];
        batch.backgrounds(&cells, &colors);
        assert!(batch.has_selection);
        assert_eq!(batch.backgrounds.len(), 2);
        assert_eq!(batch.backgrounds[0].rect, [1., 2., 20., 20.]);
        assert_eq!(batch.backgrounds[1].color, rgba(0xf0883e));
        assert_eq!(colors.foreground(&cells[1]), p.selected_fg);
        assert_eq!(colors.foreground(&cells[3]), 0x1b1b1b);
        let mut search = Batch::default();
        search.backgrounds(&cells[3..], &colors);
        assert!(!search.has_selection);
    }

    #[test]
    fn cursor_recolors_shapes_and_implicit_lines_only() {
        let p = Params {
            cursor: 2,
            cursor_text: NO_COLOR,
            background: 0xcafe00,
            ..metrics()
        };
        let colors = Colors::new(&p, &[]);
        let mut batch = Batch::default();
        let mut c = Cell {
            ch: '█' as u32,
            flags: DOUBLE | STRIKE | WIDE,
            ul: 0xaabbcc,
            link: 1,
            ..Cell::default()
        };
        batch.decorate(&c, 2, false, &colors);
        assert!(batch.has_link);
        assert_eq!(batch.glyphs.len(), 1);
        assert_eq!(batch.glyphs[0].color, rgba(p.background));
        assert_eq!(batch.glyphs[0].pad0, INVERTIBLE);
        assert_eq!(batch.decorations.len(), 3);
        assert_eq!(batch.decorations[0].rect, [21., 16., 20., 2.]);
        assert_eq!(batch.decorations[1].rect, [21., 20., 20., 2.]);
        assert_eq!(batch.decorations[0].color, rgba(c.ul));
        assert_eq!(batch.decorations[1].pad0, 0);
        assert_eq!(batch.decorations[2].color, rgba(p.background));
        c.flags = HIDDEN;
        batch.decorate(&c, 2, false, &colors);
        assert_eq!(batch.glyphs.len(), 1);
    }

    #[test]
    fn decoration_precedence_and_spacers() {
        let p = Params {
            hover_link: 42,
            ..metrics()
        };
        let colors = Colors::new(&p, &[]);
        let mut b = Batch::default();
        for flags in [
            SPACER | UNDERLINE,
            CURL | DOUBLE,
            DOTTED | DASHED,
            DASHED,
            0,
        ] {
            let cell = Cell {
                flags,
                ul: NO_COLOR,
                link: 42,
                ..Cell::default()
            };
            b.decorate(&cell, 0, false, &colors);
        }
        assert_eq!(
            b.decorations.iter().map(|q| q.kind).collect::<Vec<_>>(),
            [3, 5, 6, 0]
        );
        assert_eq!(b.decorations[0].uv, [2., 10., 1., 0.]);
        assert_eq!(b.decorations[2].uv, [2., 4., 1., 0.]);
        assert!(b.decorations.iter().all(|q| q.pad0 == INVERTIBLE));
    }

    #[test]
    fn palette_contrast_and_tints() {
        for p3 in [false, true] {
            let p = Params {
                map_text: true,
                blend: true,
                background: 0x101010,
                p3,
                ..metrics()
            };
            let c = Cell {
                ch: 'x' as u32,
                fg: 0xff0001,
                bg: 0x202020,
                ..Cell::default()
            };
            let colors = Colors::new(&p, &[0xff0000, 0x00ff00]);
            assert_eq!(colors.foreground(&c), 0xff0000);
            assert_eq!(colors.background(&c), Some(0x2e2e2e));
            let p = Params { contrast: 21., ..p };
            assert_eq!(Colors::new(&p, &[]).foreground(&c), 0xffffff);
        }
    }
}
