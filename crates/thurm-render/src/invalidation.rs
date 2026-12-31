//! Plan the whole grid against the previous cache before moving any row.

use std::slice;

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
