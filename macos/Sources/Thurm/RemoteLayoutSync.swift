import AppKit

/// Per-remote-host layout synchronization state (`GetLayoutVersioned` / `SetLayoutIfMatch` /
/// `Event::LayoutChanged`).
struct RemoteLayoutSyncState {
    /// True once the current connection epoch has completed its initial layout fetch.
    /// Outbound remote `SetLayout` / `SetLayoutIfMatch` writes stay gated until this is true
    /// so we never overwrite an unread remote layout.
    var synced = false
    var revision: UInt64 = 0
    /// Last layout fetched from or accepted by the remote daemon (in the remote daemon's own
    /// namespace, where its local panes have `host == localHost`), used to preserve remote-owned
    /// fields (`frame`, `fullscreen`, `quick`, and the remote's own third-party remotes).
    var baseLayout: Layout?
    /// Last serialized layout reconciled from or sent to the remote daemon (in its own namespace)
    /// to suppress echo and no-op writes.
    var lastLayoutJSON: String?
    var saveInFlight = false
    var pendingSave = false
    var fetchInFlight = false
    var pendingExternalSync = false
}

/// One workspace extracted from a remote daemon's `Layout`, scoped to `host` with all pane keys
/// rewritten from the remote's `localHost` into `PaneKey(host, id)`.
struct ImportedRemoteWorkspace: Equatable, Sendable {
    var remoteID: UInt64
    var name: String?
    var lastActive: Date
    var tabs: [TabLayout]
    var selectedTab: Int
    var isShownOnRemote: Bool
}

/// Pure layout host-scoping and merge transforms for remote-host layout synchronization.
enum RemoteLayoutTransform {
    /// Keeps only leaves whose host equals `expectedHost`, rewriting them to `targetHost` and
    /// collapsing splits that lose a branch.
    static func rewriteNode(
        _ node: LayoutNode,
        onlyHost expectedHost: HostId,
        to targetHost: HostId
    ) -> LayoutNode? {
        switch node {
        case .pane(let key):
            guard key.host == expectedHost else { return nil }
            return .pane(PaneKey(targetHost, key.id))
        case .browser(let spec):
            guard spec.effectiveHost == expectedHost else { return nil }
            var next = spec
            next.host = targetHost == localHost ? nil : targetHost
            return .browser(next)
        case .pluginBlock(let spec):
            guard spec.effectiveHost == expectedHost else { return nil }
            var next = spec
            next.host = targetHost == localHost ? nil : targetHost
            return .pluginBlock(next)
        case .split(let dir, let ratio, let first, let second):
            let a = rewriteNode(first, onlyHost: expectedHost, to: targetHost)
            let b = rewriteNode(second, onlyHost: expectedHost, to: targetHost)
            if let a, let b {
                return .split(dir: dir, ratio: ratio, first: a, second: b)
            }
            return a ?? b
        }
    }

