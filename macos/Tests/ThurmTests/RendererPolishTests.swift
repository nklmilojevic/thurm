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
        let drawable = PolishDrawable(texture: texture, layer: self)
        lastDrawable = drawable
        return drawable
    }
}

private struct PixelBuffer {
    let width: Int
    let height: Int
    let bytes: [UInt8]

    func bgra(x: Int, y: Int) -> (r: UInt8, g: UInt8, b: UInt8, a: UInt8) {
        let i = (y * width + x) * 4
        return (r: bytes[i + 2], g: bytes[i + 1], b: bytes[i], a: bytes[i + 3])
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

    private func readTexture(_ texture: MTLTexture) -> PixelBuffer {
        MetalContext.shared?.waitForGPU()
        let w = texture.width
        let h = texture.height
        var buf = [UInt8](repeating: 0, count: w * h * 4)
        texture.getBytes(&buf, bytesPerRow: w * 4, from: MTLRegionMake2D(0, 0, w, h), mipmapLevel: 0)
        return PixelBuffer(width: w, height: h, bytes: buf)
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
                            focused: Bool = true,
                            dim: Float = 0,
                            dimFill: Float = 0.3,
                            scrollY: Float = 0,
                            bandScroll: BandScrollParams? = nil,
                            paddingExtend: PaddingExtendMode = .automatic,
                            linearBlending: Bool = false,
                            selectionCornerRadius: Float = 0,
                            copyPulseProgress: Float = -1,
                            copyPulseIntensity: Float = 0,
                            transientPulseSpans: [CopyPulseSpan] = [],
                            displayP3: Bool = false) -> RenderParams {
        RenderParams(
            pane: .local(1),
            shaper: shaper,
            padX: padX,
            padY: padY,
            viewportWidth: vw,
            viewportHeight: vh,
            focused: focused,
            cursorOn: true,
            cursorThickness: 2,
            dim: dim,
            dimFill: dimFill,
            flash: 0,
            opacity: 1,
            themeBackground: 0x000000,
            themeForeground: 0xFFFFFF,
            hoverLink: 0,
            hoverSpan: nil,
            scrollY: scrollY,
            colors: ColorAdjustments(displayP3: displayP3),
            paddingExtend: paddingExtend,
            linearBlending: linearBlending,
            selectionCornerRadius: selectionCornerRadius,
            copyPulseProgress: copyPulseProgress,
            copyPulseIntensity: copyPulseIntensity,
            transientPulseSpans: transientPulseSpans,
            bandScroll: bandScroll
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

    // MARK: - 2. Per-pixel Block Cursor Recoloring

    func testPerPixelBlockCursorRecolorsOnlyCursorSliceAndHonorsShapeAndColorGlyphs() throws {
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

        // Check actual ligature span width for "->" in JetBrains Mono.
        let ligatureCells = [
            makeCell(ch: 0x2D, fg: 0xFFFFFF, bg: 0x000000), // '-'
            makeCell(ch: 0x3E, fg: 0xFFFFFF, bg: 0x000000), // '>'
            makeCell(ch: 0x20, fg: 0xFFFFFF, bg: 0x000000),
            makeCell(ch: 0x20, fg: 0xFFFFFF, bg: 0x000000),
        ]
        let shapedLig = ligatureCells.withUnsafeBufferPointer { shaper.shapeRow($0, clusters: [:]) }
        XCTAssertFalse(shapedLig.isEmpty)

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

        // 1. Wide 2-cell grayscale glyph (U+4E2D) emitted as a single glyph quad wider than 1 cell,
        //    with single-cell cursor on col 0: only col 0 inside cursorRect inverts; col 1 stays white.
        let wideCells = [
            makeCell(ch: 0x4E2D, fg: 0xFFFFFF, bg: 0x000000, flags: CellFlag.defaultBackground | CellFlag.wide),
            makeCell(ch: 0x20, fg: 0xFFFFFF, bg: 0x000000, flags: CellFlag.defaultBackground | CellFlag.wideSpacer),
            makeCell(ch: 0x20, fg: 0xFFFFFF, bg: 0x000000),
            makeCell(ch: 0x20, fg: 0xFFFFFF, bg: 0x000000),
        ]
        let shapedWide = wideCells.withUnsafeBufferPointer { shaper.shapeRow($0, clusters: [:]) }
        XCTAssertEqual(shapedWide.count, 1)
        let wideGlyph = try XCTUnwrap(shapedWide.first)
        let wideEntry = try XCTUnwrap(shaper.glyphs.lookup(
            for: GlyphKey(font: wideGlyph.font, glyph: wideGlyph.glyph, span: wideGlyph.span),
            font: shaper.font(wideGlyph.font), isColor: wideGlyph.color,
            cell: CellBox(width: cw, height: ch, baseline: shaper.baseline)
        ))
        XCTAssertGreaterThan(wideEntry.w, Float(cw), "wide CJK glyph must emit a single multi-cell glyph quad")

        info.cursor_col = 0
        info.cursor_wide = false
        renderer.snapshot.applyTestFrame(info: info, cells: wideCells)
        XCTAssertTrue(renderer.draw(layer: layer, params: makeParams(shaper: shaper, vw: vw, vh: vh)))
        let halfPix = readTexture(try XCTUnwrap(layer.lastDrawable?.texture))

        var curMin = 255
        var curMax = 0
        var rightMax = 0
        for y in 0..<ch {
            for x in 0..<cw {
                let r = Int(halfPix.bgra(x: x, y: y).r)
                curMin = min(curMin, r)
                curMax = max(curMax, r)
            }
            for x in cw..<(2 * cw) {
                rightMax = max(rightMax, Int(halfPix.bgra(x: x, y: y).r))
            }
        }
        XCTAssertGreaterThan(curMax, 240, "cursor cell background should be white")
        XCTAssertLessThan(curMin, 80, "cursor half of 2-cell glyph should invert to dark cursor_text_color")
        XCTAssertGreaterThan(rightMax, 180, "non-cursor half of single 2-cell glyph must remain white")

        // 2. Same 2-cell glyph with cursor_wide = true: BOTH halves invert.
        info.cursor_wide = true
        renderer.snapshot.applyTestFrame(info: info, cells: wideCells)
        XCTAssertTrue(renderer.draw(layer: layer, params: makeParams(shaper: shaper, vw: vw, vh: vh)))
        let fullPix = readTexture(try XCTUnwrap(layer.lastDrawable?.texture))
        var rightMinWide = 255
        var rightMaxWide = 0
        for y in 0..<ch {
            for x in cw..<(2 * cw) {
                let r = Int(fullPix.bgra(x: x, y: y).r)
                rightMinWide = min(rightMinWide, r)
                rightMaxWide = max(rightMaxWide, r)
            }
        }
        XCTAssertGreaterThan(rightMaxWide, 240)
        XCTAssertLessThan(rightMinWide, 80, "cursor_wide should expand per-pixel inversion to second cell")

        // 3. Ligature "->" with cursor on col 0 and col 1.
        info.cursor_wide = false
        for cursorCol in [UInt16(0), UInt16(1)] {
            info.cursor_col = cursorCol
            renderer.snapshot.applyTestFrame(info: info, cells: ligatureCells)
            XCTAssertTrue(renderer.draw(layer: layer, params: makeParams(shaper: shaper, vw: vw, vh: vh)))
            let pix = readTexture(try XCTUnwrap(layer.lastDrawable?.texture))

            let otherCol = Int(cursorCol == 0 ? 1 : 0)
            var otherMax = 0
            var curMinL = 255
            for y in 0..<ch {
                for x in (otherCol * cw)..<((otherCol + 1) * cw) {
                    otherMax = max(otherMax, Int(pix.bgra(x: x, y: y).r))
                }
                for x in (Int(cursorCol) * cw)..<((Int(cursorCol) + 1) * cw) {
                    curMinL = min(curMinL, Int(pix.bgra(x: x, y: y).r))
                }
            }
            XCTAssertGreaterThan(otherMax, 180, "non-cursor cell of '->' must stay bright")
            XCTAssertLessThan(curMinL, 80, "cursor cell of '->' must invert")
        }

        // 4. Negative cases: unfocused hollow block & beam cursor do NOT trigger block inversion.
        info.cursor_col = 0
        renderer.snapshot.applyTestFrame(info: info, cells: ligatureCells)
        XCTAssertTrue(renderer.draw(layer: layer, params: makeParams(shaper: shaper, vw: vw, vh: vh, focused: false)))
        let unfocusedPix = readTexture(try XCTUnwrap(layer.lastDrawable?.texture))
        var unfocusedMax = 0
        for y in 0..<ch {
            for x in 0..<cw {
                unfocusedMax = max(unfocusedMax, Int(unfocusedPix.bgra(x: x, y: y).r))
            }
        }
        XCTAssertGreaterThan(unfocusedMax, 180)

        info.cursor_shape = CursorShapeCode.beam
        renderer.snapshot.applyTestFrame(info: info, cells: ligatureCells)
        XCTAssertTrue(renderer.draw(layer: layer, params: makeParams(shaper: shaper, vw: vw, vh: vh, focused: true)))
        let beamPix = readTexture(try XCTUnwrap(layer.lastDrawable?.texture))
        var centerMax = 0
        for y in 0..<ch {
            for x in (cw / 2)..<cw {
                centerMax = max(centerMax, Int(beamPix.bgra(x: x, y: y).r))
            }
        }
        XCTAssertGreaterThan(centerMax, 180)

        // 5. Color emoji glyph (QuadKind.colorGlyph) is NOT overwritten with black cursorTextColor.
        info.cursor_shape = CursorShapeCode.block
        info.cursor_color = 0x102030
        info.cursor_text_color = 0x000000
        let emojiCells = [
            makeCell(ch: 0x1F600, fg: 0xFFFFFF, bg: 0x000000), // 😀 color glyph
            makeCell(ch: 0x20, fg: 0xFFFFFF, bg: 0x000000),
            makeCell(ch: 0x20, fg: 0xFFFFFF, bg: 0x000000),
            makeCell(ch: 0x20, fg: 0xFFFFFF, bg: 0x000000),
        ]
        renderer.snapshot.applyTestFrame(info: info, cells: emojiCells)
        XCTAssertTrue(renderer.draw(layer: layer, params: makeParams(shaper: shaper, vw: vw, vh: vh)))
        let emojiPix = readTexture(try XCTUnwrap(layer.lastDrawable?.texture))
        var maxYellowRed = 0
        for y in 0..<ch {
            for x in 0..<cw {
                maxYellowRed = max(maxYellowRed, Int(emojiPix.bgra(x: x, y: y).r))
            }
        }
        XCTAssertGreaterThan(maxYellowRed, 150, "colorGlyph must preserve color channels instead of inverting to black")
    }

    func testBandScrollBlockCursorClampsInsideBandScissor() throws {
        let ctx = try requireMetal()
        let shaper = try makeShaper(device: ctx.device)
        let renderer = TerminalRenderer()
        let layer = PolishMetalLayer()
        layer.device = ctx.device
        let cw = shaper.cellWidth
        let ch = shaper.cellHeight
        let cols = 4
        let rows = 4
        let vw = cols * cw
        let vh = rows * ch
        layer.drawableSize = CGSize(width: vw, height: vh)

        // Clamp helper never leaves band bounds.
        let bandScissor = TerminalRenderer.bandScissorRect(
            viewportWidth: vw, viewportHeight: vh,
            drawableWidth: vw, drawableHeight: vh,
            padX: 0, padY: 0, cellWidth: cw, cellHeight: ch,
            leftCol: 0, rightCol: 4, topRow: 1, bottomRow: 3
        )
        let clamped = TerminalRenderer.clampCursorRect(
            SIMD4<Float>(0, Float(ch) - 4, Float(cw), Float(ch)), to: bandScissor
        )
        XCTAssertEqual(clamped, SIMD4<Float>(0, Float(ch), Float(cw), Float(ch - 4)))
        XCTAssertEqual(
            TerminalRenderer.clampCursorRect(SIMD4<Float>(0, Float(3 * ch), Float(cw), Float(ch)), to: bandScissor),
            .zero
        )

        // Cursor is at row 1, col 0 inside the scroll band (rows 1..<3), shifted up by -ch/2
        // so its top half reaches row 0 outside the band; row 0's 'X' must remain bright.
        var info = thurm_grid_info()
        info.cols = UInt16(cols)
        info.rows = UInt16(rows)
        info.cursor_col = 0
        info.cursor_row = 1
        info.cursor_shape = CursorShapeCode.block
        info.modes = TermMode.showCursor
        info.foreground = 0xFFFFFF
        info.background = 0x000000
        info.cursor_color = 0xFFFFFF
        info.cursor_text_color = 0x000000

        var cells = (0..<(cols * rows)).map { _ in makeCell(ch: 0x20, fg: 0xFFFFFF, bg: 0x000000) }
        cells[0] = makeCell(ch: 0x4D, fg: 0xFFFFFF, bg: 0x000000) // 'M' in row 0, col 0 (outside band)
        cells[cols] = makeCell(ch: 0x4D, fg: 0xFFFFFF, bg: 0x000000) // 'M' in row 1, col 0 (inside band)
        renderer.snapshot.applyTestFrame(info: info, cells: cells)

        let band = BandScrollParams(topRow: 1, bottomRow: 3,
                                    leftCol: 0, rightCol: 4,
                                    offsetY: Float(-ch / 2), edgeRows: [])
        XCTAssertTrue(renderer.draw(layer: layer, params: makeParams(shaper: shaper, vw: vw, vh: vh,
                                                                     bandScroll: band)))
        let pix = readTexture(try XCTUnwrap(layer.lastDrawable?.texture))
        var row0Min = 255
        var row0Max = 0
        for y in 0..<ch {
            for x in 0..<cw {
                let r = Int(pix.bgra(x: x, y: y).r)
                row0Min = min(row0Min, r)
                row0Max = max(row0Max, r)
            }
        }
        // Outside the band scissor, row 0 has black background (so pixel near glyph edge is < 240
        // and white glyph strokes stay bright, not solid white cursor box!).
        let topCorner = pix.bgra(x: 0, y: ch - 1)
        XCTAssertLessThan(topCorner.r, 40, "cursor background must not leak into row 0 above band")
        XCTAssertGreaterThan(row0Max, 180, "non-band glyph above cursor band must stay white")
        _ = row0Min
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
        info.selection_bg = 0xFF00FF

        let cells = [
            makeCell(bg: 0xE03030, flags: CellFlag.selected),
            makeCell(bg: 0x30E030, flags: 0),
            makeCell(bg: 0x3030E0, flags: 0),
            makeCell(bg: 0xE0E030, flags: 0),
        ]

        info.modes = 0
        renderer.snapshot.applyTestFrame(info: info, cells: cells)
        XCTAssertTrue(renderer.draw(layer: layer, params: makeParams(shaper: shaper, vw: vw, vh: vh,
                                                                     padX: padX, padY: padY, paddingExtend: .automatic)))
        var pix = readTexture(try XCTUnwrap(layer.lastDrawable?.texture))
        XCTAssertEqual(pix.bgra(x: 4, y: 4).r, 0x10)

        info.modes = TermMode.altScreen
        renderer.snapshot.applyTestFrame(info: info, cells: cells)
        XCTAssertTrue(renderer.draw(layer: layer, params: makeParams(shaper: shaper, vw: vw, vh: vh,
                                                                     padX: padX, padY: padY, paddingExtend: .automatic)))
        pix = readTexture(try XCTUnwrap(layer.lastDrawable?.texture))
        let tl = pix.bgra(x: 4, y: 4)
        XCTAssertEqual(tl.r, 0xE0, "top-left corner must extend content bg, not selection_bg")
        XCTAssertEqual(tl.g, 0x30)
        XCTAssertEqual(tl.b, 0x30)
        XCTAssertEqual(pix.bgra(x: vw - 4, y: 4).g, 0xE0)
        XCTAssertEqual(pix.bgra(x: 4, y: vh - 4).b, 0xE0)
        XCTAssertEqual(pix.bgra(x: vw - 4, y: vh - 4).r, 0xE0)
        XCTAssertEqual(pix.bgra(x: vw - 4, y: vh - 4).g, 0xE0)

        XCTAssertTrue(renderer.draw(layer: layer, params: makeParams(shaper: shaper, vw: vw, vh: vh,
                                                                     padX: padX, padY: padY, paddingExtend: .off)))
        pix = readTexture(try XCTUnwrap(layer.lastDrawable?.texture))
        XCTAssertEqual(pix.bgra(x: 4, y: 4).r, 0x10)
    }

    func testPaddingExtendDominantBackgroundStyle() throws {
        let ctx = try requireMetal()
        let shaper = try makeShaper(device: ctx.device)
        let renderer = TerminalRenderer()
        let layer = PolishMetalLayer()
        layer.device = ctx.device

        let padX = 16
        let padY = 24
        let cols = 10
        let rows = 6
        let cw = shaper.cellWidth
        let ch = shaper.cellHeight
        let vw = padX * 2 + cols * cw
        let vh = padY * 2 + rows * ch
        layer.drawableSize = CGSize(width: vw, height: vh)

        var info = thurm_grid_info()
        info.cols = UInt16(cols)
        info.rows = UInt16(rows)
        info.foreground = 0xFFFFFF
        info.background = 0x1E1E2E
        info.selection_bg = 0xFF00FF
        info.modes = TermMode.altScreen

        // 1. Default-bg editor with cursorline on row 0 and colored statusline on bottom row:
        // outer padding stays info.background (no extrusion).
        var cells = [thurm_cell](repeating: makeCell(bg: 0x1E1E2E, flags: CellFlag.defaultBackground), count: cols * rows)
        for c in 2..<cols { cells[c] = makeCell(bg: 0x45475A, flags: 0) }
        for c in 0..<cols { cells[(rows - 1) * cols + c] = makeCell(bg: c < 3 ? 0xA6E3A1 : 0x585B70, flags: 0) }
        renderer.snapshot.applyTestFrame(info: info, cells: cells)

        var params = makeParams(shaper: shaper, vw: vw, vh: vh, padX: padX, padY: padY, paddingExtend: .automatic)
        params.paddingExtendStyle = .dominantBackground
        XCTAssertTrue(renderer.draw(layer: layer, params: params))
        var pix = readTexture(try XCTUnwrap(layer.lastDrawable?.texture))
        XCTAssertEqual(pix.bgra(x: vw / 2, y: 4).r, 0x1E)
        XCTAssertEqual(pix.bgra(x: padX + 4, y: vh - 4).r, 0x1E)

        // 2. Dominant custom theme bg (>50%) fills all 4 padding edges cleanly without extruding
        // row 0 cursorline or bottom statusline.
        var gruvbox = [thurm_cell](repeating: makeCell(bg: 0x282828, flags: 0), count: cols * rows)
        for c in 2..<cols { gruvbox[c] = makeCell(bg: 0x45475A, flags: 0) }
        for c in 0..<cols { gruvbox[(rows - 1) * cols + c] = makeCell(bg: 0xA6E3A1, flags: 0) }
        info.generation &+= 1
        info.dirty_rows = UInt64.max
        renderer.snapshot.applyTestFrame(info: info, cells: gruvbox)
        XCTAssertTrue(renderer.draw(layer: layer, params: params))
        pix = readTexture(try XCTUnwrap(layer.lastDrawable?.texture))
        XCTAssertEqual(pix.bgra(x: vw / 2, y: 4).r, 0x28)
        XCTAssertEqual(pix.bgra(x: padX + 4, y: vh - 4).r, 0x28)
        XCTAssertEqual(pix.bgra(x: 4, y: vh / 2).r, 0x28)
        XCTAssertEqual(pix.bgra(x: vw - 4, y: vh / 2).r, 0x28)

        // Cursor-only redraw on the same snapshot must reuse the cached majority color.
        let computeCountAfterGruvbox = renderer.dominantBgComputeCountForTesting
        var blinked = params
        blinked.cursorOn = !params.cursorOn
        XCTAssertTrue(renderer.draw(layer: layer, params: blinked))
        XCTAssertEqual(renderer.dominantBgComputeCountForTesting, computeCountAfterGruvbox)

        // 3. Exact 50/50 split (no strict majority) falls back to info.background.
        var split = [thurm_cell](repeating: makeCell(bg: 0x282828, flags: 0), count: cols * rows)
        for r in (rows / 2)..<rows {
            for c in 0..<cols { split[r * cols + c] = makeCell(bg: 0x404060, flags: 0) }
        }
        info.generation &+= 1
        info.dirty_rows = UInt64.max
        renderer.snapshot.applyTestFrame(info: info, cells: split)
        XCTAssertTrue(renderer.draw(layer: layer, params: params))
        pix = readTexture(try XCTUnwrap(layer.lastDrawable?.texture))
        XCTAssertEqual(pix.bgra(x: vw / 2, y: 4).r, 0x1E)
        XCTAssertEqual(pix.bgra(x: vw / 2, y: vh - 4).r, 0x1E)

        // 4. Clipped viewport excludes offscreen rows/columns from the majority vote.
        var clippedCells = [thurm_cell](repeating: makeCell(bg: 0x1E1E2E, flags: CellFlag.defaultBackground), count: cols * rows)
        for r in 2..<rows {
            for c in 0..<cols {
                clippedCells[r * cols + c] = makeCell(bg: 0x28A028, flags: 0)
            }
        }
        info.generation &+= 1
        info.dirty_rows = UInt64.max
        renderer.snapshot.applyTestFrame(info: info, cells: clippedCells)
        let clippedVH = padY + 2 * ch
        layer.drawableSize = CGSize(width: vw, height: clippedVH)
        var clippedParams = makeParams(shaper: shaper, vw: vw, vh: clippedVH, padX: padX, padY: padY, paddingExtend: .automatic)
        clippedParams.paddingExtendStyle = .dominantBackground
        XCTAssertTrue(renderer.draw(layer: layer, params: clippedParams))
        pix = readTexture(try XCTUnwrap(layer.lastDrawable?.texture))
        XCTAssertEqual(pix.bgra(x: 4, y: padY + ch / 2).r, 0x1E, "Clipped offscreen rows must not swing side padding color")
        XCTAssertEqual(pix.bgra(x: 4, y: padY + ch / 2).g, 0x1E)
        XCTAssertEqual(pix.bgra(x: 4, y: padY + ch / 2).b, 0x2E)

        // 4b. Clipped columns also excluded from the majority vote.
        var clippedColsCells = [thurm_cell](repeating: makeCell(bg: 0x1E1E2E, flags: CellFlag.defaultBackground), count: cols * rows)
        for r in 0..<rows {
            for c in 3..<cols {
                clippedColsCells[r * cols + c] = makeCell(bg: 0x28A028, flags: 0)
            }
        }
        info.generation &+= 1
        info.dirty_rows = UInt64.max
        renderer.snapshot.applyTestFrame(info: info, cells: clippedColsCells)
        let clippedVW = padX + 3 * cw
        layer.drawableSize = CGSize(width: clippedVW, height: vh)
        var clippedColParams = makeParams(shaper: shaper, vw: clippedVW, vh: vh, padX: padX, padY: padY, paddingExtend: .automatic)
        clippedColParams.paddingExtendStyle = .dominantBackground
        XCTAssertTrue(renderer.draw(layer: layer, params: clippedColParams))
        pix = readTexture(try XCTUnwrap(layer.lastDrawable?.texture))
        XCTAssertEqual(pix.bgra(x: 4, y: padY + ch / 2).r, 0x1E, "Clipped offscreen columns must not swing side padding color")

        // 5. Zero-padding viewport covering the full grid skips voting entirely.
        let exactW = cols * cw
        let exactH = rows * ch
        layer.drawableSize = CGSize(width: exactW, height: exactH)
        var zeroPadParams = makeParams(shaper: shaper, vw: exactW, vh: exactH, padX: 0, padY: 0, paddingExtend: .automatic)
        zeroPadParams.paddingExtendStyle = .dominantBackground
        let computeCountBeforeZeroPad = renderer.dominantBgComputeCountForTesting
        XCTAssertTrue(renderer.draw(layer: layer, params: zeroPadParams))
        XCTAssertEqual(renderer.dominantBgComputeCountForTesting, computeCountBeforeZeroPad)
    }

    // MARK: - 4. Rounded Selection Corners, Concave Fillets & Fractional Scroll

    func testSelectionCornerRadiusClamping() {
        XCTAssertEqual(TerminalRenderer.clampedSelectionCornerRadius(6, cellWidth: 16, cellHeight: 32), 6)
        XCTAssertEqual(TerminalRenderer.clampedSelectionCornerRadius(20, cellWidth: 16, cellHeight: 32), 8)
        XCTAssertEqual(TerminalRenderer.clampedSelectionCornerRadius(-4, cellWidth: 16, cellHeight: 32), 0)
        XCTAssertEqual(TerminalRenderer.clampedSelectionCornerRadius(.nan, cellWidth: 16, cellHeight: 32), 0)
    }

    func testSelectionQuadsConvexConcaveFilletAndOuterEdgeMasks() {
        let color = SIMD4<Float>(0.2, 0.4, 0.8, 1)
        let r: Float = 6
        let ch: Float = 20

        // Multi-line wrapped selection:
        // Row 0: [40, 100]
        // Row 1: [0, 100] -> splits into [0, 34] (top open), [34, 56] (interior), [56, 100] (bot open)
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
        XCTAssertEqual(rects.count, 5)
        XCTAssertEqual(rects[0].rect, SIMD4<Float>(40, 0, 60, ch))
        XCTAssertEqual(rects[0].uv, SIMD4<Float>(r, r, 0, 0))
        // Row 1 split sub-spans:
        XCTAssertEqual(rects[1].rect, SIMD4<Float>(0, ch, 34, ch))
        XCTAssertEqual(rects[1].uv, SIMD4<Float>(r, 0, 0, 0))
        XCTAssertEqual(rects[1].pad0 & 15, 1 | 4, "row 1 left wing has left+top outer edges")
        XCTAssertEqual(rects[2].rect, SIMD4<Float>(34, ch, 22, ch))
        XCTAssertEqual(rects[2].pad0 & 15, 0, "row 1 middle bridge has zero outer horizontal edges")
        XCTAssertEqual(rects[3].rect, SIMD4<Float>(56, ch, 44, ch))
        XCTAssertEqual(rects[3].uv, SIMD4<Float>(0, 0, r, 0))
        XCTAssertEqual(rects[3].pad0 & 15, 2 | 8, "row 1 right wing has right+bottom outer edges")
        XCTAssertEqual(rects[4].rect, SIMD4<Float>(0, 2 * ch, 50, ch))
        XCTAssertEqual(rects[4].uv, SIMD4<Float>(0, 0, r, r))

        // Concave fillets: Row 0 bottom-left and Row 2 top-right.
        XCTAssertEqual(fillets.count, 2)
        XCTAssertEqual(fillets[0].rect, SIMD4<Float>(34, 14, r, r))
        XCTAssertEqual(fillets[0].uv, SIMD4<Float>(r, 0, 0, 0))
        XCTAssertEqual(fillets[1].rect, SIMD4<Float>(50, 40, r, r))
        XCTAssertEqual(fillets[1].uv, SIMD4<Float>(r, r, r, 0))
        XCTAssertEqual(wrapped.bounds, SIMD4<Float>(0, 0, 100, 60))

        // Rectangular block selection: no splits, no concave fillets, only outer perimeter bits.
        let block = TerminalRenderer.selectionQuads(
            spansPerRow: [[(20, 60)], [(20, 60)], [(20, 60)]],
            rowY: { Float($0) * ch },
            cellHeight: ch,
            radius: r,
            color: color
        )
        let blockRects = block.quads.filter { $0.kind == QuadKind.roundedRect }
        XCTAssertEqual(blockRects.count, 3)
        XCTAssertEqual(block.quads.filter { $0.kind == QuadKind.concaveCorner }.count, 0)
        XCTAssertEqual(blockRects[0].uv, SIMD4<Float>(r, r, 0, 0))
        XCTAssertEqual(blockRects[0].pad0 & 15, 1 | 2 | 4)
        XCTAssertEqual(blockRects[1].uv, SIMD4<Float>(0, 0, 0, 0))
        XCTAssertEqual(blockRects[1].pad0 & 15, 1 | 2)
        XCTAssertEqual(blockRects[2].uv, SIMD4<Float>(0, 0, r, r))
        XCTAssertEqual(blockRects[2].pad0 & 15, 1 | 2 | 8)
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

        var cells: [thurm_cell] = []
        for r in 0..<rows {
            for c in 0..<cols {
                let sel = (r == 0 && c >= 2) || r == 1
                cells.append(makeCell(fg: 0xFFFFFF, bg: 0x000000,
                                      flags: CellFlag.defaultBackground | (sel ? CellFlag.selected : 0)))
            }
        }
        renderer.snapshot.applyTestFrame(info: info, cells: cells)

        XCTAssertTrue(renderer.draw(layer: layer, params: makeParams(shaper: shaper, vw: vw, vh: vh,
                                                                     selectionCornerRadius: 8)))
        let pix = readTexture(try XCTUnwrap(layer.lastDrawable?.texture))

        XCTAssertLessThan(pix.bgra(x: 2 * cw, y: 0).b, 64, "convex corner pixel should be rounded off")
        let interior = pix.bgra(x: 3 * cw, y: ch / 2)
        XCTAssertEqual(interior.b, 0xFF)
        XCTAssertEqual(interior.g, 0x80)
        XCTAssertGreaterThan(pix.bgra(x: 2 * cw - 1, y: ch - 1).b, 200, "concave fillet elbow must be filled")
        XCTAssertLessThan(pix.bgra(x: max(0, 2 * cw - 8), y: max(0, ch - 8)).b, 64)
    }

    func testFractionalScrollYAndPeekCellsSelectionHasNoSeam() throws {
        let ctx = try requireMetal()
        let shaper = try makeShaper(device: ctx.device)
        let renderer = TerminalRenderer()
        let layer = PolishMetalLayer()
        layer.device = ctx.device
        let cw = shaper.cellWidth
        let ch = shaper.cellHeight
        let cols = 4
        let rows = 3
        let padY = 6
        let vw = cw * cols
        let vh = padY * 2 + ch * rows
        layer.drawableSize = CGSize(width: vw, height: vh)

        var info = thurm_grid_info()
        info.cols = UInt16(cols)
        info.rows = UInt16(rows)
        info.foreground = 0xFFFFFF
        info.background = 0x000000
        info.selection_bg = 0x2080FF
        info.selection_fg = 0xFFFFFF

        let peekCells = (0..<cols).map { _ in
            makeCell(fg: 0xFFFFFF, bg: 0x000000, flags: CellFlag.defaultBackground | CellFlag.selected)
        }
        let cells = (0..<(cols * rows)).map { _ in
            makeCell(fg: 0xFFFFFF, bg: 0x000000, flags: CellFlag.defaultBackground | CellFlag.selected)
        }
        renderer.snapshot.applyTestFrame(info: info, cells: cells, peekCells: peekCells)

        // Smooth fractional scrollY = 4.35: peekCells slide down into top clip [padY, padY + 4],
        // and joined interior boundary between row 0 and row 1 must have zero dark/AA seam.
        XCTAssertTrue(renderer.draw(layer: layer, params: makeParams(shaper: shaper, vw: vw, vh: vh,
                                                                     padX: 0, padY: padY,
                                                                     scrollY: 4.35,
                                                                     selectionCornerRadius: 6)))
        let pix = readTexture(try XCTUnwrap(layer.lastDrawable?.texture))
        let peekPx = pix.bgra(x: cw * 2, y: padY + 1)
        XCTAssertGreaterThan(peekPx.b, 240, "peekCells selection must render inside top clip")

        let boundaryY = padY + ch + 4
        for y in (boundaryY - 2)...(boundaryY + 2) {
            let p = pix.bgra(x: cw * 2, y: y)
            XCTAssertEqual(p.b, 0xFF, "fractional scroll boundary y=\(y) must not bleed dark seam")
            XCTAssertEqual(p.g, 0x80)
        }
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

    func testCopyPulseFlankDeepeningAndMultiLineRimWithoutInteriorStripe() throws {
        let ctx = try requireMetal()
        let shaper = try makeShaper(device: ctx.device)
        let renderer = TerminalRenderer()
        let layer = PolishMetalLayer()
        layer.device = ctx.device
        let cw = shaper.cellWidth
        let ch = shaper.cellHeight
        let cols = 12
        let rows = 2
        let vw = cw * cols
        let vh = ch * rows
        layer.drawableSize = CGSize(width: vw, height: vh)

        var info = thurm_grid_info()
        info.cols = UInt16(cols)
        info.rows = UInt16(rows)
        info.foreground = 0x111111
        info.background = 0xFFFFFF
        info.selection_bg = 0x8098B8
        info.selection_fg = 0x111111
        let cells = (0..<(cols * rows)).map { _ in
            makeCell(fg: 0x111111, bg: 0xFFFFFF, flags: CellFlag.defaultBackground | CellFlag.selected)
        }
        renderer.snapshot.applyTestFrame(info: info, cells: cells)

        XCTAssertTrue(renderer.draw(layer: layer, params: makeParams(shaper: shaper, vw: vw, vh: vh,
                                                                     selectionCornerRadius: 6,
                                                                     copyPulseProgress: 0.5,
                                                                     copyPulseIntensity: 1.0)))
        let pix = readTexture(try XCTUnwrap(layer.lastDrawable?.texture))

        // Outer top rim at the slanted pulse beam's top intersection (norm.x ~ 0.64) brightens
        // significantly above the pixel 5px below it, whereas the joined row 0 / row 1 seam at
        // y = ch shows no rim stripe spike relative to adjacent interior rows.
        let topBeamX = Int(Float(vw) * 0.64)
        let outerTopRim = pix.bgra(x: topBeamX, y: 0)
        let topInterior = pix.bgra(x: topBeamX, y: 5)
        XCTAssertGreaterThan(Int(outerTopRim.r), Int(topInterior.r) + 15,
                             "outer perimeter must have rim highlight")

        let midCenter = pix.bgra(x: vw / 2, y: ch / 2)
        XCTAssertGreaterThan(midCenter.r, 0xA0)
        let joinedAbove = pix.bgra(x: vw / 2, y: ch - 3)
        let joinedInterior = pix.bgra(x: vw / 2, y: ch)
        XCTAssertLessThan(abs(Int(joinedInterior.r) - Int(joinedAbove.r)), 15,
                          "joined interior row boundary must not show a horizontal rim stripe")

        // Flank deepening test on a very light fill (#D8E2F0).
        info.rows = 1
        info.selection_bg = 0xD8E2F0
        layer.drawableSize = CGSize(width: vw, height: ch)
        renderer.snapshot.applyTestFrame(info: info, cells: Array(cells.prefix(cols)))
        XCTAssertTrue(renderer.draw(layer: layer, params: makeParams(shaper: shaper, vw: vw, vh: ch,
                                                                     selectionCornerRadius: 0,
                                                                     copyPulseProgress: 0.5,
                                                                     copyPulseIntensity: 1.0)))
        let lightPix = readTexture(try XCTUnwrap(layer.lastDrawable?.texture))
        XCTAssertGreaterThan(lightPix.bgra(x: vw / 2, y: ch / 2).r, 0xE0)
        XCTAssertLessThan(lightPix.bgra(x: Int(Float(vw) * 0.28), y: ch / 2).r, 0xD6)
    }

    func testTransientPulseSpansRenderWithoutSelectedCellsAndCoalesceOverlaps() throws {
        // 1. Pure span-coalescing check: overlapping / duplicate spans on the same row must merge
        //    identically to the canonical non-overlapping spans (no duplicate quads or split artifacts).
        let merged = TerminalRenderer.selectionQuads(
            spansPerRow: [
                [(x0: 10, x1: 90), (x0: 10, x1: 90), (x0: 50, x1: 110)],
                [(x0: 10, x1: 60), (x0: 60, x1: 100)],
            ],
            rowY: { Float($0) * 20 },
            cellHeight: 20,
            radius: 4,
            color: SIMD4<Float>(0.5, 0.6, 0.7, 1)
        )
        let canonical = TerminalRenderer.selectionQuads(
            spansPerRow: [
                [(x0: 10, x1: 110)],
                [(x0: 10, x1: 100)],
            ],
            rowY: { Float($0) * 20 },
            cellHeight: 20,
            radius: 4,
            color: SIMD4<Float>(0.5, 0.6, 0.7, 1)
        )
        XCTAssertEqual(merged.quads.count, canonical.quads.count,
                       "overlapping and adjacent spans per row must coalesce without duplicate quads")
        XCTAssertEqual(merged.bounds, canonical.bounds)
        for (a, b) in zip(merged.quads, canonical.quads) {
            XCTAssertEqual(a.rect, b.rect)
            XCTAssertEqual(a.uv, b.uv)
            XCTAssertEqual(a.kind, b.kind)
            XCTAssertEqual(a.pad0, b.pad0)
        }

        // 2. Real Metal GPU check: transientPulseSpans must render selection/pulse pixels even when
        //    zero cells carry CellFlag.selected (e.g. after clearSelection() or Copy Mode yank).
        let ctx = try requireMetal()
        let shaper = try makeShaper(device: ctx.device)
        let renderer = TerminalRenderer()
        let layer = PolishMetalLayer()
        layer.device = ctx.device
        let cw = shaper.cellWidth
        let ch = shaper.cellHeight
        let cols = 12
        let rows = 2
        let vw = cw * cols
        let vh = ch * rows
        layer.drawableSize = CGSize(width: vw, height: vh)

        var info = thurm_grid_info()
        info.cols = UInt16(cols)
        info.rows = UInt16(rows)
        info.foreground = 0x111111
        info.background = 0xFFFFFF
        info.selection_bg = 0x8098B8
        info.selection_fg = 0x111111

        // Baseline: unselected cells with no transientPulseSpans -> pure white background.
        let unselectedCells = (0..<(cols * rows)).map { _ in
            makeCell(fg: 0x111111, bg: 0xFFFFFF, flags: CellFlag.defaultBackground)
        }
        renderer.snapshot.applyTestFrame(info: info, cells: unselectedCells)
        XCTAssertTrue(renderer.draw(layer: layer, params: makeParams(
            shaper: shaper, vw: vw, vh: vh,
            selectionCornerRadius: 6,
            copyPulseProgress: -1,
            copyPulseIntensity: 0
        )))
        let baselinePix = readTexture(try XCTUnwrap(layer.lastDrawable?.texture))
        let baseCenter = baselinePix.bgra(x: vw / 2, y: ch / 2)
        XCTAssertEqual(baseCenter.r, 0xFF)
        XCTAssertEqual(baseCenter.g, 0xFF)
        XCTAssertEqual(baseCenter.b, 0xFF)

        // With transientPulseSpans and ZERO selected cells -> pulse quad must render!
        let spans = [CopyPulseSpan(row: 0, startCol: 0, endCol: cols)]
        XCTAssertTrue(renderer.draw(layer: layer, params: makeParams(
            shaper: shaper, vw: vw, vh: vh,
            selectionCornerRadius: 6,
            copyPulseProgress: 0.5,
            copyPulseIntensity: 1.0,
            transientPulseSpans: spans
        )))
        let transientPix = readTexture(try XCTUnwrap(layer.lastDrawable?.texture))
        let transientCenter = transientPix.bgra(x: vw / 2, y: ch / 2)
        XCTAssertLessThan(transientCenter.r, 0xF0, "transient copy pulse must render selection/shimmer even when CellFlag.selected is cleared")

        // With BOTH CellFlag.selected AND identical transientPulseSpans -> rendered pixel must match
        // single-quad selection+pulse (no double-drawn darkening/alpha stacking).
        info.generation &+= 1
        info.dirty_rows = UInt64.max
        let selectedRow0Cells = (0..<(cols * rows)).map { idx in
            let row = idx / cols
            let flags = CellFlag.defaultBackground | (row == 0 ? CellFlag.selected : 0)
            return makeCell(fg: 0x111111, bg: 0xFFFFFF, flags: flags)
        }
        renderer.snapshot.applyTestFrame(info: info, cells: selectedRow0Cells)
        XCTAssertTrue(renderer.draw(layer: layer, params: makeParams(
            shaper: shaper, vw: vw, vh: vh,
            selectionCornerRadius: 6,
            copyPulseProgress: 0.5,
            copyPulseIntensity: 1.0,
            transientPulseSpans: []
        )))
        let selectedOnlyPix = readTexture(try XCTUnwrap(layer.lastDrawable?.texture))
        XCTAssertTrue(renderer.draw(layer: layer, params: makeParams(
            shaper: shaper, vw: vw, vh: vh,
            selectionCornerRadius: 6,
            copyPulseProgress: 0.5,
            copyPulseIntensity: 1.0,
            transientPulseSpans: spans
        )))
        let overlappedPix = readTexture(try XCTUnwrap(layer.lastDrawable?.texture))
        let p1 = overlappedPix.bgra(x: vw / 2, y: ch / 2)
        let p2 = selectedOnlyPix.bgra(x: vw / 2, y: ch / 2)
        XCTAssertEqual(p1.r, p2.r, "overlapping CellFlag.selected and transientPulseSpans must coalesce into a single quad")
        XCTAssertEqual(p1.g, p2.g)
        XCTAssertEqual(p1.b, p2.b)
        XCTAssertEqual(p1.a, p2.a)
    }

    func testLinearBlendingLightAndDarkPolarityAndP3Weights() throws {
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

        func sumRed(fg: UInt32, bg: UInt32, linear: Bool, p3: Bool = false) throws -> Int {
            var info = thurm_grid_info()
            info.cols = 2
            info.rows = 1
            info.foreground = fg
            info.background = bg
            let cells = [
                makeCell(ch: 0x41, fg: fg, bg: bg, flags: 0), // 'A'
                makeCell(ch: 0x20, fg: fg, bg: bg, flags: 0),
            ]
            renderer.snapshot.applyTestFrame(info: info, cells: cells)
            XCTAssertTrue(renderer.draw(layer: layer, params: makeParams(shaper: shaper, vw: vw, vh: vh,
                                                                         linearBlending: linear,
                                                                         displayP3: p3)))
            let pix = readTexture(try XCTUnwrap(layer.lastDrawable?.texture))
            var sum = 0
            for y in 0..<ch {
                for x in 0..<cw {
                    sum += Int(pix.bgra(x: x, y: y).r)
                }
            }
            return sum
        }

        // White-on-black: linear blending increases fractional coverage brightness.
        let wobOff = try sumRed(fg: 0xFFFFFF, bg: 0x000000, linear: false)
        let wobOn = try sumRed(fg: 0xFFFFFF, bg: 0x000000, linear: true)
        let wobP3 = try sumRed(fg: 0xFFFFFF, bg: 0x000000, linear: true, p3: true)
        XCTAssertGreaterThan(wobOn, wobOff)
        XCTAssertGreaterThan(wobP3, wobOff)

        // Dark-on-light (black text on white bg): linear blending lowers dark ink alpha, raising pixel brightness
        // and lowering effective dark-ink sum (cw*ch*255 - pixelSum).
        let totalWhite = cw * ch * 255
        let dowOffInk = totalWhite - (try sumRed(fg: 0x000000, bg: 0xFFFFFF, linear: false))
        let dowOnInk = totalWhite - (try sumRed(fg: 0x000000, bg: 0xFFFFFF, linear: true))
        XCTAssertLessThan(dowOnInk, dowOffInk, "dark-on-light linear blending must thin fractional dark edge ink")
    }

    func testTerminalViewCopyPulseLifecycleWithoutTouchingGeneralPasteboard() {
        let cfg = SessionManager.shared.config
        let view = TerminalView(pane: .local(1))
        let layer = PolishMetalLayer()
        layer.device = MetalContext.shared?.device
        layer.contentsScale = 2
        view.layer = layer
        view.frame = NSRect(x: 0, y: 0, width: 240, height: 120)
        view.metricsChanged()
        defer { view.detach() }

        // Empty / unselected grid or search-only cells: never pulses.
        view.accessibilitySnapshot.show(lines: ["hello"], cols: 10)
        view.triggerCopyPulse(at: 10.0)
        XCTAssertFalse(view.isCopyPulseActiveForTesting)

        var info = view.accessibilitySnapshot.info
        var cells = view.accessibilitySnapshot.cells
        cells[0].flags |= CellFlag.selected | CellFlag.searchMatch
        view.accessibilitySnapshot.applyTestFrame(info: info, cells: cells)
        view.triggerCopyPulse(at: 10.0)
        XCTAssertFalse(view.isCopyPulseActiveForTesting, "searchMatch cells do not count as selection")

        // Real selected cell with copyPulse = false: never pulses.
        cells[0].flags &= ~CellFlag.searchMatch
        view.accessibilitySnapshot.applyTestFrame(info: info, cells: cells)
        cfg.copyPulse = false
        view.triggerCopyPulse(at: 10.0)
        XCTAssertFalse(view.isCopyPulseActiveForTesting)

        // copyPulse = true: activates pulse, then renderNow cancels it when selection clears or config disables it.
        cfg.copyPulse = true
        view.triggerCopyPulse(at: 10.0)
        XCTAssertEqual(view.isCopyPulseActiveForTesting, !Motion.reduced)

        cfg.copyPulse = false
        view.renderNow()
        XCTAssertFalse(view.isCopyPulseActiveForTesting, "disabling copyPulse cancels active pulse during renderNow")

        cfg.copyPulse = true
        view.triggerCopyPulse(at: 10.0)
        XCTAssertEqual(view.isCopyPulseActiveForTesting, !Motion.reduced)
        info.dirty_rows = UInt64.max
        cells[0].flags &= ~CellFlag.selected
        view.accessibilitySnapshot.applyTestFrame(info: info, cells: cells)
        view.renderNow()
        XCTAssertFalse(view.isCopyPulseActiveForTesting, "clearing selection cancels active pulse during renderNow")
    }

    // MARK: - 6. AppConfig Decoding & Program Header Tinting

    func testAppConfigDecodesRendererPolishSettings() {
        let cfg = AppConfig()
        XCTAssertEqual(cfg.paddingExtend, .automatic)
        XCTAssertFalse(cfg.programHeaderColor)
        XCTAssertFalse(cfg.linearBlending)
        XCTAssertEqual(cfg.selectionCornerRadius, 3.0, accuracy: 0.001)
        XCTAssertTrue(cfg.copyPulse)

        cfg.apply(["config": [
            "window": [
                "padding_extend": "always",
                "program_header_color": true,
            ],
            "colors": [
                "linear_blending": true,
            ],
            "terminal": [
                "selection_corner_radius": 7.5,
                "copy_pulse": false,
            ],
        ]])
        XCTAssertEqual(cfg.paddingExtend, .always)
        XCTAssertTrue(cfg.programHeaderColor)
        XCTAssertTrue(cfg.linearBlending)
        XCTAssertEqual(cfg.selectionCornerRadius, 7.5, accuracy: 0.001)
        XCTAssertFalse(cfg.copyPulse)

        // Clamping + invalid enum preservation.
        cfg.apply(["config": [
            "window": ["padding_extend": "bogus"],
            "terminal": ["selection_corner_radius": 99.0],
        ]])
        XCTAssertEqual(cfg.paddingExtend, .always)
        XCTAssertEqual(cfg.selectionCornerRadius, 32.0, accuracy: 0.001)
    }

    func testProgramHeaderColorTintsSplitHeaderMatchesDimAndClearsOnAltScreenExit() throws {
        let ctx = try requireMetal()
        let shaper = try makeShaper(device: ctx.device)
        let cfg = SessionManager.shared.config
        cfg.paneHeaders = .always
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
        let cells = [
            makeCell(bg: 0x2A80C0, flags: 0),
            makeCell(bg: 0x2A80C0, flags: 0),
            makeCell(bg: 0x2A80C0, flags: 0),
            makeCell(bg: 0x2A80C0, flags: 0),
            makeCell(bg: 0x1E1E2E, flags: CellFlag.defaultBackground),
            makeCell(bg: 0x1E1E2E, flags: CellFlag.defaultBackground),
            makeCell(bg: 0x1E1E2E, flags: CellFlag.defaultBackground),
            makeCell(bg: 0x1E1E2E, flags: CellFlag.defaultBackground),
        ]
        viewA.accessibilitySnapshot.applyTestFrame(info: info, cells: cells)
        viewA.renderNow()

        let drawnHeader = try XCTUnwrap(viewA.programHeaderColorDrawn)
        XCTAssertEqual(drawnHeader.rgb, 0x2A80C0)

        let headerPoint = CGPoint(x: viewA.frame.midX, y: viewA.frame.minY - 10)
        let headerFills = content.subviews.first?.layer?.sublayers?.filter {
            !$0.isHidden && $0.frame.contains(headerPoint)
        } ?? []
        XCTAssertEqual(headerFills.count, 1)
        XCTAssertEqual(headerFills.first?.backgroundColor, drawnHeader.color.cgColor)

        // Dimmed topEdgeBackgroundColor matches actual Metal top padding pixel via coverPipeline.
        let renderer = viewA.renderer
        let dimLayer = PolishMetalLayer()
        dimLayer.device = ctx.device
        let dimVW = 120
        let dimVH = 80
        dimLayer.drawableSize = CGSize(width: dimVW, height: dimVH)
        let dimParams = makeParams(shaper: shaper, vw: dimVW, vh: dimVH, padX: 10, padY: 10,
                                   dim: 0.4, dimFill: 0.5, paddingExtend: .automatic)
        let dimmedEdge = try XCTUnwrap(renderer.topEdgeBackgroundColor(params: dimParams))
        XCTAssertEqual(dimmedEdge.color.w, 1.0, accuracy: 1e-4)
        XCTAssertTrue(renderer.draw(layer: dimLayer, params: dimParams))
        let dimPix = readTexture(try XCTUnwrap(dimLayer.lastDrawable?.texture)).bgra(x: 20, y: 4)
        XCTAssertEqual(Int(dimPix.r), Int((dimmedEdge.color.x * 255).rounded()), accuracy: 2)
        XCTAssertEqual(Int(dimPix.g), Int((dimmedEdge.color.y * 255).rounded()), accuracy: 2)
        XCTAssertEqual(Int(dimPix.b), Int((dimmedEdge.color.z * 255).rounded()), accuracy: 2)

        // Exiting alt-screen clears programHeaderColorDrawn under paddingExtend = .automatic.
        info.modes = 0
        info.dirty_rows = UInt64.max
        viewA.accessibilitySnapshot.applyTestFrame(info: info, cells: cells)
        viewA.renderNow()
        XCTAssertNil(viewA.programHeaderColorDrawn)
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
