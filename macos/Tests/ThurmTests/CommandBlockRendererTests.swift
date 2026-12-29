import AppKit
import Metal
import QuartzCore
import XCTest
@testable import Thurm
import CThurm

private final class BlockTestDrawable: NSObject, CAMetalDrawable {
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

private final class BlockTestMetalLayer: CAMetalLayer {
    var lastDrawable: BlockTestDrawable?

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
        let drawable = BlockTestDrawable(texture: texture, layer: self)
        lastDrawable = drawable
        return drawable
    }
}

@MainActor
final class CommandBlockRendererTests: XCTestCase {
    private var savedConfig: AppConfig?
    private var savedFontSettings: (@MainActor () -> (any FontSettings, CGFloat))?

    override func setUp() async throws {
        try await super.setUp()
        _ = NSApplication.shared
        savedConfig = SessionManager.shared.config
        let cfg = AppConfig()
        SessionManager.shared.config = cfg
        savedFontSettings = FontShaper.settings
        FontShaper.settings = { (cfg, 14) }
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
        return try XCTUnwrap(FontShaper(config: cfg, fontSize: 14, scale: 2, device: device))
    }

    private func makeCell(
        ch: UInt32 = 32,
        fg: UInt32 = 0xCDD6F4,
        bg: UInt32 = 0x1E1E2E,
        flags: UInt16 = CellFlag.defaultBackground
    ) -> thurm_cell {
        var c = thurm_cell()
        c.ch = ch
        c.fg = fg
        c.bg = bg
        c.ul = kNoColor
        c.flags = flags
        return c
    }

    private func makeParams(
        shaper: FontShaper,
        vw: Int,
        vh: Int,
        padX: Int = 16,
        padY: Int = 10,
        scrollY: Float = 0,
        terminalAnchorBottom: Bool = false,
        commandBlocks: [CommandBlockInfo] = [],
        hoveredBlockId: UInt64? = nil,
        commandBlocksGutter: CommandBlockGutterMode = .quiet,
        commandBlocksBadges: Bool = true
    ) -> RenderParams {
        RenderParams(
            pane: .local(1),
            shaper: shaper,
            padX: padX,
            padY: padY,
            viewportWidth: vw,
            viewportHeight: vh,
            focused: true,
            cursorOn: false,
            cursorThickness: 2,
            dim: 0,
            dimFill: 0.3,
            flash: 0,
            opacity: 1,
            themeBackground: 0x1E1E2E,
            themeForeground: 0xCDD6F4,
            hoverLink: 0,
            hoverSpan: nil,
            scrollY: scrollY,
            terminalAnchorBottom: terminalAnchorBottom,
            commandBlocks: commandBlocks,
            hoveredBlockId: hoveredBlockId,
            commandBlocksGutter: commandBlocksGutter,
            commandBlocksBadges: commandBlocksBadges
        )
    }

    // MARK: - Models & Duration Formatter

