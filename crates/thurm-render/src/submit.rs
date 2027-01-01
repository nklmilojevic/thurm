//! Synchronous entry points for the shared Metal host.
use crate::pass::{Buffer, Clip, Kind, Pass, Pipeline, Segment, Texture};
use objc2::runtime::ProtocolObject;
use objc2_metal::{MTLCommandBuffer, MTLDrawable, MTLScissorRect};

#[repr(C)]
pub struct Draw {
    pub(crate) start: usize,
    pub(crate) count: usize,
    pub(crate) texture: *const Texture,
    pub(crate) clip: u32,
    pub(crate) kind: u32,
}
#[repr(C)]
pub struct InputPass {
    commands: *const ProtocolObject<dyn MTLCommandBuffer>,
    target: *const Texture,
    buffer: *const Buffer,
    gray: *const Texture,
    color: *const Texture,
    empty: *const Texture,
    normal: *const Pipeline,
    selection: *const Pipeline,
    cover: *const Pipeline,
    trail: *const Pipeline,
    clear: [f32; 4],
    full: MTLScissorRect,
    grid: MTLScissorRect,
    band: MTLScissorRect,
}

// Do not read the uninitialized fourth lane of Swift's SIMD3<Float>.
unsafe fn copy_cursor(cursor: *const u8) -> [u8; 128] {
    let mut bytes = [0; 128];
    // SAFETY: The caller lends a 128-byte CursorShaderUniforms with initialized fields.
    unsafe {
        std::ptr::copy_nonoverlapping(cursor, bytes.as_mut_ptr(), 12);
        std::ptr::copy_nonoverlapping(cursor.add(16), bytes.as_mut_ptr().add(16), 112);
    }
    bytes
}

/// # Safety
/// Lend a recording buffer, a drawable texture and optionally the cursor
/// pipeline and 128-byte uniform block. Keep GPU resources alive through
/// completion. Passing neither pipeline nor uniforms encodes a transparent clear.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_encode_cursor_overlay(
    commands: Option<&ProtocolObject<dyn MTLCommandBuffer>>,
    target: Option<&Texture>,
    pipeline: Option<&Pipeline>,
    cursor: *const u8,
) -> bool {
    let (Some(commands), Some(target)) = (commands, target) else {
        return false;
    };
    let bytes;
    let trail = match (pipeline, cursor.is_null()) {
        (Some(pipeline), false) => {
            // SAFETY: The caller lends live cursor uniforms for this call.
            bytes = unsafe { copy_cursor(cursor) };
            Some((pipeline, &bytes))
        }
        (None, true) => None,
        _ => return false,
    };
    // SAFETY: The caller supplies compatible resources and exclusive encoding.
    unsafe { crate::pass::encode_cursor_overlay(commands, target, trail) }
}

/// # Safety
/// All non-null pointers must be live for the call. Supply n initialized draws,
/// 80-byte quad uniforms and, for a trail, 128-byte cursor uniforms. The
/// caller must uphold the command and resource requirements of [Pass::encode].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_encode_pass(
    input: *const InputPass,
    draws: *const Draw,
    n: usize,
    uniforms: *const [u8; 80],
    band: *const [u8; 80],
    cursor: *const u8,
) -> bool {
    if n > 65_536 || (n != 0 && draws.is_null()) {
        return false;
    }
    // SAFETY: All non-null inputs are borrowed from the synchronous caller.
    unsafe {
        let (Some(p), Some(uniforms)) = (input.as_ref(), uniforms.as_ref()) else {
            return false;
        };

        let (
            Some(commands),
            Some(target),
            Some(gray),
            Some(color),
            Some(empty),
            Some(normal),
            Some(selection),
            Some(cover),
        ) = (
            p.commands.as_ref(),
            p.target.as_ref(),
            p.gray.as_ref(),
            p.color.as_ref(),
            p.empty.as_ref(),
            p.normal.as_ref(),
            p.selection.as_ref(),
            p.cover.as_ref(),
        )
        else {
            return false;
        };
        let mut segments = Vec::new();
        if segments.try_reserve_exact(n).is_err() {
            return false;
        }
        if n > 0 {
            for d in std::slice::from_raw_parts(draws, n) {
                let clip = match d.clip {
                    0 => Clip::Full,
                    1 => Clip::Grid,
                    2 => Clip::Band,
                    _ => return false,
                };
                let kind = match d.kind {
                    0 => Kind::Normal,
                    1 => Kind::Selection,
                    2 => Kind::Overlay,
                    _ => return false,
                };
                segments.push(Segment {
                    start: d.start,
                    count: d.count,
                    texture: d.texture.as_ref(),
                    clip,
                    kind,
                });
            }
        }
        let bytes;
        let trail = if let Some(pipeline) = p.trail.as_ref() {
            if cursor.is_null() {
                return false;
            }
            bytes = copy_cursor(cursor);
            Some((pipeline, &bytes))
        } else {
            None
        };
        Pass {
            commands,
            target,
            clear: p.clear,
            buffer: p.buffer.as_ref(),
            gray,
            color,
            empty,
            normal,
            selection,
            cover,
            full: p.full,
            grid: p.grid,
            band: p.band,
            uniforms,
            band_uniforms: band.as_ref().filter(|b| *b != uniforms),
            trail,
            segments: &segments,
        }
        .encode()
    }
}

/// # Safety
/// The caller owns the recording command buffer and serializes commits.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_commit(commands: *const ProtocolObject<dyn MTLCommandBuffer>) {
    // SAFETY: The caller holds the command buffer through submission.
    if let Some(commands) = unsafe { commands.as_ref() } {
        commands.enqueue();
        commands.commit();
    }
}

/// # Safety
/// Supply a live drawable and command buffer from the same device. Call before
/// commit for ordinary frames and after commit for transaction presentation.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_present(
    commands: *const ProtocolObject<dyn MTLCommandBuffer>,
    drawable: *const ProtocolObject<dyn MTLDrawable>,
    transaction: bool,
) {
    // SAFETY: Both objects are borrowed for this call.
    let (Some(commands), Some(drawable)) =
        (unsafe { commands.as_ref() }, unsafe { drawable.as_ref() })
    else {
        return;
    };
    if transaction {
        commands.waitUntilScheduled();
        drawable.present();
    } else {
        commands.presentDrawable(drawable);
    }
}
