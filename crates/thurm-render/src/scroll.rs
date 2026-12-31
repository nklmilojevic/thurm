//! Cached row placements for clipped terminal scroll bands.

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Band {
    pub top: usize,
    pub bottom: usize,
    pub partial_width: bool,
    pub pad_y: f32,
    pub cell_height: f32,
    pub anchor_y: f32,
    pub offset_y: f32,
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq)]
pub struct Placement {
    pub grid_y: f32,
    pub band_y: f32,
    pub grid: bool,
    pub band: bool,
}

/// Full-width bands move their rows out of the ordinary pass. Partial
/// bands need both draws so columns outside the scissor remain visible.
pub fn plan(band: Band, rows: &mut [Placement]) -> bool {
    if band.top >= band.bottom
        || band.bottom > rows.len()
        || rows.len() > u16::MAX as usize
        || band.cell_height <= 0.0
        || !band.cell_height.is_finite()
        || !band.offset_y.is_finite()
    {
        return false;
    }
    for (r, row) in rows.iter_mut().enumerate() {
        let in_band = (band.top..band.bottom).contains(&r);
        let grid_y = band.pad_y + r as f32 * band.cell_height + band.anchor_y;
        let band_y = grid_y + band.offset_y;
        if !grid_y.is_finite() || !band_y.is_finite() {
            return false;
        }
        *row = Placement {
            grid_y,
            band_y,
            grid: !in_band || band.partial_width,
            band: in_band,
        };
    }
    true
}

#[unsafe(no_mangle)]
unsafe extern "C" fn thurm_scroll_plan(band: Band, out: *mut Placement, count: usize) -> bool {
    if out.is_null() || !out.is_aligned() || !(1..=u16::MAX as usize).contains(&count) {
        return false;
    }
    // SAFETY: The caller lends count initialized records exclusively for this call.
    plan(band, unsafe { std::slice::from_raw_parts_mut(out, count) })
}

#[cfg(test)]
mod tests {
    use super::*;

    const BAND: Band = Band {
        top: 1,
        bottom: 3,
        partial_width: false,
        pad_y: 4.0,
        cell_height: 17.0,
        anchor_y: 8.0,
        offset_y: -7.0,
    };

    #[test]
    fn full_and_partial_bands_preserve_grid_and_clip_order() {
        let mut rows = [Placement::default(); 4];
        assert!(plan(BAND, &mut rows));
        assert_eq!(rows.map(|r| r.grid), [true, false, false, true]);
        assert_eq!(rows.map(|r| r.band), [false, true, true, false]);
        assert_eq!((rows[1].band_y, rows[2].band_y), (22., 39.));
        assert!(plan(
            Band {
                partial_width: true,
                offset_y: 7.,
                ..BAND
            },
            &mut rows
        ));
        assert!(rows.iter().all(|r| r.grid));
        assert_eq!(rows.map(|r| r.band), [false, true, true, false]);
        assert_eq!((rows[2].grid_y, rows[2].band_y), (46., 53.));
    }

    #[test]
    fn invalid_bands_are_rejected_before_packing() {
        let mut rows = [Placement::default(); 4];
        for band in [
            Band { bottom: 5, ..BAND },
            Band { top: 3, ..BAND },
            Band {
                offset_y: f32::INFINITY,
                ..BAND
            },
            Band {
                anchor_y: f32::NAN,
                ..BAND
            },
            Band {
                cell_height: 0.0,
                ..BAND
            },
        ] {
            assert!(!plan(band, &mut rows));
        }
    }
}