    func testCommandBlockModelsDecodeFromFFIJSON() throws {
        let blocksJSON = """
        [
          {
            "id": 7,
            "phase": "finished",
            "command": "cargo test --workspace",
            "exit_code": 1,
            "duration_ms": 1842,
            "folded": true,
            "total_output_lines": 42,
            "hidden_output_lines": 42,
            "prompt_abs_row": 10,
            "command_abs_row": 10,
            "output_abs_row": 11,
            "end_abs_row": 11,
            "viewport_prompt_row": -2,
            "viewport_end_row": 0
          },
          {
            "id": 8,
            "phase": "running",
            "command": "sleep 5",
            "exit_code": null,
            "duration_ms": 250,
            "folded": false,
            "total_output_lines": 0,
            "hidden_output_lines": 0,
            "prompt_abs_row": 12,
            "command_abs_row": 12,
            "output_abs_row": 13,
            "end_abs_row": 13,
            "viewport_prompt_row": 1,
            "viewport_end_row": 2
          }
        ]
        """
        let blocks = try JSONDecoder().decode([CommandBlockInfo].self, from: Data(blocksJSON.utf8))
        XCTAssertEqual(blocks.count, 2)
        XCTAssertEqual(blocks[0].id, 7)
        XCTAssertEqual(blocks[0].phase, .finished)
        XCTAssertEqual(blocks[0].command, "cargo test --workspace")
        XCTAssertEqual(blocks[0].exitCode, 1)
        XCTAssertEqual(blocks[0].durationMs, 1842)
        XCTAssertTrue(blocks[0].folded)
        XCTAssertEqual(blocks[0].totalOutputLines, 42)
        XCTAssertEqual(blocks[0].hiddenOutputLines, 42)
        XCTAssertEqual(blocks[0].viewportPromptRow, -2)
        XCTAssertEqual(blocks[0].viewportEndRow, 0)
        XCTAssertEqual(blocks[1].phase, .running)
        XCTAssertNil(blocks[1].exitCode)

        let ctxJSON = """
        {
          "id": 7,
          "command": "cargo test",
          "exit_code": 101,
          "duration_ms": 3400,
          "cwd": "/tmp/project",
          "output_tail": "error[E0308]: mismatched types",
          "truncated": true
        }
        """
        let ctx = try JSONDecoder().decode(CommandBlockFailureContext.self, from: Data(ctxJSON.utf8))
        XCTAssertEqual(ctx.id, 7)
        XCTAssertEqual(ctx.command, "cargo test")
        XCTAssertEqual(ctx.exitCode, 101)
        XCTAssertEqual(ctx.durationMs, 3400)
        XCTAssertEqual(ctx.cwd, "/tmp/project")
        XCTAssertEqual(ctx.outputTail, "error[E0308]: mismatched types")
        XCTAssertTrue(ctx.truncated)
    }

    func testDurationFormatterThresholdsAndLabels() {
        XCTAssertEqual(CommandBlockDurationFormatter.format(milliseconds: 0), "<10ms")
        XCTAssertEqual(CommandBlockDurationFormatter.format(milliseconds: 9), "<10ms")
        XCTAssertEqual(CommandBlockDurationFormatter.format(milliseconds: 42), "42ms")
        XCTAssertEqual(CommandBlockDurationFormatter.format(milliseconds: 999), "999ms")
        XCTAssertEqual(CommandBlockDurationFormatter.format(milliseconds: 1_840), "1.8s")
        XCTAssertEqual(CommandBlockDurationFormatter.format(milliseconds: 2_400), "2.4s")
        XCTAssertEqual(CommandBlockDurationFormatter.format(milliseconds: 59_999), "1m 00s")
        XCTAssertEqual(CommandBlockDurationFormatter.format(milliseconds: 74_000), "1m 14s")
        XCTAssertEqual(CommandBlockDurationFormatter.format(milliseconds: 3_720_000), "1h 02m")

        // Trivial (< 100ms) successful blocks stay uncluttered.
        XCTAssertNil(CommandBlockDurationFormatter.badgeText(phase: .finished, exitCode: 0, durationMs: 0))
        XCTAssertNil(CommandBlockDurationFormatter.badgeText(phase: .finished, exitCode: 0, durationMs: 99))
        XCTAssertNil(CommandBlockDurationFormatter.badgeText(phase: .finished, exitCode: nil, durationMs: 50))
        XCTAssertNil(CommandBlockDurationFormatter.badgeText(phase: .prompt, exitCode: 1, durationMs: 500))
        XCTAssertNil(CommandBlockDurationFormatter.badgeText(phase: .running, exitCode: nil, durationMs: 500))

        // >= 100ms success shows duration.
        XCTAssertEqual(
            CommandBlockDurationFormatter.badgeText(phase: .finished, exitCode: 0, durationMs: 100),
            "100ms"
        )
        XCTAssertEqual(
            CommandBlockDurationFormatter.badgeText(phase: .finished, exitCode: 0, durationMs: 1800),
            "1.8s"
        )

        // Failed blocks always surface exit status regardless of duration.
        XCTAssertEqual(
            CommandBlockDurationFormatter.badgeText(phase: .finished, exitCode: 127, durationMs: 5),
            "✗ 127"
        )
        XCTAssertEqual(
            CommandBlockDurationFormatter.badgeText(phase: .finished, exitCode: 1, durationMs: 1840),
            "✗ 1 · 1.8s"
        )
    }

