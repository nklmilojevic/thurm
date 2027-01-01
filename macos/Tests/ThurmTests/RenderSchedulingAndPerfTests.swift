import AppKit
import CThurm
import Metal
import os
import QuartzCore
import XCTest
@testable import Thurm

final class SchedulingTestDrawable: NSObject, CAMetalDrawable {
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

final class SchedulingTestMetalLayer: CAMetalLayer {
    private let lock = OSAllocatedUnfairLock(initialState: (nextCount: 0, presentCount: 0))
    var nextDrawableCount: Int { lock.withLock { $0.nextCount } }
    var presentCount: Int { lock.withLock { $0.presentCount } }
    var available = true
    var lastDrawable: SchedulingTestDrawable?
    var lastNextDrawableColorspace: CFString?
    var lastNextDrawableIsOpaque: Bool?
    var simulatedPresentedTime: CFTimeInterval?

    override func nextDrawable() -> (any CAMetalDrawable)? {
        guard available, let device, drawableSize.width >= 1, drawableSize.height >= 1 else { return nil }
        lastNextDrawableColorspace = colorspace?.name
        lastNextDrawableIsOpaque = isOpaque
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
        XCTAssertEqual(layer.lastNextDrawableColorspace, CGColorSpace.displayP3,
                       "layer.colorspace must be updated before nextDrawable() so mutating it never invalidates a presented drawable")
        XCTAssertEqual(layer.lastNextDrawableIsOpaque, true,
                       "layer.isOpaque must be updated before nextDrawable()")
        XCTAssertFalse(view.needsRender)
        let opaqueTex = try XCTUnwrap(layer.lastDrawable?.texture)
        XCTAssertEqual(readPixels(from: opaqueTex)[3], 255)
    }

