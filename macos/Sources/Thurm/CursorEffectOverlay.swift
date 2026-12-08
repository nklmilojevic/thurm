import AppKit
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

    func startAnimating() {
        guard let window,
              window.occlusionState.contains(.visible),
              !router.isReduceMotion,
              router.hasActivePipeline else {
            stopAndHide()
            return
        }
        updateScaleAndDrawableSize()
        isHidden = false
        if frameLink != nil && frameLink?.isPaused == false {
            // Display link is already running; avoid redundant synchronous draws.
            return
        }
        let proxy = displayLinkTarget ?? CursorOverlayDisplayLinkTarget(owner: self)
        displayLinkTarget = proxy
        frameLink?.invalidate()
        let link = displayLink(target: proxy, selector: #selector(CursorOverlayDisplayLinkTarget.tick(_:)))
        link.add(to: .main, forMode: .common)
        frameLink = link
        updateFrameRate()
        _ = drawFrame(at: CACurrentMediaTime())
    }

    func stopAndHide() {
        frameLink?.invalidate()
        frameLink = nil
        displayLinkTarget = nil
        if lastDrawnActive, window != nil, let layer = metalLayer {
            clearLayer(layer)
        }
        lastDrawnActive = false
        isHidden = true
    }

    fileprivate func handleDisplayTick(_ link: CADisplayLink) {
        let now = CACurrentMediaTime()
        if !drawFrame(at: now) {
            stopAndHide()
        }
    }

    @discardableResult
    func drawFrame(at now: CFTimeInterval, layer overrideLayer: CAMetalLayer? = nil) -> Bool {
        guard let ctx = MetalContext.shared,
              let layer = overrideLayer ?? metalLayer,
              let pipeline = router.currentPipeline(),
              router.isActive(at: now) else {
            return false
        }
        let dw = Int(layer.drawableSize.width)
        let dh = Int(layer.drawableSize.height)
        guard dw > 0, dh > 0 else { return false }

        guard let drawable = layer.nextDrawable() else {
            return router.isActive(at: now)
        }
        let texW = drawable.texture.width
        let texH = drawable.texture.height
        guard texW > 0, texH > 0 else { return false }

        let cfg = SessionManager.shared.config
        guard var uniforms = router.uniforms(at: now,
                                             viewportSize: SIMD2<Float>(Float(texW), Float(texH)),
                                             displayP3: cfg.displayP3) else {
            return false
        }

        let pass = MTLRenderPassDescriptor()
        pass.colorAttachments[0].texture = drawable.texture
        pass.colorAttachments[0].loadAction = .clear
        pass.colorAttachments[0].storeAction = .store
        pass.colorAttachments[0].clearColor = MTLClearColor(red: 0, green: 0, blue: 0, alpha: 0)

        guard let commands = ctx.queue.makeCommandBuffer(),
              let encoder = commands.makeRenderCommandEncoder(descriptor: pass) else {
            return false
        }
        encoder.setRenderPipelineState(pipeline)
        encoder.setViewport(MTLViewport(originX: 0, originY: 0,
                                        width: Double(texW), height: Double(texH),
                                        znear: 0, zfar: 1))
        encoder.setScissorRect(MTLScissorRect(x: 0, y: 0, width: texW, height: texH))
        encoder.setFragmentBytes(&uniforms, length: MemoryLayout<CursorShaderUniforms>.stride, index: 0)
        encoder.drawPrimitives(type: .triangleStrip, vertexStart: 0, vertexCount: 4)
        encoder.endEncoding()
        if layer.presentsWithTransaction {
            ctx.commit(commands, countsAsFrame: false)
            commands.waitUntilScheduled()
            drawable.present()
        } else {
            commands.present(drawable)
            ctx.commit(commands, countsAsFrame: false)
        }
        lastDrawnActive = true
        return true
    }

    private func clearLayer(_ layer: CAMetalLayer) {
        guard window != nil,
              let ctx = MetalContext.shared,
              layer.drawableSize.width > 0,
              layer.drawableSize.height > 0,
              let drawable = layer.nextDrawable() else { return }
        let pass = MTLRenderPassDescriptor()
        pass.colorAttachments[0].texture = drawable.texture
        pass.colorAttachments[0].loadAction = .clear
        pass.colorAttachments[0].storeAction = .store
        pass.colorAttachments[0].clearColor = MTLClearColor(red: 0, green: 0, blue: 0, alpha: 0)
        if let commands = ctx.queue.makeCommandBuffer(),
           let encoder = commands.makeRenderCommandEncoder(descriptor: pass) {
            encoder.endEncoding()
            if layer.presentsWithTransaction {
                ctx.commit(commands, countsAsFrame: false)
                commands.waitUntilScheduled()
                drawable.present()
            } else {
                commands.present(drawable)
                ctx.commit(commands, countsAsFrame: false)
            }
        }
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
                      gridPosition: CursorGridPosition? = nil,
                      cellSize: CGSize? = nil) {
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
        let pixelCellSize = cellSize.map {
            SIMD2<Float>(Float($0.width) * scale, Float($0.height) * scale)
        }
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
                                            cellSize: pixelCellSize,
                                            minHorizontalDistance: minHorizontalDistance)
        if started && startOverlayAnimation {
            overlay.startAnimating()
        }
    }

    func isActive(at now: CFTimeInterval) -> Bool {
        timeline.isActive(at: now)
    }

    func uniforms(at now: CFTimeInterval, viewportSize: SIMD2<Float>, displayP3: Bool) -> CursorShaderUniforms? {
        timeline.uniforms(at: now, viewportSize: viewportSize, displayP3: displayP3)
    }
}
