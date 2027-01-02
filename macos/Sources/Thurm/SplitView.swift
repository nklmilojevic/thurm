import AppKit

/// The content of one tab: terminal views laid out according to a split tree, with draggable
/// dividers. Also hosts the find bar overlay.
@MainActor
final class TabContentView: NSView {
    weak var tab: TabItem?
    private weak var _controller: TerminalWindowController?
    var controller: TerminalWindowController? {
        get { tab?.windowController ?? _controller }
        set { _controller = newValue }
    }

    var root: SplitNode {
        didSet { surfacesChanged(from: oldValue.surfaces + floating.map(\.surfaceKey)) }
    }
    private(set) var views: [PaneKey: TerminalView] = [:]
    private(set) var browserControllers: [String: BrowserPaneController] = [:]
    private(set) var blockControllers: [PluginBlockKey: PluginBlockPaneController] = [:]
    private nonisolated(unsafe) var blockClickMonitor: Any?
    private var headers: [SurfaceKey: PaneHeader] = [:]
    private(set) var chatPanes: Set<PaneKey> = []
    private(set) var explicitTerminalPanes: Set<PaneKey> = []
    private(set) var explicitChatPanes: Set<PaneKey> = []
    private var chatControllers: [PaneKey: AgentChatPaneController] = [:]
    private var chatDrawerOpenPanes: Set<PaneKey> = []
    private var chatDrawerRatios: [PaneKey: CGFloat] = [:]
    private var chatDrawerDividers: [PaneKey: ChatTerminalDrawerDividerView] = [:]
    private var draggingChatDrawerPane: PaneKey?
    private let backdrop = SplitBackdrop()
    private let chrome = CardChrome()
    /// `window.active_pane_border` without pane headers: the ring around the focused pane (the
    /// cards draw their own).
    private let focusRing = FocusRing()
    private(set) var focusedSurface: SurfaceKey
    var focusedPane: PaneKey {
        if case .pane(let key) = focusedSurface { return key }
        if let tiled = root.panes.first { return tiled }
        if let floatingPane = floating.compactMap(\.target.paneKey).first { return floatingPane }
        if let bid = focusedSurface.browserID, let paired = BrowserManager.shared.specs[bid]?.pairedPaneKey {
            return paired
        }
        return .local(0)
    }

    /// Tab-level target for Copy Session Link: only returns a terminal pane actually contained in
    /// this tab (never a browser preview's stale `pairedPaneKey` or sentinel pane 0).
    var sessionLinkPane: PaneKey? {
        let candidate = focusedPane
        guard paneIds.contains(candidate),
              ExternalRoute.sessionURL(for: candidate) != nil else {
            return nil
        }
        return candidate
    }
    /// How many times the focus went to another pane.
    private(set) var focusMoves = 0
    var zoomedSurface: SurfaceKey?
    var zoomedPane: PaneKey? {
        get { zoomedSurface?.paneKey }
        set { zoomedSurface = newValue.map { .pane($0) } }
    }
    /// Panes and browser surfaces floating above the splits, back to front (see FloatingPanes.swift).
    var floating: [FloatingCard] = [] {
        didSet { surfacesChanged(from: root.surfaces + oldValue.map(\.surfaceKey)) }
    }
    /// The cards are hidden (their programs keep running) until shown again.
    var floatingHidden = false
    /// The cards on screen: none while hidden, and never the minimized ones.
    var shownCards: [FloatingCard] { floatingHidden ? [] : floating.filter { !$0.minimized } }
    /// Tracks stable wait-start timestamps for this tab's urgency-sorted minimized floating pane chips.
    private(set) var parkedWaitTracker = ParkedPaneWaitTracker()
    let minimizedBar = MinimizedCardsBar()
    /// The chips of minimized cards dragged out of the row, by surface.
    var placedSurfaceChips: [SurfaceKey: MinimizedCardChip] = [:]
    var placedChips: [PaneKey: MinimizedCardChip] {
        var out: [PaneKey: MinimizedCardChip] = [:]
        for (k, v) in placedSurfaceChips {
            if case .pane(let pk) = k { out[pk] = v }
        }
        return out
    }
    /// Each card's fill and outline, by surface.
    private var cardParts: [SurfaceKey: (back: FloatingCardBack, rim: FloatingCardRim)] = [:]
    /// The surface of the splits focused last: where they split while a card has the focus.
    private var lastTiledSurfaceFocus: SurfaceKey?
    /// Where docked surfaces floated, for when they float again.
    var floatedFrames: [SurfaceKey: CGRect] = [:]
    /// Closing surfaces that were cards: they shrink in place instead of into a split edge.
    private var leavingCards: Set<SurfaceKey> = []
    let dockIndicator = DockIndicator()
    /// A card whose edges a drag is moving: the edges, and its rectangle and the pointer at the
    /// start.
    var resizing: (surface: SurfaceKey, edges: FloatingEdges, start: CGRect, from: NSPoint)?

    private(set) var findBar: FindBar?
    private(set) var findBarOwnerPane: PaneKey?
    private var noticeBadges: [NoticeBadge] = []
    private(set) var pinnedOutputCards: [PinnedOutputCardModel] = []
    private var pinnedOutputViews: [UUID: PinnedOutputCardView] = [:]
    var dragging: SplitDivider?
    var isInteractivelyResizing: Bool { dragging != nil || resizing != nil || draggingChatDrawerPane != nil }
    /// Surface rectangles where a layout move (zoom, a surface opening or closing) started;
    /// `layoutProgress` eases them to the layout.
    private var motionFrom: [SurfaceKey: CGRect] = [:]
    private var layoutProgress = Tween(1)
    /// The time `layoutPanes` lays out for while a move is recorded (see `playMove`).
    private var layoutClock: CFTimeInterval?
    /// Layers playing the move's frames, and which move that is.
    private var movingLayers: [CALayer] = []
    private var moveGeneration = 0
    /// Surfaces opening in the current move, from the split edge they grow out of.
    private var entering: [SurfaceKey: CGRect] = [:]
    /// Surfaces closing in the current move: their views (detached, showing their last frame) and
    /// headers, and the split edge they shrink into. They go once the move settles.
    private var leaving: [SurfaceKey: (view: NSView, header: PaneHeader?, to: CGRect)] = [:]
    /// Path of the divider under the pointer or being dragged, and how far its highlight has
    /// eased in.
    /// Highlighted divider & hover header reveal state.
    private var highlightedPath: [Bool]?
    private var dividerEmphasis = Tween(0)
    private let dividerMotion = MotionDriver()
    var isDividerMotionActiveForTesting: Bool { dividerMotion.isActiveForTesting }
    var isLayoutMoveInProgressForTesting: Bool {
        !motionFrom.isEmpty || !leaving.isEmpty || !movingLayers.isEmpty
    }
    private(set) var hoveredHeaderSurface: SurfaceKey?
    var hoveredHeaderPane: PaneKey? { hoveredHeaderSurface?.paneKey }
    var lastHoverPointerPoint: NSPoint?

    static let gap: CGFloat = 1
    /// With pane headers, splits are rounded cards this far apart (and from the window edges):
    /// `window.pane_gap`.
    private var cardGap: CGFloat { SessionManager.shared.config.paneGap }
    static let cardRadius: CGFloat = ChromeRadius.pane

    /// With vertical tabs and `window.pane_headers == "always"`, the panes run the full height of
    /// the window under the (empty) titlebar: each pane's header takes the place of the window title.
    var fullHeight: Bool {
        let cfg = SessionManager.shared.config
        return cfg.paneHeaders == .always && controller?.tabSplit != nil
    }

    /// Persistent pane headers show while more than one surface is on screen (`window.pane_headers == "always"`),
    /// and always in `fullHeight` mode or under the horizontal tab strip.
    var showsHeaders: Bool {
        SessionManager.shared.config.paneHeaders == .always
            && ((zoomedSurface == nil && root.surfaces.count > 1) || fullHeight
                || (window as? TerminalWindow)?.tabStrip != nil)
    }

    /// Where the split tree lays out, and the space between its panes.
    var splitArea: NSRect {
        guard showsHeaders else { return paneArea }
        var area = paneArea.insetBy(dx: cardGap, dy: cardGap)
        // The top headers' text lines up with the traffic lights.
        if fullHeight, let close = window?.standardWindowButton(.closeButton), close.superview != nil {
            let lights = convert(close.bounds, from: close).midY
            let top = max(paneArea.minY + cardGap, lights - 1 - PaneHeader.height / 2)
            area.size.height += area.minY - top
            area.origin.y = top
        }
        return area
    }
    var splitGap: CGFloat { showsHeaders ? cardGap : Self.gap }

    private var isMoving: Bool { !layoutProgress.isFinished(at: CACurrentMediaTime()) }

    /// The moment the layout is for: a frame of a move being recorded, else the end of the move
    /// in progress (Core Animation shows the frames on the way, and the layers hold where they
    /// end up), else now.
    private var layoutTime: CFTimeInterval {
        if let layoutClock { return layoutClock }
        let now = CACurrentMediaTime()
        return layoutProgress.isFinished(at: now) ? now : layoutProgress.end
    }

    var visibleSurfaceFrames: [(SurfaceKey, CGRect)] { frames(at: layoutTime) }
    var visibleFrames: [(PaneKey, CGRect)] {
        visibleSurfaceFrames.compactMap { id, rect in
            guard case .pane(let pk) = id else { return nil }
            return (pk, rect)
        }
    }

    /// Each visible surface's rectangle at `now`: its card with headers, else its whole view. During
    /// a layout move, the rectangles on the way from where the surfaces were.
    private func frames(at now: CFTimeInterval) -> [(SurfaceKey, CGRect)] {
        let targets = targetFrames
        guard !layoutProgress.isFinished(at: now) else { return targets }
        let t = CGFloat(layoutProgress.value(at: now))
        let moving = targets.map { id, rect in
            (id, SplitLayoutGeometry.blend(motionFrom[id] ?? entering[id] ?? motionFrom.values.first ?? rect, rect, t))
        }
        // Surfaces hidden by a zoom hold their old rectangles until it settles; closing ones
        // shrink into their split edge.
        let held = motionFrom.filter { id, _ in leaving[id] == nil && !targets.contains { $0.0 == id } }
        let closing = leaving.compactMap { id, item in
            motionFrom[id].map { (id, SplitLayoutGeometry.blend($0, item.to, t)) }
        }
        return moving + held.map { ($0.key, $0.value) } + closing
    }

    /// How much of a surface's content shows during a layout move: opening surfaces fade in, closing
    /// ones fade out (see `Motion.crossFade`).
    private func contentOpacity(_ id: SurfaceKey, at now: CFTimeInterval) -> CGFloat {
        guard !layoutProgress.isFinished(at: now) else { return 1 }
        let t = layoutProgress.value(at: now)
        if entering[id] != nil { return CGFloat(Motion.crossFade(t, appearing: true)) }
        if leaving[id] != nil { return CGFloat(Motion.crossFade(t, appearing: false)) }
        return 1
    }

    var targetFrames: [(SurfaceKey, CGRect)] {
        let tiled = zoomedSurface.map { [($0, showsHeaders ? splitArea : paneArea)] }
            ?? root.surfaceFrames(in: splitArea, gap: splitGap)
        return tiled + shownCards.map { ($0.surfaceKey, cardRect($0)) }
    }

    /// Where cards go: the tab below the titlebar, clear of its edges.
    var floatArea: NSRect {
        let inset = safeAreaInsets
        return NSRect(x: bounds.minX + inset.left, y: bounds.minY + inset.top,
                      width: max(0, bounds.width - inset.left - inset.right),
                      height: max(0, bounds.height - inset.top - inset.bottom)).insetBy(dx: 8, dy: 8)
    }

    /// The cell size and grid padding of this tab's terminals, in points. One font and one
    /// padding for all of them, so a card placed in cells counts in its anchor's cells and is
    /// sized in the same ones.
    var gridMetrics: (cell: CGSize, padding: CGPoint)? {
        TerminalView.gridMetrics(scale: window?.backingScaleFactor ?? NSScreen.main?.backingScaleFactor ?? 2)
    }

    /// The least `card` keeps to while dragged or resized: a card placed in cells, 2 columns by 1
    /// row of its terminal; others, `FloatingGeometry.minSize`.
    func minCardSize(_ card: FloatingCard) -> CGSize {
        guard card.cells != nil, let m = gridMetrics else { return card.minSize }
        return FloatingGeometry.cellMinSize(cell: m.cell, padding: m.padding)
    }

    /// A card's rectangle; zoomed, the space a zoomed pane of the splits takes. A card placed in
    /// cells keeps its terminal's size in cells, whatever the tab's size.
    private func cardRect(_ card: FloatingCard) -> CGRect {
        if card.zoomed { return showsHeaders ? splitArea : paneArea }
        if let cells = card.cells, let m = gridMetrics {
            return FloatingGeometry.rect(card.frame, cells: cells, cell: m.cell, padding: m.padding, in: floatArea)
        }
        return FloatingGeometry.rect(card.frame, in: floatArea, minSize: card.minSize)
    }

    /// The cards' rectangles as laid out now, back to front.
    var cardFrames: [(SurfaceKey, CGRect)] {
        let frames = Dictionary(visibleSurfaceFrames, uniquingKeysWith: { first, _ in first })
        return shownCards.compactMap { card in frames[card.surfaceKey].map { (card.surfaceKey, $0) } }
    }

