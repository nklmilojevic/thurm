import AppKit

extension TabContentView {
    // MARK: Divider dragging & card edge resizing

    func dividerAt(_ point: NSPoint) -> SplitDivider? {
        if pinnedOutputCardFrames.contains(where: { $0.contains(point) }) { return nil }
        return SplitLayoutGeometry.dividerAt(point, dividers: currentDividers, cardFrames: cardFrames,
                                             band: FloatingGeometry.band)
    }

    /// The card whose edge is at `point`, and which edges: the frontmost card there, as a
    /// card covers the edges of those behind it.
    func cardEdges(at point: NSPoint) -> (surface: SurfaceKey, edges: FloatingEdges, rect: CGRect)? {
        for (id, rect) in cardFrames.reversed() {
            let edges = FloatingGeometry.edges(at: point, of: rect)
            if !edges.isEmpty {
                return floating.first { $0.surfaceKey == id }?.zoomed == true ? nil : (id, edges, rect)
            }
            if rect.contains(point) { return nil }
        }
        return nil
    }

    override func mouseDown(with event: NSEvent) {
        let p = convert(event.locationInWindow, from: nil)
        if let hit = cardEdges(at: p) {
            focusSurface(hit.surface)
            resizing = (hit.surface, hit.edges, hit.rect, p)
            return
        }
        dragging = dividerAt(p)
        if let path = dragging?.path {
            setDividerHighlight(path)
        } else {
            super.mouseDown(with: event)
        }
    }

    override func mouseDragged(with event: NSEvent) {
        if let r = resizing, let i = floating.firstIndex(where: { $0.surfaceKey == r.surface }) {
            let p = convert(event.locationInWindow, from: nil)
            let area = floatArea
            let rect = FloatingGeometry.resized(r.start, edges: r.edges,
                                                by: CGVector(dx: p.x - r.from.x, dy: p.y - r.from.y), in: area,
                                                minSize: minCardSize(floating[i]))
            floating[i].frame = FloatingGeometry.fraction(of: rect, in: area)
            // A card placed in cells stays one, in whole cells of its new size.
            if floating[i].cells != nil, let m = gridMetrics,
               let cells = FloatingGeometry.cells(of: rect.size, cell: m.cell, padding: m.padding) {
                floating[i].cells = cells
            }
            needsLayout = true
            return
        }
        guard let d = dragging else {
            super.mouseDragged(with: event)
            return
        }
        let p = convert(event.locationInWindow, from: nil)
        let ratio = SplitLayoutGeometry.dividerRatio(for: p, divider: d)
        root = root.settingRatio(at: d.path, to: ratio)
        // Refresh the stored divider geometry so later drags use the new container rects.
        dragging = root.dividers(in: splitArea, gap: splitGap).first { $0.path == d.path }
        needsLayout = true
    }

    override func mouseUp(with event: NSEvent) {
        if resizing != nil {
            resizing = nil
            views.values.forEach { $0.endInteractiveResize() }
            window?.invalidateCursorRects(for: self)
            SessionManager.shared.scheduleLayoutSave()
            return
        }
        if dragging != nil {
            dragging = nil
            views.values.forEach { $0.endInteractiveResize() }
            setDividerHighlight(dividerAt(convert(event.locationInWindow, from: nil))?.path)
            SessionManager.shared.scheduleLayoutSave()
        } else {
            super.mouseUp(with: event)
        }
    }

    override func mouseMoved(with event: NSEvent) {
        let p = convert(event.locationInWindow, from: nil)
        if pinnedOutputCardFrames.contains(where: { $0.contains(p) }) {
            setDividerHighlight(nil)
        } else {
            setDividerHighlight(dividerAt(p)?.path)
        }
        handlePointerMoved(inWindow: event.locationInWindow)
    }

    override func mouseExited(with event: NSEvent) {
        if dragging == nil { setDividerHighlight(nil) }
        lastHoverPointerPoint = nil
        updateHeaderHover(at: nil)
    }

    override func updateTrackingAreas() {
        super.updateTrackingAreas()
        trackingAreas.forEach(removeTrackingArea)
        addTrackingArea(NSTrackingArea(rect: bounds,
                                       options: [.mouseMoved, .mouseEnteredAndExited, .activeInKeyWindow, .inVisibleRect],
                                       owner: self))
    }

    static func dividerCursorRects<ID>(
        dividers: [SplitDivider],
        cardFrames: [(ID, CGRect)],
        pinnedFrames: [CGRect],
        band: CGFloat = FloatingGeometry.band
    ) -> [(rect: CGRect, axis: SplitAxis)] {
        let holes = (cardFrames.map(\.1) + pinnedFrames).map { $0.insetBy(dx: -band, dy: -band) }
        var result: [(rect: CGRect, axis: SplitAxis)] = []
        for d in dividers {
            for rect in FloatingGeometry.uncovered(d.hitRect, axis: d.axis, by: holes) {
                result.append((rect: rect, axis: d.axis))
            }
        }
        return result
    }

