//! See include/rows.h. All calls are serialized on the renderer's thread.
//!
//! # Safety
//! Cache handles come from thurm_rows_new and are freed exactly once. The
//! caller lends live Metal/CTFont objects, initialized input arrays with the
//! stated lengths, and exclusive output storage for the duration of each call.
//! Consume borrowed row results before the next mutation.
use super::{
    Atlas, Batch, Cell, GlyphCache, HIDDEN, Params, Quad, RowCache, Rows,
    selection::{self, Span},
    shaping,
};
use objc2::runtime::ProtocolObject;
use objc2_core_text::CTFont;
use objc2_metal::MTLDevice;
use std::{ffi::c_void, ptr};

#[repr(C)]
pub(super) struct Cluster {
    pub col: u32,
    offset: u32,
    length: u32,
}
#[repr(C)]
struct Slice {
    data: *const Quad,
    count: usize,
}
impl From<&[Quad]> for Slice {
    fn from(v: &[Quad]) -> Self {
        Self {
            data: v.as_ptr(),
            count: v.len(),
        }
    }
}

#[repr(C)]
struct ResultRow {
    backgrounds: Slice,
    glyphs: Slice,
    decorations: Slice,
    has_link: bool,
    has_selection: bool,
    retry: bool,
}
#[repr(C)]
struct Entry {
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    left: f32,
    top: f32,
    color: bool,
}

#[unsafe(no_mangle)]
unsafe extern "C" fn thurm_rows_new(
    device: *const ProtocolObject<dyn MTLDevice>,
    regular: *const CTFont,
    bold: *const CTFont,
    italic: *const CTFont,
    bold_italic: *const CTFont,
    thicken: f64,
) -> *mut Rows {
    // SAFETY: The caller lends all five objects until their retains complete.
    let (Some(device), [Some(r), Some(b), Some(i), Some(bi)]) = (unsafe {
        (
            device.as_ref(),
            [regular, bold, italic, bold_italic].map(|f| f.as_ref()),
        )
    }) else {
        return ptr::null_mut();
    };
    let Some(cache) = GlyphCache::new(device, thicken.is_finite().then_some(thicken)) else {
        return ptr::null_mut();
    };
    Box::into_raw(Box::new(Rows {
        shaper: RowCache::new([r, b, i, bi]),
        atlas: Atlas {
            cache,
            fonts: Default::default(),
            next_id: 0,
        },
        batch: Batch::default(),
        identity: Default::default(),
    }))
}

