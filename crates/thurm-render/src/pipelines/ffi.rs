//! C entry points declared in include/pipelines.h. Objective-C arguments
//! remain borrowed throughout the call and ARC consumes retained results.
use super::{
    BuildError, BuiltinLibrary, Device, Library, ResizePass, Shader, Strip, build, compile,
};
use crate::pass::{Pipeline, Texture};
use objc2::{Message, rc::Retained, runtime::ProtocolObject};
use objc2_foundation::{NSError, NSString};
use objc2_metal::MTLCommandBuffer;
use std::{ptr, slice};

fn transfer<T: Message>(
    result: Result<Retained<T>, BuildError>,
    failure: Option<&mut *mut NSError>,
) -> *mut T {
    match result {
        Ok(value) => Retained::into_raw(value),
        Err(error) => {
            if let (Some(out), BuildError::Metal(error)) = (failure, error) {
                *out = Retained::into_raw(error);
            }
            ptr::null_mut()
        }
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn thurm_metal_builtin_library(
    device: Option<&Device>,
    kind: u32,
    failure: Option<&mut *mut NSError>,
) -> *mut Library {
    let Some(device) = device else {
        return ptr::null_mut();
    };
    let library = match kind {
        0 => BuiltinLibrary::Terminal,
        1 => BuiltinLibrary::CursorPresets,
        _ => return ptr::null_mut(),
    };
    transfer(library.compile(device), failure)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn thurm_metal_library(
    device: Option<&Device>,
    source: Option<&NSString>,
    failure: Option<&mut *mut NSError>,
) -> *mut Library {
    let (Some(device), Some(source)) = (device, source) else {
        return ptr::null_mut();
    };
    transfer(compile(device, source), failure)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn thurm_metal_pipeline(
    device: Option<&Device>,
    library: Option<&Library>,
    kind: u32,
    label: Option<&NSString>,
    cursor_fragment: Option<&NSString>,
    failure: Option<&mut *mut NSError>,
) -> *mut Pipeline {
    let (Some(device), Some(library), Some(label)) = (device, library, label) else {
        return ptr::null_mut();
    };
    let shader = match (kind, cursor_fragment) {
        (0, _) => Shader::Quad,
        (1, _) => Shader::Pulse,
        (2, _) => Shader::Cover,
        (3, _) => Shader::Strip,
        (4, _) => Shader::Transition,
        (5, Some(name)) => Shader::Cursor(name),
        _ => return ptr::null_mut(),
    };
    transfer(build(device, library, shader, label), failure)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn thurm_metal_resize(
    commands: Option<&ProtocolObject<dyn MTLCommandBuffer>>,
    target: Option<&Texture>,
    scene: Option<&Texture>,
    previous: Option<&Texture>,
    strip: Option<&Pipeline>,
    transition: Option<&Pipeline>,
    strips: *const Strip,
    count: usize,
    x: f32,
    y: f32,
    progress: f32,
    r: f32,
    g: f32,
    b: f32,
    a: f32,
) -> bool {
    let (Some(commands), Some(target), Some(scene), Some(previous), Some(strip), Some(transition)) =
        (commands, target, scene, previous, strip, transition)
    else {
        return false;
    };
    let strips = if count == 0 {
        &[]
    } else {
        if strips.is_null()
            || !strips.is_aligned()
            || count > isize::MAX as usize / size_of::<Strip>()
        {
            return false;
        }
        // SAFETY: Swift lends a contiguous array of count initialized strips
        // until the synchronous encoder has copied the final batch.
        unsafe { slice::from_raw_parts(strips, count) }
    };
    let pass = ResizePass {
        commands,
        target,
        scene,
        previous,
        strip,
        transition,
        strips,
        offset: [x, y],
        progress,
        clear: [r, g, b, a],
    };
    // SAFETY: The header requires compatible resources, exclusive encoding
    // and resource lifetimes through GPU completion.
    unsafe { pass.encode() }
}

#[cfg(test)]
#[test]
fn rejects_invalid_builtin_library_requests() {
    // SAFETY: No resources are transferred on either invalid request.
    unsafe {
        assert!(thurm_metal_builtin_library(None, 0, None).is_null());
        if let Some(device) = objc2_metal::MTLCreateSystemDefaultDevice() {
            assert!(thurm_metal_builtin_library(Some(&device), u32::MAX, None).is_null());
        }
    }
}
