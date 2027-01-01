//! Order-preserving row matching and resize animation strips.
//! Signatures come from the host's visible cells and grapheme clusters.

use std::slice;

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Signature {
    pub full_hash: u64,
    pub prefix_hash: u64,
    pub blank: u8,
    pub prefix_valid: u8,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Layout {
    pub old_height: f32,
    pub new_height: f32,
    pub old_pad: f32,
    pub new_pad: f32,
    pub viewport: f32,
    pub progress: f32,
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq)]
pub struct Strip {
    pub source_top: f32,
    pub dest_top: f32,
    pub height: f32,
    pub opacity: f32,
    pub matched: u8,
}

const MAX_ROWS: usize = u16::MAX as usize;

/// Store an old row index or -1 for each new row. Return false on invalid
/// dimensions or allocation failure so the host can use its fallback.
pub fn match_rows(
    old: &[Signature],
    new: &[Signature],
    width_changed: bool,
    matches: &mut [isize],
) -> bool {
    let (m, n) = (old.len(), new.len());
    if m > MAX_ROWS || n > MAX_ROWS || matches.len() != n {
        return false;
    }
    matches.fill(-1);
    if m == 0 || n == 0 {
        return true;
    }
    let score = |i: usize, j: usize| {
        let (a, b) = (old[i], new[j]);
        if a.blank != 0 || b.blank != 0 {
            return 0;
        }
        let penalty = i.abs_diff(j).min(999) as u32;
        if a.full_hash == b.full_hash {
            1_000_000 - penalty
        } else if width_changed
            && a.prefix_valid != 0
            && b.prefix_valid != 0
            && a.prefix_hash == b.prefix_hash
        {
            200_000 - penalty
        } else {
            0
        }
    };
    if m > 256 || n > 256 {
        // Tall grids only search the next 64 unused old rows. Keep the
        // earlier candidate when two distances tie.
        let mut start = 0;
        for (j, index) in matches.iter_mut().enumerate() {
            let mut best = 0;
            for i in start..m.min(start + 64) {
                let s = score(i, j);
                if s > best {
                    best = s;
                    *index = i as isize;
                }
            }
            if best > 0 {
                start = *index as usize + 1;
            }
        }
        return true;
    }

    // Weighted longest common subsequence. At most 256 full matches fit
    // in u32. The extra row and column are the zero-valued suffixes.
    let stride = n + 1;
    let size = (m + 1) * stride;
    let mut dp = Vec::<u32>::new();
    if dp.try_reserve_exact(size).is_err() {
        return false;
    }
    dp.resize(size, 0);
    for i in (0..m).rev() {
        for j in (0..n).rev() {
            let p = i * stride + j;
            dp[p] = dp[p + stride]
                .max(dp[p + 1])
                .max(score(i, j) + dp[p + stride + 1]);
        }
    }
    let (mut i, mut j) = (0, 0);
    while i < m && j < n {
        let p = i * stride + j;
        let s = score(i, j);
        // Prefer a match on ties, then skipping the old row.
        if s > 0 && dp[p] == s + dp[p + stride + 1] {
            matches[j] = i as isize;
            i += 1;
            j += 1;
        } else if dp[p + stride] >= dp[p + 1] {
            i += 1;
        } else {
            j += 1;
        }
    }
    true
}

/// Paint padding and fading rows before sliding rows so matches stay visible.
/// Reserve two extra slots for the top and bottom padding.
pub fn plan(matches: &[isize], layout: Layout, out: &mut [Strip]) -> Option<usize> {
    let Layout {
        old_height,
        new_height,
        old_pad,
        new_pad,
        viewport,
        progress,
    } = layout;
    if matches.len() > MAX_ROWS || out.len() < matches.len() + 2 {
        return None;
    }
    if matches.is_empty() || !(new_height > 0. && viewport > 0.) {
        return Some(0);
    }
    let t = if progress.is_nan() {
        0.
    } else {
        progress.clamp(0., 1.)
    };
    let can_slide = old_height > 0.;
    let reveal = t * t * (3. - 2. * t);
    let mut n = 0;
    let mut fixed = |top: f32, height: f32, opacity: f32| {
        out[n] = Strip {
            source_top: top,
            dest_top: top,
            height,
            opacity,
            matched: 0,
        };
        n += 1;
    };
    if new_pad > 0. {
        fixed(0., new_pad.min(viewport), 1.);
    }
    let top = |row: usize| new_pad + row as f32 * new_height;
    for (row, &old) in matches.iter().enumerate() {
        if old < 0 || !can_slide {
            fixed(top(row), new_height, reveal);
        }
    }
    let bottom = top(matches.len()).max(0.);
    if bottom < viewport {
        fixed(bottom, viewport - bottom, 1.);
    }
    if can_slide {
        for (row, &old) in matches.iter().enumerate() {
            if old < 0 {
                continue;
            }
            let source_top = top(row);
            let start = old_pad + old as f32 * old_height;
            out[n] = Strip {
                source_top,
                dest_top: start + (source_top - start) * t,
                height: new_height,
                opacity: 1.,
                matched: 1,
            };
            n += 1;
        }
    }
    Some(n)
}

