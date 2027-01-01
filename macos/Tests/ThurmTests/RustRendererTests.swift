import CoreText
import CryptoKit
import CThurm
import Metal
import QuartzCore
import XCTest
@testable import Thurm

#if os(macOS)
private typealias CaptureLayer = SchedulingTestMetalLayer
#else
private typealias CaptureLayer = SmoothReflowAndRendererPolishTests.OffscreenMetalLayer
#endif

struct ReferenceFont: FontSettings {
    var fontFamily = "Menlo"
    let fontFallback: [String] = []
    let fontFamilyBold: String? = nil
    let fontFamilyItalic: String? = nil
    let fontFamilyBoldItalic: String? = nil
    let lineHeight: CGFloat = 1
    let letterSpacing: CGFloat = 0
    var fontThicken = false
    let thickenStrength: CGFloat = 0.5
    let nerdFontSymbols = false
    let fontFeatures = ["+liga", "+calt"]
}

@MainActor
final class RustRendererTests: XCTestCase {
    private let rows = 24
    private var workload = ProcessInfo.processInfo.environment["DENSE"] ?? "0"
    private var cycle: Bool { workload == "2" }
    private var dense: Bool { workload == "1" || cycle }
    private var drawSeconds = 0.0

    private func record(_ data: Data, _ label: String) {
        print("FRAME", "rust", label, SHA256.hash(data: data))
    }

    private func renderer() -> TerminalRenderer {
        let pixels: [UInt8] = [255, 32, 64, 255, 32, 255, 64, 255,
                               64, 32, 255, 255, 255, 255, 32, 255]
        return TerminalRenderer(imageCache: ImageTextureCache(cap: 1 << 20),
            imageProvider: ImageProvider(serial: { _, _ in 1 }, withPixels: { _, _, body in
                pixels.withUnsafeBufferPointer { body(2, 2, $0.baseAddress) }
            }))
    }

    private func frame(cols: Int, tick: Int, full: Bool) -> (thurm_grid_info, [thurm_cell], [[Int: String]]) {
        let value = cycle ? tick % 3 : tick
        var info = thurm_grid_info()
        info.cols = UInt16(cols)
        info.rows = UInt16(rows)
        info.generation = UInt64(tick + 1)
        info.dirty_rows = full ? .max : 1 << (rows - 1)
        info.modes = TermMode.showCursor
        info.cursor_row = UInt16(rows - 1)
        info.cursor_col = 18
        info.cursor_color = 0xF5E0DC
        info.cursor_text_color = 0x1E1E2E
        info.foreground = 0xCDD6F4
        info.background = 0x1E1E2E
        info.selection_fg = info.background
        info.selection_bg = 0x89B4FA
        var blank = thurm_cell()
        blank.ch = 32
        blank.fg = info.foreground
        blank.bg = info.background
        blank.ul = kNoColor
        blank.flags = CellFlag.defaultBackground
        var cells = Array(repeating: blank, count: rows * cols)
        var clusters = Array(repeating: [Int: String](), count: rows)
        for row in 0..<rows {
            let line: String
            switch row {
            case 0: line = "╭── Thurm ──┬── build ──╮"
            case 1: line = "│ e\u{301} 中文 🦀 │ fi -> != │"
            case 2: line = "╰───────────┴───────────╯"
            case rows - 1: line = "$ progress: \(10000 + value)%"
            default: line = "  \(dense ? 10000 + value*24 + row : row)   fn update(frame: &Grid) -> Result<(), Error> { Ok(()) }"
            }
            var col = 0
            for character in line {
                let wide = "中文🦀".contains(character)
                guard col + (wide ? 2 : 1) <= cols else { break }
                let i = row * cols + col
                cells[i].ch = character.unicodeScalars.first!.value
                if character.unicodeScalars.count > 1 { clusters[row][col] = String(character) }
                if row == 4 && (6..<21).contains(col) { cells[i].flags |= CellFlag.selected }
                if wide {
                    cells[i].flags |= CellFlag.wide
                    cells[i + 1].flags |= CellFlag.wideSpacer
                }
                col += wide ? 2 : 1
            }
        }
        return (info, cells, clusters)
    }

