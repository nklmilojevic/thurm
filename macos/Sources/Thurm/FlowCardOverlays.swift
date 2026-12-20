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

extension TerminalView {
    private static let maxMountedFlowCardOverlays = 8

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
        guard !flowCardHostViews.isEmpty else { return }
        let anchorOffsetPoints = currentFlowCardAnchorOffsetPoints()
        if lastFlowCardsAnchorOffset == anchorOffsetPoints {
            return
        }
        lastFlowCardsAnchorOffset = anchorOffsetPoints
        for (seq, host) in flowCardHostViews {
            guard let baseY = flowCardBaseYPositions[seq] else { continue }
            var frame = host.frame
            let targetY = (baseY + anchorOffsetPoints).rounded()
            frame.origin.y = min(max(4, targetY), max(4, bounds.height - frame.height - 4))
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
        let cardGap: CGFloat = 4
        let topMargin: CGFloat = 4
        let bottomMargin: CGFloat = 4
        let usableViewportHeight = max(FlowCardOverlayView.estimatedHeaderHeight, bounds.height - topMargin - bottomMargin)

        struct MeasuredCard {
            let card: FlowCardInfo
            let collapsed: Bool
            let host: FlowCardHostingView
            let anchorY: CGFloat
            let unscrolledHeight: CGFloat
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
                if let chromeAnchor,
                   let hostIdx = subviews.firstIndex(of: host),
                   let anchorIdx = subviews.firstIndex(of: chromeAnchor),
                   hostIdx > anchorIdx
                {
                    addSubview(host, positioned: .below, relativeTo: chromeAnchor)
                }
            } else {
                let created = FlowCardHostingView(rootView: unscrollableView)
                created.translatesAutoresizingMaskIntoConstraints = true
                if let chromeAnchor {
                    addSubview(created, positioned: .below, relativeTo: chromeAnchor)
                } else {
                    addSubview(created)
                }
                flowCardHostViews[seq] = created
                host = created
            }

            let anchorY = (topPad + CGFloat(row) * cellHeight + anchorOffsetPoints).rounded()
            let unscrolledHeight = max(FlowCardOverlayView.estimatedHeaderHeight, host.fittingSize.height)
            let height = min(unscrolledHeight, maxCardHeight)
            measured.append(MeasuredCard(
                card: card,
                collapsed: collapsed,
                host: host,
                anchorY: anchorY,
                unscrolledHeight: unscrolledHeight,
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

        // Pass 1: place each card at or below its anchor without overlapping the previous card.
        var ys = Array(repeating: topMargin, count: measured.count)
        for i in measured.indices {
            let minY = i == 0 ? topMargin : (ys[i - 1] + measured[i - 1].height + cardGap)
            ys[i] = max(measured[i].anchorY, minY)
        }

        // Pass 2: if the bottom card spills past the bottom edge, shift cards upward (preserving
        // full body height for bottom-anchored cards instead of crushing them to header height).
        var maxBottom = bounds.height - bottomMargin
        for i in measured.indices.reversed() {
            let maxY = maxBottom - measured[i].height
            if ys[i] > maxY {
                ys[i] = maxY
            }
            maxBottom = ys[i] - cardGap
        }

        // Pass 3: clamp top edge forward so no header escapes above `topMargin` or overlaps.
        var cursorY = topMargin
        for i in measured.indices {
            if ys[i] < cursorY {
                ys[i] = cursorY
            }
            cursorY = ys[i] + measured[i].height + cardGap
        }

        lastFlowCardsAnchorOffset = anchorOffsetPoints
        for i in measured.indices {
            let item = measured[i]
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
        }
    }
}
