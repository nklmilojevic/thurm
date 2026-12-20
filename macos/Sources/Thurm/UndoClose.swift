import Foundation

/// Snapshot of how a single pane sat inside its tab before being closed undoably.
struct UndoPanePlacement: Equatable, Sendable {
    let pane: PaneKey
    let wasFloating: Bool
    let floatingCard: FloatingPane?
    let siblingAnchor: PaneKey?
    let splitDirection: SplitDirName?
    let splitShare: Double?
    let preCloseRoot: LayoutNode?
    let preCloseZoomed: PaneKey?

    @MainActor
    static func capture(pane: PaneKey, in content: TabContentView) -> UndoPanePlacement {
        if let card = content.floating.first(where: { $0.target.paneKey == pane }),
           let saved = card.savedPane {
            return UndoPanePlacement(
                pane: pane,
                wasFloating: true,
                floatingCard: saved,
                siblingAnchor: nil,
                splitDirection: nil,
                splitShare: nil,
                preCloseRoot: nil,
                preCloseZoomed: content.zoomedPane
            )
        }
        let rootLayout = content.root.layoutNode
        let sibling = rootLayout.siblingPlacement(of: pane)
        return UndoPanePlacement(
            pane: pane,
            wasFloating: false,
            floatingCard: nil,
            siblingAnchor: sibling?.anchor,
            splitDirection: sibling?.direction,
            splitShare: sibling?.share,
            preCloseRoot: rootLayout,
            preCloseZoomed: content.zoomedPane
        )
    }
}

/// Snapshot of a whole closed tab (layout, metadata, workspace, and tab position).
struct UndoTabSnapshot: Equatable, Sendable {
    let layout: TabLayout
    let workspaceID: UInt64
    let workspaceName: String?
    let tabIndex: Int
}

enum UndoCloseLandingKind: Equatable, Sendable {
    case pane(tabDragID: UInt64, workspaceID: UInt64, workspaceName: String?, placement: UndoPanePlacement)
    case tab(UndoTabSnapshot)
}

struct UndoCloseLanding: Equatable, Sendable {
    let id: UUID
    let host: HostId
    let paneKeys: [PaneKey]
    let expiresAt: Date
    let kind: UndoCloseLandingKind

    init(
        id: UUID = UUID(),
        host: HostId,
        paneKeys: [PaneKey],
        expiresAt: Date,
        kind: UndoCloseLandingKind
    ) {
        self.id = id
        self.host = host
        self.paneKeys = paneKeys
        self.expiresAt = expiresAt
        self.kind = kind
    }
}

/// Bounded LIFO stack of UI close context matching daemon-side `UndoQuarantine` entries.
final class UndoCloseManager {
    static let maxEntries = 32
    static let maxGroupPanes = 32
    static let defaultTTL: TimeInterval = 120
    static let maxTTL: TimeInterval = 600

    private(set) var entries: [UndoCloseLanding] = []

    /// Whether closing `panes` should use daemon-side undo quarantine.
    static func isEligibleGroup(
        _ panes: [PaneKey],
        isQuick: Bool,
        isTerminating: Bool,
        isForceClose: Bool,
        isConnected: (HostId) -> Bool,
        supportsUndoClose: (HostId) -> Bool
    ) -> Bool {
        guard !isQuick, !isTerminating, !isForceClose else { return false }
        guard !panes.isEmpty, panes.count <= maxGroupPanes else { return false }
        guard Set(panes).count == panes.count else { return false }
        let hosts = Set(panes.map(\.host))
        guard hosts.count == 1, let host = hosts.first else { return false }
        return isConnected(host) && supportsUndoClose(host)
    }

    func pruneExpired(now: Date = Date()) {
        entries.removeAll { $0.expiresAt <= now }
    }

    func push(_ landing: UndoCloseLanding, now: Date = Date()) {
        pruneExpired(now: now)
        guard landing.expiresAt > now, !landing.paneKeys.isEmpty else { return }
        entries.append(landing)
        if entries.count > Self.maxEntries {
            entries.removeFirst(entries.count - Self.maxEntries)
        }
    }

    @discardableResult
    func recordPaneClose(
        host: HostId,
        tabDragID: UInt64,
        workspaceID: UInt64,
        workspaceName: String?,
        placement: UndoPanePlacement,
        ttl: TimeInterval = UndoCloseManager.defaultTTL,
        now: Date = Date()
    ) -> UUID? {
        let clamped = min(max(0, ttl), Self.maxTTL)
        guard clamped > 0 else { return nil }
        let id = UUID()
        push(
            UndoCloseLanding(
                id: id,
                host: host,
                paneKeys: [placement.pane],
                expiresAt: now.addingTimeInterval(clamped),
                kind: .pane(
                    tabDragID: tabDragID,
                    workspaceID: workspaceID,
                    workspaceName: workspaceName,
                    placement: placement
                )
            ),
            now: now
        )
        return id
    }

    @discardableResult
    func recordTabClose(
        host: HostId,
        snapshot: UndoTabSnapshot,
        ttl: TimeInterval = UndoCloseManager.defaultTTL,
        now: Date = Date()
    ) -> UUID? {
        let clamped = min(max(0, ttl), Self.maxTTL)
        guard clamped > 0, !snapshot.layout.panes.isEmpty else { return nil }
        let id = UUID()
        push(
            UndoCloseLanding(
                id: id,
                host: host,
                paneKeys: snapshot.layout.panes,
                expiresAt: now.addingTimeInterval(clamped),
                kind: .tab(snapshot)
            ),
            now: now
        )
        return id
    }