    init(root: SplitNode, focused: PaneKey, zoomed: PaneKey?, floating: [FloatingPane] = [],
         floatingBrowsers: [FloatingBrowser] = [], floatingPluginBlocks: [FloatingPluginBlock] = [],
         floatingOrder: [FloatingSurfaceRef]? = nil,
         floatingHidden: Bool = false, focusedBrowser: String? = nil, zoomedBrowser: String? = nil,
         focusedPluginBlock: String? = nil, focusedPluginBlockHost: String? = nil,
         zoomedPluginBlock: String? = nil, zoomedPluginBlockHost: String? = nil) {
        self.root = root
        let tiledSurfaces = root.surfaces
        var seen = Set(tiledSurfaces)
        let paneCards = floating.filter { seen.insert(.pane($0.pane)).inserted }.map(FloatingCard.init)
        let browserCards = floatingBrowsers.filter { seen.insert(.browser($0.id)).inserted }.map(FloatingCard.init)
        let blockCards = floatingPluginBlocks.filter { seen.insert(.pluginBlock($0.key)).inserted }.map(FloatingCard.init)
        let defaultCards = paneCards + browserCards + blockCards
        var initialCards: [FloatingCard]
        if let floatingOrder, !floatingOrder.isEmpty {
            let byKey = Dictionary(defaultCards.map { ($0.surfaceKey, $0) }, uniquingKeysWith: { first, _ in first })
            var ordered: [FloatingCard] = []
            var placed = Set<SurfaceKey>()
            for ref in floatingOrder {
                let key = ref.surfaceKey
                if let card = byKey[key], placed.insert(key).inserted {
                    ordered.append(card)
                }
            }
            for card in defaultCards where placed.insert(card.surfaceKey).inserted {
                ordered.append(card)
            }
            initialCards = ordered
        } else {
            initialCards = defaultCards
        }
        let initialFloatingHidden = floatingHidden && !initialCards.isEmpty
        // Hidden and minimized cards don't take the focus.
        if initialFloatingHidden { seen = Set(tiledSurfaces) }
        for card in initialCards where card.minimized { seen.remove(card.surfaceKey) }
        let resolveBlockKey: (String, String?, [PluginBlockSpec]) -> PluginBlockKey? = { id, host, specs in
            if let host {
                let target = PluginBlockKey(host: host, id: id)
                return specs.first(where: { $0.key == target })?.key
            }
            return specs.first(where: { $0.id == id && $0.effectiveHost == localHost })?.key
                ?? specs.first(where: { $0.id == id })?.key
        }
        let initialFocus: SurfaceKey
        if let fpb = focusedPluginBlock,
           let key = resolveBlockKey(fpb, focusedPluginBlockHost, initialCards.compactMap(\.pluginBlockSpec) + root.pluginBlocks),
           seen.contains(.pluginBlock(key)) {
            initialFocus = .pluginBlock(key)
        } else if let fb = focusedBrowser, seen.contains(.browser(fb)) {
            initialFocus = .browser(fb)
        } else if seen.contains(.pane(focused)) {
            initialFocus = .pane(focused)
        } else {
            initialFocus = tiledSurfaces.first ?? .pane(focused)
        }
        if !initialFloatingHidden,
           let i = initialCards.firstIndex(where: { $0.surfaceKey == initialFocus }),
           i != initialCards.count - 1 {
            initialCards.append(initialCards.remove(at: i))
        }
        self.floating = initialCards
        self.floatingHidden = initialFloatingHidden
        self.focusedSurface = initialFocus
        self.lastTiledSurfaceFocus = tiledSurfaces.contains(initialFocus) ? initialFocus : tiledSurfaces.first
        if let zpb = zoomedPluginBlock,
           let key = resolveBlockKey(zpb, zoomedPluginBlockHost, root.pluginBlocks),
           root.containsSurface(.pluginBlock(key)) {
            self.zoomedSurface = .pluginBlock(key)
        } else if let zb = zoomedBrowser, root.containsBrowser(zb) {
            self.zoomedSurface = .browser(zb)
        } else if let z = zoomed, root.contains(z) {
            self.zoomedSurface = .pane(z)
        } else {
            self.zoomedSurface = nil
        }
        super.init(frame: NSRect(x: 0, y: 0, width: 800, height: 600))
        autoresizingMask = [.width, .height]
        addSubview(backdrop)
        addSubview(chrome)
        addSubview(focusRing)
        addSubview(dockIndicator)
        addSubview(minimizedBar)
        minimizedBar.onRestoreSurface = { [weak self] surface in self?.focusSurface(surface) }
        minimizedBar.onPressSurface = { [weak self] surface, event in self?.trackChipDragSurface(surface, from: event) ?? false }
        registerForDraggedTypes([TabSidebarViewController.dragType])
        syncViews()
        setNotices(Notices.shared.current)
    }

    required init?(coder: NSCoder) {
        fatalError("init(coder:) is not supported")
    }

    deinit {
        if let blockClickMonitor {
            NSEvent.removeMonitor(blockClickMonitor)
        }
    }

    override func viewDidMoveToWindow() {
        super.viewDidMoveToWindow()
        updateBlockClickMonitor()
    }

    private func updateBlockClickMonitor() {
        let needed = window != nil && !blockControllers.isEmpty
        if needed, blockClickMonitor == nil {
            blockClickMonitor = NSEvent.addLocalMonitorForEvents(matching: [.leftMouseDown, .rightMouseDown]) { [weak self] event in
                MainActor.assumeIsolated {
                    self?.handleBlockMouseDown(event)
                }
                return event
            }
        } else if !needed, let monitor = blockClickMonitor {
            NSEvent.removeMonitor(monitor)
            blockClickMonitor = nil
        }
    }

    private func handleBlockMouseDown(_ event: NSEvent) {
        guard let window, event.window === window, !blockControllers.isEmpty else { return }
        let inSuper = superview?.convert(event.locationInWindow, from: nil) ?? event.locationInWindow
        guard let hit = hitTest(inSuper) else { return }
        for (key, ctrl) in blockControllers where !ctrl.view.isHidden && hit.isDescendant(of: ctrl.view) {
            if focusedSurface != .pluginBlock(key) {
                setFocusedSurface(.pluginBlock(key))
            }
            break
        }
    }

    override var isFlipped: Bool { true }

    /// The tab's panes: those of the splits, then the floating ones.
    var paneIds: [PaneKey] { root.panes + floating.compactMap(\.target.paneKey) }
    /// The tab's browser surface IDs: those of the splits, then the floating ones.
    var browserIds: [String] { root.browsers.map(\.id) + floating.compactMap(\.browserSpec?.id) }
    var pluginBlockKeys: [PluginBlockKey] { root.pluginBlocks.map(\.key) + floating.compactMap(\.pluginBlockSpec?.key) }
    /// All surfaces in this tab: splits, then floating cards.
    var surfaceIds: [SurfaceKey] { root.surfaces + floating.map(\.surfaceKey) }

    private func surfacesChanged(from old: [SurfaceKey]) {
        let oldPanes = old.compactMap(\.paneKey)
        let nowPanes = paneIds
        if Set(oldPanes) != Set(nowPanes) {
            SessionManager.shared.tabHistory.tabChanged(from: oldPanes, to: nowPanes)
            SessionManager.shared.invalidateLiveTabIndex()
        } else if Set(old) != Set(surfaceIds) {
            SessionManager.shared.invalidateLiveTabIndex()
        }
    }
    var isEmpty: Bool { views.isEmpty && browserControllers.isEmpty && blockControllers.isEmpty }
    var focusedView: TerminalView? {
        if case .pane(let key) = focusedSurface { return views[key] }
        return nil
    }
    var focusedBrowserController: BrowserPaneController? {
        if case .browser(let id) = focusedSurface { return browserControllers[id] }
        return nil
    }

    func isFloatingSurface(_ surface: SurfaceKey) -> Bool { floating.contains { $0.surfaceKey == surface } }
    func isFloating(_ pane: PaneKey) -> Bool { isFloatingSurface(.pane(pane)) }
    func isMinimizedSurface(_ surface: SurfaceKey) -> Bool { floating.contains { $0.surfaceKey == surface && $0.minimized } }
    func isMinimized(_ pane: PaneKey) -> Bool { isMinimizedSurface(.pane(pane)) }
    func isCardHiddenSurface(_ surface: SurfaceKey) -> Bool { isFloatingSurface(surface) && (floatingHidden || isMinimizedSurface(surface)) }
    func isCardHidden(_ pane: PaneKey) -> Bool { isCardHiddenSurface(.pane(pane)) }
    func containsSurface(_ surface: SurfaceKey) -> Bool { root.containsSurface(surface) || isFloatingSurface(surface) }
    func contains(_ pane: PaneKey) -> Bool { containsSurface(.pane(pane)) }
    func containsBrowser(_ id: String) -> Bool { containsSurface(.browser(id)) }
    func containsPluginBlock(_ id: String, host: HostId? = nil) -> Bool {
        if let host {
            let key = PluginBlockKey(host: host, id: id)
            return containsSurface(.pluginBlock(key))
        }
        return root.pluginBlocks.contains { $0.id == id }
            || floating.compactMap(\.pluginBlockSpec).contains { $0.id == id }
    }
    /// Whether `surface` can float: a surface of the splits, which keep another.
    func canFloatSurface(_ surface: SurfaceKey) -> Bool { root.containsSurface(surface) && root.surfaces.count > 1 }
    func canFloat(_ pane: PaneKey) -> Bool { canFloatSurface(.pane(pane)) }

    /// Panes currently on screen (all panes, or only the zoomed one and the floating ones).
    var visiblePaneIds: [PaneKey] {
        visibleSurfaceIds.compactMap(\.paneKey)
    }

    /// Surfaces currently on screen (all tiled, or only zoomed, plus shown floating cards).
    var visibleSurfaceIds: [SurfaceKey] {
        (zoomedSurface.map { [$0] } ?? root.surfaces) + shownCards.map(\.surfaceKey)
    }

    var hasMultipleVisiblePanes: Bool { visibleSurfaceIds.count > 1 }

    // MARK: View management

    /// Creates views for new surfaces and removes views of surfaces no longer in the tree. With
    /// `keepingClosed`, the views of removed surfaces stay on screen in `leaving` for a layout move
    /// to close (the move fills in where they shrink to).
    private func syncViews(keepingClosed: Bool = false) {
        let ids = Set(paneIds)
        for (id, view) in views where !ids.contains(id) {
            teardownChat(for: id, clearExplicit: true)
            view.detach()
            views.removeValue(forKey: id)
            let surface = SurfaceKey.pane(id)
            let header = headers.removeValue(forKey: surface)
            if keepingClosed {
                leaving[surface] = (view, header, .zero)
            } else {
                view.removeFromSuperview()
                header?.removeFromSuperview()
            }
        }
        for id in Array(chatControllers.keys) where !ids.contains(id) {
            teardownChat(for: id, clearExplicit: true)
        }
        var addedPanes: [PaneKey] = []
        for id in paneIds where views[id] == nil {
            let view = TerminalView(pane: id)
            view.onSurfaceDrawn = { [weak self] in self?.updateBackdrop() }
            views[id] = view
            addSubview(view, positioned: .below, relativeTo: chrome)
            addedPanes.append(id)
        }
        for id in addedPanes {
            syncAgentChatMode(for: id, info: SessionManager.shared.panes[id])
        }

        let allBrowserSpecs = root.browsers + floating.compactMap(\.browserSpec)
        let activeBrowserIDs = Set(allBrowserSpecs.map(\.id))
        for (bid, ctrl) in browserControllers where !activeBrowserIDs.contains(bid) {
            browserControllers.removeValue(forKey: bid)
            let surface = SurfaceKey.browser(bid)
            let header = headers.removeValue(forKey: surface)
            if keepingClosed {
                leaving[surface] = (ctrl.view, header, .zero)
            } else {
                ctrl.view.removeFromSuperview()
                header?.removeFromSuperview()
            }
        }
        for spec in allBrowserSpecs where browserControllers[spec.id] == nil {
            BrowserManager.shared.reconcileSpecFromLayout(spec)
            let ctrl = BrowserManager.shared.ensureController(for: spec)
            browserControllers[spec.id] = ctrl
            if ctrl.view.superview !== self {
                ctrl.view.removeFromSuperview()
                addSubview(ctrl.view, positioned: .below, relativeTo: chrome)
            }
        }

        let allBlockSpecs = root.pluginBlocks + floating.compactMap(\.pluginBlockSpec)
        let activeBlockKeys = Set(allBlockSpecs.map(\.key))
        for (key, ctrl) in blockControllers where !activeBlockKeys.contains(key) {
            blockControllers.removeValue(forKey: key)
            let surface = SurfaceKey.pluginBlock(key)
            let header = headers.removeValue(forKey: surface)
            if keepingClosed {
                leaving[surface] = (ctrl.view, header, .zero)
            } else {
                ctrl.view.removeFromSuperview()
                header?.removeFromSuperview()
            }
        }
        for spec in allBlockSpecs where blockControllers[spec.key] == nil {
            let initial = Extensions.shared.pluginBlock(id: spec.id, host: spec.effectiveHost)
            let unavailable = initial == nil && Extensions.shared.hasLoadedBlocks(host: spec.effectiveHost)
            let ctrl = PluginBlockPaneController(
                spec: spec,
                initialInfo: initial,
                initiallyUnavailable: unavailable
            )
            ctrl.onClose = { blockId in
                SessionManager.shared.removePluginBlockFromUI(id: blockId, host: spec.effectiveHost)
            }
            ctrl.onDismissUnavailable = { blockId in
                SessionManager.shared.dismissUnavailablePluginBlock(id: blockId, host: spec.effectiveHost)
            }
            blockControllers[spec.key] = ctrl
            if ctrl.view.superview !== self {
                ctrl.view.removeFromSuperview()
                addSubview(ctrl.view, positioned: .below, relativeTo: chrome)
            }
        }
        updateBlockClickMonitor()

        for (id, parts) in cardParts where !isFloatingSurface(id) && !(keepingClosed && leaving[id] != nil) {
            parts.back.removeFromSuperview()
            parts.rim.removeFromSuperview()
            cardParts.removeValue(forKey: id)
        }
        for card in floating where cardParts[card.surfaceKey] == nil {
            let parts = (back: FloatingCardBack(), rim: FloatingCardRim())
            addSubview(parts.back)
            addSubview(parts.rim)
            cardParts[card.surfaceKey] = parts
        }
        restack()
        needsLayout = true
        updateBackdrop()
    }

