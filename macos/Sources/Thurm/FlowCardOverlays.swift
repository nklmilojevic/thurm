import AppKit
import SwiftUI

// MARK: - Data Model & Refresh Key

/// Decoded snapshot of a fire-and-forget in-band rich flow output card anchored in scrollback.
struct FlowCardInfo: Identifiable, Equatable, Codable, Sendable {
    let seq: UInt64
    let cardId: String?
    let title: String?
    let icon: String?
    let nodes: [PluginWidgetNode]
    let absRow: Int
    let viewportRow: Int?

    var id: UInt64 { seq }

    private enum CodingKeys: String, CodingKey {
        case seq
        case cardId = "id"
        case title
        case icon
        case nodes
        case absRow = "abs_row"
        case viewportRow = "viewport_row"
    }

    init(
        seq: UInt64,
        cardId: String? = nil,
        title: String? = nil,
        icon: String? = nil,
        nodes: [PluginWidgetNode],
        absRow: Int,
        viewportRow: Int?
    ) {
        self.seq = seq
        self.cardId = cardId.flatMap { PluginWidgetSanitizer.sanitizeId($0) }
        self.title = title.map {
            PluginWidgetSanitizer.sanitizeText($0, maxBytes: PluginWidgetBounds.maxTitleBytes)
        }.flatMap { $0.isEmpty ? nil : $0 }
        self.icon = icon.flatMap { PluginWidgetSanitizer.sanitizeIcon($0) }
        self.nodes = Array(nodes.prefix(PluginWidgetBounds.maxNodesPerPanel))
        self.absRow = max(0, absRow)
        self.viewportRow = viewportRow
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        let seq: UInt64
        if let u = try? c.decodeIfPresent(UInt64.self, forKey: .seq) {
            seq = u
        } else if let i = try? c.decodeIfPresent(Int64.self, forKey: .seq) {
            seq = UInt64(clamping: max(0, i))
        } else {
            seq = 0
        }
        let rawId = try? c.decodeIfPresent(String.self, forKey: .cardId)
        let rawTitle = try? c.decodeIfPresent(String.self, forKey: .title)
        let rawIcon = try? c.decodeIfPresent(String.self, forKey: .icon)
        let rawNodes = (try? c.decodeIfPresent([PluginWidgetNode].self, forKey: .nodes)) ?? []
        let absRowRaw = (try? c.decodeIfPresent(Int64.self, forKey: .absRow)) ?? 0
        let viewportRowRaw = try? c.decodeIfPresent(Int64.self, forKey: .viewportRow)
        let clampedAbs = Int(clamping: max(0, absRowRaw))
        let clampedViewport = viewportRowRaw.map { Int(clamping: $0) }
        self.init(
            seq: seq,
            cardId: rawId,
            title: rawTitle,
            icon: rawIcon,
            nodes: rawNodes,
            absRow: clampedAbs,
            viewportRow: clampedViewport
        )
    }
}

struct FlowCardThemeKey: Equatable {
    let isDark: Bool
    let surfaceRGBA: UInt32
    let strokeRGBA: UInt32
    let accentRGBA: UInt32

    init(isDark: Bool, surfaceRGBA: UInt32, strokeRGBA: UInt32, accentRGBA: UInt32) {
        self.isDark = isDark
        self.surfaceRGBA = surfaceRGBA
        self.strokeRGBA = strokeRGBA
        self.accentRGBA = accentRGBA
    }

    init(_ chrome: ChromePalette) {
        self.isDark = chrome.isDark
        self.surfaceRGBA = Self.rgba(chrome.surface)
        self.strokeRGBA = Self.rgba(chrome.stroke)
        self.accentRGBA = Self.rgba(chrome.accent)
    }

    private static func rgba(_ color: NSColor) -> UInt32 {
        let c = color.usingColorSpace(.sRGB) ?? color
        let r = UInt32(clamping: Int((c.redComponent * 255).rounded()))
        let g = UInt32(clamping: Int((c.greenComponent * 255).rounded()))
        let b = UInt32(clamping: Int((c.blueComponent * 255).rounded()))
        let a = UInt32(clamping: Int((c.alphaComponent * 255).rounded()))
        return (r << 24) | (g << 16) | (b << 8) | a
    }
}