    func remove(id: UUID) {
        entries.removeAll { $0.id == id }
    }

    func hasValidEntries(now: Date = Date()) -> Bool {
        pruneExpired(now: now)
        return !entries.isEmpty
    }

    func preferredUndoHost(fallback: HostId, now: Date = Date()) -> HostId {
        pruneExpired(now: now)
        return entries.last?.host ?? fallback
    }

    /// Pops and returns the newest landing on `host` matching any pane in `restored`, discarding
    /// any newer landings on `host` whose panes already exited or expired on the daemon.
    func consumeMatchingLanding(
        for restored: [PaneKey],
        host: HostId,
        now: Date = Date()
    ) -> UndoCloseLanding? {
        pruneExpired(now: now)
        let restoredSet = Set(restored)
        guard !restoredSet.isEmpty,
              let idx = entries.lastIndex(where: {
                  $0.host == host && !Set($0.paneKeys).isDisjoint(with: restoredSet)
              })
        else { return nil }
        let matched = entries[idx]
        var i = entries.count - 1
        while i >= idx {
            if entries[i].host == host {
                entries.remove(at: i)
            }
            if i == 0 { break }
            i -= 1
        }
        return matched
    }

    func removeAll(host: HostId) {
        entries.removeAll { $0.host == host }
    }

    func removeAll() {
        entries.removeAll()
    }
}

extension LayoutNode {
    /// Returns the immediate sibling pane, direction of `pane` relative to that sibling, and
    /// `pane`'s area share when `pane` is a leaf inside this split tree.
    func siblingPlacement(of pane: PaneKey) -> (anchor: PaneKey, direction: SplitDirName, share: Double)? {
        guard case .split(let dir, let ratio, let first, let second) = self else { return nil }
        let isHorizontal = dir == .right || dir == .left
        let leftOrTop: SplitDirName = isHorizontal ? .left : .up
        let rightOrBottom: SplitDirName = isHorizontal ? .right : .down

        // Normalize `left`/`up` vs `right`/`down` so `firstNode` is left/top and `firstShare` is its share.
        let (firstNode, secondNode, firstShare) = (dir == .left || dir == .up)
            ? (second, first, 1.0 - ratio)
            : (first, second, ratio)

        if case .pane(let id) = firstNode, id == pane, let anchor = secondNode.panes.first {
            return (anchor, leftOrTop, firstShare)
        }
        if case .pane(let id) = secondNode, id == pane, let anchor = firstNode.panes.first {
            return (anchor, rightOrBottom, 1.0 - firstShare)
        }
        return firstNode.siblingPlacement(of: pane) ?? secondNode.siblingPlacement(of: pane)
    }

    /// Builds a left-to-right split layout from one or more pane keys.
    static func chain(panes: [PaneKey]) -> LayoutNode? {
        guard let first = panes.first else { return nil }
        var node: LayoutNode = .pane(first)
        for pane in panes.dropFirst() {
            node = .split(dir: .right, ratio: 0.5, first: node, second: .pane(pane))
        }
        return node
    }
}

enum UndoCloseRestorer {
    /// Builds a `TabLayout` for `restoredInfos`, preserving `snapshot`'s split tree, floating
    /// cards, focus/zoom, and tab flags when available (filtering out any pane that did not
    /// survive quarantine).
    static func tabLayout(from snapshot: UndoTabSnapshot?, restoredInfos: [PaneInfo]) -> TabLayout? {
        let keys = restoredInfos.map(\.key)
        guard let primary = keys.first else { return nil }
        let restoredSet = Set(keys)

        guard let snapshot else {
            guard let root = LayoutNode.chain(panes: keys) else { return nil }
            return TabLayout(title: nil, root: root, focused: primary.id, zoomed: nil)
        }

        let original = snapshot.layout
        var survivingFloating = (original.floating ?? []).filter { restoredSet.contains($0.pane) }
        var root = original.root.retaining(retainingPluginBlocks: { _ in false }) { restoredSet.contains($0) }

        if root == nil, !survivingFloating.isEmpty {
            let promoted = survivingFloating.removeFirst()
            root = .pane(promoted.pane)
        }

        let accounted = Set((root?.panes ?? []) + survivingFloating.map(\.pane))
        let extras = keys.filter { !accounted.contains($0) }
        for extra in extras {
            if let current = root {
                root = .split(dir: .right, ratio: 0.5, first: current, second: .pane(extra))
            } else {
                root = .pane(extra)
            }
        }

        guard let finalRoot = root ?? LayoutNode.chain(panes: keys) else { return nil }
        let allPanes = finalRoot.panes + survivingFloating.map(\.pane)
        let focusedID = restoredSet.contains(original.focusedKey)
            ? original.focusedKey.id
            : (allPanes.first?.id ?? primary.id)
        let zoomedID = original.zoomedKey.flatMap { finalRoot.panes.contains($0) ? $0.id : nil }

        let noFloating = survivingFloating.isEmpty && (original.floatingBrowsers?.isEmpty ?? true)
        return TabLayout(
            title: original.title,
            root: finalRoot,
            focused: focusedID,
            zoomed: zoomedID,
            handoff: original.handoff,
            wall: original.wall,
            floating: survivingFloating.isEmpty ? nil : survivingFloating,
            floatingBrowsers: original.floatingBrowsers,
            floatingHidden: noFloating ? nil : original.floatingHidden,
            focusedBrowser: original.focusedBrowser,
            zoomedBrowser: original.zoomedBrowser,
            pinned: original.pinned,
            muted: original.muted,
            unread: original.unread
        )
    }
}
