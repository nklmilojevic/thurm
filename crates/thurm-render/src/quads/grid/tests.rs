use super::*;
use crate::{frame, pass::Texture, submit::Draw};
use std::{mem::MaybeUninit, ptr};

fn marker(kind: u32) -> Quad {
    Quad {
        rect: [11., kind as f32 + 0.25, 3., 4.],
        uv: [1., 3., 5., 7.],
        color: [0.1, 0.2, 0.3, 0.4],
        kind,
        pad0: u32::MAX,
        pad1: 11,
        pad2: 22,
    }
}

fn test_grid() -> Grid {
    let mut grid = Grid {
        input: Input {
            rows: 1,
            ..Input::default()
        },
        fonts: Some(Rc::new(())),
        batches: vec![Batch {
            backgrounds: vec![marker(1)],
            glyphs: vec![marker(2), marker(3)],
            decorations: vec![marker(4)],
            ..Batch::default()
        }],
        placements: vec![Placement {
            grid: true,
            grid_y: 5.,
            band: true,
            band_y: -2.,
        }],
        ..Grid::default()
    };
    assert!(grid.finish().valid);
    let span = |offset, count| frame::Span { offset, count };
    grid.plan = frame::Input {
        padding: span(4, 1),
        grid: frame::Extras {
            selection: span(2, 1),
            above: frame::Images {
                quads: span(0, 2),
                first_texture: 0,
            },
            ..frame::Extras::default()
        },
        right: 1,
        bottom: 1,
        overlay: span(3, 1),
        ..frame::Input::default()
    }
    .plan(grid.layers);
    grid
}

#[test]
fn pack_orders_both_clips_images_and_host_overlays() {
    let grid = test_grid();
    let host = [21, 22, 23, 24, 25].map(marker);
    let images: [*const Texture; 2] = [
        ptr::from_ref(&host[0]).cast(),
        ptr::from_ref(&host[1]).cast(),
    ];
    for staged in [false, true] {
        let mut quads = [MaybeUninit::<Quad>::uninit(); 13];
        let mut draws = [const { MaybeUninit::<Draw>::uninit() }; 11];
        assert!(grid.pack(&mut quads, &host, &images, &mut draws, staged));
        // SAFETY: Successful packing initializes both arrays. The image addresses are opaque.
        let (quads, draws) = unsafe {
            (
                quads.map(|q| q.assume_init()),
                draws.map(|d| d.assume_init()),
            )
        };
        let expected = [25, 1, 23, 2, 3, 4, 21, 22, 1, 2, 3, 4, 24];
        for (i, kind) in expected.into_iter().enumerate() {
            let mut q = marker(kind);
            if kind <= 4 {
                q.rect[1] += if i < 8 { 5. } else { -2. };
            }
            assert_eq!(quads[i], q);
        }
        assert_eq!(
            draws.each_ref().map(|d| d.start),
            [0, 1, 2, 3, 5, 6, 7, 8, 9, 11, 12]
        );
        assert_eq!(
            draws.each_ref().map(|d| d.count),
            [1, 1, 1, 2, 1, 1, 1, 1, 2, 1, 1]
        );
        assert_eq!(
            draws.each_ref().map(|d| d.clip),
            [0, 1, 1, 1, 1, 1, 1, 2, 2, 2, 0]
        );
        assert_eq!(
            draws.each_ref().map(|d| d.kind),
            [0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 2]
        );
        assert_eq!([draws[5].texture, draws[6].texture], images);
        assert_eq!(draws.iter().filter(|d| !d.texture.is_null()).count(), 2);
    }
}

#[test]
fn invalid_ranges_or_missing_images_leave_outputs_untouched() {
    let mut grid = test_grid();
    let sentinel = marker(42);
    let host = [marker(11); 5];
    let images: [*const Texture; 2] = [ptr::from_ref(&sentinel).cast(); 2];
    let mut quads = [MaybeUninit::new(sentinel); 13];
    let mut draws = [(); 11].map(|_| {
        MaybeUninit::new(Draw {
            start: 99,
            count: 0,
            clip: 0,
            kind: 0,
            texture: ptr::null(),
        })
    });
    assert!(!grid.pack(&mut quads[..12], &host, &images, &mut draws, false));
    assert!(!grid.pack(&mut quads, &host, &images, &mut draws[..10], false));
    assert!(!grid.pack(&mut quads, &host[..4], &images, &mut draws, false));
    assert!(!grid.pack(&mut quads, &host, &images[..1], &mut draws, true));
    assert!(!grid.pack(&mut quads, &host, &[ptr::null(); 2], &mut draws, false));
    grid.plan = frame::Input {
        overlay: frame::Span {
            offset: usize::MAX,
            count: 1,
        },
        ..frame::Input::default()
    }
    .plan([Layers::default(); 2]);
    assert!(!grid.pack(&mut quads[..1], &host[..1], &[], &mut draws[..1], false));
    // SAFETY: Both outputs were initialized with sentinel values.
    unsafe {
        assert!(quads.iter().all(|q| q.assume_init_ref() == &sentinel));
        assert!(draws.iter().all(|d| d.assume_init_ref().start == 99));
    }
}

