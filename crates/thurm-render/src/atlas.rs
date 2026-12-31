//! Core Graphics glyph rasters and append-only, shader-readable Metal atlases.

use objc2::{Message, rc::Retained, runtime::ProtocolObject};
use objc2_core_foundation::{CFRetained, CGPoint, CGRect};
use objc2_core_graphics::{
    CGBitmapContextCreate, CGColorSpace, CGContext, CGImageAlphaInfo, CGImageByteOrderInfo,
    kCGColorSpaceLinearGray, kCGColorSpaceSRGB,
};
use objc2_core_text::{CTFont, CTFontOrientation};
use objc2_metal::{
    MTLDevice, MTLOrigin, MTLPixelFormat, MTLRegion, MTLSize, MTLStorageMode, MTLTexture,
    MTLTextureDescriptor, MTLTextureUsage,
};
use std::{collections::HashMap, ptr::NonNull};

const SIDE: usize = 1024;
const MAX_HEIGHT: usize = if cfg!(target_os = "ios") { 4096 } else { 8192 };
// Empty glyphs consume no texels, so the texture dimensions alone cannot bound the map.
const MAX_ENTRIES: usize = 65_536;
type Device = ProtocolObject<dyn MTLDevice>;
type Texture = ProtocolObject<dyn MTLTexture>;

/// Cell metrics in pixels. The baseline is measured down from the top.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct CellBox {
    pub width: u16,
    pub height: u16,
    pub baseline: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct Key {
    font_id: usize,
    glyph: u16,
    fit: Option<(CellBox, u8)>,
}

/// Texel rectangle and placement relative to the pen, with positive top upwards.
/// A zero-sized entry denotes a glyph that never draws at this size.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct GlyphEntry {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    pub left: f32,
    pub top: f32,
    pub color: bool,
}

#[derive(Clone, Copy)]
struct Shelf {
    x: usize,
    y: usize,
    height: usize,
}

impl Shelf {
    const START: Self = Self {
        x: 1,
        y: 1,
        height: 0,
    };
}

struct Atlas {
    texture: Option<Retained<Texture>>,
    height: usize,
    shelf: Shelf,
    epoch: u64,
    entries: HashMap<Key, GlyphEntry>,
    space: CFRetained<CGColorSpace>,
    color: bool,
    #[cfg(test)]
    fail_texture: bool,
    #[cfg(test)]
    fail_context: bool,
}

fn region(x: usize, y: usize, width: usize, height: usize) -> MTLRegion {
    MTLRegion {
        origin: MTLOrigin { x, y, z: 0 },
        size: MTLSize {
            width,
            height,
            depth: 1,
        },
    }
}

impl Atlas {
    fn new(color: bool) -> Option<Self> {
        // SAFETY: Both exported names are immutable Core Graphics constants.
        let space = if color {
            CGColorSpace::with_name(Some(unsafe { kCGColorSpaceSRGB }))
                .or_else(CGColorSpace::new_device_rgb)
        } else {
            CGColorSpace::with_name(Some(unsafe { kCGColorSpaceLinearGray }))
                .or_else(CGColorSpace::new_device_gray)
        }?;
        Some(Self {
            texture: None,
            height: SIDE,
            shelf: Shelf::START,
            epoch: 0,
            entries: HashMap::new(),
            space,
            color,
            #[cfg(test)]
            fail_texture: false,
            #[cfg(test)]
            fail_context: false,
        })
    }

    fn bpp(&self) -> usize {
        if self.color { 4 } else { 1 }
    }