    override func resetCursorRects() {
        let band = FloatingGeometry.band
        let cards = cardFrames
        let pinnedFrames = pinnedOutputCardFrames
        let holes = cards.map { $0.1.insetBy(dx: -band, dy: -band) }
        let pinnedHoles = pinnedFrames.map { $0.insetBy(dx: -band, dy: -band) }
        for entry in Self.dividerCursorRects(dividers: currentDividers, cardFrames: cards, pinnedFrames: pinnedFrames, band: band) {
            addCursorRect(entry.rect, cursor: entry.axis == .horizontal ? .resizeLeftRight : .resizeUpDown)
        }
        for (i, (id, r)) in cards.enumerated() where floating.first(where: { $0.surfaceKey == id })?.zoomed == false {
            // A card's edges under the cards (or pinned output cards) in front of it don't resize it.
            let above = Array(holes[(i + 1)...]) + pinnedHoles
            let b2 = band * 2
            let parts: [(CGRect, FloatingEdges)] = [
                (CGRect(x: r.minX - band, y: r.minY + band, width: b2, height: r.height - b2), .left),
                (CGRect(x: r.maxX - band, y: r.minY + band, width: b2, height: r.height - b2), .right),
                (CGRect(x: r.minX + band, y: r.minY - band, width: r.width - b2, height: b2), .top),
                (CGRect(x: r.minX + band, y: r.maxY - band, width: r.width - b2, height: b2), .bottom),
                (CGRect(x: r.minX - band, y: r.minY - band, width: b2, height: b2), [.top, .left]),
                (CGRect(x: r.maxX - band, y: r.minY - band, width: b2, height: b2), [.top, .right]),
                (CGRect(x: r.minX - band, y: r.maxY - band, width: b2, height: b2), [.bottom, .left]),
                (CGRect(x: r.maxX - band, y: r.maxY - band, width: b2, height: b2), [.bottom, .right]),
            ]
            for (rect, edges) in parts {
                let pieces: [CGRect]
                switch edges {
                case .left, .right: pieces = FloatingGeometry.uncovered(rect, axis: .horizontal, by: Array(above))
                case .top, .bottom: pieces = FloatingGeometry.uncovered(rect, axis: .vertical, by: Array(above))
                default: pieces = above.contains { $0.intersects(rect) } ? [] : [rect]
                }
                for piece in pieces { addCursorRect(piece, cursor: FloatingGeometry.cursor(for: edges)) }
            }
        }
    }

    // MARK: Floating panes

    /// Floats `pane` above the splits (true), docks it back into them (false), or toggles
    /// (nil). False when it cannot float: the splits keep at least one surface.
    @discardableResult
    func setFloating(_ pane: PaneKey, _ on: Bool?) -> Bool {
        setFloatingSurface(.pane(pane), on)
    }

    @discardableResult
    func setFloatingSurface(_ surface: SurfaceKey, _ on: Bool?) -> Bool {
        let floats = isFloatingSurface(surface)
        guard on ?? !floats else {
            if floats, let anchor = dockAnchor(for: surface) {
                dockSurface(surface, nextTo: anchor.surface, direction: anchor.side, share: nil)
                focusSurface(surface)
            }
            return true
        }
        guard !floats else { return true }
        guard liftSurface(surface) else { return false }
        focusSurface(surface)
        SessionManager.shared.scheduleLayoutSave()
        return true
    }

    /// Takes `pane` out of the splits as a card where it floated last (or where new cards go),
    /// leaving the focus alone.
    func lift(_ pane: PaneKey, minimized: Bool = false) -> Bool {
        liftSurface(.pane(pane), minimized: minimized)
    }

    func liftSurface(_ surface: SurfaceKey, minimized: Bool = false) -> Bool {
        guard canFloatSurface(surface), let rest = root.removingSurface(surface) else { return false }
        let card: FloatingCard?
        let frame = floatedFrames[surface] ?? FloatingGeometry.defaultFraction(index: floating.count)
        switch surface {
        case .pane(let pk):
            card = FloatingCard(pane: pk, frame: frame, minimized: minimized)
        case .browser(let bid):
            if let spec = root.browsers.first(where: { $0.id == bid }) ?? BrowserManager.shared.specs[bid] {
                card = FloatingCard(browser: spec, frame: frame, minimized: minimized)
            } else {
                card = nil
            }
        case .pluginBlock(let key):
            if let spec = root.pluginBlocks.first(where: { $0.key == key }) {
                card = FloatingCard(pluginBlock: spec, frame: frame, minimized: minimized)
            } else {
                card = nil
            }
        }
        guard let card else { return false }
        transitionLayout {
            if zoomedSurface == surface { zoomedSurface = nil }
            root = SessionManager.shared.config.autoBalance ? rest.equalized() : rest
            floating.append(card)
            if !minimized { floatingHidden = false }
        }
        window?.invalidateCursorRects(for: self)
        return true
    }

    /// Floats `cards`, panes of other tabs that left them first, above the splits: shown or
    /// hidden like the tab's other cards, or with none, as `hidden` says.
    func addFloating(_ cards: [FloatingPane], hidden: Bool) {
        addFloatingCards(cards.map(FloatingCard.init), hidden: hidden)
    }