    private func surfaceView(for surface: SurfaceKey) -> NSView? {
        switch surface {
        case .pane(let key): return views[key]
        case .browser(let id): return browserControllers[id]?.view
        case .pluginBlock(let key): return blockControllers[key]?.view
        }
    }

    /// Orders the subviews: the splits under their chrome, then the cards back to front (each
    /// its fill, terminal/browser, header and outline), the dock indicator, and overlays (find bar,
    /// notices) on top. Sorted in place: a view being clicked is never taken out of the window.
    func restack() {
        var rank: [ObjectIdentifier: Int] = [:]
        func set(_ view: NSView?, _ r: Int) { if let view { rank[ObjectIdentifier(view)] = r } }
        for (i, view) in subviews.enumerated() { rank[ObjectIdentifier(view)] = 100_000 + i }
        set(backdrop, 0)
        let browserViewSet = Set(browserControllers.values.map { ObjectIdentifier($0.view) })
        let blockViewSet = Set(blockControllers.values.map { ObjectIdentifier($0.view) })
        for (i, view) in subviews.enumerated() where view is TerminalView || browserViewSet.contains(ObjectIdentifier(view)) || blockViewSet.contains(ObjectIdentifier(view)) {
            set(view, 100 + i)
        }
        for (i, view) in subviews.enumerated() where view is AgentChatHostView {
            set(view, 150 + i)
        }
        for (i, view) in subviews.enumerated() where view is ChatTerminalDrawerDividerView {
            set(view, 175 + i)
        }
        for (i, view) in subviews.enumerated() where view is PaneHeader {
            set(view, 200 + i)
        }
        set(chrome, 10_000)
        set(focusRing, 10_001)
        let sortedLeaving = leavingCards.sorted {
            switch ($0, $1) {
            case (.pane(let a), .pane(let b)): return a.id < b.id
            case (.browser(let a), .browser(let b)): return a < b
            case (.pluginBlock(let a), .pluginBlock(let b)):
                return (a.effectiveHost, a.id) < (b.effectiveHost, b.id)
            case (.pane, _): return true
            case (_, .pane): return false
            case (.browser, .pluginBlock): return true
            case (.pluginBlock, .browser): return false
            }
        }
        let cards = floating.map(\.surfaceKey) + sortedLeaving
        for (i, id) in cards.enumerated() {
            let base = 20_000 + i * 6
            set(cardParts[id]?.back, base)
            set(surfaceView(for: id) ?? leaving[id]?.view, base + 1)
            if case .pane(let pk) = id {
                set(chatControllers[pk]?.view, base + 2)
                set(chatDrawerDividers[pk], base + 3)
            }
            set(headers[id] ?? leaving[id]?.header, base + 4)
            set(cardParts[id]?.rim, base + 5)
        }
        for (i, card) in pinnedOutputCards.enumerated() {
            set(pinnedOutputViews[card.id], 25_000 + i)
        }
        set(minimizedBar, 40_000)
        for chip in placedSurfaceChips.values { set(chip, 40_001) }
        if let overlay = controller?.cursorEffectOverlayIfLoaded, overlay.superview === self {
            set(overlay, 49_000)
        }
        set(dockIndicator, 50_000)
        if let waitingOverlay = controller?.waitingAgentOverlayIfLoaded, waitingOverlay.superview === self {
            set(waitingOverlay, 55_000)
        }
        withUnsafeMutablePointer(to: &rank) { ranks in
            sortSubviews({ a, b, context in
                let ranks = context!.assumingMemoryBound(to: [ObjectIdentifier: Int].self).pointee
                let (x, y) = (ranks[ObjectIdentifier(a)] ?? 0, ranks[ObjectIdentifier(b)] ?? 0)
                return x < y ? .orderedAscending : x > y ? .orderedDescending : .orderedSame
            }, context: ranks)
        }
    }

    override func layout() {
        super.layout()
        layoutPanes()
    }

    override func setFrameSize(_ newSize: NSSize) {
        let resized = newSize != frame.size
        super.setFrameSize(newSize)
        // A move's frames were laid out for the old size: settle it at the new one.
        if resized && isMoving { finishLayoutMove() }
        layoutPanes()
    }

    /// Forwards pointer coordinates (in window space) from either `TabContentView` or child
    /// `TerminalView`s to drive `window.pane_headers = "hover"`.
    func handlePointerMoved(inWindow windowPoint: NSPoint) {
        let local = convert(windowPoint, from: nil)
        lastHoverPointerPoint = bounds.contains(local) ? local : nil
        updateHeaderHover(at: lastHoverPointerPoint)
    }

    /// Consistent single-pane rule matching `showsHeaders`: hover headers appear on split panes,
    /// sidebar-tab windows, or native tab-strip windows.
    var allowsHoverHeaders: Bool {
        (zoomedSurface == nil && root.surfaces.count > 1)
            || controller?.tabSplit != nil
            || (window as? TerminalWindow)?.tabStrip != nil
    }

    func partitionVisibleFrames() -> (tiled: [(SurfaceKey, CGRect)], occluding: [CGRect]) {
        let frames = visibleSurfaceFrames
        let tiledKeys = Set(root.surfaces)
        let shownCardKeys = Set(shownCards.map(\.surfaceKey))
        var tiled: [(SurfaceKey, CGRect)] = []
        var occluding: [CGRect] = []
        tiled.reserveCapacity(tiledKeys.count)
        for (id, rect) in frames {
            if shownCardKeys.contains(id) {
                occluding.append(rect)
            } else if tiledKeys.contains(id) {
                tiled.append((id, rect))
            }
        }
        if let bar = findBar, !bar.isHidden { occluding.append(bar.frame) }
        if !minimizedBar.isHidden { occluding.append(minimizedBar.frame) }
        for chip in placedSurfaceChips.values where !chip.isHidden { occluding.append(chip.frame) }
        for card in pinnedOutputCards {
            if let view = pinnedOutputViews[card.id], !view.isHidden {
                occluding.append(view.frame)
            }
        }
        return (tiled, occluding)
    }

    /// Evaluates hover-reveal pane headers at `localPoint` (in `TabContentView` coordinates).
    func updateHeaderHover(at localPoint: CGPoint?) {
        let mode = SessionManager.shared.config.paneHeaders
        guard mode == .hover else {
            if hoveredHeaderSurface != nil {
                hoveredHeaderSurface = nil
                layoutPanes()
            }
            return
        }
        let (tiled, occluding) = partitionVisibleFrames()
        let suppressed = CommandPalette.shared.isVisible || MenuTrackingMonitor.shared.isTracking
        let next = PaneHeaderHoverPolicy.hoveredPane(
            mode: mode,
            point: localPoint,
            tiledFrames: tiled,
            occludingFrames: occluding,
            currentHovered: hoveredHeaderSurface,
            headerHeight: PaneHeader.height,
            allowsHover: allowsHoverHeaders,
            isSuppressed: suppressed
        )
        guard next != hoveredHeaderSurface else { return }
        hoveredHeaderSurface = next
        layoutPanes()
    }

    /// Test helper: the active header view for `pane` if visible on screen.
    func headerForTesting(_ pane: PaneKey) -> PaneHeader? {
        guard let h = headers[.pane(pane)], !h.isHidden else { return nil }
        return h
    }

    func headerForTesting(surface: SurfaceKey) -> PaneHeader? {
        guard let h = headers[surface], !h.isHidden else { return nil }
        return h
    }

    override func hitTest(_ point: NSPoint) -> NSView? {
        let local = convert(point, from: superview)
        if let bar = findBar, !bar.isHidden, bar.frame.contains(local) {
            return super.hitTest(point)
        }
        if !minimizedBar.isHidden, minimizedBar.frame.contains(local) {
            return super.hitTest(point)
        }
        if placedSurfaceChips.values.contains(where: { !$0.isHidden && $0.frame.contains(local) }) {
            return super.hitTest(point)
        }
        if pinnedOutputCards.contains(where: { card in
            guard let view = pinnedOutputViews[card.id], !view.isHidden else { return false }
            return view.frame.contains(local)
        }) {
            return super.hitTest(point)
        }
        if let overlay = controller?.waitingAgentOverlayIfLoaded,
           overlay.superview === self,
           !overlay.isHidden,
           overlay.frame.contains(local) {
            return super.hitTest(point)
        }
        if cardEdges(at: local) != nil || dividerAt(local) != nil {
            return self
        }
        return super.hitTest(point)
    }

    /// Safe-area insets of the destination host used while pre-sizing a detached
    /// `TabContentView` right before `addSubview`, so terminals compute their exact
    /// final grid size on `viewDidMoveToWindow()` instead of sending a spurious
    /// titlebar-less resize first.
    var preMountSafeAreaInsets: NSEdgeInsets?

    /// `bounds` minus the safe-area insets (the titlebar and tab bar sit on top of the rest).
    var paneArea: NSRect {
        var inset = window != nil ? safeAreaInsets : (preMountSafeAreaInsets ?? safeAreaInsets)
        if fullHeight { inset.top = 0 }
        return NSRect(x: bounds.minX + inset.left, y: bounds.minY + inset.top,
                      width: max(0, bounds.width - inset.left - inset.right),
                      height: max(0, bounds.height - inset.top - inset.bottom))
    }

    // MARK: Layout & Motion

    func layoutPanes() {
        let full = paneArea
        let cards = showsHeaders
        let frames = visibleSurfaceFrames
        let controls = titlebarControlsMaxX
        let visible = Set(frames.map(\.0))
        if let hovered = hoveredHeaderSurface,
           !visible.contains(hovered) || isFloatingSurface(hovered) || !allowsHoverHeaders {
            hoveredHeaderSurface = nil
        }
        var newlyVisibleTerminals: [TerminalView] = []
        for (id, view) in views {
            let surface = SurfaceKey.pane(id)
            let isVisible = visible.contains(surface)
            let inChat = chatPanes.contains(id)
            let drawerOpen = inChat && chatDrawerOpenPanes.contains(id)
            let shouldHideTerminal = !isVisible || (inChat && !drawerOpen)
            if shouldHideTerminal {
                if !view.isHidden {
                    view.isHidden = true
                    view.visibilityChanged()
                }
            } else if view.isHidden {
                newlyVisibleTerminals.append(view)
            }
            headers[surface]?.isHidden = !isVisible
            if let chat = chatControllers[id] {
                chat.view.isHidden = !isVisible || !inChat
            }
            if let divider = chatDrawerDividers[id] {
                divider.isHidden = !isVisible || !drawerOpen
            }
        }
        for (bid, ctrl) in browserControllers {
            let surface = SurfaceKey.browser(bid)
            let isVisible = visible.contains(surface)
            if ctrl.view.isHidden != !isVisible {
                ctrl.view.isHidden = !isVisible
            }
            headers[surface]?.isHidden = !isVisible
        }
        for (key, ctrl) in blockControllers {
            let surface = SurfaceKey.pluginBlock(key)
            let isVisible = visible.contains(surface)
            if ctrl.view.isHidden != !isVisible {
                ctrl.view.isHidden = !isVisible
            }
            headers[surface]?.isHidden = !isVisible
        }
        for (id, parts) in cardParts {
            parts.back.isHidden = !visible.contains(id)
            parts.rim.isHidden = !visible.contains(id)
        }
        updateDimming()
        if let bar = findBar, !bar.isHidden {
            let size = bar.fittingSize
            let width = min(max(size.width, 320), max(200, full.width - 24))
            bar.frame = NSRect(x: full.maxX - width - 12, y: full.minY + 8, width: width,
                               height: max(size.height, 34))
        }
        let now = layoutTime
        for (id, rect) in frames {
            guard let view = surfaceView(for: id) ?? leaving[id]?.view else { continue }
            let opacity = contentOpacity(id, at: now)
            let cornerRadius: CGFloat = cardParts[id] == nil ? 0 : Self.cardRadius - 1
            view.alphaValue = opacity
            view.layer?.cornerRadius = cornerRadius
            if id.isBrowser || id.isPluginBlock {
                view.layer?.masksToBounds = cornerRadius > 0
            }
            if let parts = cardParts[id] {
                layoutCard(id, rect: rect, view: view, parts: parts, opacity: opacity, cornerRadius: cornerRadius)
                continue
            }
            guard cards else {
                leaving[id]?.header?.isHidden = true
                if case .pane(let pk) = id, leaving[id] == nil, let tv = view as? TerminalView {
                    layoutPaneBody(
                        pk,
                        terminalView: tv,
                        bodyFrame: rect,
                        opacity: opacity,
                        cornerRadius: cornerRadius,
                        showsFloatingTerminalPill: !isFloatingSurface(id)
                    )
                } else {
                    view.frame = rect
                }
                if SessionManager.shared.config.paneHeaders == .hover, id == hoveredHeaderSurface, leaving[id] == nil {
                    let h = header(for: id)
                    h.isHoverOverlay = true
                    h.isHidden = false
                    h.alphaValue = opacity
                    let height = min(PaneHeader.height, rect.height)
                    h.frame = NSRect(x: rect.minX, y: rect.minY, width: rect.width, height: height)
                    h.leadingInset = PaneHeader.leading
                    h.update(focused: id == focusedSurface)
                } else {
                    headers[id]?.isHoverOverlay = false
                    headers[id]?.isHidden = true
                }
                continue
            }
            // Inside the card's 1pt border: the header, then the surface. Not `insetBy`: a
            // card opening or closing gets thinner than its border, and that inset is null.
            let inner = CGRect(x: rect.minX + 1, y: rect.minY + 1, width: max(0, rect.width - 2),
                               height: max(0, rect.height - 2))
            let header = header(for: id)
            header.isHoverOverlay = false
            header.isHidden = false
            header.alphaValue = opacity
            header.frame = NSRect(x: inner.minX, y: inner.minY, width: inner.width, height: PaneHeader.height)
            header.leadingInset = headerInset(inner: inner, rect: rect, controls: controls)
            let bodyFrame = terminalFrame(in: rect, cards: true)
            if case .pane(let pk) = id, leaving[id] == nil, let tv = view as? TerminalView {
                layoutPaneBody(
                    pk,
                    terminalView: tv,
                    bodyFrame: bodyFrame,
                    opacity: opacity,
                    cornerRadius: cornerRadius,
                    showsFloatingTerminalPill: false
                )
            } else {
                view.frame = bodyFrame
            }
        }
        chrome.isHidden = !cards
        if controls != settledControls {
            settledControls = controls
            recheckTitlebarControls()
        }
        let tiled = frames.filter { cardParts[$0.0] == nil }
        if cards {
            chrome.frame = bounds
            chrome.scale = window?.backingScaleFactor ?? 2
            chrome.area = full
            chrome.cards = tiled.map {
                (rect: $0.1, focused: $0.0 == focusedSurface && tiled.count > 1)
            }
            chrome.accentsFocused = SessionManager.shared.config.activePaneBorder
            chrome.opacity = controller?.opacity ?? SessionManager.shared.config.opacity
            chrome.windowRadius = (window as? TerminalWindow)?.cornerRadius ?? 0
            // The window's own corners (above the titlebar with native tabs, where this view
            // starts below it), from its frame in window coordinates.
            chrome.windowCorners = window.map { w in
                let s = w.frame.size
                return [NSPoint(x: 0, y: 0), NSPoint(x: s.width, y: 0), NSPoint(x: 0, y: s.height),
                        NSPoint(x: s.width, y: s.height)].map { convert($0, from: nil) }
            } ?? []
            syncDividerHighlight()
            for (id, header) in headers {
                header.update(focused: id == focusedSurface)
            }
        } else {
            let keepHover = SessionManager.shared.config.paneHeaders == .hover ? hoveredHeaderSurface : nil
            for (id, header) in headers where cardParts[id] == nil && id != keepHover {
                header.removeFromSuperview()
                headers.removeValue(forKey: id)
            }
        }
        updateFocusRing(frames: tiled, cards: cards)
        for view in newlyVisibleTerminals {
            view.isHidden = false
        }
        for view in views.values {
            view.visibilityChanged()
            if view.isInCopyMode {
                view.updateCopyModeOverlay()
            }
        }
        if let bar = findBar, !bar.isHidden {
            views.values.forEach { $0.layoutOverlays() }
        }
        layoutBottomRight(in: full)
        layoutPinnedOutputCards(in: full)
        updateBackdrop()
        if controller?.selectedTab.content === self {
            controller?.layoutCursorOverlay()
            controller?.layoutWaitingAgentOverlay()
            let visiblePaneSet = Set(visiblePaneIds)
            if layoutClock == nil {
                if let prev = lastVisiblePaneIds, prev != visiblePaneSet {
                    lastVisiblePaneIds = visiblePaneSet
                    scheduleVisibilityRefresh()
                } else if lastVisiblePaneIds == nil {
                    lastVisiblePaneIds = visiblePaneSet
                }
            }
        }
    }

