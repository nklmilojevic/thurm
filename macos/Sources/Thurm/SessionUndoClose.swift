import AppKit

/// Injectable FFI/Core boundary for undoable closes and `UndoClose` restoration.
struct UndoCloseTransport: Sendable {
    var isConnected: @MainActor @Sendable (HostId) -> Bool
    var supportsUndoClose: @MainActor @Sendable (HostId) -> Bool
    var closePaneUndoable: @MainActor @Sendable (PaneKey, UInt32) -> Bool
    var closePanesUndoable: @MainActor @Sendable ([PaneKey], HostId, UInt32) -> Bool
    var undoClose: @MainActor @Sendable (HostId) -> [PaneInfo]?
    var sendClosePane: @MainActor @Sendable (PaneKey) -> Void
    var currentEventSeq: @MainActor @Sendable (HostId) -> UInt64

    static let live = UndoCloseTransport(
        isConnected: { Core.shared.isConnected($0) },
        supportsUndoClose: { Core.shared.supportsUndoClose(host: $0) },
        closePaneUndoable: { Core.shared.closePaneUndoable($0, undoableForSecs: $1) },
        closePanesUndoable: { Core.shared.closePanesUndoable($0, host: $1, undoableForSecs: $2) },
        undoClose: { Core.shared.undoClose(host: $0) },
        sendClosePane: { id in
            Core.shared.send(object: ["ClosePane": ["pane": id.number]], host: id.host)
            DiagnosticsCollector.shared.recordEvent(
                direction: .request,
                host: id.host,
                kind: "ClosePane",
                summary: "pane \(id.number)"
            )
        },
        currentEventSeq: { Core.shared.currentEventSequence(for: $0) }
    )
}

extension SessionManager {
    var canAttemptUndoClose: Bool {
        if undoCloseManager.hasValidEntries() { return true }
        let host = currentRegularController.flatMap { workspace($0.workspaceID)?.host ?? $0.host } ?? localHost
        return undoCloseTransport.isConnected(host) && undoCloseTransport.supportsUndoClose(host)
    }

    private func makeUndoTabSnapshot(for tab: TabItem, in controller: TerminalWindowController) -> UndoTabSnapshot {
        let idx: Int
        if controller.usesSingleWindowTabs && group(of: controller).count == 1 {
            idx = controller.tabs.firstIndex(where: { $0 === tab }) ?? 0
        } else if let win = controller.window, let tabbed = win.tabbedWindows {
            idx = tabbed.firstIndex(where: { $0 === win }) ?? 0
        } else {
            idx = 0
        }
        return UndoTabSnapshot(
            layout: tab.tabLayout(),
            workspaceID: controller.workspaceID,
            workspaceName: workspace(controller.workspaceID)?.name,
            tabIndex: idx
        )
    }

    func closePaneFromUser(_ id: PaneKey, now: Date = Date()) {
        let t = tab(for: id)
        let c = t?.windowController
        let eligible = UndoCloseManager.isEligibleGroup(
            [id],
            isQuick: c?.isQuick ?? false,
            isTerminating: isTerminating,
            isForceClose: c?.closingWithoutConfirmation ?? false,
            isConnected: undoCloseTransport.isConnected,
            supportsUndoClose: undoCloseTransport.supportsUndoClose
        )
        guard eligible, let t, let c else {
            sendClosePane(id)
            return
        }
        let ttl = UInt32(UndoCloseManager.defaultTTL)
        let isLastPane = t.content.paneIds == [id]
        let wsName = workspace(c.workspaceID)?.name
        if isLastPane {
            let snapshot = makeUndoTabSnapshot(for: t, in: c)
            evictWarmPane(id)
            if undoCloseTransport.closePaneUndoable(id, ttl) {
                undoCloseManager.recordTabClose(host: id.host, snapshot: snapshot, ttl: UndoCloseManager.defaultTTL, now: now)
                DiagnosticsCollector.shared.recordEvent(
                    direction: .request,
                    host: id.host,
                    kind: "ClosePaneUndoable",
                    summary: "pane \(id.number)"
                )
                panes.removeValue(forKey: id)
                return
            }
        } else {
            let placement = UndoPanePlacement.capture(pane: id, in: t.content)
            evictWarmPane(id)
            if undoCloseTransport.closePaneUndoable(id, ttl) {
                undoCloseManager.recordPaneClose(
                    host: id.host,
                    tabDragID: t.dragID,
                    workspaceID: c.workspaceID,
                    workspaceName: wsName,
                    placement: placement,
                    ttl: UndoCloseManager.defaultTTL,
                    now: now
                )
                DiagnosticsCollector.shared.recordEvent(
                    direction: .request,
                    host: id.host,
                    kind: "ClosePaneUndoable",
                    summary: "pane \(id.number)"
                )
                panes.removeValue(forKey: id)
                return
            }
        }
        sendClosePane(id)
    }