struct FlowCardRefreshKey: Equatable {
    let paneKey: PaneKey
    let snapshotValid: Bool
    let flowGeneration: UInt64
    let displayOffset: UInt32
    let altScreen: Bool

    static func shouldFetch(lastKey: FlowCardRefreshKey?, nextKey: FlowCardRefreshKey, force: Bool) -> Bool {
        force || lastKey != nextKey
    }
}

/// Per-pane UI interaction state for anchored flow cards (collapse/expand & dismiss).
struct FlowCardOverlayState: Equatable {
    var collapsedSeqs: Set<UInt64> = []
    var dismissedSeqs: Set<UInt64> = []

    mutating func toggleCollapsed(_ seq: UInt64) {
        if collapsedSeqs.contains(seq) {
            collapsedSeqs.remove(seq)
        } else {
            collapsedSeqs.insert(seq)
        }
    }

    mutating func dismiss(_ seq: UInt64) {
        dismissedSeqs.insert(seq)
        collapsedSeqs.remove(seq)
    }

    mutating func prune(keeping liveSeqs: Set<UInt64>) {
        collapsedSeqs.formIntersection(liveSeqs)
        dismissedSeqs.formIntersection(liveSeqs)
    }

    func visibleCards(from cards: [FlowCardInfo], viewportRows: Int) -> [FlowCardInfo] {
        guard viewportRows > 0 else { return [] }
        return cards.filter { card in
            guard !dismissedSeqs.contains(card.seq),
                  let row = card.viewportRow,
                  row >= 0,
                  row < viewportRows
            else { return false }
            return true
        }
    }
}

// MARK: - Hosting View

/// Hosting view for an anchored flow card that forwards scroll-wheel events to the underlying
/// `TerminalView` whenever the card does not scroll or is already at its scroll boundary.
final class FlowCardHostingView: NSHostingView<FlowCardOverlayView> {
    var canScrollVertically: Bool = false

    override func scrollWheel(with event: NSEvent) {
        guard canScrollVertically,
              let scrollView = Self.findScrollView(in: self)
        else {
            superview?.scrollWheel(with: event)
            return
        }
        let docView = scrollView.documentView
        let docHeight = docView?.bounds.height ?? 0
        let clipBounds = scrollView.contentView.bounds
        let maxY = max(0, docHeight - clipBounds.height)
        let dy = event.scrollingDeltaY
        let scrollingUp = dy > 0
        let scrollingDown = dy < 0
        let isFlipped = docView?.isFlipped ?? true
        let atTop = isFlipped ? (clipBounds.origin.y <= 0.5) : (clipBounds.origin.y >= maxY - 0.5)
        let atBottom = isFlipped ? (clipBounds.origin.y >= maxY - 0.5) : (clipBounds.origin.y <= 0.5)
        if maxY <= 0.5 || (scrollingUp && atTop) || (scrollingDown && atBottom) {
            superview?.scrollWheel(with: event)
            return
        }
        super.scrollWheel(with: event)
    }

    private static func findScrollView(in view: NSView) -> NSScrollView? {
        if let sv = view as? NSScrollView {
            return sv
        }
        for sub in view.subviews {
            if let found = findScrollView(in: sub) {
                return found
            }
        }
        return nil
    }
}

// MARK: - SwiftUI Card View

@MainActor
struct FlowCardOverlayView: View {
    let card: FlowCardInfo
    let collapsed: Bool
    let chrome: ChromePalette
    var cardWidth: CGFloat?
    var useScrollView: Bool = false
    var bodyMaxHeight: CGFloat = FlowCardOverlayView.maxBodyHeight
    let onToggleCollapse: () -> Void
    let onDismiss: () -> Void
    var onOpenURL: (URL) -> Void = { url in
        MainActor.assumeIsolated {
            FlowCardOverlayView.defaultOpenURL(url)
        }
    }

    static let cardCornerRadius: CGFloat = 10
    static let maxBodyHeight: CGFloat = 220
    static let estimatedHeaderHeight: CGFloat = 32

    static func defaultOpenURL(_ url: URL) {
        guard let safe = PluginWidgetSanitizer.sanitizeURL(url.absoluteString) else {
            return
        }
        NSWorkspace.shared.open(safe)
    }

