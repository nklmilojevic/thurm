import AppKit
import Metal
import QuartzCore
import XCTest
@testable import Thurm
import CThurm

private final class PolishDrawable: NSObject, CAMetalDrawable {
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

private final class PolishMetalLayer: CAMetalLayer {
    var lastDrawable: PolishDrawable?

    override init() {
        super.init()
        presentsWithTransaction = true
    }

    required init?(coder: NSCoder) {
        fatalError("init(coder:) has not been implemented")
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
        let drawable = PolishDrawable(texture: texture, layer: self)
        lastDrawable = drawable
        return drawable
    }
}

@MainActor
final class RendererPolishTests: XCTestCase {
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

    private func makeShaper(device: MTLDevice, ligatures: Bool = true) throws -> FontShaper {
        let fontURL = URL(fileURLWithPath: #filePath)
            .deletingLastPathComponent()
            .deletingLastPathComponent()
            .deletingLastPathComponent()
            .appendingPathComponent("Resources/fonts/JetBrainsMono-Regular.ttf")
        CTFontManagerRegisterFontsForURL(fontURL as CFURL, .process, nil)
        let cfg = AppConfig()
        cfg.fontFamily = "JetBrains Mono"
        cfg.fontFeatures = ligatures ? [] : ["-calt", "-liga", "-dlig"]
        return try XCTUnwrap(FontShaper(config: cfg, fontSize: 16, scale: 2, device: device))
    }

    private func readBGRA(_ texture: MTLTexture, x: Int, y: Int) -> (r: UInt8, g: UInt8, b: UInt8, a: UInt8) {
        MetalContext.shared?.waitForGPU()
        var px = [UInt8](repeating: 0, count: 4)
        texture.getBytes(&px, bytesPerRow: 4, from: MTLRegionMake2D(x, y, 1, 1), mipmapLevel: 0)
        return (r: px[2], g: px[1], b: px[0], a: px[3])
    }

    private func makeCell(ch: UInt32 = 32, fg: UInt32 = 0xFFFFFF, bg: UInt32 = 0x000000,
                          flags: UInt16 = CellFlag.defaultBackground) -> thurm_cell {
        var c = thurm_cell()
        c.ch = ch
        c.fg = fg
        c.bg = bg
        c.ul = kNoColor
        c.flags = flags
        return c
    }

    private func makeParams(shaper: FontShaper, vw: Int, vh: Int,
                            padX: Int = 0, padY: Int = 0,
                            paddingExtend: PaddingExtendMode = .automatic,
                            linearBlending: Bool = false,
                            selectionCornerRadius: Float = 0,
                            copyPulseProgress: Float = -1,
                            copyPulseIntensity: Float = 0,
                            displayP3: Bool = false) -> RenderParams {
        RenderParams(
            pane: .local(1),
            shaper: shaper,
            padX: padX,
            padY: padY,
            viewportWidth: vw,
            viewportHeight: vh,
            focused: true,
            cursorOn: true,
            cursorThickness: 2,
            dim: 0,
            dimFill: 0.3,
            flash: 0,
            opacity: 1,
            themeBackground: 0x000000,
            themeForeground: 0xFFFFFF,
            hoverLink: 0,
            hoverSpan: nil,
            scrollY: 0,
            colors: ColorAdjustments(displayP3: displayP3),
            paddingExtend: paddingExtend,
            linearBlending: linearBlending,
            selectionCornerRadius: selectionCornerRadius,
            copyPulseProgress: copyPulseProgress,
            copyPulseIntensity: copyPulseIntensity
        )
    }

    // MARK: - 1. Metal Pipeline Variants

    func testDefaultAndPulseMetalPipelinesCompile() throws {
        let ctx = try requireMetal()
        XCTAssertNotNil(ctx.pipeline)
        XCTAssertNotNil(ctx.coverPipeline)
        let pulse = try XCTUnwrap(ctx.selectionPulsePipeline(), "selection_pulse_enabled = true pipeline failed")
        XCTAssertTrue(ctx.isPulsePipelineCompiled)
        XCTAssertFalse(pulse === ctx.pipeline)
        XCTAssertTrue(pulse === ctx.selectionPulsePipeline())
    }

    // MARK: - 2. Per-pixel Block Cursor Ligature Recoloring

    func testPerPixelBlockCursorRecolorsOnlyCursorHalfOfLigature() throws {
        let ctx = try requireMetal()
        let shaper = try makeShaper(device: ctx.device, ligatures: true)
        let renderer = TerminalRenderer()
        let layer = PolishMetalLayer()
        layer.device = ctx.device
        let cw = shaper.cellWidth
        let ch = shaper.cellHeight
        let vw = cw * 4
        let vh = ch * 2
        layer.drawableSize = CGSize(width: vw, height: vh)

        // Row 0: "->" ligature across cols 0..1, block cursor sitting ONLY on col 1 ('>').
        var info = thurm_grid_info()
        info.cols = 4
        info.rows = 1
        info.cursor_col = 1
        info.cursor_row = 0
        info.cursor_shape = CursorShapeCode.block
        info.modes = TermMode.showCursor
        info.foreground = 0xFFFFFF
        info.background = 0x000000
        info.cursor_color = 0xFFFFFF
        info.cursor_text_color = 0x000000

        let cells = [
            makeCell(ch: 0x2D, fg: 0xFFFFFF, bg: 0x000000), // '-'
            makeCell(ch: 0x3E, fg: 0xFFFFFF, bg: 0x000000), // '>'
            makeCell(ch: 0x20, fg: 0xFFFFFF, bg: 0x000000),
            makeCell(ch: 0x20, fg: 0xFFFFFF, bg: 0x000000),
        ]
        // Verify with cursor on col 1 AND with cursor on col 0 so whichever cell CoreText anchors
        // the wide '->' ligature glyph to, only pixels inside cursorRect invert.
        for cursorCol in [UInt16(0), UInt16(1)] {
            info.cursor_col = cursorCol
            renderer.snapshot.applyTestFrame(info: info, cells: cells)

            let params = makeParams(shaper: shaper, vw: vw, vh: vh)
            XCTAssertTrue(renderer.draw(layer: layer, params: params))
            let tex = try XCTUnwrap(layer.lastDrawable?.texture)

            let otherCol = Int(cursorCol == 0 ? 1 : 0)
            let curX0 = Int(cursorCol) * cw
            let otherX0 = otherCol * cw

            var otherMaxLuma = 0
            for y in 0..<ch {
                for x in otherX0..<(otherX0 + cw) {
                    otherMaxLuma = max(otherMaxLuma, Int(readBGRA(tex, x: x, y: y).r))
                }
            }
            XCTAssertGreaterThan(otherMaxLuma, 180, "non-cursor half of '->' (cursorCol=\(cursorCol)) must stay bright")

            var curMinLuma = 255
            var curMaxLuma = 0
            for y in 0..<ch {
                for x in curX0..<(curX0 + cw) {
                    let r = Int(readBGRA(tex, x: x, y: y).r)
                    curMinLuma = min(curMinLuma, r)
                    curMaxLuma = max(curMaxLuma, r)
                }
            }
            XCTAssertGreaterThan(curMaxLuma, 240, "block cursor background must be white (cursorCol=\(cursorCol))")
            XCTAssertLessThan(curMinLuma, 80, "cursor half of '->' must invert per-pixel (cursorCol=\(cursorCol))")
        }
    }

    // MARK: - 3. Padding Extend Modes

    func testPaddingExtendModes() {
        XCTAssertFalse(TerminalRenderer.shouldExtendPadding(mode: .off, modes: TermMode.altScreen, valid: true))
        XCTAssertFalse(TerminalRenderer.shouldExtendPadding(mode: .automatic, modes: 0, valid: true))
        XCTAssertTrue(TerminalRenderer.shouldExtendPadding(mode: .automatic, modes: TermMode.altScreen, valid: true))
        XCTAssertTrue(TerminalRenderer.shouldExtendPadding(mode: .always, modes: 0, valid: true))
        XCTAssertFalse(TerminalRenderer.shouldExtendPadding(mode: .always, modes: TermMode.altScreen, valid: false))
    }

    func testPaddingExtendFillsEdgesAndCornersFromEdgeCells() throws {
        let ctx = try requireMetal()
        let shaper = try makeShaper(device: ctx.device)
        let renderer = TerminalRenderer()
        let layer = PolishMetalLayer()
        layer.device = ctx.device

        let padX = 12
        let padY = 12
        let cols = 2
        let rows = 2
        let cw = shaper.cellWidth
        let ch = shaper.cellHeight
        let vw = padX * 2 + cols * cw
        let vh = padY * 2 + rows * ch
        layer.drawableSize = CGSize(width: vw, height: vh)

        var info = thurm_grid_info()
        info.cols = UInt16(cols)
        info.rows = UInt16(rows)
        info.foreground = 0xFFFFFF
        info.background = 0x101010

        // Distinct colors in the 4 corners, plus selection flag on top-left to ensure selection
        // does not leak into extended padding.
        let cells = [
            makeCell(bg: 0xE03030, flags: CellFlag.selected), // (0,0) red content + selected
            makeCell(bg: 0x30E030, flags: 0),                 // (1,0) green
            makeCell(bg: 0x3030E0, flags: 0),                 // (0,1) blue
            makeCell(bg: 0xE0E030, flags: 0),                 // (1,1) yellow
        ]
        info.selection_bg = 0xFF00FF

        // 1. Automatic without altScreen -> no extension (theme bg 0x101010).
        info.modes = 0
        renderer.snapshot.applyTestFrame(info: info, cells: cells)
        XCTAssertTrue(renderer.draw(layer: layer, params: makeParams(shaper: shaper, vw: vw, vh: vh,
                                                                     padX: padX, padY: padY, paddingExtend: .automatic)))
        var tex = try XCTUnwrap(layer.lastDrawable?.texture)
        XCTAssertEqual(readBGRA(tex, x: 4, y: 4).r, 0x10)

        // 2. Automatic WITH altScreen -> extends all 4 edges & corners from content bg.
        info.modes = TermMode.altScreen
        renderer.snapshot.applyTestFrame(info: info, cells: cells)
        XCTAssertTrue(renderer.draw(layer: layer, params: makeParams(shaper: shaper, vw: vw, vh: vh,
                                                                     padX: padX, padY: padY, paddingExtend: .automatic)))
        tex = try XCTUnwrap(layer.lastDrawable?.texture)
        let tl = readBGRA(tex, x: 4, y: 4)
        XCTAssertEqual(tl.r, 0xE0, "top-left corner must extend content bg, not selection_bg")
        XCTAssertEqual(tl.g, 0x30)
        XCTAssertEqual(tl.b, 0x30)

        let topRight = readBGRA(tex, x: vw - 4, y: 4)
        XCTAssertEqual(topRight.g, 0xE0)

        let botLeft = readBGRA(tex, x: 4, y: vh - 4)
        XCTAssertEqual(botLeft.b, 0xE0)

        let botRight = readBGRA(tex, x: vw - 4, y: vh - 4)
        XCTAssertEqual(botRight.r, 0xE0)
        XCTAssertEqual(botRight.g, 0xE0)

        // 3. Off even in altScreen -> stays theme bg.
        XCTAssertTrue(renderer.draw(layer: layer, params: makeParams(shaper: shaper, vw: vw, vh: vh,
                                                                     padX: padX, padY: padY, paddingExtend: .off)))
        tex = try XCTUnwrap(layer.lastDrawable?.texture)
        XCTAssertEqual(readBGRA(tex, x: 4, y: 4).r, 0x10)
    }

    // MARK: - 4. Rounded Selection Corners & Concave Fillets

    func testSelectionCornerRadiusClamping() {
        XCTAssertEqual(TerminalRenderer.clampedSelectionCornerRadius(6, cellWidth: 16, cellHeight: 32), 6)
        XCTAssertEqual(TerminalRenderer.clampedSelectionCornerRadius(20, cellWidth: 16, cellHeight: 32), 8)
        XCTAssertEqual(TerminalRenderer.clampedSelectionCornerRadius(-4, cellWidth: 16, cellHeight: 32), 0)
        XCTAssertEqual(TerminalRenderer.clampedSelectionCornerRadius(.nan, cellWidth: 16, cellHeight: 32), 0)
    }

    func testSelectionQuadsConvexAndConcaveFilletGeometry() {
        let color = SIMD4<Float>(0.2, 0.4, 0.8, 1)
        let r: Float = 6
        let ch: Float = 20

        // Multi-line wrapped selection:
        // Row 0: [40, 100]
        // Row 1: [0, 100]
        // Row 2: [0, 50]
        let wrapped = TerminalRenderer.selectionQuads(
            spansPerRow: [[(40, 100)], [(0, 100)], [(0, 50)]],
            rowY: { Float($0) * ch },
            cellHeight: ch,
            radius: r,
            color: color
        )
        let rects = wrapped.quads.filter { $0.kind == QuadKind.roundedRect }
        let fillets = wrapped.quads.filter { $0.kind == QuadKind.concaveCorner }
        XCTAssertEqual(rects.count, 3)
        // Row 0: TL=6, TR=6, BR=0, BL=0
        XCTAssertEqual(rects[0].uv, SIMD4<Float>(r, r, 0, 0))
        // Row 1: TL=6, TR=0, BR=6, BL=0
        XCTAssertEqual(rects[1].uv, SIMD4<Float>(r, 0, r, 0))
        // Row 2: TL=0, TR=0, BR=6, BL=6
        XCTAssertEqual(rects[2].uv, SIMD4<Float>(0, 0, r, r))

        // Concave fillets: Row 0 bottom-left (at x=40-6, y=20-6) and Row 2 top-right (at x=50, y=40).
        XCTAssertEqual(fillets.count, 2)
        XCTAssertEqual(fillets[0].rect, SIMD4<Float>(34, 14, r, r))
        XCTAssertEqual(fillets[0].uv, SIMD4<Float>(r, 0, 0, 0))
        XCTAssertEqual(fillets[1].rect, SIMD4<Float>(50, 40, r, r))
        XCTAssertEqual(fillets[1].uv, SIMD4<Float>(r, r, r, 0))
        XCTAssertEqual(wrapped.bounds, SIMD4<Float>(0, 0, 100, 60))

        // Rectangular block selection: no concave fillets, only outer 4 corners rounded.
        let block = TerminalRenderer.selectionQuads(
            spansPerRow: [[(20, 60)], [(20, 60)], [(20, 60)]],
            rowY: { Float($0) * ch },
            cellHeight: ch,
            radius: r,
            color: color
        )
        let blockRects = block.quads.filter { $0.kind == QuadKind.roundedRect }
        XCTAssertEqual(block.quads.filter { $0.kind == QuadKind.concaveCorner }.count, 0)
        XCTAssertEqual(blockRects[0].uv, SIMD4<Float>(r, r, 0, 0))
        XCTAssertEqual(blockRects[1].uv, SIMD4<Float>(0, 0, 0, 0))
        XCTAssertEqual(blockRects[2].uv, SIMD4<Float>(0, 0, r, r))
    }

    func testRoundedSelectionAndConcaveFilletGPURender() throws {
        let ctx = try requireMetal()
        let shaper = try makeShaper(device: ctx.device)
        let renderer = TerminalRenderer()
        let layer = PolishMetalLayer()
        layer.device = ctx.device
        let cw = shaper.cellWidth
        let ch = shaper.cellHeight
        let cols = 4
        let rows = 2
        let vw = cw * cols
        let vh = ch * rows
        layer.drawableSize = CGSize(width: vw, height: vh)

        var info = thurm_grid_info()
        info.cols = UInt16(cols)
        info.rows = UInt16(rows)
        info.foreground = 0xFFFFFF
        info.background = 0x000000
        info.selection_bg = 0x0080FF
        info.selection_fg = 0xFFFFFF

        // Row 0: cols 2..3 selected; Row 1: cols 0..3 selected -> concave fillet at (2*cw - r, ch - r).
        var cells: [thurm_cell] = []
        for r in 0..<rows {
            for c in 0..<cols {
                let sel = (r == 0 && c >= 2) || r == 1
                cells.append(makeCell(fg: 0xFFFFFF, bg: 0x000000,
                                      flags: CellFlag.defaultBackground | (sel ? CellFlag.selected : 0)))
            }
        }
        renderer.snapshot.applyTestFrame(info: info, cells: cells)

        let radius: Float = 8
        XCTAssertTrue(renderer.draw(layer: layer, params: makeParams(shaper: shaper, vw: vw, vh: vh,
                                                                     selectionCornerRadius: radius)))
        let tex = try XCTUnwrap(layer.lastDrawable?.texture)

        // Convex top-left of Row 0 selection at (2*cw, 0) should be cut away (near black, not solid blue).
        let convexCorner = readBGRA(tex, x: 2 * cw, y: 0)
        XCTAssertLessThan(convexCorner.b, 64, "convex corner pixel should be rounded off")

        // Interior of Row 0 selection should be solid selection_bg (0x0080FF).
        let interior = readBGRA(tex, x: 3 * cw, y: ch / 2)
        XCTAssertEqual(interior.b, 0xFF)
        XCTAssertEqual(interior.g, 0x80)

        // Concave fillet near the inner elbow (2*cw - 1, ch - 1) should be filled with selection_bg.
        let filletElbow = readBGRA(tex, x: 2 * cw - 1, y: ch - 1)
        XCTAssertGreaterThan(filletElbow.b, 200, "concave fillet elbow must be filled")

        // Far corner of the fillet square (2*cw - 8, ch - 8) should stay background black.
        let filletOuter = readBGRA(tex, x: max(0, 2 * cw - 8), y: max(0, ch - 8))
        XCTAssertLessThan(filletOuter.b, 64, "concave fillet outer corner must stay background")
    }

    // MARK: - 5. Copy Pulse & Linear Blending

    func testCopyPulseEnvelopeMath() {
        XCTAssertNil(TerminalRenderer.copyPulseProgress(elapsed: -0.01))
        XCTAssertEqual(TerminalRenderer.copyPulseProgress(elapsed: 0) ?? -1, 0, accuracy: 1e-6)
        XCTAssertEqual(TerminalRenderer.copyPulseProgress(elapsed: 0.18, duration: 0.36) ?? -1, 0.5, accuracy: 1e-6)
        XCTAssertNil(TerminalRenderer.copyPulseProgress(elapsed: 0.36, duration: 0.36))

        XCTAssertEqual(TerminalRenderer.copyPulseEnvelope(at: 0), 0, accuracy: 1e-5)
        XCTAssertGreaterThan(TerminalRenderer.copyPulseEnvelope(at: 0.25), 0.9)
        XCTAssertEqual(TerminalRenderer.copyPulseEnvelope(at: 1), 0, accuracy: 1e-5)
    }

    func testCopyPulseFlankDeepeningOnLightSelectionGPURender() throws {
        let ctx = try requireMetal()
        let shaper = try makeShaper(device: ctx.device)
        let renderer = TerminalRenderer()
        let layer = PolishMetalLayer()
        layer.device = ctx.device
        let cw = shaper.cellWidth
        let ch = shaper.cellHeight
        let cols = 12
        let vw = cw * cols
        let vh = ch
        layer.drawableSize = CGSize(width: vw, height: vh)

        var info = thurm_grid_info()
        info.cols = UInt16(cols)
        info.rows = 1
        info.foreground = 0x111111
        info.background = 0xFFFFFF
        info.selection_bg = 0xD8E2F0 // Light selection fill
        info.selection_fg = 0x111111
        let cells = (0..<cols).map { _ in
            makeCell(fg: 0x111111, bg: 0xFFFFFF, flags: CellFlag.defaultBackground | CellFlag.selected)
        }
        renderer.snapshot.applyTestFrame(info: info, cells: cells)

        // Draw mid-pulse at progress=0.5 (beam centered at x = vw / 2).
        XCTAssertTrue(renderer.draw(layer: layer, params: makeParams(shaper: shaper, vw: vw, vh: vh,
                                                                     selectionCornerRadius: 0,
                                                                     copyPulseProgress: 0.5,
                                                                     copyPulseIntensity: 1.0)))
        let tex = try XCTUnwrap(layer.lastDrawable?.texture)

        let center = readBGRA(tex, x: vw / 2, y: ch / 2)
        // Beam core brightens toward white (> base 0xD8).
        XCTAssertGreaterThan(center.r, 0xE0)

        // Flank around norm.x ~ 0.30 (dist ~ -0.20) deepens below base 0xD8 on light fills.
        let flank = readBGRA(tex, x: Int(Float(vw) * 0.28), y: ch / 2)
        XCTAssertLessThan(flank.r, 0xD6, "light fill flank should deepen around the specular core")
    }

    func testLinearBlendingAdjustsGlyphEdgeCoverage() throws {
        let ctx = try requireMetal()
        let shaper = try makeShaper(device: ctx.device)
        let renderer = TerminalRenderer()
        let layer = PolishMetalLayer()
        layer.device = ctx.device
        let cw = shaper.cellWidth
        let ch = shaper.cellHeight
        let vw = cw * 2
        let vh = ch
        layer.drawableSize = CGSize(width: vw, height: vh)

        var info = thurm_grid_info()
        info.cols = 2
        info.rows = 1
        info.foreground = 0xFFFFFF
        info.background = 0x000000
        let cells = [
            makeCell(ch: 0x41, fg: 0xFFFFFF, bg: 0x000000), // 'A' (diagonal edges have fractional coverage)
            makeCell(ch: 0x20, fg: 0xFFFFFF, bg: 0x000000),
        ]
        renderer.snapshot.applyTestFrame(info: info, cells: cells)

        XCTAssertTrue(renderer.draw(layer: layer, params: makeParams(shaper: shaper, vw: vw, vh: vh,
                                                                     linearBlending: false)))
        let offTex = try XCTUnwrap(layer.lastDrawable?.texture)
        var offSum = 0
        for y in 0..<ch {
            for x in 0..<cw {
                offSum += Int(readBGRA(offTex, x: x, y: y).r)
            }
        }

        XCTAssertTrue(renderer.draw(layer: layer, params: makeParams(shaper: shaper, vw: vw, vh: vh,
                                                                     linearBlending: true)))
        let onTex = try XCTUnwrap(layer.lastDrawable?.texture)
        var onSum = 0
        for y in 0..<ch {
            for x in 0..<cw {
                onSum += Int(readBGRA(onTex, x: x, y: y).r)
            }
        }
        // White-on-black linear blending raises fractional sRGB alpha, increasing total glyph luminance.
        XCTAssertGreaterThan(onSum, offSum)

        // Display P3 + linearBlending also renders cleanly through the P3 WCAG luminance weights branch.
        XCTAssertTrue(renderer.draw(layer: layer, params: makeParams(shaper: shaper, vw: vw, vh: vh,
                                                                     linearBlending: true, displayP3: true)))
        let p3Tex = try XCTUnwrap(layer.lastDrawable?.texture)
        var p3Sum = 0
        for y in 0..<ch {
            for x in 0..<cw {
                p3Sum += Int(readBGRA(p3Tex, x: x, y: y).r)
            }
        }
        XCTAssertGreaterThan(p3Sum, offSum)
    }

    func testTerminalViewCopyPulseRespectsConfigAndSelection() {
        let cfg = SessionManager.shared.config
        let view = TerminalView(pane: .local(1))
        defer { view.detach() }

        // Empty / unselected grid: never pulses.
        view.accessibilitySnapshot.show(lines: ["hello"], cols: 10)
        view.triggerCopyPulse(at: 10.0)
        XCTAssertFalse(view.isCopyPulseActiveForTesting)

        // Selected grid with copyPulse = false: never pulses.
        let info = view.accessibilitySnapshot.info
        var cells = view.accessibilitySnapshot.cells
        cells[0].flags |= CellFlag.selected
        view.accessibilitySnapshot.applyTestFrame(info: info, cells: cells)

        cfg.copyPulse = false
        view.triggerCopyPulse(at: 10.0)
        XCTAssertFalse(view.isCopyPulseActiveForTesting)

        cfg.copyPulse = true
        view.triggerCopyPulse(at: 10.0)
        XCTAssertEqual(view.isCopyPulseActiveForTesting, !Motion.reduced)

        // Menu copy notification path: only triggers when first responder & pasteboard changes.
        let win = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 300, height: 200),
                           styleMask: [.titled], backing: .buffered, defer: false)
        win.contentView = view
        win.makeFirstResponder(view)
        let menuItem = NSMenuItem(title: "Copy", action: #selector(TerminalView.copy(_:)), keyEquivalent: "c")
        view.triggerCopyPulse(at: 0) // clear
        // Reset via detach/reattach is overkill; test menu notification on a fresh view.
        let menuView = TerminalView(pane: .local(2))
        defer { menuView.detach() }
        win.contentView = menuView
        win.makeFirstResponder(menuView)
        menuView.accessibilitySnapshot.applyTestFrame(info: info, cells: cells)
        NotificationCenter.default.post(name: NSMenu.willSendActionNotification, object: nil,
                                        userInfo: ["MenuItem": menuItem])
        PasteboardCache.shared.writeString("copied")
        NotificationCenter.default.post(name: NSMenu.didSendActionNotification, object: nil,
                                        userInfo: ["MenuItem": menuItem])
        XCTAssertEqual(menuView.isCopyPulseActiveForTesting, !Motion.reduced)
    }