#[unsafe(no_mangle)]
unsafe extern "C" fn thurm_rows_clear(cache: *mut Rows) {
    // SAFETY: Exclusive access to a live handle.
    if let Some(cache) = unsafe { cache.as_mut() } {
        cache.shaper.clear();
        cache.batch = Batch::default();
        cache.identity = Default::default();
        cache.atlas.fonts.clear();
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn thurm_rows_free(cache: *mut Rows) {
    if !cache.is_null() {
        // SAFETY: The caller relinquishes the unique allocation from rows_new.
        drop(unsafe { Box::from_raw(cache) });
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn thurm_rows_texture(cache: *const Rows, color: bool) -> *const c_void {
    // SAFETY: The borrowed texture remains owned by this live cache.
    unsafe { cache.as_ref() }
        .and_then(|v| v.atlas.cache.texture(color))
        .map_or(ptr::null(), |t| ptr::from_ref(t).cast())
}
#[unsafe(no_mangle)]
unsafe extern "C" fn thurm_rows_epoch(cache: *const Rows, color: bool) -> u64 {
    // SAFETY: Read-only access to a live handle.
    unsafe { cache.as_ref() }.map_or(0, |v| v.atlas.cache.epoch(color))
}

#[unsafe(no_mangle)]
unsafe extern "C" fn thurm_rows_reset_gray(cache: *mut Rows) -> bool {
    // SAFETY: The caller has exclusive access between row builds.
    unsafe { cache.as_mut() }.is_some_and(|v| v.atlas.cache.reset_gray())
}

#[unsafe(no_mangle)]
unsafe extern "C" fn thurm_rows_lookup(
    cache: *mut Rows,
    font: *const CTFont,
    glyph: u16,
    color: bool,
    span: u8,
    width: u16,
    height: u16,
    baseline: u16,
    out: *mut Entry,
) -> bool {
    if out.is_null() {
        return false;
    }
    // SAFETY: Exclusive cache, borrowed CTFont, and disjoint output.
    let (Some(rows), Some(font)) = (unsafe { (cache.as_mut(), font.as_ref()) }) else {
        return false;
    };
    let cell = (width > 0 && height > 0).then_some(super::CellBox {
        width,
        height,
        baseline,
    });
    let Some(e) = rows.atlas.lookup(font, glyph, color, span, cell) else {
        return false;
    };
    unsafe {
        out.write(Entry {
            x: e.x,
            y: e.y,
            w: e.w,
            h: e.h,
            left: e.left,
            top: e.top,
            color: e.color,
        })
    };
    true
}

pub(super) unsafe fn input<'a, T>(p: *const T, len: usize, max: usize) -> Option<&'a [T]> {
    if len == 0 {
        return Some(&[]);
    }
    if p.is_null() || !p.is_aligned() || len > max || len > isize::MAX as usize / size_of::<T>() {
        return None;
    }
    // SAFETY: Input is borrowed for this call, with byte size bounded by max.
    Some(unsafe { std::slice::from_raw_parts(p, len) })
}

pub(super) fn shape_input<'a>(
    cells: &[Cell],
    clusters: &[Cluster],
    bytes: &'a [u8],
) -> Option<Vec<shaping::Cell<'a>>> {
    let mut row: Vec<_> = cells
        .iter()
        .map(|c| shaping::Cell {
            ch: if c.has(HIDDEN) { 0 } else { c.ch },
            flags: c.flags,
            cluster: None,
        })
        .collect();
    let mut total = 0usize;
    for cluster in clusters {
        let c = row.get_mut(cluster.col as usize)?;
        if c.flags & HIDDEN != 0 {
            continue;
        }
        let start = cluster.offset as usize;
        let len = cluster.length as usize;
        total = total.checked_add(len)?;
        if total > bytes.len() || c.cluster.is_some() {
            return None;
        }
        c.cluster = Some(std::str::from_utf8(bytes.get(start..start.checked_add(len)?)?).ok()?);
    }
    Some(row)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn thurm_rows_build(
    cache: *mut Rows,
    p: *const Params,
    cells: *const Cell,
    cols: usize,
    clusters: *const Cluster,
    count: usize,
    utf8: *const u8,
    len: usize,
    palette: *const u32,
    palette_len: usize,
    out: *mut ResultRow,
) -> bool {
    // SAFETY: The caller gives this call exclusive access to the cache.
    let Some(rows) = (unsafe { cache.as_mut() }) else {
        return false;
    };
    if out.is_null() || cols > u16::MAX as usize {
        return false;
    }
    // SAFETY: All inputs are borrowed for this call, disjoint from cache and out.
    let (Some(p), Some(cells), Some(clusters), Some(bytes), Some(palette)) = (unsafe {
        (
            p.as_ref(),
            input(cells, cols, u16::MAX as usize),
            input(clusters, count, cols),
            input(utf8, len, 1 << 20),
            input(palette, palette_len, 256),
        )
    }) else {
        return false;
    };
    let Some(row) = shape_input(cells, clusters, bytes) else {
        return false;
    };
    if rows
        .batch
        .build(&mut rows.shaper, &mut rows.atlas, p, cells, &row, palette)
        .is_err()
    {
        return false;
    }
    let b = &rows.batch;
    // SAFETY: Non-null exclusive output; the batch owns the three slices.
    unsafe {
        out.write(ResultRow {
            backgrounds: b.backgrounds.as_slice().into(),
            glyphs: b.glyphs.as_slice().into(),
            decorations: b.decorations.as_slice().into(),
            has_link: b.has_link,
            has_selection: b.has_selection,
            retry: b.retry,
        })
    };
    true
}

#[repr(C)]
struct Selection {
    quads: Slice,
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    has_bounds: bool,
}

// The C header and shader use the 64-bit Apple ABI.
const _: () = {
    assert!(size_of::<Params>() == 72 && std::mem::offset_of!(Params, contrast) == 56);
    assert!(size_of::<ResultRow>() == 56 && size_of::<Entry>() == 28);
    assert!(size_of::<Selection>() == 40 && size_of::<Span>() == 16);
};

#[unsafe(no_mangle)]
unsafe extern "C" fn thurm_selection_quads(
    spans: *const Span,
    count: usize,
    height: f32,
    radius: f32,
    rgba: *const [f32; 4],
    out: *mut Selection,
) -> bool {
    if out.is_null() {
        return false;
    }
    // SAFETY: Caller lends count spans and four color channels.
    let (Some(spans), Some(color)) =
        (unsafe { (input(spans, count, selection::MAX_SPANS), rgba.as_ref()) })
    else {
        return false;
    };
    let built = selection::build(spans, height, radius, *color);
    // SAFETY: Caller provides a writable result.
    unsafe { out.write(Selection::new(built)) };
    true
}

#[unsafe(no_mangle)]
unsafe extern "C" fn thurm_selection_from_grid(
    grid: selection::Grid,
    cells: *const Cell,
    count: usize,
    peek: *const Cell,
    peek_count: usize,
    band: selection::Band,
    edge_rows: *const isize,
    edge_count: usize,
    edge_cells: *const Cell,
    edge_cell_count: usize,
    pulse: *const selection::Pulse,
    pulse_count: usize,
    rgba: *const [f32; 4],
    out: *mut Selection,
    shifted: *mut Slice,
) -> bool {
    if out.is_null() || shifted.is_null() {
        return false;
    }
    // SAFETY: The caller lends all counted arrays and four color channels.
    let (Some(cells), Some(peek), Some(edge_rows), Some(edge_cells), Some(pulse), Some(color)) = (unsafe {
        (
            input(cells, count, 1 << 24),
            input(peek, peek_count, u16::MAX as usize),
            input(edge_rows, edge_count, u16::MAX as usize),
            input(edge_cells, edge_cell_count, 1 << 24),
            input(pulse, pulse_count, selection::MAX_SPANS),
            rgba.as_ref(),
        )
    }) else {
        return false;
    };
    let extra = selection::Extras {
        band,
        edge_rows,
        edge_cells,
        pulse,
    };
    let Some(built) = grid.build(cells, peek, extra, *color) else {
        return false;
    };
    // SAFETY: Caller provides two writable outputs and releases both slices.
    unsafe {
        out.write(Selection::new((built.main, built.bounds)));
        shifted.write(owned_slice(built.shifted));
    }
    true
}

fn owned_slice(quads: Vec<Quad>) -> Slice {
    let count = quads.len();
    let data = Box::into_raw(quads.into_boxed_slice()) as *mut Quad;
    Slice { data, count }
}

impl Selection {
    fn new((quads, bounds): (Vec<Quad>, Option<[f32; 4]>)) -> Self {
        let [x0, y0, x1, y1] = bounds.unwrap_or_default();
        Self {
            quads: owned_slice(quads),
            x0,
            y0,
            x1,
            y1,
            has_bounds: bounds.is_some(),
        }
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn thurm_selection_free(quads: Slice) {
    if !quads.data.is_null() {
        // SAFETY: Caller returns the original boxed slice exactly once.
        drop(unsafe {
            Box::from_raw(ptr::slice_from_raw_parts_mut(
                quads.data.cast_mut(),
                quads.count,
            ))
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn malformed_and_hidden_clusters() {
        let mut cells = [Cell::default()];
        let mut clusters = [Cluster {
            col: 0,
            offset: 0,
            length: 2,
        }];
        assert!(shape_input(&cells, &clusters, b"X").is_none());
        assert!(shape_input(&cells, &clusters, &[0xf0, 0x90]).is_none());
        clusters[0].offset = u32::MAX;
        assert!(shape_input(&cells, &clusters, b"XX").is_none());
        cells[0].flags = HIDDEN;
        assert!(
            shape_input(&cells, &clusters, b"XX").unwrap()[0]
                .cluster
                .is_none()
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn row_and_synthetic_glyph_share_texture_coordinates() {
        use objc2_core_foundation::CFString;
        use objc2_metal::MTLCreateSystemDefaultDevice;
        let Some(device) = MTLCreateSystemDefaultDevice() else {
            eprintln!("Metal unavailable");
            return;
        };
        // SAFETY: Borrowed live objects, disjoint buffers. Read each borrowed
        // quad before mutating the cache, and free the handle exactly once.
        unsafe {
            let font = CTFont::with_name(&CFString::from_str("Menlo-Regular"), 18., ptr::null());
            let f = &*font;
            let rows = thurm_rows_new(&*device, f, f, f, f, f64::NAN);
            assert!(!rows.is_null());
            let cells = [
                Cell {
                    ch: 'A' as u32,
                    ..Cell::default()
                },
                Cell {
                    ch: 'B' as u32,
                    flags: HIDDEN,
                    ..Cell::default()
                },
            ];
            let p = Params {
                width: 12,
                height: 24,
                baseline: 18,
                hover_end: -1,
                ..Params::default()
            };
            let mut out = std::mem::MaybeUninit::uninit();
            assert!(thurm_rows_build(
                rows,
                &p,
                cells.as_ptr(),
                2,
                ptr::null(),
                0,
                ptr::null(),
                0,
                ptr::null(),
                0,
                out.as_mut_ptr()
            ));
            let result = out.assume_init();
            assert!(!result.retry);
            assert_eq!(result.glyphs.count, 1);
            let uv = (*result.glyphs.data).uv;
            let shaped =
                shaping::shape_row(&shape_input(&cells, &[], &[]).unwrap(), [f; 4]).unwrap();
            let mut entry = std::mem::MaybeUninit::uninit();
            assert!(thurm_rows_lookup(
                rows,
                &*shaped[0].font,
                shaped[0].glyph,
                false,
                0,
                0,
                0,
                0,
                entry.as_mut_ptr()
            ));
            let e = entry.assume_init();
            assert_eq!(uv, [e.x, e.y, e.x + e.w, e.y + e.h]);
            assert!(!thurm_rows_texture(rows, false).is_null());
            thurm_rows_clear(rows);
            thurm_rows_free(rows);
        }
    }
}
