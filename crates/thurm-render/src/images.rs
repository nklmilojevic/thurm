//! Bounded, incremental filtering of straight-alpha RGBA8 Kitty images.

#[cfg(any(target_os = "macos", target_os = "ios"))]
mod metal;

const MAX_SIDE: usize = 16_384;
const BAND_BYTES: usize = 1 << 20;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Size {
    width: usize,
    height: usize,
}

impl Size {
    pub fn new(width: usize, height: usize) -> Option<Self> {
        ((1..=MAX_SIDE).contains(&width) && (1..=MAX_SIDE).contains(&height))
            .then_some(Self { width, height })
    }

    pub fn dimensions(self) -> (usize, usize) {
        (self.width, self.height)
    }

    pub fn bytes(self) -> usize {
        self.width * self.height * 4
    }

    /// Fit the image to both limits. A one-pixel-wide or tall strip can
    /// exceed the byte cap after clamping the shorter side to one pixel.
    pub fn target(self, max_dim: usize, max_bytes: usize) -> Option<Self> {
        if max_dim == 0 || max_bytes < 4 {
            return None;
        }
        let longest = self.width.max(self.height);
        if longest <= max_dim && self.bytes() <= max_bytes {
            return Some(self);
        }
        let scale =
            (max_dim as f64 / longest as f64).min((max_bytes as f64 / self.bytes() as f64).sqrt());
        let fit = |n| ((n as f64 * scale) as usize).clamp(1, max_dim);
        let mut width = fit(self.width);
        let mut height = fit(self.height);
        if width * height > max_bytes / 4 {
            if width >= height {
                width = max_bytes / 4 / height;
            } else {
                height = max_bytes / 4 / width;
            }
        }
        Self::new(width, height)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Progress {
    pub next_row: usize,
    pub remaining: usize,
}

/// The source pixels touched by one output coordinate, including both
/// partially covered edges. Count shared edge pixels again on each visit.
fn footprint(i: usize, src: usize, dst: usize) -> std::ops::Range<usize> {
    (i * src / dst)..((i + 1) * src).div_ceil(dst)
}

fn overlap(i: usize, src: usize, j: usize, dst: usize) -> u64 {
    (((i + 1) * src).min((j + 1) * dst) - (i * src).max(j * dst)) as u64
}

fn filter_row(src: &[u8], from: Size, to: Size, y: usize, out: &mut [u8]) {
    let area = (from.width * from.height) as u64;
    let rows = footprint(y, from.height, to.height);
    for (x, pixel) in out.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        let cols = footprint(x, from.width, to.width);
        let mut rgb = [0_u64; 3];
        let mut alpha = 0_u64;
        for sy in rows.clone() {
            let wy = overlap(y, from.height, sy, to.height);
            let offset = sy * from.width;
            let strip = &src[(offset + cols.start) * 4..(offset + cols.end) * 4];
            for (sx, p) in cols.clone().zip(strip.as_chunks::<4>().0) {
                let weight = overlap(x, from.width, sx, to.width) * wy * u64::from(p[3]);
                alpha += weight;
                for c in 0..3 {
                    rgb[c] += weight * u64::from(p[c]);
                }
            }
        }
        // The sum of area weights is src.width * src.height. Even after
        // multiplying by both alpha and color this fits in 44 bits.
        // Fully transparent samples also have zero weighted color.
        for c in 0..3 {
            pixel[c] = ((rgb[c] + alpha / 2) / alpha.max(1)) as u8;
        }
        pixel[3] = ((alpha + area / 2) / area) as u8;
    }
}

/// Filter as many complete rows as the source-pixel budget allows.
/// Each upload receives the first destination row and tightly packed pixels.
/// Validation and scratch allocation finish before the first upload.
pub fn downsample(
    src: &[u8],
    from: Size,
    to: Size,
    mut progress: Progress,
    mut upload: impl FnMut(usize, &[u8]),
) -> Option<Progress> {
    if src.len() != from.bytes()
        || to.width > from.width
        || to.height > from.height
        || progress.next_row > to.height
    {
        return None;
    }
    let visits: usize = (0..to.width)
        .map(|x| footprint(x, from.width, to.width).len())
        .sum();
    let first = progress.next_row;
    while progress.next_row < to.height {
        let cost = visits * footprint(progress.next_row, from.height, to.height).len();
        if cost > progress.remaining {
            break;
        }
        progress.remaining -= cost;
        progress.next_row += 1;
    }
    let stride = to.width * 4;
    let rows = (progress.next_row - first).min(BAND_BYTES / stride);
    if rows == 0 {
        return Some(progress);
    }
    let mut scratch = Vec::new();
    scratch.try_reserve_exact(rows * stride).ok()?;
    scratch.resize(rows * stride, 0);
    for start in (first..progress.next_row).step_by(rows) {
        let len = rows.min(progress.next_row - start) * stride;
        for (i, row) in scratch[..len].chunks_exact_mut(stride).enumerate() {
            filter_row(src, from, to, start + i, row);
        }
        upload(start, &scratch[..len]);
    }
    Some(progress)
}

/// Metadata only. The host retains ownership of the cached and pending textures.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Resident {
    pub key: isize,
    pub bytes: isize,
    pub last_used: f64,
}