    private var lastVisiblePaneIds: Set<PaneKey>?
    private var visibilityRefreshScheduled = false
    /// Test hook overriding the coalesced visibility-change coordinator refresh.
    var onVisiblePaneSetChangedForTesting: (() -> Void)?

    private func scheduleVisibilityRefresh() {
        guard !visibilityRefreshScheduled else { return }
        visibilityRefreshScheduled = true
        DispatchQueue.main.async { [weak self] in
            MainActor.assumeIsolated {
                guard let self else { return }
                self.visibilityRefreshScheduled = false
                if let hook = self.onVisiblePaneSetChangedForTesting {
                    hook()
                } else {
                    BringToMiddleCoordinator.shared.refresh()
                }
            }
        }
    }

    private func layoutBottomRight(in full: NSRect) {
        var bottom = full.maxY - 10
        layoutPlacedChips(in: full)
        // Chips show while the cards are hidden too: they take no room, and are the way back.
        let unsortedChips = floating.filter { $0.minimized && $0.chip == nil }.map(\.surfaceKey)
        let prompts = PendingPermissionStore.shared.prompts
        let waitStarts = parkedWaitTracker.resolve(
            for: unsortedChips,
            panes: SessionManager.shared.panes,
            prompts: prompts
        )
        let chips = ParkedPaneSorter.sort(
            unsortedChips,
            enabled: SessionManager.shared.config.parkedUrgencySort,
            panes: SessionManager.shared.panes,
            prompts: prompts,
            waitStarts: waitStarts
        )
        minimizedBar.surfaces = chips
        minimizedBar.isHidden = chips.isEmpty
        if !chips.isEmpty {
            let size = minimizedBar.fit(maxWidth: max(0, full.width - 24))
            minimizedBar.frame = NSRect(x: full.maxX - size.width - 12, y: bottom - size.height,
                                        width: size.width, height: size.height)
            bottom -= size.height + 6
        }
        for badge in noticeBadges {
            let size = badge.fittingSize
            let width = min(size.width, max(0, full.width - 24))
            badge.frame = NSRect(x: full.maxX - width - 12, y: bottom - size.height,
                                 width: width, height: size.height)
            bottom -= size.height + 6
        }
    }

    /// A top pane at the window's leading edge (sidebar collapsed) keeps its header's icon and
    /// title clear of the traffic lights and toolbar buttons.
    private func headerInset(inner: CGRect, rect: CGRect, controls: CGFloat?) -> CGFloat {
        SplitLayoutGeometry.headerInset(inner: inner, rect: rect, splitAreaMinY: splitArea.minY,
                                        controlsMaxX: controls, defaultLeading: PaneHeader.leading)
    }

    /// The header of `id`, made on first use.
    private func header(for id: SurfaceKey) -> PaneHeader {
        if let header = headers[id] ?? leaving[id]?.header { return header }
        let h = PaneHeader(surface: id)
        h.content = self
        headers[id] = h
        addSubview(h, positioned: .below, relativeTo: chrome)
        if cardParts[id] != nil || !showsHeaders { restack() }
        return h
    }

    /// A card in `rect`: its fill and shadow, the header across the top, the terminal/browser below,
    /// and the outline over both.
    private func layoutCard(_ id: SurfaceKey, rect: CGRect, view: NSView,
                            parts: (back: FloatingCardBack, rim: FloatingCardRim),
                            opacity: CGFloat, cornerRadius: CGFloat) {
        parts.back.frame = rect
        parts.back.alphaValue = opacity
        parts.rim.frame = rect
        parts.rim.alphaValue = opacity
        parts.rim.update(focused: id == focusedSurface)
        let header = header(for: id)
        header.isHidden = false
        header.alphaValue = opacity
        let inner = CGRect(x: rect.minX + 1, y: rect.minY + 1, width: max(0, rect.width - 2),
                           height: max(0, rect.height - 2))
        header.leadingInset = headerInset(inner: inner, rect: rect, controls: titlebarControlsMaxX)
        header.frame = NSRect(x: inner.minX, y: inner.minY, width: inner.width, height: PaneHeader.height)
        header.update(focused: id == focusedSurface)
        let bodyFrame = terminalFrame(in: rect, cards: true)
        if case .pane(let pk) = id, leaving[id] == nil, let tv = view as? TerminalView {
            layoutPaneBody(
                pk,
                terminalView: tv,
                bodyFrame: bodyFrame,
                opacity: opacity,
                cornerRadius: cornerRadius,
                showsFloatingTerminalPill: false
            )
        } else {
            view.frame = bodyFrame
        }
    }

    private func layoutPaneBody(
        _ pane: PaneKey,
        terminalView: TerminalView,
        bodyFrame: CGRect,
        opacity: CGFloat,
        cornerRadius: CGFloat,
        showsFloatingTerminalPill: Bool
    ) {
        guard chatPanes.contains(pane), let chat = chatControllers[pane] else {
            terminalView.frame = bodyFrame
            chatControllers[pane]?.view.isHidden = true
            chatDrawerDividers[pane]?.isHidden = true
            return
        }
        chat.view.isHidden = false
        chat.view.alphaValue = opacity
        chat.view.layer?.cornerRadius = cornerRadius
        chat.setShowsFloatingTerminalPill(showsFloatingTerminalPill)
        if chatDrawerOpenPanes.contains(pane) {
            let split = ChatTerminalDrawerGeometry.frames(in: bodyFrame, chatRatio: chatDrawerRatio(for: pane))
            chat.view.frame = split.chat
            terminalView.frame = split.terminal
            let divider = ensureChatDrawerDivider(for: pane)
            divider.isHidden = false
            divider.alphaValue = opacity
            divider.frame = CGRect(
                x: split.divider.minX,
                y: split.divider.midY - ChatTerminalDrawerGeometry.dividerHitHeight * 0.5,
                width: split.divider.width,
                height: ChatTerminalDrawerGeometry.dividerHitHeight
            )
            divider.applyTheme()
        } else {
            chat.view.frame = bodyFrame
            terminalView.frame = bodyFrame
            chatDrawerDividers[pane]?.isHidden = true
        }
    }

    func paneBodyFrame(for pane: PaneKey) -> CGRect? {
        let surface = SurfaceKey.pane(pane)
        guard let rect = visibleSurfaceFrames.first(where: { $0.0 == surface })?.1 else { return nil }
        let usesCardBody = showsHeaders || cardParts[surface] != nil
        return usesCardBody ? terminalFrame(in: rect, cards: true) : rect
    }

    private func ensureChatDrawerDivider(for pane: PaneKey) -> ChatTerminalDrawerDividerView {
        if let existing = chatDrawerDividers[pane] {
            return existing
        }
        let divider = ChatTerminalDrawerDividerView(pane: pane)
        divider.onDragBegin = { [weak self] in
            self?.draggingChatDrawerPane = pane
        }
        divider.onDragChanged = { [weak self] windowPoint in
            self?.handleChatDrawerDrag(for: pane, windowPoint: windowPoint)
        }
        divider.onDragEnd = { [weak self] in
            guard let self else { return }
            self.draggingChatDrawerPane = nil
            self.views[pane]?.endInteractiveResize()
            self.window?.invalidateCursorRects(for: self)
        }
        chatDrawerDividers[pane] = divider
        addSubview(divider, positioned: .below, relativeTo: chrome)
        restack()
        return divider
    }

    private func handleChatDrawerDrag(for pane: PaneKey, windowPoint: NSPoint) {
        guard isChatDrawerOpen(pane), let bodyFrame = paneBodyFrame(for: pane) else { return }
        let local = convert(windowPoint, from: nil)
        let ratio = ChatTerminalDrawerGeometry.ratio(forPointerY: local.y, in: bodyFrame)
        setChatDrawerRatio(ratio, for: pane)
    }

    /// A pane's terminal in its rectangle: all of it, or with cards inside the card's 1pt
    /// border and below the header.
    func terminalFrame(in rect: CGRect, cards: Bool) -> CGRect {
        SplitLayoutGeometry.terminalFrame(in: rect, cards: cards, headerHeight: PaneHeader.height)
    }

    /// `titlebarControlsMaxX` while a move is recorded: the titlebar holds still, and finding its
    /// buttons walks the window's views, too slow for every frame.
    private var recordingControls: CGFloat?

    /// `TerminalWindow.leadingControlsMaxX` in this view, when the panes run under the titlebar.
    private var titlebarControlsMaxX: CGFloat? {
        if layoutClock != nil { return recordingControls }
        guard fullHeight, let window = window as? TerminalWindow else { return nil }
        let maxX = window.leadingControlsMaxX
        return maxX > 0 ? convert(NSPoint(x: maxX, y: 0), from: nil).x : nil
    }

    /// AppKit lays the toolbar out after the content (sidebar collapsed or shown): check again
    /// once it has, and move the headers if its buttons moved.
    private var settledControls: CGFloat?
    private func recheckTitlebarControls() {
        DispatchQueue.main.async { [weak self] in
            MainActor.assumeIsolated {
                guard let self, self.titlebarControlsMaxX != self.settledControls else { return }
                self.settledControls = self.titlebarControlsMaxX
                self.layoutPanes()
            }
        }
    }

    var currentDividers: [SplitDivider] {
        if zoomedSurface != nil { return [] }
        return root.dividers(in: splitArea, gap: splitGap)
    }

    /// Places the ring around the focused surface, shown with `window.active_pane_border` while the
    /// tab shows several surfaces and no cards (which outline the focused one themselves).
    private func updateFocusRing(frames: [(SurfaceKey, CGRect)], cards: Bool) {
        let rect = frames.first { $0.0 == focusedSurface }?.1
        let on = SessionManager.shared.config.activePaneBorder && !cards && frames.count > 1
        focusRing.frame = bounds
        focusRing.ring = on ? rect : nil
        focusRing.refresh()
    }

    /// Dims every pane but the focused one while the tab shows several.
    private func updateDimming() {
        let multiple = hasMultipleVisiblePanes
        for (id, view) in views {
            let dimmed = multiple && SurfaceKey.pane(id) != focusedSurface
            view.setDimmed(dimmed)
            chatControllers[id]?.setDimmed(dimmed)
        }
    }