    // MARK: - SGR 8 (CellFlag.hidden) rowText Blanking

    func testGridSnapshotRowTextBlanksHiddenCellsAndHiddenClusters() {
        let snapshot = GridSnapshot()
        var info = thurm_grid_info()
        info.cols = 10
        info.rows = 1
        info.foreground = 0xFFFFFF
        info.background = 0x000000

        // "hi SECRET!" where "SECRET" has CellFlag.hidden, including a grapheme cluster at col 4.
        let chars: [UInt32] = [0x68, 0x69, 0x20, 0x53, 0x45, 0x43, 0x52, 0x45, 0x54, 0x21]
        let cells: [thurm_cell] = chars.enumerated().map { idx, ch in
            let isSecret = idx >= 3 && idx <= 8
            let flags = CellFlag.defaultBackground | (isSecret ? CellFlag.hidden : 0)
            return makeCell(ch: ch, flags: flags)
        }
        snapshot.applyTestFrame(
            info: info,
            cells: cells,
            rowClusters: [[4: "🤫secret"]]
        )

        let (text, colMap) = snapshot.rowText(0)
        XCTAssertEqual(text, "hi       !")
        XCTAssertEqual(colMap, Array(0..<10))
        XCTAssertEqual(CommandBlockRenderLayout.occupiedEndColumn(snapshot: snapshot, row: 0), 10)

        // When hidden cells are at the end of the row, occupiedEndColumn stops at visible text.
        let trailingHidden: [thurm_cell] = chars.enumerated().map { idx, ch in
            let isHidden = idx >= 2
            let flags = CellFlag.defaultBackground | (isHidden ? CellFlag.hidden : 0)
            return makeCell(ch: ch, flags: flags)
        }
        snapshot.applyTestFrame(
            info: info,
            cells: trailingHidden,
            rowClusters: [[5: "hiddenCluster"]]
        )
        let (masked, _) = snapshot.rowText(0)
        XCTAssertEqual(masked, "hi        ")
        XCTAssertEqual(CommandBlockRenderLayout.occupiedEndColumn(snapshot: snapshot, row: 0), 2)
    }

    // MARK: - Pure Layout & Scissor Clamping

    func testGutterAndRightBadgeAvoidOverlappingPromptOrRPROMPT() {
        let gPadded = CommandBlockRenderLayout.gutterGeometry(padX: 18, cellWidth: 16, viewportWidth: 800)
        XCTAssertGreaterThan(gPadded.railWidth, 0)
        XCTAssertLessThanOrEqual(gPadded.railX + gPadded.railWidth, 18)

        let gTight = CommandBlockRenderLayout.gutterGeometry(padX: 0, cellWidth: 16, viewportWidth: 800)
        XCTAssertGreaterThan(gTight.railWidth, 0)
        XCTAssertEqual(gTight.railX, 0)

        // Plenty of room on 80-col line when prompt ends at col 12.
        let fits = CommandBlockRenderLayout.rightBadgePlacement(
            promptRow: 0,
            labelScalarCount: 4,
            occupiedEndCol: 12,
            cols: 80,
            rows: 24,
            padX: 16,
            padY: 10,
            cellWidth: 10,
            cellHeight: 20,
            scrollY: 0,
            anchorY: 0,
            viewportWidth: 832
        )
        XCTAssertNotNil(fits)
        if let fits {
            XCTAssertGreaterThanOrEqual(fits.rect.x, 16 + 12 * 10)
            XCTAssertLessThanOrEqual(fits.rect.x + fits.rect.z, 832)
        }

        // RPROMPT / long command occupying through col 76 must suppress the right badge rather than overlap.
        let blocked = CommandBlockRenderLayout.rightBadgePlacement(
            promptRow: 0,
            labelScalarCount: 10,
            occupiedEndCol: 76,
            cols: 80,
            rows: 24,
            padX: 16,
            padY: 10,
            cellWidth: 10,
            cellHeight: 20,
            scrollY: 0,
            anchorY: 0,
            viewportWidth: 832
        )
        XCTAssertNil(blocked)
    }