// The C bridge accepts initialized disjoint buffers, borrowed for one call.
// Validate alignment and the terminal row bound before constructing slices.
fn valid<T>(ptr: *const T, len: usize) -> bool {
    len <= MAX_ROWS && !ptr.is_null() && ptr.is_aligned()
}

#[unsafe(no_mangle)]
unsafe extern "C" fn thurm_reflow_match(
    old: *const Signature,
    m: usize,
    new: *const Signature,
    n: usize,
    width_changed: bool,
    out: *mut isize,
    capacity: usize,
) -> bool {
    if capacity < n || !valid(old, m) || !valid(new, n) || !valid(out, n) {
        return false;
    }
    // SAFETY: The caller lends m and n signatures and n writable indices.
    unsafe {
        match_rows(
            slice::from_raw_parts(old, m),
            slice::from_raw_parts(new, n),
            width_changed,
            slice::from_raw_parts_mut(out, n),
        )
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn thurm_reflow_plan(
    matches: *const isize,
    n: usize,
    layout: Layout,
    out: *mut Strip,
    capacity: usize,
) -> isize {
    if !valid(matches, n) || capacity < n + 2 || out.is_null() || !out.is_aligned() {
        return -1;
    }
    // SAFETY: The caller lends n indices and at least n+2 writable strips.
    unsafe {
        plan(
            slice::from_raw_parts(matches, n),
            layout,
            slice::from_raw_parts_mut(out, n + 2),
        )
    }
    .map_or(-1, |len| len as isize)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(hash: u64) -> Signature {
        Signature {
            full_hash: hash,
            prefix_hash: hash / 10,
            blank: 0,
            prefix_valid: 1,
        }
    }

    #[test]
    fn swift_match_order_blanks_and_wrapped_prefixes() {
        let blank = Signature {
            blank: 1,
            ..row(30)
        };
        let old = [row(10), row(20), blank, row(40)];
        let new = [row(20), row(10), blank, row(41)];
        let mut indices = [-1; 4];
        assert!(match_rows(&old, &new, false, &mut indices));
        // Equal-scoring crossed matches skip an old row first.
        assert_eq!(indices, [1, -1, -1, -1]);
        assert!(match_rows(&old, &new, true, &mut indices));
        assert_eq!(indices, [1, -1, -1, 3]);
        let short = Signature {
            prefix_valid: 0,
            ..row(41)
        };
        assert!(match_rows(&old, &[short], true, &mut indices[..1]));
        assert_eq!(indices[0], -1);
    }

    #[test]
    fn swift_greedy_window_starts_at_257_rows() {
        let old: Vec<_> = (0..257).map(row).collect();
        let new = [row(64), row(63), row(64)];
        let mut indices = [0; 3];
        assert!(match_rows(&old[..256], &new[..1], false, &mut indices[..1]));
        assert_eq!(indices[0], 64);
        assert!(match_rows(&old, &new, false, &mut indices));
        assert_eq!(indices, [-1, 63, 64]);
        let mut tall = [-1; 257];
        assert!(match_rows(&old[..256], &old, false, &mut tall));
        assert_eq!(tall[255..], [255, -1]);
    }

    #[test]
    fn swift_padding_and_fades_precede_moving_rows() {
        let layout = Layout {
            old_height: 10.,
            new_height: 12.,
            old_pad: 2.,
            new_pad: 4.,
            viewport: 50.,
            progress: 0.25,
        };
        let mut strips = [Strip::default(); 5];
        let indices = [1, -1, 2];
        assert_eq!(plan(&indices, layout, &mut strips[..4]), None);
        assert_eq!(plan(&indices, layout, &mut strips), Some(5));
        assert_eq!(
            strips.map(|s| (s.source_top, s.dest_top, s.height, s.opacity, s.matched)),
            [
                (0., 0., 4., 1., 0),
                (16., 16., 12., 0.15625, 0),
                (40., 40., 10., 1., 0),
                (4., 10., 12., 1., 1),
                (28., 23.5, 12., 1., 1),
            ]
        );
    }
}