    // MARK: - 6. SettingsModel & Program Header Tinting

    func testSettingsModelDecodesRendererPolishConfig() throws {
        let json = """
        {
          "config_path": "/tmp/config.toml",
          "overlay_path": "/tmp/settings.toml",
          "config_read_only": false,
          "overlay_exists": false,
          "sections": [{"id": "window", "label": "Window"}, {"id": "appearance", "label": "Appearance"}, {"id": "terminal", "label": "Terminal"}],
          "settings": [
            {"key": "window.padding_extend", "section": "window", "label": "Extend padding colors", "kind": "enum", "value": "always", "default": "automatic", "source": "file", "doc": "", "options": ["off", "automatic", "always"]},
            {"key": "window.program_header_color", "section": "window", "label": "Tint pane headers", "kind": "bool", "value": true, "default": false, "source": "overlay", "doc": ""},
            {"key": "colors.linear_blending", "section": "appearance", "label": "Linear glyph blending", "kind": "bool", "value": true, "default": false, "source": "overlay", "doc": ""},
            {"key": "terminal.selection_corner_radius", "section": "terminal", "label": "Selection corner radius", "kind": "float", "value": 6.5, "default": 3.0, "source": "overlay", "doc": "", "min": 0.0, "max": 32.0},
            {"key": "terminal.copy_pulse", "section": "terminal", "label": "Pulse selection on copy", "kind": "bool", "value": false, "default": true, "source": "overlay", "doc": ""}
          ],
          "warnings": [],
          "error": null
        }
        """
        let doc = try XCTUnwrap(SettingsDocument(json: json))
        let polish = doc.rendererPolishConfig
        XCTAssertEqual(polish.paddingExtend, .always)
        XCTAssertTrue(polish.programHeaderColor)
        XCTAssertTrue(polish.linearBlending)
        XCTAssertEqual(polish.selectionCornerRadius, 6.5, accuracy: 0.001)
        XCTAssertFalse(polish.copyPulse)

        let cfg = AppConfig()
        XCTAssertEqual(cfg.paddingExtend, .automatic)
        XCTAssertFalse(cfg.programHeaderColor)
        XCTAssertFalse(cfg.linearBlending)
        XCTAssertEqual(cfg.selectionCornerRadius, 3.0, accuracy: 0.001)
        XCTAssertTrue(cfg.copyPulse)

        cfg.paddingExtend = .off
        cfg.programHeaderColor = true
        cfg.linearBlending = true
        cfg.selectionCornerRadius = 9.0
        cfg.copyPulse = false
        XCTAssertEqual(cfg.paddingExtend, .off)
        XCTAssertTrue(cfg.programHeaderColor)
        XCTAssertTrue(cfg.linearBlending)
        XCTAssertEqual(cfg.selectionCornerRadius, 9.0, accuracy: 0.001)
        XCTAssertFalse(cfg.copyPulse)
    }

