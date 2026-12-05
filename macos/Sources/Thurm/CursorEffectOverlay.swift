import AppKit
import Metal
import QuartzCore

/// Window-wide transparent Metal overlay that renders Shadertoy cursor trail effects
/// within a pane and across split panes, clipped to the tab's pane content area.
@MainActor
final class CursorEffectOverlayView: NSView {
    private let router: CursorEffectRouter
    private nonisolated(unsafe) var frameLink: CADisplayLink?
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

    override func viewDidMoveToWindow() {
        super.viewDidMoveToWindow()
        frameLink?.invalidate()
        frameLink = nil
        guard let window else {
            stopAndHide()
            return
        }
        updateScaleAndDrawableSize()
        let link = displayLink(target: self, selector: #selector(displayTick(_:)))
        link.add(to: .main, forMode: .common)
        link.isPaused = true
        let maxFPS = Float(window.screen?.maximumFramesPerSecond ?? 60)
        link.preferredFrameRateRange = CAFrameRateRange(minimum: min(10, maxFPS),
                                                        maximum: maxFPS,
                                                        preferred: maxFPS)
        frameLink = link
    }

    override func viewDidChangeBackingProperties() {
        super.viewDidChangeBackingProperties()
        updateScaleAndDrawableSize()
    }

    override func setFrameSize(_ newSize: NSSize) {
        super.setFrameSize(newSize)
        updateScaleAndDrawableSize()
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
        guard window != nil, !Motion.reduced, router.hasActivePipeline else {
            stopAndHide()
            return
        }
        updateScaleAndDrawableSize()
        isHidden = false
        frameLink?.isPaused = false
        _ = drawFrame(at: CACurrentMediaTime())
    }

    func stopAndHide() {
        frameLink?.isPaused = true
        if lastDrawnActive, let layer = metalLayer {
            clearLayer(layer)
        }
        lastDrawnActive = false
        isHidden = true
    }

    @objc private func displayTick(_ link: CADisplayLink) {
        let now = CACurrentMediaTime()
        if !drawFrame(at: now) {
            stopAndHide()
        }
    }

    @discardableResult
    func drawFrame(at now: CFTimeInterval, layer overrideLayer: CAMetalLayer? = nil) -> Bool {
        guard let ctx = MetalContext.shared,
              let layer = overrideLayer ?? metalLayer,
              let pipeline = router.currentPipeline() else {
            return false
        }
        let dw = Int(layer.drawableSize.width)
        let dh = Int(layer.drawableSize.height)
        guard dw > 0, dh > 0 else { return false }

        let cfg = SessionManager.shared.config
        guard var uniforms = router.uniforms(at: now,
                                             viewportSize: SIMD2<Float>(Float(dw), Float(dh)),
                                             displayP3: cfg.displayP3) else {
            return false
        }
        guard let drawable = layer.nextDrawable() else {
            return router.isActive(at: now)
        }
        let texW = drawable.texture.width
        let texH = drawable.texture.height
        guard texW > 0, texH > 0 else { return false }
        uniforms.iResolution = SIMD3<Float>(Float(texW), Float(texH), 1.0)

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
        guard let ctx = MetalContext.shared,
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
    private var pipelineCache: CursorShaderPipelineCache?
    private var resolvedSource: CursorShaderSource = .none
    private var cachedPipeline: MTLRenderPipelineState?
    weak var overlayView: CursorEffectOverlayView?

    init() {
        if let device = MetalContext.shared?.device {
            pipelineCache = CursorShaderPipelineCache(device: device)
        }
    }

    var hasActivePipeline: Bool { cachedPipeline != nil }

    func currentPipeline() -> MTLRenderPipelineState? {
        cachedPipeline
    }

    func applyConfig(_ config: AppConfig) {
        let next = CursorShaderSource.resolve(preset: config.cursorShader,
                                              customPath: config.cursorShaderCustomPath)
        if case .custom = next {
            pipelineCache?.invalidateCustomCache()
        }
        resolvedSource = next
        if Motion.reduced || next == .none {
            cachedPipeline = nil
            timeline.reset()
            overlayView?.stopAndHide()
            return
        }
        cachedPipeline = pipelineCache?.pipeline(for: next)
        if cachedPipeline == nil {
            if case .custom(let path) = next {
                tlog("custom cursor shader failed to load or compile (\(path)); falling back to none")
            }
            timeline.reset()
            overlayView?.stopAndHide()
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
                      now: CFTimeInterval = CACurrentMediaTime()) {
        guard !Motion.reduced, cachedPipeline != nil, let overlay = overlayView else {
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
        let duration = Motion.duration(CursorEffectTimeline.defaultDuration * cfg.animationSpeed.scale)
        let tabID = tab.map(ObjectIdentifier.init)
        let started = timeline.recordCursor(pane: pane,
                                            tabID: tabID,
                                            rect: pixelRect,
                                            color: color,
                                            now: now,
                                            duration: duration)
        if started {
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
