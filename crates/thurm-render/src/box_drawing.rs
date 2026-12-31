//! Pixel geometry for Unicode box drawing and block elements.

/// Pixel coordinates relative to the cell's top-left corner.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BoxRect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    pub alpha: f32,
    /// Quarter-circle radius, stroke width, and center x/y relative to this rectangle.
    pub arc: Option<[f32; 4]>,
}

impl BoxRect {
    fn solid(x: i32, y: i32, w: i32, h: i32) -> Self {
        Self {
            x,
            y,
            w,
            h,
            alpha: 1.0,
            arc: None,
        }
    }
}

/// Whether to skip font shaping. The three diagonals use the font.
pub fn is_procedural(ch: u32) -> bool {
    matches!(ch, 0x2500..=0x2570 | 0x2574..=0x259f)
}

/// Emit at most eight rectangles in paint order for a cell measured in pixels.
/// `light` is the requested light stroke width. Cache by scalar and cell metrics.
pub fn rects(ch: u32, width: u16, height: u16, light: u16) -> Vec<BoxRect> {
    if width == 0 || height == 0 || !is_procedural(ch) {
        return Vec::new();
    }
    let (w, h) = (i32::from(width), i32::from(height));
    let t = i32::from(light).min(w.min(h) / 5).max(1);
    match ch {
        0x2580..=0x259f => blocks(ch, w, h),
        0x256d..=0x2570 => corner(ch, w, h, t),
        0x2504..=0x2507 => dashes(ch, w, h, t, 3),
        0x2508..=0x250b => dashes(ch, w, h, t, 4),
        0x254c..=0x254f => dashes(ch, w, h, t, 2),
        _ => lines(ARMS[(ch - 0x2500) as usize], w, h, t),
    }
}

// Each hex digit is an arm weight in clockwise order from up.
// 0 absent, 1 light, 2 heavy, 3 double. Zero entries take a separate path.
#[rustfmt::skip]
const ARMS: [u16; 128] = [
    0x0101, 0x0202, 0x1010, 0x2020, 0x0000, 0x0000, 0x0000, 0x0000, // U+2500
    0x0000, 0x0000, 0x0000, 0x0000, 0x0110, 0x0210, 0x0120, 0x0220, // U+2508
    0x0011, 0x0012, 0x0021, 0x0022, 0x1100, 0x1200, 0x2100, 0x2200, // U+2510
    0x1001, 0x1002, 0x2001, 0x2002, 0x1110, 0x1210, 0x2110, 0x1120, // U+2518
    0x2120, 0x2210, 0x1220, 0x2220, 0x1011, 0x1012, 0x2011, 0x1021, // U+2520
    0x2021, 0x2012, 0x1022, 0x2022, 0x0111, 0x0112, 0x0211, 0x0212, // U+2528
    0x0121, 0x0122, 0x0221, 0x0222, 0x1101, 0x1102, 0x1201, 0x1202, // U+2530
    0x2101, 0x2102, 0x2201, 0x2202, 0x1111, 0x1112, 0x1211, 0x1212, // U+2538
    0x2111, 0x1121, 0x2121, 0x2112, 0x2211, 0x1122, 0x1221, 0x2212, // U+2540
    0x1222, 0x2122, 0x2221, 0x2222, 0x0000, 0x0000, 0x0000, 0x0000, // U+2548
    0x0303, 0x3030, 0x0310, 0x0130, 0x0330, 0x0013, 0x0031, 0x0033, // U+2550
    0x1300, 0x3100, 0x3300, 0x1003, 0x3001, 0x3003, 0x1310, 0x3130, // U+2558
    0x3330, 0x1013, 0x3031, 0x3033, 0x0313, 0x0131, 0x0333, 0x1303, // U+2560
    0x3101, 0x3303, 0x1313, 0x3131, 0x3333, 0x0110, 0x0011, 0x1001, // U+2568
    0x1100, 0x0000, 0x0000, 0x0000, 0x0001, 0x1000, 0x0100, 0x0010, // U+2570
    0x0002, 0x2000, 0x0200, 0x0020, 0x0201, 0x1020, 0x0102, 0x2010, // U+2578
];

fn lines(arms: u16, w: i32, h: i32, t: i32) -> Vec<BoxRect> {
    let [up, right, down, left] = [12, 8, 4, 0].map(|shift| i32::from((arms >> shift) & 0xf));
    let mut out = Vec::with_capacity(4);
    // Draw left/right first, then transpose both axes for up/down.
    axis(w, h, [left, right], [up, down], t, |x, y, width, height| {
        out.push(BoxRect::solid(x, y, width, height));
    });
    axis(h, w, [up, down], [left, right], t, |y, x, height, width| {
        out.push(BoxRect::solid(x, y, width, height));
    });
    out
}

