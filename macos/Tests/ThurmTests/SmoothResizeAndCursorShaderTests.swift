import AppKit
import Metal
import QuartzCore
import XCTest
@testable import Thurm
import CThurm

private final class SmoothTestDrawable: NSObject, CAMetalDrawable {
    let texture: MTLTexture
    unowned let layer: CAMetalLayer
    let drawableID: Int = 0
    var presentedTime: CFTimeInterval = 0

    init(texture: MTLTexture, layer: CAMetalLayer) {
        self.texture = texture
        self.layer = layer
    }

    func present() { presentedTime = CACurrentMediaTime() }
    func present(at presentationTime: CFTimeInterval) { self.presentedTime = presentationTime }
    func present(afterMinimumDuration duration: CFTimeInterval) { presentedTime = CACurrentMediaTime() }
    func addPresentedHandler(_ block: @escaping MTLDrawablePresentedHandler) {}
}

private final class SmoothTestMetalLayer: CAMetalLayer {
    var lastDrawable: SmoothTestDrawable?

    override init() {
        super.init()
        presentsWithTransaction = true
    }

    required init?(coder: NSCoder) {
        fatalError("init(coder:) is not supported")
    }

    override func nextDrawable() -> (any CAMetalDrawable)? {
        let w = Int(drawableSize.width)
        let h = Int(drawableSize.height)
        guard let device, w > 0, h > 0 else { return nil }
        let desc = MTLTextureDescriptor.texture2DDescriptor(
            pixelFormat: .bgra8Unorm, width: w, height: h, mipmapped: false
        )
        desc.usage = [.renderTarget, .shaderRead]
        desc.storageMode = .shared
        guard let texture = device.makeTexture(descriptor: desc) else { return nil }
        let drawable = SmoothTestDrawable(texture: texture, layer: self)
        lastDrawable = drawable
        return drawable
    }
}

private struct SmoothPixelBuffer {
    let width: Int
    let height: Int
    let bytes: [UInt8]

    func maxAlpha() -> UInt8 {
        var best: UInt8 = 0
        for i in stride(from: 3, to: bytes.count, by: 4) {
            if bytes[i] > best { best = bytes[i] }
        }
        return best
    }

    func nonZeroPixelCount() -> Int {
        var count = 0
        for i in stride(from: 0, to: bytes.count, by: 4) {
            if bytes[i] != 0 || bytes[i + 1] != 0 || bytes[i + 2] != 0 || bytes[i + 3] != 0 {
                count += 1
            }
        }
        return count
    }

    func differs(from other: SmoothPixelBuffer) -> Bool {
        bytes != other.bytes
    }
}

@MainActor
final class SmoothResizeAndCursorShaderTests: XCTestCase {
    private var savedConfig: AppConfig?
    private var savedFontSettings: (@MainActor () -> (any FontSettings, CGFloat))?

    override func setUp() async throws {
        try await super.setUp()
        _ = NSApplication.shared
        savedConfig = SessionManager.shared.config
        let cfg = AppConfig()
        SessionManager.shared.config = cfg
        savedFontSettings = FontShaper.settings
        FontShaper.settings = { (cfg, 16) }
        FontShaper.invalidateAll()
    }

    override func tearDown() async throws {
        MetalContext.shared?.waitForGPU()
        FontShaper.settings = savedFontSettings
        FontShaper.invalidateAll()
        if let savedConfig {
            SessionManager.shared.config = savedConfig
            self.savedConfig = nil
        }
        try await super.tearDown()
    }

    private func requireMetal() throws -> MetalContext {
        try XCTSkipIf(MTLCreateSystemDefaultDevice() == nil, "no Metal device")
        return try XCTUnwrap(MetalContext.shared, "Metal pipeline initialization failed")
    }