    /// Hands the highlighted divider and its emphasis to the card chrome, which draws it.
    private func syncDividerHighlight(at now: CFTimeInterval = CACurrentMediaTime()) {
        let divider = highlightedPath.flatMap { path in currentDividers.first { $0.path == path } }
        chrome.highlight = divider.map { ($0.rect, $0.axis, CGFloat(dividerEmphasis.value(at: now))) }
        chrome.refresh()
    }

    /// Highlights the divider at `path` (nil: none) and eases the highlight in or out.
    func setDividerHighlight(_ path: [Bool]?) {
        let pathChanged = path != nil && path != highlightedPath
        if let path { highlightedPath = path }
        let target = path == nil ? 0.0 : 1.0
        guard dividerEmphasis.to != target else {
            if pathChanged { syncDividerHighlight() }
            return
        }
        let now = CACurrentMediaTime()
        dividerEmphasis.move(to: target, duration: Motion.fast, at: now)
        syncDividerHighlight(at: now)
        if !dividerEmphasis.isFinished(at: now) {
            dividerMotion.run(on: self, for: Motion.fast) { [weak self] time in
                self?.syncDividerHighlight(at: time)
            }
        }
    }

    /// Runs a zoom change as a move: the surfaces glide from where they were to the new layout.
    private func transitionZoom(_ change: () -> Void) {
        transitionLayout {
            change()
            if let z = zoomedSurface, let view = surfaceView(for: z) {
                addSubview(view, positioned: .below, relativeTo: chrome)
            }
        }
    }

    /// Runs a layout change as a move: the surfaces glide from where they were to the new layout,
    /// new surfaces grow out of their split edge and fade in, and closed ones shrink into theirs
    /// and fade out. Terminals hold their grid until it settles, so the text does not reflow
    /// per frame; a new pane sizes its grid for its place first, so it opens at its final size.
    func transitionLayout(previouslyVisible: Set<PaneKey>? = nil, _ change: () -> Void) {
        let previouslyVisible = previouslyVisible ?? Set(visiblePaneIds)
        let duration = Motion.duration(Motion.paneSettle)
        let from = Dictionary(frames(at: CACurrentMediaTime()), uniquingKeysWith: { first, _ in first })
        let oldRoot = root
        let oldCards = Set(floating.map(\.surfaceKey))
        let before = Set(surfaceIds)
        finishLayoutMove()
        defer {
            let newlyVisible = visiblePaneIds.filter { !previouslyVisible.contains($0) }
            if !newlyVisible.isEmpty {
                reconcileVisibleAgentChatModes(for: newlyVisible)
            }
        }
        guard duration > 0 else {
            change()
            syncViews()
            layoutPanes()
            return
        }
        views.values.forEach { $0.holdGridSize = true }
        change()
        syncViews(keepingClosed: true)
        let targets = Dictionary(targetFrames, uniquingKeysWith: { first, _ in first })
        let cards = showsHeaders
        for id in Set(surfaceIds).subtracting(before) {
            guard let rect = targets[id] else { continue }
            if isFloatingSurface(id) {
                // A new card grows a little where it lands as it fades in.
                entering[id] = rect.insetBy(dx: rect.width * 0.06, dy: rect.height * 0.06)
            } else {
                guard let side = root.sideOfSurface(id) else { continue }
                entering[id] = SplitNode.collapsed(rect, axis: side.axis, second: side.second)
            }
            // The new surface takes its final size, unseen, before the move starts.
            if let view = surfaceView(for: id) {
                view.alphaValue = 0
                view.frame = terminalFrame(in: rect, cards: cards || isFloatingSurface(id))
            }
        }
        leavingCards = Set(leaving.keys).intersection(oldCards)
        for id in leaving.keys {
            // A card shrinks a little where it is as it fades.
            if leavingCards.contains(id), let rect = from[id] {
                leaving[id]?.to = rect.insetBy(dx: rect.width * 0.06, dy: rect.height * 0.06)
                continue
            }
            guard let side = oldRoot.sideOfSurface(id), let rect = from[id] else { continue }
            leaving[id]?.to = SplitNode.collapsed(rect, axis: side.axis, second: side.second)
        }
        if !leavingCards.isEmpty { restack() }
        motionFrom = from
        views.values.forEach { $0.holdGridSize = true }
        layoutProgress = Tween(0, curve: Motion.paneSpring)
        playMove(duration: duration)
    }

    /// Lays the move out once per display frame and hands the frames to Core Animation (see
    /// `BakedMotion`), which plays them with no work from the app; the layers themselves take
    /// where the move ends. It settles when the frames run out.
    private func playMove(duration: TimeInterval) {
        let fps = Double(window?.screen?.maximumFramesPerSecond ?? 60)
        let count = max(1, Int((duration * fps).rounded(.up)))
        let base = CACurrentMediaTime()
        layoutProgress.move(to: 1, duration: duration, at: base)
        var motion = BakedMotion()
        recordingControls = titlebarControlsMaxX
        // Views made for this move (a new pane's header) get their layers from AppKit at the
        // next display, and a layer that does not exist yet records nothing: lay out the first
        // frame and display it.
        layoutClock = base
        needsLayout = true
        layoutSubtreeIfNeeded()
        window?.displayIfNeeded()
        CATransaction.begin()
        CATransaction.setDisableActions(true)
        if let layer {
            for frame in 0..<count {
                layoutClock = base + duration * Double(frame) / Double(count)
                // `layout()` lays the panes out, then the headers' contents.
                needsLayout = true
                layoutSubtreeIfNeeded()
                motion.record(layer)
            }
        }
        layoutClock = nil
        // Laying the frames out took a moment: the move starts now, from its first frame.
        let start = CACurrentMediaTime()
        layoutProgress.restart(at: start)
        needsLayout = true
        layoutSubtreeIfNeeded()
        movingLayers = motion.play(begin: start, duration: duration, fps: Float(fps))
        CATransaction.commit()
        moveGeneration += 1
        let generation = moveGeneration
        DispatchQueue.main.asyncAfter(deadline: .now() + duration) { [weak self] in
            MainActor.assumeIsolated {
                guard let self, self.moveGeneration == generation else { return }
                self.finishLayoutMove()
            }
        }
    }

    /// Holds every terminal's grid for a sidebar toggle and returns them, to release once the
    /// slide ends. A pane move in progress settles first: settling it at the slide's first
    /// width would release the hold, and each later width would reach the PTY.
    func holdGridsForSidebar() -> [TerminalView] {
        finishLayoutMove()
        let held = Array(views.values)
        held.forEach { $0.holdGridSize = true }
        return held
    }

    /// Settles the layout move in progress, if any: closed panes go, terminals take their size.
    func finishLayoutMove() {
        moveGeneration += 1
        BakedMotion.stop(movingLayers)
        movingLayers = []
        layoutProgress = Tween(1)
        let moved = !motionFrom.isEmpty || !leaving.isEmpty
        motionFrom = [:]
        entering = [:]
        for pane in leaving.values {
            pane.view.removeFromSuperview()
            pane.header?.removeFromSuperview()
        }
        leaving = [:]
        leavingCards = []
        for (id, parts) in cardParts where !isFloatingSurface(id) {
            parts.back.removeFromSuperview()
            parts.rim.removeFromSuperview()
            cardParts.removeValue(forKey: id)
        }
        guard moved else { return }
        layoutPanes()
        views.values.forEach { $0.holdGridSize = false }
    }

    /// The fills under the terminals, as `backdrop` layers: a layout move then changes layer
    /// frames and colors each frame instead of repainting a window-sized bitmap.
    private func updateBackdrop() {
        backdrop.frame = bounds
        var fills: [(NSRect, NSColor)] = []
        defer { backdrop.show(fills) }
        // Theme background under the titlebar and tab bar.
        let cfg = SessionManager.shared.config
        let area = paneArea
        let bg = colorFromRGB(cfg.theme.background, alpha: controller?.opacity ?? cfg.opacity)
        fills.append((NSRect(x: bounds.minX, y: bounds.minY, width: bounds.width, height: area.minY - bounds.minY), bg))
        func surface(_ id: SurfaceKey) -> NSColor {
            switch id {
            case .pane(let pk):
                return (views[pk] ?? (leaving[id]?.view as? TerminalView))?.surfaceColorDrawn ?? bg
            case .browser, .pluginBlock:
                return cfg.chrome.surface.withAlphaComponent(1)
            }
        }
        func headerTint(_ id: SurfaceKey) -> (rgb: UInt32, color: NSColor)? {
            guard cfg.programHeaderColor, case .pane(let pk) = id else { return nil }
            return (views[pk] ?? (leaving[id]?.view as? TerminalView))?.programHeaderColorDrawn
        }
        for (id, header) in headers {
            let nextProg: PaneHeader.ProgramBackground? = headerTint(id).map {
                PaneHeader.ProgramBackground(rgb: $0.rgb, color: $0.color)
            }
            if header.programBackground != nextProg {
                header.programBackground = nextProg
                header.update(focused: id == focusedSurface)
            }
        }
        // Cards are filled by their own back, which hides the splits under them.
        for (id, parts) in cardParts { parts.back.fill = surface(id) }
        // During a layout move, each pane's surface under its terminal: what shows where a held
        // grid does not reach and where content fades in or out.
        let frames = visibleSurfaceFrames.filter { cardParts[$0.0] == nil }
        if isMoving {
            for (id, rect) in frames {
                fills.append((rect, surface(id)))
            }
        }
        guard showsHeaders else {
            guard zoomedSurface == nil, !isMoving else { return }
            for d in currentDividers {
                fills.append((d.rect, cfg.dividerColor))
            }
            return
        }
        // Moving cards already have a full fill; don't double their translucent backgrounds.
        guard !isMoving else { return }
        // Fill the header and the 1pt rim around the terminal with the same dimmed surface.
        // Otherwise the outline sits on the undimmed window below the header and disappears
        // into light panes. Keep the terminal itself clear: its layer owns that background.
        for (id, rect) in frames {
            let (header, body) = rect.divided(atDistance: 1 + PaneHeader.height, from: .minYEdge)
            let (left, rest) = body.divided(atDistance: 1, from: .minXEdge)
            let (right, middle) = rest.divided(atDistance: 1, from: .maxXEdge)
            let (bottom, _) = middle.divided(atDistance: 1, from: .maxYEdge)
            let color = surface(id)
            let headerColor = headerTint(id)?.color ?? color
            if !header.isEmpty {
                fills.append((header, headerColor))
            }
            for strip in [left, right, bottom] where !strip.isEmpty {
                fills.append((strip, color))
            }
        }
    }

    // MARK: Tree operations

    /// Inserts `newPane` next to `target` (default: focused pane) and focuses it. `share` is its
    /// part of the split (default: half, or even with auto-balance).
    func split(target: PaneKey? = nil, newPane: PaneKey, direction: SplitDirName, share: CGFloat? = nil,
               takeFocus: Bool = true) {
        splitSurface(target: target.map { .pane($0) }, newNode: .leaf(newPane), direction: direction,
                     share: share, takeFocus: takeFocus)
    }

    func splitSurface(target: SurfaceKey? = nil, newNode: SplitNode, direction: SplitDirName,
                      share: CGFloat? = nil, takeFocus: Bool = true) {
        guard let anchor = target.flatMap({ root.containsSurface($0) ? $0 : nil }) ?? tiledSurfaceFocus else { return }
        transitionLayout {
            zoomedSurface = nil
            root = root.insertingSurface(newNode, at: anchor, direction: direction, share: share ?? 0.5)
            if share == nil && SessionManager.shared.config.autoBalance { root = root.equalized() }
        }
        if takeFocus, let newSurface = newNode.surfaces.first { focusSurface(newSurface) }
        window?.invalidateCursorRects(for: self)
    }

    /// The pane of the splits the splits act on: the focused one, or while a card has the focus,
    /// the one focused before it.
    var tiledFocus: PaneKey {
        if case .pane(let key) = tiledSurfaceFocus { return key }
        return root.panes.first ?? .local(0)
    }

    /// The surface of the splits the splits act on: the focused one, or while a card has the focus,
    /// the one focused before it.
    var tiledSurfaceFocus: SurfaceKey? {
        if root.containsSurface(focusedSurface) { return focusedSurface }
        if let last = lastTiledSurfaceFocus, root.containsSurface(last) { return last }
        return root.surfaces.first
    }

    /// Moves `pane` of this tab next to `target`, keeping its view.
    func move(_ pane: PaneKey, nextTo target: PaneKey, direction: SplitDirName, share: CGFloat?) {
        moveSurface(.pane(pane), nextTo: .pane(target), direction: direction, share: share)
    }

    func moveSurface(_ surface: SurfaceKey, nextTo target: SurfaceKey, direction: SplitDirName, share: CGFloat?) {
        if isFloatingSurface(surface) {
            dockSurface(surface, nextTo: target, direction: direction, share: share)
            return
        }
        guard let updated = root.movingSurface(
            surface,
            nextTo: target,
            direction: direction,
            share: share,
            autoBalance: SessionManager.shared.config.autoBalance
        ) else {
            return
        }
        transitionLayout {
            zoomedSurface = nil
            root = updated
        }
        window?.invalidateCursorRects(for: self)
    }

    func splitLeafNode(for surface: SurfaceKey) -> SplitNode? {
        switch surface {
        case .pane(let key):
            return .leaf(key)
        case .browser(let id):
            let spec = root.browsers.first { $0.id == id }
                ?? floating.compactMap(\.browserSpec).first { $0.id == id }
                ?? BrowserManager.shared.specs[id]
            return spec.map { .browser($0) }
        case .pluginBlock(let key):
            let spec = root.pluginBlocks.first { $0.key == key }
                ?? floating.compactMap(\.pluginBlockSpec).first { $0.key == key }
            return spec.map { .pluginBlock($0) }
        }
    }

