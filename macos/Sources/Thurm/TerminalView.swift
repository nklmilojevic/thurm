import AppKit
import QuartzCore
import QuickLookUI
import CThurm

/// Grid size last reported to the daemon.
private struct GridSize: Equatable {
    var cols: Int
    var rows: Int
    var cellWidth: Int
    var cellHeight: Int
}

/// Mouse position in grid terms.
private struct CellPosition {
    var col: Int
    var row: Int
    var rightHalf: Bool
    var x: Int
    var y: Int
    /// False in the padding or past the last column or row, where col and row are clamped.
    var inGrid: Bool
}

/// One terminal pane: a CAMetalLayer backed view that renders the daemon's grid and forwards
/// keyboard (NSTextInputClient, IME), mouse and scroll input.
final class TerminalView: NSView, NSTextInputClient {
    let pane: PaneKey

    private let renderer = TerminalRenderer()
    private var shaper: FontShaper?
    private var frameLink: CADisplayLink?
    /// Wakes the paused display link for the next cursor blink phase.
    private var blinkTimer: Timer?
    /// Force a redraw on the next display refresh.
    var needsRender = true {
        didSet { if needsRender { wakeLink() } }
    }
    private(set) var subscribed = false
    private var reportedSize: GridSize?
    private var reportedFocus: Bool?
    private(set) var waitingForResizeFrame = false
    /// A frame is on screen. Until then there is no last image to keep while a resize is
    /// waited for, so the drawable follows the bounds at once.
    private(set) var hasDrawn = false
    /// The daemon didn't answer a resize in time: draw the frame we have at the new size.
    private(set) var resizeTimedOut = false
    private var resizeFrameTimeout: DispatchWorkItem?
    /// Counts delivered window notifications (used by tests to guard against duplicate observers).
    private(set) var windowNotificationCount = 0
    private(set) var cols = 0
    private(set) var rows = 0

    var hasActiveFrameLink: Bool { frameLink != nil }
    var isFrameLinkPaused: Bool { frameLink?.isPaused ?? true }

    // Keyboard / IME state.
    private var markedText = NSMutableAttributedString()
    /// Non-nil while `interpretKeyEvents` runs inside keyDown; collects committed text.
    private var keyTextAccumulator: [String]?
    /// Set when the input method passed the key on as a command (`doCommand`) during keyDown.
    private var keyCommandIssued = false

    // Mouse state.
    private var scrollAccumulator: CGFloat = 0
    /// Whole lines scrolled since the last display tick, sent once per tick so each vsync
    /// gets at most one daemon round trip (and the frame is back well before the next one).
    private var pendingScroll: (lines: Int, col: Int, row: Int, mods: UInt8)?

    // Smooth scrolling (trackpad, primary screen): the scrollback position in fractional
    // lines. The daemon is asked for its whole part once per display tick; the fraction is
    // drawn as a pixel offset from whatever offset the latest frame actually has, so a late
    // frame never jumps.
    private var smoothActive = false
    private var smoothPos: CGFloat = 0
    private var sentOffset = 0
    private var lastSmoothInput: CFTimeInterval = 0
    private var pressedButton: UInt8?
    private var rightPressReported = false
    private var trackingArea: NSTrackingArea?
    private var lastMouseLocation: NSPoint?
    private var hoverLink: UInt16 = 0
    private var hoverSpan: (row: Int, start: Int, end: Int)?
    private var previewURL: URL? {
        // A remote file stays in the cache while Quick Look shows it.
        didSet {
            guard previewURL != oldValue else { return }
            previewCache.switchHeld(from: oldValue, to: previewURL)
        }
    }
    private weak var previewPanel: QLPreviewPanel?

    // Animation state.
    private var blinkEpoch = CACurrentMediaTime()
    private var lastBlinkOn = true
    private var flashStart: CFTimeInterval = 0
    /// The unfocused-split dim, eased in and out as focus moves between the panes of a tab.
    private var dimTween = Tween(0)
    private(set) var dimDrawn: Float = 0
    /// Called when a frame changes the surface color, so the backdrop and header
    /// change in the same Core Animation transaction as the Metal image.
    var onSurfaceDrawn: (() -> Void)?
    private(set) var surfaceColorDrawn: NSColor?

    // Overlays.
    private var lockBadge: NSImageView?
    private var markedLabel: NSTextField?
    private var toastView: NSView?
    /// The transfers under way from this pane, the first shown in the toast, and that toast.
    private var transfers: [PaneTransfer] = []
    private var transferToast: (box: NSView, label: NSTextField)?
    /// Batches waiting for the one being sent: each goes when the one before it ends, so their
    /// paths are typed in the order they were dropped.
    /// `owned`: a file made here for the batch (a pasted image), deleted when the batch ends.
    private var uploadQueue: [(files: [(path: String, name: String?)], what: String, item: PaneTransfer,
                               owned: URL?)] = []
    private var uploading = false
    private var restoredToastShown = false
    private var progressBar: ProgressBarView?
    private var offlineOverlay: OfflineOverlay?

    private static let urlRegex: NSRegularExpression? = try? NSRegularExpression(
        pattern: "(?:https?|ftp|file)://[^\\s<>\"'`]+|mailto:[^\\s<>\"'`]+", options: [])

    init(pane: PaneKey) {
        self.pane = pane
        super.init(frame: NSRect(x: 0, y: 0, width: 400, height: 300))
        wantsLayer = true
        // A held frame larger than a shrinking view must not spill over its neighbours. AppKit
        // sets the layer's `masksToBounds` from this, and it is off by default since macOS 14.
        clipsToBounds = true
        layerContentsPlacement = .topLeft
        registerForDraggedTypes([.fileURL, .URL, .png, .tiff, .string])
        setProgress(Self.shownProgress(SessionManager.shared.panes[pane]))
        if pane.isRemote { setOffline(SessionManager.shared.offlineMessage(for: pane.host)) }
    }

    required init?(coder: NSCoder) {
        fatalError("init(coder:) is not supported")
    }

    deinit {
        frameLink?.invalidate()
        blinkTimer?.invalidate()
        resizeFrameTimeout?.cancel()
        NotificationCenter.default.removeObserver(self)
        endTransfers()
        if let previewURL { previewCache.release(previewURL) }
    }

    /// The pane's view is going: transfers under way are cancelled (their ends clean up after
    /// them), and batches still waiting are dropped with the images made for them.
    private func endTransfers() {
        for waiting in uploadQueue {
            if let owned = waiting.owned { try? FileManager.default.removeItem(at: owned) }
        }
        uploadQueue.removeAll()
        for transfer in transfers { transfer.cancel() }
    }

    // MARK: Layer

    override func makeBackingLayer() -> CALayer {
        let layer = CAMetalLayer()
        layer.device = MetalContext.shared?.device
        layer.pixelFormat = .bgra8Unorm
        layer.framebufferOnly = true
        // Present as soon as a frame is drawn instead of on the next vsync (Alacritty's
        // `SwapInterval::DontWait`); pacing comes from `scheduleRender`.
        layer.displaySyncEnabled = !Perf.tickRendering
        // The image, its base fill and the pane header must change together.
        layer.presentsWithTransaction = true
        // Transparent Metal contents sit over the layer's background. Even an opaque window
        // must composite these two: marking the drawable opaque would discard its alpha.
        layer.isOpaque = false
        let cfg = SessionManager.shared.config
        layer.backgroundColor = colorFromRGB(cfg.theme.background, alpha: cfg.opacity).cgColor
        layer.colorspace = CGColorSpace(name: CGColorSpace.sRGB)
        layer.contentsScale = NSScreen.main?.backingScaleFactor ?? 2
        // On a size change (splits, window resize) keep the last frame unscaled at the top
        // left until the next one is drawn, instead of stretching it to the new bounds.
        layer.contentsGravity = .topLeft
        layer.needsDisplayOnBoundsChange = false
        return layer
    }

    private var metalLayer: CAMetalLayer? { layer as? CAMetalLayer }

    override var isFlipped: Bool { true }
    override var isOpaque: Bool { metalLayer?.isOpaque ?? false }
    override var acceptsFirstResponder: Bool { true }

    private var container: TabContentView? { superview as? TabContentView }
    private var config: AppConfig { SessionManager.shared.config }

    private var backingScale: CGFloat {
        window?.backingScaleFactor ?? NSScreen.main?.backingScaleFactor ?? 2
    }

    private var padXPixels: Int { Int((config.paddingX * backingScale).rounded()) }
    private var padYPixels: Int { Int((config.paddingY * backingScale).rounded()) }

    /// Cell size in points (for layout / IME).
    /// VoiceOver's model of the screen (TerminalAccessibility.swift).
    let accessibilityModel = TerminalAccessibility()
    var accessibilitySnapshot: GridSnapshot { renderer.snapshot }
    var accessibilityCellSize: CGSize { cellSizePoints }
    var accessibilityPadding: CGPoint {
        CGPoint(x: CGFloat(padXPixels) / backingScale, y: CGFloat(padYPixels) / backingScale)
    }

    /// A cell, and the padding from a view's top left corner to its first cell, in points, of
    /// every terminal at `scale`: they share one font (`FontShaper.shared`) and one padding.
    static func gridMetrics(scale: CGFloat) -> (cell: CGSize, padding: CGPoint)? {
        guard let s = FontShaper.shared(scale: scale) else { return nil }
        let config = SessionManager.shared.config
        return (CGSize(width: CGFloat(s.cellWidth) / scale, height: CGFloat(s.cellHeight) / scale),
                CGPoint(x: (config.paddingX * scale).rounded() / scale, y: (config.paddingY * scale).rounded() / scale))
    }

    private var cellSizePoints: CGSize {
        guard let s = shaper else { return CGSize(width: 8, height: 16) }
        return CGSize(width: CGFloat(s.cellWidth) / backingScale, height: CGFloat(s.cellHeight) / backingScale)
    }

    /// True when this view receives keyboard input right now.
    var isKeyFocused: Bool {
        guard let window = window else { return false }
        return NSApp.isActive && window.isKeyWindow && window.firstResponder === self
    }

    var snapshotModes: UInt32 { renderer.snapshot.info.modes }

    // MARK: Window attachment

    private func removeWindowObservers() {
        let nc = NotificationCenter.default
        nc.removeObserver(self, name: NSWindow.didBecomeKeyNotification, object: nil)
        nc.removeObserver(self, name: NSWindow.didResignKeyNotification, object: nil)
        nc.removeObserver(self, name: NSWindow.didChangeOcclusionStateNotification, object: nil)
        nc.removeObserver(self, name: NSWindow.didChangeScreenNotification, object: nil)
    }

    private func installWindowObservers(for window: NSWindow) {
        removeWindowObservers()
        let nc = NotificationCenter.default
        nc.addObserver(self, selector: #selector(windowKeyStateChanged(_:)),
                       name: NSWindow.didBecomeKeyNotification, object: window)
        nc.addObserver(self, selector: #selector(windowKeyStateChanged(_:)),
                       name: NSWindow.didResignKeyNotification, object: window)
        nc.addObserver(self, selector: #selector(windowOcclusionChanged(_:)),
                       name: NSWindow.didChangeOcclusionStateNotification, object: window)
        nc.addObserver(self, selector: #selector(windowScreenChanged(_:)),
                       name: NSWindow.didChangeScreenNotification, object: window)
    }

    override func viewWillMove(toWindow newWindow: NSWindow?) {
        if newWindow !== window, let panel = previewPanel {
            previewURL = nil
            panel.orderOut(nil)
            panel.updateController()
        }
        super.viewWillMove(toWindow: newWindow)
        removeWindowObservers()
    }

