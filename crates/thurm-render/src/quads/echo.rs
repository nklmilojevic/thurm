//! Apply a sorted speculative edit list to a private copy of one terminal row.
use std::slice;

use super::{Cell, DEFAULT_BG, NO_COLOR, SELECTED, SPACER, WIDE};

#[repr(C)]
#[derive(Clone, Copy)]
struct Edit {
    pub col: u32,
    pub scalar: u32,
}

const _: () = assert!(size_of::<Cell>() == 20 && size_of::<Edit>() == 8);

fn apply(row: &mut [Cell], clear_cluster: &mut [u8], edits: &[Edit], fg: u32, bg: u32) -> bool {
    // Validate the entire list first so Swift can safely fall back.
    if row.len() > u16::MAX as usize
        || clear_cluster.len() != row.len()
        || edits.len() > row.len()
        || edits.last().is_some_and(|e| e.col as usize >= row.len())
        || edits.windows(2).any(|pair| pair[0].col >= pair[1].col)
    {
        return false;
    }
    clear_cluster.fill(0);
    let mut replace = |row: &mut [Cell], col: usize, scalar: u32| {
        // Selection survives every replacement, even a later edit to a
        // spacer that an earlier edit has already blanked.
        row[col] = Cell {
            ch: if scalar == 0 { 0x20 } else { scalar },
            fg,
            bg,
            ul: NO_COLOR,
            flags: DEFAULT_BG | (row[col].flags & SELECTED),
            link: 0,
        };
        clear_cluster[col] = 1;
    };
    for edit in edits {
        let c = edit.col as usize;
        let flags = row[c].flags;
        if flags & WIDE != 0 && c + 1 < row.len() && row[c + 1].flags & SPACER != 0 {
            replace(row, c + 1, 0);
        }
        if flags & SPACER != 0 && c > 0 && row[c - 1].flags & WIDE != 0 {
            replace(row, c - 1, 0);
        }
        replace(row, c, edit.scalar);
    }
    true
}

#[unsafe(no_mangle)]
unsafe extern "C" fn thurm_apply_echo(
    row: *mut Cell,
    clear_cluster: *mut u8,
    cols: usize,
    edits: *const Edit,
    count: usize,
    fg: u32,
    bg: u32,
) -> bool {
    if cols > u16::MAX as usize || count > cols {
        return false;
    }
    if cols == 0 {
        return true;
    }
    if row.is_null()
        || !row.is_aligned()
        || clear_cluster.is_null()
        || (count > 0 && (edits.is_null() || !edits.is_aligned()))
    {
        return false;
    }
    // SAFETY: The caller lends disjoint initialized buffers for this call.
    // The 16-bit column limit bounds all three byte lengths.
    unsafe {
        apply(
            slice::from_raw_parts_mut(row, cols),
            slice::from_raw_parts_mut(clear_cluster, cols),
            if count == 0 {
                &[]
            } else {
                slice::from_raw_parts(edits, count)
            },
            fg,
            bg,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn committed(flags: u16) -> Cell {
        Cell {
            ch: '界' as u32,
            fg: 0xabcdef,
            bg: 0x123456,
            ul: 0x777777,
            flags: flags | 3,
            link: 42,
        }
    }

    fn expected(ch: char, flags: u16) -> Cell {
        Cell {
            ch: ch as u32,
            fg: 1,
            bg: 2,
            ul: NO_COLOR,
            flags: DEFAULT_BG | flags,
            link: 0,
        }
    }

    #[test]
    fn either_half_replaces_a_wide_pair_and_discards_both_clusters() {
        let committed = [
            committed(0),
            committed(WIDE),
            committed(SPACER | SELECTED),
            committed(0),
        ];
        for col in [1, 2] {
            let mut row = committed;
            let mut clear = [9; 4];
            let edit = Edit {
                col,
                scalar: 'é' as u32,
            };
            // SAFETY: Disjoint initialized buffers with exact lengths.
            assert!(unsafe {
                thurm_apply_echo(row.as_mut_ptr(), clear.as_mut_ptr(), 4, &edit, 1, 1, 2)
            });
            assert_eq!(clear, [0, 1, 1, 0]);
            assert_eq!(
                row,
                [
                    committed[0],
                    expected(if col == 1 { 'é' } else { ' ' }, 0),
                    expected(if col == 2 { 'é' } else { ' ' }, SELECTED),
                    committed[3]
                ]
            );
        }
    }

    #[test]
    fn adjacent_predictions_keep_previous_edits_and_selected_erase() {
        let mut row = [
            committed(WIDE),
            committed(SPACER | SELECTED),
            committed(SELECTED),
        ];
        let mut clear = [0; 3];
        let edits = [
            Edit { col: 0, scalar: 65 },
            Edit { col: 1, scalar: 66 },
            Edit { col: 2, scalar: 0 },
        ];
        assert!(apply(&mut row, &mut clear, &edits, 1, 2));
        assert_eq!(
            row,
            [
                expected('A', 0),
                expected('B', SELECTED),
                expected(' ', SELECTED)
            ]
        );
        assert_eq!(clear, [1; 3]);
    }

    #[test]
    fn orphan_halves_cannot_erase_neighbors_or_cross_row_edges() {
        let mut row = [committed(SPACER), committed(0), committed(WIDE)];
        let mut clear = [0; 3];
        assert!(apply(
            &mut row,
            &mut clear,
            &[Edit { col: 0, scalar: 0 }, Edit { col: 2, scalar: 0 }],
            1,
            2
        ));
        assert_eq!(row, [expected(' ', 0), committed(0), expected(' ', 0)]);
        assert_eq!(clear, [1, 0, 1]);
    }

    #[test]
    fn rejects_invalid_lists_before_mutation() {
        let src = [committed(WIDE), committed(SPACER)];
        for cols in [[1, 0], [0, 0], [0, 2], [0, u32::MAX]] {
            let mut row = src;
            let mut clear = [9; 2];
            let edits = cols.map(|col| Edit { col, scalar: 65 });
            assert!(!apply(&mut row, &mut clear, &edits, 1, 2));
            assert_eq!(row, src);
            assert_eq!(clear, [9; 2]);
        }
        let mut row = src;
        assert!(!apply(&mut row, &mut [0], &[], 1, 2));
        // SAFETY: Invalid lengths and nulls are checked before forming slices.
        unsafe {
            use std::ptr::{null, null_mut};
            assert!(!thurm_apply_echo(
                null_mut(),
                null_mut(),
                1,
                null(),
                1,
                1,
                2
            ));
            assert!(!thurm_apply_echo(
                row.as_mut_ptr(),
                [0; 2].as_mut_ptr(),
                65536,
                null(),
                0,
                1,
                2
            ));
            assert!(!thurm_apply_echo(
                row.as_mut_ptr(),
                [0; 2].as_mut_ptr(),
                2,
                null(),
                1,
                1,
                2
            ));
            assert!(thurm_apply_echo(null_mut(), null_mut(), 0, null(), 0, 1, 2));
        }
    }
}
