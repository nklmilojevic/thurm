import AppKit
import Combine
import Metal
import QuartzCore
import QuickLookUI
import SwiftUI
import CThurm

private final class TerminalViewTeardown: @unchecked Sendable {
    // Synchronizes teardown state (transfers, owned temp files, Quick Look hold) between MainActor mutations and `deinit`.
    private let lock = NSLock()
    private var ownedUploadURLs: [URL] = []
    private var transfers: [PaneTransfer] = []
    private var preview: (cache: RemoteFileCache, url: URL)?

    func setTransfers(_ transfers: [PaneTransfer], ownedURLs: [URL]) {
        lock.lock()
        self.transfers = transfers
        self.ownedUploadURLs = ownedURLs
        lock.unlock()
    }

    func setPreview(_ url: URL?, cache: RemoteFileCache?) {
        lock.lock()
        self.preview = url.flatMap { u in cache.map { ($0, u) } }
        lock.unlock()
    }

    func take() -> (ownedURLs: [URL], transfers: [PaneTransfer], preview: (cache: RemoteFileCache, url: URL)?) {
        lock.lock()
        defer { lock.unlock() }
        let out = (ownedUploadURLs, transfers, preview)
        ownedUploadURLs = []
        transfers = []
        preview = nil
        return out
    }
}

private struct HoverSpanStamp: Equatable {
    let row: Int
    let start: Int
    let end: Int

    init?(_ span: (row: Int, start: Int, end: Int)?) {
        guard let span else { return nil }
        self.row = span.row
        self.start = span.start
        self.end = span.end
    }
}

private struct RenderStateStamp: Equatable {
    let snapshotValid: Bool
    let generation: UInt64
    let snapshotRevision: UInt64
    let cols: Int
    let rows: Int
    let cursorOn: Bool
    let focused: Bool
    let dim: Float
    let dimFill: Float
    let flash: Float
    let hoverLink: UInt16
    let hoverSpan: HoverSpanStamp?
    let scrollY: Float
    let opacity: Float
    let drawableSize: CGSize
    let padX: Int
    let padY: Int
    let cursorThickness: Int
    let shaperID: ObjectIdentifier
    let layerID: ObjectIdentifier
    let themeVersion: UInt64
    let themeBackground: UInt32
    let themeForeground: UInt32
    let colors: ColorAdjustments
    let displayP3: Bool
    let cursorShapeOverride: UInt8?
    let backgroundInLayer: Bool
    let paddingExtend: PaddingExtendMode
    let programHeaderColor: Bool
    let linearBlending: Bool
    let selectionCornerRadius: Float
    let copyPulseProgress: Float
    let copyPulseIntensity: Float
    let transientPulseSpans: [CopyPulseSpan]
    let smoothResizeProgress: Float
    let terminalAnchorBottom: Bool
    let commandBlocks: [CommandBlockInfo]
    let hoveredBlockId: UInt64?
    let commandBlocksGutter: CommandBlockGutterMode
    let commandBlocksBadges: Bool
}

@MainActor
private final class TerminalDisplayLinkTarget: NSObject {
    weak var owner: TerminalView?

    init(owner: TerminalView) {
        self.owner = owner
    }

    @objc func tick(_ link: CADisplayLink) {
        guard let owner else {
            link.invalidate()
            return
        }
        owner.displayTick(link)
    }
}

/// One terminal pane: a CAMetalLayer backed view that renders the daemon's grid and forwards
/// keyboard (NSTextInputClient, IME), mouse and scroll input.
@MainActor
final class TerminalView: NSView, @preconcurrency NSTextInputClient, @preconcurrency CALayerDelegate {
    typealias UploadPlan = TerminalUploadPlan

    let pane: PaneKey

    let renderer = TerminalRenderer()
    var shaper: FontShaper?
    // DisplayLink / Timer / DispatchWorkItem teardown handles invalidated synchronously in `deinit`.
    private nonisolated(unsafe) var frameLink: CADisplayLink?
    private var displayLinkTarget: TerminalDisplayLinkTarget?
    /// Wakes the paused display link for the next cursor blink phase or retry backoff.
    private nonisolated(unsafe) var blinkTimer: Timer?
    private var wakeTimerFireAt: CFTimeInterval = .infinity
    var linkWakeAtForTesting: CFTimeInterval? {
        blinkTimer?.isValid == true ? wakeTimerFireAt : nil
    }
    /// Force a redraw on the next display refresh.
    var needsRender = true {
        didSet { if needsRender { wakeLink() } }
    }
    private(set) var subscribed = false
    private var reportedSize: TerminalGridSize?
    private var reportedFocus: Bool?
    private(set) var waitingForResizeFrame = false
    /// A frame is on screen. Until then there is no last image to keep while a resize is
    /// waited for, so the drawable follows the bounds at once.
    private(set) var hasDrawn = false
    /// The daemon didn't answer a resize in time: draw the frame we have at the new size.
    private(set) var resizeTimedOut = false
    // DispatchWorkItem teardown handles cancelled synchronously in `deinit`.
    private nonisolated(unsafe) var resizeFrameTimeout: DispatchWorkItem?
    private nonisolated(unsafe) var resizeDebounceWork: DispatchWorkItem?
    private var lastResizeSentAt: CFTimeInterval = 0
    private(set) var pendingResizeSize: TerminalGridSize?
    var liveResizeOverrideForTesting: Bool?
    var reduceMotionOverrideForTesting: Bool?
    private var resizeEndedNeedsRedraw = false
    private var lastDrawnStamp: RenderStateStamp?
    /// Counts delivered window notifications (used by tests to guard against duplicate observers).
    private(set) var windowNotificationCount = 0
    private(set) var cols = 0
    private(set) var rows = 0

    var hasActiveFrameLink: Bool { frameLink != nil }
    var isFrameLinkPaused: Bool { frameLink?.isPaused ?? true }

    // Keyboard / IME & completion state.
    var markedText = NSMutableAttributedString()
    var markedSelection: NSRange?
    /// Non-nil while `interpretKeyEvents` runs inside keyDown; collects committed text.
    var keyTextAccumulator: [String]?
    /// Set when the input method passed the key on as a command (`doCommand`) during keyDown.
    var keyCommandIssued = false
    lazy var completion: CompletionPopup = {
        let p = CompletionPopup()
        p.onAccept = { [weak self] item in self?.acceptCompletion(item) }
        return p
    }()
    var completionRefresh: DispatchWorkItem?
    /// Numbers completion refreshes, so only the answer to the latest one is shown.
    var completionQuery = 0
    struct PendingFallbackTab {
        let pane: PaneKey
        let action: UInt8
        let query: Int
    }
    var pendingFallbackTab: PendingFallbackTab?
    var forwardedCopyKeyCodes: Set<UInt16> = []
    var isDetached = false
    /// Test hooks for exercising async tab completion without a live daemon or key window.
    var completionRequester: ((PaneKey, @escaping @MainActor @Sendable (Any?) -> Void) -> Void)?
    var fallbackTabSender: ((PaneKey, UInt8) -> Void)?
    var keySenderForTesting: ((PaneKey, UInt32, UInt32, UInt8, UInt8, String?) -> Void)?
    var plainInputSenderForTesting: ((PaneKey, String) -> Void)?
    var hasSelectionForTesting: (() -> Bool)?
    var mainMenuForTesting: (() -> NSMenu?)?
    var completionFocusOverrideForTesting: Bool?
    var copyModeEnterForTesting: ((PaneKey) -> CopyModeState?)?
    var copyModeExitForTesting: ((PaneKey) -> Bool)?
    var copyModeStateForTesting: ((PaneKey) -> CopyModeState?)?
    var copyModeKeyForTesting: ((PaneKey, String) -> CopyModeKeyResult?)?
    var copyModeClipboardWriter: (String) -> Void = { PasteboardCache.shared.writeString($0) }
    var copyModePulseTriggeredForTesting: (() -> Void)?
    private static var daemonFocusSuppressionDepth = 0
    var focusSenderForTesting: ((PaneKey, Bool) -> Void)?
    var focusReportEnvOverrideForTesting: (() -> Bool)?
    var resizeSenderForTesting: ((PaneKey, Int, Int) -> Void)?
    var assumeVisibleForTesting = false