    func closeTabPanes(
        _ tab: TabItem,
        in controller: TerminalWindowController,
        handoffRemove: String?,
        now: Date = Date()
    ) {
        let paneIds = tab.content.paneIds
        let eligible = handoffRemove == nil && UndoCloseManager.isEligibleGroup(
            paneIds,
            isQuick: controller.isQuick,
            isTerminating: isTerminating,
            isForceClose: controller.closingWithoutConfirmation,
            isConnected: undoCloseTransport.isConnected,
            supportsUndoClose: undoCloseTransport.supportsUndoClose
        )
        guard eligible, let host = paneIds.first?.host else {
            for id in paneIds { sendClosePane(id) }
            return
        }
        let snapshot = makeUndoTabSnapshot(for: tab, in: controller)
        let ttl = UInt32(UndoCloseManager.defaultTTL)
        for id in paneIds { evictWarmPane(id) }
        let ok: Bool = if paneIds.count == 1 {
            undoCloseTransport.closePaneUndoable(paneIds[0], ttl)
        } else {
            undoCloseTransport.closePanesUndoable(paneIds, host, ttl)
        }
        if ok {
            undoCloseManager.recordTabClose(host: host, snapshot: snapshot, ttl: UndoCloseManager.defaultTTL, now: now)
            DiagnosticsCollector.shared.recordEvent(
                direction: .request,
                host: host,
                kind: paneIds.count == 1 ? "ClosePaneUndoable" : "ClosePanesUndoable",
                summary: "\(paneIds.count) pane(s)"
            )
            for id in paneIds { panes.removeValue(forKey: id) }
        } else {
            for id in paneIds { sendClosePane(id) }
        }
    }

    @discardableResult
    func undoClose(now: Date = Date()) -> Bool {
        undoCloseManager.pruneExpired(now: now)
        let fallbackHost = currentRegularController.flatMap { workspace($0.workspaceID)?.host ?? $0.host } ?? localHost

        while true {
            let targetHost = undoCloseManager.preferredUndoHost(fallback: fallbackHost, now: now)
            if undoCloseTransport.isConnected(targetHost),
               undoCloseTransport.supportsUndoClose(targetHost),
               let restored = undoCloseTransport.undoClose(targetHost),
               !restored.isEmpty {
                let cutoff = undoCloseTransport.currentEventSeq(targetHost)
                for info in restored {
                    panes[info.key] = info
                    if cutoff > 0 {
                        suppressedCloseUntilSeq[info.key] = cutoff
                    }
                }
                let landing = undoCloseManager.consumeMatchingLanding(
                    for: restored.map(\.key),
                    host: targetHost,
                    now: now
                )
                applyRestoredUndoClose(restored: restored, host: targetHost, landing: landing)
                focusChanged()
                refreshSidebars()
                updateDockBadge()
                scheduleLayoutSave()
                return true
            }

            let hadEntriesForHost = undoCloseManager.entries.contains { $0.host == targetHost }
            undoCloseManager.removeAll(host: targetHost)
            if !hadEntriesForHost || undoCloseManager.entries.isEmpty {
                currentController?.content.focusedView?.showToast("Nothing to undo close")
                return false
            }
        }
    }

    func handlePaneClosed(_ id: PaneKey, eventSequence seq: UInt64) {
        if let cutoff = suppressedCloseUntilSeq[id] {
            if seq != 0 && seq <= cutoff {
                return
            }
            suppressedCloseUntilSeq.removeValue(forKey: id)
        }
        clipboardSpool.cancel(pane: id)
        Core.shared.removeDirtyState(id)
        evictWarmPane(id)
        Notifications.shared.withdraw(pane: id)
        panes.removeValue(forKey: id)
        if id.isRemote {
            pendingCreatedRemotePanes[id.host]?.remove(id)
            if pendingCreatedRemotePanes[id.host]?.isEmpty == true {
                pendingCreatedRemotePanes.removeValue(forKey: id.host)
            }
        }
        TerminalView.withoutDaemonFocusReporting {
            removePaneFromUI(id)
        }
        updateDockBadge()
    }

