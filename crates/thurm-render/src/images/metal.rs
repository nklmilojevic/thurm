use super::{Progress, Size, downsample};
use objc2::{rc::Retained, runtime::ProtocolObject};
use objc2_metal::{
    MTLDevice, MTLOrigin, MTLPixelFormat, MTLRegion, MTLResource, MTLSize, MTLStorageMode,
    MTLTexture, MTLTextureDescriptor, MTLTextureUsage,
};
use std::{ptr, slice};

type Device = ProtocolObject<dyn MTLDevice>;
type Texture = ProtocolObject<dyn MTLTexture>;

#[repr(C)]
struct Target {
    width: usize,
    height: usize,
}

#[unsafe(no_mangle)]
extern "C" fn thurm_render_image_target(
    width: usize,
    height: usize,
    max_dim: usize,
    max_bytes: usize,
) -> Target {
    match Size::new(width, height).and_then(|s| s.target(max_dim, max_bytes)) {
        Some(Size { width, height }) => Target { width, height },
        None => Target {
            width: 0,
            height: 0,
        },
    }
}

/// The texture is still exclusively held by the cache's admission or pending job.
unsafe fn upload(texture: &Texture, y: usize, bytes: &[u8]) {
    let stride = texture.width() * 4;
    let region = MTLRegion {
        origin: MTLOrigin { x: 0, y, z: 0 },
        size: MTLSize {
            width: texture.width(),
            height: bytes.len() / stride,
            depth: 1,
        },
    };
    // SAFETY: Both callers pass complete rows within the private RGBA8 texture.
    // Metal copies the bytes synchronously and never writes through this pointer.
    unsafe {
        texture.replaceRegion_mipmapLevel_withBytes_bytesPerRow(
            region,
            0,
            ptr::NonNull::from(bytes).cast(),
            stride,
        );
    }
}

/// See include/images.h. Ownership of the new texture passes to Swift ARC.
#[unsafe(no_mangle)]
unsafe extern "C" fn thurm_render_image_new(
    device: *const Device,
    width: usize,
    height: usize,
    admitted_bytes: usize,
    source: *const u8,
) -> *mut Texture {
    let Some(size) = Size::new(width, height) else {
        return ptr::null_mut();
    };
    if size.bytes() != admitted_bytes {
        return ptr::null_mut();
    }
    // SAFETY: The Swift caller borrows its Metal device through this call.
    let Some(device) = (unsafe { device.as_ref() }) else {
        return ptr::null_mut();
    };
    // SAFETY: Dimensions were checked and their full byte cost admitted.
    let desc = unsafe {
        MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
            MTLPixelFormat::RGBA8Unorm,
            width,
            height,
            false,
        )
    };
    desc.setStorageMode(MTLStorageMode::Shared);
    desc.setUsage(MTLTextureUsage::ShaderRead);
    let Some(texture) = device.newTextureWithDescriptor(&desc) else {
        return ptr::null_mut();
    };
    if !source.is_null() {
        // SAFETY: The locked source covers exactly the admitted dimensions.
        // No other reader can observe this texture before the call returns.
        unsafe { upload(&texture, 0, slice::from_raw_parts(source, admitted_bytes)) };
    }
    Retained::into_raw(texture)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn thurm_render_image_downsample(
    texture: *const Texture,
    source: *const u8,
    source_len: usize,
    width: usize,
    height: usize,
    next_row: *mut usize,
    budget: *mut usize,
) -> bool {
    let Some(from) = Size::new(width, height) else {
        return false;
    };
    if source.is_null() || source_len != from.bytes() || next_row.is_null() || budget.is_null() {
        return false;
    }
    // SAFETY: Swift retains the pending texture for this synchronous call.
    let Some(texture) = (unsafe { texture.as_ref() }) else {
        return false;
    };
    let Some(to) = Size::new(texture.width(), texture.height()) else {
        return false;
    };
    if texture.pixelFormat() != MTLPixelFormat::RGBA8Unorm
        || texture.storageMode() != MTLStorageMode::Shared
    {
        return false;
    }
    // SAFETY: The caller holds the pixel lock and provides initialized state
    // through distinct writable pointers, disjoint from the RGBA buffer.
    let src = unsafe { slice::from_raw_parts(source, source_len) };
    let progress = unsafe {
        Progress {
            next_row: *next_row,
            remaining: *budget,
        }
    };
    let Some(result) = downsample(src, from, to, progress, |y, band| {
        // SAFETY: The pending texture is unpublished. downsample clips rows to its extent.
        unsafe { upload(texture, y, band) };
    }) else {
        return false;
    };
    // SAFETY: Both state pointers remain writable until return.
    unsafe {
        *next_row = result.next_row;
        *budget = result.remaining;
    }
    true
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;
    use objc2_metal::MTLCreateSystemDefaultDevice;

    fn read(texture: &Texture) -> Vec<u8> {
        let stride = texture.width() * 4;
        let mut bytes = vec![0; stride * texture.height()];
        let region = MTLRegion {
            origin: MTLOrigin { x: 0, y: 0, z: 0 },
            size: MTLSize {
                width: texture.width(),
                height: texture.height(),
                depth: 1,
            },
        };
        // SAFETY: The texture is fully initialized, shared and tightly read into bytes.
        unsafe {
            texture.getBytes_bytesPerRow_fromRegion_mipmapLevel(
                ptr::NonNull::from(bytes.as_mut_slice()).cast(),
                stride,
                region,
                0,
            );
        }
        bytes
    }

    #[test]
    fn texture_uploads_match_source_and_can_resume() {
        let Some(device) = MTLCreateSystemDefaultDevice() else {
            return;
        };
        let source = [255, 0, 0, 255, 0, 0, 255, 0, 0, 255, 0, 255, 0, 0, 0, 255];
        // SAFETY: The device, buffers and state variables outlive each call.
        // Each returned +1 texture is adopted exactly once and read only after completion.
        unsafe {
            assert!(thurm_render_image_new(&*device, 2, 2, 15, source.as_ptr()).is_null());
            let raw = thurm_render_image_new(&*device, 2, 2, 16, source.as_ptr());
            let direct = Retained::from_raw(raw).unwrap();
            assert_eq!(read(&direct), source);
            let raw = thurm_render_image_new(&*device, 1, 2, 8, ptr::null());
            let pending = Retained::from_raw(raw).unwrap();
            let (mut row, mut budget) = (0, 2);
            assert!(!thurm_render_image_downsample(
                &*pending,
                source.as_ptr(),
                15,
                2,
                2,
                &mut row,
                &mut budget
            ));
            assert_eq!((row, budget), (0, 2));
            for next in 1..=2 {
                budget = 2;
                assert!(thurm_render_image_downsample(
                    &*pending,
                    source.as_ptr(),
                    16,
                    2,
                    2,
                    &mut row,
                    &mut budget
                ));
                assert_eq!((row, budget), (next, 0));
            }
            assert_eq!(read(&pending), [255, 0, 0, 128, 0, 128, 0, 255]);
        }
    }
}