/// Use the caller's output as sorting scratch while the image cache is locked.
/// The output prefix contains the chosen keys, in eviction order.
pub fn evictions(
    adding: isize,
    resident: &[Resident],
    cap: isize,
    now: f64,
    keys: &mut [isize],
) -> Option<usize> {
    select_evictions(adding, resident.len(), cap, now, keys, |i| resident[i])
}

fn select_evictions(
    adding: isize,
    count: usize,
    cap: isize,
    now: f64,
    keys: &mut [isize],
    resident: impl Fn(usize) -> Resident,
) -> Option<usize> {
    if adding < 0 || adding > cap || keys.len() < count {
        return None;
    }
    let mut total = adding;
    let mut protected = adding;
    for i in 0..count {
        let item = resident(i);
        if item.bytes < 0 {
            return None;
        }
        total = total.checked_add(item.bytes)?;
        if item.last_used < now {
            continue;
        }
        // Current, future, and unordered timestamps all stay resident.
        protected = protected.checked_add(item.bytes)?;
    }
    if protected > cap {
        return None;
    }
    if total <= cap {
        return Some(0);
    }
    let mut eligible = 0;
    for i in 0..count {
        if resident(i).last_used < now {
            keys[eligible] = i as isize;
            eligible += 1;
        }
    }
    let indices = &mut keys[..eligible];
    // Filtering excluded NaN. Break ties by source position, including
    // equal timestamps with different zero signs, as Swift's stable sort does.
    indices.sort_unstable_by(|&a, &b| {
        resident(a as usize)
            .last_used
            .partial_cmp(&resident(b as usize).last_used)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(a.cmp(&b))
    });
    for (i, slot) in indices.iter_mut().enumerate() {
        let item = resident(*slot as usize);
        *slot = item.key;
        total -= item.bytes;
        if total <= cap {
            return Some(i + 1);
        }
    }
    None
}

const MAX_RESIDENTS: usize = 262_144;

#[unsafe(no_mangle)]
unsafe extern "C" fn thurm_render_image_evictions(
    adding: isize,
    resident: *const Resident,
    count: usize,
    cap: isize,
    now: f64,
    keys: *mut isize,
) -> isize {
    if count == 0 {
        return if adding >= 0 && adding <= cap { 0 } else { -1 };
    }
    if count > MAX_RESIDENTS
        || resident.is_null()
        || !resident.is_aligned()
        || keys.is_null()
        || !keys.is_aligned()
    {
        return -1;
    }
    // SAFETY: Swift lends disjoint initialized arrays of count elements.
    // The count cap bounds both slice sizes even on 32-bit targets.
    unsafe {
        evictions(
            adding,
            std::slice::from_raw_parts(resident, count),
            cap,
            now,
            std::slice::from_raw_parts_mut(keys, count),
        )
    }
    .map_or(-1, |n| n as isize)
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct TextureEntry {
    bytes: isize,
    last_used: f64,
    pending: bool,
    pinned: bool,
    matches: bool,
}

#[repr(C)]
#[derive(Debug, PartialEq)]
struct Reservation {
    count: isize,
    delta: isize,
    pin_replacement: bool,
}

fn reserve(
    bytes: isize,
    reserved: isize,
    entries: &[TextureEntry],
    cap: isize,
    now: f64,
    indices: &mut [isize],
) -> Option<Reservation> {
    if bytes < 0 || reserved < 0 {
        return None;
    }
    let adding = bytes.checked_add(reserved)?;
    let mut replacing = None;
    for (i, entry) in entries.iter().enumerate() {
        if entry.bytes < 0 {
            return None;
        }
        if entry.matches && !entry.pending && !entry.pinned {
            if replacing.is_some() {
                return None;
            }
            replacing = Some(i);
        }
    }
    let count = select_evictions(adding, entries.len(), cap, now, indices, |i| {
        let entry = entries[i];
        // A replacement retains its old texture until commit. Checked-out
        // downscales and already pinned images stay protected at full cost.
        let credit = replacing == Some(i);
        Resident {
            key: i as isize,
            bytes: if credit { 0 } else { entry.bytes },
            last_used: if credit || entry.pinned {
                f64::INFINITY
            } else {
                entry.last_used
            },
        }
    })?;
    Some(Reservation {
        count: count as isize,
        delta: (bytes - replacing.map_or(0, |i| entries[i].bytes)).max(0),
        pin_replacement: replacing.is_some(),
    })
}

#[unsafe(no_mangle)]
unsafe extern "C" fn thurm_render_image_reserve(
    bytes: isize,
    reserved: isize,
    entries: *const TextureEntry,
    count: usize,
    cap: isize,
    now: f64,
    indices: *mut isize,
) -> Reservation {
    let reject = Reservation {
        count: -1,
        delta: 0,
        pin_replacement: false,
    };
    if count == 0 {
        return reserve(bytes, reserved, &[], cap, now, &mut []).unwrap_or(reject);
    }
    if count > MAX_RESIDENTS
        || entries.is_null()
        || !entries.is_aligned()
        || indices.is_null()
        || !indices.is_aligned()
    {
        return reject;
    }
    // SAFETY: Swift lends disjoint initialized arrays for the duration of
    // this call under its cache lock. The count limit bounds both slices.
    let (entries, indices) = unsafe {
        (
            std::slice::from_raw_parts(entries, count),
            std::slice::from_raw_parts_mut(indices, count),
        )
    };
    reserve(bytes, reserved, entries, cap, now, indices).unwrap_or(reject)
}

#[cfg(test)]
mod tests;