    static func withoutDaemonFocusReporting<T>(_ body: () -> T) -> T {
        daemonFocusSuppressionDepth += 1
        defer { daemonFocusSuppressionDepth -= 1 }
        return body()
    }

    // Mouse / scroll state.
    var wheelState = TerminalWheelState()
    var smoothScroll = TerminalSmoothScrollState()
    var pinchZoom = PinchZoomAccumulator()
    var pressedButton: UInt8?
    var rightPressReported = false
    var trackingArea: NSTrackingArea?
    var lastMouseLocation: NSPoint?
    var hoverLink: UInt16 = 0
    var hoverSpan: (row: Int, start: Int, end: Int)?

    // Preview & transfer test hooks / state.
    private nonisolated let teardown = TerminalViewTeardown()
    var previewURL: URL? {
        // A remote file stays in the cache while Quick Look shows it.
        didSet {
            guard previewURL != oldValue else { return }
            previewCache.switchHeld(from: oldValue, to: previewURL)
            teardown.setPreview(previewURL, cache: previewURL == nil ? nil : previewCache)
        }
    }
    weak var previewPanel: QLPreviewPanel?
    /// Whether this pane's host takes files (tests set it).
    var transfersFiles: Bool?
    /// Whether this pane's host accepts direct-to-CWD / folder uploads (`transfer-cwd`; tests set it).
    var transfersCwd: Bool?
    /// Optional confirmation hook when pasting Finder folders directly into the pane's working directory (tests set it).
    var confirmCwdPaste: (([URL], HostId) -> Bool)?
    /// Optional alert presenter hook for partial-publication upload errors (tests set it).
    var partialPublishPresenter: (@MainActor (NSAlert, NSWindow?) -> Void)?
    /// Where remote previews are fetched and kept (tests use their own).
    /// Taken on first use: a pane that never previews a remote file never opens the cache.
    lazy var previewCache = RemoteFileCache.shared
    /// Takes what a paste or drop types into the pane, in place of sending it (tests).
    var pasteText: ((String) -> Void)?
    /// Starts an upload (`Core.startUpload`; tests stand in for it).
    var uploader: Core.UploadStarter = Core.startUpload
    /// Writes a temporary paste file to a remote host (`Core.shared.writeTempFileAsync`; tests stand in for it).
    typealias TempFileWriter = @MainActor (_ host: HostId, _ name: String, _ data: Data,
                                        _ completion: @escaping @MainActor @Sendable ((path: String?, error: String?)) -> Void) -> Void
    var tempFileWriter: TempFileWriter = { host, name, data, completion in
        Core.shared.writeTempFileAsync(host: host, name: name, data: data, completion: completion)
    }
    var currentConnectionEpoch: @MainActor (HostId) -> Int = { Core.shared.connectionEpoch(for: $0) }
    /// Takes the file Quick Look would open in place of the panel (tests).
    var openPreview: ((URL) -> Void)?
    var photoPickerCoordinator: PhotoPickerCoordinator?
    var pickFiles: ((@escaping @MainActor ([URL]) -> Void) -> Void)?
    var pickPhotos: ((@escaping @MainActor ([URL]) -> Void) -> Void)?

    // Animation state.
    private var blinkEpoch = CACurrentMediaTime()
    private var lastBlinkOn = true
    private var flashStart: CFTimeInterval = 0
    private var copyPulseStart: CFTimeInterval = 0
    var transientCopyPulseSpans: [CopyPulseSpan] = []
    private var transientCopyPulseGridSize: (cols: Int, rows: Int)?
    private var smoothResizeStart: CFTimeInterval = 0
    nonisolated private static let smoothResizeDuration: TimeInterval = 0.14
    /// The unfocused-split dim, eased in and out as focus moves between the panes of a tab.
    private var dimTween = Tween(0)
    private(set) var dimDrawn: Float = 0
    /// Called when a frame changes the surface color, so the backdrop and header
    /// change in the same Core Animation transaction as the Metal image.
    var onSurfaceDrawn: (() -> Void)?
    private(set) var surfaceColorDrawn: NSColor?
    private(set) var programHeaderColorDrawn: (rgb: UInt32, color: NSColor)?

    // Overlays & transfers.
    var copyModeState: CopyModeState?
    var isInCopyMode: Bool { copyModeState != nil }
    var copyModePill: CopyModeStatusPillView?
    var lockBadge: NSImageView?
    var markedLabel: NSTextField?
    var toastView: NSView?
    var restoredBannerView: RestoredBannerView?
    /// The transfers under way from this pane, the first shown in the toast, and that toast.
    var transfers: [PaneTransfer] = [] {
        didSet { syncTeardownTransfers() }
    }
    var transferToast: (box: NSView, label: NSTextField, progressBar: CALayer)?
    var transferRevealDelay: TimeInterval = 0.3
    nonisolated(unsafe) var transferRevealWork: DispatchWorkItem?
    /// Active upload store synced with this pane's header indicator and popover.
    var uploadStore: PaneUploadStore = .shared
    /// Batches waiting for the one being sent: each goes when the one before it ends, so their
    /// paths are typed in the order they were dropped.
    /// `owned`: temporary files made here for the batch (pasted images, exported photos), deleted when the batch ends.
    var uploadQueue: [(id: UUID, files: [(path: String, name: String?)], totalBytes: UInt64,
                       hasFolders: Bool, destination: UploadDestination, allowFolders: Bool,
                       item: PaneTransfer, owned: [URL])] = [] {
        didSet { syncTeardownTransfers() }
    }
    var uploading = false
    var restoredToastShown = false
    var progressBar: ProgressBarView?
    var offlineOverlay: OfflineOverlay?
    var permissionDockOverlay: PermissionDockOverlayView?
    private var permissionStoreObserver: AnyCancellable?
    private var hasLensesObserver = false
    var hasPermissionStoreObserverForTesting: Bool { permissionStoreObserver != nil }
    var commandBlocks: [CommandBlockInfo] = []
    var lastCommandBlocksFetchKey: CommandBlockRefreshKey?
    var lastRunningStickyRefreshTime: CFTimeInterval = 0
    var runningStickyDeferredUntil: CFTimeInterval = 0
    var hoveredBlockId: UInt64?
    var stickyCommandHeader: StickyCommandHeaderView?
    var commandBlockActionRouter = CommandBlockActionRouter()
    var commandBlocksFetcherForTesting: ((PaneKey) -> [CommandBlockInfo])?
    var commandBlocksResultFetcherForTesting: ((PaneKey) -> Core.CommandBlocksFetchResult)?
    var commandBlocksSyncFetcherForTesting: ((PaneKey, UInt64, Bool) -> Core.CommandBlocksFetchResult)?
    var commandBlocksNowProviderForTesting: (() -> CFTimeInterval)?
    var flowCards: [FlowCardInfo] = []
    var lastFlowCardsFetchKey: FlowCardRefreshKey?
    var lastFlowCardsThemeKey: FlowCardThemeKey?
    var lastFlowCardsAnchorOffset: CGFloat?
    var flowCardBaseYPositions: [UInt64: CGFloat] = [:]
    var flowCardCachedLayout: [(seq: UInt64, baseAnchorY: CGFloat, height: CGFloat)] = []
    var flowCardStackScrollView: NSScrollView?
    var flowCardUsingScrollStack: Bool = false
    var flowCardOverlayState = FlowCardOverlayState()
    var flowCardHostViews: [UInt64: FlowCardHostingView] = [:]
    var flowGenerationFetcherForTesting: ((PaneKey) -> UInt64)?
    var flowCardsFetcherForTesting: ((PaneKey) -> [FlowCardInfo])?
    var flowCardAnchorOffsetOverrideForTesting: CGFloat?

