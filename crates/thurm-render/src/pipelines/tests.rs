use super::*;
use objc2_metal::*;

fn library(device: &Device, swift: &str, name: &str) -> Retained<Library> {
    // Compile the same multiline MSL literals the host supplies.
    let (_, literal) = swift.split_once(&format!("let {name} = \"\"\"")).unwrap();
    let (source, _) = literal.split_once("\"\"\"").unwrap();
    compile(device, &NSString::from_str(source)).unwrap()
}

const RENDERER: &str = include_str!("../../../../macos/Sources/Thurm/Renderer.swift");

#[test]
fn specializes_quads_and_builds_all_cursor_presets() {
    let Some(device) = MTLCreateSystemDefaultDevice() else {
        eprintln!("Metal unavailable");
        return;
    };
    let lib = library(&device, RENDERER, "shaderSource");
    let label = NSString::from_str("test");
    for shader in [Shader::Quad, Shader::Pulse, Shader::Cover] {
        build(&device, &lib, shader, &label).unwrap();
    }
    let presets = library(
        &device,
        include_str!("../../../../macos/Sources/Thurm/CursorEffectShader.swift"),
        "metalSource",
    );
    for preset in [
        "warp",
        "sweep",
        "comet",
        "blaze",
        "blaze_tapered",
        "blaze_no_trail",
        "rainbow",
        "gradient",
        "frozen",
    ] {
        let name = NSString::from_str(&format!("cursor_preset_{preset}"));
        build(&device, &presets, Shader::Cursor(&name), &label).unwrap();
    }
    assert!(matches!(
        build(&device, &presets, Shader::Cursor(&label), &label),
        Err(BuildError::MissingFunction)
    ));
}

#[test]
fn resize_blends_previous_frame_over_last_strip_batch() {
    let Some(device) = MTLCreateSystemDefaultDevice() else {
        eprintln!("Metal unavailable");
        return;
    };
    let lib = library(&device, RENDERER, "shaderSource");
    let label = NSString::from_str("test");
    let strip = build(&device, &lib, Shader::Strip, &label).unwrap();
    let transition = build(&device, &lib, Shader::Transition, &label).unwrap();
    // SAFETY: Single 1x1 level in BGRA8 format.
    let desc = unsafe {
        MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
            MTLPixelFormat::BGRA8Unorm,
            1,
            1,
            false,
        )
    };
    desc.setUsage(MTLTextureUsage::RenderTarget | MTLTextureUsage::ShaderRead);
    desc.setStorageMode(MTLStorageMode::Shared);
    let region = MTLRegion {
        origin: MTLOrigin { x: 0, y: 0, z: 0 },
        size: MTLSize {
            width: 1,
            height: 1,
            depth: 1,
        },
    };
    let pixel = |color: [u8; 4]| {
        let tex = device.newTextureWithDescriptor(&desc).unwrap();
        // SAFETY: Metal copies exactly one four-byte pixel.
        unsafe {
            tex.replaceRegion_mipmapLevel_withBytes_bytesPerRow(
                region,
                0,
                NonNull::from(&color).cast(),
                4,
            );
        }
        tex
    };
    let target = pixel([0; 4]);
    let scene = pixel([0, 100, 0, 255]);
    let previous = pixel([0, 0, 200, 255]);
    let queue = device.newCommandQueue().unwrap();
    let commands = queue.commandBuffer().unwrap();
    // Only the last strip, just beyond the 4 KiB boundary, shows the scene.
    let mut strips = [Strip {
        source_top: 0.,
        dest_top: 0.,
        height: 1.,
        opacity: 0.,
    }; 257];
    strips[256].opacity = 1.;
    let pass = ResizePass {
        commands: &commands,
        target: &target,
        scene: &scene,
        previous: &previous,
        strip: &strip,
        transition: &transition,
        strips: &strips,
        offset: [0., 0.],
        progress: 0.425,
        clear: [0., 0., 0., 1.],
    };
    // SAFETY: All resources match the pipelines and outlive completion.
    assert!(unsafe { pass.encode() });
    commands.commit();
    commands.waitUntilCompleted();
    assert_eq!(commands.status(), MTLCommandBufferStatus::Completed);
    let mut result = [0u8; 4];
    // SAFETY: The completed shared texture contains exactly four bytes.
    unsafe {
        target.getBytes_bytesPerRow_fromRegion_mipmapLevel(
            NonNull::from(&mut result).cast(),
            4,
            region,
            0,
        );
    }
    assert_eq!(result, [0, 50, 100, 255]);
}