    /// Rewrites `tab` to keep only surfaces on `expectedHost`, retargeting them to `targetHost`.
    /// Returns nil when no surfaces on `expectedHost` survive.
    static func rewriteTab(
        _ tab: TabLayout,
        onlyHost expectedHost: HostId,
        to targetHost: HostId,
        stripHandoff: Bool
    ) -> TabLayout? {
        var floating: [FloatingPane] = (tab.floating ?? []).compactMap { card in
            guard card.pane.host == expectedHost else { return nil }
            var next = card
            next.pane = PaneKey(targetHost, card.pane.id)
            return next
        }
        var floatingBrowsers: [FloatingBrowser] = (tab.floatingBrowsers ?? []).compactMap { card in
            guard card.spec.effectiveHost == expectedHost else { return nil }
            var next = card
            next.host = targetHost == localHost ? nil : targetHost
            return next
        }
        var floatingPluginBlocks: [FloatingPluginBlock] = (tab.floatingPluginBlocks ?? []).compactMap { card in
            guard card.effectiveHost == expectedHost else { return nil }
            var next = card
            next.host = targetHost == localHost ? nil : targetHost
            return next
        }
        guard let root = rewriteNode(tab.root, onlyHost: expectedHost, to: targetHost)
            ?? floating.popLast().map({ .pane($0.pane) })
            ?? floatingBrowsers.popLast().map({ .browser($0.spec) })
            ?? floatingPluginBlocks.popLast().map({ .pluginBlock($0.spec) })
        else { return nil }

        let tiledIDs = root.panes.map(\.id)
        var focused = tab.focused
        if !tiledIDs.contains(focused), !floating.contains(where: { $0.pane.id == focused }) {
            focused = tiledIDs.first ?? floating.first?.pane.id ?? 0
        }
        let zoomed = tab.zoomed.flatMap { tiledIDs.contains($0) ? $0 : nil }
        let tiledBrowserIDs = Set(root.browserIDs)
        let allBrowserIDs = tiledBrowserIDs.union(floatingBrowsers.map(\.id))
        let focusedBrowser = tab.focusedBrowser.flatMap { allBrowserIDs.contains($0) ? $0 : nil }
        let zoomedBrowser = tab.zoomedBrowser.flatMap { tiledBrowserIDs.contains($0) ? $0 : nil }
        let rewrittenBlockHost: HostId? = targetHost == localHost ? nil : targetHost
        let resolveBlock: (String, HostId?, [PluginBlockSpec]) -> PluginBlockSpec? = { id, host, specs in
            if let host {
                let target = PluginBlockKey(host: host, id: id)
                return specs.first(where: { $0.key == target })
            }
            // Nil host denotes a local block; never export it to a same-ID remote block.
            return specs.first(where: { $0.id == id && $0.effectiveHost == localHost })
        }
        let resolvedFocusedBlock: PluginBlockSpec? = tab.focusedPluginBlock.flatMap { fpb in
            resolveBlock(fpb, tab.focusedPluginBlockHost, tab.allPluginBlocks)
        }
        let resolvedZoomedBlock: PluginBlockSpec? = tab.zoomedPluginBlock.flatMap { zpb in
            resolveBlock(zpb, tab.zoomedPluginBlockHost, tab.root.pluginBlocks)
        }
        let tiledBlockKeys = Set(root.pluginBlocks.map(\.key))
        let allBlockKeys = tiledBlockKeys.union(floatingPluginBlocks.map(\.key))
        let carriedFocus: PluginBlockKey? = resolvedFocusedBlock.flatMap { spec in
            guard spec.effectiveHost == expectedHost else { return nil }
            let rewritten = PluginBlockKey(host: rewrittenBlockHost, id: spec.id)
            return allBlockKeys.contains(rewritten) ? rewritten : nil
        }
        let carriedZoom: PluginBlockKey? = resolvedZoomedBlock.flatMap { spec in
            guard spec.effectiveHost == expectedHost else { return nil }
            let rewritten = PluginBlockKey(host: rewrittenBlockHost, id: spec.id)
            return tiledBlockKeys.contains(rewritten) ? rewritten : nil
        }
        let focusedPluginBlock = carriedFocus?.id
        let focusedPluginBlockHost = carriedFocus?.host
        let zoomedPluginBlock = carriedZoom?.id
        let zoomedPluginBlockHost = carriedZoom?.host
        let wall: [WallOrigin]? = tab.wall.map { origins in
            origins.compactMap { origin in
                rewriteTab(origin.tab, onlyHost: expectedHost, to: targetHost, stripHandoff: stripHandoff).map {
                    WallOrigin(index: origin.index, after: origin.after, tab: $0)
                }
            }
        }
        let floatingOrder: [FloatingSurfaceRef]? = tab.floatingOrder?.compactMap { ref in
            switch ref {
            case .pane(let pk):
                guard pk.host == expectedHost else { return nil }
                return .pane(PaneKey(targetHost, pk.id))
            case .browser(let id):
                return .browser(id)
            case .pluginBlock(let bk):
                guard bk.effectiveHost == expectedHost else { return nil }
                return .pluginBlock(PluginBlockKey(host: rewrittenBlockHost, id: bk.id))
            }
        }
        let noFloating = floating.isEmpty && floatingBrowsers.isEmpty && floatingPluginBlocks.isEmpty
        return TabLayout(
            title: tab.title,
            root: root,
            focused: focused,
            zoomed: zoomed,
            handoff: stripHandoff ? nil : tab.handoff,
            wall: wall?.isEmpty == true ? nil : wall,
            floating: floating.isEmpty ? nil : floating,
            floatingBrowsers: floatingBrowsers.isEmpty ? nil : floatingBrowsers,
            floatingPluginBlocks: floatingPluginBlocks.isEmpty ? nil : floatingPluginBlocks,
            floatingOrder: floatingOrder?.isEmpty == true ? nil : floatingOrder,
            floatingHidden: noFloating ? nil : tab.floatingHidden,
            focusedBrowser: focusedBrowser,
            zoomedBrowser: zoomedBrowser,
            focusedPluginBlock: focusedPluginBlock,
            focusedPluginBlockHost: focusedPluginBlockHost,
            zoomedPluginBlock: zoomedPluginBlock,
            zoomedPluginBlockHost: zoomedPluginBlockHost,
            pinned: tab.pinned,
            muted: tab.muted,
            unread: tab.unread
        )
    }

    /// Extracts `host`'s own workspaces and tabs from `incoming` (ignoring any third-party remotes
    /// configured on `host`), rewriting pane keys to `host` and deduplicating panes across tabs.
    static func importWorkspaces(
        from incoming: Layout,
        host: HostId,
        livePanes: Set<PaneKey>? = nil
    ) -> [ImportedRemoteWorkspace] {
        var seenPanes = Set<PaneKey>()

        func filterTabs(_ rawTabs: [TabLayout]) -> [TabLayout] {
            var out: [TabLayout] = []
            for raw in rawTabs {
                guard var rewritten = rewriteTab(raw, onlyHost: localHost, to: host, stripHandoff: true) else {
                    continue
                }
                if let livePanes {
                    guard let live = retainTabs([rewritten], { livePanes.contains($0) }).first else { continue }
                    rewritten = live
                }
                guard let unique = retainTabs([rewritten], { !seenPanes.contains($0) }).first else { continue }
                seenPanes.formUnion(unique.panes)
                out.append(unique)
            }
            return out
        }

        let localMetaByID: [UInt64: WorkspaceLayout] = Dictionary(
            incoming.workspaces.filter { $0.host == nil }.map { ($0.id, $0) },
            uniquingKeysWith: { first, _ in first }
        )

        var imported: [ImportedRemoteWorkspace] = []
        var handledRemoteIDs = Set<UInt64>()

        // 1. Prefer windows first (shown workspaces on the remote host).
        for window in incoming.windows {
            let tabs = filterTabs(window.tabs)
            guard !tabs.isEmpty else { continue }
            let meta = window.workspace != 0 ? localMetaByID[window.workspace] : nil
            let sel = min(max(0, window.selectedTab), tabs.count - 1)
            let name = meta.flatMap { $0.name.isEmpty ? nil : $0.name }
            let lastActive = meta.map { Date(timeIntervalSince1970: TimeInterval($0.lastActive)) } ?? Date()
            imported.append(ImportedRemoteWorkspace(
                remoteID: window.workspace,
                name: name,
                lastActive: lastActive,
                tabs: tabs,
                selectedTab: sel,
                isShownOnRemote: true
            ))
            if window.workspace != 0 {
                handledRemoteIDs.insert(window.workspace)
            }
        }

        // 2. Include hidden local workspaces on the remote host.
        for ws in incoming.workspaces where ws.host == nil && !handledRemoteIDs.contains(ws.id) {
            let tabs = filterTabs(ws.tabs)
            guard !tabs.isEmpty else { continue }
            let sel = min(max(0, ws.selectedTab), tabs.count - 1)
            imported.append(ImportedRemoteWorkspace(
                remoteID: ws.id,
                name: ws.name.isEmpty ? nil : ws.name,
                lastActive: Date(timeIntervalSince1970: TimeInterval(ws.lastActive)),
                tabs: tabs,
                selectedTab: sel,
                isShownOnRemote: false
            ))
            handledRemoteIDs.insert(ws.id)
        }

        return imported
    }