    private enum Overlay: String, CaseIterable {
        case edges, dominant, echo, command
    }

    private func render(_ renderer: TerminalRenderer, layer: CaptureLayer, shaper: FontShaper,
                        cols: Int, tick: Int, full: Bool, scroll: Float = 0, effect: Int = 0, overlay: Overlay? = nil,
                        edit: ((inout thurm_grid_info, inout [thurm_cell], inout [[Int: String]]) -> Void)? = nil
    ) throws -> (MTLTexture, Double, Double) {
        let width = cols * shaper.cellWidth + 8
        let height = rows * shaper.cellHeight + 8
        layer.drawableSize = CGSize(width: width, height: height)
        var (info, cells, clusters) = frame(cols: cols, tick: tick, full: full)
        edit?(&info, &cells, &clusters)
        if effect != 0 {
            for col in 1..<30 { cells[6*cols + col].flags |= CellFlag.underline }
            for col in 1..<30 { cells[7*cols + col].flags |= CellFlag.undercurl }
            info.cursor_row = 5
            if effect == 4 { layer.drawableSize = CGSize(width:width-63,height:height-41) }
        }
        if overlay == .edges || overlay == .dominant {
            for i in cells.indices {
                let row = i / cols, col = i % cols
                if overlay == .dominant || col == 0 || col == cols - 1 || row == 0 || row == rows - 1 {
                    cells[i].flags &= ~CellFlag.defaultBackground
                    cells[i].bg = overlay == .dominant || col < cols / 2 ? 0x473151 : 0x175B67
                }
                if (5...7).contains(row) && (row...19).contains(col) { cells[i].flags |= CellFlag.selected }
            }
        }
        renderer.snapshot.applyTestFrame(info: info, cells: cells, rowClusters: clusters)
        var image = thurm_image_placement()
        image.image = 1
        image.placement = 1
        image.col = 30
        image.cols = 5
        image.rows = 3
        renderer.snapshot.setImages([image])
        var params = RenderParams(pane: .local(1), shaper: shaper, padX: 4, padY: 4,
            viewportWidth: width, viewportHeight: height, focused: true, cursorOn: true,
            cursorThickness: 2, dim: 0, dimFill: 0, flash: 0, opacity: 1,
            themeBackground: info.background, themeForeground: info.foreground,
            hoverLink: 0, hoverSpan: nil, scrollY: scroll)
        if effect != 0 {
            params.opacity = 0.62
            params.dim = 0.18
            params.flash = 0.22
            params.copyPulseProgress = 0.24
            params.copyPulseIntensity = 0.85
            if effect != 5 {
                params.bandScroll = BandScrollParams(topRow: 3, bottomRow: rows, leftCol: 1,
                                                     rightCol: cols, offsetY: 3)
            }
            if (2...5).contains(effect) {
                let pipeline = try XCTUnwrap(CursorShaderPipelineCache.shared?.pipeline(for:.preset(.comet)))
                params.cursorTrailPipeline = pipeline
                var u = CursorShaderUniforms()
                u.iResolution = SIMD3(Float(width + (effect == 3 ? 2 : 0)),Float(height),1)
                u.iCurrentCursor = SIMD4(300,180,14,24)
                u.iPreviousCursor = SIMD4(40,70,14,24)
                u.iCurrentCursorColor = SIMD4(1,0.6,0.3,1)
                u.iPreviousCursorColor = SIMD4(0.1,0.6,1,1)
                u.iTime = 0.08
                u.iTimeDelta = 0.016
                u.iFrame = 5
                params.cursorTrailUniforms = u
            }
        }
        if (6...13).contains(effect) {
            let fullWidth = effect >= 10
            let upward = effect.isMultiple(of: 2)
            let edge = BandScrollEdgeRow(row: upward ? 17 : 2, cells: Array(cells.prefix(cols)),
                                         clusters: clusters[0])
            params.bandScroll = BandScrollParams(topRow: 3, bottomRow: 17, leftCol: fullWidth ? 0 : 4,
                rightCol: fullWidth ? cols : cols - 5, offsetY: upward ? -7 : 7, edgeRows: [edge])
            params.cursorShapeOverride = UInt8((effect - 6) % 4)
            let x = Float(4 + shaper.cellWidth * (fullWidth ? 1 : 4)) - 2
            let y = Float(4 + shaper.cellHeight * 3) - 4
            params.cursorRectOverride = SIMD4(x, y, Float(shaper.cellWidth), Float(shaper.cellHeight))
            params.cursorTrailPipeline = nil
            params.cursorTrailUniforms = nil
        }
        switch overlay {
        case .edges, .dominant:
            params.paddingExtend = .always
            params.paddingExtendStyle = overlay == .edges ? .edgeCells : .dominantBackground
        case .echo:
            // Replace a combining cluster and the trailing half of a wide glyph.
            params.localEcho = LocalEchoOverlay(row: 1, cells: [
                LocalEchoCell(col: 2, scalar: 0, underlined: false),
                LocalEchoCell(col: 5, scalar: 88, underlined: true)
            ], cursorCol: 6)
        case .command:
            params.commandBlocks = [
                CommandBlockInfo(id: 1, phase: .finished, command: "build", exitCode: 1,
                                 durationMs: 1800, folded: true, totalOutputLines: 42,
                                 hiddenOutputLines: 41, viewportPromptRow: 2, viewportEndRow: 4)
            ]
            params.hoveredBlockId = 1
        case nil:
            break
        }
        var submitted: MTLCommandBuffer?
        params.onSubmit = { commands, _ in submitted = commands }
        let start = CACurrentMediaTime()
        let drawn = renderer.draw(layer: layer, params: params)
        drawSeconds = CACurrentMediaTime() - start
        guard drawn, let commands = submitted else { throw CaptureError.missingFrame }
        commands.waitUntilCompleted()
        let elapsed = CACurrentMediaTime() - start
        XCTAssertEqual(commands.status, .completed, "\(String(describing: commands.error))")
        let texture = try XCTUnwrap(layer.lastDrawable?.texture)
        return (texture, elapsed, commands.gpuEndTime - commands.gpuStartTime)
    }