    var body: some View {
        let content = VStack(alignment: .leading, spacing: 0) {
            header
            if !collapsed && !card.nodes.isEmpty {
                Divider()
                    .overlay(Color(nsColor: chrome.stroke))
                if useScrollView {
                    ScrollView(.vertical) {
                        nodesContent
                    }
                    .frame(maxHeight: max(24, bodyMaxHeight))
                } else {
                    nodesContent
                        .fixedSize(horizontal: false, vertical: true)
                }
            }
        }
        .background(
            RoundedRectangle(cornerRadius: Self.cardCornerRadius, style: .continuous)
                .fill(Color(nsColor: chrome.surface).opacity(0.96))
        )
        .overlay {
            RoundedRectangle(cornerRadius: Self.cardCornerRadius, style: .continuous)
                .strokeBorder(Color(nsColor: chrome.stroke), lineWidth: 0.75)
        }
        .shadow(color: .black.opacity(chrome.isDark ? 0.28 : 0.08), radius: 6, y: 2)

        if let cardWidth {
            content.frame(width: cardWidth, alignment: .leading)
        } else {
            content
        }
    }

    private var nodesContent: some View {
        VStack(alignment: .leading, spacing: 8) {
            let bounded = PluginWidgetIdentity.stableNodes(card.nodes)
            ForEach(bounded) { entry in
                WidgetNodeView(
                    node: entry.element,
                    depth: 1,
                    chrome: chrome,
                    interaction: PluginWidgetInteraction(
                        onOpenURL: onOpenURL,
                        buttonsDisplayOnly: true
                    )
                )
            }
        }
        .padding(.horizontal, 10)
        .padding(.vertical, 8)
        .frame(maxWidth: .infinity, alignment: .leading)
    }

    private var header: some View {
        HStack(spacing: 6) {
            Button(action: onToggleCollapse) {
                HStack(spacing: 6) {
                    Image(systemName: collapsed ? "chevron.right" : "chevron.down")
                        .font(.system(size: 9.5, weight: .semibold))
                        .foregroundStyle(Color(nsColor: chrome.contentTertiary))
                        .frame(width: 10)
                    Image(systemName: PluginWidgetIcons.resolveSFSymbol(card.icon, defaultFallback: "sparkles"))
                        .font(.system(size: 11.5, weight: .semibold))
                        .foregroundStyle(Color(nsColor: chrome.accent))
                    Text(card.title ?? "Flow Output")
                        .font(.system(size: 11.5, weight: .semibold))
                        .foregroundStyle(Color(nsColor: chrome.contentPrimary))
                        .lineLimit(1)
                }
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)

            Spacer(minLength: 8)

            Button(action: onDismiss) {
                Image(systemName: "xmark")
                    .font(.system(size: 9.5, weight: .semibold))
                    .foregroundStyle(Color(nsColor: chrome.contentTertiary))
                    .frame(width: 18, height: 18)
                    .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .help("Dismiss card")
        }
        .padding(.horizontal, 10)
        .padding(.vertical, 6)
    }
}

// MARK: - TerminalView Integration

private final class FlippedFlowCardStackView: NSView {
    override var isFlipped: Bool { true }
}

extension TerminalView {
    private static let maxMountedFlowCardOverlays = 8
    private static let flowCardGap: CGFloat = 4
    private static let flowCardTopMargin: CGFloat = 4
    private static let flowCardBottomMargin: CGFloat = 4

    /// Shared collision-free vertical stack placement used by both full layout and fractional
    /// smooth-scroll repositioning so packed cards never overlap near the viewport edge.
    static func placeFlowCardStack(
        anchors: [CGFloat],
        heights: [CGFloat],
        boundsHeight: CGFloat,
        topMargin: CGFloat = flowCardTopMargin,
        bottomMargin: CGFloat = flowCardBottomMargin,
        cardGap: CGFloat = flowCardGap
    ) -> [CGFloat] {
        guard !anchors.isEmpty, anchors.count == heights.count else { return [] }
        // Pass 1: place each card at or below its anchor without overlapping the previous card.
        var ys = Array(repeating: topMargin, count: anchors.count)
        for i in anchors.indices {
            let minY = i == 0 ? topMargin : (ys[i - 1] + heights[i - 1] + cardGap)
            ys[i] = max(anchors[i], minY)
        }
        // Pass 2: shift cards upward if the bottom card spills past the bottom margin.
        var maxBottom = boundsHeight - bottomMargin
        for i in anchors.indices.reversed() {
            let maxY = maxBottom - heights[i]
            if ys[i] > maxY {
                ys[i] = maxY
            }
            maxBottom = ys[i] - cardGap
        }
        // Pass 3: clamp forward from top margin so no header escapes above the viewport or overlaps.
        var cursorY = topMargin
        for i in anchors.indices {
            if ys[i] < cursorY {
                ys[i] = cursorY
            }
            cursorY = ys[i] + heights[i] + cardGap
        }
        return ys
    }