    /// Lays the tab out as `newRoot`, keeping the views of the panes it already shows. Panes of
    /// other tabs must have left them first.
    func setRoot(_ newRoot: SplitNode) {
        transitionLayout {
            zoomedSurface = nil
            root = newRoot
            floating.removeAll { newRoot.containsSurface($0.surfaceKey) }
        }
        if !containsSurface(focusedSurface), let first = root.surfaces.first { setFocusedSurface(first) }
        window?.invalidateCursorRects(for: self)
    }

    /// Detaches any pane view not present in `kept`, before another tab takes ownership of moved panes.
    func detachRemovedPanes(keeping kept: Set<PaneKey>) {
        let removed = paneIds.filter { !kept.contains($0) }
        guard !removed.isEmpty else { return }
        for id in removed {
            views[id]?.detach()
        }
    }

    /// Reconciles this tab's splits, floating cards, zoom, and focus against an external `TabLayout`
    /// while preserving existing `TerminalView`s and `BrowserPaneController`s.
    func applyLayout(_ tab: TabLayout) {
        let newRoot = SplitNode(layout: tab.root)
        let incomingPaneCards = (tab.floating ?? []).map(FloatingCard.init)
        let incomingBrowserCards = (tab.floatingBrowsers ?? []).map(FloatingCard.init)
        let incomingBlockCards = (tab.floatingPluginBlocks ?? []).map(FloatingCard.init)
        let incomingCards = incomingPaneCards + incomingBrowserCards + incomingBlockCards
        let incomingByKey = Dictionary(incomingCards.map { ($0.surfaceKey, $0) }, uniquingKeysWith: { first, _ in first })
        var newFloating: [FloatingCard] = []
        var seenIncoming = Set<SurfaceKey>()
        if let order = tab.floatingOrder, !order.isEmpty {
            for ref in order {
                let key = ref.surfaceKey
                if let updated = incomingByKey[key], seenIncoming.insert(key).inserted {
                    newFloating.append(updated)
                }
            }
            for card in incomingCards where seenIncoming.insert(card.surfaceKey).inserted {
                newFloating.append(card)
            }
        } else {
            // Preserve the incoming order within each card type; use the existing stack only to
            // interleave across types when no cross-type `floatingOrder` was supplied.
            var paneQueue = incomingPaneCards
            var browserQueue = incomingBrowserCards
            var blockQueue = incomingBlockCards
            var pi = 0, bi = 0, ki = 0
            for existing in floating {
                switch existing.target {
                case .pane:
                    while pi < paneQueue.count && !seenIncoming.insert(paneQueue[pi].surfaceKey).inserted { pi += 1 }
                    if pi < paneQueue.count {
                        newFloating.append(paneQueue[pi]); pi += 1
                    }
                case .browser:
                    while bi < browserQueue.count && !seenIncoming.insert(browserQueue[bi].surfaceKey).inserted { bi += 1 }
                    if bi < browserQueue.count {
                        newFloating.append(browserQueue[bi]); bi += 1
                    }
                case .pluginBlock:
                    while ki < blockQueue.count && !seenIncoming.insert(blockQueue[ki].surfaceKey).inserted { ki += 1 }
                    if ki < blockQueue.count {
                        newFloating.append(blockQueue[ki]); ki += 1
                    }
                }
            }
            for card in incomingCards where seenIncoming.insert(card.surfaceKey).inserted {
                newFloating.append(card)
            }
            paneQueue.removeAll()
            browserQueue.removeAll()
            blockQueue.removeAll()
        }
        let newFloatingHidden = (tab.floatingHidden ?? false) && !newFloating.isEmpty
        let newZoomed = tab.zoomedSurface.flatMap { newRoot.containsSurface($0) ? $0 : nil }
        let rootChanged = root.layoutNode != newRoot.layoutNode
        let floatingChanged = floating != newFloating || floatingHidden != newFloatingHidden
        let zoomedChanged = zoomedSurface != newZoomed
        if rootChanged || floatingChanged || zoomedChanged {
            transitionLayout {
                root = newRoot
                floating = newFloating
                floatingHidden = newFloatingHidden
                zoomedSurface = newZoomed
            }
            window?.invalidateCursorRects(for: self)
        }
        let allIncomingBrowsers = newRoot.browsers + newFloating.compactMap(\.browserSpec)
        var syncedBrowserChrome = false
        for spec in allIncomingBrowsers {
            let prevHidden = browserControllers[spec.id]?.isAddressBarHidden
            BrowserManager.shared.reconcileSpecFromLayout(spec)
            if let ctrl = browserControllers[spec.id], prevHidden != ctrl.isAddressBarHidden {
                syncedBrowserChrome = true
            }
        }
        if syncedBrowserChrome {
            refreshHeaders()
        }
        let targetFocus = tab.focusedSurface
        if containsSurface(targetFocus), focusedSurface != targetFocus {
            setFocusedSurface(targetFocus)
        } else if !containsSurface(focusedSurface), let first = root.surfaces.first {
            setFocusedSurface(first)
        }
    }

    /// Exchanges the places of two panes of this tab.
    func swap(_ a: PaneKey, _ b: PaneKey) {
        swapSurfaces(.pane(a), .pane(b))
    }

    func swapSurfaces(_ a: SurfaceKey, _ b: SurfaceKey) {
        guard containsSurface(a), containsSurface(b), a != b else { return }
        transitionLayout {
            root = root.swappingSurfaces(a, b)
            // A card trades places too: with the surface of the splits, or with the other card.
            if let ia = floating.firstIndex(where: { $0.surfaceKey == a }),
               let ib = floating.firstIndex(where: { $0.surfaceKey == b }) {
                let ta = floating[ia].target
                floating[ia].target = floating[ib].target
                floating[ib].target = ta
            } else if let ia = floating.firstIndex(where: { $0.surfaceKey == a }),
                      let nodeB = splitLeafNode(for: b) {
                switch nodeB {
                case .leaf(let pk): floating[ia].target = .pane(pk)
                case .browser(let spec): floating[ia].target = .browser(spec)
                case .pluginBlock(let spec): floating[ia].target = .pluginBlock(spec)
                case .split: break
                }
            } else if let ib = floating.firstIndex(where: { $0.surfaceKey == b }),
                      let nodeA = splitLeafNode(for: a) {
                switch nodeA {
                case .leaf(let pk): floating[ib].target = .pane(pk)
                case .browser(let spec): floating[ib].target = .browser(spec)
                case .pluginBlock(let spec): floating[ib].target = .pluginBlock(spec)
                case .split: break
                }
            }
        }
        window?.invalidateCursorRects(for: self)
    }

    /// Puts `new`, a pane of another tab, where `old` is; `old` leaves this tab.
    func replace(_ old: PaneKey, with new: PaneKey) {
        guard contains(old), !contains(new) else { return }
        let wasFocused = focusedSurface == .pane(old)
        if zoomedSurface == .pane(old) { zoomedSurface = .pane(new) }
        root = root.swapping(old, new)
        for i in floating.indices where floating[i].target == .pane(old) { floating[i].target = .pane(new) }
        teardownChat(for: old, clearExplicit: true)
        syncViews()
        if wasFocused {
            focusedSurface = .pane(new)
            if window?.isKeyWindow == true, let responder = activeResponder(for: .pane(new)) {
                window?.makeFirstResponder(responder)
            }
            refreshHeaders()
        }
        layoutPanes()
        window?.invalidateCursorRects(for: self)
    }

    func containsBrowser(_ id: String, host: HostId) -> Bool {
        root.browsers.contains { $0.id == id && $0.effectiveHost == host }
            || floating.contains { card in
                guard let spec = card.browserSpec else { return false }
                return spec.id == id && spec.effectiveHost == host
            }
    }

    /// Updates a browser surface's metadata in place inside `root` or `floating` and refreshes chrome.
    func updateBrowserSpec(_ spec: BrowserSurfaceSpec, matchingHost: HostId? = nil) {
        let expectedHost = matchingHost ?? spec.effectiveHost
        let target = SurfaceKey.browser(spec.id)
        guard containsSurface(target) else { return }
        var matched = root.browsers.contains { $0.id == spec.id && $0.effectiveHost == expectedHost }
        root = root.updatingBrowser(spec, matchingHost: expectedHost)
        for i in floating.indices {
            if let existing = floating[i].browserSpec,
               existing.id == spec.id,
               existing.effectiveHost == expectedHost {
                floating[i].target = .browser(spec)
                matched = true
            }
        }
        guard matched else { return }
        refreshHeaders()
        controller?.updateTitle()
    }

    /// Removes a pane's view. Returns true when the tab became empty.
    @discardableResult
    func remove(pane: PaneKey) -> Bool {
        removeSurface(.pane(pane), teardownBrowser: false)
    }

    /// Removes a surface (`pane` or `browser`). Returns true when the tab became empty.
    @discardableResult
    func removeSurface(_ surface: SurfaceKey, teardownBrowser: Bool = true) -> Bool {
        guard containsSurface(surface) else { return isEmpty }
        let wasFocused = surface == focusedSurface
        if let i = floating.firstIndex(where: { $0.surfaceKey == surface }) {
            floatedFrames[surface] = nil
            transitionLayout {
                floating.remove(at: i)
                if floating.isEmpty { floatingHidden = false }
            }
            if teardownBrowser, case .browser(let bid) = surface {
                BrowserManager.shared.closeSurface(id: bid)
            }
            window?.invalidateCursorRects(for: self)
            if wasFocused {
                if let next = shownCards.last?.surfaceKey ?? tiledSurfaceFocus {
                    focusSurface(next)
                }
            }
            return false
        }
        let previouslyVisible = Set(visiblePaneIds)
        if zoomedSurface == surface { zoomedSurface = nil }
        // The splits' last surface closing: the frontmost card takes its place.
        let promoted: SplitNode? = (root.surfaces == [surface]) ? floating.last.map { card in
            switch card.target {
            case .pane(let pk): return .leaf(pk)
            case .browser(let spec): return .browser(spec)
            case .pluginBlock(let spec): return .pluginBlock(spec)
            }
        } : nil
        guard var newRoot = root.removingSurface(surface) ?? promoted else {
            finishLayoutMove()
            switch surface {
            case .pane(let pane):
                teardownChat(for: pane, clearExplicit: true)
                views[pane]?.detach()
                views[pane]?.removeFromSuperview()
                views.removeValue(forKey: pane)
            case .browser(let bid):
                if let ctrl = browserControllers.removeValue(forKey: bid) {
                    ctrl.view.removeFromSuperview()
                }
                if teardownBrowser {
                    BrowserManager.shared.closeSurface(id: bid)
                }
            case .pluginBlock(let key):
                if let ctrl = blockControllers.removeValue(forKey: key) {
                    ctrl.view.removeFromSuperview()
                }
            }
            headers.removeValue(forKey: surface)?.removeFromSuperview()
            SessionManager.shared.invalidateLiveTabIndex()
            return true
        }
        if SessionManager.shared.config.autoBalance { newRoot = newRoot.equalized() }
        // Pick the spatially nearest surface as the new focus.
        var nextFocus = focusedSurface
        if wasFocused {
            let oldFrame = surfaceView(for: surface)?.frame ?? .zero
            let center = CGPoint(x: oldFrame.midX, y: oldFrame.midY)
            let frames = newRoot.surfaceFrames(in: splitArea, gap: splitGap)
            nextFocus = SplitLayoutGeometry.nearestPane(to: center, among: frames)
                ?? newRoot.surfaces.first
                ?? surface
        }
        transitionLayout(previouslyVisible: previouslyVisible) {
            root = newRoot
            if promoted != nil { floating.removeLast() }
            if floating.isEmpty { floatingHidden = false }
        }
        if teardownBrowser, case .browser(let bid) = surface {
            BrowserManager.shared.closeSurface(id: bid)
        }
        window?.invalidateCursorRects(for: self)
        if wasFocused { focusSurface(nextFocus) }
        return false
    }

    /// Makes `pane` the focused pane (and first responder when the window is visible).
    func focus(_ pane: PaneKey) {
        focusSurface(.pane(pane))
    }

    func focusSurface(_ surface: SurfaceKey) {
        guard let view = surfaceView(for: surface) else { return }
        if floatingHidden && isFloatingSurface(surface) { setFloatingHidden(false, focusing: false) }
        if isMinimizedSurface(surface) { setMinimizedSurface(surface, false) }
        if let z = zoomedSurface, z != surface, root.containsSurface(surface) {
            transitionZoom { zoomedSurface = nil }
            SessionManager.shared.withdrawNotificationsOnScreen()
        }
        setFocusedSurface(surface)
        if let responder = activeResponder(for: surface) ?? (view as NSView?),
           !responder.isHiddenOrHasHiddenAncestor {
            window?.makeFirstResponder(responder)
        }
    }

    // MARK: Native Opt-In Agent Chat Mode

    func isChatActive(_ pane: PaneKey) -> Bool {
        chatPanes.contains(pane)
    }

    func canShowChat(_ pane: PaneKey) -> Bool {
        SessionManager.shared.canOpenChat(for: pane)
    }

    func canToggleChat(_ pane: PaneKey) -> Bool {
        isChatActive(pane) || canShowChat(pane)
    }

    func chatController(for pane: PaneKey) -> AgentChatPaneController? {
        chatControllers[pane]
    }

    func isChatDrawerOpen(_ pane: PaneKey) -> Bool {
        isChatActive(pane) && chatDrawerOpenPanes.contains(pane)
    }

    func chatDrawerRatio(for pane: PaneKey) -> CGFloat {
        chatDrawerRatios[pane] ?? ChatTerminalDrawerGeometry.defaultChatRatio
    }

    func setChatDrawerRatio(_ ratio: CGFloat, for pane: PaneKey) {
        let clamped = ChatTerminalDrawerGeometry.clampedRatio(ratio)
        guard chatDrawerRatios[pane] != clamped else { return }
        chatDrawerRatios[pane] = clamped
        if isChatDrawerOpen(pane) {
            layoutPanes()
        }
    }