/// Draw both arms along one axis. A double arm has two strokes separated
/// by a light-width gap, so its total span is three times the light width.
fn axis(
    length: i32,
    breadth: i32,
    arms: [i32; 2],
    crossing: [i32; 2],
    t: i32,
    mut emit: impl FnMut(i32, i32, i32, i32),
) {
    let center = length / 2;
    let span = crossing[0].max(crossing[1]) * t;
    let start = center - span / 2;
    for (i, weight) in arms.into_iter().enumerate() {
        if weight == 0 {
            continue;
        }
        let edge = if i == 0 { 0 } else { length };
        let full = if i == 0 { start + span.max(1) } else { start };
        let offset = breadth / 2 - weight * t / 2;
        let mut stroke = |end: i32, pos: i32, thickness: i32| {
            let x = edge.min(end).max(0);
            let y = pos.max(0);
            let width = edge.max(end).min(length) - x;
            let height = (pos + thickness).min(breadth) - y;
            if width > 0 && height > 0 {
                emit(x, y, width, height);
            }
        };
        if weight == 3 {
            // Each stroke joins its own perpendicular arm. Stop at the
            // nearer stroke of a double crossing to keep its central gap.
            for (pos, cross) in [offset, offset + 2 * t].into_iter().zip(crossing) {
                let near = center - cross * t / 2;
                let end = match (cross, i) {
                    (0, _) => full,
                    (3, 0) => near + t,
                    (3, _) => near + 2 * t,
                    (_, 0) => near + cross * t,
                    _ => near,
                };
                stroke(end, pos, t);
            }
        } else {
            let end = if crossing == [3, 3] && arms[1 - i] == 0 {
                start + if i == 0 { t } else { 2 * t }
            } else {
                full
            };
            stroke(end, offset, weight * t);
        }
    }
}

// Each group of four scalars encodes heavy in bit 0 and vertical in bit 1.
fn dashes(ch: u32, w: i32, h: i32, t: i32, count: i32) -> Vec<BoxRect> {
    let vertical = ch & 2 != 0;
    let thickness = if ch & 1 == 0 { t } else { 2 * t };
    let length = if vertical { h } else { w };
    let mut out = Vec::with_capacity(count as usize);
    for i in 0..count {
        let a = length * i / count;
        let b = length * (i + 1) / count;
        let gap = ((b - a) / 3).max(1);
        let start = a + gap / 2;
        let size = b - a - gap;
        if size > 0 {
            out.push(if vertical {
                BoxRect::solid(w / 2 - thickness / 2, start, thickness, size)
            } else {
                BoxRect::solid(start, h / 2 - thickness / 2, size, thickness)
            });
        }
    }
    out
}

fn corner(ch: u32, w: i32, h: i32, t: i32) -> Vec<BoxRect> {
    let radius = w.min(h) as f32 / 2.0;
    let half = t as f32 / 2.0;
    // Match straight strokes on odd cell and stroke widths. The arc's
    // bounding box includes one extra pixel for antialiasing.
    let bounds = |length: i32, positive: bool| {
        let start = length / 2 - t / 2;
        let line = start as f32 + half;
        let (center, lo, hi) = if positive {
            (line + radius, line - half - 1.0, line + radius)
        } else {
            (line - radius, line - radius, line + half + 1.0)
        };
        let lo = (lo.floor() as i32).clamp(0, length);
        let hi = (hi.ceil() as i32).clamp(0, length);
        let end = (center.round() as i32).clamp(0, length);
        let arm = if positive {
            (end, length - end)
        } else {
            (0, end)
        };
        (lo, hi - lo, center - lo as f32, start, arm)
    };
    let (x, width, cx, vx, (hx, hw)) = bounds(w, matches!(ch, 0x256d | 0x2570));
    let (y, height, cy, hy, (vy, vh)) = bounds(h, matches!(ch, 0x256d | 0x256e));
    let mut out = Vec::with_capacity(3);
    if width > 0 && height > 0 {
        out.push(BoxRect {
            arc: Some([radius, t as f32, cx, cy]),
            ..BoxRect::solid(x, y, width, height)
        });
    }
    if hw > 0 {
        out.push(BoxRect::solid(hx, hy, hw, t));
    }
    if vh > 0 {
        out.push(BoxRect::solid(vx, vy, t, vh));
    }
    out
}

