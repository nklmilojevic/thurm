import AppKit
import Metal
import os
import QuartzCore
import XCTest
@testable import Thurm

/// Offscreen Metal drawable for exercising `TerminalView.renderNow()` in unit tests without
/// requiring a visible screen or window server presentation.
private final class FirstPaintDrawable: NSObject, CAMetalDrawable {
    let texture: MTLTexture
    unowned let layer: CAMetalLayer
    var presentedTime: CFTimeInterval = 0
    let drawableID: Int = 0
    private let onPresent: () -> Void
    private var presentScheduledHandlers: [(any MTLDrawable) -> Void] = []
    private var presentedHandlers: [MTLDrawablePresentedHandler] = []

    init(texture: MTLTexture, layer: CAMetalLayer, onPresent: @escaping () -> Void) {
        self.texture = texture
        self.layer = layer
        self.onPresent = onPresent
    }

    func present() {
        presentedTime = CACurrentMediaTime()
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

private final class FirstPaintMetalLayer: CAMetalLayer {
    private let countLock = OSAllocatedUnfairLock(initialState: 0)
    var presentCount: Int {
        countLock.withLock { $0 }
    }

    override func nextDrawable() -> (any CAMetalDrawable)? {
        guard let device, drawableSize.width >= 1, drawableSize.height >= 1 else { return nil }
        let descriptor = MTLTextureDescriptor.texture2DDescriptor(
            pixelFormat: .bgra8Unorm,
            width: Int(drawableSize.width),
            height: Int(drawableSize.height),
            mipmapped: false
        )
        descriptor.usage = .renderTarget
        descriptor.storageMode = .shared
        guard let texture = device.makeTexture(descriptor: descriptor) else { return nil }
        return FirstPaintDrawable(texture: texture, layer: self) { [weak self] in
            self?.countLock.withLock { $0 += 1 }
        }
    }
}

/// Window whose occlusion state is controlled deterministically by tests.
private final class OcclusionControllableWindow: NSWindow {
    var mockOcclusionState: NSWindow.OcclusionState = [.visible]

    override var occlusionState: NSWindow.OcclusionState {
        mockOcclusionState
    }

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
final class TerminalFirstPaintTests: XCTestCase {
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

    private func requireMetal() throws {
        try XCTSkipIf(MTLCreateSystemDefaultDevice() == nil, "no Metal device")
        _ = try XCTUnwrap(MetalContext.shared, "Metal pipeline initialization failed")
    }

    private func makeWindow(size: NSSize = NSSize(width: 800, height: 400),
                            visible: Bool = true) -> OcclusionControllableWindow {
        let window = OcclusionControllableWindow(size: size)
        window.mockOcclusionState = visible ? [.visible] : []
        windows.append(window)
        return window
    }

    private func installLayer(on view: TerminalView) throws -> FirstPaintMetalLayer {
        let device = try XCTUnwrap(MetalContext.shared?.device)
        let layer = FirstPaintMetalLayer()
        layer.device = device
        layer.isOpaque = false
        layer.presentsWithTransaction = true
        layer.contentsScale = 2
        view.layer = layer
        return layer
    }

    // MARK: Decision helper tests

    func testShouldSuppressRenderFirstPaintWithValidSnapshotDrawsImmediately() {
        // First paint (!hasDrawn) with a valid snapshot at a mismatched size must paint
        // immediately rather than blank-stalling behind waitingForResizeFrame.
        XCTAssertFalse(TerminalView.shouldSuppressRender(
            hasDrawn: false,
            snapshotValid: true,
            sized: false,
            waitingForResizeFrame: true,
            resizeTimedOut: false,
            holdGridSize: false
        ))
    }

    func testShouldSuppressRenderFirstPaintWithInvalidSnapshotWaitsCleanly() {
        // Without a valid snapshot yet, waitingForResizeFrame still holds cleanly for the
        // initial grid or timeout.
        XCTAssertTrue(TerminalView.shouldSuppressRender(
            hasDrawn: false,
            snapshotValid: false,
            sized: false,
            waitingForResizeFrame: true,
            resizeTimedOut: false,
            holdGridSize: false
        ))
    }

    func testShouldSuppressRenderSubsequentResizeHoldsUntilSizedOrTimedOut() {
        // Once a frame is already on screen, mismatched frames are suppressed while a resize
        // is in flight (whether the snapshot is valid or invalid).
        for snapshotValid in [false, true] {
            XCTAssertTrue(TerminalView.shouldSuppressRender(
                hasDrawn: true,
                snapshotValid: snapshotValid,
                sized: false,
                waitingForResizeFrame: true,
                resizeTimedOut: false,
                holdGridSize: false
            ))
            // Clears as soon as the resized snapshot arrives.
            XCTAssertFalse(TerminalView.shouldSuppressRender(
                hasDrawn: true,
                snapshotValid: snapshotValid,
                sized: true,
                waitingForResizeFrame: true,
                resizeTimedOut: false,
                holdGridSize: false
            ))
            // Clears if the daemon did not answer in time.
            XCTAssertFalse(TerminalView.shouldSuppressRender(
                hasDrawn: true,
                snapshotValid: snapshotValid,
                sized: false,
                waitingForResizeFrame: true,
                resizeTimedOut: true,
                holdGridSize: false
            ))
        }
    }

    func testShouldSuppressRenderHoldGridSizeAlwaysDraws() {
        for hasDrawn in [false, true] {
            for snapshotValid in [false, true] {
                for sized in [false, true] {
                    for waiting in [false, true] {
                        for timedOut in [false, true] {
                            XCTAssertFalse(TerminalView.shouldSuppressRender(
                                hasDrawn: hasDrawn,
                                snapshotValid: snapshotValid,
                                sized: sized,
                                waitingForResizeFrame: waiting,
                                resizeTimedOut: timedOut,
                                holdGridSize: true
                            ))
                        }
                    }
                }
            }
        }
    }

    func testShouldSuppressRenderWhenNotWaitingAlwaysDraws() {
        for hasDrawn in [false, true] {
            for snapshotValid in [false, true] {
                for sized in [false, true] {
                    for timedOut in [false, true] {
                        XCTAssertFalse(TerminalView.shouldSuppressRender(
                            hasDrawn: hasDrawn,
                            snapshotValid: snapshotValid,
                            sized: sized,
                            waitingForResizeFrame: false,
                            resizeTimedOut: timedOut,
                            holdGridSize: false
                        ))
                    }
                }
            }
        }
    }

    // MARK: End-to-end TerminalView first paint & warm-hit tests

    func testFirstPaintDrawsValidMismatchedSnapshotImmediatelyAndSnapsOnResize() throws {
        try requireMetal()
        let window = makeWindow(size: NSSize(width: 800, height: 400), visible: false)
        let view = TerminalView(pane: .local(101))
        defer { view.detach() }
        view.frame = NSRect(x: 0, y: 0, width: 800, height: 400)
        let layer = try installLayer(on: view)
        window.contentView?.addSubview(view)

        // Pre-populate a valid warm snapshot whose dimensions differ from the view's grid.
        view.accessibilitySnapshot.show(lines: ["prompt$ echo warm"], cols: 40)
        XCTAssertTrue(view.accessibilitySnapshot.valid)
        XCTAssertNotEqual(view.cols, 40)
        XCTAssertFalse(view.hasDrawn)

        // Become visible: subscribes and enters waitingForResizeFrame because 40x1 != view grid.
        window.mockOcclusionState = [.visible]
        view.refreshSubscription()
        XCTAssertTrue(view.subscribed)
        XCTAssertTrue(view.waitingForResizeFrame)

        // First paint must NOT stall for 250 ms: it paints immediately pinned top-left and keeps
        // waitingForResizeFrame armed so subsequent mismatched frames hold this image.
        view.renderNow()
        XCTAssertEqual(layer.presentCount, 1)
        XCTAssertTrue(view.hasDrawn)
        XCTAssertTrue(view.waitingForResizeFrame)
        XCTAssertFalse(view.needsRender)
        let expectedGravity: CALayerContentsGravity = layer.contentsAreFlipped() ? .bottomLeft : .topLeft
        XCTAssertEqual(layer.contentsGravity, expectedGravity)
        let scale = window.backingScaleFactor
        XCTAssertEqual(layer.drawableSize, CGSize(width: (800 * scale).rounded(), height: (400 * scale).rounded()))

        // A follow-up render while still mismatched must hold the first-painted image.
        view.renderNow()
        XCTAssertEqual(layer.presentCount, 1)
        XCTAssertTrue(view.needsRender)
        XCTAssertTrue(view.waitingForResizeFrame)

        // Resizing again before the daemon answers must keep the held drawable size unstretched.
        let heldDrawableSize = layer.drawableSize
        view.setFrameSize(NSSize(width: 960, height: 480))
        XCTAssertEqual(layer.presentCount, 1)
        XCTAssertEqual(layer.drawableSize, heldDrawableSize)
        XCTAssertTrue(view.waitingForResizeFrame)

        // Once the daemon's resized snapshot matches (cols, rows), drawableSize and image snap cleanly.
        view.accessibilitySnapshot.show(lines: Array(repeating: "resized line", count: view.rows), cols: view.cols)
        view.renderNow()
        XCTAssertEqual(layer.presentCount, 2)
        XCTAssertFalse(view.waitingForResizeFrame)
        XCTAssertFalse(view.needsRender)
        XCTAssertEqual(layer.drawableSize, CGSize(width: (960 * scale).rounded(), height: (480 * scale).rounded()))
    }

    func testFirstPaintWithInvalidSnapshotWaitsUntilSnapshotArrives() throws {
        try requireMetal()
        let window = makeWindow(size: NSSize(width: 800, height: 400), visible: true)
        let view = TerminalView(pane: .local(102))
        defer { view.detach() }
        view.frame = NSRect(x: 0, y: 0, width: 800, height: 400)
        let layer = try installLayer(on: view)
        window.contentView?.addSubview(view)

        XCTAssertTrue(view.subscribed)
        XCTAssertFalse(view.accessibilitySnapshot.valid)
        XCTAssertTrue(view.waitingForResizeFrame)
        XCTAssertFalse(view.hasDrawn)

        // Invalid snapshot still waits cleanly while resize/attach is in flight.
        view.renderNow()
        XCTAssertEqual(layer.presentCount, 0)
        XCTAssertFalse(view.hasDrawn)
        XCTAssertTrue(view.needsRender)

        // As soon as initial attach arrives (even at a mismatched size), paint immediately.
        view.accessibilitySnapshot.show(lines: ["attached"], cols: 30)
        view.renderNow()
        XCTAssertEqual(layer.presentCount, 1)
        XCTAssertTrue(view.hasDrawn)
    }

    func testWarmHitMatchingSizeSkipsResizeWaitAndPaintsImmediatelyOnSubscription() throws {
        try requireMetal()
        let window = makeWindow(size: NSSize(width: 800, height: 400), visible: false)
        let view = TerminalView(pane: .local(103))
        defer { view.detach() }
        view.frame = NSRect(x: 0, y: 0, width: 800, height: 400)
        let layer = try installLayer(on: view)
        window.contentView?.addSubview(view)
        XCTAssertGreaterThan(view.cols, 0)
        XCTAssertGreaterThan(view.rows, 0)
        XCTAssertFalse(view.subscribed)
        XCTAssertEqual(layer.presentCount, 0)

        // Warm snapshot already matches the view's exact (cols, rows).
        view.accessibilitySnapshot.show(lines: Array(repeating: "warm", count: view.rows), cols: view.cols)

        // Becoming visible must not arm waitingForResizeFrame and must paint synchronously.
        window.mockOcclusionState = [.visible]
        view.refreshSubscription()
        XCTAssertTrue(view.subscribed)
        XCTAssertFalse(view.waitingForResizeFrame)
        XCTAssertEqual(layer.presentCount, 1)
        XCTAssertTrue(view.hasDrawn)
        XCTAssertFalse(view.needsRender)

        // Hiding and unhiding invalidates the clean-frame stamp so a surface reclaimed by
        // WindowServer while hidden always presents a fresh Metal drawable on return.
        view.isHidden = true
        XCTAssertFalse(view.subscribed)
        XCTAssertTrue(view.isFrameLinkPaused)

        view.isHidden = false
        XCTAssertTrue(view.subscribed)
        XCTAssertFalse(view.waitingForResizeFrame)
        XCTAssertEqual(layer.presentCount, 2)
        XCTAssertFalse(view.needsRender)

        // When the warm snapshot updated while hidden, unhiding paints synchronously at once.
        view.isHidden = true
        view.accessibilitySnapshot.show(lines: Array(repeating: "warm-updated", count: view.rows), cols: view.cols)
        view.isHidden = false
        MetalContext.shared?.waitForGPU()
        XCTAssertTrue(view.subscribed)
        XCTAssertFalse(view.waitingForResizeFrame)
        XCTAssertEqual(layer.presentCount, 3)
        XCTAssertFalse(view.needsRender)
    }

    // MARK: Hide/unhide and window re-attachment lifecycle tests

    func testHideUnhideAndAncestorHideManageSubscriptionAndFrameLink() throws {
        try requireMetal()
        let window = makeWindow(size: NSSize(width: 800, height: 400), visible: true)
        let container = NSView(frame: NSRect(x: 0, y: 0, width: 800, height: 400))
        let view = TerminalView(pane: .local(104))
        defer { view.detach() }
        view.frame = container.bounds
        _ = try installLayer(on: view)
        container.addSubview(view)
        window.contentView?.addSubview(container)

        XCTAssertTrue(view.subscribed)
        XCTAssertTrue(view.hasActiveFrameLink)

        // Direct hide/unhide on TerminalView.
        view.isHidden = true
        XCTAssertFalse(view.subscribed)
        XCTAssertTrue(view.isFrameLinkPaused)

        view.isHidden = false
        XCTAssertTrue(view.subscribed)
        XCTAssertFalse(view.isFrameLinkPaused)

        // Ancestor hide/unhide (as when a TabContentView is hidden in a single-window swap).
        container.isHidden = true
        XCTAssertFalse(view.subscribed)
        XCTAssertTrue(view.isFrameLinkPaused)

        container.isHidden = false
        XCTAssertTrue(view.subscribed)
        XCTAssertFalse(view.isFrameLinkPaused)

        // Occlusion changes via refreshSubscription().
        window.mockOcclusionState = []
        view.refreshSubscription()
        XCTAssertFalse(view.subscribed)
        XCTAssertTrue(view.isFrameLinkPaused)
        NotificationCenter.default.post(name: NSWindow.didChangeScreenNotification, object: window)
        XCTAssertTrue(view.isFrameLinkPaused, "a screen change must not wake an occluded view")

        window.mockOcclusionState = [.visible]
        view.refreshSubscription()
        XCTAssertTrue(view.subscribed)
        XCTAssertFalse(view.isFrameLinkPaused)
    }

    func testReattachingAcrossWindowsDoesNotDuplicateObserversOrBreakFrameLink() {
        let window1 = makeWindow(visible: true)
        let window2 = makeWindow(visible: true)
        let view = TerminalView(pane: .local(105))
        defer { view.detach() }
        view.frame = NSRect(x: 0, y: 0, width: 600, height: 400)

        // Repeatedly move out of and back into window1 (simulating cached TabContentView swaps).
        for _ in 0..<3 {
            window1.contentView?.addSubview(view)
            XCTAssertTrue(view.hasActiveFrameLink)
            XCTAssertTrue(view.subscribed)

            view.removeFromSuperview()
            XCTAssertFalse(view.hasActiveFrameLink)
            XCTAssertFalse(view.subscribed)

            let before = view.windowNotificationCount
            NotificationCenter.default.post(name: NSWindow.didBecomeKeyNotification, object: window1)
            NotificationCenter.default.post(name: NSWindow.didChangeOcclusionStateNotification, object: window1)
            NotificationCenter.default.post(name: NSWindow.didChangeScreenNotification, object: window1)
            XCTAssertEqual(view.windowNotificationCount, before, "detached view must not observe old window")
        }

        // Re-attach to window1 and even invoke viewDidMoveToWindow() twice directly.
        window1.contentView?.addSubview(view)
        view.viewDidMoveToWindow()
        XCTAssertTrue(view.hasActiveFrameLink)
        XCTAssertTrue(view.subscribed)

        let beforeKey = view.windowNotificationCount
        NotificationCenter.default.post(name: NSWindow.didBecomeKeyNotification, object: window1)
        XCTAssertEqual(view.windowNotificationCount, beforeKey + 1, "observers must never be duplicated")
        let beforeScreen = view.windowNotificationCount
        NotificationCenter.default.post(name: NSWindow.didChangeScreenNotification, object: window1)
        XCTAssertEqual(view.windowNotificationCount, beforeScreen + 1, "screen changes must be observed exactly once")

        // Move directly from window1 to window2 without an intermediate removal.
        window2.contentView?.addSubview(view)
        XCTAssertTrue(view.hasActiveFrameLink)
        XCTAssertTrue(view.subscribed)

        let beforeMoveCheck = view.windowNotificationCount
        NotificationCenter.default.post(name: NSWindow.didBecomeKeyNotification, object: window1)
        XCTAssertEqual(view.windowNotificationCount, beforeMoveCheck, "previous window must no longer be observed")
        NotificationCenter.default.post(name: NSWindow.didBecomeKeyNotification, object: window2)
        XCTAssertEqual(view.windowNotificationCount, beforeMoveCheck + 1, "new window must be observed exactly once")

        // Explicit detach() cleans up observers, frameLink, and subscription, and re-attach recovers cleanly.
        view.detach()
        XCTAssertFalse(view.subscribed)
        XCTAssertFalse(view.hasActiveFrameLink)
        let beforeDetachNote = view.windowNotificationCount
        NotificationCenter.default.post(name: NSWindow.didChangeOcclusionStateNotification, object: window2)
        XCTAssertEqual(view.windowNotificationCount, beforeDetachNote)
        XCTAssertFalse(view.subscribed)

        view.removeFromSuperview()
        window2.contentView?.addSubview(view)
        XCTAssertTrue(view.hasActiveFrameLink)
        XCTAssertTrue(view.subscribed)
        let beforeReattachNote = view.windowNotificationCount
        NotificationCenter.default.post(name: NSWindow.didBecomeKeyNotification, object: window2)
        XCTAssertEqual(view.windowNotificationCount, beforeReattachNote + 1)
    }

    func testAtlasGrowthAndNonFrameCommitsDoNotIncrementCommitCount() throws {
        try requireMetal()
        let ctx = try XCTUnwrap(MetalContext.shared)
        let initialCommits = ctx.commitCount

        let helperBuffer = try XCTUnwrap(ctx.queue.makeCommandBuffer())
        ctx.commit(helperBuffer, countsAsFrame: false)
        XCTAssertEqual(ctx.commitCount, initialCommits, "non-frame command buffers must not increment commitCount")
        ctx.waitForGPU()

        let atlas = try XCTUnwrap(GlyphAtlas(device: ctx.device, pixelFormat: .r8Unorm, bytesPerPixel: 1, size: 64))
        let region1 = try XCTUnwrap(atlas.reserve(width: 60, height: 60))
        XCTAssertEqual(atlas.height, 64)
        let sentinel: UInt8 = 0xAB
        atlas.upload(x: region1.x, y: region1.y, width: 60, height: 60, bytes: Array(repeating: sentinel, count: 60 * 60))

        let region2 = try XCTUnwrap(atlas.reserve(width: 60, height: 60))
        XCTAssertEqual(atlas.height, 128, "second 60x60 reservation should trigger atlas growth")
        XCTAssertEqual(ctx.commitCount, initialCommits, "glyph atlas growth blit must not count as a presented frame")
        // The second region starts inside the old height (its first rows were copied by the
        // growth blit): its upload must land after that copy, not be overwritten by old texels.
        XCTAssertLessThan(region2.y, 64)
        let sentinel2: UInt8 = 0xCD
        atlas.upload(x: region2.x, y: region2.y, width: 60, height: 60,
                     bytes: Array(repeating: sentinel2, count: 60 * 60))

        // Immediately submit a dependent command buffer (without calling waitForGPU first) that
        // reads both regions from the grown atlas texture, verifying queue ordering.
        let staging = try XCTUnwrap(ctx.device.makeBuffer(length: 60 * 60, options: .storageModeShared))
        let staging2 = try XCTUnwrap(ctx.device.makeBuffer(length: 60 * 60, options: .storageModeShared))
        let frameBuffer = try XCTUnwrap(ctx.queue.makeCommandBuffer())
        let blit = try XCTUnwrap(frameBuffer.makeBlitCommandEncoder())
        for (origin, buffer) in [(region1, staging), (region2, staging2)] {
            blit.copy(from: atlas.texture,
                      sourceSlice: 0,
                      sourceLevel: 0,
                      sourceOrigin: MTLOrigin(x: origin.x, y: origin.y, z: 0),
                      sourceSize: MTLSize(width: 60, height: 60, depth: 1),
                      to: buffer,
                      destinationOffset: 0,
                      destinationBytesPerRow: 60,
                      destinationBytesPerImage: 60 * 60)
        }
        blit.endEncoding()
        ctx.commit(frameBuffer)
        XCTAssertEqual(ctx.commitCount, initialCommits + 1, "frame commits must increment commitCount")
        ctx.waitForGPU()

        let readback = UnsafeBufferPointer(
            start: staging.contents().assumingMemoryBound(to: UInt8.self),
            count: 60 * 60
        )
        XCTAssertTrue(readback.allSatisfy { $0 == sentinel },
                      "atlas growth blit must complete ahead of subsequent committed passes")
        let readback2 = UnsafeBufferPointer(
            start: staging2.contents().assumingMemoryBound(to: UInt8.self),
            count: 60 * 60
        )
        XCTAssertTrue(readback2.allSatisfy { $0 == sentinel2 },
                      "an upload straddling the old atlas height must survive the growth copy")
    }

    func testHoldGridSizeReleaseDoesNotLeaveWaitingForResizeFrameStuck() throws {
        try requireMetal()
        let window = makeWindow(size: NSSize(width: 800, height: 400), visible: true)
        let view = TerminalView(pane: .local(106))
        defer { view.detach() }
        view.frame = NSRect(x: 0, y: 0, width: 800, height: 400)
        let layer = try installLayer(on: view)
        window.contentView?.addSubview(view)

        // 1) Already-sized pane: releasing holdGridSize when size == reportedSize clears waitingForResizeFrame immediately.
        view.accessibilitySnapshot.show(lines: Array(repeating: "matched", count: view.rows), cols: view.cols)
        view.renderNow()
        MetalContext.shared?.waitForGPU()
        XCTAssertTrue(view.hasDrawn)
        XCTAssertFalse(view.waitingForResizeFrame)

        view.holdGridSize = true
        XCTAssertTrue(view.waitingForResizeFrame)
        view.holdGridSize = false
        XCTAssertFalse(view.waitingForResizeFrame, "releasing holdGridSize on an already-sized pane must clear waitingForResizeFrame")

        // 2) Mismatched remote pane (e.g. another client owns size): releasing holdGridSize when
        // size == reportedSize must arm the 250 ms fallback timeout instead of suppressing forever.
        view.accessibilitySnapshot.show(lines: ["remote-40-cols"], cols: 40)
        view.holdGridSize = true
        XCTAssertTrue(view.waitingForResizeFrame)
        view.holdGridSize = false
        XCTAssertTrue(view.waitingForResizeFrame)

        let beforeTimeout = layer.presentCount
        view.renderNow()
        XCTAssertEqual(layer.presentCount, beforeTimeout, "mismatched frame is initially held while waiting for resize")

        // Wait for the 250 ms timeout to expire and unblock rendering.
        let exp = expectation(description: "resize timeout clears waitingForResizeFrame after holdGridSize release")
        DispatchQueue.main.asyncAfter(deadline: .now() + .milliseconds(350)) {
            exp.fulfill()
        }
        wait(for: [exp], timeout: 2.0)

        XCTAssertFalse(view.waitingForResizeFrame, "250 ms timeout must clear waitingForResizeFrame after holdGridSize release")
        XCTAssertTrue(view.resizeTimedOut)
        view.renderNow()
        MetalContext.shared?.waitForGPU()
        XCTAssertEqual(layer.presentCount, beforeTimeout + 1, "timed-out mismatched remote pane must paint without waiting for user input")
    }

    func testWindowOcclusionInvalidatesCleanFrameSkipOnReturn() throws {
        try requireMetal()
        let window = makeWindow(size: NSSize(width: 800, height: 400), visible: true)
        let view = TerminalView(pane: .local(107))
        defer { view.detach() }
        view.frame = NSRect(x: 0, y: 0, width: 800, height: 400)
        let layer = try installLayer(on: view)
        window.contentView?.addSubview(view)

        view.accessibilitySnapshot.show(lines: Array(repeating: "idle-remote", count: view.rows), cols: view.cols)
        view.renderNow()
        MetalContext.shared?.waitForGPU()
        let drawsBeforeOcclusion = layer.presentCount
        XCTAssertGreaterThan(drawsBeforeOcclusion, 0)

        // Window becomes occluded (Space switch / minimize / lid close), then returns visible
        // with no new PTY output. Returning must present a fresh drawable in case WindowServer
        // reclaimed the Metal surface while occluded.
        window.mockOcclusionState = []
        NotificationCenter.default.post(name: NSWindow.didChangeOcclusionStateNotification, object: window)
        XCTAssertFalse(view.subscribed)

        window.mockOcclusionState = [.visible]
        NotificationCenter.default.post(name: NSWindow.didChangeOcclusionStateNotification, object: window)
        MetalContext.shared?.waitForGPU()
        XCTAssertTrue(view.subscribed)
        XCTAssertEqual(layer.presentCount, drawsBeforeOcclusion + 1,
                       "returning from window occlusion must present a fresh Metal drawable even when grid content is unchanged")
    }

    func testInvalidSnapshotDrawDoesNotMarkHasDrawnSoMismatchedAttachPaintsImmediately() throws {
        try requireMetal()
        let window = makeWindow(size: NSSize(width: 800, height: 400), visible: true)
        let view = TerminalView(pane: .local(108))
        defer { view.detach() }
        view.frame = NSRect(x: 0, y: 0, width: 800, height: 400)
        let layer = try installLayer(on: view)
        window.contentView?.addSubview(view)

        XCTAssertFalse(view.accessibilitySnapshot.valid)
        XCTAssertTrue(view.waitingForResizeFrame)

        // Simulate slow remote attach exceeding the 250 ms resize timeout while snapshot is still invalid.
        let exp = expectation(description: "initial resize timeout fires before attach")
        DispatchQueue.main.asyncAfter(deadline: .now() + .milliseconds(350)) {
            exp.fulfill()
        }
        wait(for: [exp], timeout: 2.0)

        view.renderNow()
        MetalContext.shared?.waitForGPU()
        XCTAssertEqual(layer.presentCount, 1, "background clear draws once on timeout")
        XCTAssertFalse(view.hasDrawn, "blank draw with invalid snapshot must not set hasDrawn")

        // A layout resize arrives before attach, arming waitingForResizeFrame again.
        view.setFrameSize(NSSize(width: 900, height: 420))
        XCTAssertTrue(view.waitingForResizeFrame)

        // When the remote attach finally lands (even at a mismatched size), it must paint immediately
        // rather than getting suppressed behind the earlier blank timeout draw.
        view.accessibilitySnapshot.show(lines: ["remote-prompt$ "], cols: 40)
        view.renderNow()
        MetalContext.shared?.waitForGPU()
        XCTAssertEqual(layer.presentCount, 2, "first valid attach must paint immediately even if mismatched")
        XCTAssertTrue(view.hasDrawn)
    }

    func testResubscribeInvalidatesSnapshotGenerationWhilePreservingDisplayedFrame() throws {
        try requireMetal()
        let window = makeWindow(size: NSSize(width: 800, height: 400), visible: true)
        let view = TerminalView(pane: .local(109))
        defer { view.detach() }
        view.frame = NSRect(x: 0, y: 0, width: 800, height: 400)
        _ = try installLayer(on: view)
        window.contentView?.addSubview(view)

        view.accessibilitySnapshot.show(lines: ["before-reconnect"], cols: view.cols)
        view.renderNow()
        MetalContext.shared?.waitForGPU()
        XCTAssertTrue(view.accessibilitySnapshot.valid)
        XCTAssertFalse(view.accessibilitySnapshot.isGenerationInvalidatedForTesting)

        view.resubscribe()
        XCTAssertTrue(view.accessibilitySnapshot.valid, "resubscribe must preserve displayed cells until the fresh attach lands")
        XCTAssertTrue(view.accessibilitySnapshot.isGenerationInvalidatedForTesting,
                      "resubscribe must invalidate cached generation so a fresh FFI connection restarting at generation 1 is never skipped")
    }

    func testWindowOcclusionBecomingVisibleWithoutPriorHiddenEdgeStillPresentsFreshDrawable() throws {
        try requireMetal()
        let window = makeWindow(size: NSSize(width: 800, height: 400), visible: true)
        let view = TerminalView(pane: .local(110))
        defer { view.detach() }
        view.frame = NSRect(x: 0, y: 0, width: 800, height: 400)
        let layer = try installLayer(on: view)
        window.contentView?.addSubview(view)

        view.accessibilitySnapshot.show(lines: Array(repeating: "idle-agent", count: view.rows), cols: view.cols)
        view.renderNow()
        MetalContext.shared?.waitForGPU()
        let before = layer.presentCount
        XCTAssertGreaterThan(before, 0)

        // Even if macOS coalesced the non-visible occlusion edge (Space switch / notification
        // activation), receiving didChangeOcclusionState with .visible must clear lastDrawnStamp
        // and mark the view dirty so the next render presents a fresh drawable.
        window.mockOcclusionState = [.visible]
        NotificationCenter.default.post(name: NSWindow.didChangeOcclusionStateNotification, object: window)
        XCTAssertTrue(view.needsRender)
        view.renderNow()
        MetalContext.shared?.waitForGPU()
        XCTAssertEqual(layer.presentCount, before + 1)
    }

    func testInvalidatePresentedFrameForcesFreshDrawableForIdlePane() throws {
        try requireMetal()
        let window = makeWindow(size: NSSize(width: 800, height: 400), visible: true)
        let view = TerminalView(pane: .local(111))
        defer { view.detach() }
        view.frame = NSRect(x: 0, y: 0, width: 800, height: 400)
        let layer = try installLayer(on: view)
        window.contentView?.addSubview(view)

        view.accessibilitySnapshot.show(lines: Array(repeating: "idle-pane", count: view.rows), cols: view.cols)
        view.renderNow()
        MetalContext.shared?.waitForGPU()
        let before = layer.presentCount

        // Steady-state clean draw skips.
        view.renderNow()
        XCTAssertEqual(layer.presentCount, before)

        // Notification activation / appDidBecomeActive invalidates the presented frame so an
        // idle pane always presents a fresh Metal drawable without waiting for user input.
        view.invalidatePresentedFrame()
        XCTAssertTrue(view.needsRender)
        view.renderNow()
        MetalContext.shared?.waitForGPU()
        XCTAssertEqual(layer.presentCount, before + 1)

        // A different screen may have the same scale and leave the terminal grid unchanged.
        NotificationCenter.default.post(name: NSWindow.didChangeScreenNotification, object: window)
        XCTAssertTrue(view.needsRender)
        view.renderNow()
        MetalContext.shared?.waitForGPU()
        XCTAssertEqual(layer.presentCount, before + 2, "An idle pane must repaint on its new display")
        view.renderNow()
        XCTAssertEqual(layer.presentCount, before + 2)
    }

    func testPreMountSafeAreaInsetsAvoidSpuriousTallFrameBeforeWindowAttach() throws {
        let pane = PaneKey.local(112)
        let content = TabContentView(root: .leaf(pane), focused: pane, zoomed: nil)
        defer { content.detachAll() }
        let view = try XCTUnwrap(content.views[pane])

        content.preMountSafeAreaInsets = NSEdgeInsets(top: 38, left: 0, bottom: 0, right: 0)
        content.frame = NSRect(x: 0, y: 0, width: 800, height: 600)
        XCTAssertEqual(view.frame.minY, 38, accuracy: 0.5)
        XCTAssertEqual(view.frame.height, 562, accuracy: 0.5,
                       "pre-sized detached TabContentView must honor destination safe-area top inset before addSubview")
    }

    func testPresentsWithTransactionStaysEnabledAcrossRemountAndSteadyStateUpdates() throws {
        try requireMetal()
        let window = makeWindow(size: NSSize(width: 800, height: 400), visible: true)
        let view = TerminalView(pane: .local(113))
        defer { view.detach() }
        view.frame = NSRect(x: 0, y: 0, width: 800, height: 400)
        let backingLayer = try XCTUnwrap(view.layer as? CAMetalLayer)
        XCTAssertTrue(backingLayer.presentsWithTransaction)

        let layer = try installLayer(on: view)
        window.contentView?.addSubview(view)
        view.accessibilitySnapshot.show(lines: Array(repeating: "first", count: view.rows), cols: view.cols)
        view.renderNow()
        XCTAssertTrue(layer.presentsWithTransaction)

        // Steady-state update (e.g. cursor/focus or PTY echo right after mount) must NOT flip
        // `presentsWithTransaction` back to false.
        view.accessibilitySnapshot.show(lines: Array(repeating: "second", count: view.rows), cols: view.cols)
        view.renderNow()
        XCTAssertTrue(layer.presentsWithTransaction)

        // Remount (tab/workspace switch) followed by steady-state draw must keep it true too.
        view.removeFromSuperview()
        window.contentView?.addSubview(view)
        view.renderNow()
        XCTAssertTrue(layer.presentsWithTransaction)
        view.accessibilitySnapshot.show(lines: Array(repeating: "third", count: view.rows), cols: view.cols)
        view.renderNow()
        XCTAssertTrue(layer.presentsWithTransaction)
        MetalContext.shared?.waitForGPU()
    }

    func testCALayerDelegateDisplayPresentsFreshDrawableAfterDetachedMountDraw() throws {
        try requireMetal()
        let window = makeWindow(size: NSSize(width: 800, height: 400), visible: true)
        let view = TerminalView(pane: .local(114))
        defer { view.detach() }
        view.frame = NSRect(x: 0, y: 0, width: 800, height: 400)
        let layer = try installLayer(on: view)
        window.contentView?.addSubview(view)

        view.accessibilitySnapshot.show(lines: Array(repeating: "mounted", count: view.rows), cols: view.cols)
        view.renderNow()
        MetalContext.shared?.waitForGPU()
        let before = layer.presentCount
        XCTAssertGreaterThan(before, 0)

        // Clean-frame skip suppresses redundant renderNow() when unchanged.
        view.renderNow()
        XCTAssertEqual(layer.presentCount, before)

        // Core Animation's display(_:) commit pass (fired once AppKit links the CALayer into the
        // window hierarchy after addSubview) must present a fresh drawable despite unchanged state.
        view.display(layer)
        MetalContext.shared?.waitForGPU()
        XCTAssertEqual(layer.presentCount, before + 1)
    }

    func testHideUnhideAndDeminiaturizePresentFreshDrawable() throws {
        try requireMetal()
        let window = makeWindow(size: NSSize(width: 800, height: 400), visible: true)
        let view = TerminalView(pane: .local(115))
        defer { view.detach() }
        view.frame = NSRect(x: 0, y: 0, width: 800, height: 400)
        let layer = try installLayer(on: view)
        window.contentView?.addSubview(view)

        view.accessibilitySnapshot.show(lines: Array(repeating: "visible", count: view.rows), cols: view.cols)
        view.renderNow()
        MetalContext.shared?.waitForGPU()
        let afterInitial = layer.presentCount

        // Hide and unhide (e.g., split zoom toggle): returning visible must paint a fresh frame.
        view.isHidden = true
        XCTAssertFalse(view.subscribed)
        view.isHidden = false
        MetalContext.shared?.waitForGPU()
        XCTAssertTrue(view.subscribed)
        XCTAssertEqual(layer.presentCount, afterInitial + 1)

        // Deminiaturize notification invalidates clean-frame stamp so the next draw presents fresh.
        let beforeDeminiaturize = layer.presentCount
        NotificationCenter.default.post(name: NSWindow.didDeminiaturizeNotification, object: window)
        XCTAssertTrue(view.needsRender)
        view.renderNow()
        MetalContext.shared?.waitForGPU()
        XCTAssertEqual(layer.presentCount, beforeDeminiaturize + 1)
    }
}