    func setChatDrawerOpen(_ open: Bool, for pane: PaneKey) {
        guard isChatActive(pane), let terminalView = views[pane] else { return }
        let wasOpen = chatDrawerOpenPanes.contains(pane)
        guard wasOpen != open else { return }
        let wasFocused = focusedSurface == .pane(pane)
        let terminalHadFocus = window?.firstResponder === terminalView
        let findBarHadFocus = isTerminalFindBarFocused(for: pane)
        if open {
            chatDrawerOpenPanes.insert(pane)
        } else {
            if (terminalHadFocus || findBarHadFocus),
               let responder = chatControllers[pane]?.preferredFirstResponder,
               !responder.isHiddenOrHasHiddenAncestor {
                window?.makeFirstResponder(responder)
            }
            chatDrawerOpenPanes.remove(pane)
            if draggingChatDrawerPane == pane {
                draggingChatDrawerPane = nil
            }
            if findBarOwnerPane == pane {
                if let bar = findBar {
                    bar.closeBar(for: pane)
                } else {
                    findBarOwnerPane = nil
                }
            }
        }
        layoutPanes()
        window?.invalidateCursorRects(for: self)
        if wasFocused {
            if focusedSurface != .pane(pane) {
                setFocusedSurface(.pane(pane))
            }
            if open {
                window?.makeFirstResponder(terminalView)
            } else if (terminalHadFocus || findBarHadFocus),
                      let responder = chatControllers[pane]?.preferredFirstResponder,
                      !responder.isHiddenOrHasHiddenAncestor {
                window?.makeFirstResponder(responder)
            }
        }
    }

    func toggleChatTerminalDrawer(_ pane: PaneKey) {
        guard isChatActive(pane) else { return }
        setChatDrawerOpen(!chatDrawerOpenPanes.contains(pane), for: pane)
    }

    func chatDrawerDividerForTesting(_ pane: PaneKey) -> ChatTerminalDrawerDividerView? {
        chatDrawerDividers[pane]
    }

    func activeResponder(for pane: PaneKey) -> NSView? {
        activeResponder(for: .pane(pane))
    }

    func activeResponder(for surface: SurfaceKey) -> NSView? {
        switch surface {
        case .pane(let pane):
            if isChatActive(pane), let chat = chatControllers[pane] {
                return chat.preferredFirstResponder
            }
            return views[pane]
        case .browser(let id):
            return browserControllers[id]?.webView
        case .pluginBlock(let key):
            return blockControllers[key]?.view
        }
    }

    func setChatActive(_ active: Bool, for pane: PaneKey, userInitiated: Bool) {
        guard let terminalView = views[pane] else { return }
        let wasFocused = focusedSurface == .pane(pane)
        if active {
            if userInitiated {
                explicitTerminalPanes.remove(pane)
                if SessionManager.shared.panes[pane]?.agent == nil {
                    explicitChatPanes.insert(pane)
                } else {
                    explicitChatPanes.remove(pane)
                }
            }
            let alreadyActive = chatPanes.contains(pane)
            chatPanes.insert(pane)
            let reusedController: Bool
            if let existing = chatControllers[pane] {
                reusedController = true
                existing.rebindLiveStream()
                existing.view.isHidden = false
            } else {
                reusedController = false
                let ctrl = AgentChatPaneController(
                    pane: pane,
                    composerDraft: AgentStreamStore.shared.terminalComposerDraft(for: pane),
                    onSwitchToTerminal: { [weak self] in
                        self?.setChatActive(false, for: pane, userInitiated: true)
                    },
                    onFocusPane: { [weak self] in
                        self?.setFocusedPane(pane)
                    }
                )
                chatControllers[pane] = ctrl
                addSubview(ctrl.view, positioned: .below, relativeTo: chrome)
                restack()
            }
            if wasFocused, let responder = activeResponder(for: pane), !responder.isHiddenOrHasHiddenAncestor {
                window?.makeFirstResponder(responder)
            }
            if !alreadyActive {
                SessionManager.shared.paneDidReceiveUserInteraction(pane)
                AgentStreamStore.shared.subscribe(pane, preserveHistory: reusedController)
                layoutPanes()
                refreshHeaders()
                window?.invalidateCursorRects(for: self)
            } else if userInitiated {
                SessionManager.shared.paneDidReceiveUserInteraction(pane)
            }
            if wasFocused {
                if focusedSurface != .pane(pane) {
                    setFocusedSurface(.pane(pane))
                }
                if let responder = activeResponder(for: pane), !responder.isHiddenOrHasHiddenAncestor {
                    window?.makeFirstResponder(responder)
                }
            }
        } else {
            if userInitiated {
                explicitTerminalPanes.insert(pane)
                explicitChatPanes.remove(pane)
            }
            let wasActive = chatPanes.remove(pane) != nil
            if draggingChatDrawerPane == pane {
                draggingChatDrawerPane = nil
            }
            AgentStreamStore.shared.unsubscribe(pane)
            chatControllers[pane]?.view.isHidden = true
            chatDrawerDividers[pane]?.isHidden = true
            if wasActive {
                layoutPanes()
                refreshHeaders()
                window?.invalidateCursorRects(for: self)
            }
            if wasFocused {
                if focusedSurface != .pane(pane) {
                    setFocusedSurface(.pane(pane))
                }
                window?.makeFirstResponder(terminalView)
            }
        }
    }

    func togglePaneChat(_ pane: PaneKey) {
        guard views[pane] != nil else { return }
        let target = !isChatActive(pane)
        if target && !canShowChat(pane) { return }
        setChatActive(target, for: pane, userInitiated: true)
    }

    static func shouldAutoActivateChat(
        hasAcpSession: Bool,
        defaultView: AgentDefaultView,
        supportsChat: Bool,
        explicitTerminal: Bool,
        alreadyChat: Bool
    ) -> Bool {
        guard supportsChat, !explicitTerminal, !alreadyChat else { return false }
        return hasAcpSession || defaultView == .chat
    }

    func syncAgentChatMode(for pane: PaneKey, info: PaneInfo?, allowAutoActivate: Bool = true) {
        guard views[pane] != nil else { return }
        let hasAcp = SessionManager.shared.agentStreamStore.acpState(for: pane) != nil
        if info?.agent == nil && !hasAcp {
            explicitTerminalPanes.remove(pane)
            if chatPanes.contains(pane), !explicitChatPanes.contains(pane) {
                setChatActive(false, for: pane, userInitiated: false)
            } else {
                refreshHeaders()
            }
            return
        }
        explicitChatPanes.remove(pane)
        if allowAutoActivate,
           Self.shouldAutoActivateChat(
               hasAcpSession: hasAcp,
               defaultView: SessionManager.shared.config.agentDefaultView,
               supportsChat: SessionManager.shared.supportsAgentChat(for: pane),
               explicitTerminal: explicitTerminalPanes.contains(pane),
               alreadyChat: chatPanes.contains(pane)
           ) {
            setChatActive(true, for: pane, userInitiated: false)
        } else {
            refreshHeaders()
        }
    }

    /// Reconciles Chat mode for currently visible panes (when the hosting window is visible) so
    /// panes skipped while hidden behind a zoomed split, minimized/hidden floating card, or
    /// inactive window apply `default_view = "chat"` once revealed while honoring explicit
    /// Terminal overrides.
    func reconcileVisibleAgentChatModes(for panes: [PaneKey]? = nil) {
        guard window?.isVisible == true else { return }
        let visible = Set(visiblePaneIds)
        let candidates = panes ?? visiblePaneIds
        for pane in candidates where visible.contains(pane) {
            syncAgentChatMode(
                for: pane,
                info: SessionManager.shared.panes[pane],
                allowAutoActivate: true
            )
        }
    }

    private func teardownChat(for pane: PaneKey, clearExplicit: Bool) {
        chatPanes.remove(pane)
        chatDrawerOpenPanes.remove(pane)
        chatDrawerRatios.removeValue(forKey: pane)
        if draggingChatDrawerPane == pane {
            draggingChatDrawerPane = nil
        }
        if findBarOwnerPane == pane {
            if let bar = findBar, !bar.isHidden {
                bar.closeBar(for: pane)
            } else {
                findBarOwnerPane = nil
            }
        }
        if let divider = chatDrawerDividers.removeValue(forKey: pane) {
            divider.removeFromSuperview()
        }
        if clearExplicit {
            explicitTerminalPanes.remove(pane)
            explicitChatPanes.remove(pane)
        }
        AgentStreamStore.shared.unsubscribe(pane)
        if let ctrl = chatControllers.removeValue(forKey: pane) {
            ctrl.teardown()
            ctrl.view.removeFromSuperview()
        }
    }

    /// Records the focused pane without touching the responder chain (called by the view
    /// itself when it becomes first responder).
    func setFocusedPane(_ pane: PaneKey) {
        setFocusedSurface(.pane(pane))
    }

    func setFocusedSurface(_ surface: SurfaceKey) {
        guard surfaceView(for: surface) != nil else { return }
        let changed = surface != focusedSurface
        if changed { focusMoves += 1 }
        focusedSurface = surface
        if case .browser(let bid) = surface {
            BrowserManager.shared.noteFocused(bid)
        }
        if root.containsSurface(surface) {
            lastTiledSurfaceFocus = surface
        } else if let i = floating.firstIndex(where: { $0.surfaceKey == surface }), i != floating.count - 1 {
            // A card with the focus comes to the front.
            floating.append(floating.remove(at: i))
            restack()
            window?.invalidateCursorRects(for: self)
            SessionManager.shared.scheduleLayoutSave()
        }
        for view in views.values { view.needsRender = true }
        if changed { refreshHeaders() }
        if changed { updateDimming() }
        // Cards draw their focus in their outline, with or without the splits' headers.
        if changed && (showsHeaders || !floating.isEmpty) { layoutPanes() }
        if changed && !showsHeaders { updateFocusRing(frames: visibleSurfaceFrames, cards: false) }
        if changed {
            controller?.focusedPaneChanged(in: self)
        }
    }

    func moveFocus(_ direction: FocusDirection) {
        guard zoomedSurface == nil, let target = neighbor(of: focusedSurface, direction, cards: true) else { return }
        focusSurface(target)
    }

    func surfaceLayoutFrame(for surface: SurfaceKey) -> CGRect? {
        guard let base = surfaceView(for: surface)?.frame else { return nil }
        if case .pane(let pk) = surface, isChatDrawerOpen(pk), let chatFrame = chatControllers[pk]?.view.frame {
            return base.union(chatFrame)
        }
        return base
    }

    /// The surface next to `surface` in `direction`, among the splits and, with `cards`, the cards.
    private func neighbor(of surface: SurfaceKey, _ direction: FocusDirection, cards: Bool = false) -> SurfaceKey? {
        guard let currentFrame = surfaceLayoutFrame(for: surface) else { return nil }
        let candidates = surfaceIds.compactMap { s -> (SurfaceKey, CGRect)? in
            guard s != surface,
                  root.containsSurface(s) || (cards && !isCardHiddenSurface(s)),
                  let frame = surfaceLayoutFrame(for: s) else {
                return nil
            }
            return (s, frame)
        }
        return SplitLayoutGeometry.neighbor(of: currentFrame, among: candidates, direction)
    }

    /// The frame next to `cur` in `direction`: overlapping ones first, then the closest. A card
    /// and a pane it lies over go by their centers.
    static func neighbor(of cur: CGRect, among frames: [(PaneKey, CGRect)],
                         _ direction: FocusDirection) -> PaneKey? {
        SplitLayoutGeometry.neighbor(of: cur, among: frames, direction)
    }

    /// The swap target for `movePane(_:)`, or `nil` when zoomed, floating, or without a neighbor.
    func movePaneTarget(_ direction: FocusDirection) -> SurfaceKey? {
        guard zoomedSurface == nil, root.containsSurface(focusedSurface) else { return nil }
        return neighbor(of: focusedSurface, direction)
    }

    /// Swaps the focused surface with its neighbour in `direction`; the focus stays on it.
    func movePane(_ direction: FocusDirection) {
        guard let target = movePaneTarget(direction) else {
            return
        }
        root = root.swappingSurfaces(focusedSurface, target)
        layoutPanes()
        window?.invalidateCursorRects(for: self)
        SessionManager.shared.scheduleLayoutSave()
    }

    /// Zooms `pane` (true), restores the splits (false), or toggles (nil).
    func zoom(_ pane: PaneKey, _ on: Bool?) {
        zoomSurface(.pane(pane), on)
    }

    func zoomSurface(_ surface: SurfaceKey, _ on: Bool?) {
        if isFloatingSurface(surface) {
            zoomCardSurface(surface, on)
            return
        }
        guard root.containsSurface(surface) else { return }
        if on ?? (zoomedSurface != surface) {
            guard root.surfaces.count > 1 else { return }
            if focusedSurface != surface { focusSurface(surface) }
            transitionZoom { zoomedSurface = surface }
        } else {
            guard zoomedSurface != nil else { return }
            transitionZoom { zoomedSurface = nil }
        }
        window?.invalidateCursorRects(for: self)
        SessionManager.shared.withdrawNotificationsOnScreen()
        SessionManager.shared.scheduleLayoutSave()
    }

    func toggleZoom() {
        if isFloatingSurface(focusedSurface) {
            zoomCardSurface(focusedSurface, nil)
            return
        }
        guard root.surfaces.count > 1 || zoomedSurface != nil else { return }
        transitionZoom { zoomedSurface = zoomedSurface == nil ? focusedSurface : nil }
        window?.invalidateCursorRects(for: self)
        if let responder = activeResponder(for: focusedSurface) { window?.makeFirstResponder(responder) }
        SessionManager.shared.withdrawNotificationsOnScreen()
        SessionManager.shared.scheduleLayoutSave()
    }

