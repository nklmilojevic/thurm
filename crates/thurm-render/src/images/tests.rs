use super::*;

fn size(w: usize, h: usize) -> Size {
    Size::new(w, h).unwrap()
}

#[test]
fn byte_and_dimension_caps_hold_even_for_thin_strips() {
    assert!(Size::new(0, 1).is_none());
    assert!(Size::new(1, 16_385).is_none());
    assert!(size(1, 1).target(1, 3).is_none());
    let square = size(16_384, 16_384);
    assert_eq!(square.target(4096, 64 << 20), Some(size(4096, 4096)));
    assert_eq!(square.target(16_384, 128 << 20), Some(size(5792, 5792)));
    for (w, h) in [(16_384, 3), (3, 16_384)] {
        let to = size(w, h).target(16_384, 1024).unwrap();
        assert_eq!(to.bytes(), 1024);
        assert_eq!(to.width > to.height, w > h);
    }
}

#[test]
fn exact_footprints_weight_partial_and_transparent_pixels() {
    let src = [
        0, 0, 0, 255, 255, 255, 255, 255, 0, 0, 0, 255, 255, 0, 0, 255, 0, 255, 0, 0, 0, 0, 255, 0,
    ];
    let mut output = Vec::new();
    let start = Progress {
        next_row: 0,
        remaining: 8,
    };
    let end = downsample(&src, size(3, 2), size(2, 2), start, |_, bytes| {
        output.extend_from_slice(bytes);
    })
    .unwrap();
    assert_eq!(
        end,
        Progress {
            next_row: 2,
            remaining: 0
        }
    );
    assert_eq!(
        output,
        [85, 85, 85, 255, 85, 85, 85, 255, 255, 0, 0, 170, 0, 0, 0, 0]
    );
}

#[test]
fn repeated_reads_count_and_partial_frames_resume_at_the_correct_row() {
    let from = size(37, 29);
    let to = size(15, 11);
    let src: Vec<_> = (0..from.bytes()).map(|i| (i * 31 + 7) as u8).collect();
    let mut expected = Vec::new();
    let mut actual = Vec::new();
    let mut state = Progress {
        next_row: 0,
        remaining: 2000,
    };
    let full = downsample(&src, from, to, state, |_, bytes| {
        expected.extend_from_slice(bytes)
    })
    .unwrap();
    assert_eq!(full.next_row, 11);
    assert_eq!(full.remaining, 2000 - 51 * 39);
    let mut spent = 0;
    for y in 0..11 {
        state.remaining = 204;
        state = downsample(&src, from, to, state, |row, bytes| {
            assert_eq!(row, y);
            actual.extend_from_slice(bytes);
        })
        .unwrap();
        spent += 204 - state.remaining;
        assert_eq!(state.next_row, y + 1);
    }
    assert_eq!(spent, 51 * 39);
    assert_eq!(actual, expected);
}

#[test]
fn scratch_bands_stay_bounded() {
    let from = size(1024, 514);
    let to = size(1024, 257);
    let src = vec![255; from.bytes()];
    let mut bands = Vec::new();
    let end = downsample(
        &src,
        from,
        to,
        Progress {
            next_row: 0,
            remaining: 2_000_000,
        },
        |row, bytes| {
            bands.push((row, bytes.len()));
        },
    )
    .unwrap();
    assert_eq!(end.next_row, 257);
    assert_eq!(bands, [(0, BAND_BYTES), (256, 4096)]);
}

#[test]
fn invalid_or_insufficient_inputs_never_upload() {
    let state = Progress {
        next_row: 0,
        remaining: 3,
    };
    let src = [0_u8; 16];
    let no_upload = |_: usize, _: &[u8]| panic!("unexpected texture write");
    let (from, to) = (size(2, 2), size(1, 1));
    assert_eq!(downsample(&src[..15], from, to, state, no_upload), None);
    assert_eq!(downsample(&src, from, size(3, 1), state, no_upload), None);
    assert_eq!(downsample(&src, from, to, state, no_upload), Some(state));
    assert_eq!(
        downsample(
            &src,
            from,
            to,
            Progress {
                next_row: 2,
                ..state
            },
            no_upload
        ),
        None
    );
}

#[test]
fn eviction_respects_draw_time_and_preserves_equal_age_order() {
    let item = |key, last_used| Resident {
        key,
        bytes: 40,
        last_used,
    };
    let resident = [
        item(9, 0.),
        item(1, -0.),
        item(3, -1.),
        item(4, 10.),
        item(5, 11.),
        item(6, f64::NAN),
    ];
    let mut keys = [-1; 6];
    assert_eq!(evictions(20, &resident, 260, 10., &mut keys), Some(0));
    assert_eq!(evictions(20, &resident, 139, 10., &mut keys), None);
    assert_eq!(keys, [-1; 6]);
    // SAFETY: Both arrays have six entries and independent storage.
    let count = unsafe {
        thurm_render_image_evictions(
            20,
            resident.as_ptr(),
            resident.len(),
            140,
            10.,
            keys.as_mut_ptr(),
        )
    };
    assert_eq!(count, 3);
    assert_eq!(&keys[..3], &[3, 9, 1]);
    assert_eq!(evictions(20, &resident, 180, 10., &mut keys), Some(2));
    assert_eq!(&keys[..2], &[3, 9]);
}

#[test]
fn eviction_rejects_overflow_and_invalid_inputs() {
    let mut keys = [-1];
    let item = |bytes| Resident {
        key: 1,
        bytes,
        last_used: 5.,
    };
    assert_eq!(
        evictions(1, &[item(isize::MAX)], isize::MAX, 10., &mut keys),
        None
    );
    assert_eq!(evictions(1, &[item(-1)], 100, 10., &mut keys), None);
    assert_eq!(evictions(-1, &[], 100, 10., &mut keys), None);
    assert_eq!(evictions(100, &[item(1)], 100, 10., &mut []), None);
    assert_eq!(keys, [-1]);
    assert_eq!(evictions(100, &[], 100, 10., &mut []), Some(0));
}