    func testProgramHeaderColorTintsSplitHeaderWhenPaddingExtends() throws {
        let ctx = try requireMetal()
        let shaper = try makeShaper(device: ctx.device)
        let cfg = SessionManager.shared.config
        cfg.paneHeaders = true
        cfg.paddingExtend = .automatic
        cfg.programHeaderColor = true
        cfg.opacity = 1.0
        cfg.theme.background = 0x1E1E2E
        cfg.theme.foreground = 0xCDD6F4

        let a = PaneKey.local(1)
        let b = PaneKey.local(2)
        let content = TabContentView(root: .split(axis: .horizontal, ratio: 0.5, first: .leaf(a), second: .leaf(b)),
                                     focused: a, zoomed: nil)
        defer { content.detachAll() }
        content.frame = CGRect(x: 0, y: 0, width: 600, height: 400)

        let viewA = try XCTUnwrap(content.views[a])
        let layer = PolishMetalLayer()
        layer.device = ctx.device
        layer.contentsScale = 2
        viewA.layer = layer
        viewA.metricsChanged()

        var info = thurm_grid_info()
        info.cols = 4
        info.rows = 2
        info.modes = TermMode.altScreen
        info.foreground = 0xCDD6F4
        info.background = 0x1E1E2E
        // Dominant top-edge program background = 0x2A3B4C.
        let cells = [
            makeCell(bg: 0x2A3B4C, flags: 0),
            makeCell(bg: 0x2A3B4C, flags: 0),
            makeCell(bg: 0x2A3B4C, flags: 0),
            makeCell(bg: 0x2A3B4C, flags: 0),
            makeCell(bg: 0x1E1E2E, flags: CellFlag.defaultBackground),
            makeCell(bg: 0x1E1E2E, flags: CellFlag.defaultBackground),
            makeCell(bg: 0x1E1E2E, flags: CellFlag.defaultBackground),
            makeCell(bg: 0x1E1E2E, flags: CellFlag.defaultBackground),
        ]
        viewA.accessibilitySnapshot.applyTestFrame(info: info, cells: cells)
        viewA.renderNow()

        let drawnHeader = try XCTUnwrap(viewA.programHeaderColorDrawn)
        XCTAssertEqual(drawnHeader.rgb, 0x2A3B4C)

        // Top edge color helper matches when padding extends and returns nil when off.
        let renderer = viewA.renderer
        XCTAssertNotNil(renderer.topEdgeBackgroundColor(params: makeParams(shaper: shaper, vw: 100, vh: 100,
                                                                           paddingExtend: .automatic)))
        XCTAssertNil(renderer.topEdgeBackgroundColor(params: makeParams(shaper: shaper, vw: 100, vh: 100,
                                                                        paddingExtend: .off)))

        // Backdrop header strip for pane A matches the program header color.
        let headerPoint = CGPoint(x: viewA.frame.midX, y: viewA.frame.minY - 10)
        let headerFills = content.subviews.first?.layer?.sublayers?.filter {
            !$0.isHidden && $0.frame.contains(headerPoint)
        } ?? []
        XCTAssertEqual(headerFills.count, 1)
        XCTAssertEqual(headerFills.first?.backgroundColor, drawnHeader.color.cgColor)
    }

