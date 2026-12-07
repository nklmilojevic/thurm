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
        didSet { panesChanged(from: oldValue.panes + floating.map(\.pane)) }
    }
    private(set) var views: [PaneKey: TerminalView] = [:]
    private var headers: [PaneKey: PaneHeader] = [:]
    private(set) var chatPanes: Set<PaneKey> = []
    private(set) var explicitTerminalPanes: Set<PaneKey> = []
    private var chatControllers: [PaneKey: AgentChatPaneController] = [:]
    private let backdrop = SplitBackdrop()
    private let chrome = CardChrome()
    /// `window.active_pane_border` without pane headers: the ring around the focused pane (the
    /// cards draw their own).
    private let focusRing = FocusRing()
    private(set) var focusedPane: PaneKey
    /// How many times the focus went to another pane.
    private(set) var focusMoves = 0
    var zoomedPane: PaneKey?
    /// Panes floating above the splits, back to front (see FloatingPanes.swift).
    var floating: [FloatingCard] = [] {
        didSet { panesChanged(from: root.panes + oldValue.map(\.pane)) }
    }
    /// The cards are hidden (their programs keep running) until shown again.
    var floatingHidden = false
    /// The cards on screen: none while hidden, and never the minimized ones.
    var shownCards: [FloatingCard] { floatingHidden ? [] : floating.filter { !$0.minimized } }
    let minimizedBar = MinimizedCardsBar()
    /// The chips of minimized cards dragged out of the row, by pane.
    var placedChips: [PaneKey: MinimizedCardChip] = [:]
    /// Each card's fill and outline, by pane.
    private var cardParts: [PaneKey: (back: FloatingCardBack, rim: FloatingCardRim)] = [:]
    /// The pane of the splits focused last: where they split while a card has the focus.
    private var lastTiledFocus: PaneKey?
    /// Where docked panes floated, for when they float again.
    var floatedFrames: [PaneKey: CGRect] = [:]
    /// Closing panes that were cards: they shrink in place instead of into a split edge.
    private var leavingCards: Set<PaneKey> = []
    let dockIndicator = DockIndicator()
    /// A card whose edges a drag is moving: the edges, and its rectangle and the pointer at the
    /// start.
    var resizing: (pane: PaneKey, edges: FloatingEdges, start: CGRect, from: NSPoint)?

    private(set) var findBar: FindBar?
    private var noticeBadges: [NoticeBadge] = []
    private(set) var pinnedOutputCards: [PinnedOutputCardModel] = []
    private var pinnedOutputViews: [UUID: PinnedOutputCardView] = [:]
    var dragging: SplitDivider?
    var isInteractivelyResizing: Bool { dragging != nil || resizing != nil }
    /// Pane rectangles where a layout move (zoom, a pane opening or closing) started;
    /// `layoutProgress` eases them to the layout.
    private var motionFrom: [PaneKey: CGRect] = [:]
    private var layoutProgress = Tween(1)
    /// The time `layoutPanes` lays out for while a move is recorded (see `playMove`).
    private var layoutClock: CFTimeInterval?
    /// Layers playing the move's frames, and which move that is.
    private var movingLayers: [CALayer] = []
    private var moveGeneration = 0
    /// Panes opening in the current move, from the split edge they grow out of.
    private var entering: [PaneKey: CGRect] = [:]
    /// Panes closing in the current move: their views (detached, showing their last frame) and
    /// headers, and the split edge they shrink into. They go once the move settles.
    private var leaving: [PaneKey: (view: TerminalView, header: PaneHeader?, to: CGRect)] = [:]
    /// Path of the divider under the pointer or being dragged, and how far its highlight has
    /// eased in.
    /// Highlighted divider & hover header reveal state.
    private var highlightedPath: [Bool]?
    private var dividerEmphasis = Tween(0)
    private let dividerMotion = MotionDriver()
    private(set) var hoveredHeaderPane: PaneKey?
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

    /// Persistent pane headers show while more than one pane is on screen (`window.pane_headers == "always"`),
    /// and always in `fullHeight` mode or under the horizontal tab strip.
    var showsHeaders: Bool {
        SessionManager.shared.config.paneHeaders == .always
            && ((zoomedPane == nil && root.panes.count > 1) || fullHeight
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

    var visibleFrames: [(PaneKey, CGRect)] { frames(at: layoutTime) }

    /// Each visible pane's rectangle at `now`: its card with headers, else its whole view. During
    /// a layout move, the rectangles on the way from where the panes were.
    private func frames(at now: CFTimeInterval) -> [(PaneKey, CGRect)] {
        let targets = targetFrames
        guard !layoutProgress.isFinished(at: now) else { return targets }
        let t = CGFloat(layoutProgress.value(at: now))
        let moving = targets.map { id, rect in
            (id, SplitLayoutGeometry.blend(motionFrom[id] ?? entering[id] ?? motionFrom.values.first ?? rect, rect, t))
        }
        // Panes hidden by a zoom hold their old rectangles until it settles; closing ones
        // shrink into their split edge.
        let held = motionFrom.filter { id, _ in leaving[id] == nil && !targets.contains { $0.0 == id } }
        let closing = leaving.compactMap { id, pane in
            motionFrom[id].map { (id, SplitLayoutGeometry.blend($0, pane.to, t)) }
        }
        return moving + held.map { ($0.key, $0.value) } + closing
    }

    /// How much of a pane's content shows during a layout move: opening panes fade in, closing
    /// ones fade out (see `Motion.crossFade`).
    private func contentOpacity(_ id: PaneKey, at now: CFTimeInterval) -> CGFloat {
        guard !layoutProgress.isFinished(at: now) else { return 1 }
        let t = layoutProgress.value(at: now)
        if entering[id] != nil { return CGFloat(Motion.crossFade(t, appearing: true)) }
        if leaving[id] != nil { return CGFloat(Motion.crossFade(t, appearing: false)) }
        return 1
    }

    var targetFrames: [(PaneKey, CGRect)] {
        let tiled = zoomedPane.map { [($0, showsHeaders ? splitArea : paneArea)] }
            ?? root.frames(in: splitArea, gap: splitGap)
        return tiled + shownCards.map { ($0.pane, cardRect($0)) }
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
    var cardFrames: [(PaneKey, CGRect)] {
        let frames = Dictionary(visibleFrames, uniquingKeysWith: { first, _ in first })
        return shownCards.compactMap { card in frames[card.pane].map { (card.pane, $0) } }
    }

    init(root: SplitNode, focused: PaneKey, zoomed: PaneKey?, floating: [FloatingPane] = [],
         floatingHidden: Bool = false) {
        self.root = root
        let panes = root.panes
        var seen = Set(panes)
        self.floating = floating.filter { seen.insert($0.pane).inserted }.map(FloatingCard.init)
        self.floatingHidden = floatingHidden && !self.floating.isEmpty
        // Hidden and minimized cards don't take the focus.
        if self.floatingHidden { seen = Set(panes) }
        for card in self.floating where card.minimized { seen.remove(card.pane) }
        self.focusedPane = seen.contains(focused) ? focused : (panes.first ?? focused)
        self.lastTiledFocus = panes.contains(focused) ? focused : panes.first
        if let z = zoomed, panes.contains(z) { self.zoomedPane = z } else { self.zoomedPane = nil }
        super.init(frame: NSRect(x: 0, y: 0, width: 800, height: 600))
        autoresizingMask = [.width, .height]
        addSubview(backdrop)
        addSubview(chrome)
        addSubview(focusRing)
        addSubview(dockIndicator)
        addSubview(minimizedBar)
        minimizedBar.onRestore = { [weak self] pane in self?.focus(pane) }
        minimizedBar.onPress = { [weak self] pane, event in self?.trackChipDrag(pane, from: event) ?? false }
        registerForDraggedTypes([TabSidebarViewController.dragType])
        syncViews()
        setNotices(Notices.shared.current)
    }

    required init?(coder: NSCoder) {
        fatalError("init(coder:) is not supported")
    }

    override var isFlipped: Bool { true }

    /// The tab's panes: those of the splits, then the floating ones.
    var paneIds: [PaneKey] { root.panes + floating.map(\.pane) }

    private func panesChanged(from old: [PaneKey]) {
        let now = paneIds
        if Set(old) != Set(now) {
            SessionManager.shared.tabHistory.tabChanged(from: old, to: now)
            SessionManager.shared.invalidateLiveTabIndex()
        }
    }
    var isEmpty: Bool { views.isEmpty }
    var focusedView: TerminalView? { views[focusedPane] }

    func isFloating(_ pane: PaneKey) -> Bool { floating.contains { $0.pane == pane } }
    func isMinimized(_ pane: PaneKey) -> Bool { floating.contains { $0.pane == pane && $0.minimized } }
    func isCardHidden(_ pane: PaneKey) -> Bool { isFloating(pane) && (floatingHidden || isMinimized(pane)) }
    func contains(_ pane: PaneKey) -> Bool { root.contains(pane) || isFloating(pane) }
    /// Whether `pane` can float: a pane of the splits, which keep another.
    func canFloat(_ pane: PaneKey) -> Bool { root.contains(pane) && root.panes.count > 1 }

    /// Panes currently on screen (all panes, or only the zoomed one and the floating ones).
    var visiblePaneIds: [PaneKey] {
        (zoomedPane.map { [$0] } ?? root.panes) + shownCards.map(\.pane)
    }

    var hasMultipleVisiblePanes: Bool { visiblePaneIds.count > 1 }

    // MARK: View management

    /// Creates views for new panes and removes views of panes no longer in the tree. With
    /// `keepingClosed`, the views of removed panes stay on screen in `leaving` for a layout move
    /// to close (the move fills in where they shrink to).
    private func syncViews(keepingClosed: Bool = false) {
        let ids = Set(paneIds)
        for (id, view) in views where !ids.contains(id) {
            teardownChat(for: id, clearExplicit: true)
            view.detach()
            views.removeValue(forKey: id)
            let header = headers.removeValue(forKey: id)
            if keepingClosed {
                leaving[id] = (view, header, .zero)
            } else {
                view.removeFromSuperview()
                header?.removeFromSuperview()
            }
        }
        for id in Array(chatControllers.keys) where !ids.contains(id) {
            teardownChat(for: id, clearExplicit: true)
        }
        for id in paneIds where views[id] == nil {
            let view = TerminalView(pane: id)
            view.onSurfaceDrawn = { [weak self] in self?.updateBackdrop() }
            views[id] = view
            addSubview(view, positioned: .below, relativeTo: chrome)
        }
        for (id, parts) in cardParts where !isFloating(id) && !(keepingClosed && leaving[id] != nil) {
            parts.back.removeFromSuperview()
            parts.rim.removeFromSuperview()
            cardParts.removeValue(forKey: id)
        }
        for card in floating where cardParts[card.pane] == nil {
            let parts = (back: FloatingCardBack(), rim: FloatingCardRim())
            addSubview(parts.back)
            addSubview(parts.rim)
            cardParts[card.pane] = parts
        }
        restack()
        needsLayout = true
        updateBackdrop()
    }

    /// Orders the subviews: the splits under their chrome, then the cards back to front (each
    /// its fill, terminal, header and outline), the dock indicator, and overlays (find bar,
    /// notices) on top. Sorted in place: a view being clicked is never taken out of the window.
    func restack() {
        var rank: [ObjectIdentifier: Int] = [:]
        func set(_ view: NSView?, _ r: Int) { if let view { rank[ObjectIdentifier(view)] = r } }
        for (i, view) in subviews.enumerated() { rank[ObjectIdentifier(view)] = 100_000 + i }
        set(backdrop, 0)
        for (i, view) in subviews.enumerated() where view is TerminalView {
            set(view, 100 + i)
        }
        for (i, view) in subviews.enumerated() where view is AgentChatHostView {
            set(view, 150 + i)
        }
        for (i, view) in subviews.enumerated() where view is PaneHeader {
            set(view, 200 + i)
        }
        set(chrome, 10_000)
        set(focusRing, 10_001)
        let cards = floating.map(\.pane) + leavingCards.sorted { $0.id < $1.id }
        for (i, id) in cards.enumerated() {
            let base = 20_000 + i * 5
            set(cardParts[id]?.back, base)
            set(views[id] ?? leaving[id]?.view, base + 1)
            set(chatControllers[id]?.view, base + 2)
            set(headers[id] ?? leaving[id]?.header, base + 3)
            set(cardParts[id]?.rim, base + 4)
        }
        for (i, card) in pinnedOutputCards.enumerated() {
            set(pinnedOutputViews[card.id], 25_000 + i)
        }
        set(minimizedBar, 40_000)
        for chip in placedChips.values { set(chip, 40_001) }
        if let overlay = controller?.cursorEffectOverlayIfLoaded, overlay.superview === self {
            set(overlay, 49_000)
        }
        set(dockIndicator, 50_000)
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
        (zoomedPane == nil && root.panes.count > 1)
            || controller?.tabSplit != nil
            || (window as? TerminalWindow)?.tabStrip != nil
    }

    /// Evaluates hover-reveal pane headers at `localPoint` (in `TabContentView` coordinates).
    func updateHeaderHover(at localPoint: CGPoint?) {
        let mode = SessionManager.shared.config.paneHeaders
        guard mode == .hover else {
            if hoveredHeaderPane != nil {
                hoveredHeaderPane = nil
                layoutPanes()
            }
            return
        }
        let frames = visibleFrames
        let tiled = frames.filter { cardParts[$0.0] == nil }
        var occluding = frames.filter { cardParts[$0.0] != nil }.map(\.1)
        if let bar = findBar, !bar.isHidden { occluding.append(bar.frame) }
        if !minimizedBar.isHidden { occluding.append(minimizedBar.frame) }
        for chip in placedChips.values where !chip.isHidden { occluding.append(chip.frame) }
        for card in pinnedOutputCards {
            if let view = pinnedOutputViews[card.id], !view.isHidden {
                occluding.append(view.frame)
            }
        }
        let suppressed = CommandPalette.shared.isVisible || MenuTrackingMonitor.shared.isTracking
        let next = PaneHeaderHoverPolicy.hoveredPane(
            mode: mode,
            point: localPoint,
            tiledFrames: tiled,
            occludingFrames: occluding,
            currentHovered: hoveredHeaderPane,
            headerHeight: PaneHeader.height,
            allowsHover: allowsHoverHeaders,
            isSuppressed: suppressed
        )
        guard next != hoveredHeaderPane else { return }
        hoveredHeaderPane = next
        layoutPanes()
    }

    /// Test helper: the active header view for `pane` if visible on screen.
    func headerForTesting(_ pane: PaneKey) -> PaneHeader? {
        guard let h = headers[pane], !h.isHidden else { return nil }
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
        if placedChips.values.contains(where: { !$0.isHidden && $0.frame.contains(local) }) {
            return super.hitTest(point)
        }
        if pinnedOutputCards.contains(where: { card in
            guard let view = pinnedOutputViews[card.id], !view.isHidden else { return false }
            return view.frame.contains(local)
        }) {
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
        let frames = visibleFrames
        let controls = titlebarControlsMaxX
        let visible = Set(frames.map(\.0))
        if let hovered = hoveredHeaderPane,
           !visible.contains(hovered) || isFloating(hovered) || !allowsHoverHeaders {
            hoveredHeaderPane = nil
        }
        for (id, view) in views {
            let isVisible = visible.contains(id)
            let inChat = chatPanes.contains(id)
            let shouldHideTerminal = !isVisible || inChat
            if view.isHidden != shouldHideTerminal {
                view.isHidden = shouldHideTerminal
                view.visibilityChanged()
            }
            headers[id]?.isHidden = !isVisible
            if let chat = chatControllers[id] {
                chat.view.isHidden = !isVisible || !inChat
            }
        }
        for (id, parts) in cardParts {
            parts.back.isHidden = !visible.contains(id)
            parts.rim.isHidden = !visible.contains(id)
        }
        updateDimming()
        let now = layoutTime
        for (id, rect) in frames {
            guard let view = views[id] ?? leaving[id]?.view else { continue }
            let opacity = contentOpacity(id, at: now)
            let cornerRadius: CGFloat = cardParts[id] == nil ? 0 : Self.cardRadius - 1
            view.alphaValue = opacity
            view.layer?.cornerRadius = cornerRadius
            let chat = leaving[id] == nil && chatPanes.contains(id) ? chatControllers[id] : nil
            if let chat {
                chat.view.alphaValue = opacity
                chat.view.layer?.cornerRadius = cornerRadius
                chat.setShowsFloatingTerminalPill(!cards && !isFloating(id))
            }
            if let parts = cardParts[id] {
                layoutCard(id, rect: rect, view: view, parts: parts, opacity: opacity)
                continue
            }
            guard cards else {
                leaving[id]?.header?.isHidden = true
                view.frame = rect
                chat?.view.frame = rect
                if SessionManager.shared.config.paneHeaders == .hover, id == hoveredHeaderPane, leaving[id] == nil {
                    let h = header(for: id)
                    h.isHoverOverlay = true
                    h.isHidden = false
                    h.alphaValue = opacity
                    let height = min(PaneHeader.height, rect.height)
                    h.frame = NSRect(x: rect.minX, y: rect.minY, width: rect.width, height: height)
                    h.leadingInset = PaneHeader.leading
                    h.update(focused: id == focusedPane)
                } else {
                    headers[id]?.isHoverOverlay = false
                    headers[id]?.isHidden = true
                }
                continue
            }
            // Inside the card's 1pt border: the header, then the terminal. Not `insetBy`: a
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
            view.frame = bodyFrame
            chat?.view.frame = bodyFrame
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
                (rect: $0.1, focused: $0.0 == focusedPane && tiled.count > 1)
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
                header.update(focused: id == focusedPane)
            }
        } else {
            let keepHover = SessionManager.shared.config.paneHeaders == .hover ? hoveredHeaderPane : nil
            for (id, header) in headers where cardParts[id] == nil && id != keepHover {
                header.removeFromSuperview()
                headers.removeValue(forKey: id)
            }
        }
        updateFocusRing(frames: tiled, cards: cards)
        for view in views.values {
            view.visibilityChanged()
            if view.isInCopyMode {
                view.updateCopyModeOverlay()
            }
        }
        if let bar = findBar, !bar.isHidden {
            let size = bar.fittingSize
            let width = min(max(size.width, 320), max(200, full.width - 24))
            bar.frame = NSRect(x: full.maxX - width - 12, y: full.minY + 8, width: width,
                               height: max(size.height, 34))
        }
        layoutBottomRight(in: full)
        layoutPinnedOutputCards(in: full)
        updateBackdrop()
        if controller?.selectedTab.content === self {
            controller?.layoutCursorOverlay()
        }
    }

    private func layoutBottomRight(in full: NSRect) {
        var bottom = full.maxY - 10
        layoutPlacedChips(in: full)
        // Chips show while the cards are hidden too: they take no room, and are the way back.
        let chips = floating.filter { $0.minimized && $0.chip == nil }.map(\.pane)
        minimizedBar.panes = chips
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
    private func header(for id: PaneKey) -> PaneHeader {
        if let header = headers[id] ?? leaving[id]?.header { return header }
        let h = PaneHeader(pane: id)
        h.content = self
        headers[id] = h
        addSubview(h, positioned: .below, relativeTo: chrome)
        if cardParts[id] != nil || !showsHeaders { restack() }
        return h
    }

    /// A card in `rect`: its fill and shadow, the header across the top, the terminal below,
    /// and the outline over both.
    private func layoutCard(_ id: PaneKey, rect: CGRect, view: TerminalView,
                            parts: (back: FloatingCardBack, rim: FloatingCardRim), opacity: CGFloat) {
        parts.back.frame = rect
        parts.back.alphaValue = opacity
        parts.rim.frame = rect
        parts.rim.alphaValue = opacity
        parts.rim.update(focused: id == focusedPane)
        let header = header(for: id)
        header.isHidden = false
        header.alphaValue = opacity
        let inner = CGRect(x: rect.minX + 1, y: rect.minY + 1, width: max(0, rect.width - 2),
                           height: max(0, rect.height - 2))
        header.leadingInset = headerInset(inner: inner, rect: rect, controls: titlebarControlsMaxX)
        header.frame = NSRect(x: inner.minX, y: inner.minY, width: inner.width, height: PaneHeader.height)
        header.update(focused: id == focusedPane)
        let bodyFrame = terminalFrame(in: rect, cards: true)
        view.frame = bodyFrame
        if chatPanes.contains(id), leaving[id] == nil, let chat = chatControllers[id] {
            chat.view.frame = bodyFrame
            chat.setShowsFloatingTerminalPill(false)
        }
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
        if zoomedPane != nil { return [] }
        return root.dividers(in: splitArea, gap: splitGap)
    }

    /// Places the ring around the focused pane, shown with `window.active_pane_border` while the
    /// tab shows several panes and no cards (which outline the focused one themselves).
    private func updateFocusRing(frames: [(PaneKey, CGRect)], cards: Bool) {
        let rect = frames.first { $0.0 == focusedPane }?.1
        let on = SessionManager.shared.config.activePaneBorder && !cards && frames.count > 1
        focusRing.frame = bounds
        focusRing.ring = on ? rect : nil
        focusRing.refresh()
    }

    /// Dims every pane but the focused one while the tab shows several.
    private func updateDimming() {
        let multiple = hasMultipleVisiblePanes
        for (id, view) in views {
            let dimmed = multiple && id != focusedPane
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

    /// Runs a zoom change as a move: the panes glide from where they were to the new layout.
    private func transitionZoom(_ change: () -> Void) {
        transitionLayout {
            change()
            if let z = zoomedPane, let view = views[z] {
                addSubview(view, positioned: .below, relativeTo: chrome)
            }
        }
    }

    /// Runs a layout change as a move: the panes glide from where they were to the new layout,
    /// new panes grow out of their split edge and fade in, and closed ones shrink into theirs
    /// and fade out. Terminals hold their grid until it settles, so the text does not reflow
    /// per frame; a new pane sizes its grid for its place first, so it opens at its final size.
    func transitionLayout(_ change: () -> Void) {
        let duration = Motion.duration(Motion.paneSettle)
        let from = Dictionary(frames(at: CACurrentMediaTime()), uniquingKeysWith: { first, _ in first })
        let oldRoot = root
        let oldCards = Set(floating.map(\.pane))
        let before = Set(views.keys)
        finishLayoutMove()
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
        for id in Set(views.keys).subtracting(before) {
            guard let rect = targets[id] else { continue }
            if isFloating(id) {
                // A new card grows a little where it lands as it fades in.
                entering[id] = rect.insetBy(dx: rect.width * 0.06, dy: rect.height * 0.06)
            } else {
                guard let side = root.side(of: id) else { continue }
                entering[id] = SplitNode.collapsed(rect, axis: side.axis, second: side.second)
            }
            // The new terminal takes its final grid size, unseen, before the move starts.
            if let view = views[id] {
                view.alphaValue = 0
                view.frame = terminalFrame(in: rect, cards: cards || isFloating(id))
            }
        }
        leavingCards = Set(leaving.keys).intersection(oldCards)
        for id in leaving.keys {
            // A card shrinks a little where it is as it fades.
            if leavingCards.contains(id), let rect = from[id] {
                leaving[id]?.to = rect.insetBy(dx: rect.width * 0.06, dy: rect.height * 0.06)
                continue
            }
            guard let side = oldRoot.side(of: id), let rect = from[id] else { continue }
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
        for (id, parts) in cardParts where !isFloating(id) {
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
        func surface(_ id: PaneKey) -> NSColor {
            (views[id] ?? leaving[id]?.view)?.surfaceColorDrawn ?? bg
        }
        func headerTint(_ id: PaneKey) -> (rgb: UInt32, color: NSColor)? {
            guard cfg.programHeaderColor else { return nil }
            return (views[id] ?? leaving[id]?.view)?.programHeaderColorDrawn
        }
        for (id, header) in headers {
            let nextProg: PaneHeader.ProgramBackground? = headerTint(id).map {
                PaneHeader.ProgramBackground(rgb: $0.rgb, color: $0.color)
            }
            if header.programBackground != nextProg {
                header.programBackground = nextProg
                header.update(focused: id == focusedPane)
            }
        }
        // Cards are filled by their own back, which hides the splits under them.
        for (id, parts) in cardParts { parts.back.fill = surface(id) }
        // During a layout move, each pane's surface under its terminal: what shows where a held
        // grid does not reach and where content fades in or out.
        let frames = visibleFrames.filter { cardParts[$0.0] == nil }
        if isMoving {
            for (id, rect) in frames {
                fills.append((rect, surface(id)))
            }
        }
        guard showsHeaders else {
            guard zoomedPane == nil, !isMoving else { return }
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
        let t = target.flatMap { root.contains($0) ? $0 : nil } ?? tiledFocus
        transitionLayout {
            zoomedPane = nil
            root = root.inserting(newPane, at: t, direction: direction, share: share ?? 0.5)
            if share == nil && SessionManager.shared.config.autoBalance { root = root.equalized() }
        }
        if takeFocus { focus(newPane) }
        window?.invalidateCursorRects(for: self)
    }

    /// The pane of the splits the splits act on: the focused one, or while a card has the focus,
    /// the one focused before it.
    var tiledFocus: PaneKey {
        if root.contains(focusedPane) { return focusedPane }
        return lastTiledFocus.flatMap { root.contains($0) ? $0 : nil } ?? root.panes[0]
    }

    /// Moves `pane` of this tab next to `target`, keeping its view.
    func move(_ pane: PaneKey, nextTo target: PaneKey, direction: SplitDirName, share: CGFloat?) {
        if isFloating(pane) {
            dock(pane, nextTo: target, direction: direction, share: share)
            return
        }
        guard pane != target, root.contains(target), let rest = root.removing(pane), rest.contains(target) else {
            return
        }
        transitionLayout {
            zoomedPane = nil
            root = rest.inserting(pane, at: target, direction: direction, share: share ?? 0.5)
            if share == nil && SessionManager.shared.config.autoBalance { root = root.equalized() }
        }
        window?.invalidateCursorRects(for: self)
    }

    /// Lays the tab out as `newRoot`, keeping the views of the panes it already shows. Panes of
    /// other tabs must have left them first.
    func setRoot(_ newRoot: SplitNode) {
        transitionLayout {
            zoomedPane = nil
            root = newRoot
            floating.removeAll { newRoot.contains($0.pane) }
        }
        if !contains(focusedPane), let first = root.panes.first { setFocusedPane(first) }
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
    /// while preserving existing `TerminalView`s.
    func applyLayout(_ tab: TabLayout) {
        let newRoot = SplitNode(layout: tab.root)
        let newFloating = (tab.floating ?? []).map(FloatingCard.init)
        let newFloatingHidden = (tab.floatingHidden ?? false) && !newFloating.isEmpty
        let newZoomed = tab.zoomedKey.flatMap { newRoot.contains($0) ? $0 : nil }
        let rootChanged = root.layoutNode != newRoot.layoutNode
        let floatingChanged = floating != newFloating || floatingHidden != newFloatingHidden
        let zoomedChanged = zoomedPane != newZoomed
        if rootChanged || floatingChanged || zoomedChanged {
            transitionLayout {
                root = newRoot
                floating = newFloating
                floatingHidden = newFloatingHidden
                zoomedPane = newZoomed
            }
            window?.invalidateCursorRects(for: self)
        }
        let targetFocus = tab.focusedKey
        if contains(targetFocus), focusedPane != targetFocus {
            setFocusedPane(targetFocus)
        } else if !contains(focusedPane), let first = root.panes.first {
            setFocusedPane(first)
        }
    }

    /// Exchanges the places of two panes of this tab.
    func swap(_ a: PaneKey, _ b: PaneKey) {
        guard contains(a), contains(b) else { return }
        root = root.swapping(a, b)
        // A card trades places too: with the pane of the splits, or with the other card.
        for i in floating.indices {
            if floating[i].pane == a { floating[i].pane = b } else if floating[i].pane == b { floating[i].pane = a }
        }
        syncViews()
        layoutPanes()
        window?.invalidateCursorRects(for: self)
    }

    /// Puts `new`, a pane of another tab, where `old` is; `old` leaves this tab.
    func replace(_ old: PaneKey, with new: PaneKey) {
        guard contains(old), !contains(new) else { return }
        let wasFocused = focusedPane == old
        if zoomedPane == old { zoomedPane = new }
        root = root.swapping(old, new)
        for i in floating.indices where floating[i].pane == old { floating[i].pane = new }
        teardownChat(for: old, clearExplicit: true)
        syncViews()
        if wasFocused {
            focusedPane = new
            if window?.isKeyWindow == true, let responder = activeResponder(for: new) {
                window?.makeFirstResponder(responder)
            }
            refreshHeaders()
        }
        layoutPanes()
        window?.invalidateCursorRects(for: self)
    }

    /// Removes a pane's view. Returns true when the tab became empty.
    @discardableResult
    func remove(pane: PaneKey) -> Bool {
        guard contains(pane) else { return views.isEmpty }
        let wasFocused = pane == focusedPane
        if let i = floating.firstIndex(where: { $0.pane == pane }) {
            floatedFrames[pane] = nil
            transitionLayout {
                floating.remove(at: i)
                if floating.isEmpty { floatingHidden = false }
            }
            window?.invalidateCursorRects(for: self)
            if wasFocused { focus(shownCards.last?.pane ?? tiledFocus) }
            return false
        }
        if zoomedPane == pane { zoomedPane = nil }
        // The splits' last pane closing: the frontmost card takes their place.
        let promoted = root.panes == [pane] ? floating.last : nil
        guard var newRoot = root.removing(pane) ?? promoted.map({ .leaf($0.pane) }) else {
            finishLayoutMove()
            teardownChat(for: pane, clearExplicit: true)
            views[pane]?.detach()
            views[pane]?.removeFromSuperview()
            views.removeValue(forKey: pane)
            SessionManager.shared.invalidateLiveTabIndex()
            return true
        }
        if SessionManager.shared.config.autoBalance { newRoot = newRoot.equalized() }
        // Pick the spatially nearest pane as the new focus.
        var nextFocus = focusedPane
        if wasFocused {
            let oldFrame = views[pane]?.frame ?? .zero
            let center = CGPoint(x: oldFrame.midX, y: oldFrame.midY)
            let frames = newRoot.frames(in: splitArea, gap: splitGap)
            nextFocus = SplitLayoutGeometry.nearestPane(to: center, among: frames)
                ?? (newRoot.panes.first ?? pane)
        }
        transitionLayout {
            root = newRoot
            if promoted != nil { floating.removeLast() }
            if floating.isEmpty { floatingHidden = false }
        }
        window?.invalidateCursorRects(for: self)
        if wasFocused { focus(nextFocus) }
        return false
    }

    /// Makes `pane` the focused pane (and first responder when the window is visible).
    func focus(_ pane: PaneKey) {
        guard let view = views[pane] else { return }
        if floatingHidden && isFloating(pane) { setFloatingHidden(false, focusing: false) }
        if isMinimized(pane) { setMinimized(pane, false) }
        if let z = zoomedPane, z != pane, root.contains(pane) {
            transitionZoom { zoomedPane = nil }
            SessionManager.shared.withdrawNotificationsOnScreen()
        }
        setFocusedPane(pane)
        if let responder = activeResponder(for: pane) ?? (view as NSView?),
           !responder.isHiddenOrHasHiddenAncestor {
            window?.makeFirstResponder(responder)
        }
    }

    // MARK: Native Opt-In Agent Chat Mode

    func isChatActive(_ pane: PaneKey) -> Bool {
        chatPanes.contains(pane)
    }

    func canShowChat(_ pane: PaneKey) -> Bool {
        SessionManager.shared.supportsAgentChat(for: pane)
    }

    func canToggleChat(_ pane: PaneKey) -> Bool {
        isChatActive(pane) || canShowChat(pane)
    }

    func chatController(for pane: PaneKey) -> AgentChatPaneController? {
        chatControllers[pane]
    }

    func activeResponder(for pane: PaneKey) -> NSView? {
        if isChatActive(pane), let chat = chatControllers[pane] {
            return chat.preferredFirstResponder
        }
        return views[pane]
    }

    func setChatActive(_ active: Bool, for pane: PaneKey, userInitiated: Bool) {
        guard let terminalView = views[pane] else { return }
        if active {
            if userInitiated {
                explicitTerminalPanes.remove(pane)
            }
            let alreadyActive = chatPanes.contains(pane)
            chatPanes.insert(pane)
            if chatControllers[pane] == nil {
                let ctrl = AgentChatPaneController(
                    pane: pane,
                    onSwitchToTerminal: { [weak self] in
                        self?.setChatActive(false, for: pane, userInitiated: true)
                    },
                    onFocusPane: { [weak self] in
                        self?.focus(pane)
                    }
                )
                chatControllers[pane] = ctrl
                addSubview(ctrl.view, positioned: .below, relativeTo: chrome)
                restack()
            }
            if !alreadyActive {
                SessionManager.shared.paneDidReceiveUserInteraction(pane)
                AgentStreamStore.shared.subscribe(pane)
                layoutPanes()
                refreshHeaders()
            } else if userInitiated {
                SessionManager.shared.paneDidReceiveUserInteraction(pane)
            }
            if pane == focusedPane, let responder = activeResponder(for: pane) {
                window?.makeFirstResponder(responder)
            }
        } else {
            if userInitiated {
                explicitTerminalPanes.insert(pane)
            }
            let wasActive = chatPanes.contains(pane)
            teardownChat(for: pane, clearExplicit: false)
            if wasActive {
                layoutPanes()
                refreshHeaders()
            }
            if pane == focusedPane {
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

    func syncAgentChatMode(for pane: PaneKey, info: PaneInfo?) {
        guard views[pane] != nil else { return }
        if info?.agent == nil {
            explicitTerminalPanes.remove(pane)
            if chatPanes.contains(pane) {
                setChatActive(false, for: pane, userInitiated: false)
            } else {
                refreshHeaders()
            }
            return
        }
        if SessionManager.shared.config.agentDefaultView == .chat,
           canShowChat(pane),
           !explicitTerminalPanes.contains(pane),
           !chatPanes.contains(pane) {
            setChatActive(true, for: pane, userInitiated: false)
        } else {
            refreshHeaders()
        }
    }

    private func teardownChat(for pane: PaneKey, clearExplicit: Bool) {
        chatPanes.remove(pane)
        if clearExplicit {
            explicitTerminalPanes.remove(pane)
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
        guard views[pane] != nil else { return }
        let changed = pane != focusedPane
        if changed { focusMoves += 1 }
        focusedPane = pane
        if root.contains(pane) {
            lastTiledFocus = pane
        } else if let i = floating.firstIndex(where: { $0.pane == pane }), i != floating.count - 1 {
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
        if changed && !showsHeaders { updateFocusRing(frames: visibleFrames, cards: false) }
        if changed {
            controller?.focusedPaneChanged(in: self)
        }
    }

    func moveFocus(_ direction: FocusDirection) {
        guard zoomedPane == nil, let target = neighbor(of: focusedPane, direction, cards: true) else { return }
        focus(target)
    }

    /// The pane next to `pane` in `direction`, among the splits and, with `cards`, the cards.
    private func neighbor(of pane: PaneKey, _ direction: FocusDirection, cards: Bool = false) -> PaneKey? {
        guard let current = views[pane] else { return nil }
        let candidates = views.filter { id, _ in id != pane && (root.contains(id) || (cards && !isCardHidden(id))) }
        return Self.neighbor(of: current.frame, among: candidates.map { ($0.key, $0.value.frame) }, direction)
    }

    /// The frame next to `cur` in `direction`: overlapping ones first, then the closest. A card
    /// and a pane it lies over go by their centers.
    static func neighbor(of cur: CGRect, among frames: [(PaneKey, CGRect)],
                         _ direction: FocusDirection) -> PaneKey? {
        SplitLayoutGeometry.neighbor(of: cur, among: frames, direction)
    }

    /// Swaps the focused pane with its neighbour in `direction`; the focus stays on it.
    func movePane(_ direction: FocusDirection) {
        guard zoomedPane == nil, root.contains(focusedPane), let target = neighbor(of: focusedPane, direction) else {
            return
        }
        root = root.swapping(focusedPane, target)
        layoutPanes()
        window?.invalidateCursorRects(for: self)
        SessionManager.shared.scheduleLayoutSave()
    }

    /// Zooms `pane` (true), restores the splits (false), or toggles (nil).
    func zoom(_ pane: PaneKey, _ on: Bool?) {
        if isFloating(pane) {
            zoomCard(pane, on)
            return
        }
        guard root.contains(pane) else { return }
        if on ?? (zoomedPane != pane) {
            guard root.panes.count > 1 else { return }
            if focusedPane != pane { focus(pane) }
            transitionZoom { zoomedPane = pane }
        } else {
            guard zoomedPane != nil else { return }
            transitionZoom { zoomedPane = nil }
        }
        window?.invalidateCursorRects(for: self)
        SessionManager.shared.withdrawNotificationsOnScreen()
        SessionManager.shared.scheduleLayoutSave()
    }

    func toggleZoom() {
        if isFloating(focusedPane) {
            zoomCard(focusedPane, nil)
            return
        }
        guard root.panes.count > 1 || zoomedPane != nil else { return }
        transitionZoom { zoomedPane = zoomedPane == nil ? focusedPane : nil }
        window?.invalidateCursorRects(for: self)
        if let responder = activeResponder(for: focusedPane) { window?.makeFirstResponder(responder) }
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
        let (node, done) = root.resizing(focusedPane, axis: axis, delta: delta)
        guard done else { return }
        root = node
        layoutPanes()
        window?.invalidateCursorRects(for: self)
        SessionManager.shared.scheduleLayoutSave()
    }

    /// Detaches every view (tab closing).
    func detachAll() {
        for pane in Array(chatControllers.keys) {
            teardownChat(for: pane, clearExplicit: true)
        }
        for view in views.values {
            view.detach()
        }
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

    func showFindBar() {
        if findBar == nil {
            let bar = FindBar()
            bar.content = self
            addSubview(bar, positioned: .above, relativeTo: nil)
            findBar = bar
        }
        guard let bar = findBar else { return }
        bar.isHidden = false
        layoutPanes()
        bar.activate()
    }

    func hideFindBar() {
        guard let bar = findBar, !bar.isHidden else { return }
        bar.isHidden = true
        if let responder = activeResponder(for: focusedPane), !responder.isHiddenOrHasHiddenAncestor {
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
        for (id, header) in headers { header.update(focused: id == focusedPane) }
        for view in views.values where view.isInCopyMode {
            view.updateCopyModeOverlay()
        }
        minimizedBar.refresh()
        placedChips.values.forEach { $0.refresh() }
        if !minimizedBar.isHidden || !placedChips.isEmpty { layoutBottomRight(in: paneArea) }
        if showsHeaders { updateBackdrop() }
    }

    /// After a config reload: headers turned on or off, or the theme changed.
    func applyConfig() {
        if SessionManager.shared.config.paneHeaders != .hover {
            hoveredHeaderPane = nil
        }
        for badge in noticeBadges { badge.applyTheme() }
        minimizedBar.refresh()
        placedChips.values.forEach { $0.refresh() }
        findBar?.applyTheme()
        pinnedOutputViews.values.forEach { $0.applyTheme() }
        views.values.forEach {
            $0.needsRender = true
            if $0.isInCopyMode { $0.updateCopyModeOverlay() }
        }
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
        return TabLayout(title: title, root: root.layoutNode, focused: focusedPane.id, zoomed: zoomedPane?.id,
                         handoff: resolvedHandoff,
                         wall: resolvedWall,
                         floating: floating.isEmpty ? nil : floating.map(\.saved),
                         floatingHidden: floatingHidden ? true : nil,
                         pinned: resolvedPinned == true ? true : nil,
                         muted: resolvedMuted == true ? true : nil,
                         unread: resolvedUnread == true ? true : nil)
    }

    /// The host of this tab's panes.
    var host: HostId { root.panes.first?.host ?? localHost }
}