    func testScissorRectsRemainClampedToDrawableDimensions() {
        let rects = TerminalRenderer.scissorRects(
            viewportWidth: 600,
            viewportHeight: 400,
            drawableWidth: 500,
            drawableHeight: 350,
            padY: -20,
            scrollY: 8,
            gridHeight: 900
        )
        XCTAssertEqual(rects.full.x, 0)
        XCTAssertEqual(rects.full.y, 0)
        XCTAssertLessThanOrEqual(rects.full.x + rects.full.width, 500)
        XCTAssertLessThanOrEqual(rects.full.y + rects.full.height, 350)
        XCTAssertLessThanOrEqual(rects.clip.x + rects.clip.width, 500)
        XCTAssertLessThanOrEqual(rects.clip.y + rects.clip.height, 350)
    }

    // MARK: - Metal Renderer Integration

    func testRendererUpdatesBlockQuadsOutsideCachedRowsDirtySkipAndSuppressesInAltScreen() throws {
        let ctx = try requireMetal()
        let shaper = try makeShaper(device: ctx.device)
        let renderer = TerminalRenderer()
        let layer = BlockTestMetalLayer()
        layer.device = ctx.device

        let cols = 40
        let rows = 10
        let padX = 16
        let padY = 10
        let vw = padX * 2 + cols * shaper.cellWidth
        let vh = padY * 2 + rows * shaper.cellHeight
        layer.drawableSize = CGSize(width: vw, height: vh)

        var lines = Array(repeating: "", count: rows)
        lines[0] = "$ cargo test"
        lines[1] = "test result: ok"
        lines[2] = "$ "
        renderer.snapshot.show(lines: lines, cols: cols, fg: 0xCDD6F4, bg: 0x1E1E2E)

        // Frame 1: warm cachedRows with no command blocks.
        XCTAssertTrue(renderer.draw(layer: layer, params: makeParams(shaper: shaper, vw: vw, vh: vh, padX: padX, padY: padY)))
        XCTAssertTrue(renderer.commandBlockBackgroundQuadsForTesting.isEmpty)
        XCTAssertTrue(renderer.commandBlockGlyphQuadsForTesting.isEmpty)
        XCTAssertEqual(renderer.lastRebuiltRowCount, rows)

        // Frame 2: same snapshot (0 dirty rows), add finished failed block -> must rebuild 0 VT rows
        // yet emit gutter rail, indicator, and right-aligned duration/exit badge glyphs.
        let failedBlock = CommandBlockInfo(
            id: 1,
            phase: .finished,
            command: "cargo test",
            exitCode: 1,
            durationMs: 1840,
            folded: false,
            totalOutputLines: 1,
            hiddenOutputLines: 0,
            promptAbsRow: 0,
            commandAbsRow: 0,
            outputAbsRow: 1,
            endAbsRow: 1,
            viewportPromptRow: 0,
            viewportEndRow: 1
        )
        XCTAssertTrue(renderer.draw(layer: layer, params: makeParams(
            shaper: shaper, vw: vw, vh: vh, padX: padX, padY: padY,
            commandBlocks: [failedBlock]
        )))
        XCTAssertEqual(renderer.lastRebuiltRowCount, 0)
        XCTAssertFalse(renderer.commandBlockBackgroundQuadsForTesting.isEmpty)
        XCTAssertFalse(renderer.commandBlockGlyphQuadsForTesting.isEmpty)
        let unhoveredAlpha = renderer.commandBlockBackgroundQuadsForTesting.first?.color.w ?? 0

        // Frame 3: hover change without VT dirty rows updates alpha immediately.
        XCTAssertTrue(renderer.draw(layer: layer, params: makeParams(
            shaper: shaper, vw: vw, vh: vh, padX: padX, padY: padY,
            commandBlocks: [failedBlock], hoveredBlockId: 1
        )))
        XCTAssertEqual(renderer.lastRebuiltRowCount, 0)
        let hoveredAlpha = renderer.commandBlockBackgroundQuadsForTesting.first?.color.w ?? 0
        XCTAssertGreaterThan(hoveredAlpha, unhoveredAlpha)

        // Frame 4: folded summary strip & glyphs emit inside grid bounds.
        let foldedBlock = CommandBlockInfo(
            id: 1,
            phase: .finished,
            command: "cargo test",
            exitCode: 0,
            durationMs: 2400,
            folded: true,
            totalOutputLines: 12,
            hiddenOutputLines: 12,
            promptAbsRow: 0,
            commandAbsRow: 0,
            outputAbsRow: 1,
            endAbsRow: 1,
            viewportPromptRow: 0,
            viewportEndRow: 1
        )
        XCTAssertTrue(renderer.draw(layer: layer, params: makeParams(
            shaper: shaper, vw: vw, vh: vh, padX: padX, padY: padY,
            commandBlocks: [foldedBlock]
        )))
        let stripY = Float(padY) + Float(shaper.cellHeight) + 0.5
        XCTAssertTrue(renderer.commandBlockBackgroundQuadsForTesting.contains {
            abs($0.rect.x - Float(padX)) < 0.5 &&
            abs($0.rect.y - stripY) < 0.5 &&
            abs($0.rect.z - Float(cols * shaper.cellWidth)) < 0.5
        })
        XCTAssertFalse(renderer.commandBlockGlyphQuadsForTesting.isEmpty)

        // Frame 5: alt-screen suppresses all command block quads.
        var altInfo = renderer.snapshot.info
        altInfo.modes |= TermMode.altScreen
        renderer.snapshot.applyTestFrame(info: altInfo, cells: renderer.snapshot.cells)
        XCTAssertTrue(renderer.draw(layer: layer, params: makeParams(
            shaper: shaper, vw: vw, vh: vh, padX: padX, padY: padY,
            commandBlocks: [foldedBlock]
        )))
        XCTAssertTrue(renderer.commandBlockBackgroundQuadsForTesting.isEmpty)
        XCTAssertTrue(renderer.commandBlockGlyphQuadsForTesting.isEmpty)
    }

