//! Apply a sorted speculative edit list to a private copy of one terminal row.
use super::{Cell, DEFAULT_BG, NO_COLOR, SELECTED, SPACER, WIDE};

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Edit {
    pub col: u32,
    pub scalar: u32,
    pub underlined: bool,
}

const _: () = assert!(size_of::<Cell>() == 20 && size_of::<Edit>() == 12);

pub(super) fn apply(
    row: &mut [Cell],
    clear_cluster: &mut [u8],
    edits: &[Edit],
    fg: u32,
    bg: u32,
) -> bool {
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
                underlined: true,
            };
            assert!(apply(&mut row, &mut clear, &[edit], 1, 2));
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
            Edit {
                col: 0,
                scalar: 65,
                underlined: false,
            },
            Edit {
                col: 1,
                scalar: 66,
                underlined: false,
            },
            Edit {
                col: 2,
                scalar: 0,
                underlined: false,
            },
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
            &[
                Edit {
                    col: 0,
                    scalar: 0,
                    underlined: false
                },
                Edit {
                    col: 2,
                    scalar: 0,
                    underlined: false
                }
            ],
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
            let edits = cols.map(|col| Edit {
                col,
                scalar: 65,
                underlined: false,
            });
            assert!(!apply(&mut row, &mut clear, &edits, 1, 2));
            assert_eq!(row, src);
            assert_eq!(clear, [9; 2]);
        }
        let mut row = src;
        assert!(!apply(&mut row, &mut [0], &[], 1, 2));
    }
}