    struct ExportWorkspaceSnapshot {
        var remoteID: UInt64
        var name: String
        var lastActive: Date
        var tabs: [TabLayout]
        var selectedTab: Int
    }

    /// Builds a `Layout` in `host`'s own daemon namespace from this Mac's remote workspaces for
    /// `host`, preserving `base`'s window frames/fullscreen state, `quick` terminal, and `host`'s
    /// own third-party remote workspaces.
    static func exportLayout(
        host: HostId,
        snapshots: [ExportWorkspaceSnapshot],
        base: Layout?
    ) -> Layout? {
        var rewrittenSnapshots: [ExportWorkspaceSnapshot] = []
        for snap in snapshots {
            let tabs = snap.tabs.compactMap {
                rewriteTab($0, onlyHost: host, to: localHost, stripHandoff: true)
            }
            guard !tabs.isEmpty else { continue }
            let sel = min(max(0, snap.selectedTab), tabs.count - 1)
            rewrittenSnapshots.append(ExportWorkspaceSnapshot(
                remoteID: snap.remoteID,
                name: snap.name,
                lastActive: snap.lastActive,
                tabs: tabs,
                selectedTab: sel
            ))
        }
        guard !rewrittenSnapshots.isEmpty || base != nil else { return nil }

        let otherRemoteWorkspaces = (base?.workspaces ?? []).filter { $0.host != nil }
        let otherRemoteIDs = Set(otherRemoteWorkspaces.map(\.id))
        let baseLocalMeta: [UInt64: WorkspaceLayout] = Dictionary(
            (base?.workspaces ?? []).filter { $0.host == nil }.map { ($0.id, $0) },
            uniquingKeysWith: { first, _ in first }
        )
        let snapshotByID: [UInt64: ExportWorkspaceSnapshot] = Dictionary(
            rewrittenSnapshots.map { ($0.remoteID, $0) },
            uniquingKeysWith: { first, _ in first }
        )

        var outWindows: [WindowLayout] = []
        var shownInWindowIDs = Set<UInt64>()
        var droppedLocalWindowTemplate: WindowLayout?

        for bw in base?.windows ?? [] {
            let isThirdPartyRemoteWindow = (bw.workspace != 0 && otherRemoteIDs.contains(bw.workspace))
                || (!bw.tabs.isEmpty && bw.tabs.allSatisfy {
                    !$0.surfaces.isEmpty
                        && $0.panes.allSatisfy(\.isRemote)
                        && $0.allBrowsers.allSatisfy { $0.host != nil && $0.host != localHost }
                        && $0.allPluginBlocks.allSatisfy { $0.host != nil && $0.host != localHost }
                })
            if isThirdPartyRemoteWindow {
                outWindows.append(bw)
                continue
            }
            if let snap = snapshotByID[bw.workspace], !shownInWindowIDs.contains(snap.remoteID) {
                outWindows.append(WindowLayout(
                    frame: bw.frame,
                    tabs: snap.tabs,
                    selectedTab: snap.selectedTab,
                    fullscreen: bw.fullscreen,
                    workspace: snap.remoteID
                ))
                shownInWindowIDs.insert(snap.remoteID)
            } else if bw.workspace == 0, rewrittenSnapshots.count == 1,
                      let sole = rewrittenSnapshots.first,
                      !shownInWindowIDs.contains(sole.remoteID) {
                outWindows.append(WindowLayout(
                    frame: bw.frame,
                    tabs: sole.tabs,
                    selectedTab: sole.selectedTab,
                    fullscreen: bw.fullscreen,
                    workspace: sole.remoteID
                ))
                shownInWindowIDs.insert(sole.remoteID)
            } else if droppedLocalWindowTemplate == nil {
                droppedLocalWindowTemplate = bw
            }
        }

        // If the remote host had a local window whose workspace was closed, promote a surviving
        // local workspace into that window slot (while headless/windowless hosts stay windowless).
        if let template = droppedLocalWindowTemplate,
           shownInWindowIDs.isEmpty,
           let next = rewrittenSnapshots.first(where: { !shownInWindowIDs.contains($0.remoteID) }) {
            outWindows.append(WindowLayout(
                frame: template.frame,
                tabs: next.tabs,
                selectedTab: next.selectedTab,
                fullscreen: template.fullscreen,
                workspace: next.remoteID
            ))
            shownInWindowIDs.insert(next.remoteID)
        }

        var outWorkspaces: [WorkspaceLayout] = []
        for snap in rewrittenSnapshots {
            if snap.remoteID == 0 && shownInWindowIDs.contains(0) {
                continue
            }
            let isShown = shownInWindowIDs.contains(snap.remoteID)
            // Preserve the remote daemon's `last_active` for existing workspaces so focusing a
            // window on this Mac does not dirty the remote layout JSON on every click.
            let lastActive = baseLocalMeta[snap.remoteID]?.lastActive
                ?? UInt64(max(0, snap.lastActive.timeIntervalSince1970))
            outWorkspaces.append(WorkspaceLayout(
                id: snap.remoteID,
                name: snap.name,
                lastActive: lastActive,
                tabs: isShown ? [] : snap.tabs,
                selectedTab: isShown ? 0 : snap.selectedTab,
                host: nil
            ))
        }
        outWorkspaces.append(contentsOf: otherRemoteWorkspaces)

        return Layout(windows: outWindows, workspaces: outWorkspaces, quick: base?.quick)
    }
}