    private func liveTab(withDragID dragID: UInt64) -> TabItem? {
        liveTabs.first { $0.dragID == dragID && !$0.isClosed }
    }

    private func applyRestoredUndoClose(restored: [PaneInfo], host: HostId, landing: UndoCloseLanding?) {
        if case let .pane(tabDragID, _, _, placement) = landing?.kind,
           restored.count == 1,
           let targetTab = liveTab(withDragID: tabDragID),
           let controller = targetTab.windowController {
            let paneKey = restored[0].key
            restorePane(paneKey, placement: placement, into: targetTab, in: controller)
            return
        }

        let snapshot: UndoTabSnapshot?
        let fallbackWorkspaceID: UInt64?
        let fallbackWorkspaceName: String?
        let fallbackTabIndex: Int?
        switch landing?.kind {
        case .tab(let s):
            snapshot = s
            fallbackWorkspaceID = s.workspaceID
            fallbackWorkspaceName = s.workspaceName
            fallbackTabIndex = s.tabIndex
        case .pane(_, let wsID, let wsName, _):
            snapshot = nil
            fallbackWorkspaceID = wsID
            fallbackWorkspaceName = wsName
            fallbackTabIndex = nil
        case nil:
            snapshot = nil
            fallbackWorkspaceID = nil
            fallbackWorkspaceName = nil
            fallbackTabIndex = nil
        }

        guard let layout = UndoCloseRestorer.tabLayout(from: snapshot, restoredInfos: restored) else {
            return
        }
        let tab = TabItem(layout: layout)
        if tab.unread {
            tab.keepUnreadUntilFocusLeavesOrInteracted = true
        }
        restoreTab(
            tab,
            host: host,
            preferredWorkspaceID: fallbackWorkspaceID,
            preferredWorkspaceName: fallbackWorkspaceName,
            preferredTabIndex: fallbackTabIndex
        )
    }

    private func restorePane(
        _ paneKey: PaneKey,
        placement: UndoPanePlacement,
        into targetTab: TabItem,
        in controller: TerminalWindowController
    ) {
        if targetTab.content.contains(paneKey) {
            targetTab.content.focus(paneKey)
        } else if placement.wasFloating, var card = placement.floatingCard {
            card.pane = paneKey
            targetTab.content.addFloating([card], hidden: false)
            targetTab.content.focus(paneKey)
        } else if let preRoot = placement.preCloseRoot,
                  preRoot.retaining({ $0 != paneKey }) == targetTab.content.root.layoutNode {
            targetTab.content.setRoot(SplitNode(layout: preRoot))
            targetTab.content.focus(paneKey)
        } else {
            let anchor = placement.siblingAnchor.flatMap {
                targetTab.content.root.contains($0) ? $0 : nil
            } ?? targetTab.content.tiledFocus
            targetTab.content.split(
                target: anchor,
                newPane: paneKey,
                direction: placement.splitDirection ?? .right,
                share: placement.splitShare.map { CGFloat($0) },
                takeFocus: true
            )
        }

        if controller.usesSingleWindowTabs && group(of: controller).count == 1 {
            if controller.selectedTab !== targetTab {
                controller.selectTab(targetTab, focus: true)
            }
        }
        controller.window?.makeKeyAndOrderFront(nil)
        controller.updateTitle()
    }