fn blocks(ch: u32, w: i32, h: i32) -> Vec<BoxRect> {
    let hx = (w + 1) / 2;
    let hy = (h + 1) / 2;
    let eighths = |length: i32, n: u32| (length * n as i32 + 4) / 8;
    let rect = match ch {
        0x2580 => BoxRect::solid(0, 0, w, hy),
        0x2581..=0x2588 => {
            let size = eighths(h, ch - 0x2580);
            BoxRect::solid(0, h - size, w, size)
        }
        0x2589..=0x258f => BoxRect::solid(0, 0, eighths(w, 0x2590 - ch), h),
        0x2590 => BoxRect::solid(hx, 0, w - hx, h),
        0x2591..=0x2593 => BoxRect {
            alpha: (ch - 0x2590) as f32 / 4.0,
            ..BoxRect::solid(0, 0, w, h)
        },
        0x2594 => BoxRect::solid(0, 0, w, eighths(h, 1).max(1)),
        0x2595 => {
            let size = eighths(w, 1).max(1);
            BoxRect::solid(w - size, 0, size, h)
        }
        _ => {
            // Bits in reading order, upper left first.
            let mask = [4, 8, 1, 13, 9, 7, 11, 2, 6, 14][(ch - 0x2596) as usize];
            let mut out = Vec::with_capacity(3);
            for i in 0..4 {
                if mask & (1 << i) != 0 {
                    let (x, width) = if i & 1 == 0 { (0, hx) } else { (hx, w - hx) };
                    let (y, height) = if i & 2 == 0 { (0, hy) } else { (hy, h - hy) };
                    out.push(BoxRect::solid(x, y, width, height));
                }
            }
            return out;
        }
    };
    vec![rect]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn covered(rects: &[BoxRect], x: i32, y: i32) -> bool {
        rects
            .iter()
            .any(|r| (r.x..r.x + r.w).contains(&x) && (r.y..r.y + r.h).contains(&y))
    }

    #[test]
    fn joins_reach_the_same_edge_pixels_as_adjacent_lines() {
        for (w, h, t) in [(9, 17, 1), (12, 24, 2), (15, 21, 3)] {
            for (join, horizontal, vertical) in [('┼', '─', '│'), ('╂', '─', '┃'), ('╬', '═', '║')]
            {
                let cross = rects(join as u32, w, h, t);
                let row = rects(horizontal as u32, w, h, t);
                let column = rects(vertical as u32, w, h, t);
                let (right, bottom) = (i32::from(w) - 1, i32::from(h) - 1);
                for y in 0..=bottom {
                    assert_eq!(covered(&cross, right, y), covered(&row, 0, y));
                    assert_eq!(covered(&cross, 0, y), covered(&row, right, y));
                }
                for x in 0..=right {
                    assert_eq!(covered(&cross, x, bottom), covered(&column, x, 0));
                    assert_eq!(covered(&cross, x, 0), covered(&column, x, bottom));
                }
            }
        }
    }

    #[test]
    fn double_strokes_leave_a_gap_at_junctions() {
        for ch in ['╬', '╢', '╟', '╤', '╧'] {
            assert!(!covered(&rects(ch as u32, 12, 24, 2), 6, 12));
        }
    }

    #[test]
    fn rounded_corner_preserves_half_pixel_center_and_tangent() {
        let parts = rects('╭' as u32, 9, 18, 1);
        assert_eq!(
            parts,
            [
                BoxRect {
                    arc: Some([4.5, 1.0, 6.0, 6.0]),
                    ..BoxRect::solid(3, 8, 6, 6)
                },
                BoxRect::solid(4, 14, 1, 4)
            ]
        );
    }

    #[test]
    fn odd_quadrants_tile_without_overlap_and_shades_preserve_alpha() {
        let a = rects('▚' as u32, 9, 17, 1);
        let b = rects('▞' as u32, 9, 17, 1);
        for x in 0..9 {
            for y in 0..17 {
                assert_ne!(covered(&a, x, y), covered(&b, x, y));
            }
        }
        for (ch, alpha) in [('░', 0.25), ('▒', 0.5), ('▓', 0.75)] {
            assert_eq!(rects(ch as u32, 9, 17, 1)[0].alpha, alpha);
        }
    }

    #[test]
    fn unsupported_scalars_use_font_shaping() {
        for ch in [0, 0x24ff, 0x2571, 0x2572, 0x2573, 0x25a0, u32::MAX] {
            assert!(!is_procedural(ch));
            assert!(rects(ch, 9, 17, 1).is_empty());
        }
    }

    #[test]
    fn geometry_stays_bounded_for_extreme_metrics() {
        for ch in 0x2500..=0x259f {
            assert!(rects(ch, 0, 1, 1).is_empty());
            assert!(rects(ch, 1, 0, 1).is_empty());
            assert_eq!(rects(ch, 12, 21, u16::MAX), rects(ch, 12, 21, 2));
            assert_eq!(rects(ch, 12, 21, 0), rects(ch, 12, 21, 1));
            for (w, h) in [(2, 2), (3, 7), (16, 32), (u16::MAX, u16::MAX)] {
                let parts = rects(ch, w, h, u16::MAX);
                assert!(parts.len() <= 8);
                if w >= 16 {
                    assert_eq!(!parts.is_empty(), is_procedural(ch));
                }
                for r in parts {
                    assert!(r.x >= 0 && r.y >= 0 && r.w >= 0 && r.h >= 0);
                    assert!(r.x + r.w <= i32::from(w) && r.y + r.h <= i32::from(h));
                }
            }
        }
        // A heavy dash on a one-pixel axis intentionally straddles the cell.
        assert_eq!(rects('┅' as u32, 9, 1, 1)[0], BoxRect::solid(0, -1, 2, 2));
        assert_eq!(rects('▁' as u32, 1, 1, 1), [BoxRect::solid(0, 1, 1, 0)]);
    }
}
