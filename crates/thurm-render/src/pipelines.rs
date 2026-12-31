//! Compile the embedded terminal and cursor libraries or a validated custom
//! shader. The host caches libraries and chooses the compilation queue.

mod ffi;
mod resize;

pub use resize::{ResizePass, Strip};

use crate::pass::Pipeline;
use objc2::{Message, rc::Retained, runtime::ProtocolObject};
use objc2_foundation::{NSError, NSString};
use objc2_metal::{
    MTLBlendFactor as Factor, MTLBlendOperation, MTLDataType, MTLDevice, MTLFunctionConstantValues,
    MTLLibrary, MTLPixelFormat, MTLRenderPipelineDescriptor,
};
use std::ptr::NonNull;

pub type Device = ProtocolObject<dyn MTLDevice>;
pub type Library = ProtocolObject<dyn MTLLibrary>;

#[derive(Debug)]
pub enum BuildError {
    MissingFunction,
    Metal(Retained<NSError>),
}

#[derive(Clone, Copy)]
pub enum BuiltinLibrary {
    Terminal,
    CursorPresets,
}

impl BuiltinLibrary {
    pub fn compile(self, device: &Device) -> Result<Retained<Library>, BuildError> {
        let source = match self {
            Self::Terminal => include_str!("pipelines/terminal.metal"),
            Self::CursorPresets => include_str!("pipelines/cursor.metal"),
        };
        // Keep the source identical to the original multiline literals, including
        // their missing final newline, so Metal can reuse cached compilations.
        compile(device, &NSString::from_str(source.trim_end_matches('\n')))
    }
}

#[derive(Clone, Copy)]
pub enum Shader<'a> {
    Quad,
    Pulse,
    Cover,
    Strip,
    Transition,
    Cursor(&'a NSString),
}

pub fn compile(device: &Device, source: &NSString) -> Result<Retained<Library>, BuildError> {
    device
        .newLibraryWithSource_options_error(source, None)
        .map_err(BuildError::Metal)
}

pub fn build(
    device: &Device,
    library: &Library,
    shader: Shader<'_>,
    label: &NSString,
) -> Result<Retained<Pipeline>, BuildError> {
    let (vertex, fragment) = match shader {
        Shader::Quad | Shader::Pulse | Shader::Cover => ("vs_main", NSString::from_str("fs_main")),
        Shader::Strip => ("row_strip_vertex", NSString::from_str("row_strip_fragment")),
        Shader::Transition => (
            "resize_transition_vertex",
            NSString::from_str("resize_transition_fragment"),
        ),
        Shader::Cursor(fragment) => ("cursor_overlay_vertex", fragment.retain()),
    };
    let vertex = library
        .newFunctionWithName(&NSString::from_str(vertex))
        .ok_or(BuildError::MissingFunction)?;
    let fragment = match shader {
        Shader::Quad | Shader::Pulse | Shader::Cover => {
            let values = MTLFunctionConstantValues::new();
            let pulse = matches!(shader, Shader::Pulse);
            // SAFETY: fs_main declares bool selection_pulse_enabled at index
            // zero. Metal copies the single byte during this call.
            unsafe {
                values.setConstantValue_type_atIndex(
                    NonNull::from(&pulse).cast(),
                    MTLDataType::Bool,
                    0,
                );
            }
            library
                .newFunctionWithName_constantValues_error(&fragment, &values)
                .map_err(BuildError::Metal)?
        }
        _ => library
            .newFunctionWithName(&fragment)
            .ok_or(BuildError::MissingFunction)?,
    };
    let desc = MTLRenderPipelineDescriptor::new();
    desc.setLabel(Some(label));
    desc.setVertexFunction(Some(&vertex));
    desc.setFragmentFunction(Some(&fragment));
    // SAFETY: Every render pipeline descriptor has color attachment zero.
    let color = unsafe { desc.colorAttachments().objectAtIndexedSubscript(0) };
    color.setPixelFormat(MTLPixelFormat::BGRA8Unorm);
    color.setBlendingEnabled(!matches!(shader, Shader::Strip));
    color.setRgbBlendOperation(MTLBlendOperation::Add);
    color.setAlphaBlendOperation(MTLBlendOperation::Add);
    let (src_rgb, src_alpha, dst_rgb, dst_alpha) = match shader {
        Shader::Cover => (
            Factor::DestinationAlpha,
            Factor::Zero,
            Factor::OneMinusSourceAlpha,
            Factor::One,
        ),
        Shader::Transition => (
            Factor::One,
            Factor::One,
            Factor::OneMinusBlendAlpha,
            Factor::OneMinusBlendAlpha,
        ),
        _ => (
            Factor::One,
            Factor::One,
            Factor::OneMinusSourceAlpha,
            Factor::OneMinusSourceAlpha,
        ),
    };
    color.setSourceRGBBlendFactor(src_rgb);
    color.setSourceAlphaBlendFactor(src_alpha);
    color.setDestinationRGBBlendFactor(dst_rgb);
    color.setDestinationAlphaBlendFactor(dst_alpha);
    device
        .newRenderPipelineStateWithDescriptor_error(&desc)
        .map_err(BuildError::Metal)
}

#[cfg(all(test, target_os = "macos"))]
mod tests;