    func addFloatingCards(_ cards: [FloatingCard], hidden: Bool) {
        let new = cards.filter { !containsSurface($0.surfaceKey) }
        guard !new.isEmpty else { return }
        transitionLayout {
            if floating.isEmpty { floatingHidden = hidden }
            floating += new
        }
        window?.invalidateCursorRects(for: self)
    }

    /// Floats `pane`, a new pane of this tab, above the splits (at `place`, or where new cards
    /// go) and focuses it (unless `takeFocus` is false, or it starts `minimized` to a chip).
    /// Hidden cards show again, but for a `minimized` one: its chip shows without them.
    func addNewFloating(_ pane: PaneKey, place: FloatPlace? = nil, takeFocus: Bool = true,
                        minimized: Bool = false) {
        let placed = place.flatMap { cardFrame(for: $0, excludingSurface: nil) }
        if place != nil && placed == nil { tlog("new floating pane \(pane): its place's anchor is not shown here") }
        let frame = placed?.frame ?? FloatingGeometry.defaultFraction(index: floating.count)
        addNewFloatingCard(FloatingCard(pane: pane, frame: frame, cells: placed?.cells, minimized: minimized),
                           takeFocus: takeFocus, minimized: minimized)
    }

    func addNewFloatingBrowser(_ spec: BrowserSurfaceSpec, place: FloatPlace? = nil, takeFocus: Bool = true,
                               minimized: Bool = false) {
        let placed = place.flatMap { cardFrame(for: $0, excludingSurface: nil) }
        let frame = placed?.frame ?? FloatingGeometry.defaultFraction(index: floating.count)
        addNewFloatingCard(FloatingCard(browser: spec, frame: frame, minimized: minimized),
                           takeFocus: takeFocus, minimized: minimized)
    }

    private func addNewFloatingCard(_ card: FloatingCard, takeFocus: Bool, minimized: Bool) {
        let surface = card.surfaceKey
        guard !containsSurface(surface) else { return }
        transitionLayout {
            floating.append(card)
            if !minimized { floatingHidden = false }
        }
        if takeFocus && !minimized { focusSurface(surface) }
        window?.invalidateCursorRects(for: self)
        SessionManager.shared.scheduleLayoutSave()
    }

    /// Moves and resizes floating `pane` to `place`, floating it first when it is in the splits.
    @discardableResult
    func placeFloating(_ pane: PaneKey, at place: FloatPlace) -> Bool {
        placeFloatingSurface(.pane(pane), at: place)
    }

    @discardableResult
    func placeFloatingSurface(_ surface: SurfaceKey, at place: FloatPlace) -> Bool {
        guard containsSurface(surface), cardFrame(for: place, excludingSurface: surface) != nil else { return false }
        // Out of the splits first: the surfaces left there, the anchor among them, take their space.
        if !isFloatingSurface(surface) {
            guard setFloatingSurface(surface, true) else { return false }
        }
        guard let placed = cardFrame(for: place, excludingSurface: surface),
              let i = floating.firstIndex(where: { $0.surfaceKey == surface }) else { return false }
        transitionLayout {
            floating[i].frame = placed.frame
            floating[i].cells = placed.cells
            floating[i].zoomed = false
            floating[i].minimized = false
            floatingHidden = false
        }
        window?.invalidateCursorRects(for: self)
        SessionManager.shared.scheduleLayoutSave()
        return true
    }

    /// A card's frame for `place`, as fractions of the cards' area, and its terminal's size in
    /// cells when placed in cells: then its terminal is that many cells of the anchor's font, its
    /// first cell over the anchor's (`col`, `row`) cell; nil when the anchor is not shown in this
    /// tab (or is `excluding`, the card being placed).
    func cardFrame(for place: FloatPlace, excluding: PaneKey? = nil) -> (frame: CGRect, cells: CardCells?)? {
        cardFrame(for: place, excludingSurface: excluding.map { .pane($0) })
    }

    func cardFrame(for place: FloatPlace, excludingSurface: SurfaceKey? = nil) -> (frame: CGRect, cells: CardCells?)? {
        switch place {
        case .fraction(let frame):
            return (frame, nil)
        case let .cells(anchorID, col, row, size):
            // Where layout puts the anchor's terminal, not where it is mid-move.
            guard let anchor = paneIds.first(where: { $0.id == anchorID }),
                  SurfaceKey.pane(anchor) != excludingSurface,
                  let rect = targetFrames.first(where: { $0.0 == .pane(anchor) })?.1,
                  let m = gridMetrics else { return nil }
            let terminal = showsHeaders || isFloating(anchor) ? terminalFrame(in: rect, cards: true) : rect
            let card = FloatingGeometry.cardRect(anchor: terminal.origin, cell: m.cell, padding: m.padding,
                                                 col: col, row: row, cells: size)
            return (FloatingGeometry.fraction(of: card, in: floatArea), size)
        }
    }