    func equalize() {
        root = root.equalized()
        layoutPanes()
        window?.invalidateCursorRects(for: self)
        SessionManager.shared.scheduleLayoutSave()
    }

    func resizeFocused(axis: SplitAxis, delta: CGFloat) {
        let (node, done) = root.resizingSurface(focusedSurface, axis: axis, delta: delta)
        guard done else { return }
        root = node
        layoutPanes()
        window?.invalidateCursorRects(for: self)
        SessionManager.shared.scheduleLayoutSave()
    }

    func resizePane(_ pane: PaneKey, dir: SplitDirName, deltaCells: Int, targetCells: Int?) {
        let axis: SplitAxis = (dir == .left || dir == .right) ? .horizontal : .vertical
        let cell = gridMetrics?.cell ?? CGSize(width: 8, height: 16)
        let cellDim = max(1, axis == .horizontal ? cell.width : cell.height)

        let updated: SplitNode
        let changed: Bool
        if let targetCells {
            if targetCells == 0 || targetCells >= Int(UInt16.max) {
                (updated, changed) = root.settingPaneShare(pane, axis: axis, targetFraction: 0.95, maximizeAncestors: true)
            } else {
                guard let container = root.enclosingSplitContainer(for: pane, axis: axis, in: splitArea, gap: splitGap) else {
                    return
                }
                let fallbackSize = SessionManager.shared.defaultContentSize()
                let rawDim = axis == .horizontal ? container.width : container.height
                let effectiveDim = rawDim > splitGap + 1 ? rawDim : (axis == .horizontal ? fallbackSize.width : fallbackSize.height)
                let avail = max(1, effectiveDim - splitGap)
                let targetFraction = min(0.95, max(0.05, (CGFloat(targetCells) * cellDim) / avail))
                (updated, changed) = root.settingPaneShare(pane, axis: axis, targetFraction: targetFraction, maximizeAncestors: false)
            }
        } else {
            guard deltaCells != 0,
                  let container = root.enclosingSplitContainer(for: pane, axis: axis, in: splitArea, gap: splitGap) else {
                return
            }
            let fallbackSize = SessionManager.shared.defaultContentSize()
            let rawDim = axis == .horizontal ? container.width : container.height
            let effectiveDim = rawDim > splitGap + 1 ? rawDim : (axis == .horizontal ? fallbackSize.width : fallbackSize.height)
            let avail = max(1, effectiveDim - splitGap)
            let deltaFraction = (CGFloat(deltaCells) * cellDim) / avail
            (updated, changed) = root.resizingPane(pane, axis: axis, deltaFraction: deltaFraction)
        }
        guard changed else { return }
        root = updated
        layoutPanes()
        window?.invalidateCursorRects(for: self)
        SessionManager.shared.scheduleLayoutSave()
    }

    /// Detaches every view (tab closing or un-caching).
    func detachAll() {
        dividerMotion.stop()
        for pane in Array(chatControllers.keys) {
            teardownChat(for: pane, clearExplicit: true)
        }
        for view in views.values {
            view.detach()
        }
        finishLayoutMove()
        for ctrl in browserControllers.values {
            ctrl.view.removeFromSuperview()
        }
        browserControllers.removeAll()
        for ctrl in blockControllers.values {
            ctrl.view.removeFromSuperview()
        }
        blockControllers.removeAll()
        updateBlockClickMonitor()
        for cardView in pinnedOutputViews.values {
            cardView.removeFromSuperview()
        }
        pinnedOutputViews.removeAll()
        pinnedOutputCards.removeAll()
    }

    // MARK: Pinned command output cards

    func pinnedOutputCardRect(_ model: PinnedOutputCardModel, in area: NSRect? = nil) -> CGRect {
        FloatingGeometry.pinnedOutputRect(model.fractionRect, in: area ?? paneArea, minSize: PinnedOutputCardView.minSize)
    }

    func pinnedOutputViewForTesting(_ id: UUID) -> PinnedOutputCardView? {
        pinnedOutputViews[id]
    }

    var pinnedOutputCardFrames: [CGRect] {
        pinnedOutputCards.compactMap { card in
            guard let view = pinnedOutputViews[card.id], !view.isHidden else { return nil }
            return view.frame
        }
    }

    @discardableResult
    func addPinnedOutputCard(_ model: PinnedOutputCardModel) -> Bool {
        if let idx = pinnedOutputCards.firstIndex(where: { $0.id == model.id }) {
            pinnedOutputCards[idx] = model
            pinnedOutputViews[model.id]?.update(model: model)
            focusPinnedOutputCard(model.id)
            return true
        }
        while pinnedOutputCards.count >= PinnedOutputCardModel.maxCardsPerTab {
            let evicted = pinnedOutputCards.removeFirst()
            pinnedOutputViews.removeValue(forKey: evicted.id)?.removeFromSuperview()
        }
        pinnedOutputCards.append(model)
        let cardView = PinnedOutputCardView(model: model)
        cardView.areaProvider = { [weak self] in self?.paneArea ?? .zero }
        cardView.onFocus = { [weak self] id in self?.focusPinnedOutputCard(id) }
        cardView.onCopy = { [weak self] m in
            self?.views[m.sourcePane]?.showToast("Copied pinned output")
                ?? self?.focusedView?.showToast("Copied pinned output")
        }
        cardView.onClose = { [weak self] id in self?.removePinnedOutputCard(id) }
        cardView.onGeometryChange = { [weak self] id, fraction in
            self?.updatePinnedOutputCardFrame(id, fractionRect: fraction)
        }
        pinnedOutputViews[model.id] = cardView
        addSubview(cardView)
        restack()
        layoutPinnedOutputCards(in: paneArea)
        window?.invalidateCursorRects(for: self)
        return true
    }

    func removePinnedOutputCard(_ id: UUID) {
        pinnedOutputCards.removeAll { $0.id == id }
        pinnedOutputViews.removeValue(forKey: id)?.removeFromSuperview()
        window?.invalidateCursorRects(for: self)
    }

    func focusPinnedOutputCard(_ id: UUID) {
        guard let idx = pinnedOutputCards.firstIndex(where: { $0.id == id }) else { return }
        if idx != pinnedOutputCards.count - 1 {
            let card = pinnedOutputCards.remove(at: idx)
            pinnedOutputCards.append(card)
            restack()
            window?.invalidateCursorRects(for: self)
        }
    }

    func updatePinnedOutputCardFrame(_ id: UUID, fractionRect: CGRect) {
        guard let idx = pinnedOutputCards.firstIndex(where: { $0.id == id }) else { return }
        pinnedOutputCards[idx].fractionRect = fractionRect
    }

    private func layoutPinnedOutputCards(in area: NSRect) {
        for card in pinnedOutputCards {
            guard let view = pinnedOutputViews[card.id] else { continue }
            view.frame = pinnedOutputCardRect(card, in: area)
        }
    }

    // MARK: Find bar

    func isTerminalFindBarFocused(for pane: PaneKey) -> Bool {
        guard let bar = findBar, !bar.isHidden,
              findBarOwnerPane == pane,
              let responder = window?.firstResponder as? NSView else {
            return false
        }
        return responder.isDescendant(of: bar)
    }

    func showFindBar() {
        if findBar == nil {
            let bar = FindBar()
            bar.content = self
            addSubview(bar, positioned: .above, relativeTo: nil)
            findBar = bar
        }
        guard let bar = findBar else { return }
        if let previousOwner = findBarOwnerPane, previousOwner != focusedPane {
            bar.clearSearch(for: previousOwner)
        }
        findBarOwnerPane = focusedPane
        bar.isHidden = false
        layoutPanes()
        views.values.forEach { $0.layoutOverlays() }
        bar.activate()
    }

    func hideFindBar() {
        guard let bar = findBar, !bar.isHidden else { return }
        let hadFindFocus = (window?.firstResponder as? NSView)?.isDescendant(of: bar) ?? false
        let owner = findBarOwnerPane
        findBarOwnerPane = nil
        bar.isHidden = true
        views.values.forEach { $0.layoutOverlays() }
        guard hadFindFocus || owner == nil || owner == focusedPane else { return }
        if let owner, owner == focusedPane, isChatDrawerOpen(owner),
           let tv = views[owner], !tv.isHiddenOrHasHiddenAncestor {
            window?.makeFirstResponder(tv)
        } else if let responder = activeResponder(for: focusedSurface), !responder.isHiddenOrHasHiddenAncestor {
            window?.makeFirstResponder(responder)
        }
    }

    // MARK: Notices

    /// Shows `notices` stacked in the bottom right (see `Notices`).
    func setNotices(_ notices: [Notice]) {
        for badge in noticeBadges { badge.removeFromSuperview() }
        noticeBadges = notices.map { NoticeBadge($0) }
        for badge in noticeBadges {
            addSubview(badge, positioned: .above, relativeTo: nil)
        }
        layoutPanes()
        for badge in noticeBadges { window?.invalidateCursorRects(for: badge) }
    }

    // MARK: Pane headers

    func copyModeState(for pane: PaneKey) -> CopyModeState? {
        views[pane]?.copyModeState
    }

    /// Re-reads titles and focus into the headers (pane info changed, focus moved, theme).
    func refreshHeaders() {
        for (id, header) in headers { header.update(focused: id == focusedSurface) }
        for view in views.values where view.isInCopyMode {
            view.updateCopyModeOverlay()
        }
        minimizedBar.refresh()
        placedSurfaceChips.values.forEach { $0.refresh() }
        if !minimizedBar.isHidden || !placedSurfaceChips.isEmpty { layoutBottomRight(in: paneArea) }
        if showsHeaders { updateBackdrop() }
    }

    /// After a config reload: headers turned on or off, or the theme changed.
    func applyConfig() {
        if SessionManager.shared.config.paneHeaders != .hover {
            hoveredHeaderSurface = nil
        }
        for badge in noticeBadges { badge.applyTheme() }
        minimizedBar.refresh()
        placedSurfaceChips.values.forEach { $0.refresh() }
        findBar?.applyTheme()
        pinnedOutputViews.values.forEach { $0.applyTheme() }
        views.values.forEach {
            $0.needsRender = true
            if $0.isInCopyMode { $0.updateCopyModeOverlay() }
            $0.updateStickyCommandHeader()
            if $0.lastMouseLocation != nil {
                $0.updateHover(modifiers: NSEvent.modifierFlags)
            } else if SessionManager.shared.config.commandBlocksGutter == .off {
                $0.hoveredBlockId = nil
            }
        }
        browserControllers.values.forEach { $0.applyTheme() }
        blockControllers.values.forEach { $0.applyTheme() }
        chatDrawerDividers.values.forEach { $0.applyTheme() }
        layoutPanes()
        refreshHeaders()
        window?.invalidateCursorRects(for: self)
    }

    // MARK: Persistence

    func tabLayout(title: String?, handoff: String? = nil, wall: [WallOrigin]? = nil,
                   pinned: Bool? = nil, muted: Bool? = nil, unread: Bool? = nil) -> TabLayout {
        // When owned by a `TabItem`, never fall through to `controller`'s metadata (which belongs
        // to the window's *selected* tab, not an unselected background tab).
        let resolvedHandoff = handoff ?? (tab != nil ? tab?.handoffID : controller?.handoffID)
        let resolvedWall = wall ?? (tab != nil ? tab?.wall : controller?.wall)
        let resolvedPinned = pinned ?? (tab != nil ? tab?.pinned : controller?.pinned)
        let resolvedMuted = muted ?? (tab != nil ? tab?.muted : controller?.muted)
        let resolvedUnread = unread ?? (tab != nil ? tab?.unread : controller?.unread)
        let floatingPanes = floating.compactMap(\.savedPane)
        let floatingBrowsers = floating.compactMap(\.savedBrowser)
        let floatingPluginBlocks = floating.compactMap(\.savedPluginBlock)
        let floatingOrder = floating.map(\.floatingSurfaceRef)
        let focusedBlockKey = focusedSurface.pluginBlockKey
        let zoomedBlockKey = zoomedSurface?.pluginBlockKey
        return TabLayout(title: title, root: root.layoutNode, focused: focusedPane.id, zoomed: zoomedPane?.id,
                         handoff: resolvedHandoff,
                         wall: resolvedWall,
                         floating: floatingPanes.isEmpty ? nil : floatingPanes,
                         floatingBrowsers: floatingBrowsers.isEmpty ? nil : floatingBrowsers,
                         floatingPluginBlocks: floatingPluginBlocks.isEmpty ? nil : floatingPluginBlocks,
                         floatingOrder: floatingOrder.isEmpty ? nil : floatingOrder,
                         floatingHidden: floatingHidden ? true : nil,
                         focusedBrowser: focusedSurface.browserID,
                         zoomedBrowser: zoomedSurface?.browserID,
                         focusedPluginBlock: focusedBlockKey?.id,
                         focusedPluginBlockHost: focusedBlockKey?.host,
                         zoomedPluginBlock: zoomedBlockKey?.id,
                         zoomedPluginBlockHost: zoomedBlockKey?.host,
                         pinned: resolvedPinned == true ? true : nil,
                         muted: resolvedMuted == true ? true : nil,
                         unread: resolvedUnread == true ? true : nil)
    }

    /// The host of this tab's panes (or browser / plugin block surfaces when panelless).
    var host: HostId {
        root.panes.first?.host
            ?? floating.compactMap(\.target.paneKey).first?.host
            ?? root.browsers.first?.effectiveHost
            ?? floating.compactMap(\.browserSpec).first?.effectiveHost
            ?? root.pluginBlocks.first?.effectiveHost
            ?? floating.compactMap(\.pluginBlockSpec).first?.effectiveHost
            ?? localHost
    }
}
