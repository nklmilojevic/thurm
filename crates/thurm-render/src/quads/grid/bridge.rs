//! Synchronous renderer calls. The grid never retains host storage.
use super::{Cell, Cluster, Grid, Input, Quad, Request, Rows, Source, Summary, echo};
use crate::{frame, pass::Texture, quads::ffi::input, submit::Draw};
use std::{mem::MaybeUninit, slice};

const INVALID: Request = Request {
    row: 0,
    index: 0,
    source: Source::Invalid,
};

#[unsafe(no_mangle)]
extern "C" fn thurm_grid_cache_new() -> *mut Grid {
    Box::into_raw(Box::default())
}

#[unsafe(no_mangle)]
unsafe extern "C" fn thurm_grid_cache_free(cache: *mut Grid) {
    if !cache.is_null() {
        // SAFETY: The render thread relinquishes the handle once.
        drop(unsafe { Box::from_raw(cache) });
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn thurm_grid_cache_clear(cache: *mut Grid) {
    // SAFETY: Exclusive access to the render thread's live grid.
    if let Some(grid) = unsafe { cache.as_mut() } {
        *grid = Grid::default();
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn thurm_grid_record(
    cache: *mut Grid,
    size_changed: bool,
    shift: isize,
    dirty: u64,
    rows: usize,
) -> u64 {
    // SAFETY: Only the owning terminal updates the pending snapshot.
    unsafe { cache.as_mut() }.map_or(u64::MAX, |g| {
        g.pending.record(size_changed, shift, dirty, rows)
    })
}

#[unsafe(no_mangle)]
unsafe extern "C" fn thurm_grid_begin(
    cache: *mut Grid,
    fonts: *const Rows,
    settings: *const Input,
    palette: *const u32,
    palette_len: usize,
    edits: *const echo::Edit,
    edit_count: usize,
    edges: *const isize,
    edge_count: usize,
) -> Request {
    // SAFETY: Non-null handles are live. The host lends disjoint inputs until return.
    let Some(grid) = (unsafe { cache.as_mut() }) else {
        return INVALID;
    };
    grid.plan = None;
    let request = (|| {
        // SAFETY: Each array is initialized to its stated length and checked by input.
        unsafe {
            grid.begin(
                fonts.as_ref()?,
                *settings.as_ref()?,
                input(palette, palette_len, 256)?,
                input(edits, edit_count, u16::MAX as usize)?,
                input(edges, edge_count, u16::MAX as usize)?,
            )
        }
    })();
    if let Some(job) = request {
        job
    } else {
        *grid = Grid::default();
        INVALID
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn thurm_grid_supply(
    cache: *mut Grid,
    fonts: *mut Rows,
    cells: *const Cell,
    cols: usize,
    clusters: *const Cluster,
    count: usize,
    utf8: *const u8,
    len: usize,
) -> Request {
    // SAFETY: The two exclusive handles and three input ranges are disjoint.
    let (Some(grid), Some(fonts)) = (unsafe { (cache.as_mut(), fonts.as_mut()) }) else {
        return INVALID;
    };
    let row = (|| {
        // SAFETY: The host lends initialized arrays for the requested row.
        unsafe {
            Some((
                input(cells, cols, u16::MAX as usize)?,
                input(clusters, count, cols)?,
                input(utf8, len, 1 << 20)?,
            ))
        }
    })();
    grid.build(fonts, row).unwrap_or(INVALID)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn thurm_grid_finish(cache: *mut Grid) -> Summary {
    // SAFETY: Exclusive access to the render thread's live grid.
    unsafe { cache.as_mut() }
        .map(Grid::finish)
        .unwrap_or_default()
}

#[unsafe(no_mangle)]
unsafe extern "C" fn thurm_plan_frame(cache: *mut Grid, input: frame::Input) -> frame::Info {
    // SAFETY: The render thread has finished supplying rows before planning.
    let Some(grid) = (unsafe { cache.as_mut() }) else {
        return frame::Info::default();
    };
    grid.plan = if grid.summary.valid || grid.fonts.is_none() {
        input.plan(grid.layers)
    } else {
        None
    };
    grid.plan.as_ref().map(|plan| plan.info).unwrap_or_default()
}

unsafe fn output<'a, T>(ptr: *mut T, len: usize) -> Option<&'a mut [MaybeUninit<T>]> {
    if len == 0 {
        return Some(&mut []);
    }
    if ptr.is_null() || !ptr.is_aligned() || len > isize::MAX as usize / size_of::<T>() {
        return None;
    }
    // SAFETY: The caller supplies exclusive writable storage for len elements.
    Some(unsafe { slice::from_raw_parts_mut(ptr.cast(), len) })
}

#[unsafe(no_mangle)]
unsafe extern "C" fn thurm_pack_frame(
    cache: *const Grid,
    dest: *mut Quad,
    capacity: usize,
    host: *const Quad,
    count: usize,
    textures: *const *const Texture,
    texture_count: usize,
    draws: *mut Draw,
    segments: usize,
    staged: bool,
) -> bool {
    // SAFETY: The host lends a live grid and disjoint arrays for this call.
    let Some(grid) = (unsafe { cache.as_ref() }) else {
        return false;
    };
    let Some(plan) = &grid.plan else { return false };
    if plan.info.quads != capacity || plan.info.segments != segments {
        return false;
    }
    // SAFETY: Checked lengths. Output arrays may be uninitialized on entry.
    let (Some(dest), Some(host), Some(textures), Some(draws)) = (unsafe {
        (
            output(dest, capacity),
            input(host, count, capacity),
            input(textures, texture_count, segments),
            output(draws, segments),
        )
    }) else {
        return false;
    };
    grid.pack(dest, host, textures, draws, staged)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ptr::{null, null_mut};

    #[test]
    fn reject_invalid_buffers_before_borrowing_them() {
        let mut quad = MaybeUninit::<Quad>::uninit();
        let ptr = quad.as_mut_ptr();
        // SAFETY: Invalid ranges must be rejected without forming a slice.
        unsafe {
            assert!(output::<Quad>(null_mut(), 0).unwrap().is_empty());
            assert!(output::<Quad>(null_mut(), 1).is_none());
            assert!(output(ptr.wrapping_byte_add(1), 1).is_none());
            assert!(output(ptr, usize::MAX).is_none());
            assert!(input::<Quad>(null(), 1, 1).is_none());
            assert!(input(ptr.wrapping_byte_add(1), 1, 1).is_none());
            assert!(input(ptr, usize::MAX, usize::MAX).is_none());
        }
    }

    #[test]
    fn an_aborted_frame_or_cleared_grid_cannot_repack_the_previous_plan() {
        let cache = thurm_grid_cache_new();
        let host = Quad::default();
        let pack = || {
            let mut quad = MaybeUninit::uninit();
            let mut draw = MaybeUninit::uninit();
            // SAFETY: Both outputs are disjoint and sized for one overlay.
            unsafe {
                thurm_pack_frame(
                    cache,
                    quad.as_mut_ptr(),
                    1,
                    &host,
                    1,
                    null(),
                    0,
                    draw.as_mut_ptr(),
                    1,
                    false,
                )
            }
        };
        let overlay = || frame::Input {
            overlay: frame::Span {
                offset: 0,
                count: 1,
            },
            ..frame::Input::default()
        };
        // SAFETY: One live cache and no outstanding borrows between operations.
        unsafe {
            assert!(!thurm_grid_finish(null_mut()).valid);
            assert_eq!(thurm_plan_frame(null_mut(), overlay()).quads, 0);
            assert_eq!(thurm_plan_frame(cache, overlay()).quads, 1);
            assert!(pack());
            let request = thurm_grid_begin(cache, null(), null(), null(), 0, null(), 0, null(), 0);
            assert_eq!(request.source, Source::Invalid);
            assert!(!pack());
            assert_eq!(thurm_plan_frame(cache, overlay()).quads, 1);
            thurm_grid_cache_clear(cache);
            assert!(!pack());
            thurm_grid_cache_free(cache);
        }
    }
}
