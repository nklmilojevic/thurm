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

// MARK: - SwiftUI Card View

@MainActor
struct FlowCardOverlayView: View {
    let card: FlowCardInfo
    let collapsed: Bool
    let chrome: ChromePalette
    let onToggleCollapse: () -> Void
    let onDismiss: () -> Void
    var onOpenURL: (URL) -> Void = { url in
        guard let scheme = url.scheme?.lowercased(), scheme == "http" || scheme == "https" else {
            return
        }
        NSWorkspace.shared.open(url)
    }

    private static let cardCornerRadius: CGFloat = 10
    private static let maxBodyHeight: CGFloat = 220

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            header
            if !collapsed && !card.nodes.isEmpty {
                Divider()
                    .overlay(Color(nsColor: chrome.stroke))
                ScrollView(.vertical) {
                    VStack(alignment: .leading, spacing: 8) {
                        let bounded = PluginWidgetIdentity.stableNodes(card.nodes)
                        ForEach(bounded) { entry in
                            WidgetNodeView(
                                node: entry.element,
                                depth: 1,
                                chrome: chrome,
                                maxNodes: PluginWidgetBounds.maxNodesPerPanel,
                                interaction: PluginWidgetInteraction(onOpenURL: onOpenURL)
                            )
                        }
                    }
                    .padding(.horizontal, 10)
                    .padding(.vertical, 8)
                    .frame(maxWidth: .infinity, alignment: .leading)
                }
                .frame(maxHeight: Self.maxBodyHeight)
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
    }

    private var header: some View {
        HStack(spacing: 6) {
            Button(action: onToggleCollapse) {
                HStack(spacing: 6) {
                    Image(systemName: collapsed ? "chevron.right" : "chevron.down")
                        .font(.system(size: 9.5, weight: .semibold))
                        .foregroundStyle(Color(nsColor: chrome.contentTertiary))
                        .frame(width: 10)
                    Image(systemName: PluginWidgetIcons.resolveSFSymbol(card.icon ?? "sparkles.rectangle.stack"))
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

    func clearFlowCardOverlays() {
        for view in flowCardHostViews.values {
            view.removeFromSuperview()
        }
        flowCardHostViews.removeAll()
    }

    func refreshFlowCards(force: Bool = false) {
        let altScreen = (renderer.snapshot.info.modes & TermMode.altScreen) != 0
        if isDetached || isOffline || altScreen || !renderer.snapshot.valid || isInCopyMode {
            let hadState = !flowCards.isEmpty || !flowCardHostViews.isEmpty || lastFlowCardsFetchKey != nil
            flowCards = []
            lastFlowCardsFetchKey = nil
            if hadState {
                clearFlowCardOverlays()
            }
            return
        }

        let gen = flowGenerationFetcherForTesting?(pane) ?? Core.shared.flowGeneration(pane)
        let nextKey = FlowCardRefreshKey(
            paneKey: pane,
            snapshotValid: renderer.snapshot.valid,
            flowGeneration: gen,
            displayOffset: renderer.snapshot.info.display_offset,
            altScreen: altScreen
        )
        if FlowCardRefreshKey.shouldFetch(lastKey: lastFlowCardsFetchKey, nextKey: nextKey, force: force) {
            let fetched = flowCardsFetcherForTesting?(pane) ?? Core.shared.flowCards(pane)
            flowCards = fetched
            lastFlowCardsFetchKey = nextKey
            flowCardOverlayState.prune(keeping: Set(fetched.map(\.seq)))
            layoutFlowCardOverlays()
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
        )
        let visibleSeqs = Set(visible.map(\.seq))
        for (seq, view) in flowCardHostViews where !visibleSeqs.contains(seq) {
            view.removeFromSuperview()
            flowCardHostViews.removeValue(forKey: seq)
        }
        guard !visible.isEmpty else { return }

        let metrics = Self.gridMetrics(scale: backingScale)
        let cellHeight = metrics?.cell.height ?? cellSizePoints.height
        let topPad = metrics?.padding.y ?? 0
        let sidePad: CGFloat = max(8, metrics?.padding.x ?? 8)
        let cardWidth = min(max(200, bounds.width - sidePad * 2), 680)
        let chrome = SessionManager.shared.config.chrome

        for card in visible {
            guard let row = card.viewportRow else { continue }
            let collapsed = flowCardOverlayState.collapsedSeqs.contains(card.seq)
            let seq = card.seq
            let rootView = FlowCardOverlayView(
                card: card,
                collapsed: collapsed,
                chrome: chrome,
                onToggleCollapse: { [weak self] in
                    guard let self else { return }
                    self.flowCardOverlayState.toggleCollapsed(seq)
                    self.layoutFlowCardOverlays()
                },
                onDismiss: { [weak self] in
                    guard let self else { return }
                    self.flowCardOverlayState.dismiss(seq)
                    self.layoutFlowCardOverlays()
                }
            )
            let host: NSHostingView<FlowCardOverlayView>
            if let existing = flowCardHostViews[seq] {
                existing.rootView = rootView
                host = existing
            } else {
                let created = NSHostingView(rootView: rootView)
                created.translatesAutoresizingMaskIntoConstraints = true
                addSubview(created)
                flowCardHostViews[seq] = created
                host = created
            }
            let targetY = (topPad + CGFloat(row) * cellHeight).rounded()
            let maxAvailHeight = max(32, bounds.height - targetY - 8)
            let fitting = host.fittingSize
            let cardHeight = min(max(28, fitting.height), maxAvailHeight)
            let clampedY = min(max(4, targetY), max(4, bounds.height - cardHeight - 4))
            host.frame = NSRect(x: sidePad, y: clampedY, width: cardWidth, height: cardHeight)
        }
    }
}
