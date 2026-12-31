//! See include/rows.h. All calls are serialized on the renderer's thread.
//!
//! # Safety
//! Cache handles come from thurm_rows_new and are freed exactly once. The
//! caller lends live Metal/CTFont objects, initialized input arrays with the
//! stated lengths, and exclusive output storage for the duration of each call.
//! Consume or take row results before the next mutation. Taken batches live
//! until thurm_batch_free and must remain live for each pack call.
use super::{
    Atlas, Batch, Cell, GlyphCache, HIDDEN, Params, Quad, RowCache, Rows,
    selection::{self, Span},
    shaping,
};
use objc2::runtime::ProtocolObject;
use objc2_core_text::CTFont;
use objc2_metal::MTLDevice;
use std::{cell::Cell as Slot, ffi::c_void, ptr};

// Only returned quad vectors can enter this slot. Live batches may still be
// referenced by packed draws, even after their originating cache is gone.
const MAX_SPARE_QUADS: usize = 1024;
thread_local! {
    static SPARE: Slot<Option<Batch>> = const { Slot::new(None) };
}

fn reuse_spare(scratch: &mut Batch) {
    if scratch.capacity() == 0
        && let Ok(Some(batch)) = SPARE.try_with(Slot::take)
    {
        *scratch = batch;
    }
}

#[repr(C)]
struct Cluster {
    col: u32,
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
        batch_ready: false,
    }))
}