    private func syncTeardownTransfers() {
        teardown.setTransfers(transfers, ownedURLs: uploadQueue.flatMap(\.owned))
    }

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
        resizeDebounceWork?.cancel()
        deferredRenderWork?.cancel()
        transferRevealWork?.cancel()
        NotificationCenter.default.removeObserver(self)
        let state = teardown.take()
        for url in state.ownedURLs { try? FileManager.default.removeItem(at: url) }
        if !state.transfers.isEmpty || state.preview != nil {
            if Thread.isMainThread {
                MainActor.assumeIsolated {
                    for transfer in state.transfers { transfer.cancel() }
                    if let preview = state.preview { preview.cache.release(preview.url) }
                }
            } else {
                DispatchQueue.main.async {
                    MainActor.assumeIsolated {
                        for transfer in state.transfers { transfer.cancel() }
                        if let preview = state.preview { preview.cache.release(preview.url) }
                    }
                }
            }
        }
    }

    // MARK: Layer

    override func makeBackingLayer() -> CALayer {
        let layer = CAMetalLayer()
        layer.device = MetalContext.shared?.device
        layer.pixelFormat = .bgra8Unorm
        layer.framebufferOnly = true
        // Keep VSync presentation enabled: disabling `displaySyncEnabled` lets async Metal
        // presents race with Core Animation transactions in multi-pane tabs (CardChrome /
        // PaneHeader / SplitBackdrop), stalling `nextDrawable()` and flashing panes black.
        layer.displaySyncEnabled = true
        // Always present inside the active Core Animation transaction. Dynamically toggling
        // `presentsWithTransaction` between `true` and `false` across tab switches, notification
        // activations, and focus transitions races Core Animation transactions and WindowServer's
        // `CAImageQueue`, leaving translucent Metal layers blank (showing only `backgroundColor`,
        // zero text and zero cursor) until subsequent user input forces a steady-state frame.
        layer.presentsWithTransaction = true
        let cfg = SessionManager.shared.config
        // Opaque panes skip alpha blending via direct scanout (`backgroundInLayer: false`);
        // translucent panes clear transparent over `layer.backgroundColor`.
        layer.isOpaque = cfg.opacity >= 1.0
        layer.backgroundColor = colorFromRGB(cfg.theme.background, alpha: cfg.opacity).cgColor
        layer.colorspace = CGColorSpace(name: cfg.displayP3 ? CGColorSpace.displayP3 : CGColorSpace.sRGB)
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

    var container: TabContentView? { superview as? TabContentView }
    var config: AppConfig { SessionManager.shared.config }

    var backingScale: CGFloat {
        window?.backingScaleFactor ?? NSScreen.main?.backingScaleFactor ?? 2
    }

    var padXPixels: Int { Int((config.paddingX * backingScale).rounded()) }
    var padYPixels: Int { Int((config.paddingY * backingScale).rounded()) }

    /// VoiceOver's model of the screen (TerminalAccessibility.swift).
    let accessibilityModel = TerminalAccessibility()
    var accessibilitySnapshot: GridSnapshot { renderer.snapshot }
    var accessibilityCellSize: CGSize { cellSizePoints }
    var accessibilityPadding: CGPoint {
        CGPoint(
            x: CGFloat(padXPixels) / backingScale,
            y: CGFloat(padYPixels + terminalAnchorOffsetPixels) / backingScale
        )
    }

    /// A cell, and the padding from a view's top left corner to its first cell, in points, of
    /// every terminal at `scale`: they share one font (`FontShaper.shared`) and one padding.
    static func gridMetrics(scale: CGFloat) -> (cell: CGSize, padding: CGPoint)? {
        guard let s = FontShaper.shared(scale: scale) else { return nil }
        let config = SessionManager.shared.config
        return (CGSize(width: CGFloat(s.cellWidth) / scale, height: CGFloat(s.cellHeight) / scale),
                CGPoint(x: (config.paddingX * scale).rounded() / scale, y: (config.paddingY * scale).rounded() / scale))
    }

    /// Cell size in points (for layout / IME).
    var cellSizePoints: CGSize {
        guard let s = shaper else { return CGSize(width: 8, height: 16) }
        return CGSize(width: CGFloat(s.cellWidth) / backingScale, height: CGFloat(s.cellHeight) / backingScale)
    }

    /// True when this view receives keyboard input right now.
    var isKeyFocused: Bool {
        guard let window = window else { return false }
        return NSApp.isActive && window.isKeyWindow && window.firstResponder === self
    }

    var snapshotModes: UInt32 { renderer.snapshot.info.modes }

    // MARK: Forwarding pure helpers

    static func shouldSuppressRender(hasDrawn: Bool, snapshotValid: Bool, sized: Bool,
                                     waitingForResizeFrame: Bool, resizeTimedOut: Bool,
                                     holdGridSize: Bool) -> Bool {
        TerminalRenderPolicy.shouldSuppressRender(hasDrawn: hasDrawn,
                                                  snapshotValid: snapshotValid,
                                                  sized: sized,
                                                  waitingForResizeFrame: waitingForResizeFrame,
                                                  resizeTimedOut: resizeTimedOut,
                                                  holdGridSize: holdGridSize)
    }

    static func shownProgress(_ info: PaneInfo?) -> ProgressReport? {
        TerminalRenderPolicy.shownProgress(info)
    }

    static func shellEscape(_ s: String) -> String? {
        TerminalTextInputLogic.shellEscape(s)
    }

    static func isInGrid(col: CGFloat, row: CGFloat, cols: Int, rows: Int) -> Bool {
        TerminalInputLogic.isInGrid(col: col, row: row, cols: cols, rows: rows)
    }

    // MARK: Window attachment

    private func removeWindowObservers() {
        let nc = NotificationCenter.default
        nc.removeObserver(self, name: NSWindow.didBecomeKeyNotification, object: nil)
        nc.removeObserver(self, name: NSWindow.didResignKeyNotification, object: nil)
        nc.removeObserver(self, name: NSWindow.didChangeOcclusionStateNotification, object: nil)
        nc.removeObserver(self, name: NSWindow.didChangeScreenNotification, object: nil)
        nc.removeObserver(self, name: NSWindow.didDeminiaturizeNotification, object: nil)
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
        nc.addObserver(self, selector: #selector(windowDeminiaturized(_:)),
                       name: NSWindow.didDeminiaturizeNotification, object: window)
    }

    private func installLensesObserver() {
        guard !hasLensesObserver else { return }
        hasLensesObserver = true
        NotificationCenter.default.addObserver(
            self,
            selector: #selector(lensesDidChange(_:)),
            name: Extensions.lensesChangedNotification,
            object: nil
        )
    }

    private func removeLensesObserver() {
        guard hasLensesObserver else { return }
        hasLensesObserver = false
        NotificationCenter.default.removeObserver(
            self,
            name: Extensions.lensesChangedNotification,
            object: nil
        )
    }

    @objc private func lensesDidChange(_ note: Notification) {
        guard let userInfo = note.userInfo,
              let host = userInfo["host"] as? HostId,
              host == pane.host
        else { return }
        if let paneId = userInfo["pane"] as? UInt64, paneId != pane.id {
            return
        }
        if (userInfo["reconnect"] as? Bool) == true, subscribed, !isDetached, !isOffline {
            Extensions.shared.fetchLenses(for: pane)
            return
        }
        updateStickyCommandHeader()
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
        displayLinkTarget = nil
        guard let window = window else {
            permissionStoreObserver?.cancel()
            permissionStoreObserver = nil
            removeLensesObserver()
            updatePermissionDockOverlay()
            updateStickyCommandHeader()
            smoothResizeStart = 0
            renderer.clearResizeTransition()
            removeWindowObservers()
            invalidateWakeTimer()
            lastDrawnStamp = nil
            updateSubscription()
            return
        }
        installWindowObservers(for: window)
        installLensesObserver()
        permissionStoreObserver?.cancel()
        permissionStoreObserver = PendingPermissionStore.shared.objectWillChange.sink { [weak self] _ in
            DispatchQueue.main.async {
                MainActor.assumeIsolated {
                    self?.updatePermissionDockOverlay()
                }
            }
        }
        updatePermissionDockOverlay()

        let target = TerminalDisplayLinkTarget(owner: self)
        let link = displayLink(target: target, selector: #selector(TerminalDisplayLinkTarget.tick(_:)))
        link.add(to: .main, forMode: .common)
        displayLinkTarget = target
        frameLink = link
        updateFrameRate()

        updateScale()
        metalLayer?.setNeedsDisplay()
        updateSubscription()
        updateLinkState()
    }

    override func viewDidHide() {
        super.viewDidHide()
        smoothResizeStart = 0
        renderer.clearResizeTransition()
        lastDrawnStamp = nil
        updateSubscription()
        updateLinkState()
        updatePermissionDockOverlay()
        updateStickyCommandHeader()
    }

    override func viewDidUnhide() {
        super.viewDidUnhide()
        lastDrawnStamp = nil
        needsRender = true
        metalLayer?.setNeedsDisplay()
        updateSubscription()
        updateLinkState()
        updatePermissionDockOverlay()
        updateStickyCommandHeader()
    }

    /// Called by Core Animation during the window's display commit pass (after AppKit has
    /// linked this view's `CALayer` into the window's layer hierarchy, or whenever Core
    /// Animation requests a redisplay). Clears `lastDrawnStamp` so an earlier synchronous draw
    /// before layer attachment (e.g. inside `addSubview` → `viewDidMoveToWindow`) cannot
    /// suppress presenting a fresh drawable into the live `CAContext`.
    func display(_ layer: CALayer) {
        guard layer === metalLayer, window != nil, subscribed, !isHiddenOrHasHiddenAncestor else { return }
        lastDrawnStamp = nil
        renderNow()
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

    private var isLiveResizing: Bool {
        liveResizeOverrideForTesting ?? (inLiveResize || (container?.isInteractivelyResizing ?? false))
    }

    private func cancelResizeDebounce() {
        resizeDebounceWork?.cancel()
        resizeDebounceWork = nil
        pendingResizeSize = nil
    }

    override func setFrameOrigin(_ newOrigin: NSPoint) {
        let changed = newOrigin != frame.origin
        super.setFrameOrigin(newOrigin)
        if changed, window != nil, isKeyFocused {
            (window?.windowController as? TerminalWindowController)?.cursorEffectRouter.resetForTabSwitch()
        }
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
        let live = isLiveResizing
        updateGridSize(immediate: !live || !hasDrawn)
        if live && hasDrawn && pendingResizeSize != nil {
            layoutOverlays()
            needsRender = true
            return
        }
        updateDrawableSize()
        layoutOverlays()
        needsRender = true
        // Draw only when the grid matches the new size. Keep the last image while waiting.
        if changed, window != nil, subscribed, !isHiddenOrHasHiddenAncestor { renderNow() }
    }

    override func viewDidEndLiveResize() {
        super.viewDidEndLiveResize()
        endInteractiveResize()
    }

    func endInteractiveResize() {
        let hadPending = pendingResizeSize != nil || resizeDebounceWork != nil
        updateGridSize(immediate: true)
        updateDrawableSize()
        layoutOverlays()
        needsRender = true
        if hadPending || waitingForResizeFrame || lastDrawnStamp?.drawableSize != metalLayer?.drawableSize {
            resizeEndedNeedsRedraw = true
            if window != nil, subscribed, !isHiddenOrHasHiddenAncestor {
                renderNow()
            }
        }
    }

    /// Stops rendering and unsubscribes (pane closed or tab closing).
    func detach() {
        isDetached = true
        permissionStoreObserver?.cancel()
        permissionStoreObserver = nil
        removeLensesObserver()
        permissionDockOverlay?.removeFromSuperview()
        permissionDockOverlay = nil
        stickyCommandHeader?.dismissLensPopover()
        stickyCommandHeader?.removeFromSuperview()
        stickyCommandHeader = nil
        commandBlocks = []
        lastCommandBlocksFetchKey = nil
        flowCards = []
        lastFlowCardsFetchKey = nil
        flowCardOverlayState = FlowCardOverlayState()
        clearFlowCardOverlays()
        lastRunningStickyRefreshTime = 0
        runningStickyDeferredUntil = 0
        hoveredBlockId = nil
        restoredBannerView?.removeFromSuperview()
        restoredBannerView = nil
        copyPulseStart = 0
        transientCopyPulseSpans = []
        transientCopyPulseGridSize = nil
        smoothResizeStart = 0
        renderer.clearResizeTransition()
        pendingFallbackTab = nil
        forwardedCopyKeyCodes.removeAll()
        if isInCopyMode {
            exitCopyModeSession()
        } else {
            clearCopyModeUI()
        }
        closeCompletion()
        if smoothScroll.active {
            smoothScroll.reset()
            Core.shared.setSmoothScroll(pane, active: false)
        }
        if subscribed {
            subscribed = false
            Core.shared.unsubscribe(pane)
        }
        resizeFrameTimeout?.cancel()
        resizeFrameTimeout = nil
        cancelResizeDebounce()
        cancelDeferredRender()
        lastDrawnStamp = nil
        resizeEndedNeedsRedraw = false
        if !holdGridSize {
            waitingForResizeFrame = false
            resizeTimedOut = false
        }
        removeWindowObservers()
        frameLink?.invalidate()
        frameLink = nil
        displayLinkTarget = nil
        invalidateWakeTimer()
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
        updatePermissionDockOverlay()
        updateStickyCommandHeader()
    }

    /// After reconnecting to the daemon: subscribe and report the size again.
    func resubscribe() {
        subscribed = false
        reportedSize = nil
        reportedFocus = nil
        lastDrawnStamp = nil
        lastCommandBlocksFetchKey = nil
        lastFlowCardsFetchKey = nil
        flowCards = []
        flowCardOverlayState = FlowCardOverlayState()
        clearFlowCardOverlays()
        lastRunningStickyRefreshTime = 0
        runningStickyDeferredUntil = 0
        renderer.snapshot.invalidateGeneration()
        renderer.resetImages()
        updateSubscription()
        updateLinkState()
        reportFocus()
    }

    /// Font or config change: new metrics, new grid size.
    func metricsChanged() {
        shaper = nil
        lastDrawnStamp = nil
        updateScale()
        updateMarkedTextOverlay()
        updatePermissionDockOverlay()
        updateStickyCommandHeader()
        layoutFlowCardOverlays()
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
            // `updateGridSize()` returns early when `size == reportedSize` (or while hidden /
            // unsubscribed), which would otherwise leave `waitingForResizeFrame = true` without
            // a timeout if `holdGridSize` armed it or swallowed the previous 250 ms timer.
            if waitingForResizeFrame {
                let alreadySized = cols > 0 && rows > 0 && renderer.snapshot.valid
                    && renderer.snapshot.cols == cols && renderer.snapshot.rows == rows
                if alreadySized || !subscribed || window == nil || isHiddenOrHasHiddenAncestor {
                    waitingForResizeFrame = false
                    resizeFrameTimeout?.cancel()
                    resizeFrameTimeout = nil
                } else if resizeFrameTimeout == nil {
                    scheduleResizeFrameTimeout()
                }
            }
            updateDrawableSize()
            needsRender = true
        }
    }

    private func updateGridSize(immediate: Bool = true) {
        guard !holdGridSize else { return }
        guard let s = shaper, bounds.width > 1, bounds.height > 1, window != nil, !isHiddenOrHasHiddenAncestor else { return }
        let size = TerminalGridSize.compute(boundsSize: bounds.size, scale: backingScale,
                                            padXPixels: padXPixels, padYPixels: padYPixels,
                                            cellWidth: s.cellWidth, cellHeight: s.cellHeight)
        cols = size.cols
        rows = size.rows
        guard subscribed else { return }
        if size == reportedSize {
            cancelResizeDebounce()
            return
        }
        if immediate || !hasDrawn || reportedSize == nil {
            cancelResizeDebounce()
            applyGridSize(size)
            return
        }
        pendingResizeSize = size
        if resizeDebounceWork == nil {
            let delay = max(0, (lastResizeSentAt + 0.060) - CACurrentMediaTime())
            if delay <= 0.001 {
                pendingResizeSize = nil
                applyGridSize(size)
            } else {
                let work = DispatchWorkItem { [weak self] in
                    MainActor.assumeIsolated {
                        guard let self else { return }
                        self.resizeDebounceWork = nil
                        guard self.subscribed, !self.holdGridSize, let pending = self.pendingResizeSize else { return }
                        self.pendingResizeSize = nil
                        if pending != self.reportedSize {
                            self.applyGridSize(pending)
                        }
                    }
                }
                resizeDebounceWork = work
                DispatchQueue.main.asyncAfter(deadline: .now() + .milliseconds(Int((delay * 1000).rounded(.up))),
                                              execute: work)
            }
        }
    }

    private func applyGridSize(_ size: TerminalGridSize) {
        reportedSize = size
        lastResizeSentAt = CACurrentMediaTime()
        let alreadySized = renderer.snapshot.valid
            && renderer.snapshot.cols == size.cols && renderer.snapshot.rows == size.rows
        if alreadySized {
            waitingForResizeFrame = false
            resizeTimedOut = false
            resizeFrameTimeout?.cancel()
            resizeFrameTimeout = nil
        } else {
            waitingForResizeFrame = true
            scheduleResizeFrameTimeout()
        }
        if let sender = resizeSenderForTesting {
            sender(pane, size.cols, size.rows)
        } else {
            Core.shared.resize(pane, cols: size.cols, rows: size.rows,
                               cellWidth: size.cellWidth, cellHeight: size.cellHeight)
        }
    }

    /// A resize the daemon never answers (busy, or gone) must not leave the old frame on
    /// screen for good.
    private func scheduleResizeFrameTimeout() {
        resizeFrameTimeout?.cancel()
        resizeTimedOut = false
        let work = DispatchWorkItem { [weak self] in
            MainActor.assumeIsolated {
                guard let self else { return }
                self.resizeFrameTimeout = nil
                guard self.waitingForResizeFrame, !self.holdGridSize else { return }
                self.resizeTimedOut = true
                self.waitingForResizeFrame = false
                self.updateDrawableSize()
                self.needsRender = true
            }
        }
        resizeFrameTimeout = work
        DispatchQueue.main.asyncAfter(deadline: .now() + .milliseconds(250), execute: work)
    }

    private func updateSubscription() {
        var visible = false
        if let window = window, !isHiddenOrHasHiddenAncestor {
            visible = assumeVisibleForTesting || window.occlusionState.contains(.visible) || Perf.ignoreOcclusion
        }
        if visible && !subscribed {
            subscribed = true
            lastCommandBlocksFetchKey = nil
            lastFlowCardsFetchKey = nil
            Core.shared.subscribe(pane)
            Extensions.shared.fetchLenses(for: pane)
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
                renderNow()
            } else {
                wakeLink()
            }
        } else if !visible && subscribed {
            subscribed = false
            lastCommandBlocksFetchKey = nil
            lastFlowCardsFetchKey = nil
            clearFlowCardOverlays()
            smoothResizeStart = 0
            renderer.clearResizeTransition()
            Core.shared.unsubscribe(pane)
            resizeFrameTimeout?.cancel()
            resizeFrameTimeout = nil
            cancelResizeDebounce()
            cancelDeferredRender()
            if !holdGridSize {
                waitingForResizeFrame = false
                resizeTimedOut = false
            }
        }
    }

    /// Forces the next render pass to present a fresh Metal drawable even if grid state is
    /// unchanged (e.g. after app activation, Space transitions, display wake, or notification focus).
    func invalidatePresentedFrame() {
        lastDrawnStamp = nil
        needsRender = true
        metalLayer?.setNeedsDisplay()
        wakeLink()
    }

    @objc private func windowKeyStateChanged(_ note: Notification) {
        windowNotificationCount += 1
        reportFocus()
        needsRender = true
    }

    @objc private func windowOcclusionChanged(_ note: Notification) {
        windowNotificationCount += 1
        // WindowServer can reclaim CAMetalLayer backing surfaces while a window is occluded
        // or across Space switches. Clearing `lastDrawnStamp` on occlusion transitions and
        // marking dirty on becoming visible ensures a fresh drawable is presented even if
        // no new PTY output arrived or the non-visible edge was coalesced.
        lastDrawnStamp = nil
        if window?.occlusionState.contains(.visible) == true {
            needsRender = true
            metalLayer?.setNeedsDisplay()
        }
        refreshSubscription()
    }

    @objc private func windowDeminiaturized(_ note: Notification) {
        windowNotificationCount += 1
        invalidatePresentedFrame()
    }

    @objc private func windowScreenChanged(_ note: Notification) {
        windowNotificationCount += 1
        updateFrameRate()
        // A same-scale display change can leave the grid and backing size unchanged.
        invalidatePresentedFrame()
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
            forwardedCopyKeyCodes.removeAll()
            reportFocus(hasResponder: false)
            needsRender = true
        }
        return ok
    }

    /// Tells the daemon about focus changes (for focus reporting mode and agent detection).
    func reportFocus(hasResponder: Bool? = nil) {
        let responder = hasResponder ?? (window?.firstResponder === self)
        let appAndWindowActive = focusReportEnvOverrideForTesting?()
            ?? (NSApp.isActive && (window?.isKeyWindow ?? false))
        let focused = responder && appAndWindowActive
        if focused && Self.daemonFocusSuppressionDepth > 0 {
            return
        }
        if focused != reportedFocus {
            reportedFocus = focused
            if let sender = focusSenderForTesting {
                sender(pane, focused)
            } else {
                Core.shared.focus(pane, focused: focused)
            }
        }
    }

    func resetBlink() {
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
    func wakeLink() {
        guard let link = frameLink, link.isPaused, window != nil, subscribed, !isHiddenOrHasHiddenAncestor else { return }
        link.isPaused = false
    }

    private func invalidateWakeTimer() {
        blinkTimer?.invalidate()
        blinkTimer = nil
        wakeTimerFireAt = .infinity
    }

    /// True while the next refresh has work: a pending draw, scroll, animation, or due retry.
    private var wantsTick: Bool {
        needsRender || wheelState.pending != nil || smoothScroll.active || flashStart > 0
            || copyPulseStart > 0 || smoothResizeStart > 0 || renderer.wantsAnotherFrame
            || !dimTween.isFinished(at: CACurrentMediaTime())
    }

    /// True when the sticky command header is unhidden and laid out with a nonempty frame
    /// (narrow panes or an overlapping Find bar collapse it to `.zero` without setting `isHidden`).
    var isStickyCommandHeaderEffectivelyVisible: Bool {
        guard let header = stickyCommandHeader, !header.isHidden else { return false }
        return !header.frame.isEmpty
    }

    /// Remaining delay until the next 1 Hz elapsed-time refresh for a visible running sticky
    /// command header, or `nil` when no running header is shown.
    var runningStickyHeaderNextRefreshDelay: TimeInterval? {
        guard !isDetached, !isOffline, !isHiddenOrHasHiddenAncestor,
              isStickyCommandHeaderEffectivelyVisible,
              stickyCommandHeader?.currentBlock?.phase == .running
        else { return nil }
        let now = commandBlocksNowProviderForTesting?() ?? CACurrentMediaTime()
        let dueAt = max(lastRunningStickyRefreshTime + 1.0, runningStickyDeferredUntil)
        return max(0, dueAt - now)
    }

    /// Pauses the display link when nothing animates, so an idle pane costs no wakeups. New
    /// output is drawn by `frameArrived`; input, focus and visibility changes wake the link;
    /// a one-shot timer wakes it for the next cursor blink, allocation retry, or running
    /// command-header elapsed-time tick.
    func updateLinkState() {
        guard let link = frameLink else { return }
        guard window != nil, subscribed, !isHiddenOrHasHiddenAncestor else {
            link.isPaused = true
            invalidateWakeTimer()
            return
        }
        if Perf.tickRendering || wantsTick {
            link.isPaused = false
            invalidateWakeTimer()
            return
        }
        link.isPaused = true
        let now = CACurrentMediaTime()
        var wakeAt = renderer.retryAt
        let blinking = config.cursorBlink || renderer.snapshot.info.cursor_blinking
        if blinking && isKeyFocused {
            let blinkAt = now + TerminalRenderPolicy.nextBlinkDelay(elapsed: now - blinkEpoch)
            wakeAt = min(wakeAt ?? blinkAt, blinkAt)
        }
        if let headerDelay = runningStickyHeaderNextRefreshDelay {
            let headerAt = now + headerDelay
            wakeAt = min(wakeAt ?? headerAt, headerAt)
        }
        guard let wakeAt else {
            invalidateWakeTimer()
            return
        }
        let fireAt = wakeAt + 0.002
        // An early wake is harmless: keep an existing timer if it fires no later than needed.
        if blinkTimer?.isValid == true, wakeTimerFireAt <= fireAt { return }
        invalidateWakeTimer()
        let timer = Timer(timeInterval: max(0, fireAt - now), repeats: false) { [weak self] _ in
            MainActor.assumeIsolated {
                self?.handleWakeTimerFired()
            }
        }
        RunLoop.main.add(timer, forMode: .common)
        blinkTimer = timer
        wakeTimerFireAt = fireAt
    }

    func handleWakeTimerFired() {
        blinkTimer?.invalidate()
        blinkTimer = nil
        wakeTimerFireAt = .infinity
        guard window != nil, subscribed, !isHiddenOrHasHiddenAncestor, !isDetached else {
            return
        }
        if let delay = runningStickyHeaderNextRefreshDelay, delay <= 0.005 {
            refreshCommandBlocks()
        }
        let blinking = config.cursorBlink || renderer.snapshot.info.cursor_blinking
        let needsDisplayWake = wantsTick
            || (blinking && isKeyFocused)
            || renderer.retryAt != nil
        if needsDisplayWake {
            wakeLink()
        } else {
            updateLinkState()
        }
    }

    fileprivate func displayTick(_ link: CADisplayLink) {
        guard window != nil, subscribed, !isHiddenOrHasHiddenAncestor else {
            // Nothing to draw until the pane is shown again, which wakes the link.
            link.isPaused = true
            invalidateWakeTimer()
            return
        }
        defer { updateLinkState() }
        if Perf.enabled { Perf.shared.tick(pane: pane, link: link) }
        if let s = wheelState.takePending() {
            Core.shared.wheel(pane, lines: s.lines, col: s.col, row: s.row, mods: s.mods)
            if Perf.enabled { Perf.shared.wheelSent(pane: pane) }
        }
        var render = needsRender
        if smoothScroll.active {
            let info = renderer.snapshot.info
            if let want = smoothScroll.step(now: CACurrentMediaTime(), displayOffset: Int(info.display_offset)) {
                Core.shared.send(object: ["Scroll": ["pane": pane.number, "scroll": ["Offset": want]]], host: pane.host)
            }
            if !smoothScroll.active {
                Core.shared.setSmoothScroll(pane, active: false)
            }
            render = true
        }
        if Core.shared.isDirty(pane) { render = true }

        let now = CACurrentMediaTime()
        let blinking = config.cursorBlink || renderer.snapshot.info.cursor_blinking
        if blinking && isKeyFocused {
            let on = TerminalRenderPolicy.isCursorBlinkOn(elapsed: now - blinkEpoch)
            if on != lastBlinkOn {
                lastBlinkOn = on
                render = true
            }
        } else if !lastBlinkOn {
            lastBlinkOn = true
            render = true
        }
        if flashStart > 0 { render = true }
        if copyPulseStart > 0 { render = true }
        if smoothResizeStart > 0 { render = true }
        if dimValue(at: now) != dimDrawn { render = true }
        if renderer.wantsAnotherFrame { render = true }
        if render {
            renderNow()
        } else if let delay = runningStickyHeaderNextRefreshDelay, delay <= 0.005 {
            refreshCommandBlocks()
        }
    }

    /// Vertical offset in pixels applied when `terminal.terminal_anchor == "bottom"`.
    var terminalAnchorOffsetPixels: Int {
        guard let s = shaper else { return 0 }
        return renderer.anchorOffsetPixels(anchorBottom: config.terminalAnchor == .bottom,
                                           scrollY: smoothScrollY,
                                           cellHeight: s.cellHeight)
    }

    /// Pixels the grid is drawn below its rows while smooth scrolling.
    var smoothScrollY: Float {
        let info = renderer.snapshot.info
        return smoothScroll.pixelOffset(displayOffset: Int(info.display_offset),
                                        hasPeek: info.has_peek,
                                        cellHeight: shaper?.cellHeight ?? 0)
    }

    private var lastRenderTime: CFTimeInterval = 0
    private var renderScheduled = false
    private var deferredRenderGen: UInt64 = 0
    private nonisolated(unsafe) var deferredRenderWork: DispatchWorkItem?
    var renderClockForTesting: (() -> CFTimeInterval)?
    var deferredRenderSchedulerForTesting: ((TimeInterval, @escaping @MainActor () -> Void) -> Void)?

    private func currentRenderTime() -> CFTimeInterval {
        renderClockForTesting?() ?? CACurrentMediaTime()
    }

    private func cancelDeferredRender() {
        deferredRenderGen &+= 1
        deferredRenderWork?.cancel()
        deferredRenderWork = nil
        renderScheduled = false
    }

    /// A new frame arrived from the daemon. Draw it now if the last draw was at least one
    /// refresh interval ago, else at the end of that interval, so output shows up without
    /// waiting for the next display-link tick.
    func frameArrived() {
        Core.shared.clearScheduledDirty(pane)
        guard !Perf.tickRendering else {
            wakeLink()
            return
        }
        scheduleOrRenderArrival()
    }

    private func scheduleOrRenderArrival() {
        guard window != nil, subscribed, !isHiddenOrHasHiddenAncestor, !renderScheduled else { return }
        guard Core.shared.isDirty(pane) || needsRender else { return }
        let fps = Double(window?.screen?.maximumFramesPerSecond ?? 60)
        let wait = lastRenderTime + 1 / max(30, fps) - currentRenderTime()
        if wait <= 0.0005 {
            renderNow()
            return
        }
        renderScheduled = true
        let gen = deferredRenderGen
        if let scheduler = deferredRenderSchedulerForTesting {
            scheduler(wait) { [weak self] in
                guard let self, self.deferredRenderGen == gen else { return }
                self.renderScheduled = false
                self.scheduleOrRenderArrival()
            }
            return
        }
        let work = DispatchWorkItem { [weak self] in
            MainActor.assumeIsolated {
                guard let self, self.deferredRenderGen == gen else { return }
                self.deferredRenderWork = nil
                self.renderScheduled = false
                self.scheduleOrRenderArrival()
            }
        }
        deferredRenderWork = work
        DispatchQueue.main.asyncAfter(deadline: .now() + wait, execute: work)
    }

    func renderNow() {
        let now = currentRenderTime()
        lastRenderTime = now
        let perfEnabled = Perf.enabled
        let perfStart = perfEnabled ? now : 0
        needsRender = false
        guard let layer = metalLayer else { return }
        // A blinking cursor or an animation may have started with this frame.
        defer { updateLinkState() }
        if shaper == nil { updateScale() }
        guard let s = shaper else { return }
        let oldCursor = (renderer.snapshot.info.cursor_col, renderer.snapshot.info.cursor_row)
        let prevGridValid = renderer.snapshot.valid
        let prevGridCols = renderer.snapshot.cols
        let prevGridRows = renderer.snapshot.rows
        let prevGridModes = renderer.snapshot.info.modes
        let perfGrid = perfEnabled ? CACurrentMediaTime() : 0
        _ = Core.shared.consumeDirty(pane)
        if renderer.snapshot.update(pane: pane) { accessibilityGridChanged() }
        refreshCommandBlocks()
        refreshFlowCards()
        if copyModeState != nil {
            syncCopyModeStateFromCore()
        }
        let frameNow = CACurrentMediaTime()
        let reduceMotion = reduceMotionOverrideForTesting ?? Motion.reduced
        if prevGridValid && renderer.snapshot.valid
            && (prevGridCols != renderer.snapshot.cols || prevGridRows != renderer.snapshot.rows) {
            transientCopyPulseSpans = []
            transientCopyPulseGridSize = nil
            let resizeDuration = reduceMotion ? 0 : Self.smoothResizeDuration * config.animationSpeed.scale
            if hasDrawn && RowReflowPlanner.shouldAnimate(oldModes: prevGridModes,
                                                          newModes: renderer.snapshot.info.modes,
                                                          smoothResize: config.smoothResize,
                                                          reduceMotion: reduceMotion,
                                                          duration: resizeDuration,
                                                          scrollY: smoothScrollY) {
                smoothResizeStart = frameNow
            } else {
                smoothResizeStart = 0
            }
        }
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
        var resizeSettled = false
        // A held grid keeps its drawable too: frames still draw (new output, the dim easing
        // in or out during a layout move) at the held size, pinned to the top left.
        if waitingForResizeFrame && !holdGridSize {
            if sized || resizeTimedOut {
                waitingForResizeFrame = false
                resizeSettled = true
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
        let perfDraw = perfEnabled ? CACurrentMediaTime() : 0

        var flash: Float = 0
        if flashStart > 0 {
            let t = (frameNow - flashStart) / 0.25
            if t >= 1 {
                flashStart = 0
            } else {
                flash = Float(max(0, 1 - Motion.curve.value(at: t)))
            }
        }
        var copyPulseProgress: Float = -1
        var activeTransientPulseSpans: [CopyPulseSpan] = []
        if copyPulseStart > 0 {
            let pulseDuration = reduceMotion ? 0 : TerminalRenderer.copyPulseDuration * config.animationSpeed.scale
            if let expected = transientCopyPulseGridSize,
               renderer.snapshot.cols != expected.cols || renderer.snapshot.rows != expected.rows {
                transientCopyPulseSpans = []
                transientCopyPulseGridSize = nil
            }
            let hasTarget = hasActiveSelection || !transientCopyPulseSpans.isEmpty
            if !config.copyPulse || reduceMotion || !hasTarget || pulseDuration <= 0 {
                copyPulseStart = 0
                transientCopyPulseSpans = []
                transientCopyPulseGridSize = nil
            } else if let p = TerminalRenderer.copyPulseProgress(elapsed: frameNow - copyPulseStart,
                                                                 duration: pulseDuration) {
                copyPulseProgress = p
                activeTransientPulseSpans = transientCopyPulseSpans
            } else {
                copyPulseStart = 0
                transientCopyPulseSpans = []
                transientCopyPulseGridSize = nil
            }
        }
        let copyPulseIntensity: Float = copyPulseProgress >= 0 ? 1 : 0
        var smoothResizeProgress: Float = -1
        if smoothResizeStart > 0 {
            let resizeDuration = reduceMotion ? 0 : Self.smoothResizeDuration * config.animationSpeed.scale
            let isAltScreen = (renderer.snapshot.info.modes & TermMode.altScreen) != 0
            if !config.smoothResize || reduceMotion || resizeDuration <= 0 || isAltScreen || smoothScrollY != 0 {
                smoothResizeStart = 0
            } else {
                let elapsed = max(0, frameNow - smoothResizeStart)
                if elapsed >= resizeDuration {
                    smoothResizeStart = 0
                } else {
                    let u = min(1, max(0, elapsed / resizeDuration))
                    smoothResizeProgress = Float(1 - pow(1 - u, 3))
                }
            }
        }
        let dim = dimValue(at: frameNow)
        let opacity = Float((window?.windowController as? TerminalWindowController)?.opacity ?? config.opacity)
        let opaqueLayer = opacity >= 1.0
        let backgroundInLayer = !opaqueLayer
        let cursorThickness = max(1, Int((config.cursorThickness * backingScale).rounded()))
        let dimFill = ChromePalette.dimFill(dim: config.unfocusedSplitDim, isDark: config.theme.isDark)
        let scrollY = smoothScrollY
        let colors = config.colorAdjustments
        let paddingExtend = config.paddingExtend
        let programHeaderColor = config.programHeaderColor
        let linearBlending = config.linearBlending
        let selectionCornerRadius = config.selectionCornerRadius * Float(backingScale)
        let stamp = RenderStateStamp(
            snapshotValid: renderer.snapshot.valid,
            generation: renderer.snapshot.info.generation,
            snapshotRevision: renderer.snapshot.revision,
            cols: renderer.snapshot.cols,
            rows: renderer.snapshot.rows,
            cursorOn: lastBlinkOn,
            focused: isKeyFocused,
            dim: dim,
            dimFill: dimFill,
            flash: flash,
            hoverLink: hoverLink,
            hoverSpan: HoverSpanStamp(hoverSpan),
            scrollY: scrollY,
            opacity: opacity,
            drawableSize: layer.drawableSize,
            padX: padXPixels,
            padY: padYPixels,
            cursorThickness: cursorThickness,
            shaperID: ObjectIdentifier(s),
            layerID: ObjectIdentifier(layer),
            themeVersion: SessionManager.shared.configGeneration,
            themeBackground: config.theme.background,
            themeForeground: config.theme.foreground,
            colors: colors,
            displayP3: config.displayP3,
            cursorShapeOverride: nil,
            backgroundInLayer: backgroundInLayer,
            paddingExtend: paddingExtend,
            programHeaderColor: programHeaderColor,
            linearBlending: linearBlending,
            selectionCornerRadius: selectionCornerRadius,
            copyPulseProgress: copyPulseProgress,
            copyPulseIntensity: copyPulseIntensity,
            transientPulseSpans: activeTransientPulseSpans,
            smoothResizeProgress: smoothResizeProgress,
            terminalAnchorBottom: config.terminalAnchor == .bottom,
            commandBlocks: commandBlocks,
            hoveredBlockId: hoveredBlockId,
            commandBlocksGutter: config.commandBlocksGutter,
            commandBlocksBadges: config.commandBlocksBadges
        )
        if hasDrawn, !renderer.wantsAnotherFrame, !resizeSettled, !resizeEndedNeedsRedraw, stamp == lastDrawnStamp {
            if perfEnabled {
                Perf.shared.skippedClean(pane: pane)
            }
            return
        }

        let space = config.displayP3 ? CGColorSpace.displayP3 : CGColorSpace.sRGB
        let opaqueChanged = layer.isOpaque != opaqueLayer
        let colorspaceChanged = layer.colorspace?.name != space
        let generation = renderer.snapshot.info.generation
        let paneKey = pane
        let submitHandler: (@MainActor (MTLCommandBuffer, any CAMetalDrawable) -> Void)?
        if perfEnabled {
            submitHandler = { commands, drawable in
                Perf.shared.attachHandlers(pane: paneKey, generation: generation,
                                           renderStart: perfStart, commands: commands, drawable: drawable)
            }
        } else {
            submitHandler = nil
        }
        let params = RenderParams(pane: paneKey,
                                  shaper: s,
                                  padX: padXPixels,
                                  padY: padYPixels,
                                  viewportWidth: Int(layer.drawableSize.width),
                                  viewportHeight: Int(layer.drawableSize.height),
                                  focused: isKeyFocused,
                                  cursorOn: lastBlinkOn,
                                  cursorThickness: cursorThickness,
                                  dim: dim,
                                  dimFill: dimFill,
                                  flash: flash,
                                  opacity: opacity,
                                  themeBackground: config.theme.background,
                                  themeForeground: config.theme.foreground,
                                  hoverLink: hoverLink,
                                  hoverSpan: hoverSpan,
                                  scrollY: scrollY,
                                  colors: colors,
                                  paddingExtend: paddingExtend,
                                  linearBlending: linearBlending,
                                  selectionCornerRadius: selectionCornerRadius,
                                  copyPulseProgress: copyPulseProgress,
                                  copyPulseIntensity: copyPulseIntensity,
                                  transientPulseSpans: activeTransientPulseSpans,
                                  smoothResizeProgress: smoothResizeProgress,
                                  backgroundInLayer: backgroundInLayer,
                                  terminalAnchorBottom: config.terminalAnchor == .bottom,
                                  onSubmit: submitHandler,
                                  commandBlocks: commandBlocks,
                                  hoveredBlockId: hoveredBlockId,
                                  commandBlocksGutter: config.commandBlocksGutter,
                                  commandBlocksBadges: config.commandBlocksBadges)
        let surfaceVec = renderer.surfaceColor(params: params)
        let components = [CGFloat(surfaceVec.x), CGFloat(surfaceVec.y), CGFloat(surfaceVec.z), CGFloat(surfaceVec.w)]
        let colorSpace: NSColorSpace = config.displayP3 ? .displayP3 : .sRGB
        let background = NSColor(colorSpace: colorSpace, components: components, count: 4)
        let surfaceColorChanged = surfaceColorDrawn != background
        let nextHeader: (rgb: UInt32, color: NSColor)?
        if programHeaderColor, let topEdge = renderer.topEdgeBackgroundColor(params: params) {
            let hc = [CGFloat(topEdge.color.x), CGFloat(topEdge.color.y),
                      CGFloat(topEdge.color.z), CGFloat(topEdge.color.w)]
            nextHeader = (topEdge.rgb, NSColor(colorSpace: colorSpace, components: hc, count: 4))
        } else {
            nextHeader = nil
        }
        let headerColorChanged = programHeaderColorDrawn?.rgb != nextHeader?.rgb
            || programHeaderColorDrawn?.color != nextHeader?.color
        if !layer.presentsWithTransaction {
            layer.presentsWithTransaction = true
        }
        // Configure `isOpaque` and `colorspace` BEFORE acquiring/presenting a drawable:
        // `CAMetalLayer.nextDrawable()` allocates surfaces using the layer's current
        // properties, and mutating `colorspace` *after* `drawable.present()` invalidates
        // the drawable pool and can leave the pane blank until the next frame. Roll back
        // if `draw()` fails (e.g. `nextDrawable()` returns nil) so layer state stays
        // consistent with the previously presented drawable.
        let previousOpaque = layer.isOpaque
        let previousColorspace = layer.colorspace
        if opaqueChanged {
            layer.isOpaque = opaqueLayer
        }
        if colorspaceChanged {
            layer.colorspace = CGColorSpace(name: space)
        }
        if renderer.draw(layer: layer, params: params) {
            if smoothResizeStart > 0 && !renderer.isResizeTransitionActive {
                smoothResizeStart = 0
            }
            if surfaceColorChanged || headerColorChanged {
                // A submitted image can reach the compositor after its new bounds. This fill
                // always covers those bounds, so an expanding pane never exposes the window's
                // different background. When opacity < 1, transparent Metal clear avoids double opacity.
                if surfaceColorChanged {
                    CATransaction.begin()
                    CATransaction.setDisableActions(true)
                    layer.backgroundColor = background.cgColor
                    CATransaction.commit()
                    surfaceColorDrawn = background
                }
                if headerColorChanged {
                    programHeaderColorDrawn = nextHeader
                }
                onSurfaceDrawn?()
            }
            if renderer.snapshot.valid {
                hasDrawn = true
            }
            dimDrawn = dim
            lastDrawnStamp = stamp
            resizeEndedNeedsRedraw = false
            if perfEnabled {
                Perf.shared.split(pane: pane, update: perfDraw - perfGrid, draw: CACurrentMediaTime() - perfDraw)
                Perf.shared.rendered(pane: pane, start: perfStart, generation: generation)
            }
            if let wc = window?.windowController as? TerminalWindowController {
                if resizeSettled || (prevGridValid && (prevGridCols != renderer.snapshot.cols || prevGridRows != renderer.snapshot.rows)) {
                    wc.cursorEffectRouter.resetForTabSwitch()
                } else if isKeyFocused, smoothResizeStart == 0, renderer.snapshot.valid {
                    let info = renderer.snapshot.info
                    let cursorRow = Int(info.cursor_row)
                    let cursorCol = Int(info.cursor_col)
                    let shape = info.cursor_shape
                    let cursorVisible = (info.modes & TermMode.showCursor) != 0
                        && shape != CursorShapeCode.hidden
                        && info.display_offset == 0
                        && cursorRow < renderer.snapshot.rows
                        && cursorCol < renderer.snapshot.cols
                    if cursorVisible {
                        let scale = backingScale
                        let fcw = CGFloat(s.cellWidth) / scale
                        let fch = CGFloat(s.cellHeight) / scale
                        let anchorY = CGFloat(terminalAnchorOffsetPixels) / scale
                        let x = CGFloat(padXPixels) / scale + CGFloat(cursorCol) * fcw
                        let y = CGFloat(padYPixels) / scale + CGFloat(cursorRow) * fch + CGFloat(scrollY) / scale + anchorY
                        let w = info.cursor_wide ? fcw * 2 : fcw
                        let t = max(1 / scale, config.cursorThickness)
                        let rect: CGRect
                        switch shape {
                        case CursorShapeCode.beam:
                            rect = CGRect(x: x, y: y, width: t, height: fch)
                        case CursorShapeCode.underline:
                            rect = CGRect(x: x, y: y + fch - t, width: w, height: t)
                        default:
                            rect = CGRect(x: x, y: y, width: w, height: fch)
                        }
                        let fallback = renderer.snapshot.cell(col: cursorCol, row: cursorRow)?.fg ?? info.foreground
                        let cursorRGB = (info.cursor_color & kNoColor) != 0 ? fallback : info.cursor_color
                        wc.cursorEffectRouter.reportCursor(from: self,
                                                           pane: pane,
                                                           tab: container?.tab,
                                                           localRect: rect,
                                                           color: rgba(cursorRGB),
                                                           now: frameNow,
                                                           gridPosition: CursorGridPosition(col: cursorCol, row: cursorRow))
                    }
                }
            }
        } else {
            if opaqueChanged {
                layer.isOpaque = previousOpaque
            }
            if colorspaceChanged {
                layer.colorspace = previousColorspace
            }
            needsRender = true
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

    private var hasActiveSelection: Bool {
        renderer.snapshot.valid && renderer.snapshot.cells.contains {
            ($0.flags & CellFlag.selected) != 0
                && ($0.flags & (CellFlag.searchFocus | CellFlag.searchMatch)) == 0
        }
    }

    func clearTransientCopyPulseSpans() {
        transientCopyPulseSpans = []
        transientCopyPulseGridSize = nil
    }

    /// Captures selected cell spans (or yanked line range for `Y`) so the copy pulse
    /// animates cleanly even after Rust clears Copy Mode selection on yank.
    func captureTransientCopyPulseSpans(from state: CopyModeState?) {
        guard renderer.snapshot.valid else { return }
        let cols = renderer.snapshot.cols
        let rows = renderer.snapshot.rows
        guard cols > 0, rows > 0, renderer.snapshot.cells.count == cols * rows else { return }
        var captured: [CopyPulseSpan] = []
        for r in 0..<rows {
            var runStart = -1
            for c in 0...cols {
                let isSel: Bool
                if c < cols {
                    let flags = renderer.snapshot.cells[r * cols + c].flags
                    isSel = (flags & CellFlag.selected) != 0
                        && (flags & (CellFlag.searchFocus | CellFlag.searchMatch)) == 0
                } else {
                    isSel = false
                }
                if isSel {
                    if runStart < 0 { runStart = c }
                } else if runStart >= 0 {
                    captured.append(CopyPulseSpan(row: r, startCol: runStart, endCol: c))
                    runStart = -1
                }
            }
        }
        if captured.isEmpty, let state {
            let vrow = state.cursorRow - state.viewportTopRow
            if vrow >= 0, vrow < rows {
                let startCol = max(0, min(cols - 1, state.cursorCol))
                var lastNonBlank = startCol
                for c in startCol..<cols {
                    let ch = renderer.snapshot.cells[vrow * cols + c].ch
                    if ch != 0 && ch != 0x20 {
                        lastNonBlank = c
                    }
                }
                captured.append(CopyPulseSpan(row: vrow, startCol: startCol, endCol: min(cols, lastNonBlank + 1)))
            }
        }
        transientCopyPulseSpans = captured
        transientCopyPulseGridSize = captured.isEmpty ? nil : (cols, rows)
    }

    /// Brief glossy specular highlight sweep across the active selection on copy.
    func triggerCopyPulse(at now: CFTimeInterval = CACurrentMediaTime()) {
        let reduceMotion = reduceMotionOverrideForTesting ?? Motion.reduced
        guard !isDetached, config.copyPulse, !reduceMotion,
              hasActiveSelection || !transientCopyPulseSpans.isEmpty else {
            transientCopyPulseSpans = []
            transientCopyPulseGridSize = nil
            return
        }
        copyPulseStart = now
        needsRender = true
        wakeLink()
    }

    var isCopyPulseActiveForTesting: Bool { copyPulseStart > 0 }
    var isFrameLinkPausedForTesting: Bool { frameLink?.isPaused ?? true }
    var isSubscribedForTesting: Bool { subscribed }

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
}