    /// Lowest security/chrome overlay currently mounted directly on `self`, so untrusted PTY
    /// flow cards are always placed strictly beneath security prompts and chrome.
    var lowestChromeOverlaySubview: NSView? {
        let candidates: [NSView?] = [
            permissionDockOverlay,
            offlineOverlay,
            stickyCommandHeader,
            copyModePill,
            toastView,
            lockBadge,
            restoredBannerView,
            markedLabel,
        ]
        let currentSubviews = subviews
        return candidates
            .compactMap { $0 }
            .filter { $0.superview === self }
            .min { a, b in
                guard let ia = currentSubviews.firstIndex(of: a),
                      let ib = currentSubviews.firstIndex(of: b)
                else { return false }
                return ia < ib
            }
    }

    func clearFlowCardOverlays() {
        for view in flowCardHostViews.values {
            view.removeFromSuperview()
        }
        flowCardHostViews.removeAll()
        flowCardBaseYPositions.removeAll()
        flowCardCachedLayout.removeAll()
        flowCardStackScrollView?.removeFromSuperview()
        flowCardStackScrollView = nil
        flowCardUsingScrollStack = false
        lastFlowCardsAnchorOffset = nil
    }

    private func currentFlowCardAnchorOffsetPoints() -> CGFloat {
        if let override = flowCardAnchorOffsetOverrideForTesting {
            return override
        }
        let scale = max(1, backingScale)
        return (CGFloat(terminalAnchorOffsetPixels) + CGFloat(smoothScrollY)) / scale
    }

    func repositionFlowCardOverlays() {
        guard !flowCardCachedLayout.isEmpty else { return }
        let anchorOffsetPoints = currentFlowCardAnchorOffsetPoints()
        if lastFlowCardsAnchorOffset == anchorOffsetPoints {
            return
        }
        lastFlowCardsAnchorOffset = anchorOffsetPoints
        if flowCardUsingScrollStack {
            // Overflowing short-pane stacks stay bounded to the viewport so every header remains
            // reachable by scrolling inside the stack container.
            return
        }
        let anchors = flowCardCachedLayout.map { ($0.baseAnchorY + anchorOffsetPoints).rounded() }
        let heights = flowCardCachedLayout.map(\.height)
        let ys = Self.placeFlowCardStack(
            anchors: anchors,
            heights: heights,
            boundsHeight: bounds.height
        )
        for (idx, item) in flowCardCachedLayout.enumerated() {
            guard let host = flowCardHostViews[item.seq] else { continue }
            var frame = host.frame
            frame.origin.y = ys[idx].rounded()
            host.frame = frame
        }
    }