    private func makeShaper(device: MTLDevice) throws -> FontShaper {
        let fontURL = URL(fileURLWithPath: #filePath)
            .deletingLastPathComponent()
            .deletingLastPathComponent()
            .deletingLastPathComponent()
            .appendingPathComponent("Resources/fonts/JetBrainsMono-Regular.ttf")
        CTFontManagerRegisterFontsForURL(fontURL as CFURL, .process, nil)
        let cfg = AppConfig()
        cfg.fontFamily = "JetBrains Mono"
        return try XCTUnwrap(FontShaper(config: cfg, fontSize: 16, scale: 2, device: device))
    }

    private func readTexture(_ texture: MTLTexture) -> SmoothPixelBuffer {
        MetalContext.shared?.waitForGPU()
        let w = texture.width
        let h = texture.height
        var buf = [UInt8](repeating: 0, count: w * h * 4)
        texture.getBytes(&buf, bytesPerRow: w * 4, from: MTLRegionMake2D(0, 0, w, h), mipmapLevel: 0)
        return SmoothPixelBuffer(width: w, height: h, bytes: buf)
    }

    private func makeCell(ch: UInt32 = 32, fg: UInt32 = 0xFFFFFF, bg: UInt32 = 0x0E1116,
                          flags: UInt16 = CellFlag.defaultBackground) -> thurm_cell {
        var c = thurm_cell()
        c.ch = ch
        c.fg = fg
        c.bg = bg
        c.ul = kNoColor
        c.flags = flags
        return c
    }

    private func makeGridCells(lines: [String], cols: Int, fg: UInt32 = 0xD6DDE6, bg: UInt32 = 0x0E1116) -> [thurm_cell] {
        lines.flatMap { line in
            let scalars = Array(line.unicodeScalars.prefix(cols))
            return (0..<cols).map { c in
                makeCell(ch: c < scalars.count ? scalars[c].value : 32, fg: fg, bg: bg)
            }
        }
    }

    // MARK: - 1. Config Decoding

    func testAppConfigDecodesSmoothResizeAndCursorShaderSettings() {
        let cfg = AppConfig()
        XCTAssertTrue(cfg.smoothResize)
        XCTAssertEqual(cfg.cursorShader, .none)
        XCTAssertEqual(cfg.cursorShaderCustomPath, "")

        for preset in CursorShaderPreset.allCases {
            cfg.apply([
                "config": [
                    "terminal": ["smooth_resize": false],
                    "cursor": [
                        "shader": preset.rawValue,
                        "shader_custom_path": "/tmp/example.glsl",
                    ],
                ]
            ])
            XCTAssertFalse(cfg.smoothResize)
            XCTAssertEqual(cfg.cursorShader, preset)
            XCTAssertEqual(cfg.cursorShaderCustomPath, "/tmp/example.glsl")
        }

        XCTAssertEqual(
            CursorShaderSource.resolve(preset: .blaze, customPath: ""),
            .preset(.blaze)
        )
        XCTAssertEqual(
            CursorShaderSource.resolve(preset: .none, customPath: "  "),
            .none
        )
        XCTAssertEqual(
            CursorShaderSource.resolve(preset: .blaze, customPath: "/tmp/custom.glsl"),
            .custom(path: "/tmp/custom.glsl")
        )
    }

    // MARK: - 2. RowReflowPlanner

    func testRowReflowPlannerShouldAnimateGuards() {
        XCTAssertTrue(RowReflowPlanner.shouldAnimate(
            oldModes: 0, newModes: 0, smoothResize: true, reduceMotion: false, duration: 0.14
        ))
        XCTAssertFalse(RowReflowPlanner.shouldAnimate(
            oldModes: TermMode.altScreen, newModes: 0, smoothResize: true, reduceMotion: false, duration: 0.14
        ))
        XCTAssertFalse(RowReflowPlanner.shouldAnimate(
            oldModes: 0, newModes: TermMode.altScreen, smoothResize: true, reduceMotion: false, duration: 0.14
        ))
        XCTAssertFalse(RowReflowPlanner.shouldAnimate(
            oldModes: 0, newModes: 0, smoothResize: false, reduceMotion: false, duration: 0.14
        ))
        XCTAssertFalse(RowReflowPlanner.shouldAnimate(
            oldModes: 0, newModes: 0, smoothResize: true, reduceMotion: true, duration: 0.14
        ))
        XCTAssertFalse(RowReflowPlanner.shouldAnimate(
            oldModes: 0, newModes: 0, smoothResize: true, reduceMotion: false, duration: 0
        ))
    }

    func testRowReflowPlannerMatchingSlidingAndEdgeCases() {
        // Empty grid edge case.
        XCTAssertTrue(RowReflowPlanner.plan(
            oldRows: [], newRows: [], oldCols: 80, newCols: 80,
            oldCellHeight: 20, newCellHeight: 20, oldPadY: 6, newPadY: 6,
            viewportHeight: 400, progress: 0.5
        ).isEmpty)

        // Vertical grow + shift: old rows 0..2 move to new rows 2..4, rows 0..1 are newly revealed.
        let oldLines = ["alpha line", "beta line", ""]
        let newLines = ["revealed 1", "revealed 2", "alpha line", "beta line", ""]
        let oldCells = makeGridCells(lines: oldLines, cols: 20)
        let newCells = makeGridCells(lines: newLines, cols: 20)
        let oldSigs = RowReflowPlanner.signatures(cells: oldCells, rowClusters: [[:], [:], [:]], cols: 20, rows: 3)
        let newSigs = RowReflowPlanner.signatures(cells: newCells, rowClusters: [[:], [:], [:], [:], [:]], cols: 20, rows: 5)

        XCTAssertTrue(oldSigs[2].isBlank)
        XCTAssertTrue(newSigs[4].isBlank)

        let matched = RowReflowPlanner.matchRows(old: oldSigs, new: newSigs, oldCols: 20, newCols: 20)
        XCTAssertEqual(matched, [nil, nil, 0, 1, nil], "blank rows must not match; non-blank rows match monotonically")

        let stripsMid = RowReflowPlanner.plan(
            oldRows: oldSigs, newRows: newSigs, oldCols: 20, newCols: 20,
            oldCellHeight: 20, newCellHeight: 20, oldPadY: 10, newPadY: 10,
            viewportHeight: 200, progress: 0.5
        )
        let alphaStrip = stripsMid.first { $0.isMatched && $0.sourceTop == 50 }
        XCTAssertNotNil(alphaStrip)
        // oldTop = 10, newTop = 50, midpoint = 30.
        XCTAssertEqual(alphaStrip?.destTop ?? -1, 30, accuracy: 0.01)
        XCTAssertEqual(alphaStrip?.opacity ?? -1, 1.0, accuracy: 0.01)

        // Newly revealed rows fade in smoothly (smoothstep(0.5) = 0.5).
        let revealedStrip = stripsMid.first { !$0.isMatched && $0.sourceTop == 10 }
        XCTAssertEqual(revealedStrip?.opacity ?? -1, 0.5, accuracy: 0.01)

        // Shrink + horizontal re-wrap prefix match: long line wrapped differently at newCols.
        let longLine = "prefix_match_long_identifier_value"
        let wrapOld = RowReflowPlanner.signatures(
            cells: makeGridCells(lines: [String(longLine.prefix(16))], cols: 16),
            rowClusters: [[:]], cols: 16, rows: 1
        )
        let wrapNew = RowReflowPlanner.signatures(
            cells: makeGridCells(lines: ["other", longLine], cols: 40),
            rowClusters: [[:], [:]], cols: 40, rows: 2
        )
        let wrapMatched = RowReflowPlanner.matchRows(old: wrapOld, new: wrapNew, oldCols: 16, newCols: 40)
        XCTAssertEqual(wrapMatched, [nil, 0])

        // Concealed (SGR 8 hidden) cells are blanked in row signatures.
        var secretCells = makeGridCells(lines: ["topsecret"], cols: 12)
        for i in 0..<secretCells.count { secretCells[i].flags |= CellFlag.hidden }
        let secretSigs = RowReflowPlanner.signatures(cells: secretCells, rowClusters: [[:]], cols: 12, rows: 1)
        XCTAssertTrue(secretSigs[0].isBlank)
    }

    // MARK: - 3. Smooth Resize Metal GPU Render & Texture Release

    func testSmoothResizeMetalRenderingAndIdleTextureRelease() throws {
        let ctx = try requireMetal()
        let shaper = try makeShaper(device: ctx.device)
        let renderer = TerminalRenderer()
        let layer = SmoothTestMetalLayer()
        layer.device = ctx.device
        layer.drawableSize = CGSize(width: 400, height: 240)

        renderer.snapshot.show(lines: ["line one", "line two", "prompt> "], cols: 20, fg: 0xFFFFFF, bg: 0x0E1116)
        var params = RenderParams(
            pane: .local(1),
            shaper: shaper,
            padX: 8,
            padY: 8,
            viewportWidth: 400,
            viewportHeight: 240,
            focused: true,
            cursorOn: true,
            cursorThickness: 2,
            dim: 0,
            dimFill: 0.3,
            flash: 0,
            opacity: 1,
            themeBackground: 0x0E1116,
            themeForeground: 0xFFFFFF,
            hoverLink: 0,
            hoverSpan: nil
        )
        XCTAssertTrue(renderer.draw(layer: layer, params: params))
        XCTAssertFalse(renderer.hasActiveResizeTexturesForTesting)

        // Resize to new dimensions and draw at smoothResizeProgress = 0.25.
        layer.drawableSize = CGSize(width: 480, height: 320)
        params.viewportWidth = 480
        params.viewportHeight = 320
        params.smoothResizeProgress = 0.25
        renderer.snapshot.show(lines: ["new header", "line one", "line two", "prompt> ", ""], cols: 24, fg: 0xFFFFFF, bg: 0x0E1116)

        XCTAssertTrue(renderer.draw(layer: layer, params: params))
        XCTAssertTrue(renderer.hasActiveResizeTexturesForTesting)
        let texMid = try XCTUnwrap(layer.lastDrawable?.texture)
        let pixelsMid = readTexture(texMid)
        XCTAssertGreaterThan(pixelsMid.nonZeroPixelCount(), 0)

        // Transition completes -> direct path frees offscreen transition textures.
        params.smoothResizeProgress = -1
        XCTAssertTrue(renderer.draw(layer: layer, params: params))
        XCTAssertFalse(renderer.hasActiveResizeTexturesForTesting)

        // Alt-screen skips transition textures even if progress is non-negative.
        var altInfo = thurm_grid_info()
        altInfo.cols = 30
        altInfo.rows = 6
        altInfo.foreground = 0xFFFFFF
        altInfo.background = 0x0E1116
        altInfo.modes = TermMode.altScreen
        let altCells = makeGridCells(lines: Array(repeating: "alt", count: 6), cols: 30)
        renderer.snapshot.applyTestFrame(info: altInfo, cells: altCells)
        params.smoothResizeProgress = 0.4
        XCTAssertTrue(renderer.draw(layer: layer, params: params))
        XCTAssertFalse(renderer.hasActiveResizeTexturesForTesting)
    }

    // MARK: - 4. Cursor Shader Presets, Custom GLSL Transpiler & File Security

    func testCursorUniformsLayoutMatchesMetal() {
        XCTAssertEqual(MemoryLayout<CursorShaderUniforms>.stride, 112)
        XCTAssertEqual(MemoryLayout<RowStripInstance>.stride, 16)
        XCTAssertEqual(MemoryLayout<ResizeUniforms>.stride, 32)
    }

    func testAllNineBuiltInCursorShaderPresetsCompileAndRenderTrails() throws {
        let ctx = try requireMetal()
        let cache = CursorShaderPipelineCache(device: ctx.device)
        XCTAssertNil(cache.pipeline(for: .none))

        let presets = CursorShaderPreset.allCases.filter { $0 != .none }
        XCTAssertEqual(presets.count, 9)

        let w = 256
        let h = 128
        let desc = MTLTextureDescriptor.texture2DDescriptor(
            pixelFormat: .bgra8Unorm, width: w, height: h, mipmapped: false
        )
        desc.usage = [.renderTarget, .shaderRead]
        desc.storageMode = .shared
        let target = try XCTUnwrap(ctx.device.makeTexture(descriptor: desc))

        for preset in presets {
            let pipeline = try XCTUnwrap(cache.pipeline(for: .preset(preset)), "preset \(preset.rawValue) failed")
            var activeUniforms = CursorShaderUniforms(
                iResolution: SIMD3<Float>(Float(w), Float(h), 1.0),
                iCurrentCursor: SIMD4<Float>(180, 72, 12, 24),
                iPreviousCursor: SIMD4<Float>(30, 72, 12, 24),
                iCurrentCursorColor: SIMD4<Float>(0.5, 0.8, 1.0, 1.0),
                iPreviousCursorColor: SIMD4<Float>(1.0, 0.6, 0.2, 1.0),
                iTime: 0.12,
                iTimeDelta: 0.016,
                iTimeCursorChange: 0.0,
                duration: 0.45,
                iFrame: 5,
                displayP3: 0
            )
            renderCursorPass(ctx: ctx, pipeline: pipeline, target: target, uniforms: &activeUniforms)
            let activePixels = readTexture(target)
            XCTAssertGreaterThan(activePixels.maxAlpha(), 0, "preset \(preset.rawValue) drew zero alpha mid-trail")

            var expiredUniforms = activeUniforms
            expiredUniforms.iTime = 0.60
            renderCursorPass(ctx: ctx, pipeline: pipeline, target: target, uniforms: &expiredUniforms)
            let expiredPixels = readTexture(target)
            XCTAssertEqual(expiredPixels.maxAlpha(), 0, "preset \(preset.rawValue) should fade completely when expired")
        }
    }

    func testCustomShadertoyTranspilerAndFallbacks() throws {
        let ctx = try requireMetal()
        let glsl = """
        #version 330 core
        precision highp float;
        uniform vec3 iResolution;
        uniform float iTime;
        uniform float iTimeCursorChange;
        uniform vec4 iCurrentCursor;
        uniform vec4 iPreviousCursor;
        uniform vec4 iCurrentCursorColor;
        uniform sampler2D iChannel0;

        const float DURATION = 0.45;

        float sdSeg(in vec2 p, in vec2 a, in vec2 b) {
            vec2 pa = p - a;
            vec2 ba = b - a;
            float h = clamp(dot(pa, ba) / max(dot(ba, ba), 1e-4), 0.0, 1.0);
            return length(pa - ba * h);
        }

        void mainImage(out vec4 fragColor, in vec2 fragCoord) {
            vec2 uv = fragCoord / iResolution.xy;
            vec4 bg = texture(iChannel0, uv);
            vec2 a = vec2(iPreviousCursor.x + iPreviousCursor.z * 0.5, iPreviousCursor.y - iPreviousCursor.w * 0.5);
            vec2 b = vec2(iCurrentCursor.x + iCurrentCursor.z * 0.5, iCurrentCursor.y - iCurrentCursor.w * 0.5);
            float t = clamp((iTime - iTimeCursorChange) / DURATION, 0.0, 1.0);
            float d = sdSeg(fragCoord, a, b);
            // Reversed smoothstep and negative pow base must remain UB-safe.
            float edge = smoothstep(8.0, 0.0, d);
            float safePow = pow(-0.5, 2.0);
            float fade = (1.0 - t) + safePow * 0.0;
            float pulse = mod(t * 4.0, 1.0) * 0.0 + fade;
            fragColor = mix(bg, vec4(iCurrentCursorColor.rgb, 1.0), edge * pulse);
        }
        """

        let transpiled = try CursorShaderTranspiler.transpile(glsl: glsl).get()
        let lib = try ctx.device.makeLibrary(source: transpiled, options: nil)
        let pipeline = try CursorShaderPipelineCache.makePipeline(
            device: ctx.device,
            library: lib,
            fragmentName: "cursor_overlay_fragment",
            label: "Custom GLSL test"
        )

        let w = 200
        let h = 100
        let desc = MTLTextureDescriptor.texture2DDescriptor(
            pixelFormat: .bgra8Unorm, width: w, height: h, mipmapped: false
        )
        desc.usage = [.renderTarget, .shaderRead]
        desc.storageMode = .shared
        let target = try XCTUnwrap(ctx.device.makeTexture(descriptor: desc))
        var uniforms = CursorShaderUniforms(
            iResolution: SIMD3<Float>(Float(w), Float(h), 1.0),
            iCurrentCursor: SIMD4<Float>(160, 60, 10, 20),
            iPreviousCursor: SIMD4<Float>(20, 60, 10, 20),
            iCurrentCursorColor: SIMD4<Float>(0.2, 0.9, 0.5, 1.0),
            iPreviousCursorColor: SIMD4<Float>(0.2, 0.9, 0.5, 1.0),
            iTime: 0.1,
            iTimeDelta: 0.016,
            iTimeCursorChange: 0.0,
            duration: 0.45,
            iFrame: 1,
            displayP3: 0
        )
        renderCursorPass(ctx: ctx, pipeline: pipeline, target: target, uniforms: &uniforms)
        XCTAssertGreaterThan(readTexture(target).maxAlpha(), 0)

        // Invalid GLSL must fail gracefully.
        XCTAssertEqual(
            CursorShaderTranspiler.transpile(glsl: "void helper() {}"),
            .failure(.missingMainImage)
        )

        // Custom file validation: regular file works; symlink, directory, oversized, and syntax error fall back to nil.
        let dir = FileManager.default.temporaryDirectory
            .appendingPathComponent("thurm-cursor-shader-tests-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }

        let goodFile = dir.appendingPathComponent("good.glsl")
        try glsl.write(to: goodFile, atomically: true, encoding: .utf8)
        let cache = CursorShaderPipelineCache(device: ctx.device)
        XCTAssertNotNil(cache.pipeline(for: .custom(path: goodFile.path)))

        let symlinkFile = dir.appendingPathComponent("link.glsl")
        try FileManager.default.createSymbolicLink(at: symlinkFile, withDestinationURL: goodFile)
        XCTAssertNil(cache.pipeline(for: .custom(path: symlinkFile.path)))

        let hugeFile = dir.appendingPathComponent("huge.glsl")
        let hugeText = String(repeating: "// pad\n", count: 12_000) + glsl
        try hugeText.write(to: hugeFile, atomically: true, encoding: .utf8)
        XCTAssertNil(cache.pipeline(for: .custom(path: hugeFile.path)))

        let brokenFile = dir.appendingPathComponent("broken.glsl")
        try "void mainImage(out vec4 c, in vec2 p) { syntax_error_here( }".write(
            to: brokenFile, atomically: true, encoding: .utf8
        )
        XCTAssertNil(cache.pipeline(for: .custom(path: brokenFile.path)))
        XCTAssertNil(cache.pipeline(for: .custom(path: dir.path)))
    }

    // MARK: - 5. Cross-Pane Cursor Timeline & Overlay

    func testCursorEffectTimelineCrossPaneAndExpiry() throws {
        var timeline = CursorEffectTimeline()
        let tab1 = NSObject()
        let tab2 = NSObject()
        let tab1ID = ObjectIdentifier(tab1)
        let tab2ID = ObjectIdentifier(tab2)
        let color = SIMD4<Float>(1, 1, 1, 1)

        // Initial cursor placement does not emit a trail.
        XCTAssertFalse(timeline.recordCursor(
            pane: .local(1), tabID: tab1ID,
            rect: SIMD4<Float>(20, 20, 10, 20), color: color,
            now: 100.0, duration: 0.45
        ))
        XCTAssertFalse(timeline.isActive(at: 100.0))

        // Jump within pane 1 -> starts trail.
        XCTAssertTrue(timeline.recordCursor(
            pane: .local(1), tabID: tab1ID,
            rect: SIMD4<Float>(120, 20, 10, 20), color: color,
            now: 100.1, duration: 0.45
        ))
        XCTAssertTrue(timeline.isActive(at: 100.2))
        let u1 = try XCTUnwrap(timeline.uniforms(at: 100.2, viewportSize: SIMD2<Float>(800, 600), displayP3: false))
        // Bottom-up Y conversion: 600 - 20 = 580.
        XCTAssertEqual(u1.iCurrentCursor, SIMD4<Float>(120, 580, 10, 20))
        XCTAssertEqual(u1.iPreviousCursor, SIMD4<Float>(20, 580, 10, 20))

        // Cross-pane jump from pane 1 to pane 2 in same tab -> starts trail across split boundary.
        XCTAssertTrue(timeline.recordCursor(
            pane: .local(2), tabID: tab1ID,
            rect: SIMD4<Float>(520, 300, 10, 20), color: color,
            now: 100.3, duration: 0.45
        ))
        let u2 = try XCTUnwrap(timeline.uniforms(at: 100.4, viewportSize: SIMD2<Float>(800, 600), displayP3: false))
        XCTAssertEqual(u2.iPreviousCursor, SIMD4<Float>(120, 580, 10, 20))
        XCTAssertEqual(u2.iCurrentCursor, SIMD4<Float>(520, 300, 10, 20))

        // Expiry stops trail completely.
        XCTAssertFalse(timeline.isActive(at: 100.76))
        XCTAssertNil(timeline.uniforms(at: 100.76, viewportSize: SIMD2<Float>(800, 600), displayP3: false))

        // Tab switch resets cleanly without emitting a cross-tab trail.
        XCTAssertFalse(timeline.recordCursor(
            pane: .local(3), tabID: tab2ID,
            rect: SIMD4<Float>(40, 40, 10, 20), color: color,
            now: 101.0, duration: 0.45
        ))
        XCTAssertFalse(timeline.isActive(at: 101.0))

        // Overlay view is non-hit-testing and hides cleanly on stopAndHide().
        let router = CursorEffectRouter()
        let overlay = CursorEffectOverlayView(router: router)
        router.overlayView = overlay
        XCTAssertNil(overlay.hitTest(NSPoint(x: 10, y: 10)))
        XCTAssertTrue(overlay.isHidden)
        XCTAssertFalse(overlay.hasActiveDisplayLinkForTesting)
    }

    func testCursorEffectOverlayViewDrawsAndExpiresCleanly() throws {
        let ctx = try requireMetal()
        let cfg = AppConfig()
        cfg.cursorShader = .blaze
        let router = CursorEffectRouter()
        let overlay = CursorEffectOverlayView(router: router)
        router.overlayView = overlay
        router.applyConfig(cfg)
        XCTAssertTrue(router.hasActivePipeline)

        let layer = SmoothTestMetalLayer()
        layer.device = ctx.device
        layer.drawableSize = CGSize(width: 300, height: 200)

        let tab = TabItem(root: .split(axis: .horizontal, ratio: 0.5,
                                       first: .leaf(.local(10)), second: .leaf(.local(11))),
                          focused: .local(10), zoomed: nil)
        tab.content.frame = NSRect(x: 0, y: 0, width: 300, height: 200)
        tab.content.layoutSubtreeIfNeeded()

        let win = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 300, height: 200),
                           styleMask: [.titled], backing: .buffered, defer: false)
        win.isReleasedWhenClosed = false
        win.contentView = tab.content
        tab.content.addSubview(overlay)
        overlay.frame = tab.content.bounds

        let v1 = try XCTUnwrap(tab.content.views[.local(10)])
        let v2 = try XCTUnwrap(tab.content.views[.local(11)])
        let color = SIMD4<Float>(1, 0.7, 0.2, 1)

        // First cursor report sets baseline without drawing.
        router.reportCursor(from: v1, pane: .local(10), tab: tab,
                            localRect: CGRect(x: 10, y: 10, width: 8, height: 16),
                            color: color, now: 10.0)
        XCTAssertFalse(overlay.drawFrame(at: 10.0, layer: layer))

        // Cross-pane jump triggers active trail drawing onto the overlay layer.
        router.reportCursor(from: v2, pane: .local(11), tab: tab,
                            localRect: CGRect(x: 40, y: 40, width: 8, height: 16),
                            color: color, now: 10.1)
        XCTAssertTrue(overlay.drawFrame(at: 10.2, layer: layer))
        let tex = try XCTUnwrap(layer.lastDrawable?.texture)
        XCTAssertGreaterThan(readTexture(tex).maxAlpha(), 0)

        // After trail duration expires, drawFrame returns false and stopAndHide clears/hides.
        XCTAssertFalse(overlay.drawFrame(at: 10.7, layer: layer))
        overlay.stopAndHide()
        XCTAssertTrue(overlay.isHidden)
        XCTAssertFalse(overlay.hasActiveDisplayLinkForTesting)

        // Setting shader to none disables pipeline and hides overlay.
        cfg.cursorShader = .none
        router.applyConfig(cfg)
        XCTAssertFalse(router.hasActivePipeline)
        XCTAssertTrue(overlay.isHidden)
        tab.content.detachAll()
        win.close()
    }