    private enum CaptureError: Error { case missingFrame }

    private func read(_ texture: MTLTexture) -> Data {
        var data = Data(count: texture.width * texture.height * 4)
        data.withUnsafeMutableBytes {
            texture.getBytes($0.baseAddress!, bytesPerRow: texture.width * 4,
                             from: MTLRegionMake2D(0, 0, texture.width, texture.height), mipmapLevel: 0)
        }
        return data
    }

    private func makeLayer() throws -> CaptureLayer {
        try XCTSkipIf(MTLCreateSystemDefaultDevice() == nil, "Metal unavailable")
        let layer = CaptureLayer()
        layer.device = try XCTUnwrap(MetalContext.shared?.device)
        layer.presentsWithTransaction = true
        return layer
    }

    func testLayerPass() throws {
        let layer = try makeLayer()
        let device = try XCTUnwrap(layer.device)
        var baseline = Data()
        for effect in 1...4 {
            func capture() throws -> Data {
                let shaper = try XCTUnwrap(FontShaper(config:ReferenceFont(),fontSize:14,scale:1,device:device))
                XCTAssertNotNil(shaper.glyphs.rustRows)
                let (texture,_,_) = try render(renderer(),layer:layer,shaper:shaper,cols:80,tick:1,full:true,effect:effect)
                if effect == 4 { XCTAssertEqual(texture.width,80*shaper.cellWidth+8-63) }
                return read(texture)
            }
            let actual = try capture()
            record(actual, "effects-\(effect)")
            if effect == 1 { baseline = actual }
            if effect == 2 { XCTAssertNotEqual(actual,baseline,"Comet must change pixels") }
            if effect == 3 { XCTAssertEqual(actual,baseline,"Stale resolution must suppress trail") }
        }
    }