    /// The rectangle a new card gets, for sizing its terminal before it opens.
    var newCardRect: CGRect {
        let rect = FloatingGeometry.rect(FloatingGeometry.defaultFraction(index: floating.count), in: floatArea)
        return terminalFrame(in: rect, cards: true)
    }

    /// Hides the cards (their programs keep running), focusing the splits, or shows them again,
    /// focusing the frontmost (with `focusing`).
    func setFloatingHidden(_ hidden: Bool, focusing: Bool = true) {
        guard hidden != floatingHidden, !floating.isEmpty else { return }
        let previouslyVisible = Set(visiblePaneIds)
        let refocus = hidden && isFloatingSurface(focusedSurface)
        floatingHidden = hidden
        layoutPanes()
        if !hidden {
            let newlyVisible = visiblePaneIds.filter { !previouslyVisible.contains($0) }
            if !newlyVisible.isEmpty {
                reconcileVisibleAgentChatModes(for: newlyVisible)
            }
        }
        window?.invalidateCursorRects(for: self)
        if refocus {
            if let tiledSurfaceFocus { focusSurface(tiledSurfaceFocus) }
        } else if !hidden && focusing, let front = shownCards.last {
            focusSurface(front.surfaceKey)
        }
        SessionManager.shared.scheduleLayoutSave()
    }

    /// Puts `pane`, floating or in the splits, on the `edge` side of the whole tab, with half of it.
    func moveToEdge(_ pane: PaneKey, _ edge: SplitDirName) {
        moveSurfaceToEdge(.pane(pane), edge)
    }

    func moveSurfaceToEdge(_ surface: SurfaceKey, _ edge: SplitDirName) {
        guard let node = splitLeafNode(for: surface) else { return }
        if let i = floating.firstIndex(where: { $0.surfaceKey == surface }) {
            floatedFrames[surface] = floating[i].frame
            transitionLayout {
                zoomedSurface = nil
                floating.remove(at: i)
                if floating.isEmpty { floatingHidden = false }
                root = root.wrappingSurface(node, edge: edge)
            }
        } else {
            guard let rest = root.removingSurface(surface), root.containsSurface(surface) else { return }
            transitionLayout {
                zoomedSurface = nil
                root = rest.wrappingSurface(node, edge: edge)
            }
        }
        window?.invalidateCursorRects(for: self)
        SessionManager.shared.scheduleLayoutSave()
    }

    /// A split pane can move if another surface remains in the split tree.
    func canMoveSplit(_ pane: PaneKey) -> Bool { canMoveSplitSurface(.pane(pane)) }
    func canMoveSplitSurface(_ surface: SurfaceKey) -> Bool { root.containsSurface(surface) && root.surfaces.count > 1 }
    func canDragSplitSurface(_ surface: SurfaceKey) -> Bool {
        !isFloatingSurface(surface) && zoomedSurface == nil && canMoveSplitSurface(surface)
    }

    @discardableResult
    func trackPaneDrag(_ pane: PaneKey, from event: NSEvent) -> Bool {
        trackPaneDragSurface(.pane(pane), from: event, allowTabEdges: true)
    }

    @discardableResult
    func trackPaneDragSurface(_ surface: SurfaceKey, from event: NSEvent, allowTabEdges: Bool = false) -> Bool {
        guard let window else { return false }
        if !canDragSplitSurface(surface) {
            guard allowTabEdges else { return false }
            return trackNonDroppableModifierGesture(from: event, in: window)
        }
        let origin = convert(event.locationInWindow, from: nil)
        var moved = false
        var cancelled = false
        var dropTarget: SplitPaneDropTarget?
        var pushedCursor = false
        defer {
            if pushedCursor { NSCursor.pop() }
            if SessionManager.shared.config.paneHeaders == .hover {
                if window.isVisible {
                    handlePointerMoved(inWindow: window.mouseLocationOutsideOfEventStream)
                } else {
                    updateHeaderHover(at: nil)
                }
            }
        }
        @MainActor
        func resolveDropTarget(at point: NSPoint) -> SplitPaneDropTarget? {
            let tiled = showsHeaders ? splitArea : paneArea
            let (tiledFrames, occluding) = partitionVisibleFrames()
            return SplitLayoutGeometry.paneDropTarget(
                at: point,
                excluding: surface,
                root: root,
                tiledArea: tiled,
                tiledFrames: tiledFrames,
                occludingFrames: occluding,
                gap: splitGap,
                autoBalance: SessionManager.shared.config.autoBalance,
                allowTabEdges: allowTabEdges
            )
        }
        window.trackEvents(matching: [.leftMouseDragged, .leftMouseUp, .keyDown, .rightMouseDown],
                           timeout: NSEvent.foreverDuration, mode: .eventTracking) { [weak self] e, stop in
            MainActor.assumeIsolated {
                guard let self, let e else {
                    stop.pointee = true
                    return
                }
                switch e.type {
                case .leftMouseUp:
                    if moved && !cancelled && self.canDragSplitSurface(surface) {
                        dropTarget = resolveDropTarget(at: self.convert(e.locationInWindow, from: nil))
                    }
                    stop.pointee = true
                case .rightMouseDown:
                    cancelled = true
                    stop.pointee = true
                case .keyDown:
                    guard e.keyCode == 53 else { return }
                    cancelled = true
                    stop.pointee = true
                default:
                    guard self.canDragSplitSurface(surface) else {
                        cancelled = true
                        stop.pointee = true
                        return
                    }
                    let p = self.convert(e.locationInWindow, from: nil)
                    if !moved {
                        if hypot(p.x - origin.x, p.y - origin.y) < 3 { return }
                        moved = true
                        NSCursor.closedHand.push()
                        pushedCursor = true
                    }
                    dropTarget = resolveDropTarget(at: p)
                    self.dockIndicator.show(
                        dropTarget?.rect,
                        style: dropTarget?.indicatorStyle ?? .split
                    )
                }
            }
        }
        dockIndicator.show(nil)
        guard moved, !cancelled, let dropTarget, canDragSplitSurface(surface) else {
            return moved || cancelled
        }
        switch dropTarget {
        case .tabEdge(let edge, _):
            moveSurfaceToEdge(surface, edge)
        case .surface(let target, .split(let side), _):
            moveSurface(surface, nextTo: target, direction: side, share: nil)
        case .surface(let target, .swap, _):
            swapSurfaces(surface, target)
        }
        focusSurface(surface)
        SessionManager.shared.scheduleLayoutSave()
        return true
    }