    func testCommandBlockQuadsHonorBottomAnchorOffset() throws {
        let ctx = try requireMetal()
        let shaper = try makeShaper(device: ctx.device)
        let renderer = TerminalRenderer()
        let layer = BlockTestMetalLayer()
        layer.device = ctx.device

        let cols = 40
        let rows = 8
        let padX = 16
        let padY = 10
        let vw = padX * 2 + cols * shaper.cellWidth
        let vh = padY * 2 + rows * shaper.cellHeight
        layer.drawableSize = CGSize(width: vw, height: vh)

        var lines = Array(repeating: "", count: rows)
        lines[0] = "$ echo hi"
        lines[1] = "hi"
        renderer.snapshot.show(lines: lines, cols: cols, fg: 0xCDD6F4, bg: 0x1E1E2E)

        let anchorPixels = renderer.anchorOffsetPixels(
            anchorBottom: true,
            scrollY: 0,
            cellHeight: shaper.cellHeight
        )
        XCTAssertGreaterThan(anchorPixels, 0)

        let block = CommandBlockInfo(
            id: 1,
            phase: .finished,
            command: "echo hi",
            exitCode: 1,
            durationMs: 500,
            folded: false,
            totalOutputLines: 1,
            hiddenOutputLines: 0,
            promptAbsRow: 0,
            commandAbsRow: 0,
            outputAbsRow: 1,
            endAbsRow: 1,
            viewportPromptRow: 0,
            viewportEndRow: 1
        )
        XCTAssertTrue(renderer.draw(layer: layer, params: makeParams(
            shaper: shaper, vw: vw, vh: vh, padX: padX, padY: padY,
            terminalAnchorBottom: true,
            commandBlocks: [block]
        )))

        let expectedMinY = Float(padY + anchorPixels)
        XCTAssertFalse(renderer.commandBlockBackgroundQuadsForTesting.isEmpty)
        for q in renderer.commandBlockBackgroundQuadsForTesting {
            XCTAssertGreaterThanOrEqual(q.rect.y, expectedMinY)
        }
    }