    func testReferenceFrames() throws {
        let layer = try makeLayer()
        let cached = renderer()
        let device = try XCTUnwrap(layer.device)
        let standard = try XCTUnwrap(FontShaper(config: ReferenceFont(), fontSize: 14, scale: 1, device: device))
        let retina = try XCTUnwrap(FontShaper(config: ReferenceFont(), fontSize: 14, scale: 2, device: device))
        for (tick, cols) in [80, 80, 61, 95, 80, 80].enumerated() {
            let shaper = tick < 4 ? standard : retina
            let scroll: Float = tick == 5 ? 2.5 : 0
            let (texture, _, _) = try render(cached, layer: layer, shaper: shaper,
                                             cols: cols, tick: tick, full: tick != 1, scroll: scroll)
            let actual = read(texture)
            let reference = try XCTUnwrap(FontShaper(config: ReferenceFont(), fontSize: 14,
                                                       scale: tick < 4 ? 1 : 2, device: device))
            XCTAssertNotNil(reference.glyphs.rustRows)
            let (fresh, _, _) = try render(renderer(), layer: layer, shaper: reference,
                                          cols: cols, tick: tick, full: true, scroll: scroll)
            XCTAssertEqual(actual, read(fresh), "Frame \(tick)")
            XCTAssertGreaterThan(Set(actual).count, 16)
            let imageOffset = ((4 + shaper.cellHeight / 2) * texture.width + 4 + 31 * shaper.cellWidth) * 4
            XCTAssertGreaterThan(actual[imageOffset + 2], actual[imageOffset + 1], "Red image quadrant")
            record(actual, "frame-\(tick)")
        }
    }

    func testCombiningClusterRendersLikePrecomposedAccent() throws {
        let layer = try makeLayer()
        let device = try XCTUnwrap(layer.device)
        let shaper = try XCTUnwrap(FontShaper(config: ReferenceFont(), fontSize: 14, scale: 1, device: device))
        let cols = 80
        func pixels(replacingClusterWith scalar: Unicode.Scalar?) throws -> Data {
            let (texture, _, _) = try render(renderer(), layer: layer, shaper: shaper,
                                              cols: cols, tick: 0, full: true) { _, cells, clusters in
                XCTAssertEqual(cells[cols + 2].ch, 0x65)
                XCTAssertEqual(clusters[1][2]?.unicodeScalars.map(\.value), [0x65, 0x301])
                if let scalar {
                    cells[cols + 2].ch = scalar.value
                    clusters[1][2] = nil
                }
            }
            return read(texture)
        }
        let decomposed = try pixels(replacingClusterWith: nil)
        XCTAssertEqual(decomposed, try pixels(replacingClusterWith: "é"))
        XCTAssertNotEqual(decomposed, try pixels(replacingClusterWith: "e"))
    }

    func testOverlayPixels() throws {
        let layer = try makeLayer()
        let device = try XCTUnwrap(layer.device)
        let shaper = try XCTUnwrap(FontShaper(config: ReferenceFont(), fontSize: 14, scale: 1, device: device))
        let cached = renderer()
        let (base, _, _) = try render(cached, layer: layer, shaper: shaper, cols: 80, tick: 0, full: true)
        let reference = read(base)
        for overlay in Overlay.allCases {
            let (texture, _, _) = try render(cached, layer: layer, shaper: shaper,
                                              cols: 80, tick: 0, full: true, overlay: overlay)
            let pixels = read(texture)
            XCTAssertNotEqual(pixels, reference)
            if overlay == .edges || overlay == .dominant {
                XCTAssertFalse(cached.paddingBackgroundRectsForTesting.isEmpty)
            }
            if overlay == .command {
                XCTAssertFalse(cached.commandBlockBackgroundQuadsForTesting.isEmpty)
            }
            record(pixels, overlay.rawValue)
        }
    }