    fn allocate(&self, device: &Device, height: usize) -> Option<Retained<Texture>> {
        #[cfg(test)]
        if self.fail_texture {
            return None;
        }
        let format = if self.color {
            MTLPixelFormat::BGRA8Unorm
        } else {
            MTLPixelFormat::R8Unorm
        };
        // SAFETY: Positive dimensions bounded by SIDE and MAX_HEIGHT, one non-mipmapped level.
        let desc = unsafe {
            MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
                format, SIDE, height, false,
            )
        };
        desc.setStorageMode(MTLStorageMode::Shared);
        desc.setUsage(MTLTextureUsage::ShaderRead);
        device.newTextureWithDescriptor(&desc)
    }

    // Never overwrite texels that an earlier frame might still sample.
    fn reset(&mut self, device: &Device) -> Option<()> {
        let fresh = self.allocate(device, self.height)?;
        self.texture = Some(fresh);
        self.epoch = self.epoch.wrapping_add(1);
        self.entries.clear();
        self.shelf = Shelf::START;
        Some(())
    }

    fn grow(&mut self, device: &Device, needed: usize) -> Option<()> {
        let height = needed.next_power_of_two();
        if height > MAX_HEIGHT {
            return None;
        }
        let next = self.allocate(device, height)?;
        if let Some(old) = &self.texture {
            // The CPU is the only writer. Copy from shared storage before publishing
            // the replacement, without a GPU blit racing the next glyph upload.
            let stride = SIDE * self.bpp();
            const ROWS: usize = 16;
            let mut scratch = Vec::<u8>::new();
            scratch.try_reserve_exact(ROWS * stride).ok()?;
            scratch.resize(ROWS * stride, 0);
            let ptr = NonNull::new(scratch.as_mut_ptr())?.cast();
            for y in (0..self.height).step_by(ROWS) {
                let area = region(0, y, SIDE, ROWS.min(self.height - y));
                // SAFETY: Both shared textures cover this stripe with identical
                // formats. Scratch holds ROWS complete rows through both calls.
                unsafe {
                    old.getBytes_bytesPerRow_fromRegion_mipmapLevel(ptr, stride, area, 0);
                    next.replaceRegion_mipmapLevel_withBytes_bytesPerRow(area, 0, ptr, stride);
                }
            }
        }
        self.texture = Some(next);
        self.height = height;
        Some(())
    }

    fn upload(&mut self, device: &Device, bitmap: &mut Bitmap) -> Option<GlyphEntry> {
        let (w, h) = (bitmap.width, bitmap.height);
        if !(1..=SIDE - 2).contains(&w)
            || !(1..2048).contains(&h)
            || bitmap.pixels.len() != w * h * self.bpp()
        {
            return None;
        }
        let mut shelf = self.shelf;
        if shelf.x + w + 1 > SIDE {
            shelf = Shelf {
                y: shelf.y + shelf.height + 1,
                ..Shelf::START
            };
        }
        let needed = shelf.y + h + 1;
        if needed > self.height {
            if self.grow(device, needed).is_none() {
                if h + 2 > self.height {
                    return None;
                }
                self.reset(device)?;
                shelf = Shelf::START;
            }
        } else if self.texture.is_none() {
            self.texture = Some(self.allocate(device, self.height)?);
        }
        let texture = self.texture.as_ref()?;
        // SAFETY: The checked bitmap is tightly packed in this atlas's format.
        // The prospective shelf lies entirely inside the current texture.
        unsafe {
            texture.replaceRegion_mipmapLevel_withBytes_bytesPerRow(
                region(shelf.x, shelf.y, w, h),
                0,
                NonNull::new(bitmap.pixels.as_mut_ptr())?.cast(),
                w * self.bpp(),
            );
        }
        self.shelf = Shelf {
            x: shelf.x + w + 1,
            y: shelf.y,
            height: shelf.height.max(h),
        };
        Some(GlyphEntry {
            x: shelf.x as f32,
            y: shelf.y as f32,
            w: w as f32,
            h: h as f32,
            left: bitmap.left,
            top: bitmap.top,
            color: self.color,
        })
    }
}

struct Bitmap {
    pixels: Vec<u8>,
    width: usize,
    height: usize,
    left: f32,
    top: f32,
}

/// One cache per fixed set of style and fallback fonts. Font IDs must remain
/// stable for its lifetime. Allocate a new cache for a different display scale.
pub struct GlyphCache {
    device: Retained<Device>,
    gray: Atlas,
    color: Atlas,
    thicken: Option<f64>,
}

impl GlyphCache {
    pub fn new(device: &Device, thicken: Option<f64>) -> Option<Self> {
        let mut gray = Atlas::new(false)?;
        gray.texture = Some(gray.allocate(device, SIDE)?);
        Some(Self {
            device: device.retain(),
            gray,
            color: Atlas::new(true)?,
            thicken: thicken.filter(|v| !v.is_nan()).map(|v| v.clamp(0., 1.)),
        })
    }

    /// Bind for sampling after all lookups. Growth replaces the texture but
    /// preserves coordinates. Color storage is allocated on first use.
    pub fn texture(&self, color: bool) -> Option<&Texture> {
        if color {
            self.color.texture.as_deref()
        } else {
            self.gray.texture.as_deref()
        }
    }

    pub(crate) fn reset_gray(&mut self) -> bool {
        self.gray.reset(&self.device).is_some()
    }

