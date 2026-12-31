import AppKit
import CThurm
import Metal
import QuartzCore

@MainActor
private final class CursorOverlayDisplayLinkTarget: NSObject {
    weak var owner: CursorEffectOverlayView?

    init(owner: CursorEffectOverlayView) {
        self.owner = owner
    }

    @objc func tick(_ link: CADisplayLink) {
        owner?.handleDisplayTick(link)
    }
}

/// Window-wide transparent Metal overlay that renders Shadertoy cursor trail effects
/// within a pane and across split panes, clipped to the tab's pane content area.
@MainActor
final class CursorEffectOverlayView: NSView {
    private let router: CursorEffectRouter
    private nonisolated(unsafe) var frameLink: CADisplayLink?
    private var displayLinkTarget: CursorOverlayDisplayLinkTarget?
    private var lastDrawnActive = false
    private let ring = RustFrameRing()

    init(router: CursorEffectRouter) {
        self.router = router
        super.init(frame: .zero)
        wantsLayer = true
        isHidden = true
        clipsToBounds = true
    }

    required init?(coder: NSCoder) {
        fatalError("init(coder:) is not supported")
    }

    deinit {
        frameLink?.invalidate()
        NotificationCenter.default.removeObserver(self)
    }

    override var isFlipped: Bool { true }
    override var isOpaque: Bool { false }

    override func hitTest(_ point: NSPoint) -> NSView? {
        nil
    }

    override func makeBackingLayer() -> CALayer {
        let layer = CAMetalLayer()
        layer.device = MetalContext.shared?.device
        layer.pixelFormat = .bgra8Unorm
        layer.framebufferOnly = true
        layer.displaySyncEnabled = true
        layer.presentsWithTransaction = false
        layer.isOpaque = false
        layer.backgroundColor = nil
        layer.contentsScale = NSScreen.main?.backingScaleFactor ?? 2
        layer.needsDisplayOnBoundsChange = false
        return layer
    }

    private var metalLayer: CAMetalLayer? { layer as? CAMetalLayer }

    var hasActiveDisplayLinkForTesting: Bool {
        frameLink != nil && frameLink?.isPaused == false
    }

    private func removeObservers() {
        let nc = NotificationCenter.default
        nc.removeObserver(self, name: NSWindow.didMiniaturizeNotification, object: nil)
        nc.removeObserver(self, name: NSWindow.didChangeOcclusionStateNotification, object: nil)
        nc.removeObserver(self, name: NSWindow.didResignKeyNotification, object: nil)
        nc.removeObserver(self, name: NSWindow.didChangeScreenNotification, object: nil)
        nc.removeObserver(self, name: NSApplication.didHideNotification, object: nil)
    }

    private func installObservers(for window: NSWindow) {
        removeObservers()
        let nc = NotificationCenter.default
        nc.addObserver(self, selector: #selector(windowDidMiniaturize(_:)),
                       name: NSWindow.didMiniaturizeNotification, object: window)
        nc.addObserver(self, selector: #selector(windowDidChangeOcclusion(_:)),
                       name: NSWindow.didChangeOcclusionStateNotification, object: window)
        nc.addObserver(self, selector: #selector(windowDidResignKey(_:)),
                       name: NSWindow.didResignKeyNotification, object: window)
        nc.addObserver(self, selector: #selector(windowDidChangeScreen(_:)),
                       name: NSWindow.didChangeScreenNotification, object: window)
        nc.addObserver(self, selector: #selector(appDidHide(_:)),
                       name: NSApplication.didHideNotification, object: NSApp)
    }

    override func viewWillMove(toWindow newWindow: NSWindow?) {
        if newWindow !== window {
            stopAndHide()
            removeObservers()
        }
        super.viewWillMove(toWindow: newWindow)
    }

    override func viewDidMoveToWindow() {
        super.viewDidMoveToWindow()
        guard let window else {
            stopAndHide()
            removeObservers()
            return
        }
        installObservers(for: window)
        updateScaleAndDrawableSize()
    }

    override func viewDidChangeBackingProperties() {
        super.viewDidChangeBackingProperties()
        updateScaleAndDrawableSize()
    }

    override func setFrameSize(_ newSize: NSSize) {
        super.setFrameSize(newSize)
        updateScaleAndDrawableSize()
    }

    @objc private func windowDidMiniaturize(_ note: Notification) {
        stopAndHide()
    }

    @objc private func windowDidChangeOcclusion(_ note: Notification) {
        if window?.occlusionState.contains(.visible) != true {
            stopAndHide()
        }
    }

    @objc private func windowDidResignKey(_ note: Notification) {
        stopAndHide()
    }

    @objc private func windowDidChangeScreen(_ note: Notification) {
        updateFrameRate()
        updateScaleAndDrawableSize()
    }

    @objc private func appDidHide(_ note: Notification) {
        stopAndHide()
    }

    private func updateFrameRate() {
        guard let link = frameLink else { return }
        let maxFPS = Float(window?.screen?.maximumFramesPerSecond ?? 60)
        link.preferredFrameRateRange = CAFrameRateRange(minimum: min(10, maxFPS),
                                                        maximum: maxFPS,
                                                        preferred: maxFPS)
    }

