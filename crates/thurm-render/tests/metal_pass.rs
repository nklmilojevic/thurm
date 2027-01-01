#![cfg(target_os = "macos")]

use objc2_foundation::NSString;
use objc2_metal::*;
use std::ptr::NonNull;
use thurm_render::pass::{Clip, Kind, Pass, Segment};

const PROBE: &str = r#"
#include <metal_stdlib>
using namespace metal;
struct Vertex { float4 pos [[position]]; float red; };
vertex Vertex probe_vertex(uint id [[vertex_id]], constant float &red [[buffer(0)]]) {
    return {float4(float(id & 1) * 2 - 1, float(id >> 1) * 2 - 1, 0, 1), red};
}
fragment float4 normal(constant float4 &u [[buffer(0)]]) { return u; }
fragment float4 selection(constant float4 &u [[buffer(0)]]) { return u.bgra; }
fragment float4 trail(float4 p [[position]], constant float4 &u [[buffer(0)]]) {
    if (p.x >= 2 && p.x < 4) discard_fragment();
    return float4(u.x / 6,0,0,1);
}
fragment float4 cover(Vertex v [[stage_in]], constant float4 &u [[buffer(0)]]) {
    return float4(v.red,u.g,u.r,1);
}
"#;

#[test]
fn clipped_layers_restore_quad_bindings_after_trail() {
    let Some(device) = MTLCreateSystemDefaultDevice() else {
        eprintln!("Metal unavailable");
        return;
    };
    let format = MTLPixelFormat::BGRA8Unorm;
    let lib = device
        .newLibraryWithSource_options_error(&NSString::from_str(PROBE), None)
        .unwrap();
    let function = |name: &str| lib.newFunctionWithName(&NSString::from_str(name)).unwrap();
    let pipeline = |name: &str| {
        let desc = MTLRenderPipelineDescriptor::new();
        desc.setVertexFunction(Some(&function("probe_vertex")));
        desc.setFragmentFunction(Some(&function(name)));
        // SAFETY: Every pipeline has color attachment zero.
        unsafe { desc.colorAttachments().objectAtIndexedSubscript(0) }.setPixelFormat(format);
        device
            .newRenderPipelineStateWithDescriptor_error(&desc)
            .unwrap()
    };
    // SAFETY: Both textures have a single 6x1 level.
    let desc = unsafe {
        MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
            format, 6, 1, false,
        )
    };
    desc.setStorageMode(MTLStorageMode::Shared);
    desc.setUsage(MTLTextureUsage::RenderTarget);
    let target = device.newTextureWithDescriptor(&desc).unwrap();
    desc.setUsage(MTLTextureUsage::ShaderRead);
    let empty = device.newTextureWithDescriptor(&desc).unwrap();

    let mut quads = [[0f32; 16]; 2];
    quads[1][0] = 1.;
    // SAFETY: Metal copies both initialized 64-byte instances.
    let buffer = unsafe {
        device.newBufferWithBytes_length_options(
            NonNull::from(&quads).cast(),
            size_of_val(&quads),
            MTLResourceOptions::StorageModeShared,
        )
    }
    .unwrap();
    let segment = |start, clip, kind| Segment {
        start,
        count: 1,
        texture: None,
        clip,
        kind,
    };
    let rect = |x, width| MTLScissorRect {
        x,
        y: 0,
        width,
        height: 1,
    };
    let mut green = [0; 80];
    green[4..8].copy_from_slice(&1f32.to_ne_bytes());
    green[12..16].copy_from_slice(&1f32.to_ne_bytes());
    let mut red = green;
    red[..8].rotate_left(4);
    let mut trail = [0; 128];
    trail[..4].copy_from_slice(&6f32.to_ne_bytes());
    trail[4..8].copy_from_slice(&1f32.to_ne_bytes());
    let queue = device.newCommandQueue().unwrap();
    let commands = queue.commandBuffer().unwrap();
    let pass = Pass {
        commands: &commands,
        target: &target,
        clear: [1., 1., 1., 0.2],
        buffer: Some(&buffer),
        gray: &empty,
        color: &empty,
        empty: &empty,
        normal: &pipeline("normal"),
        selection: &pipeline("selection"),
        cover: &pipeline("cover"),
        full: rect(4, 1),
        grid: rect(1, 4),
        band: rect(3, usize::MAX),
        uniforms: &green,
        band_uniforms: Some(&red),
        trail: Some((&pipeline("trail"), &trail)),
        segments: &[
            segment(0, Clip::Grid, Kind::Normal),
            segment(0, Clip::Band, Kind::Selection),
            segment(1, Clip::Full, Kind::Overlay),
        ],
    };
    // SAFETY: The probe uses only initialized fields and all resources stay
    // alive on this device until the command buffer completes.
    assert!(unsafe { pass.encode() });
    commands.commit();
    commands.waitUntilCompleted();
    assert_eq!(commands.status(), MTLCommandBufferStatus::Completed);
    let mut pixels = [[0u8; 4]; 6];
    let region = MTLRegion {
        origin: MTLOrigin { x: 0, y: 0, z: 0 },
        size: MTLSize {
            width: 6,
            height: 1,
            depth: 1,
        },
    };
    // SAFETY: One full BGRA row in shared memory, after GPU completion.
    unsafe {
        target.getBytes_bytesPerRow_fromRegion_mipmapLevel(
            NonNull::from(&mut pixels).cast(),
            size_of_val(&pixels),
            region,
            0,
        );
    }
    assert_eq!(
        pixels,
        [
            [51; 4],            // premultiplied clear
            [0, 0, 255, 255],   // trail
            [0, 255, 0, 255],   // grid
            [255, 0, 0, 255],   // selection with band uniforms
            [0, 255, 255, 255], // second quad plus restored green
            [255, 0, 0, 255],   // band clipped at the target edge
        ]
    );
}