    /// Rebuild quads if the epoch changes during a frame.
    pub fn epoch(&self, color: bool) -> u64 {
        if color {
            self.color.epoch
        } else {
            self.gray.epoch
        }
    }

    /// Returns None on a transient failure. Retry on a later frame.
    pub fn lookup(
        &mut self,
        font_id: usize,
        font: &CTFont,
        glyph: u16,
        color: bool,
        span: u8,
        cell: Option<CellBox>,
    ) -> Option<GlyphEntry> {
        let key = Key {
            font_id,
            glyph,
            fit: cell.filter(|_| span > 0).map(|c| (c, span)),
        };
        let atlas = if color {
            &mut self.color
        } else {
            &mut self.gray
        };
        if let Some(entry) = atlas.entries.get(&key) {
            return Some(*entry);
        }
        // At the cap, clearing the map after a successful upload reuses its
        // allocation. No failure can evict a hit or consume shelf space.
        if atlas.entries.len() < MAX_ENTRIES {
            atlas.entries.try_reserve(1).ok()?;
        }
        let entry = match rasterize(atlas, font, key, self.thicken).ok()? {
            Some(mut bitmap) => atlas.upload(&self.device, &mut bitmap)?,
            None => GlyphEntry::default(),
        };
        if atlas.entries.len() >= MAX_ENTRIES {
            atlas.entries.clear();
        }
        atlas.entries.insert(key, entry);
        Some(entry)
    }
}

#[derive(Debug)]
struct Retry;