    func testRecreateSurfaceAfterMissingDrawable() throws {
        let cached = renderer()
        let layer = try makeLayer()
        let device = try XCTUnwrap(layer.device)
        let shaper = try XCTUnwrap(FontShaper(config: ReferenceFont(), fontSize: 14, scale: 1, device: device))
        _ = try render(cached, layer: layer, shaper: shaper, cols: 80, tick: 0, full: true) { _, _, clusters in
            clusters[1][2] = nil
        }
        layer.device = nil
        // The missing frame adds the accent on row 1. The recovery frame
        // only dirties the progress line, so it must reuse that accent.
        XCTAssertThrowsError(try render(cached, layer: layer, shaper: shaper, cols: 80, tick: 0, full: false) { info, _, _ in
            info.generation = 2
            info.dirty_rows = 1 << 1
        }) {
            XCTAssertEqual($0 as? CaptureError, .missingFrame)
        }
        cached.purgeImageTextures()
        let replacement = try makeLayer()
        let (resumed, _, _) = try render(cached, layer: replacement, shaper: shaper, cols: 80, tick: 2, full: false)
        let actual = read(resumed)
        let (fresh, _, _) = try render(renderer(), layer: replacement, shaper: shaper, cols: 80, tick: 2, full: true)
        XCTAssertEqual(actual, read(fresh))
        XCTAssertGreaterThan(Set(actual).count, 16)
        record(actual, "recreated-surface")
    }

    func testCachedLayersAcrossBandScrollAndReset() throws {
        let layer = try makeLayer()
        let device = try XCTUnwrap(layer.device)
        let cached = renderer()
        let shaper = try XCTUnwrap(FontShaper(config: ReferenceFont(), fontSize: 14, scale: 1, device: device))
        // Keep the cell content identical while switching between band and ordinary composition.
        for (tick, effect) in [5, 2, 5, 5].enumerated() {
            if tick == 3 { cached.reset() }
            let (texture, _, _) = try render(cached, layer: layer, shaper: shaper, cols: 80,
                                             tick: tick, full: tick == 0 || tick == 3, effect: effect)
            let bytes = read(texture)
            if effect == 5 { XCTAssertGreaterThan(cached.lastDirectQuadCount, 0) }
            let (fresh, _, _) = try render(renderer(), layer: layer, shaper: shaper, cols: 80,
                                          tick: tick, full: true, effect: effect)
            XCTAssertEqual(bytes, read(fresh))
            record(bytes, "transition-\(tick)")
        }
    }

    func testPanesSharingFontsKeepIndependentRowsAndEcho() throws {
        let layer = try makeLayer()
        let device = try XCTUnwrap(layer.device)
        let shaper = try XCTUnwrap(FontShaper(config: ReferenceFont(), fontSize: 14, scale: 1, device: device))
        let panes = [renderer(), renderer()]
        for tick in 0..<4 {
            if tick == 2 { panes[1].reset() }
            for (index, pane) in panes.enumerated() {
                let overlay: Overlay? = index == 0 ? .echo : nil
                let full = tick == 0 || (tick == 2 && index == 1)
                let (texture, _, _) = try render(pane, layer: layer, shaper: shaper, cols: 80,
                                                 tick: tick, full: full, overlay: overlay)
                let pixels = read(texture)
                XCTAssertEqual(pane.lastRebuiltRowCount, full ? rows : 1)
                XCTAssertGreaterThan(pane.lastDirectQuadCount, 0)
                let (fresh, _, _) = try render(renderer(), layer: layer, shaper: shaper, cols: 80,
                                              tick: tick, full: true, overlay: overlay)
                XCTAssertEqual(pixels, read(fresh), "Pane \(index), frame \(tick)")
            }
        }
    }

