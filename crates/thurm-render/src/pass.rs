//! Encode one ordered quad pass. The caller owns the ring buffer and submission.

use objc2::{rc::Retained, runtime::ProtocolObject};
use objc2_metal::{
    MTLBuffer, MTLClearColor, MTLCommandBuffer, MTLCommandEncoder, MTLLoadAction, MTLPrimitiveType,
    MTLRenderCommandEncoder, MTLRenderPassDescriptor, MTLRenderPipelineState, MTLScissorRect,
    MTLStoreAction, MTLTexture, MTLViewport,
};
use std::ptr::{self, NonNull};

pub type Buffer = ProtocolObject<dyn MTLBuffer>;
pub type Texture = ProtocolObject<dyn MTLTexture>;
pub type Pipeline = ProtocolObject<dyn MTLRenderPipelineState>;

const QUAD_STRIDE: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Clip {
    Full,
    Grid,
    Band,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Normal,
    Selection,
    Overlay,
}

#[derive(Clone, Copy)]
pub struct Segment<'a> {
    /// Offset in quad instances, not bytes.
    pub start: usize,
    pub count: usize,
    pub texture: Option<&'a Texture>,
    pub clip: Clip,
    pub kind: Kind,
}

pub struct Pass<'a> {
    pub commands: &'a ProtocolObject<dyn MTLCommandBuffer>,
    pub target: &'a Texture,
    /// Straight RGBA, premultiplied when the pass is created.
    pub clear: [f32; 4],
    pub buffer: Option<&'a Buffer>,
    pub gray: &'a Texture,
    pub color: &'a Texture,
    pub empty: &'a Texture,
    pub normal: &'a Pipeline,
    pub selection: &'a Pipeline,
    pub cover: &'a Pipeline,
    pub full: MTLScissorRect,
    pub grid: MTLScissorRect,
    pub band: MTLScissorRect,
    pub uniforms: &'a [u8; 80],
    pub band_uniforms: Option<&'a [u8; 80]>,
    /// Supply only for live frames. The trail draws just before the overlays.
    pub trail: Option<(&'a Pipeline, &'a [u8; 128])>,
    pub segments: &'a [Segment<'a>],
}