    func refreshFlowCards(force: Bool = false) {
        let altScreen = (renderer.snapshot.info.modes & TermMode.altScreen) != 0
        if isDetached || isOffline || altScreen || !renderer.snapshot.valid || isInCopyMode {
            let hadState = !flowCards.isEmpty || !flowCardHostViews.isEmpty || lastFlowCardsFetchKey != nil
            flowCards = []
            lastFlowCardsFetchKey = nil
            lastFlowCardsThemeKey = nil
            if hadState {
                clearFlowCardOverlays()
            }
            return
        }

        let gen = flowGenerationFetcherForTesting?(pane) ?? Core.shared.flowGeneration(pane)
        let themeKey = FlowCardThemeKey(SessionManager.shared.config.chrome)
        let nextKey = FlowCardRefreshKey(
            paneKey: pane,
            snapshotValid: renderer.snapshot.valid,
            flowGeneration: gen,
            displayOffset: renderer.snapshot.info.display_offset,
            altScreen: altScreen
        )
        let themeChanged = lastFlowCardsThemeKey != themeKey
        if FlowCardRefreshKey.shouldFetch(lastKey: lastFlowCardsFetchKey, nextKey: nextKey, force: force) {
            let fetched = flowCardsFetcherForTesting?(pane) ?? Core.shared.flowCards(pane)
            flowCards = fetched
            lastFlowCardsFetchKey = nextKey
            lastFlowCardsThemeKey = themeKey
            flowCardOverlayState.prune(keeping: Set(fetched.map(\.seq)))
            layoutFlowCardOverlays()
        } else if themeChanged {
            lastFlowCardsThemeKey = themeKey
            layoutFlowCardOverlays()
        } else if lastFlowCardsAnchorOffset != currentFlowCardAnchorOffsetPoints() {
            repositionFlowCardOverlays()
        }
    }