extension SessionManager {
    private struct PendingRemotePanePlacement {
        let pane: PaneKey
        let anchor: PaneKey?
        let wasFloating: Bool
    }

    func resetRemoteLayoutState(for host: HostId) {
        remoteLayoutStates.removeValue(forKey: host)
        pendingCreatedRemotePanes.removeValue(forKey: host)
    }

    /// Parses a `GetLayoutVersioned` or `GetLayout` reply from a remote daemon. Returns `nil` on
    /// transport/decode failure; a remote daemon with no stored layout yields an empty `Layout`.
    func parseRemoteLayoutResponse(_ resp: Any?, versioned: Bool) -> (layout: Layout, rev: UInt64?)? {
        guard let v = JSON.variant(resp) else { return nil }
        if versioned {
            guard v.name == "LayoutVersioned", let d = v.payload as? [String: Any] else { return nil }
            let rev = jsonUInt64(d["rev"]) ?? 0
            if let currentJSON = jsonString(d["json"]) {
                guard let layout = Layout.from(json: currentJSON) else { return nil }
                return (layout, rev)
            }
            return (d["json"] == nil || d["json"] is NSNull) ? (Layout(windows: []), rev) : nil
        }
        guard v.name == "Layout" else { return nil }
        if let currentJSON = v.payload as? String {
            guard let layout = Layout.from(json: currentJSON) else { return nil }
            return (layout, nil)
        }
        return v.payload is NSNull ? (Layout(windows: []), nil) : nil
    }

    /// Triggered by `Event::LayoutChanged` from a remote daemon (`host != localHost`): fetches
    /// and reconciles that host's layout into this Mac's remote workspaces without echoing back.
    func handleExternalRemoteLayoutChanged(host: HostId) {
        guard host != localHost, !Core.shared.isDirectHost(host), sessionReady, Core.shared.isConnected(host) else { return }
        if remoteLayoutStates[host]?.saveInFlight == true || remoteLayoutStates[host]?.fetchInFlight == true {
            remoteLayoutStates[host, default: RemoteLayoutSyncState()].pendingExternalSync = true
            return
        }
        syncExternalRemoteLayout(host: host)
    }

    func syncExternalRemoteLayout(host: HostId) {
        guard host != localHost, !Core.shared.isDirectHost(host), sessionReady, Core.shared.isConnected(host) else { return }
        guard remoteLayoutStates[host]?.fetchInFlight != true else { return }
        remoteLayoutStates[host, default: RemoteLayoutSyncState()].fetchInFlight = true
        let epoch = Core.shared.connectionEpoch(for: host)
        let versioned = Core.shared.hasCapability(host, "layout-sync")
        let req = versioned ? "GetLayoutVersioned" : "GetLayout"
        Core.shared.requestAsync(object: req, host: host, timeout: 5) { [weak self] resp in
            guard let self else { return }
            self.remoteLayoutStates[host]?.fetchInFlight = false
            guard self.sessionReady, Core.shared.isConnected(host),
                  Core.shared.connectionEpoch(for: host) == epoch
            else {
                self.remoteLayoutStates[host]?.pendingExternalSync = false
                return
            }
            if let fetched = self.parseRemoteLayoutResponse(resp, versioned: versioned) {
                self.reconcileRemoteLayout(fetched.layout, revision: fetched.rev, host: host)
                self.refreshMissingRemotePaneInfos(for: host, epoch: epoch)
            }
            if self.remoteLayoutStates[host]?.pendingExternalSync == true,
               self.remoteLayoutStates[host]?.saveInFlight != true {
                self.remoteLayoutStates[host]?.pendingExternalSync = false
                self.syncExternalRemoteLayout(host: host)
            }
        }
    }

    /// Populates `panes[key]` asynchronously when a synced remote layout introduces a newly
    /// created pane whose `Event::PaneInfo` has not arrived yet.
    private func refreshMissingRemotePaneInfos(for host: HostId, epoch: Int) {
        let referenced = Set(
            liveTabs.flatMap { $0.content.paneIds }
                + workspaces.filter { $0.host == host }.flatMap { $0.hiddenTabs.flatMap(\.panes) }
        ).filter { $0.host == host }
        guard referenced.contains(where: { panes[$0] == nil }) else { return }
        Core.shared.requestAsync(object: "ListPanes", host: host, timeout: 5) { [weak self] resp in
            guard let self,
                  Core.shared.isConnected(host),
                  Core.shared.connectionEpoch(for: host) == epoch,
                  let v = JSON.variant(resp),
                  PaneInfo.listVariantNames.contains(v.name),
                  let list = v.payload as? [Any]
            else { return }
            let infos = list.compactMap { PaneInfo(json: $0, host: host) }
            for info in infos {
                if self.panes[info.key] == nil {
                    self.panes[info.key] = info
                }
                self.paneInfoUpdated(info)
            }
        }
    }