    private func trackNonDroppableModifierGesture(from event: NSEvent, in window: NSWindow) -> Bool {
        let origin = convert(event.locationInWindow, from: nil)
        var moved = false
        var cancelled = false
        window.trackEvents(matching: [.leftMouseDragged, .leftMouseUp, .keyDown, .rightMouseDown],
                           timeout: NSEvent.foreverDuration, mode: .eventTracking) { [weak self] e, stop in
            MainActor.assumeIsolated {
                guard let self, let e else {
                    stop.pointee = true
                    return
                }
                switch e.type {
                case .leftMouseUp:
                    stop.pointee = true
                case .rightMouseDown:
                    cancelled = true
                    stop.pointee = true
                case .keyDown:
                    guard e.keyCode == 53 else { return }
                    cancelled = true
                    stop.pointee = true
                default:
                    let p = self.convert(e.locationInWindow, from: nil)
                    if hypot(p.x - origin.x, p.y - origin.y) >= 3 {
                        moved = true
                    }
                }
            }
        }
        return moved || cancelled
    }

    /// Minimizes `pane` to a chip (floating it first when it is in the splits), or brings it back.
    @discardableResult
    func minimize(_ pane: PaneKey, _ on: Bool, at place: FloatPlace? = nil) -> Bool {
        minimizeSurface(.pane(pane), on, at: place)
    }

    @discardableResult
    func minimizeSurface(_ surface: SurfaceKey, _ on: Bool, at place: FloatPlace? = nil) -> Bool {
        guard containsSurface(surface) else { return false }
        if let place, cardFrame(for: place, excludingSurface: surface) == nil { return false }
        if !isFloatingSurface(surface) {
            // Bringing back a surface of the splits with no place: nothing to do.
            guard on || place != nil else { return true }
            guard liftSurface(surface, minimized: on) else { return false }
        }
        // Out of the splits first: the surfaces left there, the anchor among them, take their space.
        if let place, let placed = cardFrame(for: place, excludingSurface: surface),
           let i = floating.firstIndex(where: { $0.surfaceKey == surface }) {
            floating[i].frame = placed.frame
            floating[i].cells = placed.cells
            floating[i].zoomed = false
        }
        setMinimizedSurface(surface, on)
        if !on && floatingHidden { setFloatingHidden(false, focusing: false) }
        if on && surface == focusedSurface, let next = shownCards.last?.surfaceKey ?? tiledSurfaceFocus {
            focusSurface(next)
        }
        layoutPanes()
        SessionManager.shared.scheduleLayoutSave()
        return true
    }

    func setMinimized(_ pane: PaneKey, _ on: Bool) {
        setMinimizedSurface(.pane(pane), on)
    }

    func setMinimizedSurface(_ surface: SurfaceKey, _ on: Bool) {
        guard let i = floating.firstIndex(where: { $0.surfaceKey == surface }), floating[i].minimized != on else { return }
        let refocus = on && surface == focusedSurface
        finishLayoutMove()
        floating[i].minimized = on
        if !on { floating.append(floating.remove(at: i)) }
        restack()
        layoutPanes()
        if !on, let pane = surface.paneKey {
            reconcileVisibleAgentChatModes(for: [pane])
        }
        window?.invalidateCursorRects(for: self)
        if refocus, let next = shownCards.last?.surfaceKey ?? tiledSurfaceFocus { focusSurface(next) }
        SessionManager.shared.scheduleLayoutSave()
    }

    /// Puts floating `pane` back into the splits, on `direction`'s side of `target`.
    func dock(_ pane: PaneKey, nextTo target: PaneKey, direction: SplitDirName, share: CGFloat?) {
        dockSurface(.pane(pane), nextTo: .pane(target), direction: direction, share: share)
    }

