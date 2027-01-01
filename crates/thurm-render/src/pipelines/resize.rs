use crate::pass::{Pipeline, Texture};
use objc2::runtime::ProtocolObject;
use objc2_metal::{
    MTLClearColor, MTLCommandBuffer, MTLCommandEncoder, MTLLoadAction, MTLPrimitiveType,
    MTLRenderCommandEncoder, MTLRenderPassDescriptor, MTLScissorRect, MTLStoreAction, MTLTexture,
    MTLViewport,
};
use std::ptr::NonNull;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Strip {
    pub source_top: f32,
    pub dest_top: f32,
    pub height: f32,
    pub opacity: f32,
}

#[repr(C, align(16))]
struct Uniforms {
    viewport: [f32; 2],
    prev_size: [f32; 2],
    prev_offset: [f32; 2],
    prev_alpha: f32,
    pad: f32,
    fallback_clear: [f32; 4],
}

const _: () = assert!(size_of::<Strip>() == 16 && size_of::<Uniforms>() == 48);

pub struct ResizePass<'a> {
    pub commands: &'a ProtocolObject<dyn MTLCommandBuffer>,
    pub target: &'a Texture,
    pub scene: &'a Texture,
    pub previous: &'a Texture,
    pub strip: &'a Pipeline,
    pub transition: &'a Pipeline,
    pub strips: &'a [Strip],
    pub offset: [f32; 2],
    pub progress: f32,
    pub clear: [f32; 4],
}

fn previous_alpha(progress: f32) -> f32 {
    let u = (progress / 0.85).clamp(0., 1.);
    (1. - u * u * (3. - 2. * u)).max(0.)
}

impl ResizePass<'_> {
    /// Encode the reflowed scene followed by the fading previous frame.
    ///
    /// # Safety
    /// Supply an exclusively recording command buffer, compatible BGRA target,
    /// matching strip/transition pipelines and distinct readable scene inputs
    /// from one device. Keep resources alive and inputs stable until completion.
    pub unsafe fn encode(&self) -> bool {
        let (width, height) = (self.target.width(), self.target.height());
        if width == 0 || height == 0 || !self.progress.is_finite() {
            return false;
        }
        let uniforms = Uniforms {
            viewport: [width as f32, height as f32],
            prev_size: [self.previous.width() as f32, self.previous.height() as f32],
            prev_offset: self.offset,
            prev_alpha: previous_alpha(self.progress),
            pad: 0.,
            fallback_clear: self.clear,
        };
        let desc = MTLRenderPassDescriptor::new();
        // SAFETY: Every render pass descriptor has color attachment zero.
        let target = unsafe { desc.colorAttachments().objectAtIndexedSubscript(0) };
        target.setTexture(Some(self.target));
        target.setLoadAction(MTLLoadAction::Clear);
        target.setStoreAction(MTLStoreAction::Store);
        let [r, g, b, a] = self.clear;
        target.setClearColor(MTLClearColor {
            red: (r * a).into(),
            green: (g * a).into(),
            blue: (b * a).into(),
            alpha: a.into(),
        });
        let Some(encoder) = self.commands.renderCommandEncoderWithDescriptor(&desc) else {
            return false;
        };
        encoder.setViewport(MTLViewport {
            originX: 0.,
            originY: 0.,
            width: width as f64,
            height: height as f64,
            znear: 0.,
            zfar: 1.,
        });
        encoder.setScissorRect(MTLScissorRect {
            x: 0,
            y: 0,
            width,
            height,
        });
        let ptr = NonNull::from(&uniforms).cast();
        let len = size_of::<Uniforms>();
        // SAFETY: Both fragment shaders share this slot. All 48 bytes are
        // initialized and copied by Metal before the call returns.
        unsafe {
            encoder.setFragmentBytes_length_atIndex(ptr, len, 0);
        }
        if !self.strips.is_empty() {
            encoder.setRenderPipelineState(self.strip);
            // SAFETY: row_strip_vertex reads the same uniform layout at index 1.
            unsafe {
                encoder.setVertexBytes_length_atIndex(ptr, len, 1);
                encoder.setFragmentTexture_atIndex(Some(self.scene), 0);
            }
            // Metal copies at most 4 KiB of inline vertex data. Each draw's
            // instance ID starts at zero, indexing just this batch.
            for batch in self.strips.chunks(4096 / size_of::<Strip>()) {
                // SAFETY: Each nonempty batch contains one initialized strip
                // per instance. The shader emits four vertices per strip.
                unsafe {
                    encoder.setVertexBytes_length_atIndex(
                        NonNull::from(batch).cast(),
                        size_of_val(batch),
                        0,
                    );
                    encoder.drawPrimitives_vertexStart_vertexCount_instanceCount(
                        MTLPrimitiveType::TriangleStrip,
                        0,
                        4,
                        batch.len(),
                    );
                }
            }
        }
        if uniforms.prev_alpha > 0.001 {
            encoder.setRenderPipelineState(self.transition);
            encoder.setBlendColorRed_green_blue_alpha(0., 0., 0., uniforms.prev_alpha);
            // SAFETY: resize_transition_vertex generates a four-vertex strip
            // from the copied uniforms, replacing the previous strip binding.
            unsafe {
                encoder.setVertexBytes_length_atIndex(ptr, len, 0);
                encoder.setFragmentTexture_atIndex(Some(self.previous), 0);
                encoder.drawPrimitives_vertexStart_vertexCount(
                    MTLPrimitiveType::TriangleStrip,
                    0,
                    4,
                );
            }
        }
        encoder.endEncoding();
        true
    }
}