    func layoutFlowCardOverlays() {
        let altScreen = (renderer.snapshot.info.modes & TermMode.altScreen) != 0
        guard !isDetached,
              !isOffline,
              !altScreen,
              !isInCopyMode,
              !isHiddenOrHasHiddenAncestor,
              renderer.snapshot.valid,
              bounds.width >= 200
        else {
            clearFlowCardOverlays()
            return
        }

        let viewportRows = Int(clamping: renderer.snapshot.rows)
        let visible = Array(
            flowCardOverlayState
                .visibleCards(from: flowCards, viewportRows: viewportRows)
                .suffix(Self.maxMountedFlowCardOverlays)
        ).sorted { a, b in
            let ra = a.viewportRow ?? 0
            let rb = b.viewportRow ?? 0
            if ra != rb { return ra < rb }
            return a.seq < b.seq
        }
        let visibleSeqs = Set(visible.map(\.seq))
        for (seq, view) in flowCardHostViews where !visibleSeqs.contains(seq) {
            view.removeFromSuperview()
            flowCardHostViews.removeValue(forKey: seq)
            flowCardBaseYPositions.removeValue(forKey: seq)
        }
        guard !visible.isEmpty else {
            flowCardCachedLayout.removeAll()
            flowCardStackScrollView?.removeFromSuperview()
            flowCardStackScrollView = nil
            flowCardUsingScrollStack = false
            lastFlowCardsAnchorOffset = nil
            return
        }

        let scale = max(1, backingScale)
        let metrics = Self.gridMetrics(scale: scale)
        let cellHeight = metrics?.cell.height ?? cellSizePoints.height
        let topPad = metrics?.padding.y ?? 0
        let sidePad: CGFloat = max(8, metrics?.padding.x ?? 8)
        let cardWidth = min(max(200, bounds.width - sidePad * 2), 680)
        let anchorOffsetPoints = currentFlowCardAnchorOffsetPoints()
        let chrome = SessionManager.shared.config.chrome
        let chromeAnchor = lowestChromeOverlaySubview
        let cardGap = Self.flowCardGap
        let topMargin = Self.flowCardTopMargin
        let bottomMargin = Self.flowCardBottomMargin
        let usableViewportHeight = max(FlowCardOverlayView.estimatedHeaderHeight, bounds.height - topMargin - bottomMargin)

        struct MeasuredCard {
            let card: FlowCardInfo
            let collapsed: Bool
            let host: FlowCardHostingView
            let baseAnchorY: CGFloat
            let anchorY: CGFloat
            let unscrolledHeight: CGFloat
            let cappedHeight: CGFloat
            var height: CGFloat
            let toggleCollapse: () -> Void
            let dismissCard: () -> Void
        }

        let maxCardHeight = min(
            FlowCardOverlayView.estimatedHeaderHeight + FlowCardOverlayView.maxBodyHeight,
            usableViewportHeight
        )
        var measured: [MeasuredCard] = []
        measured.reserveCapacity(visible.count)

        for card in visible {
            guard let row = card.viewportRow else { continue }
            let collapsed = flowCardOverlayState.collapsedSeqs.contains(card.seq)
            let seq = card.seq
            let toggleCollapse: () -> Void = { [weak self] in
                guard let self else { return }
                self.flowCardOverlayState.toggleCollapsed(seq)
                self.layoutFlowCardOverlays()
            }
            let dismissCard: () -> Void = { [weak self] in
                guard let self else { return }
                self.flowCardOverlayState.dismiss(seq)
                self.layoutFlowCardOverlays()
            }

            // Measure natural card height at `cardWidth` with no ScrollView so expanded cards
            // never collapse to header-only height.
            let unscrollableView = FlowCardOverlayView(
                card: card,
                collapsed: collapsed,
                chrome: chrome,
                cardWidth: cardWidth,
                useScrollView: false,
                onToggleCollapse: toggleCollapse,
                onDismiss: dismissCard
            )
            let host: FlowCardHostingView
            if let existing = flowCardHostViews[seq] {
                existing.rootView = unscrollableView
                host = existing
            } else {
                let created = FlowCardHostingView(rootView: unscrollableView)
                created.translatesAutoresizingMaskIntoConstraints = true
                flowCardHostViews[seq] = created
                host = created
            }

            let baseAnchorY = topPad + CGFloat(row) * cellHeight
            let anchorY = (baseAnchorY + anchorOffsetPoints).rounded()
            let unscrolledHeight = max(FlowCardOverlayView.estimatedHeaderHeight, host.fittingSize.height)
            let height = min(unscrolledHeight, maxCardHeight)
            measured.append(MeasuredCard(
                card: card,
                collapsed: collapsed,
                host: host,
                baseAnchorY: baseAnchorY,
                anchorY: anchorY,
                unscrolledHeight: unscrolledHeight,
                cappedHeight: height,
                height: height,
                toggleCollapse: toggleCollapse,
                dismissCard: dismissCard
            ))
        }

        // If stacked cards exceed the viewport height, shrink expanded bodies down toward the
        // header height before positioning so every card header remains individually reachable.
        let totalGap = cardGap * CGFloat(max(0, measured.count - 1))
        var totalHeight = measured.reduce(0) { $0 + $1.height } + totalGap
        if totalHeight > usableViewportHeight {
            var excess = totalHeight - usableViewportHeight
            // Shrink tallest expanded cards first.
            let order = measured.indices.sorted { measured[$0].height > measured[$1].height }
            for idx in order where excess > 0 {
                let minH = FlowCardOverlayView.estimatedHeaderHeight
                let reducible = max(0, measured[idx].height - minH)
                if reducible > 0 {
                    let cut = min(reducible, excess)
                    measured[idx].height -= cut
                    excess -= cut
                }
            }
            totalHeight = measured.reduce(0) { $0 + $1.height } + totalGap
        }

        let needsScrollStack = measured.count > 1 && totalHeight > usableViewportHeight + 0.5
        flowCardUsingScrollStack = needsScrollStack
        lastFlowCardsAnchorOffset = anchorOffsetPoints

        if needsScrollStack {
            // Pane is too short to display all card headers without clipping or overlap: place
            // them inside a single bounded scrollable stack so every header and control stays
            // individually reachable.
            let scrollView: NSScrollView
            if let existing = flowCardStackScrollView {
                scrollView = existing
            } else {
                let created = NSScrollView(frame: .zero)
                created.translatesAutoresizingMaskIntoConstraints = true
                created.drawsBackground = false
                created.hasVerticalScroller = true
                created.hasHorizontalScroller = false
                created.autohidesScrollers = true
                created.borderType = .noBorder
                created.documentView = FlippedFlowCardStackView(frame: .zero)
                flowCardStackScrollView = created
                scrollView = created
            }
            scrollView.frame = NSRect(x: sidePad, y: topMargin, width: cardWidth, height: usableViewportHeight)
            if scrollView.superview !== self {
                if let chromeAnchor {
                    addSubview(scrollView, positioned: .below, relativeTo: chromeAnchor)
                } else {
                    addSubview(scrollView)
                }
            } else if let chromeAnchor,
                      let scrollIdx = subviews.firstIndex(of: scrollView),
                      let anchorIdx = subviews.firstIndex(of: chromeAnchor),
                      scrollIdx > anchorIdx
            {
                addSubview(scrollView, positioned: .below, relativeTo: chromeAnchor)
            }

            let docView = (scrollView.documentView as? FlippedFlowCardStackView) ?? {
                let created = FlippedFlowCardStackView(frame: .zero)
                scrollView.documentView = created
                return created
            }()

            var y: CGFloat = 0
            var cached: [(seq: UInt64, baseAnchorY: CGFloat, height: CGFloat)] = []
            cached.reserveCapacity(measured.count)
            for item in measured {
                let cardHeight = max(FlowCardOverlayView.estimatedHeaderHeight, item.cappedHeight)
                let needsInnerScroll = !item.collapsed
                    && !item.card.nodes.isEmpty
                    && item.unscrolledHeight > cardHeight + 0.5
                if needsInnerScroll {
                    let bodyCap = max(24, cardHeight - FlowCardOverlayView.estimatedHeaderHeight)
                    item.host.rootView = FlowCardOverlayView(
                        card: item.card,
                        collapsed: item.collapsed,
                        chrome: chrome,
                        cardWidth: cardWidth,
                        useScrollView: true,
                        bodyMaxHeight: bodyCap,
                        onToggleCollapse: item.toggleCollapse,
                        onDismiss: item.dismissCard
                    )
                    item.host.canScrollVertically = true
                } else {
                    item.host.canScrollVertically = false
                }
                if item.host.superview !== docView {
                    item.host.removeFromSuperview()
                    docView.addSubview(item.host)
                }
                item.host.frame = NSRect(x: 0, y: y.rounded(), width: cardWidth, height: cardHeight)
                flowCardBaseYPositions[item.card.seq] = y.rounded()
                cached.append((seq: item.card.seq, baseAnchorY: item.baseAnchorY, height: cardHeight))
                y += cardHeight + cardGap
            }
            let docHeight = max(usableViewportHeight, y - cardGap)
            docView.frame = NSRect(x: 0, y: 0, width: cardWidth, height: docHeight)
            flowCardCachedLayout = cached
            return
        }

        // Normal mode: unmount any overflow scroll stack and float cards directly over `self`.
        flowCardStackScrollView?.removeFromSuperview()
        flowCardStackScrollView = nil

        let ys = Self.placeFlowCardStack(
            anchors: measured.map(\.anchorY),
            heights: measured.map(\.height),
            boundsHeight: bounds.height,
            topMargin: topMargin,
            bottomMargin: bottomMargin,
            cardGap: cardGap
        )
        var cached: [(seq: UInt64, baseAnchorY: CGFloat, height: CGFloat)] = []
        cached.reserveCapacity(measured.count)
        for i in measured.indices {
            let item = measured[i]
            if item.host.superview !== self {
                item.host.removeFromSuperview()
                if let chromeAnchor {
                    addSubview(item.host, positioned: .below, relativeTo: chromeAnchor)
                } else {
                    addSubview(item.host)
                }
            } else if let chromeAnchor,
                      let hostIdx = subviews.firstIndex(of: item.host),
                      let anchorIdx = subviews.firstIndex(of: chromeAnchor),
                      hostIdx > anchorIdx
            {
                addSubview(item.host, positioned: .below, relativeTo: chromeAnchor)
            }
            let needsScroll = !item.collapsed
                && !item.card.nodes.isEmpty
                && item.unscrolledHeight > item.height + 0.5
            if needsScroll {
                let bodyCap = max(24, item.height - FlowCardOverlayView.estimatedHeaderHeight)
                item.host.rootView = FlowCardOverlayView(
                    card: item.card,
                    collapsed: item.collapsed,
                    chrome: chrome,
                    cardWidth: cardWidth,
                    useScrollView: true,
                    bodyMaxHeight: bodyCap,
                    onToggleCollapse: item.toggleCollapse,
                    onDismiss: item.dismissCard
                )
                item.host.canScrollVertically = true
            } else {
                item.host.canScrollVertically = false
            }
            let clampedY = ys[i].rounded()
            item.host.frame = NSRect(x: sidePad, y: clampedY, width: cardWidth, height: item.height)
            flowCardBaseYPositions[item.card.seq] = clampedY - anchorOffsetPoints
            cached.append((seq: item.card.seq, baseAnchorY: item.baseAnchorY, height: item.height))
        }
        flowCardCachedLayout = cached
    }
}