    func updateScaleAndDrawableSize() {
        guard let layer = metalLayer else { return }
        let scale = window?.backingScaleFactor ?? NSScreen.main?.backingScaleFactor ?? 2
        if layer.contentsScale != scale {
            layer.contentsScale = scale
        }
        let w = max(1, Int((bounds.width * scale).rounded()))
        let h = max(1, Int((bounds.height * scale).rounded()))
        let target = CGSize(width: w, height: h)
        if layer.drawableSize != target {
            layer.drawableSize = target
        }
        let cfg = SessionManager.shared.config
        let space = cfg.displayP3 ? CGColorSpace.displayP3 : CGColorSpace.sRGB
        if layer.colorspace?.name != space {
            layer.colorspace = CGColorSpace(name: space)
        }
    }

    func startAnimating(at now: CFTimeInterval) {
        guard let window,
              window.occlusionState.contains(.visible),
              !router.isReduceMotion,
              router.hasActivePipeline else {
            stopAndHide()
            return
        }
        updateScaleAndDrawableSize()
        if frameLink != nil && frameLink?.isPaused == false {
            // Display link is already running; avoid redundant synchronous draws.
            return
        }
        let proxy = displayLinkTarget ?? CursorOverlayDisplayLinkTarget(owner: self)
        displayLinkTarget = proxy
        frameLink?.invalidate()
        // A hidden view gets no ticks. Keep retrying from the window until a
        // new frame can replace the previous trail, even if clearing failed.
        let link = window.displayLink(target: proxy, selector: #selector(CursorOverlayDisplayLinkTarget.tick(_:)))
        link.add(to: .main, forMode: .common)
        frameLink = link
        updateFrameRate()
        _ = drawFrame(at: now)
    }

    func stopAndHide() {
        frameLink?.invalidate()
        frameLink = nil
        displayLinkTarget = nil
        isHidden = true
        if lastDrawnActive, window != nil, let layer = metalLayer {
            _ = submit(on: layer, trail: nil)
        }
        lastDrawnActive = false
    }

    fileprivate func handleDisplayTick(_ link: CADisplayLink) {
        let now = CACurrentMediaTime()
        if !drawFrame(at: now) {
            stopAndHide()
        }
    }

    @discardableResult
    func drawFrame(at now: CFTimeInterval, layer overrideLayer: CAMetalLayer? = nil) -> Bool {
        guard let layer = overrideLayer ?? metalLayer,
              let pipeline = router.currentPipeline(),
              router.isActive(at: now),
              layer.drawableSize.width > 0, layer.drawableSize.height > 0 else {
            return false
        }
        if submit(on: layer, trail: (pipeline, now)) {
            lastDrawnActive = true
            if isHidden, frameLink != nil { isHidden = false }
        }
        return true
    }

    private func submit(on layer: CAMetalLayer,
                        trail: (pipeline: MTLRenderPipelineState, time: CFTimeInterval)?) -> Bool {
        guard let ctx = MetalContext.shared,
              layer.drawableSize.width > 0, layer.drawableSize.height > 0,
              ring.begin(on: layer, context: ctx) else { return false }
        var submitted = false
        defer { if !submitted { ring.finish(nil) } }
        guard let drawable = layer.nextDrawable(),
              let commands = ctx.queue.makeCommandBuffer() else { return false }
        let texture = drawable.texture
        if let trail {
            let size = SIMD2<Float>(Float(texture.width), Float(texture.height))
            guard var uniforms = router.uniforms(at: trail.time, viewportSize: size,
                                                 displayP3: SessionManager.shared.config.displayP3),
                  thurm_encode_cursor_overlay(commands, texture, trail.pipeline, &uniforms) else {
                return false
            }
        } else {
            guard thurm_encode_cursor_overlay(commands, texture, nil, nil) else { return false }
        }
        ring.finish(commands)
        submitted = true
        ctx.presentAndCommit(commands, drawable: drawable, layer: layer, countsAsFrame: false)
        return true
    }
}

/// Coordinates cursor trail shader state, config resolution, and cross-pane routing for one window.
@MainActor
final class CursorEffectRouter {
    private var timeline = CursorEffectTimeline()
    private let pipelineCache: CursorShaderPipelineCache?
    private var resolvedSource: CursorShaderSource = .none
    private var cachedPipeline: MTLRenderPipelineState?
    private var minHorizontalDistance: Int = CursorEffectTimeline.defaultMinHorizontalDistance
    private var configRequestGeneration: UInt64 = 0
    private nonisolated(unsafe) var reduceMotionObserver: NSObjectProtocol?
    weak var overlayView: CursorEffectOverlayView?
    var onPipelineAvailabilityChanged: (() -> Void)?
    var reduceMotionOverride: (() -> Bool)?

