//! Command decorations use pixel coordinates. Swift supplies the visible
//! rows, occupied prompt columns, and formatted label lengths.

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Grid {
    pad_x: f32,
    pad_y: f32,
    cell_w: f32,
    cell_h: f32,
    scroll_y: f32,
    anchor_y: f32,
    width: f32,
    cols: isize,
}

#[repr(C)]
#[derive(Clone, Copy, Default, PartialEq, Debug)]
pub struct Shape {
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    radius: f32,
    text_x: f32,
}

#[repr(C)]
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Gutter {
    x: f32,
    width: f32,
}

#[repr(C)]
#[derive(Default)]
pub struct Fold {
    strip: Shape,
    max_cols: isize,
}

#[unsafe(no_mangle)]
pub extern "C" fn thurm_command_gutter_layout(pad: f32, viewport: f32) -> Gutter {
    let (left, width) = if pad >= 8. {
        ((pad - 2.5 - 3.).max(1.), 2.5)
    } else if pad >= 3. {
        (pad - 2., 2.)
    } else {
        (0., 2.)
    };
    let x = left.min(viewport.max(0.));
    Gutter {
        x,
        width: ((left + width).min(viewport) - x).max(0.),
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn thurm_command_rail(
    gutter: Gutter,
    top: f32,
    bottom: f32,
    scroll: f32,
    cell_height: f32,
    first: isize,
    last: isize,
) -> Shape {
    let y = top.max(top + scroll + first as f32 * cell_height + 1.);
    let end = bottom.min(top + scroll + last.saturating_add(1) as f32 * cell_height - 1.);
    let h = (end - y).max(0.);
    Shape {
        x: gutter.x,
        y,
        w: gutter.width,
        h,
        radius: gutter.width.min(h) * 0.5,
        text_x: 0.,
    }
}

impl Grid {
    fn row_y(self, row: isize) -> f32 {
        self.pad_y + row as f32 * self.cell_h + self.scroll_y + self.anchor_y
    }
    fn right(self) -> f32 {
        self.width.min(self.pad_x + self.cols as f32 * self.cell_w)
    }
    fn margin(self) -> f32 {
        (self.cell_w * 0.4).round().max(2.)
    }
    fn padding(self, factor: f32) -> f32 {
        (self.cell_w * factor).round().max(4.)
    }
    fn pill(self, row: isize, x: f32, w: f32, pad: f32) -> Shape {
        let h = (self.cell_h - 2.).max(4.);
        Shape {
            x,
            y: self.row_y(row) + (self.cell_h - h) * 0.5,
            w,
            h,
            radius: (h * 0.5).min(self.cell_w.min(self.cell_h) * 0.45),
            text_x: x + pad,
        }
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn thurm_command_badge(
    grid: Grid,
    row: isize,
    scalars: isize,
    occupied_end: isize,
) -> Shape {
    let pad = grid.padding(0.55);
    let w = scalars as f32 * grid.cell_w + pad * 2.;
    let x = grid.right() - grid.margin() - w;
    let min_x = grid.pad_x + occupied_end as f32 * grid.cell_w + (grid.cell_w * 0.5).max(4.);
    if scalars > 0 && x >= min_x && x >= grid.pad_x && x + w <= grid.width {
        grid.pill(row, x, w, pad)
    } else {
        Shape::default()
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn thurm_command_strip(grid: Grid, row: isize) -> Fold {
    let x = grid.pad_x.max(0.);
    let w = grid.right() - x;
    if w <= 0. || grid.cell_w <= 0. {
        return Fold::default();
    }
    let strip = Shape {
        x,
        y: grid.row_y(row) + 0.5,
        w,
        h: (grid.cell_h - 1.).max(1.),
        radius: (grid.cell_w.min(grid.cell_h) * 0.25).min(4.),
        text_x: x,
    };
    let available = w - grid.margin() - grid.padding(0.5) * 2.;
    Fold {
        strip,
        max_cols: (available / grid.cell_w).floor().max(0.) as isize,
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn thurm_command_pill(grid: Grid, row: isize, scalars: isize) -> Shape {
    let left = grid.pad_x.max(0.);
    let pad = grid.padding(0.5);
    let w = (grid.right() - left - grid.margin()).min(scalars as f32 * grid.cell_w + pad * 2.);
    grid.pill(row, left + grid.margin(), w, pad)
}

#[cfg(test)]
mod tests {
    use super::*;
    const GRID: Grid = Grid {
        pad_x: 10.,
        pad_y: 6.,
        cell_w: 10.,
        cell_h: 20.,
        scroll_y: 1.5,
        anchor_y: 2.,
        width: 220.,
        cols: 20,
    };

    #[test]
    fn rail_clips_at_both_edges_and_handles_peek_rows() {
        assert_eq!(
            thurm_command_gutter_layout(0., 1.),
            Gutter { x: 0., width: 1. }
        );
        assert_eq!(
            thurm_command_gutter_layout(4., 20.),
            Gutter { x: 2., width: 2. }
        );
        let gutter = thurm_command_gutter_layout(10., 220.);
        assert_eq!(gutter, Gutter { x: 4.5, width: 2.5 });
        let rail = thurm_command_rail(gutter, 8., 88., 1.5, 20., -1, 3);
        assert_eq!((rail.y, rail.h, rail.radius), (8., 80., 1.25));
        let peek = thurm_command_rail(gutter, 8., 88., 1.5, 20., -1, -1);
        assert_eq!((peek.y, peek.h, peek.radius), (8., 0.5, 0.25));
    }

    #[test]
    fn badge_never_overlaps_prompt() {
        let badge = thurm_command_badge(GRID, 2, 4, 13);
        assert_eq!(
            (badge.x, badge.y, badge.w, badge.h, badge.text_x),
            (154., 50.5, 52., 18., 160.)
        );
        assert_eq!(thurm_command_badge(GRID, 2, 4, 14), Shape::default());
    }

    #[test]
    fn fold_strip_and_pill_respect_clipped_width() {
        let grid = Grid {
            pad_x: -4.,
            width: 60.,
            ..GRID
        };
        let fold = thurm_command_strip(grid, -1);
        assert_eq!(fold.max_cols, 4);
        assert_eq!(
            (fold.strip.x, fold.strip.y, fold.strip.w, fold.strip.h),
            (0., -10., 60., 19.)
        );
        let pill = thurm_command_pill(grid, -1, 4);
        assert_eq!(
            (pill.x, pill.y, pill.w, pill.radius, pill.text_x),
            (4., -9.5, 50., 4.5, 9.)
        );
        assert_eq!(
            thurm_command_strip(Grid { width: 53., ..grid }, 0).max_cols,
            3
        );
    }
}