// Validate the whole pass before clearing the target. Dividing the buffer size
// first also proves each byte offset fits in usize.
fn overlay_start(segments: &[Segment<'_>], bytes: usize) -> Option<usize> {
    let capacity = bytes / QUAD_STRIDE;
    let mut first = segments.len();
    for (i, seg) in segments.iter().enumerate() {
        if seg.count == 0 || seg.start.checked_add(seg.count)? > capacity {
            return None;
        }
        if seg.kind == Kind::Overlay {
            first = first.min(i);
        } else if first < i {
            return None;
        }
    }
    Some(first)
}

fn clamp(mut rect: MTLScissorRect, width: usize, height: usize) -> Option<MTLScissorRect> {
    rect.width = rect.width.min(width.saturating_sub(rect.x));
    rect.height = rect.height.min(height.saturating_sub(rect.y));
    (rect.width > 0 && rect.height > 0).then_some(rect)
}

fn matches_resolution(bytes: &[u8; 128], width: usize, height: usize) -> bool {
    // CursorShaderUniforms starts with iResolution, a native SIMD3<Float>.
    bytes[..4] == (width as f32).to_ne_bytes() && bytes[4..8] == (height as f32).to_ne_bytes()
}

fn begin_pass(
    commands: &ProtocolObject<dyn MTLCommandBuffer>,
    texture: &Texture,
    clear: [f32; 4],
    width: usize,
    height: usize,
) -> Option<Retained<ProtocolObject<dyn MTLRenderCommandEncoder>>> {
    let desc = MTLRenderPassDescriptor::new();
    // SAFETY: Every render pass descriptor has color attachment zero.
    let target = unsafe { desc.colorAttachments().objectAtIndexedSubscript(0) };
    target.setTexture(Some(texture));
    target.setLoadAction(MTLLoadAction::Clear);
    target.setStoreAction(MTLStoreAction::Store);
    let [r, g, b, a] = clear;
    target.setClearColor(MTLClearColor {
        red: (r * a).into(),
        green: (g * a).into(),
        blue: (b * a).into(),
        alpha: a.into(),
    });
    let encoder = commands.renderCommandEncoderWithDescriptor(&desc)?;
    encoder.setViewport(MTLViewport {
        originX: 0.,
        originY: 0.,
        width: width as f64,
        height: height as f64,
        znear: 0.,
        zfar: 1.,
    });
    Some(encoder)
}

unsafe fn draw_trail(
    encoder: &ProtocolObject<dyn MTLRenderCommandEncoder>,
    rect: MTLScissorRect,
    pipeline: &Pipeline,
    uniforms: &[u8; 128],
) {
    encoder.setScissorRect(rect);
    encoder.setRenderPipelineState(pipeline);
    // SAFETY: The trail generates a full-screen strip from four vertex
    // IDs and copies the supplied CursorShaderUniforms at fragment slot 0.
    unsafe {
        encoder.setFragmentBytes_length_atIndex(NonNull::from(uniforms).cast(), uniforms.len(), 0);
        encoder.drawPrimitives_vertexStart_vertexCount(MTLPrimitiveType::TriangleStrip, 0, 4);
    }
}

/// # Safety
/// The commands must be exclusively recording. Supply a compatible texture
/// and cursor pipeline from the same device, retained through GPU completion.
pub(crate) unsafe fn encode_cursor_overlay(
    commands: &ProtocolObject<dyn MTLCommandBuffer>,
    target: &Texture,
    trail: Option<(&Pipeline, &[u8; 128])>,
) -> bool {
    let (width, height) = (target.width(), target.height());
    if width == 0
        || height == 0
        || trail.is_some_and(|(_, uniforms)| !matches_resolution(uniforms, width, height))
    {
        return false;
    }
    let Some(encoder) = begin_pass(commands, target, [0.; 4], width, height) else {
        return false;
    };
    if let Some((pipeline, uniforms)) = trail {
        let rect = MTLScissorRect {
            x: 0,
            y: 0,
            width,
            height,
        };
        // SAFETY: The caller supplies the matching cursor pipeline and uniform layout.
        unsafe { draw_trail(&encoder, rect, pipeline, uniforms) };
    }
    encoder.endEncoding();
    true
}

impl Pass<'_> {
    /// Returns false without encoding if validation or encoder creation fails.
    ///
    /// # Safety
    /// Supply an exclusively recording command buffer and compatible resources
    /// from its device. Pipelines must match the target and Thurm shader layouts
    /// (64-byte instances, 80-byte quad uniforms, 128-byte trail uniforms).
    /// Keep resources alive and input regions initialized and unchanged through
    /// GPU completion. The encoder copies the uniform bytes during this call.
    pub unsafe fn encode(&self) -> bool {
        let Some(split) = overlay_start(self.segments, self.buffer.map_or(0, |b| b.length()))
        else {
            return false;
        };
        let (width, height) = (self.target.width(), self.target.height());
        if width == 0 || height == 0 {
            return false;
        }
        let full = clamp(self.full, width, height);
        let grid = clamp(self.grid, width, height);
        let band = clamp(self.band, width, height);
        let Some(encoder) = begin_pass(self.commands, self.target, self.clear, width, height)
        else {
            return false;
        };
        // SAFETY: These slots follow the quad shaders. Metal copies the uniform
        // array immediately. Nonempty draws have a validated buffer at slot 0.
        unsafe {
            encoder.setVertexBytes_length_atIndex(
                NonNull::from(self.uniforms).cast(),
                self.uniforms.len(),
                1,
            );
            encoder.setFragmentTexture_atIndex(Some(self.gray), 0);
            encoder.setFragmentTexture_atIndex(Some(self.color), 1);
            encoder.setFragmentTexture_atIndex(Some(self.empty), 2);
            if !self.segments.is_empty() {
                encoder.setVertexBuffer_offset_atIndex(self.buffer, 0, 0);
            }
        }
        // Restart both bindings after the trail, even when the previous
        // segment used band cursor uniforms or a selection pulse pipeline.
        let draw = |segments: &[Segment<'_>]| {
            let mut pipeline: Option<&Pipeline> = None;
            let mut fragment: Option<&[u8; 80]> = None;
            for seg in segments {
                let rect = match seg.clip {
                    Clip::Full => full,
                    Clip::Grid => grid,
                    Clip::Band => band,
                };
                let Some(rect) = rect else { continue };
                let next = match seg.kind {
                    Kind::Normal => self.normal,
                    Kind::Selection => self.selection,
                    Kind::Overlay => self.cover,
                };
                if !pipeline.is_some_and(|p| ptr::eq(p, next)) {
                    encoder.setRenderPipelineState(next);
                    pipeline = Some(next);
                }
                let uniforms = if seg.clip == Clip::Band {
                    self.band_uniforms.unwrap_or(self.uniforms)
                } else {
                    self.uniforms
                };
                if !fragment.is_some_and(|f| ptr::eq(f, uniforms)) {
                    // SAFETY: Fragment slot 0 copies the entire live ShaderUniforms.
                    unsafe {
                        encoder.setFragmentBytes_length_atIndex(
                            NonNull::from(uniforms).cast(),
                            uniforms.len(),
                            0,
                        );
                    }
                    fragment = Some(uniforms);
                }
                encoder.setScissorRect(rect);
                // SAFETY: overlay_start checked the entire instance range.
                // Each instance emits four vertices and samples image slot 2.
                unsafe {
                    encoder.setVertexBufferOffset_atIndex(seg.start * QUAD_STRIDE, 0);
                    encoder.setFragmentTexture_atIndex(Some(seg.texture.unwrap_or(self.empty)), 2);
                    encoder.drawPrimitives_vertexStart_vertexCount_instanceCount(
                        MTLPrimitiveType::TriangleStrip,
                        0,
                        4,
                        seg.count,
                    );
                }
            }
        };
        let (content, overlays) = self.segments.split_at(split);
        draw(content);
        if let (Some((pipeline, uniforms)), Some(rect)) = (self.trail, grid)
            && matches_resolution(uniforms, width, height)
        {
            // SAFETY: The caller supplies the matching cursor pipeline and uniform layout.
            unsafe { draw_trail(&encoder, rect, pipeline, uniforms) };
        }
        draw(overlays);
        encoder.endEncoding();
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn segment(start: usize, count: usize, kind: Kind) -> Segment<'static> {
        Segment {
            start,
            count,
            texture: None,
            clip: Clip::Grid,
            kind,
        }
    }

    #[test]
    fn scissor_intersects_actual_texture_without_wrapping() {
        let rect = MTLScissorRect {
            x: 15,
            y: 18,
            width: usize::MAX,
            height: usize::MAX,
        };
        assert_eq!(
            clamp(rect, 19, 20),
            Some(MTLScissorRect {
                width: 4,
                height: 2,
                ..rect
            })
        );
        assert_eq!(clamp(rect, 15, 20), None);
        assert_eq!(clamp(rect, 19, 17), None);
        assert_eq!(
            clamp(
                MTLScissorRect {
                    x: usize::MAX,
                    ..rect
                },
                19,
                20
            ),
            None
        );
        assert_eq!(clamp(MTLScissorRect { height: 0, ..rect }, 19, 20), None);
    }

    #[test]
    fn rejects_missing_or_partial_instances_and_overflow() {
        let valid = segment(1, 2, Kind::Normal);
        assert_eq!(overlay_start(&[valid], 192), Some(1));
        assert_eq!(overlay_start(&[valid], 191), None);
        assert_eq!(overlay_start(&[valid], 0), None);
        for (start, count) in [
            (0, 0),
            (usize::MAX, 1),
            (1, usize::MAX),
            (usize::MAX / 64, 1),
        ] {
            assert_eq!(
                overlay_start(&[valid, segment(start, count, Kind::Overlay)], usize::MAX),
                None
            );
        }
    }

    #[test]
    fn trail_splits_before_first_overlay_without_reordering_layers() {
        let normal = segment(0, 1, Kind::Normal);
        let selection = segment(1, 1, Kind::Selection);
        let band = Segment {
            clip: Clip::Band,
            ..normal
        };
        let overlay = Segment {
            clip: Clip::Full,
            ..segment(2, 1, Kind::Overlay)
        };
        assert_eq!(overlay_start(&[], 0), Some(0));
        assert_eq!(overlay_start(&[selection, normal, band], 192), Some(3));
        assert_eq!(overlay_start(&[overlay], 192), Some(0));
        assert_eq!(
            overlay_start(&[normal, selection, band, overlay, overlay], 192),
            Some(3)
        );
        assert_eq!(overlay_start(&[normal, overlay, selection], 192), None);
    }

    #[test]
    fn stale_cursor_uniforms_skip_trail() {
        let mut bytes = [0; 128];
        bytes[..4].copy_from_slice(&320f32.to_ne_bytes());
        bytes[4..8].copy_from_slice(&200f32.to_ne_bytes());
        assert!(matches_resolution(&bytes, 320, 200));
        assert!(!matches_resolution(&bytes, 320, 201));
        assert!(!matches_resolution(&bytes, 319, 200));
    }
}