    init(pipelineCache: CursorShaderPipelineCache? = CursorShaderPipelineCache.shared,
         observeAccessibility: Bool = true) {
        self.pipelineCache = pipelineCache
        if observeAccessibility {
            reduceMotionObserver = NSWorkspace.shared.notificationCenter.addObserver(
                forName: NSWorkspace.accessibilityDisplayOptionsDidChangeNotification,
                object: nil,
                queue: .main
            ) { [weak self] _ in
                MainActor.assumeIsolated {
                    self?.applyConfig(SessionManager.shared.config)
                }
            }
        }
    }

    deinit {
        if let reduceMotionObserver {
            NSWorkspace.shared.notificationCenter.removeObserver(reduceMotionObserver)
        }
    }

    var isReduceMotion: Bool {
        reduceMotionOverride?() ?? Motion.reduced
    }

    var hasActivePipeline: Bool { cachedPipeline != nil }

    func currentPipeline() -> MTLRenderPipelineState? {
        cachedPipeline
    }

    func applyConfig(_ config: AppConfig) {
        configRequestGeneration &+= 1
        let requestGen = configRequestGeneration
        minHorizontalDistance = max(0, config.cursorShaderMinDistance)
        let next = CursorShaderSource.resolve(preset: config.cursorShader,
                                              customPath: config.cursorShaderCustomPath)
        resolvedSource = next
        if isReduceMotion || next == .none {
            let changed = cachedPipeline != nil
            cachedPipeline = nil
            timeline.reset()
            overlayView?.stopAndHide()
            if changed { onPipelineAvailabilityChanged?() }
            return
        }

        guard let cache = pipelineCache else {
            let changed = cachedPipeline != nil
            cachedPipeline = nil
            timeline.reset()
            overlayView?.stopAndHide()
            if changed { onPipelineAvailabilityChanged?() }
            return
        }

        let fast = cache.cachedPipeline(for: next)
        if fast.hit {
            let wasActive = cachedPipeline != nil
            cachedPipeline = fast.pipeline
            if cachedPipeline == nil {
                if case .custom(let path) = next {
                    tlog("custom cursor shader failed to load or compile (\(path)); falling back to none")
                }
                timeline.reset()
                overlayView?.stopAndHide()
            }
            if wasActive != (cachedPipeline != nil) {
                onPipelineAvailabilityChanged?()
            }
            return
        }

        cache.loadPipelineAsync(for: next) { [weak self] built in
            Task { @MainActor [weak self] in
                guard let self, self.configRequestGeneration == requestGen else { return }
                guard !self.isReduceMotion else {
                    let wasActive = self.cachedPipeline != nil
                    self.cachedPipeline = nil
                    self.timeline.reset()
                    self.overlayView?.stopAndHide()
                    if wasActive { self.onPipelineAvailabilityChanged?() }
                    return
                }
                let wasActive = self.cachedPipeline != nil
                self.cachedPipeline = built
                if built == nil {
                    if case .custom(let path) = next {
                        tlog("custom cursor shader failed to load or compile (\(path)); falling back to none")
                    }
                    self.timeline.reset()
                    self.overlayView?.stopAndHide()
                }
                if wasActive != (built != nil) {
                    self.onPipelineAvailabilityChanged?()
                }
            }
        }
    }

    func resetForTabSwitch() {
        timeline.reset()
        overlayView?.stopAndHide()
    }

    func reportCursor(from view: TerminalView,
                      pane: PaneKey,
                      tab: TabItem?,
                      localRect: CGRect,
                      color: SIMD4<Float>,
                      now: CFTimeInterval = CACurrentMediaTime(),
                      startOverlayAnimation: Bool = true,
                      gridPosition: CursorGridPosition) {
        guard !isReduceMotion, cachedPipeline != nil, let overlay = overlayView else {
            return
        }
        guard !view.isHiddenOrHasHiddenAncestor,
              view.window != nil,
              view.window === overlay.window else {
            return
        }
        let overlayRect = overlay.convert(localRect, from: view)
        let scale = Float(overlay.window?.backingScaleFactor ?? view.backingScale)
        let pixelRect = SIMD4<Float>(Float(overlayRect.origin.x) * scale,
                                     Float(overlayRect.origin.y) * scale,
                                     Float(overlayRect.width) * scale,
                                     Float(overlayRect.height) * scale)
        let cfg = SessionManager.shared.config
        let duration = isReduceMotion
            ? 0
            : CursorEffectTimeline.defaultDuration * cfg.animationSpeed.scale
        let tabID = tab.map(ObjectIdentifier.init)
        let started = timeline.recordCursor(pane: pane,
                                            tabID: tabID,
                                            rect: pixelRect,
                                            color: color,
                                            now: now,
                                            duration: duration,
                                            gridPosition: gridPosition,
                                            minHorizontalDistance: minHorizontalDistance)
        if started && startOverlayAnimation {
            overlay.startAnimating(at: now)
        }
    }

    func isActive(at now: CFTimeInterval) -> Bool {
        timeline.isActive(at: now)
    }

    func uniforms(at now: CFTimeInterval, viewportSize: SIMD2<Float>, displayP3: Bool) -> CursorShaderUniforms? {
        timeline.uniforms(at: now, viewportSize: viewportSize, displayP3: displayP3)
    }
}
