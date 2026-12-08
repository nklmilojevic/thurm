import AppKit

/// Injectable FFI/Core boundary for non-blocking undoable closes and `UndoClose` restoration.
struct UndoCloseTransport: Sendable {
    var isConnected: @MainActor @Sendable (HostId) -> Bool
    var supportsUndoClose: @MainActor @Sendable (HostId) -> Bool
    var closePaneUndoableAsync: @MainActor @Sendable (PaneKey, UInt32, @escaping @MainActor @Sendable (Bool) -> Void) -> Void
    var closePanesUndoableAsync: @MainActor @Sendable ([PaneKey], HostId, UInt32, @escaping @MainActor @Sendable (Bool) -> Void) -> Void
    var undoCloseAsync: @MainActor @Sendable (HostId, @escaping @MainActor @Sendable ([PaneInfo]?) -> Void) -> Void
    var sendClosePane: @MainActor @Sendable (PaneKey) -> Void
    var currentEventSeq: @MainActor @Sendable (HostId) -> UInt64

    static let live = UndoCloseTransport(
        isConnected: { Core.shared.isConnected($0) },
        supportsUndoClose: { Core.shared.supportsUndoClose(host: $0) },
        closePaneUndoableAsync: { pane, ttl, completion in
            Core.shared.closePaneUndoableAsync(pane, undoableForSecs: ttl, completion: completion)
        },
        closePanesUndoableAsync: { panes, host, ttl, completion in
            Core.shared.closePanesUndoableAsync(panes, host: host, undoableForSecs: ttl, completion: completion)
        },
        undoCloseAsync: { host, completion in
            Core.shared.undoCloseAsync(host: host, completion: completion)
        },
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

    private func beginInFlightUndoableClose(host: HostId) -> (hostEpoch: Int, globalEpoch: Int) {
        inFlightUndoableCloses[host, default: 0] += 1
        return (undoCloseHostEpochs[host] ?? 0, undoCloseGlobalEpoch)
    }

    private func finishInFlightUndoableClose(
        host: HostId,
        epochs: (hostEpoch: Int, globalEpoch: Int),
        ok: Bool,
        landingID: UUID?,
        fallbackPanes: [PaneKey]
    ) {
        guard undoCloseGlobalEpoch == epochs.globalEpoch,
              (undoCloseHostEpochs[host] ?? 0) == epochs.hostEpoch
        else { return }
        let remaining = max(0, (inFlightUndoableCloses[host] ?? 1) - 1)
        if remaining == 0 {
            inFlightUndoableCloses.removeValue(forKey: host)
        } else {
            inFlightUndoableCloses[host] = remaining
        }
        if !ok {
            if let landingID {
                undoCloseManager.remove(id: landingID)
            }
            for id in fallbackPanes {
                sendClosePane(id)
            }
        }
        drainQueuedUndoCloseIfReady()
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
        let landingID: UUID? = if isLastPane {
            undoCloseManager.recordTabClose(
                host: id.host,
                snapshot: makeUndoTabSnapshot(for: t, in: c),
                ttl: UndoCloseManager.defaultTTL,
                now: now
            )
        } else {
            undoCloseManager.recordPaneClose(
                host: id.host,
                tabDragID: t.dragID,
                workspaceID: c.workspaceID,
                workspaceName: wsName,
                placement: UndoPanePlacement.capture(pane: id, in: t.content),
                ttl: UndoCloseManager.defaultTTL,
                now: now
            )
        }
        evictWarmPane(id)
        panes.removeValue(forKey: id)
        DiagnosticsCollector.shared.recordEvent(
            direction: .request,
            host: id.host,
            kind: "ClosePaneUndoable",
            summary: "pane \(id.number)"
        )
        let epochs = beginInFlightUndoableClose(host: id.host)
        undoCloseTransport.closePaneUndoableAsync(id, ttl) { [weak self] ok in
            self?.finishInFlightUndoableClose(
                host: id.host,
                epochs: epochs,
                ok: ok,
                landingID: landingID,
                fallbackPanes: [id]
            )
        }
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
        let landingID = undoCloseManager.recordTabClose(
            host: host,
            snapshot: snapshot,
            ttl: UndoCloseManager.defaultTTL,
            now: now
        )
        for id in paneIds {
            evictWarmPane(id)
            panes.removeValue(forKey: id)
        }
        DiagnosticsCollector.shared.recordEvent(
            direction: .request,
            host: host,
            kind: paneIds.count == 1 ? "ClosePaneUndoable" : "ClosePanesUndoable",
            summary: "\(paneIds.count) pane(s)"
        )
        let epochs = beginInFlightUndoableClose(host: host)
        let onDone: @MainActor @Sendable (Bool) -> Void = { [weak self] ok in
            self?.finishInFlightUndoableClose(
                host: host,
                epochs: epochs,
                ok: ok,
                landingID: landingID,
                fallbackPanes: paneIds
            )
        }
        if paneIds.count == 1 {
            undoCloseTransport.closePaneUndoableAsync(paneIds[0], ttl, onDone)
        } else {
            undoCloseTransport.closePanesUndoableAsync(paneIds, host, ttl, onDone)
        }
    }

    func undoClose(
        now: Date = Date(),
        completion: (@MainActor @Sendable (Bool) -> Void)? = nil
    ) {
        undoCloseManager.pruneExpired(now: now)
        let fallbackHost = currentRegularController.flatMap { workspace($0.workspaceID)?.host ?? $0.host } ?? localHost
        let preferredHost = undoCloseManager.preferredUndoHost(fallback: fallbackHost, now: now)
        if isUndoingClose || inFlightUndoableCloses[preferredHost, default: 0] > 0 {
            if queuedUndoCloses.count < UndoCloseManager.maxEntries {
                queuedUndoCloses.append(completion)
            } else {
                completion?(false)
            }
            return
        }
        isUndoingClose = true
        performUndoClose(now: now, triedHosts: [], completion: completion)
    }

    func drainQueuedUndoCloseIfReady(now: Date = Date()) {
        guard !isUndoingClose, !queuedUndoCloses.isEmpty else { return }
        let fallbackHost = currentRegularController.flatMap { workspace($0.workspaceID)?.host ?? $0.host } ?? localHost
        let preferredHost = undoCloseManager.preferredUndoHost(fallback: fallbackHost, now: now)
        guard inFlightUndoableCloses[preferredHost, default: 0] == 0 else { return }
        let nextCompletion = queuedUndoCloses.removeFirst()
        undoClose(now: now, completion: nextCompletion)
    }

    private func performUndoClose(
        now: Date,
        triedHosts: Set<HostId>,
        completion: (@MainActor @Sendable (Bool) -> Void)?
    ) {
        undoCloseManager.pruneExpired(now: now)
        let fallbackHost = currentRegularController.flatMap { workspace($0.workspaceID)?.host ?? $0.host } ?? localHost

        let targetHost: HostId
        if let entry = undoCloseManager.entries.last(where: { !triedHosts.contains($0.host) }) {
            targetHost = entry.host
        } else if !triedHosts.contains(fallbackHost) {
            targetHost = fallbackHost
        } else {
            isUndoingClose = false
            currentController?.content.focusedView?.showToast("Nothing to undo close")
            let remainingQueued = queuedUndoCloses
            queuedUndoCloses.removeAll()
            completion?(false)
            for queuedCompletion in remainingQueued {
                queuedCompletion?(false)
            }
            return
        }

        if inFlightUndoableCloses[targetHost, default: 0] > 0 {
            isUndoingClose = false
            if queuedUndoCloses.count < UndoCloseManager.maxEntries {
                queuedUndoCloses.insert(completion, at: 0)
            } else {
                completion?(false)
            }
            return
        }

        var nextTried = triedHosts
        nextTried.insert(targetHost)

        guard undoCloseTransport.isConnected(targetHost),
              undoCloseTransport.supportsUndoClose(targetHost)
        else {
            undoCloseManager.removeAll(host: targetHost)
            performUndoClose(now: now, triedHosts: nextTried, completion: completion)
            return
        }

        let hostEpoch = undoCloseHostEpochs[targetHost] ?? 0
        let globalEpoch = undoCloseGlobalEpoch
        undoCloseTransport.undoCloseAsync(targetHost) { [weak self] restored in
            guard let self else { return }
            guard self.undoCloseGlobalEpoch == globalEpoch else {
                self.isUndoingClose = false
                let remainingQueued = self.queuedUndoCloses
                self.queuedUndoCloses.removeAll()
                completion?(false)
                for queuedCompletion in remainingQueued {
                    queuedCompletion?(false)
                }
                return
            }
            if (self.undoCloseHostEpochs[targetHost] ?? 0) != hostEpoch {
                self.performUndoClose(now: now, triedHosts: nextTried, completion: completion)
                return
            }
            if let restored, !restored.isEmpty {
                let cutoff = self.undoCloseTransport.currentEventSeq(targetHost)
                for info in restored {
                    self.panes[info.key] = info
                    if cutoff > 0 {
                        self.suppressedCloseUntilSeq[info.key] = cutoff
                    }
                }
                let landing = self.undoCloseManager.consumeMatchingLanding(
                    for: restored.map(\.key),
                    host: targetHost,
                    now: now
                )
                self.applyRestoredUndoClose(restored: restored, host: targetHost, landing: landing)
                self.focusChanged()
                self.refreshSidebars()
                self.updateDockBadge()
                self.scheduleLayoutSave()
                self.isUndoingClose = false
                completion?(true)
                self.drainQueuedUndoCloseIfReady(now: now)
            } else {
                self.undoCloseManager.removeAll(host: targetHost)
                self.performUndoClose(now: now, triedHosts: nextTried, completion: completion)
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
        AgentStreamStore.shared.clearPane(id)
        Core.shared.removeDirtyState(id)
        evictWarmPane(id)
        hiddenTabInspectorByPane.removeValue(forKey: id)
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

        if placement.preCloseZoomed == paneKey, targetTab.content.root.contains(paneKey) {
            targetTab.content.zoom(paneKey, true)
        }

        if controller.usesSingleWindowTabs && group(of: controller).count == 1 {
            if controller.selectedTab !== targetTab {
                controller.selectTab(targetTab, focus: true)
            }
        }
        controller.window?.makeKeyAndOrderFront(nil)
        controller.updateTitle()
    }

    private func applyPreservedUnread(to target: TabItem?, preserveUnread: Bool) {
        guard preserveUnread, let target else { return }
        target.keepUnreadUntilFocusLeavesOrInteracted = true
        target.unread = true
    }

    private func restoreTab(
        _ tab: TabItem,
        host: HostId,
        preferredWorkspaceID: UInt64?,
        preferredWorkspaceName: String?,
        preferredTabIndex: Int?
    ) {
        let preserveUnread = tab.unread
        // 1. Restore into original workspace when it still exists on `host`.
        if let wsID = preferredWorkspaceID, let ws = workspace(wsID), ws.host == host {
            if let c = controllerShowing(ws) {
                insertTab(tab, into: c, preferredIndex: preferredTabIndex, preserveUnread: preserveUnread)
                return
            }
            insertTab(tab, intoHiddenWorkspace: ws, preferredIndex: preferredTabIndex)
            if let regular = currentRegularController {
                switchWorkspace(in: regular, to: ws)
                regular.window?.makeKeyAndOrderFront(nil)
            } else {
                openWorkspaceInNewWindow(ws)
            }
            applyPreservedUnread(to: controllerShowing(ws)?.selectedTab, preserveUnread: preserveUnread)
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
            insertTab(tab, into: c, preferredIndex: fallbackIdx, preserveUnread: preserveUnread)
            return
        }

        // 3. No regular window open for `host`: reopen a hidden workspace or create a new one.
        let ws = workspacesByRecency.first { $0.host == host && !isShown($0) }
            ?? makeWorkspace(name: preferredWorkspaceName, host: host)
        insertTab(tab, intoHiddenWorkspace: ws, preferredIndex: preferredTabIndex)
        openWorkspaceInNewWindow(ws, frame: currentRegularController?.window?.frame)
        applyPreservedUnread(to: controllerShowing(ws)?.selectedTab, preserveUnread: preserveUnread)
    }

    private func insertTab(
        _ tab: TabItem,
        into controller: TerminalWindowController,
        preferredIndex: Int?,
        preserveUnread: Bool
    ) {
        if preserveUnread {
            tab.keepUnreadUntilFocusLeavesOrInteracted = true
        }
        if controller.usesSingleWindowTabs && group(of: controller).count == 1 {
            controller.insertTab(tab, at: preferredIndex, select: true)
            controller.window?.makeKeyAndOrderFront(nil)
            applyPreservedUnread(to: tab, preserveUnread: preserveUnread)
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
            applyPreservedUnread(to: tab, preserveUnread: preserveUnread)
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