    func dockSurface(_ surface: SurfaceKey, nextTo target: SurfaceKey, direction: SplitDirName, share: CGFloat?) {
        guard let i = floating.firstIndex(where: { $0.surfaceKey == surface }),
              root.containsSurface(target),
              let node = splitLeafNode(for: surface) else { return }
        floatedFrames[surface] = floating[i].frame
        transitionLayout {
            zoomedSurface = nil
            floating.remove(at: i)
            if floating.isEmpty { floatingHidden = false }
            root = root.insertingSurface(node, at: target, direction: direction, share: share ?? 0.5)
            if share == nil && SessionManager.shared.config.autoBalance { root = root.equalized() }
        }
        window?.invalidateCursorRects(for: self)
        SessionManager.shared.scheduleLayoutSave()
    }

    /// Where Dock Pane puts a card: next to the pane of the splits focused last (else the one
    /// nearest the card), on the side the card is over.
    func dockAnchor(for pane: PaneKey) -> (pane: PaneKey, side: SplitDirName) {
        let card = cardFrames.first { $0.0 == .pane(pane) }?.1 ?? floatArea
        let tiles = root.frames(in: splitArea, gap: splitGap)
        return SplitLayoutGeometry.dockAnchor(for: card, tiledFocus: tiledFocus, tiles: tiles,
                                              fallbackPane: root.panes.first ?? .local(0))
    }

    func dockAnchor(for surface: SurfaceKey) -> (surface: SurfaceKey, side: SplitDirName)? {
        guard let fallback = tiledSurfaceFocus ?? root.surfaces.first else { return nil }
        let card = cardFrames.first { $0.0 == surface }?.1 ?? floatArea
        let tiles = root.surfaceFrames(in: splitArea, gap: splitGap)
        return SplitLayoutGeometry.surfaceDockAnchor(for: card, tiledFocus: tiledSurfaceFocus ?? fallback,
                                                     tiles: tiles, fallbackSurface: fallback)
    }

    /// Zooms a card over the whole tab (true), back to its place (false), or toggles (nil).
    func zoomCard(_ pane: PaneKey, _ on: Bool?) {
        zoomCardSurface(.pane(pane), on)
    }

    func zoomCardSurface(_ surface: SurfaceKey, _ on: Bool?) {
        guard let i = floating.firstIndex(where: { $0.surfaceKey == surface }) else { return }
        let zoomed = on ?? !floating[i].zoomed
        guard zoomed != floating[i].zoomed else { return }
        transitionLayout { floating[i].zoomed = zoomed }
        if focusedSurface != surface { focusSurface(surface) }
        window?.invalidateCursorRects(for: self)
        SessionManager.shared.scheduleLayoutSave()
    }

    /// The pane of the splits under `point` a card dropped there docks next to, its side, and
    /// the part of it the card would take.
    func dockTarget(at point: NSPoint, excluding pane: PaneKey) -> SplitDockTarget? {
        let tiles = visibleSurfaceFrames.compactMap { id, rect -> (PaneKey, CGRect)? in
            guard case .pane(let pk) = id, root.contains(pk), pk != pane else { return nil }
            return (pk, rect)
        }
        return SplitLayoutGeometry.dockTarget(at: point, excluding: pane, tiledFrames: tiles, gap: splitGap)
    }

    func dockTargetSurface(at point: NSPoint, excluding surface: SurfaceKey) -> SplitSurfaceDockTarget? {
        let tiles = visibleSurfaceFrames.filter { root.containsSurface($0.0) && $0.0 != surface }
        return SplitLayoutGeometry.surfaceDockTarget(at: point, excluding: surface, tiledFrames: tiles, gap: splitGap)
    }

    /// Shows the chips of the minimized cards dragged out of the row where they were left,
    /// inside `full`.
    func layoutPlacedChips(in full: NSRect) {
        let placed = floating.compactMap { card in
            card.minimized ? card.chip.map { (card.surfaceKey, $0) } : nil
        }
        let keep = Set(placed.map(\.0))
        for (surface, chip) in placedSurfaceChips where !keep.contains(surface) {
            chip.removeFromSuperview()
            placedSurfaceChips[surface] = nil
        }
        var added = false
        for (surface, fraction) in placed {
            let chip = placedSurfaceChips[surface] ?? {
                let chip = MinimizedCardChip(surface: surface)
                chip.onClick = { [weak self] in self?.focusSurface(surface) }
                chip.onPress = { [weak self] event in self?.trackChipDragSurface(surface, from: event) ?? false }
                addSubview(chip)
                placedSurfaceChips[surface] = chip
                added = true
                return chip
            }()
            let size = CGSize(width: chip.fittingSize.width, height: MinimizedCardChip.height)
            chip.frame = FloatingGeometry.chipRect(fraction, size: size, in: full)
            chip.isHidden = false
        }
        if added { restack() }
    }

    /// The chip of minimized `pane`, where it is on screen: in the row or on its own.
    func chipFrame(_ pane: PaneKey) -> CGRect? {
        chipFrame(for: .pane(pane))
    }