    // MARK: - 6. Shared-Source Safety Check (Renderer.swift -> thurm-ios)

    func testSharedRendererAndShaderSourceHaveNoAppKitReferences() throws {
        let root = URL(fileURLWithPath: #filePath)
            .deletingLastPathComponent()
            .deletingLastPathComponent()
            .deletingLastPathComponent()
            .appendingPathComponent("Sources/Thurm")

        for filename in ["Renderer.swift", "CursorEffectShader.swift"] {
            let source = try String(contentsOf: root.appendingPathComponent(filename), encoding: .utf8)
            XCTAssertFalse(source.contains("import AppKit"), "\(filename) must not import AppKit")
            let forbiddenSymbols = ["NSView", "NSWindow", "NSColor", "NSRect", "NSSize", "NSWorkspace", "NSApplication", "NSApp"]
            for sym in forbiddenSymbols {
                XCTAssertFalse(source.contains(sym), "\(filename) must not reference AppKit symbol \(sym)")
            }
        }
    }

    private func renderCursorPass(ctx: MetalContext,
                                  pipeline: MTLRenderPipelineState,
                                  target: MTLTexture,
                                  uniforms: inout CursorShaderUniforms) {
        let pass = MTLRenderPassDescriptor()
        pass.colorAttachments[0].texture = target
        pass.colorAttachments[0].loadAction = .clear
        pass.colorAttachments[0].storeAction = .store
        pass.colorAttachments[0].clearColor = MTLClearColor(red: 0, green: 0, blue: 0, alpha: 0)
        guard let cb = ctx.queue.makeCommandBuffer(),
              let enc = cb.makeRenderCommandEncoder(descriptor: pass) else {
            XCTFail("could not create command encoder")
            return
        }
        enc.setRenderPipelineState(pipeline)
        enc.setViewport(MTLViewport(originX: 0, originY: 0,
                                    width: Double(target.width), height: Double(target.height),
                                    znear: 0, zfar: 1))
        enc.setScissorRect(MTLScissorRect(x: 0, y: 0, width: target.width, height: target.height))
        enc.setFragmentBytes(&uniforms, length: MemoryLayout<CursorShaderUniforms>.stride, index: 0)
        enc.drawPrimitives(type: .triangleStrip, vertexStart: 0, vertexCount: 4)
        enc.endEncoding()
        ctx.commit(cb, countsAsFrame: false)
    }
}