    /// Reconciles an external `Layout` fetched from remote daemon `host` into this Mac's remote
    /// workspaces (shown and hidden) without echoing `SetLayout` back to `host`.
    func reconcileRemoteLayout(
        _ incoming: Layout,
        revision: UInt64?,
        host: HostId,
        livePanes: Set<PaneKey>? = nil
    ) {
        guard host != localHost, !Core.shared.isDirectHost(host) else { return }
        var state = remoteLayoutStates[host] ?? RemoteLayoutSyncState()
        if let revision {
            if state.synced && revision <= state.revision { return }
            state.revision = revision
        }
        state.baseLayout = incoming
        state.synced = true
        remoteLayoutStates[host] = state

        let imported = RemoteLayoutTransform.importWorkspaces(from: incoming, host: host, livePanes: livePanes)
        let incomingPanes = Set(imported.flatMap { $0.tabs.flatMap(\.panes) })

        if var pending = pendingCreatedRemotePanes[host] {
            pending.subtract(incomingPanes)
            pendingCreatedRemotePanes[host] = pending.isEmpty ? nil : pending
        }

        guard !imported.isEmpty else {
            remoteLayoutStates[host]?.lastLayoutJSON = incoming.jsonString()
            return
        }

        // Preserve any freshly created remote panes on this Mac that haven't been saved to `host`
        // yet, plus local handoff IDs (which only live in this Mac's handoff registry).
        let pendingPlacements = snapshotPendingRemotePanes(for: host, excluding: incomingPanes)
        let preservedHandoffs = snapshotRemoteHandoffIDs(for: host)

        // Match each imported remote workspace to at most one existing remote workspace for `host`.
        let existing = workspaces.filter { $0.host == host }
        var existingPaneSets: [ObjectIdentifier: Set<PaneKey>] = [:]
        for ws in existing {
            if let c = controllerShowing(ws) {
                existingPaneSets[ObjectIdentifier(ws)] = Set(windowTabs(of: c).flatMap { $0.content.paneIds })
            } else {
                existingPaneSets[ObjectIdentifier(ws)] = Set(ws.hiddenTabs.flatMap(\.panes))
            }
        }

        var usedExisting = Set<ObjectIdentifier>()
        var matches: [Workspace?] = Array(repeating: nil, count: imported.count)

        // Pass 1: exact `remoteWorkspaceID` match.
        for (ii, imp) in imported.enumerated() where imp.remoteID != 0 {
            if let ws = existing.first(where: {
                !usedExisting.contains(ObjectIdentifier($0)) && $0.remoteWorkspaceID == imp.remoteID
            }) {
                usedExisting.insert(ObjectIdentifier(ws))
                matches[ii] = ws
            }
        }

        // Pass 2: largest pane overlap (tie-break: prefer shown workspace when `isShownOnRemote`).
        for (ii, imp) in imported.enumerated() where matches[ii] == nil {
            let impPanes = Set(imp.tabs.flatMap(\.panes))
            let best = existing
                .filter { !usedExisting.contains(ObjectIdentifier($0)) }
                .compactMap { ws -> (Workspace, Int, Bool)? in
                    let overlap = existingPaneSets[ObjectIdentifier(ws), default: []].intersection(impPanes).count
                    guard overlap > 0 else { return nil }
                    return (ws, overlap, isShown(ws) == imp.isShownOnRemote)
                }
                .max { a, b in
                    if a.1 != b.1 { return a.1 < b.1 }
                    if a.2 != b.2 { return !a.2 && b.2 }
                    return false
                }
            if let best {
                usedExisting.insert(ObjectIdentifier(best.0))
                matches[ii] = best.0
            }
        }

        // Pass 3: single-workspace fallback so we reuse an existing remote workspace cleanly.
        if imported.count == 1, matches[0] == nil {
            if let ws = existing.first(where: { !usedExisting.contains(ObjectIdentifier($0)) && isShown($0) })
                ?? existing.first(where: { !usedExisting.contains(ObjectIdentifier($0)) }) {
                usedExisting.insert(ObjectIdentifier(ws))
                matches[0] = ws
            }
        }

        let matchedTargetPanes: [ObjectIdentifier: Set<PaneKey>] = Dictionary(
            uniqueKeysWithValues: imported.enumerated().compactMap { ii, imp in
                matches[ii].map { (ObjectIdentifier($0), Set(imp.tabs.flatMap(\.panes))) }
            }
        )

        isReconcilingExternalLayout = true
        var resolvedWorkspaces: [Workspace] = []
        resolvedWorkspaces.reserveCapacity(imported.count)
        var retainedIDs = Set<UInt64>()

        do {
            defer { isReconcilingExternalLayout = false }
            TerminalView.withoutDaemonFocusReporting {
                // Pre-pass: detach panes leaving any live remote workspace (e.g. moved to another
                // workspace or closed) before creating/expanding tabs anywhere else.
                for ws in existing {
                    let targetPanes = matchedTargetPanes[ObjectIdentifier(ws)] ?? []
                    if let c = controllerShowing(ws) {
                        for tab in windowTabs(of: c) {
                            tab.content.detachRemovedPanes(keeping: targetPanes)
                        }
                    } else if ws.cachedTabs != nil {
                        ws.invalidateCachedTabs()
                    }
                }

                // Reconcile each imported remote workspace in place (or create a new hidden workspace).
                for (ii, imp) in imported.enumerated() {
                    let matchedExistingTabs = matches[ii].map { matched in
                        matched.cachedTabs?.map { $0.tabLayout() } ?? matched.hiddenTabs
                    } ?? []
                    let preservedTabs = Self.preservingLocalFlags(imp.tabs, from: matchedExistingTabs)
                    let tabsWithHandoff = preservedTabs.map { tab -> TabLayout in
                        var next = tab
                        if next.handoff == nil,
                           let handoff = tab.panes.compactMap({ preservedHandoffs[$0] }).first {
                            next.handoff = handoff
                        }
                        return next
                    }

                    let ws: Workspace
                    if let matched = matches[ii] {
                        ws = matched
                        if imp.remoteID != 0 { ws.remoteWorkspaceID = imp.remoteID }
                        if let name = imp.name, !name.isEmpty { ws.name = name }
                        if imp.lastActive > ws.lastActive { ws.lastActive = imp.lastActive }
                    } else {
                        let created = makeWorkspace(name: imp.name, host: host)
                        created.remoteWorkspaceID = imp.remoteID != 0 ? imp.remoteID : nil
                        created.lastActive = imp.lastActive
                        ws = created
                    }

                    resolvedWorkspaces.append(ws)
                    retainedIDs.insert(ws.id)

                    if let c = controllerShowing(ws) {
                        let synth = WindowLayout(
                            frame: nil,
                            tabs: tabsWithHandoff,
                            selectedTab: imp.selectedTab,
                            fullscreen: false,
                            workspace: ws.id
                        )
                        if c.usesSingleWindowTabs && group(of: c).count == 1 {
                            reconcileSidebarController(c, with: synth, preserveExistingHandoff: true)
                        } else {
                            reconcileNativeControllers(
                                regularControllers.filter { $0.workspaceID == ws.id },
                                with: synth,
                                preserveExistingHandoff: true
                            )
                        }
                    } else {
                        let clampedSel = min(max(0, imp.selectedTab), tabsWithHandoff.count - 1)
                        if ws.hiddenTabs != tabsWithHandoff || ws.hiddenSelectedTab != clampedSel {
                            ws.hiddenTabs = tabsWithHandoff
                            ws.hiddenSelectedTab = clampedSel
                        }
                        BrowserManager.shared.reconcileHiddenTabsFromLayout(tabsWithHandoff)
                    }
                }

                // If a live window was showing a remote workspace for `host` that disappeared on `host`,
                // retarget it onto a surviving workspace of `host` rather than leaving stale views up.
                for ws in existing where !retainedIDs.contains(ws.id) {
                    if let c = controllerShowing(ws) {
                        let preferred = imported.indices
                            .first(where: { imported[$0].isShownOnRemote && !isShown(resolvedWorkspaces[$0]) })
                            .map { resolvedWorkspaces[$0] }
                            ?? resolvedWorkspaces.first(where: { !isShown($0) })
                        if let next = preferred {
                            if c.usesSingleWindowTabs && group(of: c).count == 1 {
                                let targetTabs: [TabItem]
                                let targetSelected: Int
                                if let cached = next.takeCachedTabs() {
                                    targetTabs = cached.tabs
                                    targetSelected = cached.selected
                                } else {
                                    targetTabs = next.hiddenTabs.map { TabItem(layout: $0) }
                                    targetSelected = min(max(0, next.hiddenSelectedTab), max(0, targetTabs.count - 1))
                                    next.hiddenTabs = []
                                    next.hiddenSelectedTab = 0
                                }
                                if !targetTabs.isEmpty {
                                    let (oldTabs, _) = c.replaceTabs(
                                        targetTabs,
                                        selectedIndex: targetSelected,
                                        workspaceID: next.id
                                    )
                                    for tab in oldTabs {
                                        tab.content.detachAll()
                                        tab.isClosed = true
                                    }
                                    ws.invalidateCachedTabs()
                                    ws.hiddenTabs = []
                                }
                            } else {
                                switchWorkspace(in: c, to: next)
                                ws.invalidateCachedTabs()
                            }
                        }
                    }
                }

                // Remove unshown remote workspaces for `host` that are no longer present in `incoming`.
                workspaces.removeAll { ws in
                    ws.host == host && !isShown(ws) && !retainedIDs.contains(ws.id)
                }

                // Re-attach any freshly created local remote panes that raced with this incoming layout.
                for pending in pendingPlacements {
                    guard panes[pending.pane] != nil,
                          tab(for: pending.pane) == nil,
                          hiddenTabLocation(for: pending.pane) == nil
                    else { continue }
                    if let anchor = pending.anchor, let hostTab = tab(for: anchor) {
                        if pending.wasFloating {
                            hostTab.content.addNewFloating(pending.pane, takeFocus: false)
                        } else {
                            hostTab.content.split(target: anchor, newPane: pending.pane, direction: .right, takeFocus: false)
                        }
                    } else if let anchor = pending.anchor, let (ws, idx) = hiddenTabLocation(for: anchor) {
                        if pending.wasFloating {
                            openFloatingInHiddenTab(
                                in: ws,
                                at: idx,
                                pane: pending.pane,
                                place: nil,
                                takeFocus: false,
                                minimized: false
                            )
                        } else {
                            splitHiddenTab(
                                in: ws,
                                at: idx,
                                target: anchor,
                                newPane: pending.pane,
                                direction: .right,
                                takeFocus: false
                            )
                        }
                    } else {
                        adoptRemotePanes([pending.pane], host: host)
                    }
                }

                invalidateLiveTabIndex()
                refreshSidebars()
                for c in liveControllers { c.updateTitle() }
                BringToMiddleCoordinator.shared.refresh()
            }
        }

        let hasPreservedPending = pendingPlacements.contains { panes[$0.pane] != nil }
        if hasPreservedPending {
            remoteLayoutStates[host]?.lastLayoutJSON = nil
            scheduleLayoutSave()
        } else {
            let syncedJSON = buildRemoteLayout(for: host)?.jsonString()
            remoteLayoutStates[host]?.lastLayoutJSON = syncedJSON
        }
    }