#[test]
fn peek_precedes_cached_rows_and_preserves_fractional_placement() {
    let mut grid = Grid {
        input: Input {
            rows: 1,
            peek: true,
            ..Input::default()
        },
        fonts: Some(Rc::new(())),
        batches: vec![
            Batch {
                glyphs: vec![marker(2)],
                ..Batch::default()
            },
            Batch {
                glyphs: vec![marker(1)],
                ..Batch::default()
            },
        ],
        placements: vec![
            Placement {
                grid: true,
                grid_y: 2.5,
                ..Placement::default()
            },
            Placement {
                grid: true,
                ..Placement::default()
            },
        ],
        ..Grid::default()
    };
    assert!(grid.finish().valid);
    grid.plan = frame::Input::default().plan(grid.layers);
    let mut quads = [MaybeUninit::uninit(); 2];
    assert!(grid.pack(&mut quads, &[], &[], &mut [MaybeUninit::uninit()], false));
    // SAFETY: Successful packing initializes both quads.
    let output = quads.map(|q| unsafe { q.assume_init() });
    assert_eq!(output[0], marker(1));
    assert_eq!(output[1].rect[1], marker(2).rect[1] + 2.5);
}

#[cfg(target_os = "macos")]
mod live {
    use super::*;
    use crate::quads::{Atlas, DEFAULT_BG, GlyphCache, RowCache, SELECTED};
    use objc2_core_foundation::CFString;
    use objc2_core_text::CTFont;
    use objc2_metal::MTLCreateSystemDefaultDevice;

    fn fonts() -> Option<Rows> {
        let device = MTLCreateSystemDefaultDevice()?;
        // SAFETY: The font name lives through the call. Null selects the identity transform.
        let face =
            unsafe { CTFont::with_name(&CFString::from_str("Menlo-Regular"), 16., ptr::null()) };
        Some(Rows {
            shaper: RowCache::new([&face; 4]),
            atlas: Atlas {
                cache: GlyphCache::new(&device, None).unwrap(),
                fonts: Default::default(),
                next_id: 0,
            },
            batch: Batch::default(),
            identity: Default::default(),
        })
    }

    fn settings() -> Input {
        Input {
            cols: 2,
            rows: 3,
            style: Params {
                width: 10,
                height: 20,
                baseline: 15,
                thickness: 1,
                underline: 1,
                cursor: -1,
                hover_start: -1,
                hover_end: -1,
                foreground: 0xffffff,
                selected_fg: 0xff0000,
                cursor_text: NO_COLOR,
                ..Params::default()
            },
            effects: RowEffects {
                cursor_row: -1,
                echo_row: -1,
                span_row: -1,
                ..RowEffects::default()
            },
            band: Band {
                cell_height: 20.,
                pad_y: 3.,
                ..Band::default()
            },
            ..Input::default()
        }
    }

    fn fill(grid: &mut Grid, fonts: &mut Rows, fail: Option<isize>) -> Vec<isize> {
        let mut requested = vec![];
        while grid.request().source != Source::Done {
            let r = grid.request().row;
            requested.push(r);
            let cells = [
                Cell {
                    ch: b'A' as u32,
                    flags: SELECTED | DEFAULT_BG,
                    ..Cell::default()
                },
                Cell {
                    bg: (r + 3) as u32,
                    ch: 32,
                    ..Cell::default()
                },
            ];
            grid.build(fonts, (Some(r) != fail).then_some((&cells, &[], &[])))
                .unwrap();
        }
        let summary = grid.finish();
        assert!(summary.valid);
        assert_eq!(summary.retry, fail.is_some());
        requested
    }