    func testMovingBandsAndCursorShapes() throws {
        let layer = try makeLayer()
        let device = try XCTUnwrap(layer.device)
        let shaper = try XCTUnwrap(FontShaper(config: ReferenceFont(), fontSize: 14, scale: 2, device: device))
        let cached = renderer()
        for (tick, effect) in [6, 7, 8, 9, 10, 11, 12, 13, 5, 5, 5].enumerated() {
            let scroll: Float = tick == 8 ? 1.5 : (tick == 9 ? -3.5 : 0)
            let (texture, _, _) = try render(cached, layer: layer, shaper: shaper, cols: 80,
                                             tick: tick, full: tick == 0, scroll: scroll, effect: effect)
            let bytes = read(texture)
            XCTAssertGreaterThan(cached.lastDirectQuadCount, 0)
            let (fresh, _, _) = try render(renderer(), layer: layer, shaper: shaper, cols: 80,
                                          tick: tick, full: true, scroll: scroll, effect: effect)
            XCTAssertEqual(bytes, read(fresh), "Scroll and cursor frame \(tick)")
            record(bytes, "scroll-\(tick)")
        }
    }

    #if DEBUG
    private func sampleTask<T>(_ flavor: Int32, _ value: inout T) -> Bool {
        var count = mach_msg_type_number_t(MemoryLayout<T>.size / MemoryLayout<integer_t>.size)
        return withUnsafeMutablePointer(to: &value) { pointer in
            pointer.withMemoryRebound(to: integer_t.self, capacity: Int(count)) {
                task_info(mach_task_self_, task_flavor_t(flavor), $0, &count) == KERN_SUCCESS
            }
        }
    }

    // Separate from timing trials. Exercise reuse and pressure on a fixed workload.
    func testSustainedRendering() throws {
        try XCTSkipUnless(ProcessInfo.processInfo.environment["THURM_RENDER_STRESS"] == "1")
        let layer = try makeLayer()
        let device = try XCTUnwrap(layer.device)
        let cached = renderer()
        let shaper = try XCTUnwrap(FontShaper(config: ReferenceFont(), fontSize: 14, scale: 2, device: device))
        workload = "2"
        let mode = "rust"
        var overBudget = 0
        let started = CACurrentMediaTime()
        let cpu = clock()
        for tick in 0...12000 {
            try autoreleasepool {
                if tick > 0 && tick.isMultiple(of: 3000) {
                    shaper.purgeCaches()
                    cached.reset()
                }
                let (_, elapsed, _) = try render(cached, layer: layer, shaper: shaper, cols: 80,
                    tick: tick, full: true, scroll: tick % 10 == 0 ? 1.5 : 0,
                    effect: tick % 10 == 1 ? 6 : 0)
                if elapsed > 1.0 / 120.0 { overBudget += 1 }
            }
            if tick.isMultiple(of: 1000) {
                var vm = task_vm_info_data_t()
                XCTAssertTrue(sampleTask(TASK_VM_INFO, &vm))
                var energy: UInt64 = 0
                #if arch(arm64)
                var power = task_power_info_v2_data_t()
                if sampleTask(TASK_POWER_INFO_V2, &power) { energy = power.task_energy }
                #endif
                print("STRESS", mode, tick, vm.phys_footprint, device.currentAllocatedSize,
                      energy, Double(clock() - cpu) / Double(CLOCKS_PER_SEC),
                      CACurrentMediaTime() - started, overBudget, ProcessInfo.processInfo.thermalState.rawValue)
            }
        }
    }