    private func snapshotPendingRemotePanes(
        for host: HostId,
        excluding incomingPanes: Set<PaneKey>
    ) -> [PendingRemotePanePlacement] {
        guard let pending = pendingCreatedRemotePanes[host], !pending.isEmpty else { return [] }
        var out: [PendingRemotePanePlacement] = []
        for pane in pending.sorted(by: { $0.id < $1.id }) where !incomingPanes.contains(pane) {
            if let liveTab = tab(for: pane) {
                let anchor = liveTab.content.paneIds.first { $0 != pane && incomingPanes.contains($0) }
                out.append(PendingRemotePanePlacement(
                    pane: pane,
                    anchor: anchor,
                    wasFloating: liveTab.content.isFloating(pane)
                ))
            } else if let (ws, idx) = hiddenTabLocation(for: pane), ws.hiddenTabs.indices.contains(idx) {
                let hidden = ws.hiddenTabs[idx]
                let anchor = hidden.panes.first { $0 != pane && incomingPanes.contains($0) }
                let wasFloating = (hidden.floating ?? []).contains { $0.pane == pane }
                out.append(PendingRemotePanePlacement(pane: pane, anchor: anchor, wasFloating: wasFloating))
            }
        }
        return out
    }

    private func snapshotRemoteHandoffIDs(for host: HostId) -> [PaneKey: String] {
        var map: [PaneKey: String] = [:]
        for t in liveTabs where t.host == host {
            guard let id = t.handoffID else { continue }
            for pane in t.content.paneIds { map[pane] = id }
        }
        for ws in workspaces where ws.host == host && !isShown(ws) {
            for tab in ws.hiddenTabs {
                guard let id = tab.handoff else { continue }
                for pane in tab.panes { map[pane] = id }
            }
        }
        return map
    }

