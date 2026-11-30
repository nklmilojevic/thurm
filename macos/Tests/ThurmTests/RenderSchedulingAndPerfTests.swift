import AppKit
import CThurm
import Metal
import os
import QuartzCore
import XCTest
@testable import Thurm

private final class SchedulingTestDrawable: NSObject, CAMetalDrawable {
    let texture: MTLTexture
    unowned let layer: CAMetalLayer
    var presentedTime: CFTimeInterval = 0
    let drawableID: Int = 0
    private let onPresent: () -> Void
    private var presentScheduledHandlers: [(any MTLDrawable) -> Void] = []
    private var presentedHandlers: [MTLDrawablePresentedHandler] = []
    var simulatedPresentedTime: CFTimeInterval?

    init(texture: MTLTexture, layer: CAMetalLayer, simulatedPresentedTime: CFTimeInterval? = nil,
         onPresent: @escaping () -> Void) {
        self.texture = texture
        self.layer = layer
        self.simulatedPresentedTime = simulatedPresentedTime
        self.onPresent = onPresent
    }

    func present() {
        presentedTime = simulatedPresentedTime ?? CACurrentMediaTime()
        onPresent()
        let scheduled = presentScheduledHandlers
        presentScheduledHandlers.removeAll()
        for handler in scheduled { handler(self) }
        let presented = presentedHandlers
        presentedHandlers.removeAll()
        for handler in presented { handler(self) }
    }

    func present(at presentationTime: CFTimeInterval) { present() }
    func present(afterMinimumDuration duration: CFTimeInterval) { present() }

    func addPresentedHandler(_ block: @escaping MTLDrawablePresentedHandler) {
        presentedHandlers.append(block)
    }

    @objc(addPresentScheduledHandler:)
    func addPresentScheduledHandler(_ block: @escaping (any MTLDrawable) -> Void) {
        presentScheduledHandlers.append(block)
    }
}

private final class SchedulingTestMetalLayer: CAMetalLayer {
    private let lock = OSAllocatedUnfairLock(initialState: (nextCount: 0, presentCount: 0))
    var nextDrawableCount: Int { lock.withLock { $0.nextCount } }
    var presentCount: Int { lock.withLock { $0.presentCount } }
    var available = true
    var lastDrawable: SchedulingTestDrawable?
    var simulatedPresentedTime: CFTimeInterval?

    override func nextDrawable() -> (any CAMetalDrawable)? {
        guard available, let device, drawableSize.width >= 1, drawableSize.height >= 1 else { return nil }
        let desc = MTLTextureDescriptor.texture2DDescriptor(
            pixelFormat: .bgra8Unorm,
            width: Int(drawableSize.width),
            height: Int(drawableSize.height),
            mipmapped: false
        )
        desc.usage = [.renderTarget, .shaderRead]
        desc.storageMode = .shared
        guard let texture = device.makeTexture(descriptor: desc) else { return nil }
        lock.withLock { $0.nextCount += 1 }
        let drawable = SchedulingTestDrawable(
            texture: texture,
            layer: self,
            simulatedPresentedTime: simulatedPresentedTime
        ) { [weak self] in
            self?.lock.withLock { $0.presentCount += 1 }
        }
        lastDrawable = drawable
        return drawable
    }
}

private final class SchedulingMockWindow: NSWindow {
    var mockOcclusionState: NSWindow.OcclusionState = [.visible]
    override var occlusionState: NSWindow.OcclusionState { mockOcclusionState }

    convenience init(size: NSSize = NSSize(width: 800, height: 400)) {
        self.init(
            contentRect: NSRect(origin: .zero, size: size),
            styleMask: [.titled, .closable, .resizable],
            backing: .buffered,
            defer: false
        )
        isReleasedWhenClosed = false
    }
}

@MainActor
final class RenderSchedulingAndPerfTests: XCTestCase {
    private var savedConfig: AppConfig?
    private var savedFontSettings: (@MainActor () -> (any FontSettings, CGFloat))?
    private var windows: [NSWindow] = []