    // Alternate the order within one process to reduce interference from startup and thermal drift.
    func testPackingLatency() throws {
        try XCTSkipUnless(ProcessInfo.processInfo.environment["THURM_PACK_BENCH"] == "1")
        let layer = try makeLayer()
        let device = try XCTUnwrap(layer.device)
        for trial in 0..<6 {
            for index in 0..<3 {
                workload = String((trial + index) % 3)
                var reference: Data?
                for direct in [trial.isMultiple(of: 2), !trial.isMultiple(of: 2)] {
                    let cached = renderer()
                    cached.disableDirectPackingForTesting = !direct
                    let shaper = try XCTUnwrap(FontShaper(config: ReferenceFont(), fontSize: 14, scale: 2, device: device))
                    var draw = [Double](), wall = [Double](), gpu = [Double]()
                    for tick in 0...110 {
                        try autoreleasepool {
                            let (texture, elapsed, gpuTime) = try render(cached, layer: layer, shaper: shaper,
                                cols: 80, tick: tick, full: dense || tick == 0)
                            if tick > 10 {
                                XCTAssertEqual(cached.lastDirectQuadCount > 0, direct)
                                XCTAssertGreaterThan(cached.lastRebuiltRowCount, dense ? 19 : 0)
                                draw.append(drawSeconds * 1000)
                                wall.append(elapsed * 1000)
                                gpu.append(gpuTime * 1000)
                            }
                            if tick == 110 {
                                let bytes = read(texture)
                                if let reference { XCTAssertEqual(bytes, reference) }
                                reference = bytes
                                if trial == 0 { record(bytes, "bench-\(workload)") }
                            }
                        }
                    }
                    let mode = direct ? "direct" : "staged"
                    for (metric, times) in [("draw", draw), ("wall", wall), ("gpu", gpu)] {
                        let samples = times.sorted()
                        print("PACK", trial, workload, mode, metric, samples[49], samples[94], samples[98])
                    }
                }
            }
        }
    }
    #endif

    // Opt in with THURM_RENDER_BENCH=1 in a release build. Measures a serialized
    // draw through GPU completion, excluding fixture generation and pixel readback.
    func testDrawLatency() throws {
        try XCTSkipUnless(ProcessInfo.processInfo.environment["THURM_RENDER_BENCH"] == "1")
        let layer = try makeLayer()
        let device = try XCTUnwrap(layer.device)
        let shaper = try XCTUnwrap(FontShaper(config: ReferenceFont(), fontSize: 14, scale: 2, device: device))
        let cached = renderer()
        var wall = [Double]()
        var gpu = [Double]()
        var first = Data()
        for tick in 0...110 {
            try autoreleasepool {
                let (texture, elapsed, gpuTime) = try render(cached, layer: layer, shaper: shaper,
                                                             cols: 80, tick: tick, full: dense || tick == 0)
                if tick == 0 {
                    first = read(texture)
                    print("First draw ms", elapsed * 1000, device.name, texture.width, texture.height)
                } else if tick > 10 {
                    XCTAssertGreaterThan(cached.lastRebuiltRowCount, dense ? 19 : 0)
                    wall.append(elapsed * 1000)
                    gpu.append(gpuTime * 1000)
                }
                if tick == 110 {
                    let last = read(texture)
                    XCTAssertNotEqual(first, last)
                    let reference = try XCTUnwrap(FontShaper(config: ReferenceFont(), fontSize: 14, scale: 2, device: device))
                    XCTAssertNotNil(reference.glyphs.rustRows)
                    let (fresh, _, _) = try render(renderer(), layer: layer, shaper: reference,
                                                  cols: 80, tick: tick, full: true)
                    XCTAssertEqual(last, read(fresh))
                }
            }
        }
        for (metric, values) in [("draw", wall), ("gpu", gpu)] {
            let samples = values.sorted()
            print("Baseline", metric, "ms n", samples.count, "p50", samples[49],
                  "p95", samples[94], "p99", samples[98])
        }
    }
}