    /// Builds `host`'s current layout (in `host`'s own daemon namespace) from this Mac's remote
    /// workspaces, preserving remote-owned fields in `remoteLayoutStates[host]?.baseLayout`.
    func buildRemoteLayout(for host: HostId) -> Layout? {
        guard host != localHost else { return nil }
        let base = remoteLayoutStates[host]?.baseLayout
        let hostWorkspaces = workspaces.filter { $0.host == host }

        var usedRemoteIDs = Set<UInt64>()
        if let base {
            usedRemoteIDs.formUnion(base.workspaces.map(\.id))
            usedRemoteIDs.formUnion(base.windows.map(\.workspace).filter { $0 != 0 })
        }
        for ws in hostWorkspaces {
            if let rid = ws.remoteWorkspaceID, rid != 0 {
                usedRemoteIDs.insert(rid)
            }
        }

        func nextRemoteID() -> UInt64 {
            let candidate = (usedRemoteIDs.max() ?? 0) + 1
            usedRemoteIDs.insert(candidate)
            return candidate
        }

        let onlyBaseZeroWindow = base?.windows.count == 1
            && base?.windows.first?.workspace == 0
            && (base?.workspaces.filter { $0.host == nil }.isEmpty ?? true)

        var snapshots: [RemoteLayoutTransform.ExportWorkspaceSnapshot] = []
        for ws in hostWorkspaces {
            let tabs: [TabLayout]
            let selectedTab: Int
            if let c = controllerShowing(ws) {
                let live = windowTabs(of: c).filter { !$0.isClosed && !$0.content.isEmpty }
                guard !live.isEmpty else { continue }
                tabs = live.map { $0.tabLayout() }
                let selTab = c.selectedTab
                selectedTab = live.firstIndex { $0 === selTab } ?? 0
            } else {
                guard !ws.hiddenTabs.isEmpty else { continue }
                tabs = ws.hiddenTabs
                selectedTab = min(max(0, ws.hiddenSelectedTab), tabs.count - 1)
            }

            let rid: UInt64
            if let existing = ws.remoteWorkspaceID, existing != 0 {
                rid = existing
            } else if onlyBaseZeroWindow && hostWorkspaces.count == 1 {
                rid = 0
            } else {
                rid = nextRemoteID()
                ws.remoteWorkspaceID = rid
            }

            snapshots.append(RemoteLayoutTransform.ExportWorkspaceSnapshot(
                remoteID: rid,
                name: ws.name,
                lastActive: ws.lastActive,
                tabs: tabs,
                selectedTab: selectedTab
            ))
        }

        return RemoteLayoutTransform.exportLayout(host: host, snapshots: snapshots, base: base)
    }

    /// Saves dirty remote-host layouts back to their respective daemons.
    func saveRemoteLayoutsNow(force: Bool = false, blocking: Bool = false) {
        guard sessionReady, !isReconcilingExternalLayout else { return }
        let hosts: [HostId]
        if onRemoteLayoutSaveForTesting != nil {
            hosts = remoteLayoutStates.keys.filter { !Core.shared.isDirectHost($0) }.sorted()
        } else {
            hosts = Core.shared.connectedRemotes.filter { !Core.shared.isDirectHost($0) }.sorted()
        }
        for host in hosts {
            saveRemoteLayout(for: host, force: blocking ? false : force, blocking: blocking)
        }
    }