    func chipFrame(for surface: SurfaceKey) -> CGRect? {
        if let chip = placedSurfaceChips[surface], !chip.isHidden { return chip.frame }
        guard !minimizedBar.isHidden,
              let chip = minimizedBar.chips.first(where: { $0.surface == surface && !$0.isHidden }) else { return nil }
        return convert(chip.frame, from: minimizedBar)
    }

    /// Moves the chip of minimized `pane` until the mouse button is released.
    @discardableResult
    func trackChipDrag(_ pane: PaneKey, from event: NSEvent) -> Bool {
        trackChipDragSurface(.pane(pane), from: event)
    }

    @discardableResult
    func trackChipDragSurface(_ surface: SurfaceKey, from event: NSEvent) -> Bool {
        guard let window, let first = floating.first(where: { $0.surfaceKey == surface && $0.minimized }),
              let startRect = chipFrame(for: surface) else { return false }
        let start = first.chip
        let row = minimizedBar.isHidden ? nil : minimizedBar.frame
        let origin = convert(event.locationInWindow, from: nil)
        var moved = false
        var cancelled = false
        var dropped = startRect
        var released = origin
        var tabGap: TabGap?
        let sidebar = self.sidebar
        window.trackEvents(matching: [.leftMouseDragged, .leftMouseUp, .keyDown],
                           timeout: NSEvent.foreverDuration, mode: .eventTracking) { [weak self] e, stop in
            MainActor.assumeIsolated {
                guard let self, let e, let i = self.floating.firstIndex(where: { $0.surfaceKey == surface && $0.minimized }) else {
                    stop.pointee = true
                    return
                }
                // The chip and where it would drop follow the pointer, up to where the button comes up.
                @MainActor
                func follow(_ p: CGPoint) {
                    let area = self.paneArea
                    dropped = startRect.offsetBy(dx: p.x - origin.x, dy: p.y - origin.y)
                    self.floating[i].chip = FloatingGeometry.chipFraction(
                        of: FloatingGeometry.chipRect(FloatingGeometry.chipFraction(of: dropped, in: area),
                                                      size: dropped.size, in: area), in: area)
                    let drop: (gap: TabGap, line: CGRect)? = surface.paneKey.flatMap { pk in
                        sidebar?.cardDrop(at: self.convert(p, to: nil), for: pk)
                    }
                    tabGap = drop?.gap
                    sidebar?.showCardDrop(drop?.line)
                    self.needsLayout = true
                }
                switch e.type {
                case .leftMouseUp:
                    released = self.convert(e.locationInWindow, from: nil)
                    if moved { follow(released) }
                    stop.pointee = true
                case .keyDown:
                    guard e.keyCode == 53 else { return }
                    cancelled = true
                    self.floating[i].chip = start
                    stop.pointee = true
                default:
                    let p = self.convert(e.locationInWindow, from: nil)
                    if !moved && hypot(p.x - origin.x, p.y - origin.y) < 3 { return }
                    moved = true
                    follow(p)
                }
            }
        }
        sidebar?.showCardDrop(nil)
        if let tabGap, !cancelled, let pane = surface.paneKey, let source = tab ?? controller?.selectedTab {
            SessionManager.shared.moveCardToNewTab(pane, from: source, next: tabGap)
            return true
        }
        // Dropped on the row of chips (the row it left, or another's): back into it.
        if moved, !cancelled, let row, row.intersects(dropped),
           let i = floating.firstIndex(where: { $0.surfaceKey == surface }) {
            floating[i].chip = nil
        }
        needsLayout = true
        if moved && !cancelled { SessionManager.shared.scheduleLayoutSave() }
        return !MinimizedCardChip.isClick(moved: moved, cancelled: cancelled, released: released, chip: startRect)
    }

    /// Moves a card until the mouse button is released. Command docks it beside a split pane.
    /// A drag from the terminal body gives tab edges priority. Esc restores the card's position.
    /// Returns whether the press became a drag (or was cancelled): false for a click.
    @discardableResult
    func trackCardDrag(_ pane: PaneKey, from event: NSEvent, preferEdges: Bool = false) -> Bool {
        trackCardDragSurface(.pane(pane), from: event, preferEdges: preferEdges)
    }