    override func setUp() async throws {
        try await super.setUp()
        _ = NSApplication.shared
        savedConfig = SessionManager.shared.config
        let config = AppConfig()
        SessionManager.shared.config = config
        savedFontSettings = FontShaper.settings
        FontShaper.settings = { (config, 14) }
        FontShaper.invalidateAll()
    }

    override func tearDown() async throws {
        MetalContext.shared?.waitForGPU()
        for window in windows {
            window.close()
        }
        windows = []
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

    private func makeWindow(size: NSSize = NSSize(width: 600, height: 400)) -> SchedulingMockWindow {
        let window = SchedulingMockWindow(size: size)
        windows.append(window)
        return window
    }

    private func installLayer(on view: TerminalView) throws -> SchedulingTestMetalLayer {
        let device = try XCTUnwrap(MetalContext.shared?.device)
        let layer = SchedulingTestMetalLayer()
        layer.device = device
        layer.contentsScale = 2
        view.layer = layer
        return layer
    }

    private func readPixels(from texture: MTLTexture) -> [UInt8] {
        let w = texture.width
        let h = texture.height
        var bytes = [UInt8](repeating: 0, count: w * h * 4)
        texture.getBytes(&bytes, bytesPerRow: w * 4, from: MTLRegionMake2D(0, 0, w, h), mipmapLevel: 0)
        return bytes
    }

    private func makeCell(_ scalar: UInt32, fg: UInt32 = 0xCDD6F4, bg: UInt32 = 0x1E1E2E,
                          flags: UInt16 = CellFlag.defaultBackground, link: UInt16 = 0) -> thurm_cell {
        var c = thurm_cell()
        c.ch = scalar
        c.fg = fg
        c.bg = bg
        c.ul = kNoColor
        c.flags = flags
        c.link = link
        return c
    }

    private func makeGridInfo(cols: Int, rows: Int, generation: UInt64 = 1,
                              dirtyRows: UInt64 = UInt64.max, shift: Int32 = 0,
                              cursorRow: UInt16 = 0, cursorCol: UInt16 = 0,
                              cursorShape: UInt8 = CursorShapeCode.block,
                              showCursor: Bool = true, hasPeek: Bool = false) -> thurm_grid_info {
        var info = thurm_grid_info()
        info.cols = UInt16(cols)
        info.rows = UInt16(rows)
        info.generation = generation
        info.dirty_rows = dirtyRows
        info.shift = shift
        info.cursor_row = cursorRow
        info.cursor_col = cursorCol
        info.cursor_shape = cursorShape
        info.modes = showCursor ? TermMode.showCursor : 0
        info.foreground = 0xCDD6F4
        info.background = 0x1E1E2E
        info.selection_fg = 0x1E1E2E
        info.selection_bg = 0x89B4FA
        info.cursor_color = 0xF5E0DC
        info.cursor_text_color = 0x1E1E2E
        info.has_peek = hasPeek
        return info
    }

    private func makeParams(shaper: FontShaper, viewportWidth: Int, viewportHeight: Int,
                            focused: Bool = true, cursorOn: Bool = true,
                            hoverLink: UInt16 = 0, hoverSpan: (row: Int, start: Int, end: Int)? = nil,
                            scrollY: Float = 0) -> RenderParams {
        RenderParams(
            pane: .local(1),
            shaper: shaper,
            padX: 4,
            padY: 4,
            viewportWidth: viewportWidth,
            viewportHeight: viewportHeight,
            focused: focused,
            cursorOn: cursorOn,
            cursorThickness: 2,
            dim: 0,
            dimFill: 0.3,
            flash: 0,
            opacity: 1,
            themeBackground: 0x1E1E2E,
            themeForeground: 0xCDD6F4,
            hoverLink: hoverLink,
            hoverSpan: hoverSpan,
            scrollY: scrollY
        )
    }

    // MARK: - 1. isOpaque + backgroundInLayer coupling

    func testLayerIsOpaqueAndBackgroundInLayerToggleWithOpacity() throws {
        let ctx = try requireMetal()
        let window = makeWindow(size: NSSize(width: 400, height: 300))
        let view = TerminalView(pane: .local(201))
        defer { view.detach() }
        view.frame = NSRect(x: 0, y: 0, width: 400, height: 300)
        let layer = try installLayer(on: view)
        SessionManager.shared.config.opacity = 1.0
        window.contentView?.addSubview(view)
        view.accessibilitySnapshot.show(lines: Array(repeating: "opaque", count: max(1, view.rows)), cols: max(1, view.cols))
        view.renderNow()
        ctx.waitForGPU()

        XCTAssertTrue(layer.isOpaque)
        XCTAssertTrue(view.isOpaque)
        let opaqueTex = try XCTUnwrap(layer.lastDrawable?.texture)
        let opaquePixels = readPixels(from: opaqueTex)
        XCTAssertEqual(opaquePixels[3], 255, "opaque pane must clear alpha=255 (backgroundInLayer=false)")

        // Toggle to translucent: layer becomes non-opaque and clears alpha=0 for layer backdrop.
        SessionManager.shared.config.opacity = 0.6
        view.renderNow()
        ctx.waitForGPU()
        XCTAssertFalse(layer.isOpaque)
        XCTAssertFalse(view.isOpaque)
        let translucentTex = try XCTUnwrap(layer.lastDrawable?.texture)
        let translucentPixels = readPixels(from: translucentTex)
        XCTAssertEqual(translucentPixels[3], 0, "translucent pane must clear alpha=0 (backgroundInLayer=true)")
    }

    func testFailedDrawPreservesLayerIsOpaqueUntilSubsequentDrawSucceeds() throws {
        let ctx = try requireMetal()
        let window = makeWindow(size: NSSize(width: 400, height: 300))
        let view = TerminalView(pane: .local(205))
        defer { view.detach() }
        view.frame = NSRect(x: 0, y: 0, width: 400, height: 300)
        let layer = try installLayer(on: view)
        SessionManager.shared.config.opacity = 0.6
        SessionManager.shared.config.displayP3 = false
        window.contentView?.addSubview(view)
        view.accessibilitySnapshot.show(lines: Array(repeating: "translucent", count: max(1, view.rows)), cols: max(1, view.cols))
        view.renderNow()
        ctx.waitForGPU()

        XCTAssertFalse(layer.isOpaque)
        XCTAssertFalse(view.isOpaque)
        XCTAssertFalse(view.needsRender)
        XCTAssertEqual(layer.colorspace?.name, CGColorSpace.sRGB)
        let translucentTex = try XCTUnwrap(layer.lastDrawable?.texture)
        XCTAssertEqual(readPixels(from: translucentTex)[3], 0)

        // Transition to opaque while nextDrawable() returns nil: layer.isOpaque and layer.colorspace
        // must remain unchanged until a subsequent draw succeeds.
        SessionManager.shared.config.opacity = 1.0
        SessionManager.shared.config.displayP3 = true
        layer.available = false
        view.renderNow()

        XCTAssertFalse(layer.isOpaque)
        XCTAssertFalse(view.isOpaque)
        XCTAssertEqual(layer.colorspace?.name, CGColorSpace.sRGB)
        XCTAssertTrue(view.needsRender)

        // Once a subsequent draw succeeds, layer.isOpaque and layer.colorspace update alongside the new drawable.
        layer.available = true
        view.renderNow()
        ctx.waitForGPU()

        XCTAssertTrue(layer.isOpaque)
        XCTAssertTrue(view.isOpaque)
        XCTAssertEqual(layer.colorspace?.name, CGColorSpace.displayP3)
        XCTAssertFalse(view.needsRender)
        let opaqueTex = try XCTUnwrap(layer.lastDrawable?.texture)
        XCTAssertEqual(readPixels(from: opaqueTex)[3], 255)
    }

    // MARK: - 2. Clean-frame skip

    func testCleanFrameSkipSkipsBuildAndDrawableWhenUnchanged() throws {
        let ctx = try requireMetal()
        let window = makeWindow(size: NSSize(width: 480, height: 320))
        let view = TerminalView(pane: .local(202))
        defer { view.detach() }
        view.frame = NSRect(x: 0, y: 0, width: 480, height: 320)
        let layer = try installLayer(on: view)
        window.contentView?.addSubview(view)
        view.accessibilitySnapshot.show(lines: Array(repeating: "clean frame", count: max(1, view.rows)), cols: max(1, view.cols))
        view.renderNow()
        ctx.waitForGPU()

        let baseDrawables = layer.nextDrawableCount
        let baseCommits = ctx.commitCount
        XCTAssertGreaterThanOrEqual(baseDrawables, 1)

        // Repeated renderNow() with zero state changes must skip nextDrawable() and GPU commit.
        view.renderNow()
        view.renderNow()
        XCTAssertEqual(layer.nextDrawableCount, baseDrawables)
        XCTAssertEqual(ctx.commitCount, baseCommits)

        var expected = baseDrawables

        // Mutating hoverLink invalidates stamp.
        view.hoverLink = 3
        view.renderNow()
        expected += 1
        XCTAssertEqual(layer.nextDrawableCount, expected)

        // Mutating hoverSpan invalidates stamp.
        view.hoverSpan = (row: 0, start: 1, end: 4)
        view.renderNow()
        expected += 1
        XCTAssertEqual(layer.nextDrawableCount, expected)

        // Mutating theme background invalidates stamp.
        SessionManager.shared.config.theme.background = 0x24273A
        view.renderNow()
        expected += 1
        XCTAssertEqual(layer.nextDrawableCount, expected)

        // Mutating GridSnapshot via show() invalidates stamp even with generation == 0.
        view.accessibilitySnapshot.show(lines: Array(repeating: "edited", count: max(1, view.rows)), cols: max(1, view.cols))
        view.renderNow()
        expected += 1
        XCTAssertEqual(layer.nextDrawableCount, expected)

        // Mutating focus state invalidates stamp.
        window.makeKeyAndOrderFront(nil)
        window.makeFirstResponder(view)
        if view.isKeyFocused {
            view.renderNow()
            expected += 1
            XCTAssertEqual(layer.nextDrawableCount, expected)
        }

        // Mutating drawable size invalidates stamp.
        view.setFrameSize(NSSize(width: 520, height: 340))
        view.accessibilitySnapshot.show(lines: Array(repeating: "resized", count: max(1, view.rows)), cols: max(1, view.cols))
        view.renderNow()
        XCTAssertGreaterThan(layer.nextDrawableCount, expected)
        ctx.waitForGPU()
    }

    // MARK: - 3. Atomic DirtyTracker pre-clear

    func testAtomicDirtyTrackerPreClearNoLostOrDuplicateFrames() {
        let state = PaneDirtyState()
        XCTAssertFalse(state.isDirty)

        // Coalesced marks dispatch only once while scheduled == true.
        XCTAssertTrue(state.mark(now: 1.0, recordArrival: true))
        XCTAssertFalse(state.mark(now: 1.01, recordArrival: true))
        XCTAssertTrue(state.isDirty)

        let arrivals = state.takeArrivals()
        XCTAssertEqual(arrivals?.count, 2)
        XCTAssertEqual(arrivals?.first, 1.0)
        XCTAssertEqual(arrivals?.last, 1.01)

        // Consuming atomically clears dirtySeq and scheduled flag.
        XCTAssertTrue(state.consume())
        XCTAssertFalse(state.isDirty)
        XCTAssertFalse(state.consume(), "second consume without new marks must be false")

        // A new arrival right after consume() returns true (must schedule) and marks dirty.
        XCTAssertTrue(state.mark(now: 1.02, recordArrival: false))
        XCTAssertTrue(state.isDirty)
    }

    // MARK: - 4. retryAt pauses DisplayLink and schedules one-shot Timer

    func testRetryBackoffPausesDisplayLinkAndSchedulesOneShotTimer() throws {
        let ctx = try requireMetal()
        let shaper = try XCTUnwrap(FontShaper.shared(scale: 2))

        // First verify real ImageTextureCache denial produces retryAt != nil with wantsAnotherFrame == false.
        let tinyCache = ImageTextureCache(cap: 1024)
        let now: CFTimeInterval = 10.0
        let renderer = TerminalRenderer(
            imageCache: tinyCache,
            imageProvider: ImageProvider(
                serial: { _, _ in 1 },
                withPixels: { _, _, body in
                    let pixels = [UInt8](repeating: 255, count: 32 * 32 * 4)
                    return pixels.withUnsafeBufferPointer { body(32, 32, $0.baseAddress) }
                }
            ),
            maxImageDim: 64,
            maxSingleImageBytes: 8192,
            downsampleBudget: 10_000,
            now: { now }
        )
        var placement = thurm_image_placement()
        placement.image = 1
        placement.placement = 1
        placement.cols = 2
        placement.rows = 2
        renderer.snapshot.show(lines: [" "], cols: 10)
        renderer.snapshot.setImages([placement])
        let testLayer = SchedulingTestMetalLayer()
        testLayer.device = ctx.device
        testLayer.drawableSize = CGSize(width: 64, height: 64)
        XCTAssertTrue(renderer.draw(layer: testLayer, params: makeParams(shaper: shaper, viewportWidth: 64, viewportHeight: 64)))
        XCTAssertNotNil(renderer.retryAt)
        XCTAssertFalse(renderer.wantsAnotherFrame)

        // Now verify TerminalView pauses frameLink and schedules a one-shot wake timer for retryAt
        // even when unfocused and cursorBlink is false.
        SessionManager.shared.config.cursorBlink = false
        let window = makeWindow(size: NSSize(width: 400, height: 300))
        let view = TerminalView(pane: .local(203))
        defer { view.detach() }
        view.frame = NSRect(x: 0, y: 0, width: 400, height: 300)
        _ = try installLayer(on: view)
        window.contentView?.addSubview(view)
        view.accessibilitySnapshot.show(lines: Array(repeating: "idle", count: max(1, view.rows)), cols: max(1, view.cols))
        view.renderNow()
        XCTAssertTrue(view.isFrameLinkPaused)
        XCTAssertNil(view.linkWakeAtForTesting)

        let retryAt = CACurrentMediaTime() + 0.5
        view.renderer.setRetryAtForTesting(retryAt)
        view.refreshSubscription()
        XCTAssertTrue(view.isFrameLinkPaused, "retryAt in the future must NOT unpause display link")
        let wakeAt = try XCTUnwrap(view.linkWakeAtForTesting)
        XCTAssertEqual(wakeAt, retryAt + 0.002, accuracy: 0.005)
        ctx.waitForGPU()
    }

    // MARK: - 5. Live-resize reflow throttling

    func testLiveResizeThrottlesSetFrameSizeAndFlushesOnEnd() throws {
        let ctx = try requireMetal()
        let window = makeWindow(size: NSSize(width: 600, height: 400))
        let view = TerminalView(pane: .local(204))
        defer { view.detach() }
        view.frame = NSRect(x: 0, y: 0, width: 600, height: 400)
        let layer = try installLayer(on: view)
        window.contentView?.addSubview(view)
        view.accessibilitySnapshot.show(lines: Array(repeating: "live", count: max(1, view.rows)), cols: max(1, view.cols))
        view.renderNow()
        ctx.waitForGPU()

        let initialDrawables = layer.nextDrawableCount
        view.liveResizeOverrideForTesting = true

        // 10 rapid size steps inside the 60ms throttle window must coalesce without drawing every step.
        for step in 1...10 {
            view.setFrameSize(NSSize(width: 600 + CGFloat(step) * 20, height: 400))
        }
        XCTAssertNotNil(view.pendingResizeSize)
        XCTAssertLessThanOrEqual(layer.nextDrawableCount - initialDrawables, 1)

        // Ending live resize flushes pending resize immediately and presents with transaction.
        view.viewDidEndLiveResize()
        XCTAssertNil(view.pendingResizeSize)
        XCTAssertTrue(layer.presentsWithTransaction)
        ctx.waitForGPU()
    }

    // MARK: - 6. FontShaper zero-alloc row cache semantics

    func testFontShaperZeroAllocRowCacheSemantics() throws {
        let ctx = try requireMetal()
        let shaper = try XCTUnwrap(FontShaper(config: AppConfig(), fontSize: 14, scale: 2, device: ctx.device))

        // Blank, hidden, and procedural box-drawing rows return [] and do not populate rowCache.
        let blankRow = [makeCell(32), makeCell(0x2500), makeCell(0x41, flags: CellFlag.hidden)]
        let blankGlyphs = blankRow.withUnsafeBufferPointer { shaper.shapeRow($0, clusters: [:]) }
        XCTAssertTrue(blankGlyphs.isEmpty)
        XCTAssertEqual(shaper.rowCacheCountForTesting, 0)

        // Non-empty row populates rowCache and hits identically on repeat lookups.
        let textRow = [makeCell(0x41), makeCell(0x42), makeCell(0x43)]
        let first = textRow.withUnsafeBufferPointer { shaper.shapeRow($0, clusters: [:]) }
        XCTAssertEqual(first.count, 3)
        XCTAssertEqual(shaper.rowCacheCountForTesting, 1)
        let second = textRow.withUnsafeBufferPointer { shaper.shapeRow($0, clusters: [:]) }
        XCTAssertEqual(first.map(\.glyph), second.map(\.glyph))
        XCTAssertEqual(first.map(\.col), second.map(\.col))
        XCTAssertEqual(first.map(\.x), second.map(\.x))
        XCTAssertEqual(shaper.rowCacheCountForTesting, 1)

        // Generation rotation moves entries to oldRowCache; hitting promotes back to rowCache.
        shaper.rotateRowCacheForTesting()
        XCTAssertEqual(shaper.rowCacheCountForTesting, 0)
        XCTAssertEqual(shaper.oldRowCacheCountForTesting, 1)
        let promoted = textRow.withUnsafeBufferPointer { shaper.shapeRow($0, clusters: [:]) }
        XCTAssertEqual(promoted.map(\.glyph), first.map(\.glyph))
        XCTAssertEqual(shaper.rowCacheCountForTesting, 1)
        XCTAssertEqual(shaper.oldRowCacheCountForTesting, 0)

        // Clusters and wide spacers produce distinct cache entries.
        let wideRow = [makeCell(0x4E2D, flags: CellFlag.wide), makeCell(0, flags: CellFlag.wideSpacer), makeCell(0x41)]
        let wideGlyphs = wideRow.withUnsafeBufferPointer { shaper.shapeRow($0, clusters: [:]) }
        XCTAssertFalse(wideGlyphs.isEmpty)
        let clusterGlyphs = textRow.withUnsafeBufferPointer { shaper.shapeRow($0, clusters: [0: "e\u{0301}"]) }
        XCTAssertFalse(clusterGlyphs.isEmpty)
        XCTAssertEqual(shaper.rowCacheCountForTesting, 3)

        // purgeCaches() drops both generations and scratch buffers.
        shaper.purgeCaches()
        XCTAssertEqual(shaper.rowCacheCountForTesting, 0)
        XCTAssertEqual(shaper.oldRowCacheCountForTesting, 0)
    }

    // MARK: - 7. Renderer dirty-row quad caching Metal pixel parity

    func testRendererDirtyRowQuadCacheMetalPixelParity() throws {
        let ctx = try requireMetal()
        let shaper = try XCTUnwrap(FontShaper(config: AppConfig(), fontSize: 13, scale: 1, device: ctx.device))
        let cols = 12
        let rows = 70 // > 64 to exercise bit 63 saturation
        let vpW = cols * shaper.cellWidth + 8
        let vpH = rows * shaper.cellHeight + 8

        let cachedRenderer = TerminalRenderer(imageCache: ImageTextureCache(cap: 4096))
        let cachedLayer = SchedulingTestMetalLayer()
        cachedLayer.device = ctx.device
        cachedLayer.presentsWithTransaction = true
        cachedLayer.drawableSize = CGSize(width: vpW, height: vpH)

        let uncachedLayer = SchedulingTestMetalLayer()
        uncachedLayer.device = ctx.device
        uncachedLayer.presentsWithTransaction = true
        uncachedLayer.drawableSize = CGSize(width: vpW, height: vpH)

        var cells = (0..<(cols * rows)).map { idx -> thurm_cell in
            let r = idx / cols
            let c = idx % cols
            let ch = UInt32(0x41 + ((r + c) % 26))
            let link: UInt16 = (r == 3 && c >= 2 && c <= 6) ? 7 : 0
            return makeCell(ch, link: link)
        }

        func assertParity(info: thurm_grid_info, cells: [thurm_cell],
                          cursorOn: Bool = true, hoverLink: UInt16 = 0,
                          hoverSpan: (row: Int, start: Int, end: Int)? = nil,
                          scrollY: Float = 0, peekCells: [thurm_cell] = [],
                          file: StaticString = #filePath, line: UInt = #line) throws {
            let params = makeParams(shaper: shaper, viewportWidth: vpW, viewportHeight: vpH,
                                    cursorOn: cursorOn, hoverLink: hoverLink, hoverSpan: hoverSpan, scrollY: scrollY)
            cachedRenderer.snapshot.applyTestFrame(info: info, cells: cells, peekCells: peekCells)
            XCTAssertTrue(cachedRenderer.draw(layer: cachedLayer, params: params), file: file, line: line)

            let freshRenderer = TerminalRenderer(imageCache: ImageTextureCache(cap: 4096))
            var fullInfo = info
            fullInfo.shift = 0
            fullInfo.dirty_rows = UInt64.max
            freshRenderer.snapshot.applyTestFrame(info: fullInfo, cells: cells, peekCells: peekCells)
            XCTAssertTrue(freshRenderer.draw(layer: uncachedLayer, params: params), file: file, line: line)

            ctx.waitForGPU()
            let actual = readPixels(from: try XCTUnwrap(cachedLayer.lastDrawable?.texture))
            let expected = readPixels(from: try XCTUnwrap(uncachedLayer.lastDrawable?.texture))
            XCTAssertEqual(actual, expected, "Metal pixel mismatch vs fresh uncached renderer", file: file, line: line)
        }

        // 1. Initial full draw.
        try assertParity(info: makeGridInfo(cols: cols, rows: rows, generation: 1, dirtyRows: UInt64.max), cells: cells)
        XCTAssertEqual(cachedRenderer.lastRebuiltRowCount, rows)

        // 2. Single-row edit (row 2): only 1 row rebuilt, exact pixel parity.
        cells[2 * cols + 4] = makeCell(0x5A, bg: 0xF38BA8, flags: 0)
        try assertParity(info: makeGridInfo(cols: cols, rows: rows, generation: 2, dirtyRows: UInt64(1) << 2), cells: cells)
        XCTAssertEqual(cachedRenderer.lastRebuiltRowCount, 1)

        // 3. Scroll shift (-1, content shifts up by 1 row) with exposed last row dirty (bit 63).
        cells.removeFirst(cols)
        cells.append(contentsOf: (0..<cols).map { c in makeCell(UInt32(0x30 + c)) })
        try assertParity(info: makeGridInfo(cols: cols, rows: rows, generation: 3, dirtyRows: UInt64(1) << 63, shift: -1),
                         cells: cells)
        // Rows 63..69 share bit 63 (7 rows) + row 0 (cursor row shifted in), while rows 1..62 stayed cached!
        XCTAssertEqual(cachedRenderer.lastRebuiltRowCount, (rows - 63) + 1)

        // 4. Row > 64 edit via bit 63 saturation.
        cells[66 * cols + 1] = makeCell(0x21)
        try assertParity(info: makeGridInfo(cols: cols, rows: rows, generation: 4, dirtyRows: UInt64(1) << 63), cells: cells)
        XCTAssertEqual(cachedRenderer.lastRebuiltRowCount, rows - 63)

        // 5. Block cursor move (0,0 -> 5,2) and blink toggle (true -> false).
        try assertParity(info: makeGridInfo(cols: cols, rows: rows, generation: 5, dirtyRows: 0, cursorRow: 5, cursorCol: 2),
                         cells: cells, cursorOn: true)
        XCTAssertEqual(cachedRenderer.lastRebuiltRowCount, 2)
        try assertParity(info: makeGridInfo(cols: cols, rows: rows, generation: 5, dirtyRows: 0, cursorRow: 5, cursorCol: 2),
                         cells: cells, cursorOn: false)
        XCTAssertEqual(cachedRenderer.lastRebuiltRowCount, 1)

        // 6. hoverLink (row 3 has link=7) & hoverSpan (row 10).
        try assertParity(info: makeGridInfo(cols: cols, rows: rows, generation: 5, dirtyRows: 0, cursorRow: 5, cursorCol: 2),
                         cells: cells, cursorOn: false, hoverLink: 7)
        XCTAssertEqual(cachedRenderer.lastRebuiltRowCount, 1)
        try assertParity(info: makeGridInfo(cols: cols, rows: rows, generation: 5, dirtyRows: 0, cursorRow: 5, cursorCol: 2),
                         cells: cells, cursorOn: false, hoverLink: 0, hoverSpan: (row: 10, start: 1, end: 5))
        XCTAssertEqual(cachedRenderer.lastRebuiltRowCount, 2) // row 3 (link cleared) + row 10 (span added)

        // 7. Smooth scrollY > 0 with peek row (cached rows stay valid, only hoverSpan row 10 rebuilt).
        let peek = (0..<cols).map { c in makeCell(UInt32(0x61 + c)) }
        try assertParity(info: makeGridInfo(cols: cols, rows: rows, generation: 6, dirtyRows: 0, cursorRow: 5, cursorCol: 2, hasPeek: true),
                         cells: cells, cursorOn: false, hoverLink: 0, hoverSpan: nil, scrollY: 6.0, peekCells: peek)
        XCTAssertEqual(cachedRenderer.lastRebuiltRowCount, 1) // row 10 span cleared; 69 other rows reused!
    }

    // MARK: - 8. Perf percentiles, overlapping keys & off-main-actor log write

    func testPerfPercentilesOverlappingKeysAndBackgroundWrite() throws {
        XCTAssertEqual(Perf.percentiles([]).p50, 0)
        let pct = Perf.percentiles([0, 10, 20, 30, 40, 50, 60, 70, 80, 90, 100])
        XCTAssertEqual(pct.p50, 50, accuracy: 0.01)
        XCTAssertEqual(pct.p95, 100, accuracy: 0.01)
        XCTAssertEqual(pct.p99, 100, accuracy: 0.01)
        XCTAssertEqual(pct.avg, 50, accuracy: 0.01)
        XCTAssertEqual(pct.max, 100, accuracy: 0.01)

        let ctx = try requireMetal()
        let tempDir = FileManager.default.temporaryDirectory
            .appendingPathComponent("thurm-perf-test-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: tempDir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: tempDir) }
        let logURL = tempDir.appendingPathComponent("perf.log")

        let fakeNow: CFTimeInterval = 100.0
        let nowLock = OSAllocatedUnfairLock(initialState: fakeNow)
        let perf = Perf(logPath: logURL.path, enabled: false) {
            nowLock.withLock { $0 }
        }
        let pane = PaneKey.local(99)

        // Two overlapping keystrokes before frame generation 1 presents.
        perf.key(pane: pane) // t = 100.000
        nowLock.withLock { $0 = 100.004 }
        perf.key(pane: pane) // t = 100.004

        let layer = SchedulingTestMetalLayer()
        layer.device = ctx.device
        layer.drawableSize = CGSize(width: 64, height: 64)
        layer.simulatedPresentedTime = 100.014
        let drawable = try XCTUnwrap(layer.nextDrawable())
        let cb = try XCTUnwrap(ctx.queue.makeCommandBuffer())

        nowLock.withLock { $0 = 100.008 }
        perf.attachHandlers(pane: pane, generation: 1, renderStart: 100.006, commands: cb, drawable: drawable)
        cb.present(drawable)
        cb.commit()
        cb.waitUntilCompleted()

        nowLock.withLock { $0 = 100.009 }
        perf.rendered(pane: pane, start: 100.006, generation: 1)
        perf.skippedClean(pane: pane)

        // Advance past 1s and flush synchronously on the background log queue.
        nowLock.withLock { $0 = 101.2 }
        perf.flushNowForTesting()

        let text = try String(contentsOf: logURL, encoding: .utf8)
        XCTAssertTrue(text.contains("perf pane 99:"), "expected perf line in \(text)")
        XCTAssertTrue(text.contains("skipped 1/s"), "expected skipped count in \(text)")
        XCTAssertTrue(text.contains("key->presented"), "expected presentation timing in \(text)")
        XCTAssertTrue(text.contains("n=2)"), "expected both overlapping keys attributed in \(text)")
    }
}