    func testShouldShowGutterModes() {
        let running = CommandBlockInfo(
            id: 1, phase: .running, command: "sleep 10",
            totalOutputLines: 0, viewportPromptRow: 0, viewportEndRow: 1
        )
        let slowSuccess = CommandBlockInfo(
            id: 2, phase: .finished, command: "cargo check",
            exitCode: 0, durationMs: 450, totalOutputLines: 1,
            viewportPromptRow: 2, viewportEndRow: 3
        )
        let multilineFast = CommandBlockInfo(
            id: 3, phase: .finished, command: "ls -la",
            exitCode: 0, durationMs: 12, totalOutputLines: 5,
            viewportPromptRow: 4, viewportEndRow: 9
        )
        let failed = CommandBlockInfo(
            id: 4, phase: .finished, command: "false",
            exitCode: 1, durationMs: 5, totalOutputLines: 1,
            viewportPromptRow: 10, viewportEndRow: 11
        )
        let folded = CommandBlockInfo(
            id: 5, phase: .finished, command: "seq 50",
            exitCode: 0, durationMs: 5, folded: true, totalOutputLines: 50, hiddenOutputLines: 50,
            viewportPromptRow: 12, viewportEndRow: 13
        )
        let trivial = CommandBlockInfo(
            id: 6, phase: .finished, command: "echo hi",
            exitCode: 0, durationMs: 5, totalOutputLines: 1,
            viewportPromptRow: 14, viewportEndRow: 15
        )

        // Default `.quiet`: only failed, folded, or hovered.
        XCTAssertFalse(CommandBlockRenderLayout.shouldShowGutter(block: running, hoveredBlockId: nil, mode: .quiet))
        XCTAssertFalse(CommandBlockRenderLayout.shouldShowGutter(block: slowSuccess, hoveredBlockId: nil, mode: .quiet))
        XCTAssertFalse(CommandBlockRenderLayout.shouldShowGutter(block: multilineFast, hoveredBlockId: nil, mode: .quiet))
        XCTAssertFalse(CommandBlockRenderLayout.shouldShowGutter(block: trivial, hoveredBlockId: nil, mode: .quiet))
        XCTAssertTrue(CommandBlockRenderLayout.shouldShowGutter(block: failed, hoveredBlockId: nil, mode: .quiet))
        XCTAssertTrue(CommandBlockRenderLayout.shouldShowGutter(block: folded, hoveredBlockId: nil, mode: .quiet))
        XCTAssertTrue(CommandBlockRenderLayout.shouldShowGutter(block: running, hoveredBlockId: 1, mode: .quiet))
        XCTAssertTrue(CommandBlockRenderLayout.shouldShowGutter(block: trivial, hoveredBlockId: 6, mode: .quiet))

        // `.always`: also running, slow (>= 100ms), and multi-line (>= 2 lines).
        XCTAssertTrue(CommandBlockRenderLayout.shouldShowGutter(block: running, hoveredBlockId: nil, mode: .always))
        XCTAssertTrue(CommandBlockRenderLayout.shouldShowGutter(block: slowSuccess, hoveredBlockId: nil, mode: .always))
        XCTAssertTrue(CommandBlockRenderLayout.shouldShowGutter(block: multilineFast, hoveredBlockId: nil, mode: .always))
        XCTAssertTrue(CommandBlockRenderLayout.shouldShowGutter(block: failed, hoveredBlockId: nil, mode: .always))
        XCTAssertTrue(CommandBlockRenderLayout.shouldShowGutter(block: folded, hoveredBlockId: nil, mode: .always))
        XCTAssertFalse(CommandBlockRenderLayout.shouldShowGutter(block: trivial, hoveredBlockId: nil, mode: .always))
        XCTAssertTrue(CommandBlockRenderLayout.shouldShowGutter(block: trivial, hoveredBlockId: 6, mode: .always))

        // `.off`: never emits gutter rails, even when failed, folded, or hovered.
        XCTAssertFalse(CommandBlockRenderLayout.shouldShowGutter(block: failed, hoveredBlockId: 4, mode: .off))
        XCTAssertFalse(CommandBlockRenderLayout.shouldShowGutter(block: folded, hoveredBlockId: 5, mode: .off))
        XCTAssertFalse(CommandBlockRenderLayout.shouldShowGutter(block: running, hoveredBlockId: 1, mode: .off))
    }

