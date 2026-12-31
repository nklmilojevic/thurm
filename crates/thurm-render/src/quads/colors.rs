//! Color adjustment in the renderer's sRGB or Display P3 working space.
use super::{Cell, DEFAULT_BG, DIM, Params, SEARCH_FOCUS, SEARCH_MATCH, SELECTED};
use std::sync::LazyLock;

pub(super) fn rgba(c: u32) -> [f32; 4] {
    let [r, g, b] = channels(c);
    [r as f32 / 255., g as f32 / 255., b as f32 / 255., 1.]
}

fn channels(c: u32) -> [u32; 3] {
    [(c >> 16) & 255, (c >> 8) & 255, c & 255]
}
fn rgb([r, g, b]: [u32; 3]) -> u32 {
    r << 16 | g << 8 | b
}

static LINEAR: LazyLock<[f64; 256]> = LazyLock::new(|| {
    std::array::from_fn(|i| {
        let v = i as f64 / 255.;
        if v <= 0.04045 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        }
    })
});

fn linear(c: u32) -> [f64; 3] {
    channels(c).map(|v| LINEAR[v as usize])
}
fn luminance(c: u32, p3: bool) -> f64 {
    let [r, g, b] = linear(c);
    if p3 {
        0.229 * r + 0.6917 * g + 0.0793 * b
    } else {
        0.2126 * r + 0.7152 * g + 0.0722 * b
    }
}

fn oklab(c: u32, p3: bool) -> [f64; 3] {
    let [r, g, b] = linear(c);
    let [r, g, b] = if p3 {
        [
            1.224940176 * r - 0.224940176 * g,
            -0.042056955 * r + 1.042056955 * g,
            -0.019637555 * r - 0.078636046 * g + 1.0982736 * b,
        ]
    } else {
        [r, g, b]
    };
    let l = (0.4122214708 * r + 0.5363325363 * g + 0.0514459929 * b).cbrt();
    let m = (0.2119034982 * r + 0.6806995451 * g + 0.1073969566 * b).cbrt();
    let s = (0.0883024619 * r + 0.2817188376 * g + 0.6299787005 * b).cbrt();
    [
        0.2104542553 * l + 0.793617785 * m - 0.0040720468 * s,
        1.9779984951 * l - 2.428592205 * m + 0.4505937099 * s,
        0.0259040371 * l + 0.7827717662 * m - 0.808675766 * s,
    ]
}

fn contrast(fg: u32, bg: u32, min: f64, p3: bool) -> u32 {
    let lb = luminance(bg, p3);
    let ratio = |x: f64| (x.max(lb) + 0.05) / (x.min(lb) + 0.05);
    if ratio(luminance(fg, p3)) >= min {
        return fg;
    }
    let [dark, light] = [ratio(0.), ratio(1.)];
    let src = channels(fg);
    let toward = |target: u32| {
        let mut found = rgb([target; 3]);
        let (mut lo, mut hi) = (0., 1.);
        for _ in 0..12 {
            let t = (lo + hi) * 0.5;
            let c = rgb(src.map(|v| (v as f64 + (target as f64 - v as f64) * t).round() as u32));
            if ratio(luminance(c, p3)) < min {
                lo = t
            } else {
                found = c;
                hi = t
            }
        }
        found
    };
    let dist = |c| {
        channels(c)
            .into_iter()
            .zip(src)
            .map(|(x, y)| x.abs_diff(y).pow(2))
            .sum::<u32>()
    };
    match (dark >= min, light >= min) {
        (true, true) => {
            let (d, l) = (toward(0), toward(255));
            if dist(l) < dist(d) { l } else { d }
        }
        (true, false) => toward(0),
        (false, true) => toward(255),
        _ => {
            if light > dark {
                0xffffff
            } else {
                0
            }
        }
    }
}

pub(super) struct Colors<'a> {
    pub(super) p: &'a Params,
    palette: &'a [u32],
    lab: Vec<[f64; 3]>,
    dark: bool,
}

impl<'a> Colors<'a> {
    pub fn new(p: &'a Params, palette: &'a [u32]) -> Self {
        Self {
            p,
            palette,
            lab: if p.map_text {
                palette.iter().map(|&v| oklab(v, p.p3)).collect()
            } else {
                Vec::new()
            },
            dark: p.blend && luminance(p.background, p.p3) < 0.5,
        }
    }

    fn blend(&self, c: u32) -> u32 {
        if !self.p.blend || c == self.p.background || self.palette.contains(&c) {
            return c;
        }
        let a = channels(c);
        let b = channels(self.p.background);
        rgb(std::array::from_fn(|i| {
            let m = a[i] * b[i] / 255;
            if self.dark { a[i] + b[i] - m } else { m }
        }))
    }

    pub fn background(&self, c: &Cell) -> Option<u32> {
        if c.has(SEARCH_FOCUS) {
            Some(0xf0883e)
        } else if c.has(SEARCH_MATCH) {
            Some(0xd7ba5a)
        } else if c.has(DEFAULT_BG) {
            None
        } else if c.bg == self.p.foreground {
            Some(c.bg)
        } else {
            Some(self.blend(c.bg))
        }
    }
    pub fn foreground(&self, c: &Cell) -> u32 {
        let p = self.p;
        if c.has(SEARCH_FOCUS | SEARCH_MATCH) {
            return 0x1b1b1b;
        }
        if c.has(SELECTED) {
            return p.selected_fg;
        }
        let mut fg = c.fg;
        if !p.map_text && !p.blend && p.contrast <= 1. {
            return fg;
        }
        if matches!(c.ch,0x2500..=0x259f|0x1fb00..=0x1fbff|0xe0b0..=0xe0d7) {
            return if fg == p.foreground {
                fg
            } else {
                self.blend(fg)
            };
        }
        if !self.lab.is_empty() && !c.has(DIM) && fg != p.background && fg != p.foreground {
            let src = oklab(fg, p.p3);
            let mut best = f64::INFINITY;
            for (lab, color) in self.lab.iter().zip(self.palette) {
                let distance = lab
                    .iter()
                    .zip(src)
                    .map(|(a, b)| (a - b) * (a - b))
                    .sum::<f64>();
                if distance < best {
                    best = distance;
                    fg = *color
                }
            }
        }
        if p.contrast > 1. {
            contrast(
                fg,
                self.background(c).unwrap_or(p.background),
                p.contrast,
                p.p3,
            )
        } else {
            fg
        }
    }
}