    func testBackingLayerInitializesConfiguredDisplayP3Colorspace() throws {
        try requireMetal()
        SessionManager.shared.config.displayP3 = true
        let view = TerminalView(pane: .local(206))
        defer { view.detach() }
        let layer = try XCTUnwrap(view.layer as? CAMetalLayer)
        XCTAssertEqual(layer.colorspace?.name, CGColorSpace.displayP3,
                       "makeBackingLayer() must match config.displayP3 from frame 0")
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

    // MARK: - Backpressure and drawable recovery

    private func cursorOverlay(in context: MetalContext) throws -> (CursorEffectOverlayView, SchedulingTestMetalLayer) {
        let cache = CursorShaderPipelineCache(device: context.device)
        _ = try XCTUnwrap(cache.pipeline(for: .preset(.blaze)))
        let router = CursorEffectRouter(pipelineCache: cache, observeAccessibility: false)
        router.reduceMotionOverride = { false }
        let overlay = CursorEffectOverlayView(router: router)
        router.overlayView = overlay
        let config = AppConfig()
        config.cursorShader = .blaze
        router.applyConfig(config)
        let host = try XCTUnwrap(makeWindow(size: NSSize(width: 180, height: 92)).contentView)
        let layer = SchedulingTestMetalLayer()
        layer.device = context.device
        overlay.layer = layer
        overlay.frame = host.bounds
        host.addSubview(overlay)
        let view = TerminalView(pane: .local(1))
        view.frame = host.bounds
        host.addSubview(view)
        defer { view.detach() }
        for i in 0...1 {
            router.reportCursor(from: view, pane: .local(1), tab: nil,
                                localRect: CGRect(x: 12 + i * 94, y: 10, width: 8, height: 16),
                                color: SIMD4<Float>(1, 0.7, 0.2, 1), now: Double(i),
                                startOverlayAnimation: false, gridPosition: CursorGridPosition(col: i * 8, row: 0))
        }
        XCTAssertTrue(router.isActive(at: 1.1))
        context.waitForGPU()
        return (overlay, layer)
    }

    func testCursorOverlayDefersWhenAllSlotsAreBusyAndRecovers() throws {
        let ctx = try requireMetal()
        let (overlay, layer) = try cursorOverlay(in: ctx)
        layer.presentsWithTransaction = false
        let count = ctx.commitCount
        let gate = try XCTUnwrap(ctx.device.makeSharedEvent())
        let rescue = DispatchWorkItem { gate.signaledValue = 1 }
        DispatchQueue.global().asyncAfter(deadline: .now() + 3, execute: rescue)
        defer {
            rescue.cancel()
            gate.signaledValue = 1
        }
        let head = try XCTUnwrap(ctx.queue.makeCommandBuffer())
        head.encodeWaitForEvent(gate, value: 1)
        ctx.commit(head, countsAsFrame: false)
        overlay.startAnimating(at: 1.05)
        XCTAssertFalse(overlay.isHidden)
        for _ in 0..<3 {
            XCTAssertTrue(overlay.drawFrame(at: 1.1))
        }
        XCTAssertEqual(layer.nextDrawableCount, 3)
        XCTAssertEqual(gate.signaledValue, 0)
        overlay.stopAndHide()
        XCTAssertTrue(overlay.isHidden)
        XCTAssertEqual(layer.nextDrawableCount, 3, "clearing a hidden overlay must respect the same limit")
        gate.signaledValue = 1
        ctx.waitForGPU()

        // A deferred clear must not leak the old trail when animation restarts.
        layer.available = false
        overlay.startAnimating(at: 1.12)
        XCTAssertTrue(overlay.hasActiveDisplayLinkForTesting)
        for _ in 0..<4 {
            XCTAssertTrue(overlay.drawFrame(at: 1.15))
            XCTAssertTrue(overlay.isHidden)
        }
        layer.available = true
        XCTAssertTrue(overlay.drawFrame(at: 1.2))
        XCTAssertFalse(overlay.isHidden)
        ctx.waitForGPU()
        XCTAssertEqual(layer.nextDrawableCount, 4)
        let active = try XCTUnwrap(layer.lastDrawable?.texture)
        XCTAssertTrue(readPixels(from: active).contains { $0 != 0 })
        XCTAssertFalse(overlay.drawFrame(at: 2))
        overlay.stopAndHide()
        ctx.waitForGPU()
        XCTAssertEqual(layer.nextDrawableCount, 5)
        let clear = try XCTUnwrap(layer.lastDrawable?.texture)
        XCTAssertTrue(readPixels(from: clear).allSatisfy { $0 == 0 })
        XCTAssertEqual(ctx.commitCount, count, "overlay passes are not terminal frames")
    }

    func testBusyRingDefersDrawBeforeRequestingDrawableAndRecovers() throws {
        let ctx = try requireMetal()
        let shaper = try XCTUnwrap(FontShaper.shared(scale: 1))
        let renderer = TerminalRenderer()
        let layer = SchedulingTestMetalLayer()
        layer.device = ctx.device
        layer.drawableSize = CGSize(width: 96, height: 64)
        layer.presentsWithTransaction = false
        var params = makeParams(shaper: shaper, viewportWidth: 96, viewportHeight: 64)
        renderer.snapshot.applyTestFrame(info: makeGridInfo(cols: 2, rows: 1), cells: [makeCell(65), makeCell(66)])

        // Hold the three submitted frames on the GPU. Release even if a draw unexpectedly waits.
        let gate = try XCTUnwrap(ctx.device.makeSharedEvent())
        let rescue = DispatchWorkItem { gate.signaledValue = 1 }
        DispatchQueue.global().asyncAfter(deadline: .now() + 3, execute: rescue)
        defer {
            rescue.cancel()
            gate.signaledValue = 1
        }
        let completed = DispatchGroup()
        params.onSubmit = { commands, _ in
            commands.encodeWaitForEvent(gate, value: 1)
            completed.enter()
            commands.addCompletedHandler { _ in completed.leave() }
        }
        for _ in 0..<3 {
            XCTAssertTrue(renderer.draw(layer: layer, params: params))
        }
        XCTAssertEqual(layer.nextDrawableCount, 3)

        // A resize arriving under pressure must survive until it can render both grids.
        renderer.snapshot.applyTestFrame(info: makeGridInfo(cols: 3, rows: 1, generation: 2),
                                         cells: [makeCell(65), makeCell(66), makeCell(67)])
        layer.drawableSize.width = 128
        params.viewportWidth = 128
        params.smoothResizeProgress = 0.25
        XCTAssertFalse(renderer.draw(layer: layer, params: params))
        XCTAssertEqual(gate.signaledValue, 0, "drawing waited for the GPU")
        gate.signaledValue = 1
        let requests = layer.nextDrawableCount
        XCTAssertEqual(requests, 3, "a busy ring must skip nextDrawable()")
        XCTAssertTrue(renderer.wantsAnotherFrame)
        XCTAssertNil(renderer.retryAt)

        guard completed.wait(timeout: .now() + 5) == .success else {
            return XCTFail("gated frames did not complete")
        }
        params.onSubmit = nil
        layer.available = false
        for _ in 0..<4 {
            XCTAssertFalse(renderer.draw(layer: layer, params: params))
            XCTAssertFalse(renderer.hasActiveResizeTexturesForTesting)
        }
        layer.available = true
        XCTAssertTrue(renderer.draw(layer: layer, params: params))
        XCTAssertTrue(renderer.hasActiveResizeTexturesForTesting)
        XCTAssertEqual(layer.nextDrawableCount, requests + 1)
        XCTAssertFalse(renderer.wantsAnotherFrame)
    }

    #if DEBUG
    func testAbortedResizeRecapturesPreviousGridBeforeCompositing() throws {
        let ctx = try requireMetal()
        let shaper = try XCTUnwrap(FontShaper.shared(scale: 1))
        let renderer = TerminalRenderer()
        let layer = SchedulingTestMetalLayer()
        layer.device = ctx.device
        layer.drawableSize = CGSize(width: 96, height: 64)
        var params = makeParams(shaper: shaper, viewportWidth: 96, viewportHeight: 64)
        renderer.snapshot.applyTestFrame(info: makeGridInfo(cols: 2, rows: 1), cells: [makeCell(65), makeCell(66)])
        XCTAssertTrue(renderer.draw(layer: layer, params: params))
        ctx.waitForGPU()

        renderer.snapshot.applyTestFrame(info: makeGridInfo(cols: 3, rows: 1, generation: 2),
                                         cells: [makeCell(65), makeCell(66), makeCell(67)])
        layer.drawableSize.width = 128
        params.viewportWidth = 128
        params.smoothResizeProgress = 0.25
        renderer.failLiveBufferForTesting = true
        XCTAssertFalse(renderer.draw(layer: layer, params: params))
        XCTAssertFalse(renderer.isResizeTransitionActive, "The previous texture was never submitted")
        renderer.failLiveBufferForTesting = false
        XCTAssertTrue(renderer.draw(layer: layer, params: params))
        XCTAssertTrue(renderer.isResizeTransitionActive, "The failed pass must keep its source grid")
        ctx.waitForGPU()
    }
    #endif

    func testTransactionDrawDefersWhenPreviousCommandsAreUnscheduled() throws {
        let ctx = try requireMetal()
        let (overlay, overlayLayer) = try cursorOverlay(in: ctx)
        overlayLayer.presentsWithTransaction = true
        let shaper = try XCTUnwrap(FontShaper.shared(scale: 1))
        let renderer = TerminalRenderer()
        let layer = SchedulingTestMetalLayer()
        layer.device = ctx.device
        layer.drawableSize = CGSize(width: 96, height: 64)
        layer.presentsWithTransaction = true
        let params = makeParams(shaper: shaper, viewportWidth: 96, viewportHeight: 64)
        renderer.snapshot.applyTestFrame(info: makeGridInfo(cols: 2, rows: 1), cells: [makeCell(65), makeCell(66)])

        // Leave a gap at the head of the queue. No driver can schedule the
        // following buffer until that gap closes. Release it even on regression.
        let head = try XCTUnwrap(ctx.queue.makeCommandBuffer())
        let earlier = try XCTUnwrap(ctx.queue.makeCommandBuffer())
        let release = DispatchSemaphore(value: 0)
        let completed = DispatchSemaphore(value: 0)
        earlier.addCompletedHandler { _ in completed.signal() }
        head.enqueue()
        DispatchQueue.global().async {
            _ = release.wait(timeout: .now() + 3)
            head.commit()
        }
        ctx.commit(earlier, countsAsFrame: false)
        XCTAssertTrue(overlay.drawFrame(at: 1.1))
        XCTAssertEqual(overlayLayer.nextDrawableCount, 0)
        XCTAssertFalse(renderer.draw(layer: layer, params: params))
        XCTAssertEqual(head.status, .enqueued, "the UI waited for the queue")
        XCTAssertEqual(layer.nextDrawableCount, 0)
        XCTAssertTrue(renderer.wantsAnotherFrame)
        release.signal()
        guard completed.wait(timeout: .now() + 5) == .success else {
            return XCTFail("the shared queue did not drain")
        }
        XCTAssertEqual(earlier.status, .completed)
        XCTAssertTrue(overlay.drawFrame(at: 1.2))
        XCTAssertEqual(overlayLayer.presentCount, 1)
        XCTAssertTrue(renderer.draw(layer: layer, params: params))
        XCTAssertEqual(layer.presentCount, 1)
        XCTAssertFalse(renderer.wantsAnotherFrame)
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
        XCTAssertEqual(shaper.rowCacheBytesForTesting, 0)
    }

    func testShapeRowCacheCollisionsPromotionAndRotation() {
        var cache = ShapeRowCache(maxEntries: 4, maxBytes: 10_000)
        let k1 = ShapeKey(cells: [0x41], clusters: [:])
        let k2 = ShapeKey(cells: [0x42], clusters: [:])
        let k3 = ShapeKey(cells: [0x43], clusters: [:])
        let k4 = ShapeKey(cells: [0x44], clusters: [:])
        let g1 = [ShapedGlyph(col: 0, x: 0, y: 0, font: 0, glyph: 1, color: false)]
        let g2 = [ShapedGlyph(col: 0, x: 0, y: 0, font: 0, glyph: 2, color: false)]
        let g3 = [ShapedGlyph(col: 0, x: 0, y: 0, font: 0, glyph: 3, color: false)]

        // Forced hash collisions populate bucket.first and bucket.overflow.
        cache.store(hash: 42, key: k1, glyphs: g1, bytes: 100)
        cache.store(hash: 42, key: k2, glyphs: g2, bytes: 100)
        cache.store(hash: 42, key: k3, glyphs: g3, bytes: 100)
        XCTAssertEqual(cache.currentCount, 3)
        XCTAssertEqual(cache.currentBytes, 300)

        // Duplicate inserts in first or overflow do not increment count or bytes.
        cache.store(hash: 42, key: k1, glyphs: g1, bytes: 100)
        cache.store(hash: 42, key: k2, glyphs: g2, bytes: 100)
        XCTAssertEqual(cache.currentCount, 3)
        XCTAssertEqual(cache.currentBytes, 300)

        // Exact key matching distinguishes colliding keys and rejects misses.
        XCTAssertEqual(cache.lookup(hash: 42, cells: k1.cells, clusters: k1.clusters)?.map(\.glyph), [1])
        XCTAssertEqual(cache.lookup(hash: 42, cells: k2.cells, clusters: k2.clusters)?.map(\.glyph), [2])
        XCTAssertEqual(cache.lookup(hash: 42, cells: k3.cells, clusters: k3.clusters)?.map(\.glyph), [3])
        XCTAssertNil(cache.lookup(hash: 42, cells: k4.cells, clusters: k4.clusters))

        // Rotation moves current generation to previous.
        cache.rotate()
        XCTAssertEqual(cache.currentCount, 0)
        XCTAssertEqual(cache.currentBytes, 0)
        XCTAssertEqual(cache.previousCount, 3)

        // Promoting k2 from overflow leaves k1 (first) and k3 (overflow) in previous.
        XCTAssertEqual(cache.lookup(hash: 42, cells: k2.cells, clusters: k2.clusters)?.map(\.glyph), [2])
        XCTAssertEqual(cache.previousCount, 2)
        XCTAssertEqual(cache.currentCount, 1)

        // Promoting k1 from first with non-empty overflow moves k3 into bucket.first.
        XCTAssertEqual(cache.lookup(hash: 42, cells: k1.cells, clusters: k1.clusters)?.map(\.glyph), [1])
        XCTAssertEqual(cache.previousCount, 1)
        XCTAssertEqual(cache.currentCount, 2)

        // Colliding miss on previous preserves remaining entry k3 in previous.
        XCTAssertNil(cache.lookup(hash: 42, cells: k4.cells, clusters: k4.clusters))
        XCTAssertEqual(cache.previousCount, 1)
        XCTAssertEqual(cache.lookup(hash: 42, cells: k3.cells, clusters: k3.clusters)?.map(\.glyph), [3])
        XCTAssertEqual(cache.previousCount, 0)
        XCTAssertEqual(cache.currentCount, 3)

        // Exceeding maxEntries triggers automatic rotation.
        cache.store(hash: 42, key: k4, glyphs: g1, bytes: 100)
        XCTAssertEqual(cache.currentCount, 4)
        let k5 = ShapeKey(cells: [0x45], clusters: [:])
        cache.store(hash: 99, key: k5, glyphs: g1, bytes: 100)
        XCTAssertEqual(cache.previousCount, 4)
        XCTAssertEqual(cache.currentCount, 1)

        // Exceeding maxBytes triggers automatic rotation.
        var byteBounded = ShapeRowCache(maxEntries: 100, maxBytes: 250)
        byteBounded.store(hash: 1, key: k1, glyphs: g1, bytes: 100)
        byteBounded.store(hash: 2, key: k2, glyphs: g2, bytes: 100)
        XCTAssertEqual(byteBounded.currentCount, 2)
        XCTAssertEqual(byteBounded.currentBytes, 200)
        byteBounded.store(hash: 3, key: k3, glyphs: g3, bytes: 100)
        XCTAssertEqual(byteBounded.previousCount, 2)
        XCTAssertEqual(byteBounded.currentCount, 1)
        XCTAssertEqual(byteBounded.currentBytes, 100)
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

    func testRendererShiftProvenanceAndCoalescedShiftsPixelParity() throws {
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
            let link: UInt16 = if r == 4 && c >= 2 && c <= 6 { 7 }
                else if r == 65 && c >= 1 && c <= 4 { 9 }
                else { 0 }
            return makeCell(ch, link: link)
        }

        func assertParity(info: thurm_grid_info, cells: [thurm_cell],
                          focused: Bool = true, cursorOn: Bool = true,
                          hoverLink: UInt16 = 0, hoverSpan: (row: Int, start: Int, end: Int)? = nil,
                          file: StaticString = #filePath, line: UInt = #line) throws {
            let params = makeParams(shaper: shaper, viewportWidth: vpW, viewportHeight: vpH,
                                    focused: focused, cursorOn: cursorOn,
                                    hoverLink: hoverLink, hoverSpan: hoverSpan)
            cachedRenderer.snapshot.applyTestFrame(info: info, cells: cells)
            XCTAssertTrue(cachedRenderer.draw(layer: cachedLayer, params: params), file: file, line: line)

            let freshRenderer = TerminalRenderer(imageCache: ImageTextureCache(cap: 4096))
            var fullInfo = info
            fullInfo.shift = 0
            fullInfo.dirty_rows = UInt64.max
            freshRenderer.snapshot.applyTestFrame(info: fullInfo, cells: cells)
            XCTAssertTrue(freshRenderer.draw(layer: uncachedLayer, params: params), file: file, line: line)

            ctx.waitForGPU()
            let actual = readPixels(from: try XCTUnwrap(cachedLayer.lastDrawable?.texture))
            let expected = readPixels(from: try XCTUnwrap(uncachedLayer.lastDrawable?.texture))
            XCTAssertEqual(actual, expected, "Metal pixel mismatch vs fresh uncached renderer", file: file, line: line)
        }

        // 1. Initial draw with blockCursor(5, 2), hoverLink=7 (row 4), hoverSpan=(10, 1..5).
        try assertParity(
            info: makeGridInfo(cols: cols, rows: rows, generation: 1, dirtyRows: UInt64.max, cursorRow: 5, cursorCol: 2),
            cells: cells, focused: true, hoverLink: 7, hoverSpan: (row: 10, start: 1, end: 5)
        )
        XCTAssertEqual(cachedRenderer.lastRebuiltRowCount, rows)

        // 2. Shift up (-1): row 4 link -> row 3 (reused!), row 5 cursor -> row 4, row 10 span -> row 9,
        // row 65 link -> row 64, exposed row 69 marked dirty via bit 63.
        cells.removeFirst(cols)
        cells.append(contentsOf: (0..<cols).map { c in makeCell(UInt32(0x30 + c)) })
        try assertParity(
            info: makeGridInfo(cols: cols, rows: rows, generation: 2, dirtyRows: UInt64(1) << 63, shift: -1,
                               cursorRow: 5, cursorCol: 2),
            cells: cells, focused: true, hoverLink: 7, hoverSpan: (row: 10, start: 1, end: 5)
        )
        XCTAssertEqual(cachedRenderer.lastRebuiltRowCount, (rows - 63) + 4)

        // 3. Shift down (+2) while toggling !focused (hollowBlock clears old block cursor on shifted row 7),
        // clearing hoverLink=0 (rebuilds shifted link rows 5 & 66), and moving hoverSpan WITH shifted text
        // from row 10 -> row 12 (row 12 reused!).
        cells.removeLast(cols * 2)
        cells.insert(contentsOf: (0..<(cols * 2)).map { idx in makeCell(UInt32(0x61 + (idx % 26))) }, at: 0)
        try assertParity(
            info: makeGridInfo(cols: cols, rows: rows, generation: 3, dirtyRows: 0b11, shift: 2,
                               cursorRow: 7, cursorCol: 2),
            cells: cells, focused: false, hoverLink: 0, hoverSpan: (row: 12, start: 1, end: 5)
        )
        XCTAssertEqual(cachedRenderer.lastRebuiltRowCount, 2 + 1 + 2) // rows 0,1 + old cursor row 7 + link rows 5,66

        // 4. Shift up (-1) while changing hoverLink=9 and clearing hoverSpan=nil.
        cells.removeFirst(cols)
        cells.append(contentsOf: (0..<cols).map { c in makeCell(UInt32(0x41 + c)) })
        try assertParity(
            info: makeGridInfo(cols: cols, rows: rows, generation: 4, dirtyRows: UInt64(1) << 63, shift: -1,
                               cursorRow: 7, cursorCol: 2),
            cells: cells, focused: false, hoverLink: 9, hoverSpan: nil
        )
        // Bit 63 (rows 63..69, including link 9 row 65) + shifted link 7 row 4 + cleared span row 11.
        XCTAssertEqual(cachedRenderer.lastRebuiltRowCount, (rows - 63) + 2)

        // 5. Opposite-direction coalesced shifts before draw trigger full rebuild with pixel parity.
        cells.removeFirst(cols)
        cells.append(contentsOf: (0..<cols).map { c in makeCell(UInt32(0x30 + c)) })
        cachedRenderer.snapshot.applyTestFrame(
            info: makeGridInfo(cols: cols, rows: rows, generation: 5, dirtyRows: UInt64(1) << 63, shift: -1,
                               cursorRow: 7, cursorCol: 2),
            cells: cells
        )
        cells.removeLast(cols)
        cells.insert(contentsOf: (0..<cols).map { c in makeCell(UInt32(0x61 + c)) }, at: 0)
        try assertParity(
            info: makeGridInfo(cols: cols, rows: rows, generation: 6, dirtyRows: 1, shift: 1,
                               cursorRow: 7, cursorCol: 2),
            cells: cells, focused: false, hoverLink: 9, hoverSpan: nil
        )
        XCTAssertEqual(cachedRenderer.lastRebuiltRowCount, rows)
    }

    func testRendererFractionalScrollYAndPeekParityAndRecovery() throws {
        let ctx = try requireMetal()
        let shaper = try XCTUnwrap(FontShaper(config: AppConfig(), fontSize: 13, scale: 1, device: ctx.device))
        let cols = 12
        let rows = 8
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

        let cells = (0..<(cols * rows)).map { idx in
            makeCell(UInt32(0x41 + (idx % 26)), flags: CellFlag.defaultBackground | CellFlag.strikeout)
        }
        let peek = (0..<cols).map { c in
            makeCell(UInt32(0x61 + c), flags: CellFlag.defaultBackground | CellFlag.strikeout)
        }

        func assertParity(info: thurm_grid_info, scrollY: Float, peekCells: [thurm_cell],
                          file: StaticString = #filePath, line: UInt = #line) throws {
            let params = makeParams(shaper: shaper, viewportWidth: vpW, viewportHeight: vpH, scrollY: scrollY)
            cachedRenderer.snapshot.applyTestFrame(info: info, cells: cells, peekCells: peekCells)
            XCTAssertTrue(cachedRenderer.draw(layer: cachedLayer, params: params), file: file, line: line)

            let freshRenderer = TerminalRenderer(imageCache: ImageTextureCache(cap: 4096))
            freshRenderer.snapshot.applyTestFrame(info: info, cells: cells, peekCells: peekCells)
            XCTAssertTrue(freshRenderer.draw(layer: uncachedLayer, params: params), file: file, line: line)

            ctx.waitForGPU()
            let actual = readPixels(from: try XCTUnwrap(cachedLayer.lastDrawable?.texture))
            let expected = readPixels(from: try XCTUnwrap(uncachedLayer.lastDrawable?.texture))
            XCTAssertEqual(actual, expected, "Fractional scrollY Metal pixel mismatch", file: file, line: line)
        }

        // 1. Steady integer scrollY populates cachedRows.
        try assertParity(info: makeGridInfo(cols: cols, rows: rows, generation: 1), scrollY: 0, peekCells: [])
        XCTAssertEqual(cachedRenderer.lastRebuiltRowCount, rows)

        // 2. Fractional scrollY (2.5) + peek row matches fresh uncached renderer bit-for-bit.
        try assertParity(info: makeGridInfo(cols: cols, rows: rows, generation: 2, dirtyRows: 0, hasPeek: true),
                         scrollY: 2.5, peekCells: peek)
        XCTAssertEqual(cachedRenderer.lastRebuiltRowCount, rows)

        // 3. Returning to integer scrollY=0.0 rebuilds cachedRows cleanly and then reuses them.
        try assertParity(info: makeGridInfo(cols: cols, rows: rows, generation: 3, dirtyRows: 0, hasPeek: false),
                         scrollY: 0, peekCells: [])
        XCTAssertEqual(cachedRenderer.lastRebuiltRowCount, rows)
        try assertParity(info: makeGridInfo(cols: cols, rows: rows, generation: 3, dirtyRows: 0, hasPeek: false),
                         scrollY: 0, peekCells: [])
        XCTAssertEqual(cachedRenderer.lastRebuiltRowCount, 0)
    }

    func testOversizedClusterDoesNotSchedulePermanentRetry() throws {
        let ctx = try requireMetal()
        let shaper = try XCTUnwrap(FontShaper(config: AppConfig(), fontSize: 13, scale: 1, device: ctx.device))
        let renderer = TerminalRenderer(imageCache: ImageTextureCache(cap: 4096))
        let layer = SchedulingTestMetalLayer()
        layer.device = ctx.device
        layer.presentsWithTransaction = true
        layer.drawableSize = CGSize(width: 96, height: 64)
        let params = makeParams(shaper: shaper, viewportWidth: 96, viewportHeight: 64)
        let cells = [makeCell(65), makeCell(66)]
        let info = makeGridInfo(cols: 2, rows: 1, dirtyRows: UInt64.max)
        renderer.snapshot.applyTestFrame(info: info, cells: cells,
                                         rowClusters: [[0: String(repeating: "x", count: 1_048_577)]])
        XCTAssertTrue(renderer.draw(layer: layer, params: params))
        XCTAssertNil(renderer.retryAt)
        ctx.waitForGPU()
        let rendered = readPixels(from: try XCTUnwrap(layer.lastDrawable?.texture))
        let fresh = TerminalRenderer(imageCache: ImageTextureCache(cap: 4096))
        fresh.snapshot.applyTestFrame(info: info, cells: cells)
        XCTAssertTrue(fresh.draw(layer: layer, params: params))
        ctx.waitForGPU()
        XCTAssertEqual(rendered, readPixels(from: try XCTUnwrap(layer.lastDrawable?.texture)))
    }

    func testRendererHadRetryFailureRecoveryAndAtlasWipeRetryReset() throws {
        let ctx = try requireMetal()
        let config = AppConfig()
        let cols = 8
        let rows = 6
        let shaperA = try XCTUnwrap(FontShaper(config: config, fontSize: 13, scale: 1, device: ctx.device))
        let vpW = cols * shaperA.cellWidth + 8
        let vpH = rows * shaperA.cellHeight + 8

        var cellsA = [thurm_cell](repeating: makeCell(0x41), count: cols * rows)
        cellsA[3 * cols + 2] = makeCell(0x42)

        let rendererA = TerminalRenderer(imageCache: ImageTextureCache(cap: 4096))
        rendererA.prepareRowForTesting = { $0 != 3 }
        let layerA = SchedulingTestMetalLayer()
        layerA.device = ctx.device
        layerA.presentsWithTransaction = true
        layerA.drawableSize = CGSize(width: vpW, height: vpH)

        let paramsA = makeParams(shaper: shaperA, viewportWidth: vpW, viewportHeight: vpH)
        let infoA = makeGridInfo(cols: cols, rows: rows, generation: 1, dirtyRows: UInt64.max)
        rendererA.snapshot.applyTestFrame(info: infoA, cells: cellsA)
        XCTAssertTrue(rendererA.draw(layer: layerA, params: paramsA))
        XCTAssertNotNil(rendererA.retryAt)
        XCTAssertEqual(rendererA.lastRebuiltRowCount, rows)

        // Only the failed row should rebuild.
        rendererA.prepareRowForTesting = nil
        XCTAssertTrue(rendererA.draw(layer: layerA, params: paramsA))
        XCTAssertNil(rendererA.retryAt)
        XCTAssertEqual(rendererA.lastRebuiltRowCount, 1)

        let freshShaper = try XCTUnwrap(FontShaper(config: config, fontSize: 13, scale: 1, device: ctx.device))
        let freshRenderer = TerminalRenderer(imageCache: ImageTextureCache(cap: 4096))
        let freshLayer = SchedulingTestMetalLayer()
        freshLayer.device = ctx.device
        freshLayer.presentsWithTransaction = true
        freshLayer.drawableSize = CGSize(width: vpW, height: vpH)
        freshRenderer.snapshot.applyTestFrame(info: infoA, cells: cellsA)
        XCTAssertTrue(freshRenderer.draw(layer: freshLayer, params: makeParams(shaper: freshShaper, viewportWidth: vpW, viewportHeight: vpH)))
        ctx.waitForGPU()
        XCTAssertEqual(
            readPixels(from: try XCTUnwrap(layerA.lastDrawable?.texture)),
            readPixels(from: try XCTUnwrap(freshLayer.lastDrawable?.texture))
        )

        // Part B: Pass-1 transient failure followed by atlas wipe resets retryAt = nil before pass 2.
        let shaperB = try XCTUnwrap(FontShaper(config: config, fontSize: 13, scale: 1, device: ctx.device))
        let native = try XCTUnwrap(shaperB.glyphs.rustRows)
        var cellsB = [thurm_cell](repeating: makeCell(32), count: cols * rows)
        cellsB[0] = makeCell(0x41) // row 0 triggers call #1 failure -> sets retryAt
        let distinctScalars: [UInt32] = Array(0x42...0x5A) + Array(0x61...0x70)
        for (idx, scalar) in distinctScalars.enumerated() {
            let slot = cols + idx
            if slot < cellsB.count { cellsB[slot] = makeCell(scalar) }
        }

        let rendererB = TerminalRenderer(imageCache: ImageTextureCache(cap: 4096))
        var firstPass = true
        rendererB.prepareRowForTesting = { row in
            guard firstPass else { return true }
            if row == 0 { return false }
            if row == 2 {
                firstPass = false
                XCTAssertTrue(thurm_rows_reset_gray(native.handle))
            }
            return true
        }
        let layerB = SchedulingTestMetalLayer()
        layerB.device = ctx.device
        layerB.presentsWithTransaction = true
        layerB.drawableSize = CGSize(width: vpW, height: vpH)

        let infoB = makeGridInfo(cols: cols, rows: rows, generation: 1, dirtyRows: UInt64.max)
        rendererB.snapshot.applyTestFrame(info: infoB, cells: cellsB)
        XCTAssertTrue(rendererB.draw(layer: layerB, params: makeParams(shaper: shaperB, viewportWidth: vpW, viewportHeight: vpH)))
        XCTAssertEqual(shaperB.glyphs.grayTextureEpoch, 1, "expected atlas wipe during pass 1")
        XCTAssertNil(rendererB.retryAt, "pass-2 success after atlas wipe must clear pass-1 retryAt")

        let freshRendererB = TerminalRenderer(imageCache: ImageTextureCache(cap: 4096))
        let freshLayerB = SchedulingTestMetalLayer()
        freshLayerB.device = ctx.device
        freshLayerB.presentsWithTransaction = true
        freshLayerB.drawableSize = CGSize(width: vpW, height: vpH)
        freshRendererB.snapshot.applyTestFrame(info: infoB, cells: cellsB)
        XCTAssertTrue(freshRendererB.draw(layer: freshLayerB, params: makeParams(shaper: freshShaper, viewportWidth: vpW, viewportHeight: vpH)))
        ctx.waitForGPU()
        XCTAssertEqual(
            readPixels(from: try XCTUnwrap(layerB.lastDrawable?.texture)),
            readPixels(from: try XCTUnwrap(freshLayerB.lastDrawable?.texture))
        )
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
        nowLock.withLock { $0 = 100.011 }
        cb.present(drawable)
        cb.commit()
        cb.waitUntilCompleted()

        nowLock.withLock { $0 = 100.015 }
        perf.rendered(pane: pane, start: 100.006, generation: 1)
        perf.skippedClean(pane: pane)

        // Advance past 1s and flush synchronously on the background log queue.
        nowLock.withLock { $0 = 101.2 }
        perf.flushNowForTesting()

        let text = try String(contentsOf: logURL, encoding: .utf8)
        XCTAssertTrue(text.contains("perf pane 99:"), "expected perf line in \(text)")
        XCTAssertTrue(text.contains("skipped 1/s"), "expected skipped count in \(text)")
        let fields = text.components(separatedBy: " | ")
        let key = try XCTUnwrap(fields.first { $0.hasPrefix("key->presented ") })
        XCTAssertTrue(key.hasSuffix("(n=2)"), "expected both overlapping keys attributed in \(key)")
        XCTAssertTrue(text.contains("submit->completion p50 3.00 "), text)
        for (name, start, end) in [("gpu", cb.gpuStartTime, cb.gpuEndTime),
                                   ("kernel", cb.kernelStartTime, cb.kernelEndTime)] {
            let field = try XCTUnwrap(fields.first { $0.hasPrefix("\(name) p50 ") })
            if start > 0, end > start {
                let duration = String(format: "%.2f", (end - start) * 1000)
                XCTAssertTrue(field.hasPrefix("\(name) p50 \(duration) "), field)
                XCTAssertTrue(field.hasSuffix("(n=1)"), field)
            } else {
                XCTAssertTrue(field.hasSuffix("(n=0)"), field)
            }
        }
    }

    func testPerfRequiresRealPresentationTimestampsAcrossLogWindows() throws {
        let ctx = try requireMetal()
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: false)
        defer { try? FileManager.default.removeItem(at: dir) }
        let log = dir.appendingPathComponent("perf.log")
        let clock = OSAllocatedUnfairLock(initialState: 100.0)
        let perf = Perf(logPath: log.path, enabled: false) { clock.withLock { $0 } }
        let pane = PaneKey.local(98)
        let layer = SchedulingTestMetalLayer()
        layer.device = ctx.device
        layer.drawableSize = CGSize(width: 64, height: 64)

        func submit(_ generation: UInt64, time: Double) throws -> any CAMetalDrawable {
            layer.simulatedPresentedTime = time
            let drawable = try XCTUnwrap(layer.nextDrawable())
            let commands = try XCTUnwrap(ctx.queue.makeCommandBuffer())
            perf.attachHandlers(pane: pane, generation: generation, renderStart: 100,
                                commands: commands, drawable: drawable)
            commands.commit()
            commands.waitUntilCompleted()
            return drawable
        }

        for (index, time) in [0, -1, Double.nan, .infinity, 99.9].enumerated() {
            perf.key(pane: pane)
            try submit(UInt64(index + 1), time: time).present()
        }
        perf.key(pane: pane)
        clock.withLock { $0 = 100.004 }
        perf.key(pane: pane)
        clock.withLock { $0 = 100.008 }
        try submit(6, time: 100.014).present()
        let late = try submit(6, time: 100.024)
        let absent = try submit(6, time: 0)
        perf.flushNowForTesting()

        // These draws have no pending keys or other activity in the new log window.
        late.present()
        absent.present()
        perf.flushNowForTesting()
        let lines = try String(contentsOf: log, encoding: .utf8).components(separatedBy: "\n")
            .filter { $0.hasPrefix("perf pane 98:") }
        let first = try XCTUnwrap(lines.first)
        let samples = first.components(separatedBy: " | ").first { $0.hasPrefix("key->presented ") }
        XCTAssertEqual(samples, "key->presented p50 14.0 p95 14.0 p99 14.0 avg 12.0 max 14.0 ms (n=2)")
        XCTAssertTrue(first.contains("presentation shown 1 unpresented 4 stale 1"), first)
        XCTAssertEqual(lines.count, 2)
        XCTAssertTrue(lines.last?.contains("presentation shown 1 unpresented 1 stale 0") == true)
    }

