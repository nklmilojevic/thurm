//! Plan the whole grid against the previous cache before moving any row.

use std::slice;

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PendingRows {
    pub dirty_rows: u64,
    pub cluster_dirty: u64,
    pub shift: isize,
    pub full_rebuild: bool,
}

fn low_bits(n: usize) -> u64 {
    if n >= 64 { u64::MAX } else { (1u64 << n) - 1 }
}

/// Move the old dirty mask into the new viewport and mark the exposed edge.
/// Bit 63 represents *all* rows starting at index 63.
fn shift_dirty(mask: u64, shift: isize, rows: usize) -> u64 {
    if shift == 0 || rows == 0 {
        return mask;
    }
    let distance = shift.unsigned_abs();
    if distance >= rows {
        return u64::MAX;
    }
    let kept = rows - distance;
    if shift < 0 {
        // Sign extension carries the old tail into every individual row
        // that moved out of it. The exposed bottom always dirties the tail.
        let moved = ((mask as i64) >> distance.min(63)) as u64;
        return (moved | !low_bits(kept.min(63))) & low_bits(rows);
    }
    if distance >= 64 {
        return u64::MAX;
    }
    // Discard rows pushed off screen before collapsing all surviving bits
    // at or beyond the new tail to bit 63.
    let src = mask & low_bits(kept);
    let tail = u64::from(src >> (63 - distance) != 0) << 63;
    (src << distance) | tail | low_bits(distance)
}