    func saveRemoteLayout(for host: HostId, force: Bool = false, blocking: Bool = false) {
        guard host != localHost, !Core.shared.isDirectHost(host), sessionReady, !isReconcilingExternalLayout else { return }
        guard var state = remoteLayoutStates[host], state.synced else { return }
        guard let layout = buildRemoteLayout(for: host), let json = layout.jsonString() else { return }
        if !force && json == state.lastLayoutJSON { return }

        if let hook = onRemoteLayoutSaveForTesting {
            state.lastLayoutJSON = json
            state.baseLayout = layout
            remoteLayoutStates[host] = state
            clearConfirmedPendingRemotePanes(for: host, in: layout)
            hook(host, json, blocking)
            return
        }

        guard Core.shared.isConnected(host) else { return }
        state.lastLayoutJSON = json
        if blocking {
            remoteLayoutStates[host] = state
            if Core.shared.hasCapability(host, "layout-sync") {
                Core.shared.request(
                    object: ["SetLayoutIfMatch": ["json": json, "expected_rev": state.revision]],
                    host: host,
                    timeout: 1
                )
            } else {
                Core.shared.send(object: ["SetLayout": ["json": json]], host: host)
            }
            return
        }

        guard Core.shared.hasCapability(host, "layout-sync") else {
            state.baseLayout = layout
            remoteLayoutStates[host] = state
            clearConfirmedPendingRemotePanes(for: host, in: layout)
            Core.shared.send(object: ["SetLayout": ["json": json]], host: host)
            return
        }

        if state.saveInFlight {
            state.pendingSave = true
            remoteLayoutStates[host] = state
            return
        }

        state.saveInFlight = true
        remoteLayoutStates[host] = state
        sendVersionedRemoteLayoutSave(host: host, json: json, layout: layout, expectedRev: state.revision)
    }

    private func sendVersionedRemoteLayoutSave(host: HostId, json: String, layout: Layout, expectedRev: UInt64) {
        let epoch = Core.shared.connectionEpoch(for: host)
        Core.shared.requestAsync(
            object: ["SetLayoutIfMatch": ["json": json, "expected_rev": expectedRev]],
            host: host,
            timeout: 5
        ) { [weak self] resp in
            guard let self else { return }
            self.remoteLayoutStates[host]?.saveInFlight = false
            guard self.sessionReady, Core.shared.isConnected(host),
                  Core.shared.connectionEpoch(for: host) == epoch
            else {
                self.remoteLayoutStates[host]?.lastLayoutJSON = nil
                self.remoteLayoutStates[host]?.pendingSave = false
                self.remoteLayoutStates[host]?.pendingExternalSync = false
                return
            }
            self.handleVersionedRemoteLayoutSaveResult(
                host: host,
                resp: resp,
                expectedRev: expectedRev,
                sentLayout: layout
            )
        }
    }

    func handleVersionedRemoteLayoutSaveResult(
        host: HostId,
        resp: Any?,
        expectedRev: UInt64,
        sentLayout: Layout
    ) {
        guard host != localHost, var state = remoteLayoutStates[host] else { return }
        if let v = JSON.variant(resp), v.name == "LayoutUpdate",
           let d = v.payload as? [String: Any] {
            let applied = jsonBool(d["applied"]) ?? false
            let rev = jsonUInt64(d["rev"]) ?? expectedRev
            if applied {
                state.revision = max(state.revision, rev)
                state.baseLayout = sentLayout
                let replaySave = state.pendingSave
                let replayExternal = state.pendingExternalSync
                state.pendingSave = false
                if !replaySave { state.pendingExternalSync = false }
                remoteLayoutStates[host] = state
                clearConfirmedPendingRemotePanes(for: host, in: sentLayout)
                if replaySave {
                    saveRemoteLayout(for: host, force: true)
                } else if replayExternal {
                    syncExternalRemoteLayout(host: host)
                }
            } else {
                state.pendingSave = false
                state.pendingExternalSync = false
                if let currentJSON = jsonString(d["json"]),
                   let layout = Layout.from(json: currentJSON) {
                    remoteLayoutStates[host] = state
                    reconcileRemoteLayout(layout, revision: rev, host: host)
                } else {
                    if rev > state.revision { state.revision = rev }
                    state.lastLayoutJSON = nil
                    remoteLayoutStates[host] = state
                    syncExternalRemoteLayout(host: host)
                }
            }
            return
        }

        // Failed, timed-out, or unrecognized SetLayoutIfMatch: clear lastLayoutJSON so later
        // non-forced saves retry, and immediately replay any coalesced pending save/sync.
        state.lastLayoutJSON = nil
        let retry = state.pendingSave
        let replayExternal = state.pendingExternalSync
        state.pendingSave = false
        if !retry { state.pendingExternalSync = false }
        remoteLayoutStates[host] = state
        if retry {
            saveRemoteLayout(for: host, force: true)
        } else if replayExternal {
            syncExternalRemoteLayout(host: host)
        }
    }

    private func clearConfirmedPendingRemotePanes(for host: HostId, in sentLayout: Layout) {
        guard var pending = pendingCreatedRemotePanes[host], !pending.isEmpty else { return }
        let confirmed = Set(sentLayout.panes.filter { !$0.isRemote }.map { PaneKey(host, $0.id) })
        pending.subtract(confirmed)
        pendingCreatedRemotePanes[host] = pending.isEmpty ? nil : pending
    }
}