    // MARK: - 9. CAMetalLayer displaySyncEnabled and frameArrived pacing

    func testBackingLayerKeepsDisplaySyncEnabledForOpaqueAndTranslucentPanes() throws {
        _ = try requireMetal()
        for opacity: CGFloat in [1.0, 0.85] {
            SessionManager.shared.config.opacity = opacity
            let view = TerminalView(pane: .local(200))
            defer { view.detach() }
            let layer = try XCTUnwrap(view.layer as? CAMetalLayer)
            XCTAssertTrue(layer.displaySyncEnabled, "displaySyncEnabled must remain true at opacity \(opacity)")
            XCTAssertEqual(layer.isOpaque, opacity >= 1.0)
        }
    }

    func testFrameArrivedDeferredRenderRespectsInterveningRenderAndCancelOnHide() throws {
        let ctx = try requireMetal()
        let window = makeWindow()
        let view = TerminalView(pane: .local(201))
        view.frame = NSRect(x: 0, y: 0, width: 600, height: 400)
        let layer = try installLayer(on: view)
        var now: CFTimeInterval = 100.0
        var scheduled: [(wait: TimeInterval, run: @MainActor () -> Void)] = []
        view.renderClockForTesting = { now }
        view.deferredRenderSchedulerForTesting = { wait, run in
            scheduled.append((wait, run))
        }

        window.contentView?.addSubview(view)
        defer {
            view.detach()
            view.removeFromSuperview()
        }
        view.metricsChanged()
        view.accessibilitySnapshot.show(lines: Array(repeating: "frame-0", count: view.rows), cols: view.cols)
        view.renderNow()
        ctx.waitForGPU()
        let drawsAfterInitial = layer.nextDrawableCount
        XCTAssertGreaterThan(drawsAfterInitial, 0)

        let fps = Double(window.screen?.maximumFramesPerSecond ?? 60)
        let interval = 1.0 / max(30.0, fps)

        // Arrival inside the refresh interval defers instead of drawing immediately.
        now += interval * 0.25
        view.accessibilitySnapshot.show(lines: Array(repeating: "frame-1", count: view.rows), cols: view.cols)
        view.needsRender = true
        view.frameArrived()
        XCTAssertEqual(layer.nextDrawableCount, drawsAfterInitial)
        XCTAssertEqual(scheduled.count, 1)

        // An intervening render (e.g. displayTick) draws frame-1 and advances lastRenderTime.
        now += interval * 0.50 // t = 0.75 * interval
        view.renderNow()
        ctx.waitForGPU()
        let drawsAfterIntervening = layer.nextDrawableCount
        XCTAssertEqual(drawsAfterIntervening, drawsAfterInitial + 1)

        // New output arrives right after the intervening render, then the original timer fires at t = 1.0 * interval.
        // Because only 0.25 * interval elapsed since the intervening render, it must reschedule rather than double-draw.
        now += interval * 0.25 // t = 1.00 * interval (0.25 since intervening render)
        view.accessibilitySnapshot.show(lines: Array(repeating: "frame-2", count: view.rows), cols: view.cols)
        view.needsRender = true
        let firstDeferred = scheduled.removeFirst()
        firstDeferred.run()
        XCTAssertEqual(layer.nextDrawableCount, drawsAfterIntervening, "must not double-draw inside the same refresh interval")
        XCTAssertEqual(scheduled.count, 1, "must reschedule for the remaining refresh interval")
        XCTAssertGreaterThan(scheduled[0].wait, interval * 0.5)

        // Once the remaining interval elapses, the rescheduled callback draws frame-2.
        now += scheduled[0].wait + 0.001
        let secondDeferred = scheduled.removeFirst()
        secondDeferred.run()
        ctx.waitForGPU()
        XCTAssertEqual(layer.nextDrawableCount, drawsAfterIntervening + 1)
        XCTAssertTrue(scheduled.isEmpty)

        // Hiding cancels a pending deferred render so a stale callback cannot fire or block future arrivals.
        now += interval * 0.25
        view.accessibilitySnapshot.show(lines: Array(repeating: "frame-3", count: view.rows), cols: view.cols)
        view.needsRender = true
        view.frameArrived()
        XCTAssertEqual(scheduled.count, 1)
        let staleDeferred = scheduled.removeFirst()
        view.isHidden = true
        XCTAssertFalse(view.subscribed)

        // Unhide after the interval, then fire the stale deferred callback: it must be ignored.
        now += interval * 2.0
        view.isHidden = false
        ctx.waitForGPU()
        let drawsAfterUnhide = layer.nextDrawableCount
        now += interval * 2.0
        view.accessibilitySnapshot.show(lines: Array(repeating: "frame-4", count: view.rows), cols: view.cols)
        view.needsRender = true
        staleDeferred.run()
        XCTAssertEqual(layer.nextDrawableCount, drawsAfterUnhide, "cancelled deferred callback must not fire after unhide")

        // New arrival after unhide is not blocked by stale renderScheduled state and renders immediately.
        view.frameArrived()
        ctx.waitForGPU()
        XCTAssertEqual(layer.nextDrawableCount, drawsAfterUnhide + 1)
    }
}