fn rasterize(
    atlas: &Atlas,
    font: &CTFont,
    key: Key,
    thicken: Option<f64>,
) -> Result<Option<Bitmap>, Retry> {
    let mut glyph = key.glyph;
    let mut rect = CGRect::default();
    // SAFETY: One live glyph and one writable output rectangle.
    unsafe {
        font.bounding_rects_for_glyphs(
            CTFontOrientation::Horizontal,
            NonNull::from(&mut glyph),
            &mut rect,
            1,
        );
    }
    let (rw, rh) = (rect.size.width, rect.size.height);
    if rw <= 0.
        || rh <= 0.
        || ![rw, rh, rect.origin.x, rect.origin.y]
            .into_iter()
            .all(f64::is_finite)
    {
        return Ok(None);
    }
    let mut scale = 1.;
    let mut target = rect;
    if let Some((cell, span)) = key.fit {
        let cw = f64::from(cell.width) * f64::from(span);
        let ch = f64::from(cell.height);
        scale = (cw * 0.94 / rw).min(ch * 0.88 / rh);
        if scale <= 0. || !scale.is_finite() {
            return Ok(None);
        }
        target.size.width = rw * scale;
        target.size.height = rh * scale;
        target.origin.x = (cw - target.size.width) * 0.5;
        target.origin.y = f64::from(cell.baseline) - ch + (ch - target.size.height) * 0.5;
    }

    let weight = thicken.filter(|_| !atlas.color);
    #[cfg(target_os = "macos")]
    let pad = if weight.is_some() { 2. } else { 1. };
    #[cfg(target_os = "ios")]
    let stroke = weight.map_or(0., |v| {
        // SAFETY: font is borrowed for the duration of this call.
        let size = unsafe { font.size() };
        if size.is_finite() && size > 0. {
            size * (0.008 + 0.020 * v)
        } else {
            0.
        }
    });
    #[cfg(target_os = "ios")]
    let pad = if stroke > 0. {
        ((0.5 * stroke).ceil() + 1.).max(2.)
    } else {
        1.
    };

    let left = target.origin.x.floor() - pad;
    let bottom = target.origin.y.floor() - pad;
    let width = (target.origin.x + target.size.width).ceil() - left + pad;
    let height = (target.origin.y + target.size.height).ceil() - bottom + pad;
    // Check in floating point before narrowing untrusted font metrics.
    if !(1.0..=(SIDE - 2) as f64).contains(&width) || !(1.0..2048.0).contains(&height) {
        return Ok(None);
    }
    let (width, height) = (width as usize, height as usize);
    let stride = width * atlas.bpp();
    let mut pixels = Vec::<u8>::new();
    pixels
        .try_reserve_exact(stride * height)
        .map_err(|_| Retry)?;
    pixels.resize(stride * height, 0);
    let info = if atlas.color {
        CGImageAlphaInfo::PremultipliedFirst.0 | CGImageByteOrderInfo::Order32Little.0
    } else {
        CGImageAlphaInfo::Only.0
    };
    #[cfg(test)]
    if atlas.fail_context {
        return Err(Retry);
    }
    // SAFETY: The bitmap owns stride * height initialized bytes. Keep it
    // exclusively borrowed by Core Graphics until the context is dropped.
    let context = unsafe {
        CGBitmapContextCreate(
            pixels.as_mut_ptr().cast(),
            width,
            height,
            8,
            stride,
            Some(&atlas.space),
            info,
        )
    }
    .ok_or(Retry)?;
    let ctx = Some(&*context);
    CGContext::set_allows_antialiasing(ctx, true);
    CGContext::set_should_antialias(ctx, true);
    CGContext::set_allows_font_subpixel_positioning(ctx, false);
    CGContext::set_should_subpixel_position_fonts(ctx, false);
    if !atlas.color {
        #[cfg(target_os = "macos")]
        {
            CGContext::set_allows_font_smoothing(ctx, weight.is_some());
            CGContext::set_should_smooth_fonts(ctx, weight.is_some());
            CGContext::set_gray_fill_color(ctx, weight.unwrap_or(1.), 1.);
        }
        #[cfg(target_os = "ios")]
        {
            use objc2_core_graphics::{CGLineCap, CGLineJoin, CGTextDrawingMode};
            // Alpha-only bitmaps on iOS ignore font smoothing.
            CGContext::set_allows_font_smoothing(ctx, false);
            CGContext::set_should_smooth_fonts(ctx, false);
            CGContext::set_gray_fill_color(ctx, 1., 1.);
            if stroke > 0. && scale > 1e-4 {
                CGContext::set_text_drawing_mode(ctx, CGTextDrawingMode::FillStroke);
                CGContext::set_gray_stroke_color(ctx, 1., 1.);
                CGContext::set_line_width(ctx, stroke / scale);
                CGContext::set_line_join(ctx, CGLineJoin::Round);
                CGContext::set_line_cap(ctx, CGLineCap::Round);
            }
        }
    }
    CGContext::translate_ctm(ctx, target.origin.x - left, target.origin.y - bottom);
    CGContext::scale_ctm(ctx, scale, scale);
    let mut position = CGPoint {
        x: -rect.origin.x,
        y: -rect.origin.y,
    };
    // SAFETY: Both one-element inputs and the bitmap context outlive the draw.
    unsafe {
        font.draw_glyphs(
            NonNull::from(&mut glyph),
            NonNull::from(&mut position),
            1,
            &context,
        );
    }
    drop(context);
    Ok(Some(Bitmap {
        pixels,
        width,
        height,
        left: left as f32,
        top: (bottom + height as f64) as f32,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shaping::{Cell, Glyph, shape_row};
    use objc2_core_foundation::CFString;
    use objc2_metal::MTLCreateSystemDefaultDevice;

    fn glyph(ch: char) -> Glyph {
        // SAFETY: The name is live and the null transform requests the default.
        let font = unsafe {
            CTFont::with_name(&CFString::from_str("Menlo-Regular"), 24., std::ptr::null())
        };
        shape_row(
            &[Cell {
                ch: ch as u32,
                flags: 0,
                cluster: None,
            }],
            [&font; 4],
        )
        .unwrap()
        .remove(0)
    }

    fn read(texture: &Texture, entry: GlyphEntry) -> Vec<u8> {
        let (w, h) = (entry.w as usize, entry.h as usize);
        let stride = w * if entry.color { 4 } else { 1 };
        let mut pixels = vec![0u8; stride * h];
        // SAFETY: Entry is a live rectangle in this shared texture and
        // pixels has room for every row in the matching format.
        unsafe {
            texture.getBytes_bytesPerRow_fromRegion_mipmapLevel(
                NonNull::new(pixels.as_mut_ptr()).unwrap().cast(),
                stride,
                region(entry.x as usize, entry.y as usize, w, h),
                0,
            );
        }
        pixels
    }

    #[test]
    fn raster_and_lazy_color_retry_after_allocation_failure() {
        let Some(device) = MTLCreateSystemDefaultDevice() else {
            eprintln!("Metal unavailable");
            return;
        };
        let mut cache = GlyphCache::new(&device, Some(0.5)).unwrap();
        let a = glyph('A');
        cache.gray.fail_context = true;
        assert_eq!(cache.lookup(0, &a.font, a.glyph, false, 0, None), None);
        assert!(cache.gray.entries.is_empty());
        cache.gray.fail_context = false;
        let first = cache.lookup(0, &a.font, a.glyph, false, 0, None).unwrap();
        assert_eq!((first.x, first.y), (1., 1.));
        let gray = cache.texture(false).unwrap();
        assert_eq!(gray.pixelFormat(), MTLPixelFormat::R8Unorm);
        assert!(read(gray, first).iter().any(|&p| p > 0));
        cache.gray.fail_context = true;
        assert_eq!(
            cache.lookup(0, &a.font, a.glyph, false, 0, None),
            Some(first)
        );

        let emoji = glyph('🦀');
        assert!(emoji.color);
        cache.color.fail_texture = true;
        assert_eq!(
            cache.lookup(1, &emoji.font, emoji.glyph, true, 0, None),
            None
        );
        assert!(cache.color.entries.is_empty());
        assert!(cache.texture(true).is_none());
        cache.color.fail_texture = false;
        let second = cache
            .lookup(1, &emoji.font, emoji.glyph, true, 0, None)
            .unwrap();
        assert!(second.color);
        let color = cache.texture(true).unwrap();
        assert_eq!(color.pixelFormat(), MTLPixelFormat::BGRA8Unorm);
        assert!(
            read(color, second)
                .as_chunks::<4>()
                .0
                .iter()
                .any(|p| p[3] > 0 && p[0] != p[2])
        );
    }

    #[test]
    fn empty_entries_are_bounded_and_failed_misses_preserve_hits_at_capacity() {
        let Some(device) = MTLCreateSystemDefaultDevice() else {
            eprintln!("Metal unavailable");
            return;
        };
        let mut cache = GlyphCache::new(&device, None).unwrap();
        let a = glyph('A');
        let empty = Some(CellBox {
            width: 0,
            height: 24,
            baseline: 18,
        });
        for id in 0..MAX_ENTRIES {
            assert_eq!(
                cache.lookup(id, &a.font, a.glyph, false, 1, empty),
                Some(GlyphEntry::default())
            );
        }
        cache.gray.fail_context = true;
        assert_eq!(cache.lookup(0, &a.font, a.glyph, false, 0, None), None);
        assert_eq!(cache.gray.entries.len(), MAX_ENTRIES);
        assert_eq!(cache.gray.shelf.x, 1);
        cache.gray.fail_context = false;
        assert!(cache.lookup(0, &a.font, a.glyph, false, 0, None).unwrap().w > 0.);
        assert_eq!(cache.gray.entries.len(), 1);
        assert_eq!(cache.epoch(false), 0);
    }

    #[test]
    fn growth_and_wipes_preserve_in_flight_textures() {
        let Some(device) = MTLCreateSystemDefaultDevice() else {
            eprintln!("Metal unavailable");
            return;
        };
        let mut atlas = Atlas::new(false).unwrap();
        let size = SIDE - 2;
        let mut bitmap = Bitmap {
            width: size,
            height: size,
            pixels: vec![17; size * size],
            left: 0.,
            top: 0.,
        };
        let mut first = atlas.upload(&device, &mut bitmap).unwrap();
        atlas.fail_texture = true;
        assert!(atlas.upload(&device, &mut bitmap).is_none());
        assert_eq!(atlas.height, SIDE);
        atlas.fail_texture = false;
        let key = Key {
            font_id: 0,
            glyph: 1,
            fit: None,
        };
        for epoch in 0..3 {
            atlas.entries.insert(key, first);
            for row in 1..MAX_HEIGHT / SIDE {
                let entry = atlas.upload(&device, &mut bitmap).unwrap();
                assert_eq!(entry.y as usize, 1 + row * (size + 1));
            }
            assert_eq!(atlas.height, MAX_HEIGHT);
            let old = atlas.texture.clone().unwrap();
            atlas.fail_texture = true;
            assert!(atlas.upload(&device, &mut bitmap).is_none());
            assert_eq!(atlas.epoch, epoch);
            assert_eq!(atlas.entries.get(&key), Some(&first));
            atlas.fail_texture = false;
            let prior = bitmap.pixels.clone();
            bitmap.pixels.fill(18 + epoch as u8);
            first = atlas.upload(&device, &mut bitmap).unwrap();
            assert_eq!(atlas.epoch, epoch + 1);
            assert!(atlas.entries.is_empty());
            assert_eq!((first.x, first.y), (1., 1.));
            assert_eq!(read(&old, first), prior);
            assert_eq!(read(atlas.texture.as_ref().unwrap(), first), bitmap.pixels);
        }
    }
}