    private func restoreTab(
        _ tab: TabItem,
        host: HostId,
        preferredWorkspaceID: UInt64?,
        preferredWorkspaceName: String?,
        preferredTabIndex: Int?
    ) {
        // 1. Restore into original workspace when it still exists on `host`.
        if let wsID = preferredWorkspaceID, let ws = workspace(wsID), ws.host == host {
            if let c = controllerShowing(ws) {
                insertTab(tab, into: c, preferredIndex: preferredTabIndex)
                return
            }
            insertTab(tab, intoHiddenWorkspace: ws, preferredIndex: preferredTabIndex)
            if let regular = currentRegularController {
                switchWorkspace(in: regular, to: ws)
                regular.window?.makeKeyAndOrderFront(nil)
            } else {
                openWorkspaceInNewWindow(ws)
            }
            return
        }

        // 2. Otherwise restore into a matching open regular window for `host`.
        let matchingRegular = currentRegularController.flatMap {
            (workspace($0.workspaceID)?.host ?? $0.host) == host ? $0 : nil
        } ?? regularControllers.first {
            $0.window != nil && (workspace($0.workspaceID)?.host ?? $0.host) == host
        }
        if let c = matchingRegular {
            let fallbackIdx = preferredTabIndex ?? (c.usesSingleWindowTabs ? c.selectedTabIndex + 1 : nil)
            insertTab(tab, into: c, preferredIndex: fallbackIdx)
            return
        }

        // 3. No regular window open for `host`: reopen a hidden workspace or create a new one.
        let ws = workspacesByRecency.first { $0.host == host && !isShown($0) }
            ?? makeWorkspace(name: preferredWorkspaceName, host: host)
        if config.sidebarTabs {
            var allTabs: [TabItem]
            if let cached = ws.takeCachedTabs() {
                allTabs = cached.tabs
            } else {
                allTabs = ws.hiddenTabs.map { TabItem(layout: $0) }
                ws.hiddenTabs = []
                ws.hiddenSelectedTab = 0
            }
            let pos = min(max(0, preferredTabIndex ?? allTabs.count), allTabs.count)
            allTabs.insert(tab, at: pos)
            let frame = currentRegularController?.window?.frame
            let c = makeController(tabs: allTabs, selectedIndex: pos, frame: frame)
            c.workspaceID = ws.id
            ws.lastActive = Date()
            showAsNewWindow(c, frame: frame)
        } else {
            let c = makeController(tabs: [tab], selectedIndex: 0, frame: nil)
            c.workspaceID = ws.id
            ws.lastActive = Date()
            if !ws.hiddenTabs.isEmpty {
                let frame = currentRegularController?.window?.frame
                withWorkspaceSwitchBatch {
                    showAsNewWindow(c, frame: frame)
                    var previous = c
                    for hidden in ws.hiddenTabs {
                        let t = makeController(
                            root: SplitNode(layout: hidden.root),
                            focused: hidden.focusedKey,
                            zoomed: hidden.zoomedKey,
                            title: hidden.title,
                            frame: nil,
                            floating: hidden.floating
                        )
                        t.adopt(hidden)
                        attachAsTab(t, to: previous)
                        previous = t
                    }
                    ws.hiddenTabs = []
                    c.window?.makeKeyAndOrderFront(nil)
                }
                (c.window as? TerminalWindow)?.finishWorkspaceSwitchSync()
            } else {
                showAsNewWindow(c, frame: nil)
            }
        }
    }

    private func insertTab(
        _ tab: TabItem,
        into controller: TerminalWindowController,
        preferredIndex: Int?
    ) {
        if controller.usesSingleWindowTabs && group(of: controller).count == 1 {
            controller.insertTab(tab, at: preferredIndex, select: true)
            controller.window?.makeKeyAndOrderFront(nil)
        } else {
            let nc = makeController(tabs: [tab], selectedIndex: 0, frame: nil)
            nc.workspaceID = controller.workspaceID
            let grp = group(of: controller)
            let anchor = preferredIndex.flatMap { idx -> TerminalWindowController? in
                guard idx > 0 else { return grp.first }
                let prev = idx - 1
                return grp.indices.contains(prev) ? grp[prev] : grp.last
            } ?? grp.last ?? controller
            let ordered: NSWindow.OrderingMode = (preferredIndex == 0) ? .below : .above
            attachAsTab(nc, to: anchor, ordered: ordered)
            nc.window?.makeKeyAndOrderFront(nil)
        }
    }

    private func insertTab(
        _ tab: TabItem,
        intoHiddenWorkspace ws: Workspace,
        preferredIndex: Int?
    ) {
        if var cached = ws.takeCachedTabs() {
            let pos = min(max(0, preferredIndex ?? cached.tabs.count), cached.tabs.count)
            cached.tabs.insert(tab, at: pos)
            ws.parkTabs(cached.tabs, selected: pos)
        } else {
            var hidden = ws.hiddenTabs
            let pos = min(max(0, preferredIndex ?? hidden.count), hidden.count)
            hidden.insert(tab.tabLayout(), at: pos)
            ws.hiddenTabs = hidden
            ws.hiddenSelectedTab = pos
            tab.content.detachAll()
            tab.isClosed = true
        }
    }
}