    override func viewDidMoveToWindow() {
        super.viewDidMoveToWindow()
        frameLink?.invalidate()
        frameLink = nil
        guard let window = window else {
            removeWindowObservers()
            blinkTimer?.invalidate()
            blinkTimer = nil
            updateSubscription()
            return
        }
        installWindowObservers(for: window)

        let link = displayLink(target: self, selector: #selector(displayTick(_:)))
        link.add(to: .main, forMode: .common)
        frameLink = link
        updateFrameRate()

        updateScale()
        updateSubscription()
        updateLinkState()
    }

    override func viewDidHide() {
        super.viewDidHide()
        updateSubscription()
        updateLinkState()
    }

    override func viewDidUnhide() {
        super.viewDidUnhide()
        updateSubscription()
        updateLinkState()
    }

    override func viewDidChangeBackingProperties() {
        super.viewDidChangeBackingProperties()
        updateScale()
    }

    /// `.topLeft` on screen: AppKit flips this (flipped) view's layer, and gravity follows the
    /// layer's own coordinates, where `.topLeft` is the bottom left on screen.
    private var topLeftGravity: CALayerContentsGravity {
        metalLayer?.contentsAreFlipped() == true ? .bottomLeft : .topLeft
    }

    override func setFrameSize(_ newSize: NSSize) {
        let changed = newSize != frame.size
        if !holdGridSize && !waitingForResizeFrame {
            metalLayer?.contentsGravity = topLeftGravity
        }
        super.setFrameSize(newSize)
        if holdGridSize {
            // Keep the current frame until the sidebar layout reaches its final size.
            layoutOverlays()
            return
        }
        updateGridSize()
        updateDrawableSize()
        layoutOverlays()
        needsRender = true
        // Draw only when the grid matches the new size. Keep the last image while waiting.
        if changed, window != nil, subscribed, !isHiddenOrHasHiddenAncestor { renderNow() }
    }

    /// Stops rendering and unsubscribes (pane closed or tab closing).
    func detach() {
        if subscribed {
            subscribed = false
            Core.shared.unsubscribe(pane)
        }
        resizeFrameTimeout?.cancel()
        resizeFrameTimeout = nil
        if !holdGridSize {
            waitingForResizeFrame = false
            resizeTimedOut = false
        }
        removeWindowObservers()
        frameLink?.invalidate()
        frameLink = nil
        blinkTimer?.invalidate()
        blinkTimer = nil
        NSObject.cancelPreviousPerformRequests(withTarget: self)
    }

    /// Re-evaluates daemon subscription and display-link state after container visibility or
    /// single-window tab/workspace swaps.
    func refreshSubscription() {
        updateSubscription()
        updateLinkState()
    }

    /// Called by the container after layout (zoom changes hide panes).
    func visibilityChanged() {
        refreshSubscription()
    }

    /// After reconnecting to the daemon: subscribe and report the size again.
    func resubscribe() {
        subscribed = false
        reportedSize = nil
        reportedFocus = nil
        renderer.resetImages()
        updateSubscription()
        updateLinkState()
        reportFocus()
    }

    /// Font or config change: new metrics, new grid size.
    func metricsChanged() {
        shaper = nil
        updateScale()
        updateMarkedTextOverlay()
    }

    private func updateScale() {
        let scale = backingScale
        metalLayer?.contentsScale = scale
        shaper = FontShaper.shared(scale: scale)
        updateGridSize()
        updateDrawableSize()
        needsRender = true
    }

    private func updateDrawableSize() {
        // A held grid keeps its drawable: a pane opening in a split took its final size before
        // the move, and must not take the in-between bounds of the move.
        guard !holdGridSize, !waitingForResizeFrame || !hasDrawn else { return }
        guard let layer = metalLayer else { return }
        let scale = backingScale
        let size = CGSize(width: max(1, (bounds.width * scale).rounded()),
                          height: max(1, (bounds.height * scale).rounded()))
        if layer.drawableSize != size {
            layer.drawableSize = size
        }
    }

    /// Computes cols/rows from the view size and tells the daemon when they change.
    /// Hold the grid size during a sidebar toggle. Resize once after layout is complete.
    var holdGridSize = false {
        didSet {
            if holdGridSize {
                waitingForResizeFrame = true
                // Pin the held frame to the top left so the text moves with the pane's corner
                // (the sidebar sliding, a split opening or closing above it).
                metalLayer?.contentsGravity = topLeftGravity
            }
            guard oldValue, !holdGridSize else { return }
            updateGridSize()
            updateDrawableSize()
            needsRender = true
        }
    }

    private func updateGridSize() {
        guard !holdGridSize else { return }
        guard let s = shaper, bounds.width > 1, bounds.height > 1, window != nil, !isHiddenOrHasHiddenAncestor else { return }
        let scale = backingScale
        let availW = bounds.width * scale - CGFloat(2 * padXPixels)
        let availH = bounds.height * scale - CGFloat(2 * padYPixels)
        let newCols = max(2, Int(availW / CGFloat(s.cellWidth)))
        let newRows = max(1, Int(availH / CGFloat(s.cellHeight)))
        cols = newCols
        rows = newRows
        let size = GridSize(cols: newCols, rows: newRows, cellWidth: s.cellWidth, cellHeight: s.cellHeight)
        if size != reportedSize && subscribed {
            reportedSize = size
            let alreadySized = renderer.snapshot.valid
                && renderer.snapshot.cols == newCols && renderer.snapshot.rows == newRows
            if alreadySized {
                waitingForResizeFrame = false
                resizeTimedOut = false
                resizeFrameTimeout?.cancel()
                resizeFrameTimeout = nil
            } else {
                waitingForResizeFrame = true
                scheduleResizeFrameTimeout()
            }
            Core.shared.resize(pane, cols: newCols, rows: newRows, cellWidth: s.cellWidth, cellHeight: s.cellHeight)
        }
    }

    /// A resize the daemon never answers (busy, or gone) must not leave the old frame on
    /// screen for good.
    private func scheduleResizeFrameTimeout() {
        resizeFrameTimeout?.cancel()
        resizeTimedOut = false
        let work = DispatchWorkItem { [weak self] in
            guard let self, self.waitingForResizeFrame, !self.holdGridSize else { return }
            self.resizeTimedOut = true
            self.waitingForResizeFrame = false
            self.resizeFrameTimeout = nil
            self.updateDrawableSize()
            self.needsRender = true
        }
        resizeFrameTimeout = work
        DispatchQueue.main.asyncAfter(deadline: .now() + .milliseconds(250), execute: work)
    }

    private func updateSubscription() {
        var visible = false
        if let window = window, !isHiddenOrHasHiddenAncestor {
            visible = window.occlusionState.contains(.visible) || Perf.ignoreOcclusion
        }
        if visible && !subscribed {
            subscribed = true
            Core.shared.subscribe(pane)
            reportedSize = nil
            if shaper == nil { updateScale() }
            if renderer.snapshot.update(pane: pane) { accessibilityGridChanged() }
            updateGridSize()
            updateDrawableSize()
            needsRender = true
            maybeShowRestoredToast()
            let alreadySized = cols > 0 && rows > 0 && renderer.snapshot.valid
                && renderer.snapshot.cols == cols && renderer.snapshot.rows == rows
            if alreadySized, !holdGridSize, bounds.width > 1, bounds.height > 1, !inLiveResize, !Perf.tickRendering {
                _ = Core.shared.takeDirty(pane)
                renderNow()
            } else {
                wakeLink()
            }
        } else if !visible && subscribed {
            subscribed = false
            Core.shared.unsubscribe(pane)
            resizeFrameTimeout?.cancel()
            resizeFrameTimeout = nil
            if !holdGridSize {
                waitingForResizeFrame = false
                resizeTimedOut = false
            }
        }
    }

    @objc private func windowKeyStateChanged(_ note: Notification) {
        windowNotificationCount += 1
        reportFocus()
        needsRender = true
    }

    @objc private func windowOcclusionChanged(_ note: Notification) {
        windowNotificationCount += 1
        refreshSubscription()
    }

    @objc private func windowScreenChanged(_ note: Notification) {
        windowNotificationCount += 1
        updateFrameRate()
    }

    // MARK: Focus

    override func becomeFirstResponder() -> Bool {
        let ok = super.becomeFirstResponder()
        if ok {
            container?.setFocusedPane(pane)
            reportFocus(hasResponder: true)
            resetBlink()
            needsRender = true
        }
        return ok
    }

    override func resignFirstResponder() -> Bool {
        let ok = super.resignFirstResponder()
        if ok {
            reportFocus(hasResponder: false)
            needsRender = true
        }
        return ok
    }

    /// Tells the daemon about focus changes (for focus reporting mode and agent detection).
    func reportFocus(hasResponder: Bool? = nil) {
        let responder = hasResponder ?? (window?.firstResponder === self)
        let focused = responder && NSApp.isActive && (window?.isKeyWindow ?? false)
        if focused != reportedFocus {
            reportedFocus = focused
            Core.shared.focus(pane, focused: focused)
        }
    }

    private func resetBlink() {
        blinkEpoch = CACurrentMediaTime()
        if !lastBlinkOn {
            lastBlinkOn = true
            needsRender = true
        }
    }

    // MARK: Rendering

    /// Asks for the screen's full rate (120 Hz on ProMotion) while the link runs. The link is
    /// paused whenever nothing animates (`updateLinkState`), so the floor only matters for
    /// how far the system may throttle an active pane.
    private func updateFrameRate() {
        guard let link = frameLink else { return }
        let maxFPS = Float(window?.screen?.maximumFramesPerSecond ?? 60)
        link.preferredFrameRateRange = CAFrameRateRange(minimum: min(10, maxFPS), maximum: maxFPS,
                                                        preferred: maxFPS)
    }

    /// Resumes the display link for at least one tick.
    private func wakeLink() {
        guard let link = frameLink, link.isPaused, window != nil, subscribed, !isHiddenOrHasHiddenAncestor else { return }
        link.isPaused = false
    }

    /// True while the next refresh has work: a pending draw, scroll or animation, or a renderer
    /// retry waiting to come due (ticks without drawing until then).
    private var wantsTick: Bool {
        needsRender || pendingScroll != nil || smoothActive || flashStart > 0 || renderer.wantsAnotherFrame
            || renderer.retryAt != nil || !dimTween.isFinished(at: CACurrentMediaTime())
    }

    /// Pauses the display link when nothing animates, so an idle pane costs no wakeups. New
    /// output is drawn by `frameArrived`; input, focus and visibility changes wake the link;
    /// a one-shot timer wakes it for the next cursor blink.
    private func updateLinkState() {
        guard let link = frameLink else { return }
        guard window != nil, subscribed, !isHiddenOrHasHiddenAncestor else {
            link.isPaused = true
            blinkTimer?.invalidate()
            blinkTimer = nil
            return
        }
        if Perf.tickRendering || wantsTick {
            link.isPaused = false
            blinkTimer?.invalidate()
            blinkTimer = nil
            return
        }
        link.isPaused = true
        let blinking = config.cursorBlink || renderer.snapshot.info.cursor_blinking
        guard blinking, isKeyFocused else {
            blinkTimer?.invalidate()
            blinkTimer = nil
            return
        }
        // An early wake is harmless: the tick finds no phase change and schedules again.
        if blinkTimer?.isValid == true { return }
        let elapsed = CACurrentMediaTime() - blinkEpoch
        let next = (floor(elapsed / 0.53) + 1) * 0.53 - elapsed
        let timer = Timer(timeInterval: next + 0.001, repeats: false) { [weak self] _ in
            self?.wakeLink()
        }
        RunLoop.main.add(timer, forMode: .common)
        blinkTimer = timer
    }

    @objc private func displayTick(_ link: CADisplayLink) {
        guard window != nil, subscribed, !isHiddenOrHasHiddenAncestor else {
            // Nothing to draw until the pane is shown again, which wakes the link.
            link.isPaused = true
            blinkTimer?.invalidate()
            blinkTimer = nil
            return
        }
        defer { updateLinkState() }
        if Perf.enabled { Perf.shared.tick(pane: pane, link: link) }
        if let s = pendingScroll {
            pendingScroll = nil
            Core.shared.wheel(pane, lines: s.lines, col: s.col, row: s.row, mods: s.mods)
            if Perf.enabled { Perf.shared.wheelSent(pane: pane) }
        }
        var render = needsRender
        if smoothActive {
            advanceSmoothScroll(CACurrentMediaTime())
            render = true
        }
        if Core.shared.takeDirty(pane) { render = true }

        let now = CACurrentMediaTime()
        let blinking = config.cursorBlink || renderer.snapshot.info.cursor_blinking
        if blinking && isKeyFocused {
            let on = Int((now - blinkEpoch) / 0.53) % 2 == 0
            if on != lastBlinkOn {
                lastBlinkOn = on
                render = true
            }
        } else if !lastBlinkOn {
            lastBlinkOn = true
            render = true
        }
        if flashStart > 0 { render = true }
        if dimValue(at: now) != dimDrawn { render = true }
        if renderer.wantsAnotherFrame { render = true }
        if render { renderNow() }
    }

    private func advanceSmoothScroll(_ now: CFTimeInterval) {
        let info = renderer.snapshot.info
        let idle = now - lastSmoothInput
        if idle > 0.08 {
            // Gesture (and momentum) over: ease onto the nearest whole line.
            let target = smoothPos.rounded()
            smoothPos += (target - smoothPos) * 0.35
            if abs(target - smoothPos) < 0.01 { smoothPos = target }
        }
        let want = max(0, Int(floor(smoothPos + 0.0001)))
        if want != sentOffset {
            sentOffset = want
            Core.shared.send(object: ["Scroll": ["pane": pane.number, "scroll": ["Offset": want]]], host: pane.host)
        }
        let settled = smoothPos == smoothPos.rounded() && Int(info.display_offset) == sentOffset
        // Something else moved the scrollback (typing, new output while scrolled back).
        let overridden = idle > 0.3 && Int(info.display_offset) != sentOffset
        if idle > 0.08 && (settled || overridden) {
            smoothActive = false
        }
    }

    /// Pixels the grid is drawn below its rows while smooth scrolling.
    private var smoothScrollY: Float {
        guard smoothActive, let s = shaper else { return 0 }
        let info = renderer.snapshot.info
        var frac = smoothPos - CGFloat(info.display_offset)
        if !info.has_peek { frac = min(frac, 0) }
        frac = min(max(frac, 0), 0.999)
        return Float((frac * CGFloat(s.cellHeight)).rounded())
    }

    private var lastRenderTime: CFTimeInterval = 0
    private var renderScheduled = false

    /// A new frame arrived from the daemon. Draw it now if the last draw was at least one
    /// refresh interval ago, else at the end of that interval (Alacritty's `FrameTimer`), so
    /// output shows up without waiting for the next display-link tick.
    func frameArrived() {
        guard !Perf.tickRendering else {
            wakeLink()
            return
        }
        guard window != nil, subscribed, !isHiddenOrHasHiddenAncestor, !renderScheduled else { return }
        let fps = Double(window?.screen?.maximumFramesPerSecond ?? 60)
        let wait = lastRenderTime + 1 / max(30, fps) - CACurrentMediaTime()
        if wait <= 0.0005 {
            if Core.shared.takeDirty(pane) { renderNow() }
            return
        }
        renderScheduled = true
        DispatchQueue.main.asyncAfter(deadline: .now() + wait) { [weak self] in
            guard let self else { return }
            self.renderScheduled = false
            guard self.window != nil, self.subscribed, !self.isHiddenOrHasHiddenAncestor else { return }
            if Core.shared.takeDirty(self.pane) { self.renderNow() }
        }
    }

    /// Whether `renderNow()` should hold the previous image on screen while waiting for a resized
    /// frame from the daemon.
    ///
    /// - A held grid (`holdGridSize`) always draws its current snapshot at its held drawable size.
    /// - Before any frame has been drawn (`!hasDrawn`), a valid snapshot paints immediately
    ///   (pinned top-left) instead of blank-stalling up to 250 ms behind `waitingForResizeFrame`;
    ///   an invalid snapshot still waits cleanly for the initial grid or timeout.
    /// - Once a frame is on screen (`hasDrawn`), an in-flight resize suppresses mismatched frames
    ///   until the resized snapshot arrives (`sized`) or times out (`resizeTimedOut`).
    static func shouldSuppressRender(hasDrawn: Bool, snapshotValid: Bool, sized: Bool,
                                     waitingForResizeFrame: Bool, resizeTimedOut: Bool,
                                     holdGridSize: Bool) -> Bool {
        if holdGridSize || !waitingForResizeFrame || sized || resizeTimedOut { return false }
        return hasDrawn || !snapshotValid
    }

    func renderNow() {
        lastRenderTime = CACurrentMediaTime()
        let perfStart = Perf.enabled ? CACurrentMediaTime() : 0
        defer { if Perf.enabled { Perf.shared.rendered(pane: pane, start: perfStart, generation: renderer.snapshot.info.generation) } }
        needsRender = false
        guard let layer = metalLayer else { return }
        // A blinking cursor or an animation may have started with this frame.
        defer { updateLinkState() }
        if shaper == nil { updateScale() }
        guard let s = shaper else { return }
        let oldCursor = (renderer.snapshot.info.cursor_col, renderer.snapshot.info.cursor_row)
        let perfGrid = Perf.enabled ? CACurrentMediaTime() : 0
        if renderer.snapshot.update(pane: pane) { accessibilityGridChanged() }
        // A previous resize can still be in flight when another layout change occurs. A held
        // grid draws whatever snapshot it has: its drawable keeps the size that snapshot had.
        let sized = renderer.snapshot.cols == cols && renderer.snapshot.rows == rows
        if sized { resizeTimedOut = false }
        // Only our own resize is waited for. A size another client set (the phone, while it is
        // the one in use) is drawn as it is, pinned top left, until this view is used again.
        if Self.shouldSuppressRender(hasDrawn: hasDrawn,
                                     snapshotValid: renderer.snapshot.valid,
                                     sized: sized,
                                     waitingForResizeFrame: waitingForResizeFrame,
                                     resizeTimedOut: resizeTimedOut,
                                     holdGridSize: holdGridSize) {
            needsRender = true
            return
        }
        // A held grid keeps its drawable too: frames still draw (new output, the dim easing
        // in or out during a layout move) at the held size, pinned to the top left.
        if waitingForResizeFrame && !holdGridSize {
            if sized || resizeTimedOut {
                waitingForResizeFrame = false
                resizeFrameTimeout?.cancel()
                resizeFrameTimeout = nil
                updateDrawableSize()
            } else {
                // First paint with a valid mismatched snapshot while a resize is in flight:
                // draw immediately pinned top-left so the pane never blank-stalls, while keeping
                // `waitingForResizeFrame` set so subsequent mismatched frames hold this image
                // until the resized frame arrives (or times out).
                layer.contentsGravity = topLeftGravity
                updateDrawableSize()
            }
        }
        let perfDraw = Perf.enabled ? CACurrentMediaTime() : 0

        var flash: Float = 0
        if flashStart > 0 {
            let t = (CACurrentMediaTime() - flashStart) / 0.25
            if t >= 1 {
                flashStart = 0
            } else {
                flash = Float(max(0, 1 - Motion.curve.value(at: t)))
            }
        }
        let dim = dimValue(at: CACurrentMediaTime())
        let opacity = Float((window?.windowController as? TerminalWindowController)?.opacity ?? config.opacity)
        let space = config.displayP3 ? CGColorSpace.displayP3 : CGColorSpace.sRGB
        if layer.colorspace?.name != space { layer.colorspace = CGColorSpace(name: space) }
        let params = RenderParams(pane: pane,
                                  shaper: s,
                                  padX: padXPixels,
                                  padY: padYPixels,
                                  viewportWidth: Int(layer.drawableSize.width),
                                  viewportHeight: Int(layer.drawableSize.height),
                                  focused: isKeyFocused,
                                  cursorOn: lastBlinkOn,
                                  cursorThickness: max(1, Int((config.cursorThickness * backingScale).rounded())),
                                  dim: dim,
                                  dimFill: ChromePalette.dimFill(dim: config.unfocusedSplitDim,
                                                                 isDark: config.theme.isDark),
                                  flash: flash,
                                  opacity: opacity,
                                  themeBackground: config.theme.background,
                                  themeForeground: config.theme.foreground,
                                  hoverLink: hoverLink,
                                  hoverSpan: hoverSpan,
                                  scrollY: smoothScrollY,
                                  colors: config.colorAdjustments,
                                  backgroundInLayer: true)
        if renderer.draw(layer: layer, params: params) {
            let color = renderer.surfaceColor(params: params)
            let components = [CGFloat(color.x), CGFloat(color.y), CGFloat(color.z), CGFloat(color.w)]
            let background = NSColor(colorSpace: config.displayP3 ? .displayP3 : .sRGB,
                                     components: components, count: 4)
            let changed = surfaceColorDrawn != background
            // A submitted image can reach the compositor after its new bounds. This fill
            // always covers those bounds, so an expanding pane never exposes the window's
            // different background. The transparent Metal clear avoids double opacity.
            CATransaction.begin()
            CATransaction.setDisableActions(true)
            layer.backgroundColor = background.cgColor
            CATransaction.commit()
            hasDrawn = true
            dimDrawn = dim
            surfaceColorDrawn = background
            if changed { onSurfaceDrawn?() }
        } else {
            needsRender = true
        }
        if Perf.enabled {
            Perf.shared.split(pane: pane, update: perfDraw - perfGrid, draw: CACurrentMediaTime() - perfDraw)
        }

        let newCursor = (renderer.snapshot.info.cursor_col, renderer.snapshot.info.cursor_row)
        if hasMarkedText() && (oldCursor.0 != newCursor.0 || oldCursor.1 != newCursor.1) {
            updateMarkedTextOverlay()
        }
    }

    /// Visual bell.
    func flash() {
        flashStart = CACurrentMediaTime()
        wakeLink()
    }

    /// The curve overshoots, so the eased dim can leave 0...1 for a moment.
    private func dimValue(at time: CFTimeInterval) -> Float {
        Float(min(1, max(0, dimTween.value(at: time))))
    }

    /// Dims the pane while another pane of its tab has focus. The dim eases in and out.
    func setDimmed(_ dimmed: Bool) {
        let target = dimmed ? Double(config.unfocusedSplitDim) : 0
        guard dimTween.to != target else { return }
        dimTween.move(to: target, duration: Motion.fast, at: CACurrentMediaTime())
        wakeLink()
    }

    // MARK: Overlays

    private func layoutOverlays() {
        progressBar?.frame = NSRect(x: 0, y: 0, width: bounds.width, height: ProgressBarView.height)
        if let badge = lockBadge {
            badge.frame = NSRect(x: bounds.width - 26, y: 6, width: 18, height: 18)
        }
        offlineOverlay?.frame = bounds
        if let toast = toastView {
            let size = toast.frame.size
            toast.setFrameOrigin(NSPoint(x: (bounds.width - size.width) / 2, y: bounds.height - size.height - 12))
        }
    }

    func setLockBadgeVisible(_ visible: Bool) {
        if visible && lockBadge == nil {
            let badge = NSImageView()
            badge.image = NSImage(systemSymbolName: "lock.fill", accessibilityDescription: "Secure Keyboard Entry")
            badge.symbolConfiguration = NSImage.SymbolConfiguration(pointSize: 13, weight: .semibold)
            badge.contentTintColor = NSColor.systemOrange
            badge.toolTip = "Secure Keyboard Entry is on"
            addSubview(badge)
            lockBadge = badge
        }
        lockBadge?.isHidden = !visible
        layoutOverlays()
    }

    /// The progress a pane shows. A working agent's "busy" without a percentage is left out: its
    /// dot already says it is working. An idle agent's dot is hidden, so its busy bar shows.
    static func shownProgress(_ info: PaneInfo?) -> ProgressReport? {
        guard let progress = info?.progress else { return nil }
        let working = info?.agent?.status == .working
        return working && progress.state == .indeterminate ? nil : progress
    }

    /// Progress bar along the top edge (OSC 9;4), like Ghostty's.
    func setProgress(_ report: ProgressReport?) {
        guard let report else {
            progressBar?.removeFromSuperview()
            progressBar = nil
            return
        }
        if progressBar == nil {
            let bar = ProgressBarView()
            addSubview(bar)
            progressBar = bar
            layoutOverlays()
        }
        progressBar?.report = report
    }

    /// The pane's host is not connected: the last frame stays, under "Disconnected —
    /// reconnecting…" (with the retry countdown), and input is blocked. nil: connected.
    func setOffline(_ message: String?) {
        guard let message else {
            offlineOverlay?.removeFromSuperview()
            offlineOverlay = nil
            return
        }
        let overlay = offlineOverlay ?? OfflineOverlay()
        overlay.message = message
        if overlay.superview !== self {
            addSubview(overlay, positioned: .above, relativeTo: nil)
            offlineOverlay = overlay
        }
        layoutOverlays()
    }

    /// Input goes nowhere while the pane's host is disconnected.
    var isOffline: Bool { offlineOverlay != nil }

    /// Small transient message at the bottom of the pane, with a button when `action` is given
    /// (its title and what it does).
    func showToast(_ text: String, duration: TimeInterval = 2.5, action: (String, () -> Void)? = nil) {
        toastView?.removeFromSuperview()
        let label = NSTextField(labelWithString: text)
        label.font = NSFont.systemFont(ofSize: 11, weight: .medium)
        let chrome = SessionManager.shared.config.chrome
        label.textColor = chrome.contentPrimary
        label.sizeToFit()
        var button: NSButton?
        if let (title, run) = action {
            let b = ToastButton(title: title, run: run)
            b.font = NSFont.systemFont(ofSize: 11, weight: .semibold)
            b.contentTintColor = chrome.accent
            b.sizeToFit()
            button = b
        }
        let extra = button.map { $0.frame.width + 8 } ?? 0
        let height = max(label.frame.height, button?.frame.height ?? 0) + 8
        let box = NSView(frame: NSRect(x: 0, y: 0, width: label.frame.width + 20 + extra, height: height))
        box.wantsLayer = true
        box.layer?.backgroundColor = chrome.surfaceRaised.withAlphaComponent(0.92).cgColor
        box.layer?.cornerRadius = ChromeRadius.control
        label.frame.origin = NSPoint(x: 10, y: (height - label.frame.height) / 2)
        box.addSubview(label)
        if let button {
            button.frame.origin = NSPoint(x: label.frame.maxX + 8, y: (height - button.frame.height) / 2)
            box.addSubview(button)
        }
        box.alphaValue = 0
        addSubview(box)
        toastView = box
        layoutOverlays()
        NSAnimationContext.runAnimationGroup { ctx in
            ctx.duration = Motion.duration(Motion.fast)
            ctx.timingFunction = Motion.timingFunction
            box.animator().alphaValue = 1
        }
        // An earlier toast's fade and removal, still due, are not this one's.
        NSObject.cancelPreviousPerformRequests(withTarget: self, selector: #selector(fadeToast), object: nil)
        NSObject.cancelPreviousPerformRequests(withTarget: self, selector: #selector(removeToast), object: nil)
        perform(#selector(fadeToast), with: nil, afterDelay: duration)
    }

    /// A borderless button in a toast that runs a closure.
    private final class ToastButton: NSButton {
        private let run: () -> Void

        init(title: String, run: @escaping () -> Void) {
            self.run = run
            super.init(frame: .zero)
            self.title = title
            isBordered = false
            target = self
            action = #selector(clicked)
        }

        required init?(coder: NSCoder) { fatalError("init(coder:) is not supported") }

        @objc private func clicked() { run() }
    }

    @objc private func fadeToast() {
        NSAnimationContext.runAnimationGroup { ctx in
            ctx.duration = Motion.duration(Motion.fast)
            ctx.timingFunction = Motion.timingFunction
            toastView?.animator().alphaValue = 0
        }
        perform(#selector(removeToast), with: nil, afterDelay: Motion.duration(Motion.fast))
    }

    @objc private func removeToast() {
        toastView?.removeFromSuperview()
        toastView = nil
        // A transfer under way comes back with its Cancel once the message is gone.
        if !transfers.isEmpty { refreshTransferToast() }
    }

    /// "Restored" toast for panes that survived a daemon restart / reboot.
    func maybeShowRestoredToast() {
        guard !restoredToastShown, subscribed, let info = SessionManager.shared.panes[pane], info.restored else { return }
        restoredToastShown = true
        showToast("Session restored")
    }

    // MARK: Tab completion

    private lazy var completion: CompletionPopup = {
        let p = CompletionPopup()
        p.onAccept = { [weak self] item in self?.acceptCompletion(item) }
        return p
    }()
    private var completionRefresh: DispatchWorkItem?
    /// Numbers completion refreshes, so only the answer to the latest one is shown.
    private var completionQuery = 0

    /// Tab and the menu's navigation keys. Returns true when the key was consumed.
    private func handleCompletionKey(_ event: NSEvent) -> Bool {
        let mods = event.modifierFlags.intersection([.command, .control, .option, .shift])
        if completion.isVisible {
            switch event.keyCode {
            case 48: // Tab / Shift-Tab
                completion.move(mods.contains(.shift) ? -1 : 1)
                return true
            case 125: completion.move(1); return true   // down
            case 126: completion.move(-1); return true  // up
            case 36, 76: // return, enter: accept
                if let item = completion.selected { acceptCompletion(item) }
                return true
            case 124 where mods.isEmpty: // right: accept (Cmd+Right goes to the end of the line)
                if let item = completion.selected { acceptCompletion(item) }
                return true
            case 53: // escape
                completion.close()
                return true
            default:
                // Typing goes to the shell; the menu follows what is typed.
                scheduleCompletionRefresh()
                return false
            }
        }
        guard event.keyCode == 48, mods.isEmpty, !hasMarkedText() else { return false }
        return startCompletion()
    }

    /// Asks the daemon for candidates. False (Tab goes to the shell) when there are none, when
    /// not at a prompt, or in full-screen apps.
    private func startCompletion() -> Bool {
        guard config.tabCompletion, (snapshotModes & TermMode.altScreen) == 0,
              SessionManager.shared.panes[pane]?.atPrompt == true,
              let (word, items) = fetchCompletions(), !items.isEmpty
        else { return false }
        if items.count == 1 {
            insertCompletion(items[0].text, replacing: word, final: !items[0].isDirectory)
            return true
        }
        // Complete the common prefix, then offer the rest.
        let common = items.map(\.text).reduce(items[0].text) { $0.commonPrefix(with: $1) }
        var typed = word
        if common.count > word.count {
            insertCompletion(common, replacing: word, final: false)
            typed = common
        }
        showCompletions(items, word: typed)
        return true
    }

    /// Tab has to know right away whether it completes or goes to the shell: a short timeout,
    /// and nothing while the host is offline.
    private func fetchCompletions() -> (String, [CompletionCandidate])? {
        guard !isOffline,
              let resp = Core.shared.request(object: ["Complete": ["pane": pane.number]], host: pane.host,
                                             timeout: 1)
        else { return nil }
        return parseCompletions(resp)
    }

    private func parseCompletions(_ resp: Any?) -> (String, [CompletionCandidate])? {
        guard let v = JSON.variant(resp), v.name == "Completions", let d = v.payload as? [String: Any]
        else { return nil }
        let word = jsonString(d["word"]) ?? ""
        let items = (d["items"] as? [[String: Any]] ?? []).compactMap { i -> CompletionCandidate? in
            guard let text = jsonString(i["text"]) else { return nil }
            return CompletionCandidate(text: text, kind: jsonString(i["kind"]) ?? "", description: jsonString(i["description"]))
        }
        return (word, items)
    }

    private func showCompletions(_ items: [CompletionCandidate], word: String) {
        guard let window = window else { return }
        let rect = window.convertToScreen(convert(cursorRect(), to: nil))
        completion.show(items, word: word, anchor: rect, parent: window)
    }

    /// After a typed key reaches the shell (and it echoed), re-query; close when nothing is left.
    private func scheduleCompletionRefresh() {
        completionRefresh?.cancel()
        // Every key makes answers to earlier queries stale, also the one still on its way.
        completionQuery += 1
        let query = completionQuery
        let work = DispatchWorkItem { [weak self] in
            guard let self, self.completion.isVisible, !self.isOffline else { return }
            Core.shared.requestAsync(object: ["Complete": ["pane": self.pane.number]], host: self.pane.host,
                                     timeout: 2) { [weak self] resp in
                guard let self, query == self.completionQuery, self.completion.isVisible else { return }
                guard let (word, items) = self.parseCompletions(resp), !items.isEmpty,
                      SessionManager.shared.panes[self.pane]?.atPrompt == true
                else {
                    self.completion.close()
                    return
                }
                self.showCompletions(items, word: word)
            }
        }
        completionRefresh = work
        DispatchQueue.main.asyncAfter(deadline: .now() + .milliseconds(60), execute: work)
    }

    private func acceptCompletion(_ item: CompletionCandidate) {
        let word = completion.word
        completion.close()
        insertCompletion(item.text, replacing: word, final: !item.continuesWord)
    }

    /// Types the completion into the shell: only the missing part when `text` extends `word`,
    /// else backspaces over the word first. Special characters are escaped.
    private func insertCompletion(_ text: String, replacing word: String, final: Bool) {
        guard let escaped = Self.shellEscape(text), let typed = Self.shellEscape(word) else { return }
        var out = ""
        if escaped.hasPrefix(typed) {
            out = String(escaped.dropFirst(typed.count))
        } else {
            // Erase what is on the line: the word as typed, escapes included.
            out = String(repeating: "\u{7f}", count: typed.count) + escaped
        }
        if final { out += " " }
        Core.shared.input(pane, text: out)
    }

    private static let rejectedShellCategories: Set<Unicode.GeneralCategory> = [
        .control, .format, .lineSeparator, .paragraphSeparator,
    ]

    private static func isSafeShellASCII(_ scalar: Unicode.Scalar) -> Bool {
        switch scalar.value {
        case 0x30...0x39, 0x41...0x5A, 0x61...0x7A, 0x2F, 0x2E, 0x5F, 0x2D:
            return true
        default:
            return false
        }
    }

    /// nil for text with control, format, or line/paragraph-separator scalars: no escape is safe
    /// in every shell (a backslash before a line break continues the line, and format scalars can
    /// merge with metacharacters into grapheme clusters), so such text is not typed at all.
    static func shellEscape(_ s: String) -> String? {
        var out = ""
        out.reserveCapacity(s.count)
        for scalar in s.unicodeScalars {
            if rejectedShellCategories.contains(scalar.properties.generalCategory) {
                return nil
            }
            if isSafeShellASCII(scalar) {
                out.unicodeScalars.append(scalar)
            } else {
                out.append("\\")
                out.unicodeScalars.append(scalar)
            }
        }
        return out
    }

    /// Cursor cell rectangle in view coordinates.
    private func cursorRect() -> NSRect {
        let info = renderer.snapshot.info
        let cell = cellSizePoints
        let scale = backingScale
        let x = CGFloat(padXPixels) / scale + CGFloat(info.cursor_col) * cell.width
        let y = CGFloat(padYPixels) / scale + CGFloat(info.cursor_row) * cell.height
        return NSRect(x: x, y: y, width: cell.width, height: cell.height)
    }

    private func updateMarkedTextOverlay() {
        guard markedText.length > 0 else {
            markedLabel?.removeFromSuperview()
            markedLabel = nil
            return
        }
        let label: NSTextField
        if let existing = markedLabel {
            label = existing
        } else {
            label = NSTextField(labelWithString: "")
            label.drawsBackground = true
            label.isBordered = false
            addSubview(label)
            markedLabel = label
        }
        let fontSize = SessionManager.shared.effectiveFontSize
        let font = NSFont(name: config.fontFamily, size: fontSize)
            ?? NSFont.monospacedSystemFont(ofSize: fontSize, weight: .regular)
        let attrs: [NSAttributedString.Key: Any] = [
            .font: font,
            .foregroundColor: colorFromRGB(config.theme.foreground),
            .underlineStyle: NSUnderlineStyle.single.rawValue,
        ]
        label.attributedStringValue = NSAttributedString(string: markedText.string, attributes: attrs)
        label.backgroundColor = colorFromRGB(config.theme.background)
        label.sizeToFit()
        let rect = cursorRect()
        label.frame = NSRect(x: rect.minX, y: rect.minY, width: max(label.frame.width, rect.width),
                             height: max(label.frame.height, rect.height))
    }

    // MARK: Keyboard

    override func performKeyEquivalent(with event: NSEvent) -> Bool {
        guard event.type == .keyDown, window?.firstResponder === self else { return false }
        let flags = event.modifierFlags
        // Command shortcuts belong to the menu.
        if flags.contains(.command) { return false }
        // Control combinations (Ctrl+Tab, Ctrl+Return, ...) would otherwise be eaten by AppKit.
        if flags.contains(.control) {
            keyDown(with: event)
            return true
        }
        return false
    }

    override func keyDown(with event: NSEvent) {
        if isOffline { return }
        if Perf.enabled { Perf.shared.key(pane: pane) }
        accessibilityModel.lastKey = CACurrentMediaTime()
        NSCursor.setHiddenUntilMouseMoves(true)
        smoothActive = false
        resetBlink()
        let flags = event.modifierFlags
        if handleCompletionKey(event) { return }
        let action = event.isARepeat ? KeyActionCode.repeating : KeyActionCode.press

        if flags.contains(.command) {
            // Not a menu shortcut: a few fallbacks, otherwise forward with the Super modifier.
            if handleCommandFallback(event) { return }
            sendKey(event, action: action, text: nil, optionIsAlt: false)
            return
        }

        let optionIsAlt = KeyMapping.optionActsAsAlt(event, setting: config.optionAsAlt)
        let hadMarked = hasMarkedText()

        if optionIsAlt && !hadMarked {
            // Option is Alt: send the unmodified character with the Alt modifier and skip
            // macOS composition (so Option+e does not start a dead key).
            var text: String? = nil
            if !flags.contains(.control),
               let t = event.characters(byApplyingModifiers: flags.intersection([.shift, .capsLock])),
               KeyMapping.isPrintable(t) {
                text = t
            }
            sendKey(event, action: action, text: text, optionIsAlt: true)
            return
        }

        keyTextAccumulator = []
        keyCommandIssued = false
        interpretKeyEvents([event])
        let committed = keyTextAccumulator ?? []
        keyTextAccumulator = nil

        if !committed.isEmpty {
            let text = committed.joined()
            if hadMarked {
                // IME / dead key commit: plain text, not a key press.
                Core.shared.input(pane, text: text)
                // Some input methods (Korean) commit and pass the key on too: Return, arrows,
                // Backspace still do what they do.
                if keyCommandIssued {
                    sendKey(event, action: action, text: nil, optionIsAlt: false)
                }
            } else {
                sendKey(event, action: action, text: KeyMapping.isPrintable(text) ? text : nil, optionIsAlt: false)
            }
            return
        }
        if hadMarked || hasMarkedText() {
            // Composition ended and the input method passed the key on.
            if keyCommandIssued && !hasMarkedText() {
                sendKey(event, action: action, text: nil, optionIsAlt: false)
            }
            // Otherwise the input method consumed the key (preedit update / cancel).
            return
        }
        sendKey(event, action: action, text: nil, optionIsAlt: false)
    }

    override func keyUp(with event: NSEvent) {
        if isOffline { return }
        if event.modifierFlags.contains(.command) || hasMarkedText() { return }
        let optionIsAlt = KeyMapping.optionActsAsAlt(event, setting: config.optionAsAlt)
        sendKey(event, action: KeyActionCode.release, text: nil, optionIsAlt: optionIsAlt)
    }

    override func flagsChanged(with event: NSEvent) {
        updateHover(modifiers: event.modifierFlags)
        if isOffline { return }
        let flags = event.modifierFlags
        let optionIsAlt = config.optionAsAlt != .none
        let mods = KeyMapping.mods(flags, optionIsAlt: optionIsAlt)
        if event.keyCode == 0x39 {
            let down = flags.contains(.capsLock)
            Core.shared.key(pane, kind: KeyKind.named, code: KeyMapping.capsLock, mods: mods,
                            action: down ? KeyActionCode.press : KeyActionCode.release,
                            text: nil, shifted: 0, baseLayout: 0)
            return
        }
        guard let m = KeyMapping.modifierKeys[event.keyCode] else { return }
        let down = (flags.rawValue & m.mask) != 0
        Core.shared.key(pane, kind: KeyKind.named, code: m.key, mods: mods,
                        action: down ? KeyActionCode.press : KeyActionCode.release,
                        text: nil, shifted: 0, baseLayout: 0)
    }

    /// Converts an NSEvent into a `thurm_key_event`.
    private func sendKey(_ event: NSEvent, action: UInt8, text: String?, optionIsAlt: Bool) {
        let keyCode = event.keyCode
        let named = KeyMapping.named[keyCode]
        // Option never composes text on named keys (arrows, F-keys...), so it is always Alt there.
        let mods = KeyMapping.mods(event.modifierFlags, optionIsAlt: optionIsAlt || named != nil)
        if let named = named {
            // Keypad keys keep their text (digits, operators) for the legacy encoding.
            let keyText = KeyMapping.isKeypad(keyCode) ? text : nil
            Core.shared.key(pane, kind: KeyKind.named, code: named, mods: mods, action: action,
                            text: keyText, shifted: 0, baseLayout: 0)
            return
        }
        let base = KeyMapping.baseLayoutScalar(keyCode)
        let code = KeyMapping.lowercasedScalar(event.characters(byApplyingModifiers: []))
            ?? KeyMapping.lowercasedScalar(event.charactersIgnoringModifiers)
            ?? base
        guard code != 0 else {
            if let t = text, action != KeyActionCode.release { Core.shared.input(pane, text: t) }
            return
        }
        var shifted: UInt32 = 0
        if let s = event.characters(byApplyingModifiers: .shift), let first = s.unicodeScalars.first {
            shifted = first.value
        }
        Core.shared.key(pane, kind: KeyKind.text, code: code, mods: mods, action: action,
                        text: action == KeyActionCode.release ? nil : text,
                        shifted: shifted, baseLayout: base == code ? 0 : base)
    }

    /// Command shortcuts that the menu may not match on every layout.
    private func handleCommandFallback(_ event: NSEvent) -> Bool {
        if MainMenu.physicalFallback(event) { return true }
        let flags = event.modifierFlags
        if flags.isDisjoint(with: [.shift, .control, .option]) {
            // Line editing as in other macOS terminals: Cmd+Backspace deletes to its start (Ctrl+U),
            // Cmd+Left/Right go to its start/end (Ctrl+A/Ctrl+E).
            let text: String?
            switch event.keyCode {
            case 0x33: text = "\u{15}"
            case 0x7B: text = "\u{01}"
            case 0x7C: text = "\u{05}"
            default: text = nil
            }
            if let text {
                Core.shared.input(pane, text: text)
                return true
            }
        }
        guard flags.contains(.shift) else { return false }
        switch event.keyCode {
        case 0x21: // [
            window?.selectPreviousTab(nil)
            return true
        case 0x1E: // ]
            window?.selectNextTab(nil)
            return true
        case 0x2B: // ,
            SessionManager.shared.reloadConfig(notifyDaemon: true)
            return true
        default:
            return false
        }
    }

    // MARK: NSTextInputClient

    func insertText(_ string: Any, replacementRange: NSRange) {
        let text: String
        if let s = string as? NSAttributedString {
            text = s.string
        } else if let s = string as? String {
            text = s
        } else {
            return
        }
        markedText = NSMutableAttributedString()
        updateMarkedTextOverlay()
        if keyTextAccumulator != nil {
            keyTextAccumulator?.append(text)
            return
        }
        // Outside keyDown (character palette, dictation, ...): plain text.
        if isOffline { return }
        Core.shared.input(pane, text: text)
    }

    override func doCommand(by selector: Selector) {
        // Keys like Return, arrows and Ctrl combinations are sent as key events after
        // interpretKeyEvents returns (never beep); note that the input method passed it on.
        if keyTextAccumulator != nil { keyCommandIssued = true }
    }

    func setMarkedText(_ string: Any, selectedRange: NSRange, replacementRange: NSRange) {
        if let s = string as? NSAttributedString {
            markedText = NSMutableAttributedString(attributedString: s)
        } else if let s = string as? String {
            markedText = NSMutableAttributedString(string: s)
        }
        updateMarkedTextOverlay()
    }

    func unmarkText() {
        markedText = NSMutableAttributedString()
        updateMarkedTextOverlay()
    }

    func selectedRange() -> NSRange {
        NSRange(location: NSNotFound, length: 0)
    }

    func markedRange() -> NSRange {
        markedText.length > 0 ? NSRange(location: 0, length: markedText.length) : NSRange(location: NSNotFound, length: 0)
    }

    func hasMarkedText() -> Bool {
        markedText.length > 0
    }

    func attributedSubstring(forProposedRange range: NSRange, actualRange: NSRangePointer?) -> NSAttributedString? {
        nil
    }

    func validAttributesForMarkedText() -> [NSAttributedString.Key] {
        [.underlineStyle, .backgroundColor, .foregroundColor]
    }

    func firstRect(forCharacterRange range: NSRange, actualRange: NSRangePointer?) -> NSRect {
        guard let window = window else { return .zero }
        let inWindow = convert(cursorRect(), to: nil)
        return window.convertToScreen(inWindow)
    }

    func characterIndex(for point: NSPoint) -> Int {
        NSNotFound
    }

    // MARK: Edit actions

    /// The selected text, or nil without a selection.
    func selectedText() -> String? {
        // Local panes answer from the app's own copy; a remote host gets a moment, not forever.
        guard let resp = Core.shared.request(object: ["CopySelection": ["pane": pane.number]], host: pane.host,
                                             timeout: 2),
              let v = JSON.variant(resp), v.name == "Text",
              let text = v.payload as? String, !text.isEmpty
        else { return nil }
        return text
    }

    /// Where the mouse pointer is now, in this view, or nil when it is not over the view. Read
    /// from the window rather than the hover events, which stop while the window is not key.
    func pointerLocation() -> NSPoint? {
        guard let window else { return nil }
        let point = convert(window.mouseLocationOutsideOfEventStream, from: nil)
        return bounds.contains(point) ? point : nil
    }

    /// The file the mouse pointer is over, as the context menu's Quick Look finds it: a path as
    /// written there, or a `file://` link's path. Nil when the pointer is not over this pane.
    func pointedFile() -> String? {
        guard let point = pointerLocation() else { return nil }
        let p = cellPosition(point)
        guard p.inGrid else { return nil }
        let (text, columns) = renderer.snapshot.rowText(p.row)
        switch TerminalFileReference.at(text: text, columns: columns, column: p.col,
                                        link: linkURL(col: p.col, row: p.row)) {
        case .path(let path)?: return path
        case .fileURL(let url)?: return url.path
        case nil: return nil
        }
    }

    @objc func copy(_ sender: Any?) {
        guard let text = selectedText() else { return }
        let pb = NSPasteboard.general
        pb.clearContents()
        pb.setString(text, forType: .string)
    }

    @objc func insertPath(_ sender: Any?) {
        completion.close()
        InsertPathPicker.shared.show(for: self)
    }

    @discardableResult
    func insertPickedPath(_ path: String, cwd: String) -> Bool {
        guard !isOffline, window != nil, let info = SessionManager.shared.panes[pane],
              info.alive, !info.passwordInput, info.cwd == cwd,
              !["ssh", "mosh", "mosh-client"].contains(info.foregroundName ?? ""),
              let text = InsertPathPicker.shellText(path) else {
            showToast("The terminal changed. Open Insert Path again.")
            return false
        }
        window?.makeFirstResponder(self)
        type(text)
        return true
    }

    @objc func paste(_ sender: Any?) {
        paste(from: NSPasteboard.general)
    }

    /// Whether this pane's host takes files (tests set it).
    var transfersFiles: Bool?

    /// Where remote previews are fetched and kept (tests use their own).
    /// Taken on first use: a pane that never previews a remote file never opens the cache.
    lazy var previewCache = RemoteFileCache.shared

    /// Takes what a paste or drop types into the pane, in place of sending it (tests).
    var pasteText: ((String) -> Void)?

    /// Types `text` into the pane as a paste.
    private func type(_ text: String) {
        if let pasteText { return pasteText(text) }
        Core.shared.paste(pane, text: text)
    }

    /// Asks whether to send copied or dropped files to the host (tests answer for the user).
    var confirmSend: (([URL], HostId) -> Bool)?

    /// "Send 2 files to devbox?", naming every one of them.
    static func askToSend(_ urls: [URL], _ host: HostId) -> Bool {
        sendAlert(urls, host).runModal() == .alertFirstButtonReturn
    }

    /// The question `askToSend` asks: every file it would send is listed, in a list that
    /// scrolls, none left out.
    static func sendAlert(_ urls: [URL], _ host: HostId) -> NSAlert {
        let alert = NSAlert()
        alert.messageText = urls.count == 1 ? "Send \(urls[0].lastPathComponent) to \(host)?"
            : "Send \(urls.count) files to \(host)?"
        alert.informativeText = "These files are copied to the host and their paths there typed."
        let list = NSTextView(frame: NSRect(x: 0, y: 0, width: 420, height: 0))
        list.isEditable = false
        list.isSelectable = true
        list.drawsBackground = false
        list.font = NSFont.monospacedSystemFont(ofSize: 11, weight: .regular)
        list.string = urls.map(\.path).joined(separator: "\n")
        list.isVerticallyResizable = true
        list.textContainer?.widthTracksTextView = true
        list.sizeToFit()
        let scroll = NSScrollView(frame: NSRect(x: 0, y: 0, width: 420,
                                                height: min(160, max(40, list.frame.height + 8))))
        scroll.hasVerticalScroller = true
        scroll.borderType = .bezelBorder
        scroll.documentView = list
        alert.accessoryView = scroll
        alert.addButton(withTitle: "Send")
        alert.addButton(withTitle: "Cancel")
        return alert
    }

    /// Starts an upload (`Core.startUpload`; tests stand in for it).
    var uploader: Core.UploadStarter = Core.startUpload

    private var hostTakesFiles: Bool {
        pane.isRemote && (transfersFiles ?? Core.shared.canTransfer(pane.host))
    }

    func paste(from pb: NSPasteboard) {
        if isOffline { return }
        // Files and images copied here go to a remote pane's host as files. Files only once
        // asked: any app can put a file's address on the pasteboard.
        if hostTakesFiles {
            switch Self.uploadPlan(pb, pasting: true) {
            case .none: break
            case .files(let urls):
                if (confirmSend ?? Self.askToSend)(urls, pane.host) {
                    startUpload(.files(urls), from: pb)
                }
                return
            case let plan: return startUpload(plan, from: pb)
            }
        }
        if pb.string(forType: .string) == nil, pb.availableType(from: [.png, .tiff]) != nil {
            // An image: its file's path (on the pane's host).
            if let path = imagePath(pb), let escaped = Self.shellEscape(path) {
                type(escaped + " ")
            }
            return
        }
        guard let text = pb.string(forType: .string), !text.isEmpty, pasteConfirmed(text) else { return }
        type(text)
    }

    /// `confirm_multiline_paste`: several lines into a program without bracketed paste would
    /// run one by one as they arrive; ask first. For pastes and drops alike.
    private func pasteConfirmed(_ text: String) -> Bool {
        let bracketed = (snapshotModes & TermMode.bracketedPaste) != 0
        let multiline = text.unicodeScalars.contains { $0 == "\n" || $0 == "\r" }
        guard config.confirmMultilinePaste && multiline && !bracketed else { return true }
        let lines = text.components(separatedBy: .newlines).filter { !$0.isEmpty }.count
        let alert = NSAlert()
        alert.messageText = "Paste \(lines) lines?"
        alert.informativeText = "The program in this pane did not enable bracketed paste, so every line "
            + "may run as a separate command as soon as it is pasted."
        alert.alertStyle = .warning
        alert.addButton(withTitle: "Paste")
        alert.addButton(withTitle: "Cancel")
        return alert.runModal() == .alertFirstButtonReturn
    }

    // MARK: Drag and drop

    override func draggingEntered(_ sender: NSDraggingInfo) -> NSDragOperation {
        dropText(sender.draggingPasteboard) == nil ? [] : .copy
    }

    override func draggingUpdated(_ sender: NSDraggingInfo) -> NSDragOperation {
        draggingEntered(sender)
    }

    override func performDragOperation(_ sender: NSDraggingInfo) -> Bool {
        if isOffline { return false }
        // Files dropped on a remote pane go to its host, and their paths there are typed. Files
        // only once asked, by name: the app a drag comes from may put a file's address in it
        // beside what it shows.
        if hostTakesFiles {
            switch Self.uploadPlan(sender.draggingPasteboard, pasting: false) {
            case .none: break
            case .files(let urls):
                window?.makeKeyAndOrderFront(nil)
                window?.makeFirstResponder(self)
                guard (confirmSend ?? Self.askToSend)(urls, pane.host) else { return false }
                startUpload(.files(urls), from: sender.draggingPasteboard)
                return true
            case let plan:
                window?.makeKeyAndOrderFront(nil)
                window?.makeFirstResponder(self)
                startUpload(plan, from: sender.draggingPasteboard)
                return true
            }
        }
        guard let text = dropText(sender.draggingPasteboard, materialize: true) else { return false }
        window?.makeKeyAndOrderFront(nil)
        window?.makeFirstResponder(self)
        guard pasteConfirmed(text) else { return false }
        type(text)
        return true
    }

    /// What a drop inserts: shell-escaped paths for files, the URL for links, image data saved to
    /// a temporary PNG (e.g. an image dragged out of a browser), or plain text. `materialize`
    /// writes that PNG; without it only the kind of content is checked.
    private func dropText(_ pb: NSPasteboard, materialize: Bool = false) -> String? {
        let fileOpts: [NSPasteboard.ReadingOptionKey: Any] = [.urlReadingFileURLsOnly: true]
        // Mac paths mean nothing on a remote host: files dropped on a remote pane go by name only
        // when they are images (copied over), else as their paths as text.
        if let urls = pb.readObjects(forClasses: [NSURL.self], options: fileOpts) as? [URL], !urls.isEmpty,
           !pane.isRemote || pb.availableType(from: [.png, .tiff]) == nil {
            let paths = urls.compactMap { Self.shellEscape($0.path) }
            return paths.isEmpty ? "" : paths.joined(separator: " ") + " "
        }
        if pb.availableType(from: [.png, .tiff]) != nil {
            guard materialize else { return "" }
            if let path = imagePath(pb), let escaped = Self.shellEscape(path) { return escaped + " " }
        }
        if let url = pb.readObjects(forClasses: [NSURL.self], options: nil)?.first as? URL {
            return url.absoluteString
        }
        if let text = pb.string(forType: .string), !text.isEmpty { return text }
        return nil
    }

    /// What a drop or paste on a remote pane sends to its host.
    enum UploadPlan: Equatable {
        /// Nothing: text, a link, or nothing usable.
        case none
        /// Files on this Mac.
        case files([URL])
        /// A folder is among the files: nothing is sent.
        case folder(String)
        /// Image data (a screenshot, an image dragged out of a browser).
        case image
    }

    /// What `pb` sends to a remote pane's host. A paste with text pastes the text, whatever
    /// else is there: any app may put a file's address beside the text it copied, and nothing
    /// on the pasteboard tells such a file from one the user meant to send. Files copied with
    /// their names as text (Finder's) go with **Send Copied Files**, asked for by name.
    static func uploadPlan(_ pb: NSPasteboard, pasting: Bool) -> UploadPlan {
        let fileOpts: [NSPasteboard.ReadingOptionKey: Any] = [.urlReadingFileURLsOnly: true]
        let urls = pb.readObjects(forClasses: [NSURL.self], options: fileOpts) as? [URL] ?? []
        if pasting, let text = pb.string(forType: .string),
           !text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            return .none
        }
        if !urls.isEmpty {
            for url in urls {
                var isDir: ObjCBool = false
                if FileManager.default.fileExists(atPath: url.path, isDirectory: &isDir), isDir.boolValue {
                    return .folder(url.lastPathComponent)
                }
            }
            return .files(urls)
        }
        if pb.availableType(from: [.png, .tiff]) != nil, !pasting || pb.string(forType: .string) == nil {
            return .image
        }
        return .none
    }

    /// **Send Copied Files**: the files on the pasteboard go to the host, asked for by name,
    /// its text aside. What a user picks to send files they copied, where a paste pastes text.
    @objc func sendCopiedFiles(_ sender: Any?) {
        sendCopiedFiles(from: NSPasteboard.general)
    }

    func sendCopiedFiles(from pb: NSPasteboard) {
        guard !isOffline, hostTakesFiles else { return }
        switch Self.uploadPlan(pb, pasting: false) {
        case .files(let urls):
            if (confirmSend ?? Self.askToSend)(urls, pane.host) {
                startUpload(.files(urls), from: pb)
            }
        case .folder(let name):
            startUpload(.folder(name), from: pb)
        case .image, .none:
            showToast("No files were copied.")
        }
    }

    /// Whether `pb` has files to send to the host (for **Send Copied Files**).
    static func hasCopiedFiles(_ pb: NSPasteboard) -> Bool {
        let fileOpts: [NSPasteboard.ReadingOptionKey: Any] = [.urlReadingFileURLsOnly: true]
        return !((pb.readObjects(forClasses: [NSURL.self], options: fileOpts) as? [URL]) ?? []).isEmpty
    }

    /// Sends what `plan` names to the pane's host as one batch, with a toast that shows how far
    /// it got and can cancel it.
    private func startUpload(_ plan: UploadPlan, from pb: NSPasteboard) {
        let host = pane.host
        var files: [(path: String, name: String?)] = []
        var owned: URL?
        switch plan {
        case .none:
            return
        case .folder(let name):
            showToast("\(name) is a folder: only files are sent to \(host).", duration: 5)
            return
        case .files(let urls):
            files = urls.map { ($0.path, nil) }
        case .image:
            guard let path = Self.saveDroppedImage(pb) else {
                showToast("Could not read the image.", duration: 5)
                return
            }
            files = [(path, (path as NSString).lastPathComponent)]
            owned = URL(fileURLWithPath: path)
        }
        let what = files.count == 1 ? (files[0].name ?? (files[0].path as NSString).lastPathComponent)
            : "\(files.count) files"
        // A batch dropped while another is sent waits for it: neither is given up. Waiting, it
        // is behind the one being sent in the toast; its Cancel comes once it is sent.
        let item = PaneTransfer(text: "Waiting to send \(what) to \(host)…")
        uploadQueue.append((files, what, item, owned))
        beginTransfer(item)
        sendNextUpload()
    }

    /// Starts the first waiting batch, unless one is being sent.
    private func sendNextUpload() {
        guard !uploading, !uploadQueue.isEmpty else { return }
        let (files, what, item, owned) = uploadQueue.removeFirst()
        let host = pane.host
        uploading = true
        var finished = false
        updateTransfer(item, "Sending \(what) to \(host)…")
        let cancel = uploader(pane, files, { [weak self] p in
            guard !finished else { return }
            self?.updateTransfer(item, "Sending \(what) to \(host)… \(Int(p.fraction * 100))%")
        }, { [weak self] outcome in
            finished = true
            // The image made for it is on the host now, or not wanted.
            if let owned { try? FileManager.default.removeItem(at: owned) }
            guard let self else { return }
            self.endTransfer(item)
            if outcome.cancelled {
                self.showToast("Upload of \(what) cancelled")
            } else if outcome.folder {
                self.showToast("Only files are sent to \(host), not folders.", duration: 5)
            } else if let e = outcome.error {
                self.showToast("Could not send \(what) to \(host): \(e)", duration: 6)
            }
            self.uploading = false
            self.sendNextUpload()
        })
        item.cancel = cancel ?? {}
    }

    /// Downloads the file at `path` on this pane's host into `dir` (`~/Downloads`) under a
    /// free name, with progress and Cancel in the toast. Shows the file in Finder when done.
    func download(remotePath path: String, into dir: URL,
                  start: Core.FolderDownloadStarter = Core.startFolderDownload,
                  reveal: @escaping (URL) -> Void = { NSWorkspace.shared.activateFileViewerSelecting([$0]) }) {
        let name = (path as NSString).lastPathComponent
        let host = pane.host
        let item = PaneTransfer(text: "Downloading \(name) from \(host)…")
        beginTransfer(item)
        var finished = false
        let cancel = start(pane, path, dir, name.isEmpty ? "file" : name, { [weak self] p in
            guard !finished else { return }
            self?.updateTransfer(item, "Downloading \(name) from \(host)… \(Int(p.fraction * 100))%")
        }, { [weak self] outcome in
            finished = true
            self?.endTransfer(item)
            if outcome.cancelled {
                self?.showToast("Download of \(name) cancelled")
                return
            }
            guard outcome.error == nil, let saved = outcome.savedTo else {
                self?.showToast("Could not download \(name): \(outcome.error ?? "nothing was saved")", duration: 6)
                return
            }
            let dest = URL(fileURLWithPath: saved)
            self?.showToast("Downloaded \(dest.lastPathComponent) to \(dir.lastPathComponent)")
            reveal(dest)
        })
        item.cancel = cancel ?? {}
    }

    // MARK: Transfer toast

    private func beginTransfer(_ item: PaneTransfer) {
        transfers.append(item)
        refreshTransferToast()
    }

    private func updateTransfer(_ item: PaneTransfer, _ text: String) {
        item.text = text
        if transfers.first === item { refreshTransferToast() }
    }

    private func endTransfer(_ item: PaneTransfer) {
        transfers.removeAll { $0 === item }
        refreshTransferToast()
    }

    /// The first transfer, and how many more, or no toast once none is left. A message shown
    /// meanwhile (an error, a result) stays its time: the transfer comes back once it is gone
    /// (`removeToast`).
    private func refreshTransferToast() {
        guard let first = transfers.first else { return hideTransferToast() }
        if let shown = toastView, shown !== transferToast?.box {
            transferToast?.label.stringValue = first.text
            return
        }
        let more = transfers.count - 1
        showTransferToast(more > 0 ? "\(first.text) (\(more) more)" : first.text)
    }

    /// The message a toast shows now, other than the transfer toast's.
    var shownMessage: String? {
        guard let shown = toastView, shown !== transferToast?.box else { return nil }
        return shown.subviews.compactMap { ($0 as? NSTextField)?.stringValue }.first
    }

    /// Whether the transfer toast, with its Cancel, is showing, and what it says.
    var shownTransfer: String? {
        guard let t = transferToast, t.box === toastView, t.box.superview === self, t.box.alphaValue > 0
        else { return nil }
        return t.label.stringValue
    }

    /// The transfer toast, made or updated: stays until the transfers end. A transient toast
    /// shown meanwhile must not take it down with its fade.
    private func showTransferToast(_ text: String) {
        NSObject.cancelPreviousPerformRequests(withTarget: self, selector: #selector(fadeToast), object: nil)
        NSObject.cancelPreviousPerformRequests(withTarget: self, selector: #selector(removeToast), object: nil)
        if let t = transferToast, t.box === toastView {
            t.box.alphaValue = 1
            t.label.stringValue = text
            t.label.sizeToFit()
            t.box.frame.size.width = t.label.frame.width + 90
            layoutOverlays()
            return
        }
        toastView?.removeFromSuperview()
        let chrome = SessionManager.shared.config.chrome
        let label = NSTextField(labelWithString: text)
        label.font = NSFont.systemFont(ofSize: 11, weight: .medium)
        label.textColor = chrome.contentPrimary
        label.sizeToFit()
        let cancel = NSButton(title: "Cancel", target: self, action: #selector(cancelShownTransfer(_:)))
        cancel.bezelStyle = .inline
        cancel.controlSize = .small
        cancel.font = NSFont.systemFont(ofSize: 11)
        cancel.sizeToFit()
        let height = max(label.frame.height, cancel.frame.height) + 8
        let box = NSView(frame: NSRect(x: 0, y: 0, width: label.frame.width + 90, height: height))
        box.wantsLayer = true
        box.layer?.backgroundColor = chrome.surfaceRaised.withAlphaComponent(0.92).cgColor
        box.layer?.cornerRadius = ChromeRadius.control
        label.frame.origin = NSPoint(x: 10, y: (height - label.frame.height) / 2)
        label.autoresizingMask = [.maxXMargin]
        cancel.frame.origin = NSPoint(x: box.frame.width - cancel.frame.width - 8,
                                      y: (height - cancel.frame.height) / 2)
        cancel.autoresizingMask = [.minXMargin]
        box.addSubview(label)
        box.addSubview(cancel)
        addSubview(box)
        toastView = box
        transferToast = (box, label)
        layoutOverlays()
    }

    private func hideTransferToast() {
        if let t = transferToast, t.box === toastView {
            toastView?.removeFromSuperview()
            toastView = nil
        }
        transferToast = nil
    }

    /// The toast's Cancel: stops the transfer it shows.
    @objc func cancelShownTransfer(_ sender: Any?) {
        transfers.first?.cancel()
    }

    /// The pasteboard's image as PNG.
    static func pngData(_ pb: NSPasteboard) -> Data? {
        var data = pb.data(forType: .png)
        if data == nil, let tiff = pb.data(forType: .tiff) {
            data = autoreleasepool { Remotes.pngFromTIFF(tiff) }
        }
        return data
    }

    /// Where the pasted or dropped image is now: a temporary PNG here, or, for a remote pane,
    /// a private file on its host written through its daemon (only what the user pastes goes
    /// over).
    private func imagePath(_ pb: NSPasteboard) -> String? {
        guard pane.isRemote else { return Self.saveDroppedImage(pb) }
        guard let png = Self.pngData(pb) else { return nil }
        let written = Core.shared.writeTempFile(host: pane.host, name: "paste.png", data: png)
        if let e = written.error {
            showToast("Could not copy the image to \(pane.host): \(e)", duration: 5)
        }
        return written.path
    }

    private static func saveDroppedImage(_ pb: NSPasteboard) -> String? {
        guard let png = pngData(pb) else { return nil }
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent("thurm-drops", isDirectory: true)
        let file = dir.appendingPathComponent("image-\(UUID().uuidString.prefix(8)).png")
        do {
            try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
            pruneOldFiles(in: dir)
            try png.write(to: file)
        } catch {
            return nil
        }
        return file.path
    }

    /// Dropped images are used by path for a moment, then never again: forget old ones.
    private static func pruneOldFiles(in dir: URL, olderThan age: TimeInterval = 24 * 60 * 60) {
        let fm = FileManager.default
        guard let files = try? fm.contentsOfDirectory(at: dir, includingPropertiesForKeys: [.contentModificationDateKey])
        else { return }
        for file in files {
            if let date = try? file.resourceValues(forKeys: [.contentModificationDateKey]).contentModificationDate,
               Date().timeIntervalSince(date) > age {
                try? fm.removeItem(at: file)
            }
        }
    }

    @objc override func selectAll(_ sender: Any?) {
        Core.shared.send(object: ["Selection": ["pane": pane.number, "op": "SelectAll"]], host: pane.host)
    }

    /// Cmd+K: clear the screen and scrollback, keeping the prompt at the top.
    @objc func clearScreen(_ sender: Any?) {
        Core.shared.send(object: ["ClearScreen": ["pane": pane.number]], host: pane.host)
        needsRender = true
    }

    @objc func clearScrollback(_ sender: Any?) {
        Core.shared.send(object: ["ClearScrollback": ["pane": pane.number]], host: pane.host)
        needsRender = true
    }

    /// Asks the on-device model (`ai.explain`) what happened in the last command, and shows it.
    @objc func explainLastCommand(_ sender: Any?) {
        // Asynchronous, and the connection is resolved here on the main thread (the library
        // keeps it alive for the request even if the host disconnects meanwhile).
        Core.shared.requestAsync(object: ["Explain": ["pane": pane.number]], host: pane.host,
                                 timeout: 120) { [weak self] response in
            guard let self, let window = self.window else { return }
            let resp = response as? [String: Any]
            let alert = NSAlert()
            if let text = jsonString(resp?["Text"]) {
                alert.messageText = "Last Command"
                alert.informativeText = text
            } else {
                alert.alertStyle = .warning
                alert.messageText = "Could Not Explain the Last Command"
                alert.informativeText = jsonString(resp?["error"]) ?? "The session daemon is not connected."
            }
            alert.beginSheetModal(for: window)
        }
    }

    // MARK: Mouse

    override func updateTrackingAreas() {
        super.updateTrackingAreas()
        if let t = trackingArea { removeTrackingArea(t) }
        let t = NSTrackingArea(rect: bounds,
                               options: [.mouseMoved, .mouseEnteredAndExited, .activeInKeyWindow, .inVisibleRect],
                               owner: self, userInfo: nil)
        addTrackingArea(t)
        trackingArea = t
    }

    override func resetCursorRects() {
        // Inset so the dividers' resize cursors (which extend into the panes) win. A pane
        // opening or closing can be thinner than the inset, which leaves no rect (null).
        let rect = bounds.insetBy(dx: 4, dy: 4)
        guard !rect.isNull, !rect.isEmpty else { return }
        addCursorRect(rect, cursor: .iBeam)
    }

    private func cellPosition(_ point: NSPoint) -> CellPosition {
        guard let s = shaper else {
            return CellPosition(col: 0, row: 0, rightHalf: false, x: 0, y: 0, inGrid: false)
        }
        let scale = backingScale
        let x = point.x * scale - CGFloat(padXPixels)
        let y = point.y * scale - CGFloat(padYPixels) - CGFloat(smoothScrollY)
        let fcol = x / CGFloat(s.cellWidth)
        let frow = y / CGFloat(s.cellHeight)
        let gridCols = renderer.snapshot.valid ? renderer.snapshot.cols : cols
        let gridRows = renderer.snapshot.valid ? renderer.snapshot.rows : rows
        let col = min(max(0, gridCols - 1), max(0, Int(floor(fcol))))
        let row = min(max(0, gridRows - 1), max(0, Int(floor(frow))))
        let rightHalf = fcol - floor(fcol) >= 0.5
        return CellPosition(col: col, row: row, rightHalf: rightHalf, x: max(0, Int(x)), y: max(0, Int(y)),
                            inGrid: TerminalView.isInGrid(col: fcol, row: frow, cols: gridCols, rows: gridRows))
    }

    /// Whether a fractional grid position falls on one of the cols × rows cells.
    static func isInGrid(col: CGFloat, row: CGFloat, cols: Int, rows: Int) -> Bool {
        col >= 0 && row >= 0 && col < CGFloat(cols) && row < CGFloat(rows)
    }

    private func mouseMods(_ flags: NSEvent.ModifierFlags) -> UInt8 {
        var m: UInt8 = 0
        if flags.contains(.shift) { m |= KeyMods.shift }
        if flags.contains(.control) { m |= KeyMods.ctrl }
        if flags.contains(.option) { m |= KeyMods.alt }
        if flags.contains(.command) { m |= KeyMods.superKey }
        return m
    }

    private func sendMouse(_ event: NSEvent, kind: UInt8, button: UInt8) {
        if isOffline { return }
        let p = cellPosition(convert(event.locationInWindow, from: nil))
        let clicks = (event.type == .mouseMoved) ? 1 : max(1, event.clickCount)
        Core.shared.mouse(pane, kind: kind, button: button, mods: mouseMods(event.modifierFlags), clicks: clicks,
                          col: p.col, row: p.row, rightHalf: p.rightHalf, x: p.x, y: p.y)
    }

    override func mouseDown(with event: NSEvent) {
        completion.close()
        if window?.firstResponder !== self {
            window?.makeFirstResponder(self)
        }
        let modifiers = event.modifierFlags.intersection([.command, .option, .control, .shift])
        let point = convert(event.locationInWindow, from: nil)
        if modifiers == [.command, .option], let container {
            pressedButton = nil
            container.focus(pane)
            let dragged = container.isFloating(pane)
                ? container.trackCardDrag(pane, from: event, preferEdges: true)
                : container.trackPaneDrag(pane, from: event)
            // A click without a drag previews the file under the pointer.
            if !dragged, let file = fileReference(at: point) {
                quickLook(filePreviewRequest(file))
            }
            return
        }
        if event.modifierFlags.contains(.command) {
            let p = cellPosition(point)
            if let url = linkURL(col: p.col, row: p.row) {
                SessionManager.shared.openLink(url, from: pane, in: window)
                return
            }
        }
        pressedButton = MouseButtonCode.left
        sendMouse(event, kind: MouseKindCode.press, button: MouseButtonCode.left)
    }

    override func mouseDragged(with event: NSEvent) {
        guard pressedButton != nil else { return }
        sendMouse(event, kind: MouseKindCode.move, button: MouseButtonCode.left)
    }

    override func mouseUp(with event: NSEvent) {
        guard pressedButton != nil else { return }
        pressedButton = nil
        sendMouse(event, kind: MouseKindCode.release, button: MouseButtonCode.left)
        if config.copyOnSelect && (snapshotModes & TermMode.mouseAny) == 0 {
            copy(nil)
        }
    }

    override func rightMouseDown(with event: NSEvent) {
        completion.close()
        let reporting = (snapshotModes & TermMode.mouseAny) != 0
        if reporting && !event.modifierFlags.contains(.shift) {
            rightPressReported = true
            sendMouse(event, kind: MouseKindCode.press, button: MouseButtonCode.right)
            return
        }
        if window?.firstResponder !== self {
            window?.makeFirstResponder(self)
        }
        let point = convert(event.locationInWindow, from: nil)
        let p = cellPosition(point)
        let link = p.inGrid ? linkURL(col: p.col, row: p.row) : nil
        NSMenu.popUpContextMenu(contextMenu(link: link, file: fileReference(at: point)), with: event, for: self)
    }

    /// The file path (or `file:` link) shown at `point`, as the context menu's Quick Look finds it.
    func fileReference(at point: NSPoint) -> TerminalFileReference? {
        let p = cellPosition(point)
        guard p.inGrid else { return nil }
        let (text, columns) = renderer.snapshot.rowText(p.row)
        return TerminalFileReference.at(text: text, columns: columns, column: p.col,
                                        link: linkURL(col: p.col, row: p.row))
    }

    override func rightMouseUp(with event: NSEvent) {
        if rightPressReported {
            rightPressReported = false
            sendMouse(event, kind: MouseKindCode.release, button: MouseButtonCode.right)
        }
    }

    override func rightMouseDragged(with event: NSEvent) {
        if rightPressReported {
            sendMouse(event, kind: MouseKindCode.move, button: MouseButtonCode.right)
        }
    }

    private func otherButton(_ event: NSEvent) -> UInt8 {
        switch event.buttonNumber {
        case 2: return MouseButtonCode.middle
        case 3: return MouseButtonCode.back
        case 4: return MouseButtonCode.forward
        default: return MouseButtonCode.middle
        }
    }

    override func otherMouseDown(with event: NSEvent) {
        sendMouse(event, kind: MouseKindCode.press, button: otherButton(event))
    }

    override func otherMouseUp(with event: NSEvent) {
        sendMouse(event, kind: MouseKindCode.release, button: otherButton(event))
    }

    override func otherMouseDragged(with event: NSEvent) {
        sendMouse(event, kind: MouseKindCode.move, button: otherButton(event))
    }

    override func mouseMoved(with event: NSEvent) {
        let point = convert(event.locationInWindow, from: nil)
        lastMouseLocation = point
        if let c = container, c.dividerAt(convert(point, to: c)) != nil {
            // The divider shows its own cursor.
        } else if !event.modifierFlags.contains(.command) {
            NSCursor.iBeam.set()
        }
        updateHover(modifiers: event.modifierFlags)
        if (snapshotModes & TermMode.mouseMotion) != 0 {
            sendMouse(event, kind: MouseKindCode.move, button: MouseButtonCode.none)
        }
    }

    override func mouseExited(with event: NSEvent) {
        lastMouseLocation = nil
        updateHover(modifiers: [])
    }

    override func scrollWheel(with event: NSEvent) {
        guard let s = shaper else { return }
        if event.phase == .began || event.phase == .mayBegin {
            scrollAccumulator = 0
        }
        var delta = event.scrollingDeltaY
        if event.hasPreciseScrollingDeltas {
            // Trackpad: points → lines.
            delta /= max(1, CGFloat(s.cellHeight) / backingScale)
        } else if delta != 0 {
            // Mouse wheel: whole notches.
            delta = delta < 0 ? min(-1, delta.rounded()) : max(1, delta.rounded())
        }
        // Like Alacritty: `scroll_multiplier` lines per line of movement, except for apps that
        // get the wheel as mouse reports.
        let raw = (snapshotModes & TermMode.mouseAny) != 0
        let altScreen = (snapshotModes & TermMode.altScreen) != 0
        if !raw && !altScreen && config.smoothScroll && event.hasPreciseScrollingDeltas && renderer.snapshot.valid {
            let info = renderer.snapshot.info
            if !smoothActive {
                smoothActive = true
                smoothPos = CGFloat(info.display_offset)
                sentOffset = Int(info.display_offset)
            }
            smoothPos = min(CGFloat(info.history_size), max(0, smoothPos + delta * config.scrollMultiplier))
            lastSmoothInput = CACurrentMediaTime()
            needsRender = true
            return
        }
        scrollAccumulator += delta * (raw ? 1 : config.scrollMultiplier)
        let lines = Int(scrollAccumulator.rounded(.towardZero))
        if Perf.enabled { Perf.shared.scrollEvent(pane: pane, lines: lines) }
        guard lines != 0 else { return }
        scrollAccumulator -= CGFloat(lines)
        let p = cellPosition(convert(event.locationInWindow, from: nil))
        let mods = mouseMods(event.modifierFlags)
        if let prev = pendingScroll, prev.mods == mods, (prev.lines > 0) == (lines > 0) {
            pendingScroll = (prev.lines + lines, p.col, p.row, mods)
        } else {
            if let prev = pendingScroll {
                Core.shared.wheel(pane, lines: prev.lines, col: prev.col, row: prev.row, mods: prev.mods)
            }
            pendingScroll = (lines, p.col, p.row, mods)
        }
        wakeLink()
    }

    // MARK: Hyperlinks

    /// Cmd-hover highlighting of OSC 8 links and plain URLs.
    private func updateHover(modifiers: NSEvent.ModifierFlags) {
        var newLink: UInt16 = 0
        var newSpan: (row: Int, start: Int, end: Int)?
        if modifiers.contains(.command), let point = lastMouseLocation, bounds.contains(point) {
            let p = cellPosition(point)
            if let cell = renderer.snapshot.cell(col: p.col, row: p.row), cell.link != 0 {
                newLink = cell.link
            } else if let found = plainURL(col: p.col, row: p.row) {
                newSpan = (row: p.row, start: found.start, end: found.end)
            }
        }
        let spanChanged: Bool
        switch (hoverSpan, newSpan) {
        case (nil, nil): spanChanged = false
        case let (a?, b?): spanChanged = a.row != b.row || a.start != b.start || a.end != b.end
        default: spanChanged = true
        }
        if newLink != hoverLink || spanChanged {
            hoverLink = newLink
            hoverSpan = newSpan
            needsRender = true
            if newLink != 0 || newSpan != nil {
                NSCursor.pointingHand.set()
            } else if lastMouseLocation != nil {
                NSCursor.iBeam.set()
            }
        }
    }

    private func linkURL(col: Int, row: Int) -> URL? {
        let snap = renderer.snapshot
        if let cell = snap.cell(col: col, row: row), cell.link != 0 {
            let index = Int(cell.link) - 1
            if index >= 0, index < snap.links.count, let url = URL(string: snap.links[index]) {
                return url
            }
        }
        return plainURL(col: col, row: row)?.url
    }

    /// A URL written in the row text under (col, row).
    private func plainURL(col: Int, row: Int) -> (url: URL, start: Int, end: Int)? {
        guard let regex = TerminalView.urlRegex else { return nil }
        let (text, map) = renderer.snapshot.rowText(row)
        guard !text.isEmpty, !map.isEmpty else { return nil }
        let ns = text as NSString
        let trailing = Set(".,;:!?)]}'\"".utf16)
        for match in regex.matches(in: text, options: [], range: NSRange(location: 0, length: ns.length)) {
            var range = match.range
            while range.length > 0 && trailing.contains(ns.character(at: range.location + range.length - 1)) {
                range.length -= 1
            }
            guard range.length > 0, range.location + range.length <= map.count else { continue }
            let startCol = map[range.location]
            let endCol = map[range.location + range.length - 1]
            guard col >= startCol && col <= endCol else { continue }
            if let url = URL(string: ns.substring(with: range)) {
                return (url, startCol, endCol)
            }
        }
        return nil
    }

    // MARK: Context menu

    func contextMenu(link: URL?, file: TerminalFileReference? = nil) -> NSMenu {
        let menu = NSMenu(title: "Terminal")
        if let file {
            let item = menu.addItem(withTitle: "Quick Look", action: #selector(quickLookFile(_:)),
                                    keyEquivalent: "")
            item.target = self
            item.representedObject = filePreviewRequest(file)
            menu.addItem(NSMenuItem.separator())
        }
        if let link {
            let openItem = menu.addItem(withTitle: "Open Link", action: #selector(openLinkFromMenu(_:)),
                                        keyEquivalent: "")
            openItem.target = self
            openItem.representedObject = link
            let copyLinkItem = menu.addItem(withTitle: "Copy Link", action: #selector(copyLinkFromMenu(_:)),
                                            keyEquivalent: "")
            copyLinkItem.target = self
            copyLinkItem.representedObject = link
            menu.addItem(NSMenuItem.separator())
        }
        let copyItem = menu.addItem(withTitle: "Copy", action: #selector(copy(_:)), keyEquivalent: "")
        copyItem.target = self
        let pasteItem = menu.addItem(withTitle: "Paste", action: #selector(paste(_:)), keyEquivalent: "")
        pasteItem.target = self
        if hostTakesFiles, Self.hasCopiedFiles(NSPasteboard.general) {
            let sendItem = menu.addItem(withTitle: "Send Copied Files to \(pane.host)…",
                                        action: #selector(sendCopiedFiles(_:)), keyEquivalent: "")
            sendItem.target = self
        }
        let pathItem = menu.addItem(withTitle: "Insert Path…", action: #selector(insertPath(_:)), keyEquivalent: "")
        pathItem.target = self
        menu.addItem(NSMenuItem.separator())
        menu.addItem(withTitle: "Split Right", action: #selector(TerminalWindowController.splitRight(_:)),
                     keyEquivalent: "")
        menu.addItem(withTitle: "Split Down", action: #selector(TerminalWindowController.splitDown(_:)),
                     keyEquivalent: "")
        let copyIDItem = menu.addItem(withTitle: "Copy Pane ID", action: #selector(copyPaneID(_:)), keyEquivalent: "")
        copyIDItem.target = self
        menu.addItem(NSMenuItem.separator())
        let clearItem = menu.addItem(withTitle: "Clear", action: #selector(clearScreen(_:)), keyEquivalent: "")
        clearItem.target = self
        return menu
    }

    private func filePreviewRequest(_ file: TerminalFileReference) -> FilePreviewRequest {
        FilePreviewRequest(reference: file, cwd: SessionManager.shared.panes[pane]?.cwd, isRemote: pane.isRemote)
    }

    @objc private func quickLookFile(_ sender: NSMenuItem) {
        guard let request = sender.representedObject as? FilePreviewRequest else { return }
        quickLook(request)
    }

    /// Takes the file Quick Look would open in place of the panel (tests).
    var openPreview: ((URL) -> Void)?

    private func quickLook(_ request: FilePreviewRequest) {
        if request.isRemote, Core.shared.canTransfer(pane.host) {
            return previewRemote(request.reference, cwd: request.cwd)
        }
        do {
            let url = try request.reference.localFile(cwd: request.cwd, isRemote: request.isRemote)
            present(url)
        } catch {
            showToast(error.localizedDescription, duration: 6)
        }
    }

    /// Fetches a file of this remote pane's host (or finds it cached) and previews it.
    /// With progress and Cancel in the pane's transfer toast until it is shown or fails.
    func previewRemote(_ reference: TerminalFileReference, cwd: String?) {
        let host = pane.host
        let name: String
        switch reference {
        case .path(let path): name = (path as NSString).lastPathComponent
        case .fileURL(let url): name = url.lastPathComponent
        }
        let item = PaneTransfer(text: "Fetching \(name) from \(host)…")
        beginTransfer(item)
        var finished = false
        let cancel = previewCache.fetch(reference, pane: pane, cwd: cwd, progress: { [weak self] p in
            guard !finished else { return }
            self?.updateTransfer(item, "Fetching \(name) from \(host)… \(Int(p.fraction * 100))%")
        }) { [weak self] result in
            finished = true
            guard let self else { return }
            self.endTransfer(item)
            switch result {
            case .success(let url):
                self.present(url)
            case .failure(let error as RemoteFileError) where error == .cancelled:
                self.showToast("Preview of \(name) cancelled")
            case .failure(let error):
                self.showToast(error.localizedDescription, duration: 6)
            }
        }
        item.cancel = cancel
    }

    /// Shows `url`, a file on this Mac, in Quick Look.
    private func present(_ url: URL) {
        if let openPreview { return openPreview(url) }
        guard let window, let panel = QLPreviewPanel.shared() else { return }
        window.makeKeyAndOrderFront(nil)
        window.makeFirstResponder(self)
        previewURL = url
        panel.makeKeyAndOrderFront(nil)
        panel.updateController()
        guard panel.currentController as AnyObject? === self else {
            previewURL = nil
            if panel.currentController == nil { panel.orderOut(nil) }
            showToast("Quick Look could not open the preview.", duration: 5)
            return
        }
        panel.reloadData()
    }

    override func acceptsPreviewPanelControl(_ panel: QLPreviewPanel!) -> Bool {
        previewURL != nil && window != nil
    }

    override func beginPreviewPanelControl(_ panel: QLPreviewPanel!) {
        previewPanel = panel
        panel.dataSource = self
    }

    override func endPreviewPanelControl(_ panel: QLPreviewPanel!) {
        panel.dataSource = nil
        previewPanel = nil
        previewURL = nil
    }

    @objc private func openLinkFromMenu(_ sender: NSMenuItem) {
        guard let url = sender.representedObject as? URL else { return }
        SessionManager.shared.openLink(url, from: pane, in: window)
    }

    @objc private func copyLinkFromMenu(_ sender: NSMenuItem) {
        guard let url = sender.representedObject as? URL else { return }
        NSPasteboard.general.clearContents()
        NSPasteboard.general.setString(url.absoluteString, forType: .string)
    }

    @objc private func copyPaneID(_ sender: Any?) {
        NSPasteboard.general.clearContents()
        NSPasteboard.general.setString(pane.copyText, forType: .string)
    }
}

extension TerminalView: QLPreviewPanelDataSource {
    func numberOfPreviewItems(in panel: QLPreviewPanel!) -> Int {
        previewURL == nil ? 0 : 1
    }

    func previewPanel(_ panel: QLPreviewPanel!, previewItemAt index: Int) -> QLPreviewItem! {
        guard index == 0 else { return nil }
        return previewURL as NSURL?
    }
}

/// A transfer a pane's toast shows: what it says, and what Cancel does.
final class PaneTransfer {
    var text: String
    var cancel: () -> Void = {}

    init(text: String) {
        self.text = text
    }
}

/// Keep the directory from the time the context menu opened.
struct FilePreviewRequest {
    let reference: TerminalFileReference
    let cwd: String?
    let isRemote: Bool
}

/// "Disconnected — reconnecting…" over a remote pane whose host is not connected; the pane's
/// last frame shows through.
private final class OfflineOverlay: NSView {
    private let label = NSTextField(wrappingLabelWithString: "")
    private let box = NSView()

    var message: String = "" {
        didSet {
            label.stringValue = message
            needsLayout = true
        }
    }

    init() {
        super.init(frame: .zero)
        wantsLayer = true
        layer?.backgroundColor = NSColor(white: 0, alpha: 0.35).cgColor
        box.wantsLayer = true
        box.layer?.backgroundColor = NSColor(white: 0.1, alpha: 0.85).cgColor
        box.layer?.cornerRadius = 9
        label.font = .systemFont(ofSize: 12, weight: .medium)
        label.textColor = .white
        label.alignment = .center
        label.maximumNumberOfLines = 4
        box.addSubview(label)
        addSubview(box)
    }

    required init?(coder: NSCoder) {
        fatalError("init(coder:) is not supported")
    }

    override var isFlipped: Bool { true }

    override func layout() {
        super.layout()
        let maxWidth = min(420, bounds.width - 32)
        label.preferredMaxLayoutWidth = maxWidth - 24
        let size = label.fittingSize
        let w = min(maxWidth, size.width + 24)
        let h = size.height + 16
        box.frame = NSRect(x: (bounds.width - w) / 2, y: (bounds.height - h) / 2, width: w, height: h)
        label.frame = NSRect(x: 12, y: 8, width: w - 24, height: size.height)
    }

    // Swallows clicks (input is blocked), lets the view below keep the cursor.
    override func mouseDown(with event: NSEvent) {}
    override func rightMouseDown(with event: NSEvent) {}
    override func scrollWheel(with event: NSEvent) {}
}

/// Thin bar at the top of a pane: filled to the reported percentage, or dimmed full width while
/// the program is busy without one. The sidebar's tab rows show one too, on a track.
final class ProgressBarView: NSView {
    static let height: CGFloat = 2

    private let fill = CALayer()

    var report: ProgressReport? {
        didSet { if report != oldValue { update() } }
    }

    /// The unfilled part, rounded at the ends (none: clear and square, as on the pane).
    var track: NSColor? {
        didSet { if track != oldValue { update() } }
    }

    override init(frame: NSRect) {
        super.init(frame: frame)
        wantsLayer = true
        layer?.masksToBounds = true
        fill.anchorPoint = .zero
        layer?.addSublayer(fill)
    }

    required init?(coder: NSCoder) {
        fatalError("init(coder:) is not supported")
    }

    override var isFlipped: Bool { true }

    // Never takes clicks from the terminal underneath.
    override func hitTest(_ point: NSPoint) -> NSView? { nil }

    override func layout() {
        super.layout()
        update()
    }

    override func viewDidChangeEffectiveAppearance() {
        super.viewDidChangeEffectiveAppearance()
        update()
    }

    private func update() {
        guard let report else { return }
        let color: NSColor
        switch report.state {
        case .normal, .indeterminate: color = .controlAccentColor
        case .error: color = .systemRed
        case .paused: color = .systemYellow
        }
        let width = bounds.width
        CATransaction.begin()
        CATransaction.setDisableActions(true)
        effectiveAppearance.performAsCurrentDrawingAppearance {
            fill.backgroundColor = color.cgColor
            layer?.backgroundColor = track?.cgColor
        }
        layer?.cornerRadius = track == nil ? 0 : bounds.height / 2
        // Indeterminate is a still, dimmed full bar: a sliding segment makes WindowServer
        // recomposite the window at the display's rate for as long as the program is busy.
        let fraction = report.state == .indeterminate ? 1 : CGFloat(report.percent ?? 100) / 100
        fill.opacity = report.state == .indeterminate ? 0.4 : 1
        fill.frame = CGRect(x: 0, y: 0, width: width * fraction, height: bounds.height)
        CATransaction.commit()
    }
}

extension TerminalView: NSMenuItemValidation {
    func validateMenuItem(_ menuItem: NSMenuItem) -> Bool {
        if menuItem.action == #selector(explainLastCommand(_:)) {
            return SessionManager.shared.config.aiExplain
        }
        return true
    }
}
