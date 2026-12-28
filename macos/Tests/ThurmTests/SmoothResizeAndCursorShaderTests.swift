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

    func alpha(x: Int, y: Int) -> UInt8 {
        precondition(x >= 0 && x < width && y >= 0 && y < height)
        return bytes[(y * width + x) * 4 + 3]
    }

    func bgra(x: Int, y: Int) -> (b: UInt8, g: UInt8, r: UInt8, a: UInt8) {
        precondition(x >= 0 && x < width && y >= 0 && y < height)
        let base = (y * width + x) * 4
        return (bytes[base], bytes[base + 1], bytes[base + 2], bytes[base + 3])
    }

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
        XCTAssertEqual(cfg.cursorShaderMinDistance, 2)

        for preset in CursorShaderPreset.allCases {
            cfg.apply([
                "config": [
                    "terminal": ["smooth_resize": false],
                    "cursor": [
                        "shader": preset.rawValue,
                        "shader_custom_path": "/tmp/example.glsl",
                        "shader_min_distance": 5,
                    ],
                ]
            ])
            XCTAssertFalse(cfg.smoothResize)
            XCTAssertEqual(cfg.cursorShader, preset)
            XCTAssertEqual(cfg.cursorShaderCustomPath, "/tmp/example.glsl")
            XCTAssertEqual(cfg.cursorShaderMinDistance, 5)
        }

        cfg.apply(["config": ["cursor": ["shader_min_distance": 0]]])
        XCTAssertEqual(cfg.cursorShaderMinDistance, 0)
        cfg.apply(["config": ["cursor": ["shader_min_distance": -10]]])
        XCTAssertEqual(cfg.cursorShaderMinDistance, 0)
        cfg.apply(["config": ["cursor": ["shader_min_distance": 9999]]])
        XCTAssertEqual(cfg.cursorShaderMinDistance, CursorEffectTimeline.maxMinHorizontalDistance)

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
        let texSettled = try XCTUnwrap(layer.lastDrawable?.texture)
        let pixelsSettled = readTexture(texSettled)
        XCTAssertTrue(pixelsMid.differs(from: pixelsSettled))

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

    func testSmoothResizeTranslucentWindowHasNoAlphaDoubling() throws {
        let ctx = try requireMetal()
        let shaper = try makeShaper(device: ctx.device)

        // 1. Background rendered inside Metal (`backgroundInLayer: false`) at opacity = 0.5:
        // cross-fading strips and prevTex must preserve ~0.5 background alpha (never ~0.75 doubling)
        // both inside the old frame and in newly expanded gutters.
        let renderer = TerminalRenderer()
        let layer = SmoothTestMetalLayer()
        layer.device = ctx.device
        layer.drawableSize = CGSize(width: 320, height: 180)

        renderer.snapshot.show(lines: ["r1", "r2"], cols: 20, fg: 0xFFFFFF, bg: 0x0E1116)
        var params = RenderParams(
            pane: .local(1),
            shaper: shaper,
            padX: 6,
            padY: 6,
            viewportWidth: 320,
            viewportHeight: 180,
            focused: true,
            cursorOn: false,
            cursorThickness: 2,
            dim: 0,
            dimFill: 0.3,
            flash: 0,
            opacity: 0.5,
            themeBackground: 0x0E1116,
            themeForeground: 0xFFFFFF,
            hoverLink: 0,
            hoverSpan: nil,
            backgroundInLayer: false
        )
        XCTAssertTrue(renderer.draw(layer: layer, params: params))

        layer.drawableSize = CGSize(width: 380, height: 220)
        params.viewportWidth = 380
        params.viewportHeight = 220
        params.smoothResizeProgress = 0.35
        renderer.snapshot.show(lines: ["h0", "r1", "r2"], cols: 22, fg: 0xFFFFFF, bg: 0x0E1116)
        XCTAssertTrue(renderer.draw(layer: layer, params: params))
        let tex = try XCTUnwrap(layer.lastDrawable?.texture)
        let pixels = readTexture(tex)
        let bgSampleX = min(310, 6 + shaper.cellWidth * 6)
        let row0MidY = 6 + shaper.cellHeight / 2
        // Unmatched row 0 (newly revealed, empty column): replace compositing preserves ~128 alpha.
        let unmatchedRow0Alpha = pixels.alpha(x: bgSampleX, y: row0MidY)
        XCTAssertGreaterThanOrEqual(unmatchedRow0Alpha, 122)
        XCTAssertLessThanOrEqual(unmatchedRow0Alpha, 133)
        // Inside prevTex region (away from top text rows): matched background strip + prevTex = ~128.
        let innerBgAlpha = pixels.alpha(x: bgSampleX, y: 150)
        XCTAssertGreaterThanOrEqual(innerBgAlpha, 122)
        XCTAssertLessThanOrEqual(innerBgAlpha, 133)
        // Newly expanded right/bottom gutter outside prevTex: fallbackClear + sceneTex = ~128.
        let gutterBgAlpha = pixels.alpha(x: 360, y: 200)
        XCTAssertGreaterThanOrEqual(gutterBgAlpha, 122)
        XCTAssertLessThanOrEqual(gutterBgAlpha, 133)

        // 1b. Opaque light theme (0xFFFFFF): unmatched row 0 must stay pure white (255,255,255,255) with zero darkening.
        let lightRenderer = TerminalRenderer()
        let lightLayer = SmoothTestMetalLayer()
        lightLayer.device = ctx.device
        lightLayer.drawableSize = CGSize(width: 320, height: 180)
        var lightParams = params
        lightParams.opacity = 1.0
        lightParams.themeBackground = 0xFFFFFF
        lightParams.themeForeground = 0x111111
        lightParams.backgroundInLayer = false
        lightParams.smoothResizeProgress = -1
        lightParams.viewportWidth = 320
        lightParams.viewportHeight = 180
        lightRenderer.snapshot.show(lines: ["l1", "l2"], cols: 20, fg: 0x111111, bg: 0xFFFFFF)
        XCTAssertTrue(lightRenderer.draw(layer: lightLayer, params: lightParams))

        lightLayer.drawableSize = CGSize(width: 380, height: 220)
        lightParams.viewportWidth = 380
        lightParams.viewportHeight = 220
        lightParams.smoothResizeProgress = 0.25
        lightRenderer.snapshot.show(lines: ["u0", "l1", "l2"], cols: 22, fg: 0x111111, bg: 0xFFFFFF)
        XCTAssertTrue(lightRenderer.draw(layer: lightLayer, params: lightParams))
        let lightPixels = readTexture(try XCTUnwrap(lightLayer.lastDrawable?.texture))
        let lightRow0 = lightPixels.bgra(x: bgSampleX, y: row0MidY)
        XCTAssertEqual(lightRow0.b, 255)
        XCTAssertEqual(lightRow0.g, 255)
        XCTAssertEqual(lightRow0.r, 255)
        XCTAssertEqual(lightRow0.a, 255)

        // 2. When AppKit CALayer owns the background (`backgroundInLayer: true`), empty background
        // areas stay transparent AND sliding matched strips cleanly occlude overlapping unmatched glyphs.
        let clearLayerRenderer = TerminalRenderer()
        let layer2 = SmoothTestMetalLayer()
        layer2.device = ctx.device
        layer2.drawableSize = CGSize(width: 320, height: 180)
        params.backgroundInLayer = true
        params.smoothResizeProgress = -1
        params.viewportWidth = 320
        params.viewportHeight = 180
        clearLayerRenderer.snapshot.show(lines: ["", ""], cols: 24, fg: 0xFFFFFF, bg: 0x0E1116)
        XCTAssertTrue(clearLayerRenderer.draw(layer: layer2, params: params))

        layer2.drawableSize = CGSize(width: 380, height: 220)
        params.viewportWidth = 380
        params.viewportHeight = 220
        params.smoothResizeProgress = 0.35
        clearLayerRenderer.snapshot.show(lines: ["", "", ""], cols: 28, fg: 0xFFFFFF, bg: 0x0E1116)
        XCTAssertTrue(clearLayerRenderer.draw(layer: layer2, params: params))
        let texClear = try XCTUnwrap(layer2.lastDrawable?.texture)
        XCTAssertEqual(readTexture(texClear).maxAlpha(), 0)

        let occludeRenderer = TerminalRenderer()
        let occludeLayer = SmoothTestMetalLayer()
        occludeLayer.device = ctx.device
        occludeLayer.drawableSize = CGSize(width: 320, height: 180)
        params.viewportWidth = 320
        params.viewportHeight = 180
        params.smoothResizeProgress = -1
        // Old row 0 has spaces on the left (matching new row 1), so at progress = 0.85 (prevAlpha = 0)
        // it slides over the bottom portion of unmatched row 0 ("MMMMMMMM") and must erase it cleanly.
        occludeRenderer.snapshot.show(lines: ["        .", "alpha_one"], cols: 20, fg: 0xFFFFFF, bg: 0x0E1116)
        XCTAssertTrue(occludeRenderer.draw(layer: occludeLayer, params: params))

        occludeLayer.drawableSize = CGSize(width: 360, height: 200)
        params.viewportWidth = 360
        params.viewportHeight = 200
        params.smoothResizeProgress = 0.85
        occludeRenderer.snapshot.show(lines: ["MMMMMMMM", "        .", "alpha_one"], cols: 24, fg: 0xFFFFFF, bg: 0x0E1116)
        XCTAssertTrue(occludeRenderer.draw(layer: occludeLayer, params: params))
        let occludePixels = readTexture(try XCTUnwrap(occludeLayer.lastDrawable?.texture))
        let cellH = shaper.cellHeight
        // Below destTop (= padY + 0.85*cellH): transparent matched strip overwrites unmatched "M"s.
        let occludedBottomY = 6 + Int((Float(cellH) * 0.92).rounded())
        var maxOccludedAlpha: UInt8 = 0
        for px in 6..<(6 + shaper.cellWidth * 4) {
            maxOccludedAlpha = max(maxOccludedAlpha, occludePixels.alpha(x: px, y: occludedBottomY))
        }
        XCTAssertEqual(maxOccludedAlpha, 0, "unmatched glyphs must not bleed under overlapping matched strip")
    }

    func testSmoothResizePermitSafetyOnNilDrawableAndOversizedCap() throws {
        let ctx = try requireMetal()
        let shaper = try makeShaper(device: ctx.device)
        let renderer = TerminalRenderer()
        renderer.snapshot.show(lines: ["abc"], cols: 10, fg: 0xFFFFFF, bg: 0x0E1116)

        final class NilDrawableLayer: CAMetalLayer {
            override func nextDrawable() -> (any CAMetalDrawable)? { nil }
        }
        let nilLayer = NilDrawableLayer()
        nilLayer.device = ctx.device
        nilLayer.drawableSize = CGSize(width: 200, height: 120)

        var params = RenderParams(
            pane: .local(1),
            shaper: shaper,
            padX: 4,
            padY: 4,
            viewportWidth: 200,
            viewportHeight: 120,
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
        // Repeatedly failing nextDrawable() (> bufferCount=3) must never leak inFlight permits.
        for _ in 0..<8 {
            XCTAssertFalse(renderer.draw(layer: nilLayer, params: params))
        }
        let goodLayer = SmoothTestMetalLayer()
        goodLayer.device = ctx.device
        goodLayer.drawableSize = CGSize(width: 200, height: 120)
        XCTAssertTrue(renderer.draw(layer: goodLayer, params: params))

        // Exceeding maxResizeTextureBytes (e.g. 5000 x 5000 x 4 = 100 MiB > 64 MiB) falls back cleanly.
        goodLayer.drawableSize = CGSize(width: 5000, height: 5000)
        params.viewportWidth = 5000
        params.viewportHeight = 5000
        params.smoothResizeProgress = 0.25
        renderer.snapshot.show(lines: ["resized", "rows"], cols: 20, fg: 0xFFFFFF, bg: 0x0E1116)
        XCTAssertTrue(renderer.draw(layer: goodLayer, params: params))
        XCTAssertFalse(renderer.hasActiveResizeTexturesForTesting)
    }

    // MARK: - 4. Cursor Shader Presets, Custom GLSL Transpiler & File Security

    func testCursorUniformsLayoutMatchesMetal() {
        XCTAssertEqual(MemoryLayout<CursorShaderUniforms>.stride, 128)
        XCTAssertEqual(MemoryLayout<RowStripInstance>.stride, 16)
        XCTAssertEqual(MemoryLayout<ResizeUniforms>.stride, 48)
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

        #define BASE 0.45
        const float HALF = BASE * 0.5;
        #define smoothstep_custom 1
        #ifdef GL_ES
        const float DURATION = BASE;
        #else
        const float DURATION = HALF * 2.0;
        #endif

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
            // Mixed scalar/vector overloads, reversed smoothstep, vector pow(0,<=0), normalize(0), and premul clamp.
            vec2 mixedSmooth = smoothstep(0.0, 1.0, uv);
            vec2 mixedMod = mod(uv + 1.0, 1.0);
            vec2 zeroNorm = normalize(vec2(0.0));
            vec2 vecPowSafe = pow(vec2(0.0), vec2(0.0)) + pow(vec2(0.0), vec2(-1.0));
            float edge = smoothstep(8.0, 0.0, d);
            float safePow = pow(0.0, 0.0) + pow(-0.5, 2.0) + vecPowSafe.x;
            float fade = (1.0 - t) + (safePow + mixedSmooth.x + mixedMod.x + zeroNorm.x) * 0.0;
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

        // Premultiplied clamping: out-of-range RGB > A must clamp RGB <= A cleanly.
        let overbrightGlsl = """
        void mainImage(out vec4 fragColor, in vec2 fragCoord) {
            fragColor = vec4(5.0, 2.0, 1.0, 0.25);
        }
        """
        let overbrightMetal = try CursorShaderTranspiler.transpile(glsl: overbrightGlsl).get()
        let overbrightLib = try ctx.device.makeLibrary(source: overbrightMetal, options: nil)
        let overbrightPipe = try CursorShaderPipelineCache.makePipeline(
            device: ctx.device, library: overbrightLib,
            fragmentName: "cursor_overlay_fragment", label: "Premul clamp test"
        )
        renderCursorPass(ctx: ctx, pipeline: overbrightPipe, target: target, uniforms: &uniforms)
        let clampedBuf = readTexture(target)
        // BGRA pixel 0: B <= A, G <= A, R <= A.
        XCTAssertLessThanOrEqual(clampedBuf.bytes[0], clampedBuf.bytes[3])
        XCTAssertLessThanOrEqual(clampedBuf.bytes[1], clampedBuf.bytes[3])
        XCTAssertLessThanOrEqual(clampedBuf.bytes[2], clampedBuf.bytes[3])

        // Forbidden preprocessor directives (including whitespace / backslash line-continuation) must be rejected.
        for badDirective in [
            "#include \"/etc/passwd\"\nvoid mainImage(out vec4 c, in vec2 p) { c = vec4(0.0); }",
            "#  include_next <stdlib.h>\nvoid mainImage(out vec4 c, in vec2 p) { c = vec4(0.0); }",
            "#inc\\\nlude \"secret.h\"\nvoid mainImage(out vec4 c, in vec2 p) { c = vec4(0.0); }",
            "#line 1 \"fake\"\nvoid mainImage(out vec4 c, in vec2 p) { c = vec4(0.0); }",
        ] {
            if case .failure(.unsupportedDirective) = CursorShaderTranspiler.transpile(glsl: badDirective) {
                // ok
            } else {
                XCTFail("expected unsupportedDirective rejection for: \(badDirective)")
            }
        }

        // Invalid GLSL must fail gracefully.
        XCTAssertEqual(
            CursorShaderTranspiler.transpile(glsl: "void helper() {}"),
            .failure(.missingMainImage)
        )

        // Custom file validation: regular file & symlink-to-regular (Nix/Home Manager) work;
        // symlink-to-dir, FIFO, directory, oversized, and syntax error fall back to nil.
        let dir = FileManager.default.temporaryDirectory
            .appendingPathComponent("thurm-cursor-shader-tests-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }

        let goodFile = dir.appendingPathComponent("good.glsl")
        try glsl.write(to: goodFile, atomically: true, encoding: .utf8)
        let cache = CursorShaderPipelineCache(device: ctx.device)
        XCTAssertNotNil(cache.pipeline(for: .custom(path: goodFile.path)))
        let customFast = cache.cachedPipeline(for: .custom(path: goodFile.path))
        XCTAssertFalse(customFast.hit, "custom shaders must never perform synchronous stat I/O on MainActor")
        XCTAssertNil(customFast.pipeline)

        let symlinkFile = dir.appendingPathComponent("link.glsl")
        try FileManager.default.createSymbolicLink(at: symlinkFile, withDestinationURL: goodFile)
        XCTAssertNotNil(cache.pipeline(for: .custom(path: symlinkFile.path)))

        let dirSymlink = dir.appendingPathComponent("dir_link")
        try FileManager.default.createSymbolicLink(at: dirSymlink, withDestinationURL: dir)
        XCTAssertNil(cache.pipeline(for: .custom(path: dirSymlink.path)))

        let fifoPath = dir.appendingPathComponent("pipe.glsl").path
        XCTAssertEqual(mkfifo(fifoPath, 0o600), 0)
        XCTAssertNil(cache.pipeline(for: .custom(path: fifoPath)))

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
            now: 100.0, duration: 0.45,
            gridPosition: CursorGridPosition(col: 2, row: 1)
        ))
        XCTAssertFalse(timeline.isActive(at: 100.0))

        // Jump within pane 1 -> starts trail.
        XCTAssertTrue(timeline.recordCursor(
            pane: .local(1), tabID: tab1ID,
            rect: SIMD4<Float>(120, 20, 10, 20), color: color,
            now: 100.1, duration: 0.45,
            gridPosition: CursorGridPosition(col: 12, row: 1)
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
            now: 100.3, duration: 0.45,
            gridPosition: CursorGridPosition(col: 12, row: 15)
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
            now: 101.0, duration: 0.45,
            gridPosition: CursorGridPosition(col: 4, row: 2)
        ))
        XCTAssertFalse(timeline.isActive(at: 101.0))

        // Overlay view is non-hit-testing and hides cleanly on stopAndHide().
        let router = CursorEffectRouter(observeAccessibility: false)
        let overlay = CursorEffectOverlayView(router: router)
        router.overlayView = overlay
        XCTAssertNil(overlay.hitTest(NSPoint(x: 10, y: 10)))
        XCTAssertTrue(overlay.isHidden)
        XCTAssertFalse(overlay.hasActiveDisplayLinkForTesting)
    }

    func testCursorEffectTimelineSkipsShortHorizontalMovesAndTracksBaseline() throws {
        var timeline = CursorEffectTimeline()
        let tab = NSObject()
        let tabID = ObjectIdentifier(tab)
        let color = SIMD4<Float>(1, 1, 1, 1)
        let cellW: Float = 16
        let cellH: Float = 32
        let viewport = SIMD2<Float>(800, 600)

        func blockRect(col: Int, row: Int) -> SIMD4<Float> {
            SIMD4<Float>(Float(col) * cellW, Float(row) * cellH, cellW, cellH)
        }

        XCTAssertFalse(timeline.recordCursor(
            pane: .local(1), tabID: tabID,
            rect: blockRect(col: 1, row: 0), color: color,
            now: 10.0, duration: 0.45,
            gridPosition: CursorGridPosition(col: 1, row: 0)
        ))

        for col in 2...5 {
            let t = 10.0 + Double(col) * 0.05
            XCTAssertFalse(timeline.recordCursor(
                pane: .local(1), tabID: tabID,
                rect: blockRect(col: col, row: 0), color: color,
                now: t, duration: 0.45,
                gridPosition: CursorGridPosition(col: col, row: 0)
            ), "1-cell move to col \(col) must not trigger trail")
            XCTAssertFalse(timeline.isActive(at: t))
            XCTAssertNil(timeline.uniforms(at: t, viewportSize: viewport, displayP3: false))
        }

        XCTAssertFalse(timeline.recordCursor(
            pane: .local(1), tabID: tabID,
            rect: blockRect(col: 4, row: 0), color: color,
            now: 10.35, duration: 0.45,
            gridPosition: CursorGridPosition(col: 4, row: 0)
        ))
        XCTAssertFalse(timeline.recordCursor(
            pane: .local(1), tabID: tabID,
            rect: blockRect(col: 5, row: 0), color: color,
            now: 10.40, duration: 0.45,
            gridPosition: CursorGridPosition(col: 5, row: 0)
        ))

        XCTAssertTrue(timeline.recordCursor(
            pane: .local(1), tabID: tabID,
            rect: blockRect(col: 20, row: 0), color: color,
            now: 10.50, duration: 0.45,
            gridPosition: CursorGridPosition(col: 20, row: 0)
        ))
        let jumpU = try XCTUnwrap(timeline.uniforms(at: 10.55, viewportSize: viewport, displayP3: false))
        XCTAssertEqual(jumpU.iPreviousCursor, SIMD4<Float>(5 * cellW, 600, cellW, cellH))
        XCTAssertEqual(jumpU.iCurrentCursor, SIMD4<Float>(20 * cellW, 600, cellW, cellH))

        XCTAssertTrue(timeline.recordCursor(
            pane: .local(1), tabID: tabID,
            rect: blockRect(col: 20, row: 1), color: color,
            now: 11.20, duration: 0.45,
            gridPosition: CursorGridPosition(col: 20, row: 1)
        ))
        let vertU = try XCTUnwrap(timeline.uniforms(at: 11.25, viewportSize: viewport, displayP3: false))
        XCTAssertEqual(vertU.iPreviousCursor, SIMD4<Float>(20 * cellW, 600, cellW, cellH))
        XCTAssertEqual(vertU.iCurrentCursor, SIMD4<Float>(20 * cellW, 600 - cellH, cellW, cellH))

        XCTAssertTrue(timeline.recordCursor(
            pane: .local(1), tabID: tabID,
            rect: blockRect(col: 21, row: 2), color: color,
            now: 12.00, duration: 0.45,
            gridPosition: CursorGridPosition(col: 21, row: 2)
        ))
        XCTAssertTrue(timeline.isActive(at: 12.05))

        XCTAssertTrue(timeline.recordCursor(
            pane: .local(2), tabID: tabID,
            rect: SIMD4<Float>(400 + 21 * cellW, 2 * cellH, cellW, cellH), color: color,
            now: 13.00, duration: 0.45,
            gridPosition: CursorGridPosition(col: 21, row: 2)
        ))
        let crossU = try XCTUnwrap(timeline.uniforms(at: 13.05, viewportSize: viewport, displayP3: false))
        XCTAssertEqual(crossU.iPreviousCursor.x, 21 * cellW)
        XCTAssertEqual(crossU.iCurrentCursor.x, 400 + 21 * cellW)
    }

    func testCursorEffectTimelineBeamUnderlineShapeChangesAndActiveTrailPreservation() throws {
        var timeline = CursorEffectTimeline()
        let tab = NSObject()
        let tabID = ObjectIdentifier(tab)
        let color = SIMD4<Float>(0.5, 0.8, 1.0, 1.0)
        let cellW: Float = 16
        let cellH: Float = 32
        let thickness: Float = 4
        let viewport = SIMD2<Float>(800, 600)

        func beamRect(col: Int, row: Int) -> SIMD4<Float> {
            SIMD4<Float>(Float(col) * cellW, Float(row) * cellH, thickness, cellH)
        }
        func underlineRect(col: Int, row: Int) -> SIMD4<Float> {
            SIMD4<Float>(Float(col) * cellW, Float(row) * cellH + cellH - thickness, cellW, thickness)
        }
        func blockRect(col: Int, row: Int) -> SIMD4<Float> {
            SIMD4<Float>(Float(col) * cellW, Float(row) * cellH, cellW, cellH)
        }

        XCTAssertFalse(timeline.recordCursor(
            pane: .local(1), tabID: tabID,
            rect: beamRect(col: 3, row: 2), color: color,
            now: 1.0, duration: 0.45,
            gridPosition: CursorGridPosition(col: 3, row: 2)
        ))
        XCTAssertFalse(timeline.recordCursor(
            pane: .local(1), tabID: tabID,
            rect: beamRect(col: 4, row: 2), color: color,
            now: 1.05, duration: 0.45,
            gridPosition: CursorGridPosition(col: 4, row: 2)
        ))

        XCTAssertFalse(timeline.recordCursor(
            pane: .local(1), tabID: tabID,
            rect: blockRect(col: 4, row: 2), color: color,
            now: 1.10, duration: 0.45,
            gridPosition: CursorGridPosition(col: 4, row: 2)
        ))

        XCTAssertFalse(timeline.recordCursor(
            pane: .local(1), tabID: tabID,
            rect: beamRect(col: 4, row: 2), color: color,
            now: 1.15, duration: 0.45,
            gridPosition: CursorGridPosition(col: 4, row: 2)
        ))
        XCTAssertFalse(timeline.recordCursor(
            pane: .local(1), tabID: tabID,
            rect: blockRect(col: 3, row: 2), color: color,
            now: 1.20, duration: 0.45,
            gridPosition: CursorGridPosition(col: 3, row: 2)
        ))

        XCTAssertFalse(timeline.recordCursor(
            pane: .local(1), tabID: tabID,
            rect: underlineRect(col: 3, row: 2), color: color,
            now: 1.25, duration: 0.45,
            gridPosition: CursorGridPosition(col: 3, row: 2)
        ))
        XCTAssertFalse(timeline.recordCursor(
            pane: .local(1), tabID: tabID,
            rect: underlineRect(col: 4, row: 2), color: color,
            now: 1.30, duration: 0.45,
            gridPosition: CursorGridPosition(col: 4, row: 2)
        ))
        XCTAssertTrue(timeline.recordCursor(
            pane: .local(1), tabID: tabID,
            rect: underlineRect(col: 6, row: 2), color: color,
            now: 1.35, duration: 0.45,
            gridPosition: CursorGridPosition(col: 6, row: 2)
        ))

        var midTrail = CursorEffectTimeline()
        XCTAssertFalse(midTrail.recordCursor(
            pane: .local(1), tabID: tabID,
            rect: blockRect(col: 0, row: 0), color: color,
            now: 5.0, duration: 0.45,
            gridPosition: CursorGridPosition(col: 0, row: 0)
        ))
        XCTAssertTrue(midTrail.recordCursor(
            pane: .local(1), tabID: tabID,
            rect: blockRect(col: 10, row: 0), color: color,
            now: 5.1, duration: 0.45,
            gridPosition: CursorGridPosition(col: 10, row: 0)
        ))
        let beforeShort = try XCTUnwrap(midTrail.uniforms(at: 5.15, viewportSize: viewport, displayP3: false))

        XCTAssertTrue(midTrail.recordCursor(
            pane: .local(1), tabID: tabID,
            rect: blockRect(col: 11, row: 0), color: color,
            now: 5.2, duration: 0.45,
            gridPosition: CursorGridPosition(col: 11, row: 0)
        ))
        let afterShort = try XCTUnwrap(midTrail.uniforms(at: 5.25, viewportSize: viewport, displayP3: false))
        XCTAssertEqual(afterShort.iPreviousCursor, beforeShort.iPreviousCursor)
        XCTAssertEqual(afterShort.iCurrentCursor, beforeShort.iCurrentCursor)
        XCTAssertEqual(afterShort.iTimeCursorChange, beforeShort.iTimeCursorChange, accuracy: 1e-5)

        XCTAssertTrue(midTrail.recordCursor(
            pane: .local(1), tabID: tabID,
            rect: blockRect(col: 11, row: 1), color: color,
            now: 5.3, duration: 0.45,
            gridPosition: CursorGridPosition(col: 11, row: 1)
        ))
        let nextJump = try XCTUnwrap(midTrail.uniforms(at: 5.35, viewportSize: viewport, displayP3: false))
        XCTAssertEqual(nextJump.iPreviousCursor, SIMD4<Float>(11 * cellW, 600, cellW, cellH))
        XCTAssertEqual(nextJump.iCurrentCursor, SIMD4<Float>(11 * cellW, 600 - cellH, cellW, cellH))
    }

    func testCursorEffectTimelineUpdatesColorAtStationaryTrailEndpointOnly() throws {
        var timeline = CursorEffectTimeline()
        let tab = NSObject()
        let tabID = ObjectIdentifier(tab)
        let startColor = SIMD4<Float>(1, 0, 0, 1)
        let landingColor = SIMD4<Float>(0, 1, 0, 1)
        let updatedEndpointColor = SIMD4<Float>(0, 0, 1, 1)
        let shiftedCellColor = SIMD4<Float>(1, 1, 0, 1)
        let cellW: Float = 16
        let cellH: Float = 32
        let viewport = SIMD2<Float>(800, 600)

        func blockRect(col: Int, row: Int) -> SIMD4<Float> {
            SIMD4<Float>(Float(col) * cellW, Float(row) * cellH, cellW, cellH)
        }

        XCTAssertFalse(timeline.recordCursor(
            pane: .local(1), tabID: tabID,
            rect: blockRect(col: 0, row: 0), color: startColor,
            now: 1.0, duration: 0.45,
            gridPosition: CursorGridPosition(col: 0, row: 0)
        ))
        XCTAssertTrue(timeline.recordCursor(
            pane: .local(1), tabID: tabID,
            rect: blockRect(col: 10, row: 0), color: landingColor,
            now: 1.1, duration: 0.45,
            gridPosition: CursorGridPosition(col: 10, row: 0)
        ))
        let beforeColorUpdate = try XCTUnwrap(timeline.uniforms(at: 1.15, viewportSize: viewport, displayP3: false))
        XCTAssertEqual(beforeColorUpdate.iPreviousCursorColor, startColor)
        XCTAssertEqual(beforeColorUpdate.iCurrentCursorColor, landingColor)

        XCTAssertTrue(timeline.recordCursor(
            pane: .local(1), tabID: tabID,
            rect: blockRect(col: 10, row: 0), color: updatedEndpointColor,
            now: 1.2, duration: 0.45,
            gridPosition: CursorGridPosition(col: 10, row: 0)
        ))
        let afterColorUpdate = try XCTUnwrap(timeline.uniforms(at: 1.25, viewportSize: viewport, displayP3: false))
        XCTAssertEqual(afterColorUpdate.iPreviousCursorColor, startColor)
        XCTAssertEqual(afterColorUpdate.iCurrentCursorColor, updatedEndpointColor)
        XCTAssertEqual(afterColorUpdate.iTimeCursorChange, beforeColorUpdate.iTimeCursorChange, accuracy: 1e-5)

        XCTAssertTrue(timeline.recordCursor(
            pane: .local(1), tabID: tabID,
            rect: blockRect(col: 11, row: 0), color: updatedEndpointColor,
            now: 1.3, duration: 0.45,
            gridPosition: CursorGridPosition(col: 11, row: 0)
        ))
        XCTAssertTrue(timeline.recordCursor(
            pane: .local(1), tabID: tabID,
            rect: blockRect(col: 11, row: 0), color: shiftedCellColor,
            now: 1.35, duration: 0.45,
            gridPosition: CursorGridPosition(col: 11, row: 0)
        ))
        let afterShiftedColorUpdate = try XCTUnwrap(timeline.uniforms(at: 1.4, viewportSize: viewport, displayP3: false))
        XCTAssertEqual(afterShiftedColorUpdate.iCurrentCursorColor, updatedEndpointColor)
        XCTAssertEqual(afterShiftedColorUpdate.iTimeCursorChange, beforeColorUpdate.iTimeCursorChange, accuracy: 1e-5)

        XCTAssertTrue(timeline.recordCursor(
            pane: .local(1), tabID: tabID,
            rect: blockRect(col: 11, row: 1), color: landingColor,
            now: 1.45, duration: 0.45,
            gridPosition: CursorGridPosition(col: 11, row: 1)
        ))
        let nextJump = try XCTUnwrap(timeline.uniforms(at: 1.5, viewportSize: viewport, displayP3: false))
        XCTAssertEqual(nextJump.iPreviousCursorColor, shiftedCellColor)
        XCTAssertEqual(nextJump.iCurrentCursorColor, landingColor)
    }

    func testCursorEffectTimelineConfigurableMinHorizontalDistance() {
        let tab = NSObject()
        let tabID = ObjectIdentifier(tab)
        let color = SIMD4<Float>(1, 1, 1, 1)
        let cellW: Float = 16
        let cellH: Float = 32

        var zeroThreshold = CursorEffectTimeline()
        XCTAssertFalse(zeroThreshold.recordCursor(
            pane: .local(1), tabID: tabID,
            rect: SIMD4<Float>(0, 0, cellW, cellH), color: color,
            now: 1.0, duration: 0.45,
            gridPosition: CursorGridPosition(col: 0, row: 0),
            minHorizontalDistance: 0
        ))
        XCTAssertTrue(zeroThreshold.recordCursor(
            pane: .local(1), tabID: tabID,
            rect: SIMD4<Float>(cellW, 0, cellW, cellH), color: color,
            now: 1.1, duration: 0.45,
            gridPosition: CursorGridPosition(col: 1, row: 0),
            minHorizontalDistance: 0
        ))
        XCTAssertTrue(zeroThreshold.recordCursor(
            pane: .local(1), tabID: tabID,
            rect: SIMD4<Float>(cellW, 0, 4, cellH), color: color,
            now: 2.0, duration: 0.45,
            gridPosition: CursorGridPosition(col: 1, row: 0),
            minHorizontalDistance: 0
        ))

        var customThreshold = CursorEffectTimeline()
        XCTAssertFalse(customThreshold.recordCursor(
            pane: .local(1), tabID: tabID,
            rect: SIMD4<Float>(0, 0, cellW, cellH), color: color,
            now: 1.0, duration: 0.45,
            gridPosition: CursorGridPosition(col: 0, row: 0),
            minHorizontalDistance: 4
        ))
        XCTAssertFalse(customThreshold.recordCursor(
            pane: .local(1), tabID: tabID,
            rect: SIMD4<Float>(3 * cellW, 0, cellW, cellH), color: color,
            now: 1.1, duration: 0.45,
            gridPosition: CursorGridPosition(col: 3, row: 0),
            minHorizontalDistance: 4
        ))
        XCTAssertTrue(customThreshold.recordCursor(
            pane: .local(1), tabID: tabID,
            rect: SIMD4<Float>(7 * cellW, 0, cellW, cellH), color: color,
            now: 1.2, duration: 0.45,
            gridPosition: CursorGridPosition(col: 7, row: 0),
            minHorizontalDistance: 4
        ))
    }

    func testCursorEffectRouterHonorsConfigMinHorizontalDistance() throws {
        let ctx = try requireMetal()
        let cfg = AppConfig()
        cfg.cursorShader = .blaze
        cfg.cursorShaderMinDistance = 2
        let cache = CursorShaderPipelineCache(device: ctx.device)
        _ = cache.pipeline(for: .preset(.blaze))
        let router = CursorEffectRouter(pipelineCache: cache, observeAccessibility: false)
        router.reduceMotionOverride = { false }
        let overlay = CursorEffectOverlayView(router: router)
        router.overlayView = overlay
        router.applyConfig(cfg)
        XCTAssertTrue(router.hasActivePipeline)

        let layer = SmoothTestMetalLayer()
        layer.device = ctx.device
        layer.drawableSize = CGSize(width: 300, height: 200)

        let tab = TabItem(root: .leaf(.local(30)), focused: .local(30), zoomed: nil)
        tab.content.frame = NSRect(x: 0, y: 0, width: 300, height: 200)
        tab.content.layoutSubtreeIfNeeded()

        let win = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 300, height: 200),
                           styleMask: [.titled], backing: .buffered, defer: false)
        win.isReleasedWhenClosed = false
        defer {
            overlay.stopAndHide()
            tab.content.detachAll()
            win.close()
        }
        win.contentView = tab.content
        tab.content.addSubview(overlay)
        overlay.frame = tab.content.bounds

        let v = try XCTUnwrap(tab.content.views[.local(30)])
        let color = SIMD4<Float>(1, 0.7, 0.2, 1)

        router.reportCursor(from: v, pane: .local(30), tab: tab,
                            localRect: CGRect(x: 8, y: 0, width: 8, height: 16),
                            color: color, now: 20.0, startOverlayAnimation: false,
                            gridPosition: CursorGridPosition(col: 1, row: 0))
        XCTAssertFalse(overlay.drawFrame(at: 20.0, layer: layer))

        router.reportCursor(from: v, pane: .local(30), tab: tab,
                            localRect: CGRect(x: 16, y: 0, width: 8, height: 16),
                            color: color, now: 20.1, startOverlayAnimation: false,
                            gridPosition: CursorGridPosition(col: 2, row: 0))
        XCTAssertFalse(overlay.drawFrame(at: 20.15, layer: layer))

        router.reportCursor(from: v, pane: .local(30), tab: tab,
                            localRect: CGRect(x: 16, y: 16, width: 8, height: 16),
                            color: color, now: 20.2, startOverlayAnimation: false,
                            gridPosition: CursorGridPosition(col: 2, row: 1))
        XCTAssertTrue(overlay.drawFrame(at: 20.25, layer: layer))

        XCTAssertFalse(overlay.drawFrame(at: 21.0, layer: layer))
        router.reportCursor(from: v, pane: .local(30), tab: tab,
                            localRect: CGRect(x: 32, y: 16, width: 8, height: 16),
                            color: color, now: 21.1, startOverlayAnimation: false,
                            gridPosition: CursorGridPosition(col: 4, row: 1))
        XCTAssertTrue(overlay.drawFrame(at: 21.15, layer: layer))

        XCTAssertFalse(overlay.drawFrame(at: 22.0, layer: layer))
        cfg.cursorShaderMinDistance = 0
        router.applyConfig(cfg)
        router.reportCursor(from: v, pane: .local(30), tab: tab,
                            localRect: CGRect(x: 40, y: 16, width: 8, height: 16),
                            color: color, now: 22.1, startOverlayAnimation: false,
                            gridPosition: CursorGridPosition(col: 5, row: 1))
        XCTAssertTrue(overlay.drawFrame(at: 22.15, layer: layer))
    }

    func testCursorEffectOverlayViewDrawsAndExpiresCleanly() throws {
        let ctx = try requireMetal()
        let cfg = AppConfig()
        cfg.cursorShader = .blaze
        let cache = CursorShaderPipelineCache(device: ctx.device)
        _ = cache.pipeline(for: .preset(.blaze))
        var reduceMotion = false
        let router = CursorEffectRouter(pipelineCache: cache, observeAccessibility: false)
        router.reduceMotionOverride = { reduceMotion }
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
        defer {
            overlay.stopAndHide()
            tab.content.detachAll()
            win.close()
        }
        win.contentView = tab.content
        tab.content.addSubview(overlay)
        overlay.frame = tab.content.bounds

        let v1 = try XCTUnwrap(tab.content.views[.local(10)])
        let v2 = try XCTUnwrap(tab.content.views[.local(11)])
        let color = SIMD4<Float>(1, 0.7, 0.2, 1)

        // First cursor report sets baseline without drawing.
        router.reportCursor(from: v1, pane: .local(10), tab: tab,
                            localRect: CGRect(x: 10, y: 10, width: 8, height: 16),
                            color: color, now: 10.0, startOverlayAnimation: false,
                            gridPosition: CursorGridPosition(col: 1, row: 0))
        XCTAssertFalse(overlay.drawFrame(at: 10.0, layer: layer))

        // Cross-pane jump triggers active trail drawing onto the overlay layer without starting CADisplayLink.
        router.reportCursor(from: v2, pane: .local(11), tab: tab,
                            localRect: CGRect(x: 40, y: 40, width: 8, height: 16),
                            color: color, now: 10.1, startOverlayAnimation: false,
                            gridPosition: CursorGridPosition(col: 5, row: 2))
        XCTAssertFalse(overlay.hasActiveDisplayLinkForTesting)
        XCTAssertTrue(overlay.drawFrame(at: 10.2, layer: layer))
        let tex = try XCTUnwrap(layer.lastDrawable?.texture)
        XCTAssertGreaterThan(readTexture(tex).maxAlpha(), 0)

        // After trail duration expires, drawFrame returns false and stopAndHide clears/hides.
        XCTAssertFalse(overlay.drawFrame(at: 10.7, layer: layer))
        overlay.stopAndHide()
        XCTAssertTrue(overlay.isHidden)
        XCTAssertFalse(overlay.hasActiveDisplayLinkForTesting)

        // Reduce Motion disables pipeline cleanly and restoring it re-enables.
        reduceMotion = true
        router.applyConfig(cfg)
        XCTAssertFalse(router.hasActivePipeline)
        reduceMotion = false
        router.applyConfig(cfg)
        XCTAssertTrue(router.hasActivePipeline)

        // Setting shader to none disables pipeline and hides overlay.
        cfg.cursorShader = .none
        router.applyConfig(cfg)
        XCTAssertFalse(router.hasActivePipeline)
        XCTAssertTrue(overlay.isHidden)
    }

    func testWindowControllerOverlayLifecycleAcrossTabCloseAndWorkspaceSwitch() throws {
        let ctx = try requireMetal()
        _ = CursorShaderPipelineCache.shared?.pipeline(for: .preset(.warp))

        let cfg = SessionManager.shared.config
        cfg.cursorShader = .none
        cfg.cursorShaderCustomPath = ""
        cfg.sidebarTabs = true

        let tab1 = TabItem(root: .leaf(.local(20)), focused: .local(20), zoomed: nil)
        let tab2 = TabItem(root: .leaf(.local(21)), focused: .local(21), zoomed: nil)
        let tab3 = TabItem(root: .leaf(.local(22)), focused: .local(22), zoomed: nil)
        let wc = TerminalWindowController(tabs: [tab1, tab2], selectedIndex: 0,
                                          contentSize: NSSize(width: 400, height: 300))
        wc.cursorEffectRouter.reduceMotionOverride = { false }
        defer {
            tab1.content.detachAll()
            tab2.content.detachAll()
            tab3.content.detachAll()
            wc.closingWithoutConfirmation = true
            wc.window?.close()
        }

        // Lazy initialization: overlay must remain nil while cursor shader is none.
        XCTAssertNil(wc.cursorEffectOverlayIfLoaded)

        // Enabling shader attaches overlay onto active tab content.
        cfg.cursorShader = .warp
        wc.applyConfig()
        XCTAssertNotNil(wc.cursorEffectOverlayIfLoaded)
        XCTAssertTrue(wc.cursorEffectOverlayIfLoaded?.superview === tab1.content)

        // Removing selected tab moves overlay onto the newly selected tab.
        XCTAssertFalse(wc.removeTab(tab1, detach: true))
        XCTAssertTrue(wc.selectedTab === tab2)
        XCTAssertTrue(wc.cursorEffectOverlayIfLoaded?.superview === tab2.content)

        // Replacing tabs (workspace switch) moves overlay onto the new workspace's selected tab.
        _ = wc.replaceTabs([tab3], selectedIndex: 0, workspaceID: 99)
        XCTAssertTrue(wc.cursorEffectOverlayIfLoaded?.superview === tab3.content)

        // Disabling shader tears down and removes the overlay.
        cfg.cursorShader = .none
        wc.applyConfig()
        XCTAssertNil(wc.cursorEffectOverlayIfLoaded)
        XCTAssertNotNil(ctx)
    }

    func testAsyncCustomShaderCompilationAndStaleRequestDiscard() async throws {
        let ctx = try requireMetal()
        let dir = FileManager.default.temporaryDirectory
            .appendingPathComponent("thurm-async-shader-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }

        let shaderFile = dir.appendingPathComponent("trail.glsl")
        try """
        void mainImage(out vec4 fragColor, in vec2 fragCoord) {
            fragColor = vec4(0.2, 0.4, 0.8, 0.5);
        }
        """.write(to: shaderFile, atomically: true, encoding: .utf8)

        let cache = CursorShaderPipelineCache(device: ctx.device)
        let router = CursorEffectRouter(pipelineCache: cache, observeAccessibility: false)
        router.reduceMotionOverride = { false }

        let exp = expectation(description: "async shader available")
        router.onPipelineAvailabilityChanged = {
            if router.hasActivePipeline { exp.fulfill() }
        }
        let cfg = AppConfig()
        cfg.cursorShaderCustomPath = shaderFile.path
        router.applyConfig(cfg)
        await fulfillment(of: [exp], timeout: 5.0)
        XCTAssertTrue(router.hasActivePipeline)

        // Rapidly supersede with `.none`: stale async compile must not resurrect pipeline.
        let shaderFile2 = dir.appendingPathComponent("trail2.glsl")
        try """
        void mainImage(out vec4 fragColor, in vec2 fragCoord) {
            fragColor = vec4(0.9, 0.1, 0.1, 0.5);
        }
        """.write(to: shaderFile2, atomically: true, encoding: .utf8)
        router.onPipelineAvailabilityChanged = nil
        cfg.cursorShaderCustomPath = shaderFile2.path
        router.applyConfig(cfg)
        cfg.cursorShaderCustomPath = ""
        cfg.cursorShader = .none
        router.applyConfig(cfg)
        try await Task.sleep(nanoseconds: 250_000_000)
        XCTAssertFalse(router.hasActivePipeline)
    }

    // MARK: - 6. Shared-Source Safety Check & In-Pass Cursor Glide / Trail Hooks

    func testCursorShaderFileLoaderExpandPath() {
        XCTAssertEqual(CursorShaderFileLoader.expandPath("~"), NSHomeDirectory())
        XCTAssertEqual(CursorShaderFileLoader.expandPath("~/shader.glsl"), NSHomeDirectory() + "/shader.glsl")
        XCTAssertEqual(CursorShaderFileLoader.expandPath("  /tmp/custom.glsl  "), "/tmp/custom.glsl")
        XCTAssertNil(CursorShaderFileLoader.expandPath("   "))
        XCTAssertNil(CursorShaderFileLoader.expandPath("bad\0path"))
    }

    func testRendererCursorRectOverrideAllShapes() throws {
        let ctx = try requireMetal()
        let shaper = try makeShaper(device: ctx.device)
        let renderer = TerminalRenderer()
        let layer = SmoothTestMetalLayer()
        layer.device = ctx.device
        layer.drawableSize = CGSize(width: 240, height: 120)

        var info = thurm_grid_info()
        info.cols = 12
        info.rows = 3
        info.foreground = 0xFFFFFF
        info.background = 0x000000
        info.cursor_color = 0x00FF00
        info.cursor_text_color = 0x000000
        info.cursor_col = 0
        info.cursor_row = 0
        info.cursor_shape = CursorShapeCode.block
        info.modes = TermMode.showCursor
        let cells = makeGridCells(lines: ["            ", "            ", "            "], cols: 12, fg: 0xFFFFFF, bg: 0x000000)
        renderer.snapshot.applyTestFrame(info: info, cells: cells)

        var params = RenderParams(
            pane: .local(1),
            shaper: shaper,
            padX: 4,
            padY: 4,
            viewportWidth: 240,
            viewportHeight: 120,
            focused: true,
            cursorOn: true,
            cursorThickness: 4,
            dim: 0,
            dimFill: 0.3,
            flash: 0,
            opacity: 1,
            themeBackground: 0x000000,
            themeForeground: 0xFFFFFF,
            hoverLink: 0,
            hoverSpan: nil
        )

        // Default snapped cursor at (4, 4).
        XCTAssertTrue(renderer.draw(layer: layer, params: params))
        let snapped = readTexture(try XCTUnwrap(layer.lastDrawable?.texture))
        XCTAssertEqual(snapped.bgra(x: 6, y: 6).g, 255)
        XCTAssertEqual(snapped.bgra(x: 140, y: 62).g, 0)

        // Block override moves cursor quad to (130, 50, 20, 24).
        params.cursorShapeOverride = CursorShapeCode.block
        params.cursorRectOverride = SIMD4<Float>(130, 50, 20, 24)
        XCTAssertTrue(renderer.draw(layer: layer, params: params))
        let blockBuf = readTexture(try XCTUnwrap(layer.lastDrawable?.texture))
        XCTAssertEqual(blockBuf.bgra(x: 6, y: 6).g, 0)
        XCTAssertEqual(blockBuf.bgra(x: 140, y: 62).g, 255)

        // Beam override draws exact rect (130, 50, 4, 24).
        params.cursorShapeOverride = CursorShapeCode.beam
        params.cursorRectOverride = SIMD4<Float>(130, 50, 4, 24)
        XCTAssertTrue(renderer.draw(layer: layer, params: params))
        let beamBuf = readTexture(try XCTUnwrap(layer.lastDrawable?.texture))
        XCTAssertEqual(beamBuf.bgra(x: 132, y: 62).g, 255)
        XCTAssertEqual(beamBuf.bgra(x: 140, y: 62).g, 0)

        // Underline override draws exact rect (130, 70, 20, 4).
        params.cursorShapeOverride = CursorShapeCode.underline
        params.cursorRectOverride = SIMD4<Float>(130, 70, 20, 4)
        XCTAssertTrue(renderer.draw(layer: layer, params: params))
        let ulBuf = readTexture(try XCTUnwrap(layer.lastDrawable?.texture))
        XCTAssertEqual(ulBuf.bgra(x: 140, y: 72).g, 255)
        XCTAssertEqual(ulBuf.bgra(x: 140, y: 58).g, 0)

        // Unfocused hollow block override draws 4 borders around (130, 50, 20, 24) with hollow interior.
        params.focused = false
        params.cursorShapeOverride = nil
        params.cursorRectOverride = SIMD4<Float>(130, 50, 20, 24)
        XCTAssertTrue(renderer.draw(layer: layer, params: params))
        let hollowBuf = readTexture(try XCTUnwrap(layer.lastDrawable?.texture))
        XCTAssertEqual(hollowBuf.bgra(x: 140, y: 50).g, 255)
        XCTAssertEqual(hollowBuf.bgra(x: 140, y: 73).g, 255)
        XCTAssertEqual(hollowBuf.bgra(x: 130, y: 62).g, 255)
        XCTAssertEqual(hollowBuf.bgra(x: 149, y: 62).g, 255)
        XCTAssertEqual(hollowBuf.bgra(x: 140, y: 62).g, 0)

        // Tiny hollow block clamps border thickness to half of min(w, h) without overflowing bounds.
        params.cursorThickness = 20
        params.cursorRectOverride = SIMD4<Float>(130, 50, 2, 2)
        XCTAssertTrue(renderer.draw(layer: layer, params: params))
        let tinyHollowBuf = readTexture(try XCTUnwrap(layer.lastDrawable?.texture))
        XCTAssertEqual(tinyHollowBuf.bgra(x: 130, y: 50).g, 255)
        XCTAssertEqual(tinyHollowBuf.bgra(x: 129, y: 50).g, 0)
        XCTAssertEqual(tinyHollowBuf.bgra(x: 132, y: 50).g, 0)
    }

    func testRendererInPassCursorTrailEmptyAndNonEmptyOverlay() throws {
        let ctx = try requireMetal()
        let shaper = try makeShaper(device: ctx.device)
        let cache = CursorShaderPipelineCache(device: ctx.device)
        let trailPipeline = try XCTUnwrap(cache.pipeline(for: .preset(.blaze)))

        let w = 256
        let h = 128
        let renderer = TerminalRenderer()
        let layer = SmoothTestMetalLayer()
        layer.device = ctx.device
        layer.drawableSize = CGSize(width: w, height: h)
        renderer.snapshot.show(lines: ["hello world", "           ", "           "], cols: 20, fg: 0xFFFFFF, bg: 0x0E1116)

        var params = RenderParams(
            pane: .local(1),
            shaper: shaper,
            padX: 8,
            padY: 8,
            viewportWidth: w,
            viewportHeight: h,
            focused: true,
            cursorOn: false,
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

        let activeUniforms = CursorShaderUniforms(
            iResolution: SIMD3<Float>(Float(w), Float(h), 1.0),
            iCurrentCursor: SIMD4<Float>(200, 72, 12, 24),
            iPreviousCursor: SIMD4<Float>(20, 72, 12, 24),
            iCurrentCursorColor: SIMD4<Float>(1.0, 0.8, 0.3, 1.0),
            iPreviousCursorColor: SIMD4<Float>(1.0, 0.5, 0.1, 1.0),
            iTime: 0.12,
            iTimeDelta: 0.016,
            iTimeCursorChange: 0.0,
            duration: 0.45,
            iFrame: 4,
            displayP3: 0
        )

        // Baseline without trail and without overlay.
        XCTAssertTrue(renderer.draw(layer: layer, params: params))
        let baseline = readTexture(try XCTUnwrap(layer.lastDrawable?.texture))

        // 1. Empty overlay (`dim == 0 && flash == 0`): trail renders in-pass after grid quads.
        params.cursorTrailPipeline = trailPipeline
        params.cursorTrailUniforms = activeUniforms
        XCTAssertTrue(renderer.draw(layer: layer, params: params))
        let trailOnly = readTexture(try XCTUnwrap(layer.lastDrawable?.texture))
        XCTAssertTrue(trailOnly.differs(from: baseline))
        XCTAssertGreaterThan(trailOnly.bgra(x: 110, y: 68).r, baseline.bgra(x: 110, y: 68).r)

        // 2. Non-empty overlay (`flash > 0`): trail renders before overlay, and overlay restores
        // `ShaderUniforms` + `coverPipeline` cleanly so flash shades both background and trail.
        params.flash = 1.0
        params.cursorTrailPipeline = nil
        params.cursorTrailUniforms = nil
        XCTAssertTrue(renderer.draw(layer: layer, params: params))
        let flashOnly = readTexture(try XCTUnwrap(layer.lastDrawable?.texture))
        XCTAssertGreaterThan(flashOnly.bgra(x: 245, y: 10).r, baseline.bgra(x: 245, y: 10).r)

        params.cursorTrailPipeline = trailPipeline
        params.cursorTrailUniforms = activeUniforms
        XCTAssertTrue(renderer.draw(layer: layer, params: params))
        let flashAndTrail = readTexture(try XCTUnwrap(layer.lastDrawable?.texture))
        XCTAssertTrue(flashAndTrail.differs(from: flashOnly), "trail must render when overlay is non-empty")
        XCTAssertTrue(flashAndTrail.differs(from: trailOnly), "flash overlay must render over trail")
        let awayFlash = flashOnly.bgra(x: 245, y: 10)
        let awayBoth = flashAndTrail.bgra(x: 245, y: 10)
        XCTAssertEqual(awayBoth.r, awayFlash.r)
        XCTAssertEqual(awayBoth.g, awayFlash.g)
        XCTAssertEqual(awayBoth.b, awayFlash.b)

        // At a pixel covered by the trail, white flash (alpha 0.22) blends OVER the trail.
        let trailPx = trailOnly.bgra(x: 110, y: 68)
        let flashTrailPx = flashAndTrail.bgra(x: 110, y: 68)
        let expectedBlendedR = Int((Double(trailPx.r) * 0.78 + 255.0 * 0.22).rounded())
        XCTAssertLessThanOrEqual(abs(Int(flashTrailPx.r) - expectedBlendedR), 2,
                                 "white flash must blend over the trail at (110, 68)")

        // 3. Mismatched resolution (including sub-pixel fractional drift) skips trail cleanly.
        params.flash = 0
        var wrongRes = activeUniforms
        wrongRes.iResolution = SIMD3<Float>(128, 64, 1.0)
        params.cursorTrailUniforms = wrongRes
        XCTAssertTrue(renderer.draw(layer: layer, params: params))
        let skipped = readTexture(try XCTUnwrap(layer.lastDrawable?.texture))
        XCTAssertFalse(skipped.differs(from: baseline))

        var fractionalRes = activeUniforms
        fractionalRes.iResolution = SIMD3<Float>(Float(w), Float(h) + 0.4, 1.0)
        params.cursorTrailUniforms = fractionalRes
        XCTAssertTrue(renderer.draw(layer: layer, params: params))
        let fractionalSkipped = readTexture(try XCTUnwrap(layer.lastDrawable?.texture))
        XCTAssertFalse(fractionalSkipped.differs(from: baseline),
                       "fractional trail resolution mismatch must skip the trail")
    }

    func testRendererInPassCursorTrailOnEmptyQuadBlankGrid() throws {
        let ctx = try requireMetal()
        let shaper = try makeShaper(device: ctx.device)
        let cache = CursorShaderPipelineCache(device: ctx.device)
        let trailPipeline = try XCTUnwrap(cache.pipeline(for: .preset(.blaze)))

        let w = 256
        let h = 128
        let renderer = TerminalRenderer()
        let layer = SmoothTestMetalLayer()
        layer.device = ctx.device
        layer.drawableSize = CGSize(width: w, height: h)

        var info = thurm_grid_info()
        info.cols = 16
        info.rows = 4
        info.foreground = 0xFFFFFF
        info.background = 0x0E1116
        info.cursor_color = 0xFFFFFF
        info.cursor_text_color = 0x0E1116
        info.cursor_col = 0
        info.cursor_row = 0
        info.cursor_shape = CursorShapeCode.block
        info.modes = TermMode.showCursor
        let blankCells = (0..<(16 * 4)).map { _ in
            makeCell(ch: 0x20, fg: 0xFFFFFF, bg: 0x0E1116, flags: CellFlag.defaultBackground)
        }
        renderer.snapshot.applyTestFrame(info: info, cells: blankCells)

        var params = RenderParams(
            pane: .local(1),
            shaper: shaper,
            padX: 8,
            padY: 8,
            viewportWidth: w,
            viewportHeight: h,
            focused: true,
            cursorOn: false,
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

        // Baseline cleared frame with zero terminal quads (`allQuads.isEmpty`).
        XCTAssertTrue(renderer.draw(layer: layer, params: params))
        let baseline = readTexture(try XCTUnwrap(layer.lastDrawable?.texture))

        params.cursorTrailPipeline = trailPipeline
        params.cursorTrailUniforms = CursorShaderUniforms(
            iResolution: SIMD3<Float>(Float(w), Float(h), 1.0),
            iCurrentCursor: SIMD4<Float>(200, 72, 12, 24),
            iPreviousCursor: SIMD4<Float>(20, 72, 12, 24),
            iCurrentCursorColor: SIMD4<Float>(1.0, 0.8, 0.3, 1.0),
            iPreviousCursorColor: SIMD4<Float>(1.0, 0.5, 0.1, 1.0),
            iTime: 0.12,
            iTimeDelta: 0.016,
            iTimeCursorChange: 0.0,
            duration: 0.45,
            iFrame: 4,
            displayP3: 0
        )
        XCTAssertTrue(renderer.draw(layer: layer, params: params))
        let withTrail = readTexture(try XCTUnwrap(layer.lastDrawable?.texture))
        XCTAssertTrue(withTrail.differs(from: baseline), "trail must render even when no terminal quads exist")
        XCTAssertGreaterThan(withTrail.bgra(x: 110, y: 68).r, baseline.bgra(x: 110, y: 68).r)
    }

    func testRendererCursorRectOverrideRecolorsProceduralGlyphsAndDecorations() throws {
        let ctx = try requireMetal()
        let shaper = try makeShaper(device: ctx.device)
        let cw = shaper.cellWidth
        let ch = shaper.cellHeight
        let padX = 8
        let padY = 8
        let cols = 8
        let rows = 2
        let w = padX * 2 + cols * cw
        let h = padY * 2 + rows * ch

        let renderer = TerminalRenderer()
        let layer = SmoothTestMetalLayer()
        layer.device = ctx.device
        layer.drawableSize = CGSize(width: w, height: h)

        var info = thurm_grid_info()
        info.cols = UInt16(cols)
        info.rows = UInt16(rows)
        info.foreground = 0x0000FF
        info.background = 0x000000
        info.cursor_color = 0x00FF00
        info.cursor_text_color = 0xFFFFFF
        info.cursor_col = 0
        info.cursor_row = 0
        info.cursor_shape = CursorShapeCode.block
        info.modes = TermMode.showCursor

        var cells = (0..<(cols * rows)).map { _ in
            makeCell(ch: 0x20, fg: 0x0000FF, bg: 0x000000, flags: CellFlag.defaultBackground)
        }
        // Col 0 (destination cell): procedural full block (U+2588).
        cells[0] = makeCell(ch: 0x2588, fg: 0x0000FF, bg: 0x000000, flags: CellFlag.defaultBackground)
        // Col 2: procedural full block (U+2588).
        cells[2] = makeCell(ch: 0x2588, fg: 0x0000FF, bg: 0x000000, flags: CellFlag.defaultBackground)
        // Col 3: procedural horizontal line (U+2500) + strikeout + implicit underline.
        cells[3] = makeCell(ch: 0x2500, fg: 0x0000FF, bg: 0x000000,
                            flags: CellFlag.defaultBackground | CellFlag.underline | CellFlag.strikeout)
        // Col 4: space with EXPLICIT red underline (must NOT invert under block cursor).
        var explicitUlCell = makeCell(ch: 0x20, fg: 0x0000FF, bg: 0x000000,
                                      flags: CellFlag.defaultBackground | CellFlag.underline)
        explicitUlCell.ul = 0xFF0000
        cells[4] = explicitUlCell
        // Col 5: space with IMPLICIT-color underline (must invert under block cursor).
        cells[5] = makeCell(ch: 0x20, fg: 0x0000FF, bg: 0x000000,
                            flags: CellFlag.defaultBackground | CellFlag.underline)
        // Col 6: procedural rounded corner arc (U+256D).
        cells[6] = makeCell(ch: 0x256D, fg: 0x0000FF, bg: 0x000000, flags: CellFlag.defaultBackground)
        renderer.snapshot.applyTestFrame(info: info, cells: cells)

        var params = RenderParams(
            pane: .local(1),
            shaper: shaper,
            padX: padX,
            padY: padY,
            viewportWidth: w,
            viewportHeight: h,
            focused: true,
            cursorOn: true,
            cursorThickness: 2,
            dim: 0,
            dimFill: 0.3,
            flash: 0,
            opacity: 1,
            themeBackground: 0x000000,
            themeForeground: 0x0000FF,
            hoverLink: 0,
            hoverSpan: nil
        )

        let col0CenterX = padX + cw / 2
        let col2CenterX = padX + 2 * cw + cw / 2
        let centerY = padY + ch / 2
        let ulY = min(padY + shaper.baseline + shaper.underlineOffset, padY + ch - shaper.lineThickness)

        // 1. Snapped block cursor at col 0: col 0 takes cursor_text_color (white), col 2 stays fg (blue).
        XCTAssertTrue(renderer.draw(layer: layer, params: params))
        let snapped = readTexture(try XCTUnwrap(layer.lastDrawable?.texture))
        XCTAssertEqual(snapped.bgra(x: col0CenterX, y: centerY).r, 255)
        XCTAssertEqual(snapped.bgra(x: col0CenterX, y: centerY).g, 255)
        XCTAssertEqual(snapped.bgra(x: col0CenterX, y: centerY).b, 255)
        XCTAssertEqual(snapped.bgra(x: col2CenterX, y: centerY).r, 0)
        XCTAssertEqual(snapped.bgra(x: col2CenterX, y: centerY).g, 0)
        XCTAssertEqual(snapped.bgra(x: col2CenterX, y: centerY).b, 255)

        // 2. Gliding block cursor override covering cols 2..6 (away from destination col 0).
        params.cursorRectOverride = SIMD4<Float>(Float(padX + 2 * cw), Float(padY), Float(5 * cw), Float(ch))
        XCTAssertTrue(renderer.draw(layer: layer, params: params))
        let gliding = readTexture(try XCTUnwrap(layer.lastDrawable?.texture))

        // Destination col 0 (not covered by override) must revert to normal blue fg, NOT stay baked white.
        let destPx = gliding.bgra(x: col0CenterX, y: centerY)
        XCTAssertEqual(destPx.r, 0, "destination procedural glyph must not stay baked cursor_text_color during override")
        XCTAssertEqual(destPx.g, 0)
        XCTAssertEqual(destPx.b, 255)

        // Procedural full block at col 2 under override must take white cursor_text_color.
        let coveredBlockPx = gliding.bgra(x: col2CenterX, y: centerY)
        XCTAssertEqual(coveredBlockPx.r, 255)
        XCTAssertEqual(coveredBlockPx.g, 255)
        XCTAssertEqual(coveredBlockPx.b, 255)

        // Implicit underline at col 5 under override must take white cursor_text_color.
        let implicitUlPx = gliding.bgra(x: padX + 5 * cw + cw / 2, y: ulY)
        XCTAssertEqual(implicitUlPx.r, 255)
        XCTAssertEqual(implicitUlPx.g, 255)
        XCTAssertEqual(implicitUlPx.b, 255)

        // Explicit red underline at col 4 under override must preserve its explicit red color.
        let explicitUlPx = gliding.bgra(x: padX + 4 * cw + cw / 2, y: ulY)
        XCTAssertEqual(explicitUlPx.r, 255, "explicitly colored underline must preserve cell.ul")
        XCTAssertEqual(explicitUlPx.g, 0)
        XCTAssertEqual(explicitUlPx.b, 0)

        // Procedural arc (U+256D) at col 6 under override must have white (recolored) pixels, not blue.
        var arcHasWhite = false
        var arcHasBlue = false
        for py in padY..<(padY + ch) {
            for px in (padX + 6 * cw)..<(padX + 7 * cw) {
                let p = gliding.bgra(x: px, y: py)
                if p.r > 200 && p.g > 200 && p.b > 200 { arcHasWhite = true }
                if p.b > 180 && p.r < 50 { arcHasBlue = true }
            }
        }
        XCTAssertTrue(arcHasWhite, "procedural arc under cursorRectOverride must adopt cursor_text_color")
        XCTAssertFalse(arcHasBlue, "procedural arc under cursorRectOverride must not remain un-inverted fg")

        // 3. Clearing cursorRectOverride snaps back cleanly and invalidates row cache.
        params.cursorRectOverride = nil
        XCTAssertTrue(renderer.draw(layer: layer, params: params))
        let resnapped = readTexture(try XCTUnwrap(layer.lastDrawable?.texture))
        XCTAssertEqual(resnapped.bgra(x: col0CenterX, y: centerY).r, 255)
        XCTAssertEqual(resnapped.bgra(x: col0CenterX, y: centerY).b, 255)
        XCTAssertEqual(resnapped.bgra(x: col2CenterX, y: centerY).r, 0)
        XCTAssertEqual(resnapped.bgra(x: col2CenterX, y: centerY).b, 255)
    }

    func testRendererCursorRectOverrideAcrossScrollBandEdge() throws {
        let ctx = try requireMetal()
        let shaper = try makeShaper(device: ctx.device)
        let cw = shaper.cellWidth
        let ch = shaper.cellHeight
        let padX = 8
        let padY = 8
        let cols = 8
        let rows = 6
        let w = padX * 2 + cols * cw
        let h = padY * 2 + rows * ch

        let renderer = TerminalRenderer()
        let layer = SmoothTestMetalLayer()
        layer.device = ctx.device
        layer.drawableSize = CGSize(width: w, height: h)

        var info = thurm_grid_info()
        info.cols = UInt16(cols)
        info.rows = UInt16(rows)
        info.foreground = 0x0000FF
        info.background = 0x000000
        info.cursor_color = 0x00FF00
        info.cursor_text_color = 0xFFFFFF
        // Logical destination cursor is INSIDE the scroll band (rows 2..<5).
        info.cursor_col = 2
        info.cursor_row = 3
        info.cursor_shape = CursorShapeCode.block
        info.modes = TermMode.showCursor

        var cells = (0..<(cols * rows)).map { _ in
            makeCell(ch: 0x20, fg: 0x0000FF, bg: 0x000000, flags: CellFlag.defaultBackground)
        }
        // Procedural full blocks on row 1 (outside band) and row 2 (inside band) at col 2.
        cells[1 * cols + 2] = makeCell(ch: 0x2588, fg: 0x0000FF, bg: 0x000000, flags: CellFlag.defaultBackground)
        cells[2 * cols + 2] = makeCell(ch: 0x2588, fg: 0x0000FF, bg: 0x000000, flags: CellFlag.defaultBackground)
        renderer.snapshot.applyTestFrame(info: info, cells: cells)

        let bandTopY = padY + 2 * ch
        var params = RenderParams(
            pane: .local(1),
            shaper: shaper,
            padX: padX,
            padY: padY,
            viewportWidth: w,
            viewportHeight: h,
            focused: true,
            cursorOn: true,
            cursorThickness: 4,
            dim: 0,
            dimFill: 0.3,
            flash: 0,
            opacity: 1,
            themeBackground: 0x000000,
            themeForeground: 0x0000FF,
            hoverLink: 0,
            hoverSpan: nil,
            bandScroll: BandScrollParams(topRow: 2, bottomRow: 5, leftCol: 0, rightCol: cols, offsetY: -4)
        )

        // 1. Override completely OUTSIDE the band (row 0, col 5): cursor must still be visible.
        let col5X = padX + 5 * cw
        params.cursorRectOverride = SIMD4<Float>(Float(col5X), Float(padY), Float(cw), Float(ch))
        XCTAssertTrue(renderer.draw(layer: layer, params: params))
        let outsideBuf = readTexture(try XCTUnwrap(layer.lastDrawable?.texture))
        let outsidePx = outsideBuf.bgra(x: col5X + cw / 2, y: padY + ch / 2)
        XCTAssertEqual(outsidePx.g, 255, "cursor override outside band must remain visible when logical cursor is in band")
        XCTAssertEqual(outsidePx.r, 0)
        XCTAssertEqual(outsidePx.b, 0)

        // 2. Block override STRADDLING the top band edge on blank col 5: visible on both sides.
        let straddleY = Float(bandTopY - ch / 2)
        params.cursorRectOverride = SIMD4<Float>(Float(col5X), straddleY, Float(cw), Float(ch))
        XCTAssertTrue(renderer.draw(layer: layer, params: params))
        let straddleBlank = readTexture(try XCTUnwrap(layer.lastDrawable?.texture))
        XCTAssertEqual(straddleBlank.bgra(x: col5X + cw / 2, y: bandTopY - 4).g, 255,
                       "straddling cursor must be visible above band edge")
        XCTAssertEqual(straddleBlank.bgra(x: col5X + cw / 2, y: bandTopY + 4).g, 255,
                       "straddling cursor must be visible inside band below edge")

        // 3. Block override STRADDLING the top band edge on U+2588 col 2: recolors glyphs on BOTH sides.
        let col2X = padX + 2 * cw
        params.cursorRectOverride = SIMD4<Float>(Float(col2X), straddleY, Float(cw), Float(ch))
        XCTAssertTrue(renderer.draw(layer: layer, params: params))
        let straddleGlyph = readTexture(try XCTUnwrap(layer.lastDrawable?.texture))
        let aboveGlyphPx = straddleGlyph.bgra(x: col2X + cw / 2, y: bandTopY - 4)
        let belowGlyphPx = straddleGlyph.bgra(x: col2X + cw / 2, y: bandTopY + 4)
        XCTAssertEqual(aboveGlyphPx.r, 255, "non-band glyph above band edge must invert under straddling cursor")
        XCTAssertEqual(aboveGlyphPx.g, 255)
        XCTAssertEqual(aboveGlyphPx.b, 255)
        XCTAssertEqual(belowGlyphPx.r, 255, "band glyph below band edge must invert under straddling cursor")
        XCTAssertEqual(belowGlyphPx.g, 255)
        XCTAssertEqual(belowGlyphPx.b, 255)

        // 4. Hollow block override STRADDLING the top band edge: borders visible on both sides, interior hollow.
        params.focused = false
        params.cursorRectOverride = SIMD4<Float>(Float(col5X), straddleY, Float(cw), Float(ch))
        XCTAssertTrue(renderer.draw(layer: layer, params: params))
        let straddleHollow = readTexture(try XCTUnwrap(layer.lastDrawable?.texture))
        XCTAssertEqual(straddleHollow.bgra(x: col5X + cw / 2, y: bandTopY - ch / 2).g, 255,
                       "hollow top edge above band must render")
        XCTAssertEqual(straddleHollow.bgra(x: col5X + cw / 2, y: bandTopY + ch / 2 - 1).g, 255,
                       "hollow bottom edge inside band must render")
        XCTAssertEqual(straddleHollow.bgra(x: col5X, y: bandTopY - 4).g, 255,
                       "hollow left edge above band must render")
        XCTAssertEqual(straddleHollow.bgra(x: col5X, y: bandTopY + 4).g, 255,
                       "hollow left edge inside band must render")
        XCTAssertEqual(straddleHollow.bgra(x: col5X + cw / 2, y: bandTopY + 2).g, 0,
                       "hollow interior must stay empty")
    }

    func testBlazeNoTrailCentersBloomAtVisibleGlidingCursorRect() throws {
        let ctx = try requireMetal()
        let cache = CursorShaderPipelineCache(device: ctx.device)
        let pipeline = try XCTUnwrap(cache.pipeline(for: .preset(.blazeNoTrail)))

        let w = 256
        let h = 128
        let desc = MTLTextureDescriptor.texture2DDescriptor(
            pixelFormat: .bgra8Unorm, width: w, height: h, mipmapped: false
        )
        desc.usage = [.renderTarget, .shaderRead]
        desc.storageMode = .shared
        let target = try XCTUnwrap(ctx.device.makeTexture(descriptor: desc))

        var timeline = CursorEffectTimeline()
        let startRect = SIMD4<Float>(24, 52, 12, 24)
        let endRect = SIMD4<Float>(212, 52, 12, 24)
        let color = SIMD4<Float>(1.0, 0.8, 0.3, 1.0)
        let tabID = ObjectIdentifier(self)
        XCTAssertFalse(timeline.recordCursor(
            pane: .local(1), tabID: tabID, rect: startRect, color: color,
            now: 1.0, duration: 0.45, gridPosition: CursorGridPosition(col: 0, row: 0)
        ))
        XCTAssertTrue(timeline.recordCursor(
            pane: .local(1), tabID: tabID, rect: endRect, color: color,
            now: 1.05, duration: 0.45, gridPosition: CursorGridPosition(col: 15, row: 0)
        ))

        // Frame 0 of a glide: visible cursor is still at startRect while logical endRect is far away.
        var uniforms = try XCTUnwrap(timeline.uniforms(
            at: 1.05,
            viewportSize: SIMD2<Float>(Float(w), Float(h)),
            displayP3: false,
            visibleCursorRect: startRect
        ))
        XCTAssertEqual(uniforms.iVisibleCursor, SIMD4<Float>(24, Float(h) - 52, 12, 24))
        renderCursorPass(ctx: ctx, pipeline: pipeline, target: target, uniforms: &uniforms)
        let frame0 = readTexture(target)

        // Bloom + ring are centered around startRect (30, 64), while distant endRect (218, 64) has zero bloom.
        XCTAssertGreaterThan(frame0.alpha(x: 30, y: 64), 120,
                             "blaze_no_trail must draw bloom centered at visibleCursorRect")
        XCTAssertEqual(frame0.alpha(x: 218, y: 64), 0,
                       "blaze_no_trail must not draw bloom at distant logical endRect when visibleCursorRect is at startRect")

        // Without visibleCursorRect (nil -> .zero), macOS default centers bloom at logical endRect.
        var defaultUniforms = try XCTUnwrap(timeline.uniforms(
            at: 1.05,
            viewportSize: SIMD2<Float>(Float(w), Float(h)),
            displayP3: false
        ))
        XCTAssertEqual(defaultUniforms.iVisibleCursor, .zero)
        renderCursorPass(ctx: ctx, pipeline: pipeline, target: target, uniforms: &defaultUniforms)
        let defaultFrame = readTexture(target)
        XCTAssertGreaterThan(defaultFrame.alpha(x: 218, y: 64), 120,
                             "blaze_no_trail must fall back to logical endRect when visibleCursorRect is omitted")
    }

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