    func testRendererRemovesPromptBoxedDotRespectsGutterAndBadgeTogglesAndKeepsFoldStripInOffMode() throws {
        let ctx = try requireMetal()
        let shaper = try makeShaper(device: ctx.device)
        let renderer = TerminalRenderer()
        let layer = BlockTestMetalLayer()
        layer.device = ctx.device

        let cols = 40
        let rows = 8
        let padX = 16
        let padY = 10
        let vw = padX * 2 + cols * shaper.cellWidth
        let vh = padY * 2 + rows * shaper.cellHeight
        layer.drawableSize = CGSize(width: vw, height: vh)

        var lines = Array(repeating: "", count: rows)
        lines[0] = "$ cargo test"
        lines[1] = "failed"
        renderer.snapshot.show(lines: lines, cols: cols, fg: 0xCDD6F4, bg: 0x1E1E2E)

        let gutter = CommandBlockRenderLayout.gutterGeometry(
            padX: padX,
            cellWidth: Float(shaper.cellWidth),
            viewportWidth: vw
        )

        // 1. Failed block in `.quiet` mode: emits left rail (at railX), NO boxed dot between rail and padX, and emits right badge.
        let failed = CommandBlockInfo(
            id: 1, phase: .finished, command: "cargo test",
            exitCode: 1, durationMs: 1200, folded: false, totalOutputLines: 2, hiddenOutputLines: 0,
            promptAbsRow: 0, commandAbsRow: 0, outputAbsRow: 1, endAbsRow: 1,
            viewportPromptRow: 0, viewportEndRow: 1
        )
        XCTAssertTrue(renderer.draw(layer: layer, params: makeParams(
            shaper: shaper, vw: vw, vh: vh, padX: padX, padY: padY,
            commandBlocks: [failed], commandBlocksGutter: .quiet, commandBlocksBadges: true
        )))
        let gutterQuads = renderer.commandBlockBackgroundQuadsForTesting.filter { $0.rect.x < Float(padX) }
        XCTAssertEqual(gutterQuads.count, 1, "Expected only the single left rail quad, no boxed prompt dot")
        XCTAssertEqual(gutterQuads[0].rect.x, gutter.railX, accuracy: 0.01)
        XCTAssertEqual(gutterQuads[0].rect.z, gutter.railWidth, accuracy: 0.01)
        XCTAssertFalse(renderer.commandBlockGlyphQuadsForTesting.isEmpty, "Expected right-aligned badge glyphs")

        // 2. Normal running / slow success in `.quiet` mode: no gutter rail, right badge still renders when badges == true.
        let slowSuccess = CommandBlockInfo(
            id: 2, phase: .finished, command: "sleep 1",
            exitCode: 0, durationMs: 1000, folded: false, totalOutputLines: 3, hiddenOutputLines: 0,
            promptAbsRow: 0, commandAbsRow: 0, outputAbsRow: 1, endAbsRow: 2,
            viewportPromptRow: 0, viewportEndRow: 2
        )
        XCTAssertTrue(renderer.draw(layer: layer, params: makeParams(
            shaper: shaper, vw: vw, vh: vh, padX: padX, padY: padY,
            commandBlocks: [slowSuccess], commandBlocksGutter: .quiet, commandBlocksBadges: true
        )))
        XCTAssertTrue(renderer.commandBlockBackgroundQuadsForTesting.filter { $0.rect.x < Float(padX) }.isEmpty)
        XCTAssertFalse(renderer.commandBlockGlyphQuadsForTesting.isEmpty)

        // Same block in `.always` mode: emits left rail.
        XCTAssertTrue(renderer.draw(layer: layer, params: makeParams(
            shaper: shaper, vw: vw, vh: vh, padX: padX, padY: padY,
            commandBlocks: [slowSuccess], commandBlocksGutter: .always, commandBlocksBadges: true
        )))
        XCTAssertEqual(renderer.commandBlockBackgroundQuadsForTesting.filter { $0.rect.x < Float(padX) }.count, 1)

        // 3. `commandBlocksBadges = false` suppresses right-aligned badge quads & glyphs on finished blocks.
        XCTAssertTrue(renderer.draw(layer: layer, params: makeParams(
            shaper: shaper, vw: vw, vh: vh, padX: padX, padY: padY,
            commandBlocks: [failed], commandBlocksGutter: .quiet, commandBlocksBadges: false
        )))
        XCTAssertEqual(renderer.commandBlockBackgroundQuadsForTesting.filter { $0.rect.x < Float(padX) }.count, 1)
        XCTAssertTrue(renderer.commandBlockBackgroundQuadsForTesting.filter { $0.rect.x >= Float(padX) }.isEmpty)
        XCTAssertTrue(renderer.commandBlockGlyphQuadsForTesting.isEmpty)

        // 4. `commandBlocksGutter = .off` emits no gutter rails even on folded blocks, yet keeps folded summary strip + pill glyphs.
        let folded = CommandBlockInfo(
            id: 3, phase: .finished, command: "seq 20",
            exitCode: 0, durationMs: 500, folded: true, totalOutputLines: 20, hiddenOutputLines: 20,
            promptAbsRow: 0, commandAbsRow: 0, outputAbsRow: 1, endAbsRow: 1,
            viewportPromptRow: 0, viewportEndRow: 1
        )
        XCTAssertTrue(renderer.draw(layer: layer, params: makeParams(
            shaper: shaper, vw: vw, vh: vh, padX: padX, padY: padY,
            commandBlocks: [folded], commandBlocksGutter: .off, commandBlocksBadges: false
        )))
        XCTAssertTrue(renderer.commandBlockBackgroundQuadsForTesting.filter { $0.rect.x < Float(padX) }.isEmpty)
        let stripY = Float(padY) + Float(shaper.cellHeight) + 0.5
        XCTAssertTrue(renderer.commandBlockBackgroundQuadsForTesting.contains {
            abs($0.rect.x - Float(padX)) < 0.5 &&
            abs($0.rect.y - stripY) < 0.5 &&
            abs($0.rect.z - Float(cols * shaper.cellWidth)) < 0.5
        })
        XCTAssertFalse(renderer.commandBlockGlyphQuadsForTesting.isEmpty)
    }
}
