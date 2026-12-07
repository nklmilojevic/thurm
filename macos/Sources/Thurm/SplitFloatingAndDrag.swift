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
    func cardEdges(at point: NSPoint) -> (pane: PaneKey, edges: FloatingEdges, rect: CGRect)? {
        for (id, rect) in cardFrames.reversed() {
            let edges = FloatingGeometry.edges(at: point, of: rect)
            if !edges.isEmpty {
                return floating.first { $0.pane == id }?.zoomed == true ? nil : (id, edges, rect)
            }
            if rect.contains(point) { return nil }
        }
        return nil
    }

    override func mouseDown(with event: NSEvent) {
        let p = convert(event.locationInWindow, from: nil)
        if let hit = cardEdges(at: p) {
            focus(hit.pane)
            resizing = (hit.pane, hit.edges, hit.rect, p)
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
        if let r = resizing, let i = floating.firstIndex(where: { $0.pane == r.pane }) {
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

    static func dividerCursorRects(
        dividers: [SplitDivider],
        cardFrames: [(PaneKey, CGRect)],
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
        for (i, (id, r)) in cards.enumerated() where floating.first(where: { $0.pane == id })?.zoomed == false {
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
    /// (nil). False when it cannot float: the splits keep at least one pane.
    @discardableResult
    func setFloating(_ pane: PaneKey, _ on: Bool?) -> Bool {
        let floats = isFloating(pane)
        guard on ?? !floats else {
            if floats {
                let anchor = dockAnchor(for: pane)
                dock(pane, nextTo: anchor.pane, direction: anchor.side, share: nil)
                focus(pane)
            }
            return true
        }
        guard !floats else { return true }
        guard lift(pane) else { return false }
        focus(pane)
        SessionManager.shared.scheduleLayoutSave()
        return true
    }

    /// Takes `pane` out of the splits as a card where it floated last (or where new cards go),
    /// leaving the focus alone. A `minimized` one goes straight to a chip, and hidden cards stay
    /// hidden; another shows them. False when the splits would lose their last pane.
    func lift(_ pane: PaneKey, minimized: Bool = false) -> Bool {
        guard canFloat(pane), let rest = root.removing(pane) else { return false }
        let frame = floatedFrames[pane] ?? FloatingGeometry.defaultFraction(index: floating.count)
        transitionLayout {
            if zoomedPane == pane { zoomedPane = nil }
            root = SessionManager.shared.config.autoBalance ? rest.equalized() : rest
            floating.append(FloatingCard(pane: pane, frame: frame, minimized: minimized))
            if !minimized { floatingHidden = false }
        }
        window?.invalidateCursorRects(for: self)
        return true
    }

    /// Floats `cards`, panes of other tabs that left them first, above the splits: shown or
    /// hidden like the tab's other cards, or with none, as `hidden` says.
    func addFloating(_ cards: [FloatingPane], hidden: Bool) {
        let new = cards.filter { !contains($0.pane) }
        guard !new.isEmpty else { return }
        transitionLayout {
            if floating.isEmpty { floatingHidden = hidden }
            floating += new.map(FloatingCard.init)
        }
        window?.invalidateCursorRects(for: self)
    }

    /// Floats `pane`, a new pane of this tab, above the splits (at `place`, or where new cards
    /// go) and focuses it (unless `takeFocus` is false, or it starts `minimized` to a chip).
    /// Hidden cards show again, but for a `minimized` one: its chip shows without them.
    func addNewFloating(_ pane: PaneKey, place: FloatPlace? = nil, takeFocus: Bool = true,
                        minimized: Bool = false) {
        guard !contains(pane) else { return }
        let placed = place.flatMap { cardFrame(for: $0) }
        if place != nil && placed == nil { tlog("new floating pane \(pane): its place's anchor is not shown here") }
        let frame = placed?.frame ?? FloatingGeometry.defaultFraction(index: floating.count)
        transitionLayout {
            floating.append(FloatingCard(pane: pane, frame: frame, cells: placed?.cells, minimized: minimized))
            if !minimized { floatingHidden = false }
        }
        if takeFocus && !minimized { focus(pane) }
        window?.invalidateCursorRects(for: self)
        SessionManager.shared.scheduleLayoutSave()
    }

    /// Moves and resizes floating `pane` to `place`, floating it first when it is in the splits.
    /// False when it cannot: `place` counts from a pane not in this tab, or the splits would
    /// lose their last pane.
    @discardableResult
    func placeFloating(_ pane: PaneKey, at place: FloatPlace) -> Bool {
        guard contains(pane), cardFrame(for: place, excluding: pane) != nil else { return false }
        // Out of the splits first: the panes left there, the anchor among them, take their space.
        if !isFloating(pane) {
            guard setFloating(pane, true) else { return false }
        }
        guard let placed = cardFrame(for: place, excluding: pane),
              let i = floating.firstIndex(where: { $0.pane == pane }) else { return false }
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
        switch place {
        case .fraction(let frame):
            return (frame, nil)
        case let .cells(anchorID, col, row, size):
            // Where layout puts the anchor's terminal, not where it is mid-move.
            guard let anchor = paneIds.first(where: { $0.id == anchorID }), anchor != excluding,
                  let rect = targetFrames.first(where: { $0.0 == anchor })?.1, let m = gridMetrics else { return nil }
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
        let refocus = hidden && isFloating(focusedPane)
        floatingHidden = hidden
        layoutPanes()
        window?.invalidateCursorRects(for: self)
        if refocus {
            focus(tiledFocus)
        } else if !hidden && focusing, let front = shownCards.last {
            focus(front.pane)
        }
        SessionManager.shared.scheduleLayoutSave()
    }

    /// Puts `pane`, floating or in the splits, on the `edge` side of the whole tab, with half of
    /// it.
    func moveToEdge(_ pane: PaneKey, _ edge: SplitDirName) {
        if let i = floating.firstIndex(where: { $0.pane == pane }) {
            floatedFrames[pane] = floating[i].frame
            transitionLayout {
                zoomedPane = nil
                floating.remove(at: i)
                if floating.isEmpty { floatingHidden = false }
                root = root.wrapping(pane, edge: edge)
            }
        } else {
            guard let rest = root.removing(pane), root.contains(pane) else { return }
            transitionLayout {
                zoomedPane = nil
                root = rest.wrapping(pane, edge: edge)
            }
        }
        window?.invalidateCursorRects(for: self)
        SessionManager.shared.scheduleLayoutSave()
    }

    /// A split pane can move if another pane remains in the split tree.
    func canMoveSplit(_ pane: PaneKey) -> Bool { root.contains(pane) && root.panes.count > 1 }

    /// Moves a split pane to an edge of the tab or to one side of another pane. Esc cancels.
    /// Returns whether the press became a drag (or was cancelled): false for a click.
    @discardableResult
    func trackPaneDrag(_ pane: PaneKey, from event: NSEvent) -> Bool {
        guard let window, canMoveSplit(pane) else { return false }
        let origin = convert(event.locationInWindow, from: nil)
        var moved = false
        var cancelled = false
        var edge: SplitDirName?
        var target: SplitDockTarget?
        window.trackEvents(matching: [.leftMouseDragged, .leftMouseUp, .keyDown], timeout: NSEvent.foreverDuration,
                           mode: .eventTracking) { [weak self] e, stop in
            MainActor.assumeIsolated {
                guard let self, let e else {
                    stop.pointee = true
                    return
                }
                switch e.type {
                case .leftMouseUp:
                    stop.pointee = true
                case .keyDown:
                    guard e.keyCode == 53 else { return }
                    cancelled = true
                    stop.pointee = true
                default:
                    let p = self.convert(e.locationInWindow, from: nil)
                    if !moved && hypot(p.x - origin.x, p.y - origin.y) < 3 { return }
                    moved = true
                    let tiled = self.showsHeaders ? self.splitArea : self.paneArea
                    edge = FloatingGeometry.edge(at: p, in: tiled)
                    target = edge == nil ? self.dockTarget(at: p, excluding: pane) : nil
                    self.dockIndicator.show(edge.map { FloatingGeometry.edgeRect($0, in: tiled) } ?? target?.rect)
                }
            }
        }
        dockIndicator.show(nil)
        guard moved, !cancelled else { return moved || cancelled }
        if let edge {
            moveToEdge(pane, edge)
        } else if let target {
            move(pane, nextTo: target.pane, direction: target.side, share: nil)
        } else {
            return true
        }
        focus(pane)
        SessionManager.shared.scheduleLayoutSave()
        return true
    }

    /// Minimizes `pane` to a chip (floating it first when it is in the splits), or brings it
    /// back (showing hidden cards), at `place` when given. The focus never goes to `pane`: it
    /// stays where it is, or when it was on `pane`, goes to the card on top or the splits.
    /// False when it cannot float (the splits keep at least one pane) or `place` counts from a
    /// pane not in this tab.
    @discardableResult
    func minimize(_ pane: PaneKey, _ on: Bool, at place: FloatPlace? = nil) -> Bool {
        guard contains(pane) else { return false }
        if let place, cardFrame(for: place, excluding: pane) == nil { return false }
        if !isFloating(pane) {
            // Bringing back a pane of the splits with no place: nothing to do.
            guard on || place != nil else { return true }
            guard lift(pane, minimized: on) else { return false }
        }
        // Out of the splits first: the panes left there, the anchor among them, take their space.
        if let place, let placed = cardFrame(for: place, excluding: pane),
           let i = floating.firstIndex(where: { $0.pane == pane }) {
            floating[i].frame = placed.frame
            floating[i].cells = placed.cells
            floating[i].zoomed = false
        }
        setMinimized(pane, on)
        if !on && floatingHidden { setFloatingHidden(false, focusing: false) }
        if on && pane == focusedPane { focus(shownCards.last?.pane ?? tiledFocus) }
        layoutPanes()
        SessionManager.shared.scheduleLayoutSave()
        return true
    }

    func setMinimized(_ pane: PaneKey, _ on: Bool) {
        guard let i = floating.firstIndex(where: { $0.pane == pane }), floating[i].minimized != on else { return }
        let refocus = on && pane == focusedPane
        finishLayoutMove()
        floating[i].minimized = on
        if !on { floating.append(floating.remove(at: i)) }
        restack()
        layoutPanes()
        window?.invalidateCursorRects(for: self)
        if refocus { focus(shownCards.last?.pane ?? tiledFocus) }
        SessionManager.shared.scheduleLayoutSave()
    }

    /// Puts floating `pane` back into the splits, on `direction`'s side of `target`.
    func dock(_ pane: PaneKey, nextTo target: PaneKey, direction: SplitDirName, share: CGFloat?) {
        guard let i = floating.firstIndex(where: { $0.pane == pane }), root.contains(target) else { return }
        floatedFrames[pane] = floating[i].frame
        transitionLayout {
            zoomedPane = nil
            floating.remove(at: i)
            if floating.isEmpty { floatingHidden = false }
            root = root.inserting(pane, at: target, direction: direction, share: share ?? 0.5)
            if share == nil && SessionManager.shared.config.autoBalance { root = root.equalized() }
        }
        window?.invalidateCursorRects(for: self)
        SessionManager.shared.scheduleLayoutSave()
    }

    /// Where Dock Pane puts a card: next to the pane of the splits focused last (else the one
    /// nearest the card), on the side the card is over.
    func dockAnchor(for pane: PaneKey) -> (pane: PaneKey, side: SplitDirName) {
        let card = cardFrames.first { $0.0 == pane }?.1 ?? floatArea
        let tiles = root.frames(in: splitArea, gap: splitGap)
        return SplitLayoutGeometry.dockAnchor(for: card, tiledFocus: tiledFocus, tiles: tiles,
                                              fallbackPane: root.panes[0])
    }

    /// Zooms a card over the whole tab (true), back to its place (false), or toggles (nil).
    func zoomCard(_ pane: PaneKey, _ on: Bool?) {
        guard let i = floating.firstIndex(where: { $0.pane == pane }) else { return }
        let zoomed = on ?? !floating[i].zoomed
        guard zoomed != floating[i].zoomed else { return }
        transitionLayout { floating[i].zoomed = zoomed }
        if focusedPane != pane { focus(pane) }
        window?.invalidateCursorRects(for: self)
        SessionManager.shared.scheduleLayoutSave()
    }

    /// The pane of the splits under `point` a card dropped there docks next to, its side, and
    /// the part of it the card would take.
    func dockTarget(at point: NSPoint, excluding pane: PaneKey) -> SplitDockTarget? {
        let tiles = visibleFrames.filter { root.contains($0.0) && $0.0 != pane }
        return SplitLayoutGeometry.dockTarget(at: point, excluding: pane, tiledFrames: tiles, gap: splitGap)
    }

    /// Shows the chips of the minimized cards dragged out of the row where they were left,
    /// inside `full`.
    func layoutPlacedChips(in full: NSRect) {
        let placed = floating.compactMap { card in
            card.minimized ? card.chip.map { (card.pane, $0) } : nil
        }
        let keep = Set(placed.map(\.0))
        for (pane, chip) in placedChips where !keep.contains(pane) {
            chip.removeFromSuperview()
            placedChips[pane] = nil
        }
        var added = false
        for (pane, fraction) in placed {
            let chip = placedChips[pane] ?? {
                let chip = MinimizedCardChip(pane: pane)
                chip.onClick = { [weak self] in self?.focus(pane) }
                chip.onPress = { [weak self] event in self?.trackChipDrag(pane, from: event) ?? false }
                addSubview(chip)
                placedChips[pane] = chip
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
        if let chip = placedChips[pane], !chip.isHidden { return chip.frame }
        guard !minimizedBar.isHidden,
              let chip = minimizedBar.chips.first(where: { $0.pane == pane && !$0.isHidden }) else { return nil }
        return convert(chip.frame, from: minimizedBar)
    }

    /// Moves the chip of minimized `pane` until the mouse button is released: anywhere in the
    /// tab, where it stays; back into the row of chips when dropped on it; or onto the sidebar,
    /// where the pane becomes a tab there. Esc puts it back. Returns false for a click (released
    /// over the chip without a drag), true for anything else.
    @discardableResult
    func trackChipDrag(_ pane: PaneKey, from event: NSEvent) -> Bool {
        guard let window, let first = floating.first(where: { $0.pane == pane && $0.minimized }),
              let startRect = chipFrame(pane) else { return false }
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
                guard let self, let e, let i = self.floating.firstIndex(where: { $0.pane == pane && $0.minimized }) else {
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
                    let drop = sidebar?.cardDrop(at: self.convert(p, to: nil), for: pane)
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
        if let tabGap, !cancelled, let source = tab ?? controller?.selectedTab {
            SessionManager.shared.moveCardToNewTab(pane, from: source, next: tabGap)
            return true
        }
        // Dropped on the row of chips (the row it left, or another's): back into it.
        if moved, !cancelled, let row, row.intersects(dropped),
           let i = floating.firstIndex(where: { $0.pane == pane }) {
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
        guard let window, let start = floating.first(where: { $0.pane == pane }), !start.zoomed,
              let startRect = cardFrames.first(where: { $0.0 == pane })?.1 else { return false }
        let origin = convert(event.locationInWindow, from: nil)
        var moved = false
        var cancelled = false
        var target: SplitDockTarget?
        var tabGap: TabGap?
        var edge: SplitDirName?
        let sidebar = self.sidebar
        window.trackEvents(matching: [.leftMouseDragged, .leftMouseUp, .keyDown, .flagsChanged],
                           timeout: NSEvent.foreverDuration, mode: .eventTracking) { [weak self] e, stop in
            MainActor.assumeIsolated {
                guard let self, let e, let i = self.floating.firstIndex(where: { $0.pane == pane }) else {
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
                    let drop = sidebar?.cardDrop(at: windowPoint, for: pane)
                    tabGap = drop?.gap
                    sidebar?.showCardDrop(drop?.line)
                    let tiled = self.showsHeaders ? self.splitArea : self.paneArea
                    let tiledFrames = self.visibleFrames.filter { self.root.contains($0.0) && $0.0 != pane }
                    switch SplitLayoutGeometry.resolveCardDrop(
                        point: p, tiledArea: tiled, hasSidebarDrop: tabGap != nil,
                        commandPressed: e.modifierFlags.contains(.command), preferEdges: preferEdges,
                        excluding: pane, tiledFrames: tiledFrames, gap: self.splitGap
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
            dock(pane, nextTo: target.pane, direction: target.side, share: nil)
            focus(pane)
            return true
        }
        if let tabGap, !cancelled, let source = tab ?? controller?.selectedTab {
            SessionManager.shared.moveCardToNewTab(pane, from: source, next: tabGap)
            return true
        }
        if let edge, moved, !cancelled {
            moveToEdge(pane, edge)
            focus(pane)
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