    #[test]
    fn partial_frames_never_reuse_unbuilt_rows_and_retries_are_local() {
        let Some(mut fonts) = fonts() else { return };
        let mut grid = Grid::default();
        let settings = settings();
        let start = |g: &mut Grid, f: &Rows| g.begin(f, settings, &[], &[], &[]).unwrap();
        assert_eq!(start(&mut grid, &fonts).row, 0);
        grid.build(&mut fonts, None).unwrap();
        assert!(!grid.finish().valid);
        start(&mut grid, &fonts);
        assert_eq!(fill(&mut grid, &mut fonts, Some(1)), [0, 1, 2]);
        assert!(grid.batches[1].glyphs.is_empty());
        assert!(grid.summary.selected);
        start(&mut grid, &fonts);
        assert_eq!(fill(&mut grid, &mut fonts, None), [1]);
        assert_eq!(start(&mut grid, &fonts).source, Source::Done);
        assert!(grid.finish().selected);
        assert_eq!(grid.summary.rebuilt, 0);
    }

    #[test]
    fn a_font_change_or_atlas_wipe_invalidates_every_row() {
        let Some(mut a) = fonts() else { return };
        let mut b = fonts().unwrap();
        let mut grid = Grid::default();
        for font in [&mut a, &mut b] {
            grid.begin(font, settings(), &[], &[], &[]).unwrap();
            assert_eq!(fill(&mut grid, font, None), [0, 1, 2]);
        }
        assert!(b.atlas.cache.reset_gray());
        grid.begin(&b, settings(), &[], &[], &[]).unwrap();
        assert_eq!(fill(&mut grid, &mut b, None), [0, 1, 2]);
        grid.begin(&b, settings(), &[0xaabbcc], &[], &[]).unwrap();
        assert_eq!(fill(&mut grid, &mut b, None), [0, 1, 2]);
    }

    #[test]
    fn moving_rows_reuses_only_valid_source_batches() {
        let Some(mut fonts) = fonts() else { return };
        let mut grid = Grid::default();
        let mut p = settings();
        grid.begin(&fonts, p, &[], &[], &[]).unwrap();
        fill(&mut grid, &mut fonts, None);
        let old = grid.batches[1].glyphs.as_ptr();
        for (shift, dirty, moved) in [(1, 0, 2), (-1, 2, 1)] {
            grid.pending.record(false, shift, 0, p.rows);
            grid.begin(&fonts, p, &[], &[], &[]).unwrap();
            assert_eq!(fill(&mut grid, &mut fonts, None), [dirty]);
            assert_eq!(grid.batches[moved].glyphs.as_ptr(), old);
        }
        p.scroll_y = 1.5;
        p.peek = true;
        grid.begin(&fonts, p, &[], &[], &[]).unwrap();
        assert_eq!(fill(&mut grid, &mut fonts, None), [-1, 0, 1, 2]);
        assert_eq!(grid.summary.rebuilt, 3);
        assert_eq!(grid.batches[1].backgrounds[0].rect[1], 24.5);
        grid.begin(&fonts, settings(), &[], &[], &[]).unwrap();
        assert_eq!(fill(&mut grid, &mut fonts, None), [0, 1, 2]);
        assert_eq!(grid.batches.len(), 3);
    }

    #[test]
    fn editing_a_prediction_rebuilds_its_row_even_without_a_dirty_bit() {
        let Some(mut fonts) = fonts() else { return };
        let mut grid = Grid::default();
        let mut p = settings();
        p.effects.echo_row = 1;
        let mut edit = echo::Edit {
            col: 0,
            scalar: 88,
            underlined: true,
        };
        grid.begin(&fonts, p, &[], &[edit], &[]).unwrap();
        fill(&mut grid, &mut fonts, None);
        let line = grid.batches[1].decorations.last().unwrap();
        assert_eq!(line.color, [1., 0., 0., 0.42]);
        assert_eq!(line.pad0, INVERTIBLE);
        grid.begin(&fonts, p, &[], &[edit], &[]).unwrap();
        assert!(fill(&mut grid, &mut fonts, None).is_empty());
        edit.underlined = false;
        grid.begin(&fonts, p, &[], &[edit], &[]).unwrap();
        assert_eq!(fill(&mut grid, &mut fonts, None), [1]);
        assert!(grid.batches[1].decorations.is_empty());
        grid.begin(&fonts, settings(), &[], &[], &[]).unwrap();
        assert_eq!(fill(&mut grid, &mut fonts, None), [1]);
    }
}