#[unsafe(no_mangle)]
unsafe extern "C" fn thurm_rows_clear(cache: *mut Rows) {
    // SAFETY: Exclusive access to a live handle.
    if let Some(cache) = unsafe { cache.as_mut() } {
        let _ = SPARE.try_with(Slot::take);
        cache.shaper.clear();
        cache.batch = Batch::default();
        cache.batch_ready = false;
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

unsafe fn input<'a, T>(p: *const T, len: usize, max: usize) -> Option<&'a [T]> {
    if len == 0 {
        return Some(&[]);
    }
    if p.is_null() || len > max {
        return None;
    }
    // SAFETY: Input is borrowed for this call, with byte size bounded by max.
    Some(unsafe { std::slice::from_raw_parts(p, len) })
}

fn shape_input<'a>(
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
    // A failed build must never let take return an earlier row.
    rows.batch_ready = false;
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
    reuse_spare(&mut rows.batch);
    if rows.build(p, cells, &row, palette).is_err() {
        return false;
    }
    rows.batch_ready = true;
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

#[unsafe(no_mangle)]
unsafe extern "C" fn thurm_rows_take(cache: *mut Rows) -> *mut Batch {
    // SAFETY: The caller gives this call exclusive access to the cache.
    let Some(rows) = (unsafe { cache.as_mut() }) else {
        return ptr::null_mut();
    };
    if !std::mem::take(&mut rows.batch_ready) {
        return ptr::null_mut();
    }
    // Moving the Vec headers leaves the previously returned slice pointers
    // valid. The next build starts with independent, empty vectors.
    Box::into_raw(Box::new(std::mem::take(&mut rows.batch)))
}

#[unsafe(no_mangle)]
unsafe extern "C" fn thurm_batch_free(batch: *mut Batch) {
    if !batch.is_null() {
        // SAFETY: The caller returns the handle from thurm_rows_take once.
        let mut batch = *unsafe { Box::from_raw(batch) };
        if (1..=MAX_SPARE_QUADS).contains(&batch.capacity()) {
            batch.backgrounds.clear();
            batch.glyphs.clear();
            batch.decorations.clear();
            batch.has_link = false;
            batch.has_selection = false;
            batch.retry = false;
            let _ = SPARE.try_with(|slot| slot.set(Some(batch)));
        }
    }
}

#[repr(C)]
struct PlacedRow {
    batch: *const Batch,
    y: f32,
}

const _: () = {
    assert!(size_of::<PlacedRow>() == 16 && std::mem::offset_of!(PlacedRow, y) == 8);
    assert!(align_of::<Quad>() == 16 && std::mem::offset_of!(Quad, rect) == 0);
};

impl Batch {
    fn capacity(&self) -> usize {
        self.backgrounds.capacity() + self.glyphs.capacity() + self.decorations.capacity()
    }

    fn layers(&self) -> [&[Quad]; 3] {
        [&self.backgrounds, &self.glyphs, &self.decorations]
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn thurm_pack_rows(
    rows: *const PlacedRow,
    count: usize,
    dest: *mut c_void,
    capacity: usize,
    backgrounds: usize,
    glyphs: usize,
    decorations: usize,
) -> bool {
    let dest = dest.cast::<Quad>();
    if backgrounds > glyphs
        || glyphs > decorations
        || decorations > capacity
        || capacity > isize::MAX as usize / size_of::<Quad>()
        || (capacity != 0 && (dest.is_null() || !dest.is_aligned()))
        || (count != 0 && !rows.is_aligned())
    {
        return false;
    }
    // SAFETY: The caller lends count initialized placement records.
    let Some(rows) = (unsafe { input(rows, count, 262144) }) else {
        return false;
    };

    // Charge each layer against its own space before touching the Metal
    // buffer. Subtraction also rejects totals that would overflow usize.
    let mut room = [
        glyphs - backgrounds,
        decorations - glyphs,
        capacity - decorations,
    ];
    for row in rows {
        if row.batch.is_null() || !row.batch.is_aligned() || !row.y.is_finite() {
            return false;
        }
        // SAFETY: Each non-null batch is live and immutable for this call.
        let batch = unsafe { &*row.batch };
        for (space, layer) in room.iter_mut().zip(batch.layers()) {
            if layer.len() > *space {
                return false;
            }
            *space -= layer.len();
        }
    }

    let mut offsets = [backgrounds, glyphs, decorations];
    for row in rows {
        // SAFETY: Validated above, and immutable across both passes.
        let batch = unsafe { &*row.batch };
        let y = row.y;
        for (offset, layer) in offsets.iter_mut().zip(batch.layers()) {
            for quad in layer {
                // Copy the aligned quad intact, then patch only its Y coordinate.
                // SAFETY: Preflight bounds each write in exclusive, aligned
                // storage disjoint from the batch. The copy initializes the slot.
                unsafe {
                    let out = dest.add(*offset);
                    out.copy_from_nonoverlapping(quad, 1);
                    (*out).rect[1] = quad.rect[1] + y;
                }
                *offset += 1;
            }
        }
    }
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
    fn marker(kind: u32, y: f32) -> Quad {
        Quad {
            rect: [5., y, 8., 16.],
            uv: [4., 3., 2., 1.],
            color: [1., 0., 0., 0.5],
            kind,
            pad0: 256,
            pad1: 5,
            pad2: 9,
        }
    }

    #[test]
    fn spare_reuses_only_returned_vectors_and_requires_empty_scratch() {
        let batch = Batch {
            backgrounds: vec![marker(0, 1.)],
            glyphs: vec![marker(1, 2.)],
            decorations: vec![marker(3, 6.)],
            has_link: true,
            has_selection: true,
            retry: true,
        };
        let pointers = batch.layers().map(|v| v.as_ptr());
        // SAFETY: The three slices have no remaining readers.
        unsafe { thurm_batch_free(Box::into_raw(Box::new(batch))) };
        let mut scratch = Batch {
            glyphs: Vec::with_capacity(8),
            ..Batch::default()
        };
        reuse_spare(&mut scratch);
        assert_eq!(scratch.capacity(), 8);
        scratch = Batch::default();
        reuse_spare(&mut scratch);
        assert_eq!(scratch.layers().map(|v| v.as_ptr()), pointers);
        assert!(scratch.layers().iter().all(|v| v.is_empty()));
        assert!(!scratch.has_link && !scratch.has_selection && !scratch.retry);
        assert!(SPARE.with(Slot::take).is_none());
    }

    #[test]
    fn spare_caps_total_capacity_even_for_empty_layers() {
        let _ = SPARE.with(Slot::take);
        for (extra, expected) in [(1, 0), (0, MAX_SPARE_QUADS)] {
            let batch = Batch {
                backgrounds: Vec::with_capacity(1),
                glyphs: Vec::with_capacity(MAX_SPARE_QUADS - 2),
                decorations: Vec::with_capacity(1 + extra),
                ..Batch::default()
            };
            // SAFETY: Transfer sole ownership exactly once.
            unsafe { thurm_batch_free(Box::into_raw(Box::new(batch))) };
            let mut scratch = Batch::default();
            reuse_spare(&mut scratch);
            assert_eq!(scratch.capacity(), expected);
        }
    }

    #[test]
    fn pack_translates_only_rect_y_and_preserves_layer_order_and_gaps() {
        let batch = Batch {
            backgrounds: vec![marker(0, 1.)],
            glyphs: vec![marker(1, 2.), marker(2, 4.)],
            decorations: vec![marker(3, 6.)],
            ..Batch::default()
        };
        let rows = [
            PlacedRow {
                batch: &batch,
                y: 7.5,
            },
            PlacedRow {
                batch: &batch,
                y: -3.,
            },
        ];
        let gap = marker(99, -100.);
        let mut out = [gap; 12];
        // SAFETY: All placements borrow batch and the destination is separate.
        assert!(unsafe {
            thurm_pack_rows(
                rows.as_ptr(),
                rows.len(),
                out.as_mut_ptr().cast(),
                out.len(),
                1,
                4,
                9,
            )
        });
        assert_eq!(
            out,
            [
                gap,
                marker(0, 8.5),
                marker(0, -2.),
                gap,
                marker(1, 9.5),
                marker(2, 11.5),
                marker(1, -1.),
                marker(2, 1.),
                gap,
                marker(3, 13.5),
                marker(3, 3.),
                gap,
            ]
        );
        assert_eq!(batch.glyphs[0], marker(1, 2.));
    }

    #[test]
    fn pack_preserves_quad_bits_across_varied_layers() {
        fn bits(q: Quad) -> [[u32; 4]; 4] {
            [
                q.rect.map(f32::to_bits),
                q.uv.map(f32::to_bits),
                q.color.map(f32::to_bits),
                [q.kind, q.pad0, q.pad1, q.pad2],
            ]
        }
        let layer = |count: u32| {
            (0..count)
                .map(|i| Quad {
                    rect: [-0., -(i as f32), 8., 16.],
                    uv: [i as f32, -0., f32::from_bits(0x7fc0_1234), 1.],
                    color: [0.25, 0.5, -0., 1.],
                    kind: i % 4,
                    pad0: !i,
                    pad1: 0x1234_5678,
                    pad2: i,
                })
                .collect()
        };
        let full = Batch {
            backgrounds: layer(2),
            glyphs: layer(50),
            ..Batch::default()
        };
        let short = Batch {
            glyphs: layer(7),
            decorations: layer(1),
            ..Batch::default()
        };
        let placements = [(&full, -0.), (&short, 0.), (&full, 19.5)];
        let rows = placements.map(|(batch, y)| PlacedRow { batch, y });
        let gap = marker(99, -100.);
        let mut expected = vec![gap; 2];
        let [b, g, d] = [0, 1, 2].map(|layer| {
            let start = expected.len();
            for (batch, y) in placements {
                for mut quad in batch.layers()[layer].iter().copied() {
                    quad.rect[1] += y;
                    expected.push(quad);
                }
            }
            expected.extend([gap; 2]);
            start
        });
        let mut out = vec![gap; expected.len()];
        // SAFETY: Both batches stay live and out is a separate allocation.
        assert!(unsafe {
            thurm_pack_rows(
                rows.as_ptr(),
                rows.len(),
                out.as_mut_ptr().cast(),
                out.len(),
                b,
                g,
                d,
            )
        });
        for (i, (actual, expected)) in out.into_iter().zip(expected).enumerate() {
            assert_eq!(bits(actual), bits(expected), "quad {i}");
        }
    }

    #[test]
    fn pack_invalid_placements_or_offsets_leave_destination_untouched() {
        let batch = Batch {
            backgrounds: vec![marker(0, 1.)],
            glyphs: vec![marker(1, 2.)],
            decorations: vec![marker(3, 3.)],
            ..Batch::default()
        };
        let mut rows = [
            PlacedRow {
                batch: &batch,
                y: 1.,
            },
            PlacedRow {
                batch: &batch,
                y: 2.,
            },
        ];
        let sentinel = [marker(99, -1.); 6];
        let mut out = sentinel;
        let dest = out.as_mut_ptr().cast::<c_void>();
        // SAFETY: All non-null sources are live. Invalid layout, alignment
        // and count arguments must be rejected before any writes.
        unsafe {
            for (capacity, b, g, d) in [
                (5, 0, 2, 4),
                (6, 0, 1, 4),
                (6, 0, 2, 3),
                (6, 4, 2, 0),
                (6, 0, 5, 4),
                (6, 0, 2, usize::MAX),
                (usize::MAX, 0, 2, 4),
            ] {
                assert!(!thurm_pack_rows(rows.as_ptr(), 2, dest, capacity, b, g, d));
            }
            assert!(!thurm_pack_rows(ptr::null(), 2, dest, 6, 0, 2, 4));
            assert!(!thurm_pack_rows(
                rows.as_ptr(),
                2,
                ptr::null_mut(),
                6,
                0,
                2,
                4
            ));
            assert!(!thurm_pack_rows(
                rows.as_ptr(),
                2,
                dest.byte_add(1),
                6,
                0,
                2,
                4
            ));
            rows[1].batch = ptr::null();
            assert!(!thurm_pack_rows(rows.as_ptr(), 2, dest, 6, 0, 2, 4));
        }
        assert_eq!(out, sentinel);
    }

    #[test]
    fn empty_batches_need_no_destination() {
        let batch = Batch::default();
        let row = PlacedRow {
            batch: &batch,
            y: 4.,
        };
        // SAFETY: Zero-sized buffers, one live empty batch.
        unsafe {
            assert!(thurm_pack_rows(ptr::null(), 0, ptr::null_mut(), 0, 0, 0, 0));
            assert!(thurm_pack_rows(&row, 1, ptr::null_mut(), 0, 0, 0, 0));
            assert!(thurm_rows_take(ptr::null_mut()).is_null());
            thurm_batch_free(ptr::null_mut());
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn taken_batch_owns_slices_across_rebuild_clear_and_free() {
        use objc2_core_foundation::CFString;
        use objc2_metal::MTLCreateSystemDefaultDevice;
        let Some(device) = MTLCreateSystemDefaultDevice() else {
            eprintln!("Metal unavailable");
            return;
        };
        // SAFETY: Live fonts and device, disjoint output. The taken batch
        // owns the first result until the final free, independent of rows.
        unsafe {
            let font = CTFont::with_name(&CFString::from_str("Menlo-Regular"), 18., ptr::null());
            let f = &*font;
            let rows = thurm_rows_new(&*device, f, f, f, f, f64::NAN);
            assert!(!rows.is_null());
            assert!(thurm_rows_take(rows).is_null());
            let cell = Cell {
                ch: 'A' as u32,
                flags: super::super::STRIKE,
                ..Cell::default()
            };
            let build = |y| {
                let p = Params {
                    width: 12,
                    height: 24,
                    baseline: 18,
                    thickness: 1,
                    y,
                    hover_end: -1,
                    ..Params::default()
                };
                let mut out = std::mem::MaybeUninit::uninit();
                assert!(thurm_rows_build(
                    rows,
                    &p,
                    &cell,
                    1,
                    ptr::null(),
                    0,
                    ptr::null(),
                    0,
                    ptr::null(),
                    0,
                    out.as_mut_ptr()
                ));
                out.assume_init()
            };
            let first = build(0.);
            assert_eq!(
                (
                    first.backgrounds.count,
                    first.glyphs.count,
                    first.decorations.count
                ),
                (1, 1, 1)
            );
            let expected = [
                *first.backgrounds.data,
                *first.glyphs.data,
                *first.decorations.data,
            ];
            let batch = thurm_rows_take(rows);
            assert!(!batch.is_null());
            assert!(thurm_rows_take(rows).is_null());
            let second = build(32.);
            assert_ne!(first.backgrounds.data, second.backgrounds.data);
            assert_ne!(first.glyphs.data, second.glyphs.data);
            assert_ne!(first.decorations.data, second.decorations.data);
            assert!(!thurm_rows_build(
                rows,
                ptr::null(),
                ptr::null(),
                0,
                ptr::null(),
                0,
                ptr::null(),
                0,
                ptr::null(),
                0,
                ptr::null_mut()
            ));
            assert!(thurm_rows_take(rows).is_null());
            build(64.);
            thurm_batch_free(thurm_rows_take(rows));
            assert!(SPARE.with(|slot| {
                let batch = slot.take();
                let present = batch.is_some();
                slot.set(batch);
                present
            }));
            thurm_rows_clear(rows);
            assert!(SPARE.with(Slot::take).is_none());
            assert!(thurm_rows_take(rows).is_null());
            thurm_rows_free(rows);
            assert_eq!(
                [
                    *first.backgrounds.data,
                    *first.glyphs.data,
                    *first.decorations.data
                ],
                expected
            );
            let mut output = std::mem::MaybeUninit::<[Quad; 3]>::uninit();
            assert!(thurm_pack_rows(
                &PlacedRow { batch, y: 0. },
                1,
                output.as_mut_ptr().cast(),
                3,
                0,
                1,
                2
            ));
            thurm_batch_free(batch);
            assert_eq!(output.assume_init(), expected);
        }
    }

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
