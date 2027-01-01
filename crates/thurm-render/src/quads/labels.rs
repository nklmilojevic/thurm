//! Command labels are formatted by the host. Shape one cell per Unicode
//! scalar using the grid's fonts and the same atlas as ordinary row glyphs.
use super::{CellBox, DEFAULT_BG, Quad, Rows, shaping};
use std::{slice, str};

const MAX_BYTES: usize = 256;

#[repr(C)]
#[derive(Clone, Copy)]
struct Style {
    x: f32,
    baseline_y: f32,
    color: [f32; 4],
    width: u16,
    height: u16,
    baseline: u16,
}

#[repr(C)]
struct Slice {
    data: *const Quad,
    count: usize,
}

#[repr(C)]
struct Label {
    quads: Slice,
    retry: bool,
}

impl Label {
    fn new(glyphs: &[Quad], retry: bool) -> Self {
        Self {
            quads: Slice {
                data: glyphs.as_ptr(),
                count: glyphs.len(),
            },
            retry,
        }
    }
}

fn build(rows: &mut Rows, text: &str, style: Style) -> Label {
    let mut cells = [shaping::Cell {
        ch: 0,
        flags: DEFAULT_BG,
        cluster: None,
    }; MAX_BYTES];
    let mut count = 0;
    for scalar in text.chars() {
        cells[count].ch = scalar as u32;
        count += 1;
    }
    let Ok(shaped) = rows.shaper.shape(&cells[..count]) else {
        return Label::new(&[], true);
    };
    let out = &mut rows.batch.glyphs;
    out.clear();
    if out.try_reserve(shaped.len()).is_err() {
        return Label::new(&[], true);
    }
    let fit = CellBox {
        width: style.width,
        height: style.height,
        baseline: style.baseline,
    };
    let mut retry = false;
    for g in shaped {
        if g.col >= count {
            continue;
        }
        let Some(entry) = rows
            .atlas
            .lookup(&g.font, g.glyph, g.color, g.span, Some(fit))
        else {
            retry = true;
            continue;
        };
        if entry.w > 0. && entry.h > 0. {
            let x = style.x + g.col as f32 * style.width as f32 + g.x.round();
            let y = style.baseline_y - g.y.round();
            out.push(Quad::glyph(entry, x, y, style.color));
        }
    }
    Label::new(out, retry)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn thurm_label_quads(
    cache: *mut Rows,
    text: *const u8,
    len: usize,
    style: Style,
) -> Label {
    // SAFETY: The host exclusively borrows its live row handle for this call.
    let Some(rows) = (unsafe { cache.as_mut() }) else {
        return Label::new(&[], false);
    };
    if text.is_null() || len == 0 || len > MAX_BYTES || style.width == 0 || style.height == 0 {
        return Label::new(&[], false);
    }
    // SAFETY: Swift lends len initialized bytes, disjoint from the row cache.
    let bytes = unsafe { slice::from_raw_parts(text, len) };
    match str::from_utf8(bytes) {
        Ok(text) => build(rows, text, style),
        Err(_) => Label::new(&[], false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::atlas::GlyphEntry;

    #[test]
    fn labels_snap_to_pixels_and_only_tint_gray_glyphs() {
        let entry = GlyphEntry {
            x: 3.,
            y: 5.,
            w: 6.,
            h: 10.,
            left: -1.,
            top: 8.,
            color: false,
        };
        let tint = [0.1, 0.2, 0.3, 0.75];
        let gray = Quad::glyph(entry, 10.5, 11.75, tint);
        assert_eq!(gray.rect, [10., 4., 6., 10.]);
        assert_eq!(gray.uv, [3., 5., 9., 15.]);
        assert_eq!((gray.kind, gray.color), (1, tint));
        let color = Quad::glyph(
            GlyphEntry {
                color: true,
                ..entry
            },
            10.5,
            11.75,
            tint,
        );
        assert_eq!((color.kind, color.color), (2, [1., 1., 1., 0.75]));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn labels_share_grid_atlas_and_retry_transient_failures() {
        use super::super::{Atlas, Batch, Cell, GlyphCache, Params, RowCache};
        use objc2_core_foundation::CFString;
        use objc2_core_text::CTFont;
        use objc2_metal::MTLCreateSystemDefaultDevice;
        let Some(device) = MTLCreateSystemDefaultDevice() else {
            eprintln!("Metal unavailable");
            return;
        };
        // SAFETY: A borrowed font name and the default transform.
        let font = unsafe {
            CTFont::with_name(&CFString::from_str("Menlo-Regular"), 18., std::ptr::null())
        };
        let mut rows = Rows {
            shaper: RowCache::new([&font; 4]),
            atlas: Atlas {
                cache: GlyphCache::new(&device, None).unwrap(),
                fonts: Default::default(),
                next_id: usize::MAX,
            },
            batch: Batch::default(),
            identity: Default::default(),
        };
        let style = Style {
            x: 3.5,
            baseline_y: 25.,
            color: [1., 0., 0., 0.82],
            width: 11,
            height: 22,
            baseline: 17,
        };
        let render = |rows: &mut Rows, bytes: &[u8]| {
            // SAFETY: Live exclusive cache and a borrowed byte slice. Each
            // result is consumed before the next cache mutation.
            unsafe { thurm_label_quads(rows, bytes.as_ptr(), bytes.len(), style) }
        };
        assert!(render(&mut rows, b"A").retry);
        rows.atlas.next_id = 0;
        let result = render(&mut rows, b"A A");
        assert!(!result.retry);
        assert_eq!(result.quads.count, 2);
        let first = rows.batch.glyphs[0];
        let second = rows.batch.glyphs[1];
        assert_eq!(first.uv, second.uv);
        assert_eq!(first.color, style.color);
        assert_eq!(second.rect[0] - first.rect[0], 22.);
        let params = Params {
            width: 11,
            height: 22,
            baseline: 17,
            x: 3.5,
            y: 8.,
            ..Params::default()
        };
        let cell = Cell {
            ch: 65,
            flags: DEFAULT_BG,
            ..Cell::default()
        };
        let input = shaping::Cell {
            ch: 65,
            flags: DEFAULT_BG,
            cluster: None,
        };
        rows.batch
            .build(
                &mut rows.shaper,
                &mut rows.atlas,
                &params,
                &[cell],
                &[input],
                &[],
            )
            .unwrap();
        assert_eq!(rows.batch.glyphs[0].uv, first.uv);
        assert_eq!(rows.batch.glyphs[0].rect, first.rect);
        for text in ["✗ 1 · 12s", "▸ 13 lines folded"] {
            let result = render(&mut rows, text.as_bytes());
            assert!(!result.retry);
            assert!(result.quads.count > 3);
        }
        assert_eq!(render(&mut rows, &[0xff]).quads.count, 0);
        assert_eq!(render(&mut rows, &[b'a'; MAX_BYTES + 1]).quads.count, 0);
    }
}