#[unsafe(no_mangle)]
extern "C" fn thurm_accumulate_rows(
    pending_dirty: u64,
    pending_shift: isize,
    pending_full: bool,
    size_changed: bool,
    shift: isize,
    dirty: u64,
    rows: usize,
) -> PendingRows {
    // Clusters reflect the latest snapshot even when the cache must rebuild.
    let cluster_dirty = if size_changed {
        u64::MAX
    } else {
        shift_dirty(0, shift, rows) | dirty
    };
    let rebuild = PendingRows {
        dirty_rows: u64::MAX,
        cluster_dirty,
        shift: 0,
        full_rebuild: true,
    };
    if size_changed || pending_full {
        return rebuild;
    }
    let Some(total) = pending_shift.checked_add(shift) else {
        return rebuild;
    };
    if shift != 0
        && ((pending_shift != 0 && (pending_shift > 0) != (shift > 0))
            || total.unsigned_abs() >= rows)
    {
        return rebuild;
    }
    PendingRows {
        dirty_rows: shift_dirty(pending_dirty, shift, rows) | dirty,
        cluster_dirty,
        shift: total,
        full_rebuild: false,
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct CachedRow {
    pub cursor_col: isize,
    pub span_start: isize,
    pub span_end: isize,
    pub hover_link: u16,
    pub valid: bool,
    pub has_link: bool,
    pub has_span: bool,
    pub has_echo: bool,
    /// Swift compares the full local echo overlay, including predicted cells.
    pub echo_matches: bool,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Changes {
    pub dirty_rows: u64,
    pub shift: isize,
    pub cursor_row: isize,
    pub cursor_col: isize,
    pub span_row: isize,
    pub span_start: isize,
    pub span_end: isize,
    pub echo_row: isize,
    pub hover_link: u16,
    pub reset: bool,
    pub fractional: bool,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Update {
    pub source: i32,
    pub dirty: bool,
}

impl Changes {
    fn dirty(&self, dest: usize, row: &CachedRow) -> bool {
        // The terminal's last bit covers every row from 63 downwards.
        if !row.valid || self.dirty_rows & (1 << dest.min(63)) != 0 {
            return true;
        }
        let dest = dest as isize;
        let cursor = if dest == self.cursor_row {
            self.cursor_col
        } else {
            -1
        };
        let span = dest == self.span_row;
        let echo = dest == self.echo_row;
        row.cursor_col != cursor
            || (row.has_link && row.hover_link != self.hover_link)
            || row.has_span != span
            || (span && (row.span_start != self.span_start || row.span_end != self.span_end))
            || row.has_echo != echo
            || (echo && !row.echo_matches)
    }

    pub fn plan(&self, cached: &[CachedRow], updates: &mut [Update]) -> bool {
        if cached.len() != updates.len() || cached.len() > u16::MAX as usize {
            return false;
        }
        let clear = Update {
            source: -1,
            dirty: true,
        };
        if self.reset || self.fractional || self.shift.unsigned_abs() >= cached.len() {
            updates.fill(clear);
            return true;
        }
        for (dest, update) in updates.iter_mut().enumerate() {
            // Shift magnitude is bounded by the grid height. Negative sources
            // become out-of-range usize values and therefore exposed rows.
            let src = dest as isize - self.shift;
            *update = match cached.get(src as usize) {
                Some(row) => Update {
                    source: src as i32,
                    dirty: self.dirty(dest, row),
                },
                None => clear,
            };
        }
        true
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn thurm_plan_rows(
    changes: Changes,
    cached: *const CachedRow,
    updates: *mut Update,
    count: usize,
) -> bool {
    if count > u16::MAX as usize
        || cached.is_null()
        || !cached.is_aligned()
        || updates.is_null()
        || !updates.is_aligned()
    {
        return false;
    }
    // SAFETY: Swift supplies disjoint initialized arrays of count elements,
    // held for this call. The 16-bit row bound keeps both byte counts in range.
    unsafe {
        changes.plan(
            slice::from_raw_parts(cached, count),
            slice::from_raw_parts_mut(updates, count),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reference_shift(mask: u64, shift: isize, rows: usize) -> u64 {
        if shift == 0 || rows == 0 {
            return mask;
        }
        if shift.unsigned_abs() >= rows {
            return u64::MAX;
        }
        let mut out = 0;
        for dest in 0..rows {
            let src = (dest as isize - shift) as usize;
            if src >= rows || mask & (1 << src.min(63)) != 0 {
                out |= 1 << dest.min(63);
            }
        }
        out
    }

    #[test]
    fn shifted_masks_match_the_row_loop_near_the_shared_tail() {
        for rows in [0, 1, 5, 62, 63, 64, 65, 66, 96, 129] {
            for shift in -130..=130 {
                for mask in (0..64)
                    .map(|bit| 1 << bit)
                    .chain([0, u64::MAX, 0x5555_aaaa_5555_aaaa])
                {
                    assert_eq!(
                        shift_dirty(mask, shift, rows),
                        reference_shift(mask, shift, rows),
                        "rows={rows}, shift={shift}, mask={mask:#x}"
                    );
                }
            }
        }
    }

    #[test]
    fn pending_rows_accumulate_but_clusters_track_each_snapshot() {
        let mut dirty_rows = 0;
        let mut total = 0;
        for (shift, dirty) in [(-2, 4), (0, 2), (-1, 8), (-63, 32)] {
            let next = thurm_accumulate_rows(dirty_rows, total, false, false, shift, dirty, 90);
            dirty_rows = reference_shift(dirty_rows, shift, 90) | dirty;
            total += shift;
            assert_eq!(
                next,
                PendingRows {
                    dirty_rows,
                    shift: total,
                    full_rebuild: false,
                    cluster_dirty: reference_shift(0, shift, 90) | dirty,
                }
            );
        }
    }

    #[test]
    fn reversal_resize_overflow_and_full_scroll_rebuild_the_cache() {
        for (previous, shift, pending_full, resize) in [
            (-1, 1, false, false),
            (2, 8, false, false),
            (0, 0, false, true),
            (0, -2, true, false),
            (1, isize::MAX, false, false),
            (-1, isize::MIN, false, false),
            (0, isize::MIN, false, false),
        ] {
            let next = thurm_accumulate_rows(0, previous, pending_full, resize, shift, 4, 10);
            assert!(next.full_rebuild);
            assert_eq!(next.shift, 0);
            assert_eq!(next.dirty_rows, u64::MAX);
            assert_eq!(
                next.cluster_dirty,
                if resize {
                    u64::MAX
                } else {
                    reference_shift(0, shift, 10) | 4
                }
            );
        }
    }

    fn clean() -> CachedRow {
        CachedRow {
            valid: true,
            cursor_col: -1,
            ..CachedRow::default()
        }
    }

    fn changes() -> Changes {
        Changes {
            cursor_row: -1,
            span_row: -1,
            echo_row: -1,
            ..Changes::default()
        }
    }

    #[test]
    fn both_shift_directions_move_sources_before_testing_destination_bits() {
        let mut cached = [clean(); 5];
        cached[2].cursor_col = 7;
        let mut updates = [Update::default(); 5];
        for (shift, sources, dirty) in [
            (1, [-1, 0, 1, 2, 3], [true, true, false, false, false]),
            (-1, [1, 2, 3, 4, -1], [false, true, false, true, true]),
        ] {
            let frame = Changes {
                shift,
                cursor_row: 3,
                cursor_col: 7,
                dirty_rows: 1 << 1,
                ..changes()
            };
            assert!(frame.plan(&cached, &mut updates));
            assert_eq!(updates.map(|u| u.source), sources);
            assert_eq!(updates.map(|u| u.dirty), dirty);
        }
    }

    #[test]
    fn bit_63_includes_the_entire_tail() {
        let mut updates = [Update::default(); 70];
        let frame = Changes {
            dirty_rows: (1 << 63) | (1 << 1),
            ..changes()
        };
        assert!(frame.plan(&[clean(); 70], &mut updates));
        for (i, update) in updates.iter().enumerate() {
            assert_eq!(update.dirty, i == 1 || i >= 63);
        }
    }

    #[test]
    fn overlays_invalidate_only_affected_rows() {
        let mut cached = [clean(); 5];
        cached[0].has_link = true;
        cached[1].has_span = true;
        cached[1].span_end = 5;
        cached[2].has_echo = true;
        cached[2].echo_matches = true;
        cached[3].valid = false;
        let mut updates = [Update::default(); 5];
        let frame = Changes {
            hover_link: 3,
            span_row: 1,
            span_end: 5,
            echo_row: 2,
            ..changes()
        };
        assert!(frame.plan(&cached, &mut updates));
        assert_eq!(updates.map(|u| u.dirty), [true, false, false, true, false]);
        cached[2].echo_matches = false;
        assert!(
            Changes {
                span_start: 1,
                ..frame
            }
            .plan(&cached, &mut updates)
        );
        assert_eq!(updates.map(|u| u.dirty), [true, true, true, true, false]);
        assert!(
            Changes {
                echo_row: 4,
                ..changes()
            }
            .plan(&cached, &mut updates)
        );
        assert_eq!(updates.map(|u| u.dirty), [false, true, true, true, true]);
    }

    #[test]
    fn resets_fractional_scroll_and_out_of_range_shifts_discard_every_row() {
        for frame in [
            Changes {
                reset: true,
                ..changes()
            },
            Changes {
                fractional: true,
                ..changes()
            },
            Changes {
                shift: 4,
                ..changes()
            },
            Changes {
                shift: isize::MIN,
                ..changes()
            },
        ] {
            let mut updates = [Update::default(); 4];
            assert!(frame.plan(&[clean(); 4], &mut updates));
            assert!(updates.iter().all(|u| u.source == -1 && u.dirty));
        }
    }
}