    // MARK: - 7. Shared-Source iOS Safety Guard

    func testSharedRendererSourcesContainNoUngatedAppKitImports() throws {
        let root = URL(fileURLWithPath: #filePath)
            .deletingLastPathComponent()
            .deletingLastPathComponent()
            .deletingLastPathComponent()
            .appendingPathComponent("Sources/Thurm")
        let strictSharedFiles = [
            "Renderer.swift",
            "GlyphAtlas.swift",
            "BoxDrawing.swift",
            "Models.swift",
            "ChromeColors.swift",
            "ColorThemeSpec.swift",
        ]
        for file in strictSharedFiles {
            let text = try String(contentsOf: root.appendingPathComponent(file), encoding: .utf8)
            XCTAssertFalse(text.contains("import AppKit"), "\(file) must not import AppKit (shared with thurm-ios)")
        }
        let rendererText = try String(contentsOf: root.appendingPathComponent("Renderer.swift"), encoding: .utf8)
        XCTAssertFalse(rendererText.contains("NSColor"))
        XCTAssertFalse(rendererText.contains("NSWorkspace"))
        XCTAssertFalse(rendererText.contains("NSMenu"))
        let fontShaperText = try String(contentsOf: root.appendingPathComponent("FontShaper.swift"), encoding: .utf8)
        XCTAssertTrue(fontShaperText.contains("#if canImport(AppKit)"))
    }
}