    @discardableResult
    func trackCardDragSurface(_ surface: SurfaceKey, from event: NSEvent, preferEdges: Bool = false) -> Bool {
        guard let window, let start = floating.first(where: { $0.surfaceKey == surface }), !start.zoomed,
              let startRect = cardFrames.first(where: { $0.0 == surface })?.1 else { return false }
        let origin = convert(event.locationInWindow, from: nil)
        var moved = false
        var cancelled = false
        var target: SplitSurfaceDockTarget?
        var tabGap: TabGap?
        var edge: SplitDirName?
        let sidebar = self.sidebar
        window.trackEvents(matching: [.leftMouseDragged, .leftMouseUp, .keyDown, .flagsChanged],
                           timeout: NSEvent.foreverDuration, mode: .eventTracking) { [weak self] e, stop in
            MainActor.assumeIsolated {
                guard let self, let e, let i = self.floating.firstIndex(where: { $0.surfaceKey == surface }) else {
                    stop.pointee = true
                    return
                }
                switch e.type {
                case .leftMouseUp:
                    stop.pointee = true
                case .keyDown:
                    guard e.keyCode == 53 else { return }
                    cancelled = true
                    self.floating[i].frame = start.frame
                    stop.pointee = true
                default:
                    let p = self.convert(e.type == .flagsChanged ? window.mouseLocationOutsideOfEventStream
                                         : e.locationInWindow, from: nil)
                    if !moved && hypot(p.x - origin.x, p.y - origin.y) < 3 { return }
                    moved = true
                    let area = self.floatArea
                    let rect = startRect.offsetBy(dx: p.x - origin.x, dy: p.y - origin.y)
                    self.floating[i].frame = FloatingGeometry.fraction(of: FloatingGeometry.rect(
                        FloatingGeometry.fraction(of: rect, in: area), in: area, minSize: self.minCardSize(self.floating[i])),
                                                                       in: area)
                    let windowPoint = self.convert(p, to: nil)
                    let drop: (gap: TabGap, line: CGRect)? = surface.paneKey.flatMap { pk in
                        sidebar?.cardDrop(at: windowPoint, for: pk)
                    }
                    tabGap = drop?.gap
                    sidebar?.showCardDrop(drop?.line)
                    let tiled = self.showsHeaders ? self.splitArea : self.paneArea
                    let tiledFrames = self.visibleSurfaceFrames.filter { self.root.containsSurface($0.0) && $0.0 != surface }
                    switch SplitLayoutGeometry.resolveSurfaceCardDrop(
                        point: p, tiledArea: tiled, hasSidebarDrop: tabGap != nil,
                        commandPressed: e.modifierFlags.contains(.command), preferEdges: preferEdges,
                        excluding: surface, tiledFrames: tiledFrames, gap: self.splitGap
                    ) {
                    case .dock(let resolved):
                        target = resolved
                        edge = nil
                        self.dockIndicator.show(resolved.rect)
                    case .sidebarGap:
                        target = nil
                        edge = nil
                        self.dockIndicator.show(nil)
                    case .edge(let dir):
                        target = nil
                        edge = dir
                        self.dockIndicator.show(FloatingGeometry.edgeRect(dir, in: tiled))
                    case .freeMove:
                        target = nil
                        edge = nil
                        self.dockIndicator.show(nil)
                    }
                    self.needsLayout = true
                }
            }
        }
        dockIndicator.show(nil)
        sidebar?.showCardDrop(nil)
        if let target, !cancelled {
            dockSurface(surface, nextTo: target.surface, direction: target.side, share: nil)
            focusSurface(surface)
            return true
        }
        if let tabGap, !cancelled, let pane = surface.paneKey, let source = tab ?? controller?.selectedTab {
            SessionManager.shared.moveCardToNewTab(pane, from: source, next: tabGap)
            return true
        }
        if let edge, moved, !cancelled {
            moveSurfaceToEdge(surface, edge)
            focusSurface(surface)
            return true
        }
        needsLayout = true
        window.invalidateCursorRects(for: self)
        if moved && !cancelled { SessionManager.shared.scheduleLayoutSave() }
        return moved || cancelled
    }

    var sidebar: TabSidebarViewController? {
        guard let target = tab ?? controller?.selectedTab else { return nil }
        return SessionManager.shared.canMoveCards(target) ? controller?.sidebar : nil
    }

    func centeredCardFrame(at point: CGPoint) -> CGRect {
        FloatingGeometry.centered(at: point, in: floatArea, index: floating.count)
    }

    func floatSource(_ info: NSDraggingInfo) -> TabItem? {
        guard let target = tab ?? controller?.selectedTab,
              let src = TabSidebarViewController.draggedTabItem(info)
        else { return nil }
        return SessionManager.shared.canFloat(src, into: target) ? src : nil
    }

    func showTabDrop(_ info: NSDraggingInfo) -> NSDragOperation {
        guard floatSource(info) != nil else {
            dockIndicator.show(nil)
            return []
        }
        let p = convert(info.draggingLocation, from: nil)
        dockIndicator.show(FloatingGeometry.rect(centeredCardFrame(at: p), in: floatArea))
        return .move
    }

    override func draggingEntered(_ sender: NSDraggingInfo) -> NSDragOperation { showTabDrop(sender) }

    override func draggingUpdated(_ sender: NSDraggingInfo) -> NSDragOperation { showTabDrop(sender) }

    override func draggingExited(_ sender: NSDraggingInfo?) { dockIndicator.show(nil) }

    override func draggingEnded(_ sender: NSDraggingInfo) { dockIndicator.show(nil) }

    override func performDragOperation(_ sender: NSDraggingInfo) -> Bool {
        dockIndicator.show(nil)
        guard let target = tab ?? controller?.selectedTab, let src = floatSource(sender) else { return false }
        SessionManager.shared.floatTab(src, into: target, at: convert(sender.draggingLocation, from: nil))
        return true
    }
}
