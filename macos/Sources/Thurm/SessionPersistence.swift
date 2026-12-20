import AppKit
import CThurm

extension SessionManager {
    // MARK: - Restore

    func restoreSession() {
        // Nothing is changed (or saved over the daemon's layout) unless both answered: a failed
        // request is not an empty session.
        guard let infos = fetchPanes(), let fetched = fetchLayoutVersioned() else {
            restoreFailures += 1
            tlog("restoring the session failed (\(restoreFailures))")
            if let delay = SessionReconnectPolicy.restoreRetryDelay(failureCount: restoreFailures) {
                DispatchQueue.main.asyncAfter(deadline: .now() + delay) { [weak self] in
                    guard let self, !self.sessionReady else { return }
                    self.restoreSession()
                }
            } else {
                let alert = NSAlert()
                alert.messageText = "Could not read the saved session"
                alert.informativeText = "thurmd did not answer. Your tabs are left as they were: quit and reopen Thurm to try again."
                alert.alertStyle = .warning
                alert.runModal()
            }
            return
        }
        let saved = TabFlagPersistence.applyingSavedFlags(to: fetched.layout)
        layoutRevision = fetched.rev
        restoreFailures = 0
        panes = panes.filter { $0.key.isRemote }
        for info in infos { panes[info.key] = info }
        AgentStreamStore.shared.noteHostResynced(localHost)
        let listed = Set(infos.map(\.key))
        // Remote tabs come back as they were and attach once their host connects (tabs of a
        // host no longer configured go).
        let remotes = Set(config.remoteNames)

        // A pane shows in one place. Skip the ones a window already shows, and the ones an
        // earlier window of the layout claimed (a layout saved after a double restore lists
        // them twice).
        var placed = Set(liveTabs.flatMap { $0.content.paneIds })
        var placedBrowsers = Set(liveTabs.flatMap { $0.content.browserIds })
        var layout = saved
        layout.sanitizeBrowsers()
        layout.retainPanes { key in
            !placed.contains(key) && (key.isRemote ? remotes.contains(key.host) : listed.contains(key))
        }
        workspaces = layout.workspaces.map { Workspace(layout: $0) }
        if let quick = layout.quick {
            QuickTerminal.shared.restore(quick)
            placed.formUnion(quick.panes)
            placedBrowsers.formUnion(quick.allBrowsers.map(\.id))
        }

        // Hidden workspaces' panes are in use too (they run until a window shows them), and
        // the quick terminal's.
        var used = Set(layout.workspaces.flatMap { $0.tabs.flatMap { $0.panes } })
        used.formUnion(layout.quick?.panes ?? [])
        var frontWindow: NSWindow?
        for var w in layout.windows {
            w.tabs = w.tabs.filter { tab in
                !tab.surfaces.isEmpty
                    && tab.panes.allSatisfy { !placed.contains($0) }
                    && tab.allBrowsers.allSatisfy { !placedBrowsers.contains($0.id) }
            }
            guard !w.tabs.isEmpty else { continue }
            placed.formUnion(w.tabs.flatMap { $0.panes })
            placedBrowsers.formUnion(w.tabs.flatMap { $0.allBrowsers.map(\.id) })
            let restored = restoreWindow(w)
            if frontWindow == nil {
                frontWindow = restored
            }
            used.formUnion(w.tabs.flatMap { $0.panes })
        }
        frontWindow?.makeKeyAndOrderFront(nil)

        // Panes that exist but are not in the layout: tabs of a workspace in the background.
        let orphans = infos.filter { !used.contains($0.key) }.map { $0.key }
            .sorted { $0.id < $1.id }
        if !orphans.isEmpty {
            makeWorkspace().hiddenTabs = orphans.map { TabLayout(title: nil, root: .pane($0), focused: $0.id, zoomed: nil) }
        }

        if regularControllers.isEmpty {
            if let ws = workspacesByRecency.first(where: { !$0.hiddenTabs.isEmpty }) {
                openWorkspaceInNewWindow(ws)
            } else {
                newWindow()
            }
        }
        sessionReady = true
        PendingPermissionStore.shared.syncFromPanes(Array(panes.values), hostFilter: localHost)
        prewarmHiddenWorkspaces()
        TailscaleService.shared.refresh()
        TodoStore.shared.syncAll(host: localHost)
        Task { @MainActor [weak self] in
            _ = try? await TasksStore.shared.listTasks()
            self?.reconcileCompareGroups()
        }
        syncUiWindowState(force: true)
        saveLayoutNow(force: true)
        focusChanged()
        onSessionReady?()
    }

    @discardableResult
    func restoreWindow(_ w: WindowLayout) -> NSWindow? {
        var frame: NSRect?
        if let f = w.frame, f.count == 4, f[2] > 50, f[3] > 50 {
            frame = clampToScreens(NSRect(x: f[0], y: f[1], width: f[2], height: f[3]))
        }
        // Older layouts have no workspaces, and two windows can't show the same one.
        var ws = workspace(w.workspace)
        let firstHost = w.tabs.first.flatMap { tab in
            tab.panes.first?.host ?? tab.allBrowsers.first?.effectiveHost
        } ?? localHost
        if ws == nil || (ws.map { isShown($0) } ?? false) {
            ws = makeWorkspace(host: firstHost)
        }
        if config.sidebarTabs {
            let items = w.tabs.map { TabItem(layout: $0) }
            guard !items.isEmpty else { return nil }
            let selectedIndex = min(max(0, w.selectedTab), items.count - 1)
            let c = makeController(tabs: items, selectedIndex: selectedIndex, frame: frame)
            c.workspaceID = ws?.id ?? 0
            showAsNewWindow(c, frame: frame)
            prewarmWorkspaceTabs(items, excluding: c.selectedTab)
            if w.fullscreen, let win = c.window, !win.styleMask.contains(.fullScreen) {
                win.toggleFullScreen(nil)
            }
            return c.window
        }
        var created: [TerminalWindowController] = []
        withWorkspaceSwitchBatch {
            for tab in w.tabs {
                let c = makeController(root: SplitNode(layout: tab.root), focused: tab.focusedKey, zoomed: tab.zoomedKey,
                                       title: tab.title, frame: frame, floating: tab.floating,
                                       floatingBrowsers: tab.floatingBrowsers, floatingHidden: tab.floatingHidden,
                                       focusedBrowser: tab.focusedBrowser, zoomedBrowser: tab.zoomedBrowser)
                c.workspaceID = ws?.id ?? 0
                c.adopt(tab)
                if let prev = created.last {
                    attachAsTab(c, to: prev)
                } else {
                    showAsNewWindow(c, frame: frame)
                }
                created.append(c)
            }
        }
        guard !created.isEmpty else { return nil }
        let selected = created[min(max(0, w.selectedTab), created.count - 1)]
        selected.window?.makeKeyAndOrderFront(nil)
        for c in created { c.updateTitle() }
        (selected.window as? TerminalWindow)?.finishWorkspaceSwitchSync()
        if w.fullscreen, let win = selected.window, !win.styleMask.contains(.fullScreen) {
            win.toggleFullScreen(nil)
        }
        return selected.window
    }

    /// Keeps restored windows on a connected screen.
    private func clampToScreens(_ frame: NSRect) -> NSRect {
        let screens = NSScreen.screens.map(\.visibleFrame)
        return SessionReconnectPolicy.clampWindowFrame(frame, to: screens, preferredScreen: NSScreen.main?.visibleFrame)
    }

    // MARK: - Layout persistence

    func buildLayout() -> Layout {
        let live = liveControllers
        // Front-to-back window order first, then the rest.
        var ordered: [TerminalWindowController] = []
        for w in NSApp.orderedWindows {
            if let c = w.windowController as? TerminalWindowController, !c.isClosed, !c.isQuick,
               !ordered.contains(where: { $0 === c }) {
                ordered.append(c)
            }
        }
        for c in live where !c.isQuick && !ordered.contains(where: { $0 === c }) {
            ordered.append(c)
        }

        // Window groups (tab groups), front to back.
        var groups: [[TerminalWindowController]] = []
        var selectedWindows: [NSWindow] = []
        var seen = Set<ObjectIdentifier>()
        for c in ordered {
            guard let w = c.window, !seen.contains(ObjectIdentifier(w)) else { continue }
            let group: [NSWindow] = w.tabGroup?.windows ?? [w]
            group.forEach { seen.insert(ObjectIdentifier($0)) }
            seen.insert(ObjectIdentifier(w))
            let tcs = group.compactMap { $0.windowController as? TerminalWindowController }
                .filter { !$0.isClosed && !$0.content.isEmpty }
            guard !tcs.isEmpty else { continue }
            groups.append(tcs)
            selectedWindows.append(w.tabGroup?.selectedWindow ?? w)
        }
        let selectedControllers = zip(groups, selectedWindows).map { g, sw in
            g.first { $0.window === sw } ?? g[0]
        }
        normalizeWorkspaces(groups: groups, selected: selectedControllers)

        var windows: [WindowLayout] = []
        for (g, selectedWindow) in zip(groups, selectedWindows) {
            let tabItems = g.flatMap(\.tabs).filter { !$0.isClosed && !$0.content.isEmpty }
            guard !tabItems.isEmpty else { continue }
            let selectedController = g.first { $0.window === selectedWindow } ?? g[0]
            let selectedTab = selectedController.selectedTab
            let selected = tabItems.firstIndex { $0 === selectedTab } ?? 0
            let tabs = tabItems.map { $0.tabLayout() }
            let f = selectedWindow.frame
            windows.append(WindowLayout(frame: [Double(f.minX), Double(f.minY), Double(f.width), Double(f.height)],
                                        tabs: tabs, selectedTab: selected,
                                        fullscreen: selectedWindow.styleMask.contains(.fullScreen),
                                        workspace: selectedController.workspaceID))
        }
        return Layout(windows: windows, workspaces: workspaceLayouts(), quick: QuickTerminal.shared.tabLayout)
    }

    /// Sends the layout to the daemon when it changed (or always with `force`).
    func saveLayoutNow(force: Bool = false, blocking: Bool = false) {
        NSObject.cancelPreviousPerformRequests(withTarget: self, selector: #selector(debouncedSave), object: nil)
        guard sessionReady, !isReconcilingExternalLayout else { return }
        saveRemoteLayoutsNow(force: force, blocking: blocking)
        if let hook = onLayoutSaveForTesting {
            guard let json = buildLayout().jsonString() else { return }
            if !force && json == lastLayoutJSON { return }
            lastLayoutJSON = json
            hook(json, force, blocking)
            return
        }
        guard Core.shared.isConnected else { return }
        let built = buildLayout()
        guard let json = built.jsonString() else { return }
        if !force && json == lastLayoutJSON { return }
        TabFlagPersistence.save(built)
        lastLayoutJSON = json
        if blocking {
            // At quit: a daemon that stopped answering must not hold up Quit (or an update).
            Core.shared.request(object: ["SetLayout": ["json": json]], timeout: 3)
            return
        }
        guard Core.shared.hasCapability(localHost, "layout-sync") else {
            Core.shared.send(object: ["SetLayout": ["json": json]])
            return
        }
        if layoutSaveInFlight {
            pendingLayoutSave = true
            return
        }
        sendVersionedLayoutSave(json: json)
    }

    private func sendVersionedLayoutSave(json: String) {
        layoutSaveInFlight = true
        let epoch = Core.shared.connectionEpoch(for: localHost)
        let expectedRev = layoutRevision
        Core.shared.requestAsync(
            object: ["SetLayoutIfMatch": ["json": json, "expected_rev": expectedRev]],
            host: localHost,
            timeout: 5
        ) { [weak self] resp in
            guard let self else { return }
            self.layoutSaveInFlight = false
            guard self.sessionReady, Core.shared.isConnected(localHost),
                  Core.shared.connectionEpoch(for: localHost) == epoch else {
                self.lastLayoutJSON = nil
                self.pendingLayoutSave = false
                self.pendingExternalLayoutSync = false
                return
            }
            self.handleVersionedLayoutSaveResult(resp: resp, expectedRev: expectedRev)
        }
    }

    func handleVersionedLayoutSaveResult(resp: Any?, expectedRev: UInt64) {
        if let v = JSON.variant(resp), v.name == "LayoutUpdate",
           let d = v.payload as? [String: Any] {
            let applied = jsonBool(d["applied"]) ?? false
            let rev = jsonUInt64(d["rev"]) ?? expectedRev
            if applied {
                layoutRevision = max(layoutRevision, rev)
                if pendingLayoutSave {
                    pendingLayoutSave = false
                    saveLayoutNow(force: true)
                } else if pendingExternalLayoutSync {
                    pendingExternalLayoutSync = false
                    syncExternalLayout()
                }
            } else {
                pendingLayoutSave = false
                pendingExternalLayoutSync = false
                if let currentJSON = jsonString(d["json"]),
                   let layout = Layout.from(json: currentJSON) {
                    reconcileExternalLayout(layout, revision: rev)
                } else {
                    if rev > layoutRevision { layoutRevision = rev }
                    lastLayoutJSON = nil
                    syncExternalLayout()
                }
            }
            return
        }
        // Failed, timed-out, or unrecognized SetLayoutIfMatch: clear lastLayoutJSON so later
        // non-forced saves retry, and immediately replay any coalesced pending save.
        lastLayoutJSON = nil
        let retry = pendingLayoutSave
        pendingLayoutSave = false
        if retry {
            saveLayoutNow(force: true)
        } else if pendingExternalLayoutSync {
            pendingExternalLayoutSync = false
            syncExternalLayout()
        }
    }

    /// Triggered by `Event::LayoutChanged` from `localHost` (excluding self-echoes): fetches
    /// and reconciles external layout updates without clobbering them on the next timer tick.
    func handleExternalLayoutChanged() {
        guard sessionReady, Core.shared.isConnected(localHost) else { return }
        if layoutSaveInFlight || layoutFetchInFlight {
            pendingExternalLayoutSync = true
            return
        }
        syncExternalLayout()
    }

    private func syncExternalLayout() {
        guard sessionReady, Core.shared.isConnected(localHost), !layoutFetchInFlight else { return }
        layoutFetchInFlight = true
        let epoch = Core.shared.connectionEpoch(for: localHost)
        let versioned = Core.shared.hasCapability(localHost, "layout-sync")
        let req = versioned ? "\"GetLayoutVersioned\"" : "\"GetLayout\""
        Core.shared.requestAsync(object: JSON.decode(req) ?? req, host: localHost, timeout: 5) { [weak self] resp in
            guard let self else { return }
            self.layoutFetchInFlight = false
            guard self.sessionReady, Core.shared.isConnected(localHost),
                  Core.shared.connectionEpoch(for: localHost) == epoch else {
                self.pendingExternalLayoutSync = false
                return
            }
            if versioned {
                if let v = JSON.variant(resp), v.name == "LayoutVersioned",
                   let d = v.payload as? [String: Any] {
                    let rev = jsonUInt64(d["rev"]) ?? self.layoutRevision
                    if let currentJSON = jsonString(d["json"]),
                       let layout = Layout.from(json: currentJSON) {
                        self.reconcileExternalLayout(layout, revision: rev)
                    } else if rev > self.layoutRevision {
                        self.layoutRevision = rev
                    }
                }
            } else if let v = JSON.variant(resp), v.name == "Layout",
                      let currentJSON = v.payload as? String,
                      let layout = Layout.from(json: currentJSON) {
                self.reconcileExternalLayout(layout, revision: nil)
            }
            if self.pendingExternalLayoutSync && !self.layoutSaveInFlight {
                self.pendingExternalLayoutSync = false
                self.syncExternalLayout()
            }
        }
    }

    /// Reconciles an external `Layout` (e.g. from mobile/CLI `SetLayout`) into live windows and
    /// hidden workspaces without scheduling an echo `SetLayout`.
    func reconcileExternalLayout(_ incoming: Layout, revision: UInt64?) {
        if let revision {
            guard revision > layoutRevision else { return }
            layoutRevision = revision
        }
        NSObject.cancelPreviousPerformRequests(withTarget: self, selector: #selector(debouncedSave), object: nil)
        pendingLayoutSave = false

        if Core.shared.isConnected(localHost) {
            let needed = incoming.windows.flatMap(\.tabs).flatMap(\.panes)
                + incoming.workspaces.flatMap(\.tabs).flatMap(\.panes)
            if needed.contains(where: { !$0.isRemote && panes[$0] == nil }),
               let infos = fetchPanes() {
                for info in infos { panes[info.key] = info }
            }
        }

        isReconcilingExternalLayout = true
        defer { isReconcilingExternalLayout = false }

        TerminalView.withoutDaemonFocusReporting {
            // 1. Update workspace metadata and hidden workspaces from `incoming.workspaces`.
            for wsLayout in incoming.workspaces {
                if let existing = workspace(wsLayout.id) {
                    existing.name = wsLayout.name
                    let incomingDate = Date(timeIntervalSince1970: TimeInterval(wsLayout.lastActive))
                    if incomingDate > existing.lastActive { existing.lastActive = incomingDate }
                    if !isShown(existing) {
                        let existingTabs = existing.cachedTabs?.map { $0.tabLayout() } ?? existing.hiddenTabs
                        let adjustedTabs = Self.preservingLocalFlags(wsLayout.tabs, from: existingTabs)
                        let clampedSel = adjustedTabs.isEmpty ? 0 : min(max(0, wsLayout.selectedTab), adjustedTabs.count - 1)
                        if existing.hiddenTabs != adjustedTabs || existing.hiddenSelectedTab != clampedSel {
                            existing.hiddenTabs = adjustedTabs
                            existing.hiddenSelectedTab = clampedSel
                        }
                    }
                } else {
                    workspaces.append(Workspace(layout: wsLayout))
                }
            }

            // 2. Reconcile `incoming.windows` against shown controllers (or park in hidden workspaces
            //    when Mac currently has 0 open windows).
            var retainedWsIDs = Set(incoming.workspaces.map(\.id))
                .union(incoming.windows.map(\.workspace).filter { $0 != 0 })
            if regularControllers.isEmpty {
                for w in incoming.windows where !w.tabs.isEmpty {
                    let host = w.tabs.first?.focusedKey.host ?? localHost
                    let ws: Workspace
                    if w.workspace != 0 {
                        ws = ensureWorkspace(id: w.workspace, host: host)
                    } else {
                        ws = workspaces.first(where: { $0.host == host && !retainedWsIDs.contains($0.id) })
                            ?? makeWorkspace(host: host)
                    }
                    let existingTabs = ws.cachedTabs?.map { $0.tabLayout() } ?? ws.hiddenTabs
                    ws.hiddenTabs = Self.preservingLocalFlags(w.tabs, from: existingTabs)
                    ws.hiddenSelectedTab = min(max(0, w.selectedTab), w.tabs.count - 1)
                    retainedWsIDs.insert(ws.id)
                }
            } else {
                let liveRegular = regularControllers
                var handledWindows = Set<Int>()
                for (wi, w) in incoming.windows.enumerated() where !w.tabs.isEmpty {
                    let matchedControllers: [TerminalWindowController]
                    if w.workspace != 0 {
                        matchedControllers = liveRegular.filter { $0.workspaceID == w.workspace }
                    } else if incoming.windows.count == 1,
                              let soleWs = liveRegular.first?.workspaceID,
                              liveRegular.allSatisfy({ $0.workspaceID == soleWs }) {
                        matchedControllers = liveRegular
                    } else {
                        matchedControllers = []
                    }
                    guard let firstController = matchedControllers.first else {
                        if w.workspace != 0 {
                            let host = w.tabs.first?.focusedKey.host ?? localHost
                            let ws = ensureWorkspace(id: w.workspace, host: host)
                            let existingTabs = ws.cachedTabs?.map { $0.tabLayout() } ?? ws.hiddenTabs
                            ws.hiddenTabs = Self.preservingLocalFlags(w.tabs, from: existingTabs)
                            ws.hiddenSelectedTab = min(max(0, w.selectedTab), w.tabs.count - 1)
                            retainedWsIDs.insert(ws.id)
                        }
                        continue
                    }
                    handledWindows.insert(wi)
                    if firstController.usesSingleWindowTabs && group(of: firstController).count == 1 {
                        reconcileSidebarController(firstController, with: w)
                    } else {
                        reconcileNativeControllers(matchedControllers, with: w)
                    }
                }
                // Also check if a shown workspace had its tabs updated under `incoming.workspaces`.
                for wsLayout in incoming.workspaces where !wsLayout.tabs.isEmpty {
                    if let c = liveRegular.first(where: { $0.workspaceID == wsLayout.id }),
                       !incoming.windows.contains(where: { $0.workspace == wsLayout.id }) {
                        let synth = WindowLayout(frame: nil, tabs: wsLayout.tabs,
                                                 selectedTab: wsLayout.selectedTab,
                                                 fullscreen: false, workspace: wsLayout.id)
                        if c.usesSingleWindowTabs && group(of: c).count == 1 {
                            reconcileSidebarController(c, with: synth)
                        } else {
                            reconcileNativeControllers(liveRegular.filter { $0.workspaceID == wsLayout.id }, with: synth)
                        }
                    }
                }
                _ = handledWindows
            }

            // 3. Remove unshown workspaces that were removed externally.
            workspaces.removeAll { ws in
                !isShown(ws) && !retainedWsIDs.contains(ws.id)
            }

            invalidateLiveTabIndex()
            refreshSidebars()
            reconcileCompareGroups()
            for c in liveControllers { c.updateTitle() }
        }
        lastLayoutJSON = buildLayout().jsonString()
    }

    static func preservingLocalFlags(_ incomingTabs: [TabLayout], from existingTabs: [TabLayout]) -> [TabLayout] {
        incomingTabs.map { tab in
            guard tab.muted == nil || tab.unread == nil else { return tab }
            let surfaceSet = Set(tab.surfaces)
            guard !surfaceSet.isEmpty,
                  let match = existingTabs.first(where: { !Set($0.surfaces).isDisjoint(with: surfaceSet) }) else {
                return tab
            }
            var next = tab
            if next.muted == nil { next.muted = match.muted }
            if next.unread == nil { next.unread = match.unread }
            return next
        }
    }

    private func ensureWorkspace(id: UInt64, host: HostId) -> Workspace {
        if let existing = workspace(id) { return existing }
        let taken = Set(workspaces.map(\.name))
        let name = host == localHost
            ? Codename.make(avoiding: taken)
            : (taken.contains(host) ? "\(host)-\(Codename.make(avoiding: taken))" : host)
        let created = Workspace(id: id, name: name, host: host)
        workspaces.append(created)
        return created
    }

    func reconcileSidebarController(
        _ c: TerminalWindowController,
        with windowLayout: WindowLayout,
        preserveExistingHandoff: Bool = false
    ) {
        let oldTabs = c.tabs
        let oldBrowserIDs = Set(oldTabs.flatMap(\.content.browserIds))
        var usedOld = Set<Int>()
        var matches: [Int?] = Array(repeating: nil, count: windowLayout.tabs.count)
        // First pass: exact surface-set match.
        for (ni, newTab) in windowLayout.tabs.enumerated() {
            let newSet = Set(newTab.surfaces)
            guard !newSet.isEmpty else { continue }
            if let oi = oldTabs.indices.first(where: { !usedOld.contains($0) && Set(oldTabs[$0].content.surfaceIds) == newSet }) {
                usedOld.insert(oi)
                matches[ni] = oi
            }
        }
        // Second pass: overlapping surfaces (splits added or removed).
        for (ni, newTab) in windowLayout.tabs.enumerated() where matches[ni] == nil {
            let newSet = Set(newTab.surfaces)
            let best = oldTabs.indices
                .filter { !usedOld.contains($0) }
                .compactMap { oi -> (Int, Int)? in
                    let overlap = Set(oldTabs[oi].content.surfaceIds).intersection(newSet).count
                    return overlap > 0 ? (oi, overlap) : nil
                }
                .max { $0.1 < $1.1 }
            if let best {
                usedOld.insert(best.0)
                matches[ni] = best.0
            }
        }
        // Detach removed tabs and panes moving out of matched tabs before creating/expanding tabs.
        for oi in oldTabs.indices where !usedOld.contains(oi) {
            oldTabs[oi].content.detachAll()
            oldTabs[oi].isClosed = true
        }
        for (ni, newTab) in windowLayout.tabs.enumerated() {
            if let oi = matches[ni] {
                oldTabs[oi].content.detachRemovedPanes(keeping: Set(newTab.panes))
            }
        }
        var reconciled: [TabItem] = []
        reconciled.reserveCapacity(windowLayout.tabs.count)
        for (ni, newTab) in windowLayout.tabs.enumerated() {
            if let oi = matches[ni] {
                let existing = oldTabs[oi]
                let priorHandoff = existing.handoffID
                existing.titleOverride = newTab.title
                existing.adopt(newTab, preserveLocalTabFlags: true)
                if preserveExistingHandoff && newTab.handoff == nil {
                    existing.handoffID = priorHandoff
                }
                existing.content.applyLayout(newTab)
                reconciled.append(existing)
            } else {
                reconciled.append(TabItem(layout: newTab))
            }
        }
        let liveBrowsers = Set(reconciled.flatMap(\.content.browserIds))
        for orphan in oldBrowserIDs.subtracting(liveBrowsers) {
            BrowserManager.shared.closeSurface(id: orphan)
        }
        guard !reconciled.isEmpty else { return }
        let selIdx = min(max(0, windowLayout.selectedTab), reconciled.count - 1)
        let sameOrder = reconciled.count == oldTabs.count
            && zip(reconciled, oldTabs).allSatisfy { $0 === $1 }
        if sameOrder {
            if c.selectedTabIndex != selIdx {
                c.selectTab(reconciled[selIdx], focus: false)
            }
            c.updateTitle()
        } else {
            _ = c.replaceTabs(reconciled, selectedIndex: selIdx, workspaceID: c.workspaceID)
        }
    }

    func reconcileNativeControllers(
        _ controllers: [TerminalWindowController],
        with windowLayout: WindowLayout,
        preserveExistingHandoff: Bool = false
    ) {
        guard let anchor = controllers.first else { return }
        var used = Set<Int>()
        let oldBrowserIDs = Set(controllers.flatMap(\.selectedTab.content.browserIds))
        var matches: [Int?] = Array(repeating: nil, count: windowLayout.tabs.count)
        // First pass: exact surface-set match.
        for (ni, newTab) in windowLayout.tabs.enumerated() {
            let newSet = Set(newTab.surfaces)
            guard !newSet.isEmpty else { continue }
            if let ci = controllers.indices.first(where: {
                !used.contains($0) && Set(controllers[$0].selectedTab.content.surfaceIds) == newSet
            }) {
                used.insert(ci)
                matches[ni] = ci
            }
        }
        // Second pass: overlapping surfaces.
        for (ni, newTab) in windowLayout.tabs.enumerated() where matches[ni] == nil {
            let newSet = Set(newTab.surfaces)
            let best = controllers.indices
                .filter { !used.contains($0) }
                .compactMap { ci -> (Int, Int)? in
                    let overlap = Set(controllers[ci].selectedTab.content.surfaceIds).intersection(newSet).count
                    return overlap > 0 ? (ci, overlap) : nil
                }
                .max { $0.1 < $1.1 }
            if let best {
                used.insert(best.0)
                matches[ni] = best.0
            }
        }
        // Detach removed tabs and panes leaving matched tabs before creating/expanding tabs.
        for ci in controllers.indices where !used.contains(ci) {
            controllers[ci].selectedTab.content.detachAll()
        }
        for (ni, newTab) in windowLayout.tabs.enumerated() {
            if let ci = matches[ni] {
                controllers[ci].selectedTab.content.detachRemovedPanes(keeping: Set(newTab.panes))
            }
        }
        var reconciled: [TerminalWindowController] = []
        reconciled.reserveCapacity(windowLayout.tabs.count)
        let wsID = anchor.workspaceID
        let previousSelectedWindow = anchor.window?.tabGroup?.selectedWindow ?? anchor.window
        withWorkspaceSwitchBatch {
            var previous = controllers.last ?? anchor
            for (ni, newTab) in windowLayout.tabs.enumerated() {
                if let ci = matches[ni] {
                    let controller = controllers[ci]
                    let tab = controller.selectedTab
                    let priorHandoff = tab.handoffID
                    tab.titleOverride = newTab.title
                    tab.adopt(newTab, preserveLocalTabFlags: true)
                    if preserveExistingHandoff && newTab.handoff == nil {
                        tab.handoffID = priorHandoff
                    }
                    tab.content.applyLayout(newTab)
                    controller.updateTitle()
                    reconciled.append(controller)
                    previous = controller
                } else {
                    let created = makeController(
                        root: SplitNode(layout: newTab.root),
                        focused: newTab.focusedKey,
                        zoomed: newTab.zoomedKey,
                        title: newTab.title,
                        frame: nil,
                        floating: newTab.floating,
                        floatingBrowsers: newTab.floatingBrowsers,
                        floatingHidden: newTab.floatingHidden,
                        focusedBrowser: newTab.focusedBrowser,
                        zoomedBrowser: newTab.zoomedBrowser
                    )
                    created.workspaceID = wsID
                    created.adopt(newTab)
                    attachAsTab(created, to: previous)
                    created.updateTitle()
                    reconciled.append(created)
                    previous = created
                }
            }
            let liveBrowsers = Set(reconciled.flatMap(\.selectedTab.content.browserIds))
            for orphan in oldBrowserIDs.subtracting(liveBrowsers) {
                BrowserManager.shared.closeSurface(id: orphan)
            }
            if !reconciled.isEmpty {
                for ci in controllers.indices where !used.contains(ci) {
                    controllers[ci].closingWithoutConfirmation = true
                    controllers[ci].window?.close()
                }
                let selIdx = min(max(0, windowLayout.selectedTab), reconciled.count - 1)
                if let targetWindow = reconciled[selIdx].window,
                   targetWindow !== previousSelectedWindow,
                   targetWindow.tabGroup != nil {
                    targetWindow.tabGroup?.selectedWindow = targetWindow
                }
            }
        }
    }

    /// Debounced (500 ms) layout save.
    func scheduleLayoutSave() {
        guard !isTerminating, !isSwitchingWorkspace, !isReconcilingExternalLayout else { return }
        NSObject.cancelPreviousPerformRequests(withTarget: self, selector: #selector(debouncedSave), object: nil)
        perform(#selector(debouncedSave), with: nil, afterDelay: 0.5)
    }

    @objc private func debouncedSave() {
        foldExtraWindows()
        saveLayoutNow()
    }

    /// Catches changes without a notification (e.g. tabs reordered by dragging).
    @objc func periodicSave() {
        if !isTerminating { saveLayoutNow() }
    }

    // MARK: - Appearance and themes

    func sendAppearance() {
        let dark = systemIsDark
        lastSentDark = dark
        Core.shared.send(object: ["SetAppearance": ["dark": dark]])
        for host in Core.shared.connectedRemotes { sendAppearance(to: host) }
    }

    /// Remote panes are drawn in this Mac's appearance too.
    func sendAppearance(to host: HostId) {
        Core.shared.send(object: ["SetAppearance": ["dark": systemIsDark]], host: host)
    }

    /// System light/dark switch: the daemon re-resolves colors (and broadcasts
    /// ConfigReloaded) when the theme follows the appearance.
    func appearanceChanged() {
        guard systemIsDark != lastSentDark else { return }
        sendAppearance()
        if config.followsAppearance {
            reloadConfig(notifyDaemon: false)
        }
    }

    /// Writes `colors.theme` through the daemon, which reloads every client. When the config
    /// cannot be written, the theme switches for this session only.
    @discardableResult
    func setTheme(_ spec: String) -> Bool {
        let resp = Core.shared.request(object: ["SetTheme": ["spec": spec]])
        // Saved: the reload that follows carries it. An error, no answer or anything else:
        // switch for this session only.
        if JSON.variant(resp)?.name == "Ok" {
            // The daemon's reload may have come first and still used the session's theme.
            if sessionTheme {
                sessionTheme = false
                _ = Core.shared.setSessionTheme(nil)
                reloadConfig(notifyDaemon: false)
            }
            return true
        }
        if let e = Core.shared.setSessionTheme(spec) {
            currentController?.content.focusedView?.showToast("Theme: \(e)", duration: 6)
            return false
        }
        sessionTheme = true
        reloadConfig(notifyDaemon: false)
        return true
    }

    // MARK: Theme picker

    /// Shows `name` in every window without saving it (nil: back to the configured theme).
    /// Only colors change, so this is cheap enough to follow the arrow keys.
    func previewTheme(_ name: String?) {
        if let name {
            if prePreviewTheme == nil {
                prePreviewTheme = config.theme
            }
            guard let json = Core.shared.previewTheme(name),
                  let t = JSON.decode(json) as? [String: Any] else { return }
            applyPreviewThemeJSON(t)
            return
        }
        let fallback = prePreviewTheme
        prePreviewTheme = nil
        if let json = Core.shared.previewTheme(nil),
           let t = JSON.decode(json) as? [String: Any] {
            applyPreviewThemeJSON(t)
        } else {
            let restored = fallback ?? AppConfig.load().theme
            applyPreviewThemeJSON(restored.jsonObject())
        }
    }

    /// Shows an in-memory `Theme` draft across every open pane without writing to disk (`nil`
    /// restores the active configured theme).
    func previewCustomTheme(_ draft: Theme?) {
        guard let draft else {
            let fallback = prePreviewTheme
            prePreviewTheme = nil
            if let raw = Core.shared.previewCustomTheme(nil),
               let t = JSON.decode(raw) as? [String: Any] {
                applyPreviewThemeJSON(t)
            } else if let json = Core.shared.previewTheme(nil),
                      let t = JSON.decode(json) as? [String: Any] {
                applyPreviewThemeJSON(t)
            } else {
                let restored = fallback ?? AppConfig.load().theme
                applyPreviewThemeJSON(restored.jsonObject())
            }
            return
        }
        if prePreviewTheme == nil {
            prePreviewTheme = config.theme
        }
        if let raw = Core.shared.previewCustomTheme(draft),
           let t = JSON.decode(raw) as? [String: Any] {
            applyPreviewThemeJSON(t)
        } else {
            applyPreviewThemeJSON(draft.jsonObject())
        }
    }

    /// Writes `draft` to `<config_dir>/themes/<name>.toml` atomically, reloads themes, and
    /// activates it as the configured theme. Returns an error string on failure.
    func saveAndSelectCustomTheme(_ draft: Theme) -> String? {
        if let err = Core.shared.saveCustomTheme(draft) {
            return err
        }
        prePreviewTheme = nil
        _ = Core.shared.previewCustomTheme(nil)
        ThemeCatalog.shared.invalidate(name: draft.name)
        ThemeCatalog.shared.update(theme: draft)
        config.themes = AppConfig.load().themes
        guard chooseTheme(draft.name) else {
            return "Could not activate custom theme '\(draft.name)'."
        }
        // Reload config quietly so `config.themes` includes the newly saved TOML and
        // `forceThemeReload` ensures icons/panes redraw even if overwriting the active theme.
        reloadConfig(notifyDaemon: false, showToast: false, forceThemeReload: true)
        return nil
    }

    private func applyPreviewThemeJSON(_ t: [String: Any]) {
        config.theme = Theme(json: t)
        configGeneration &+= 1
        for c in liveControllers {
            c.applyConfig()
            for tab in c.tabs {
                tab.appliedConfigGeneration = configGeneration
                for view in tab.content.views.values { view.needsRender = true }
            }
        }
        SettingsWindow.shared.applyTheme(config.theme, displayP3: config.displayP3)
        ThemeTweakerWindowController.shared.applyTheme(config.theme, displayP3: config.displayP3)
    }

    /// View > Theme > Browse Themes…: every theme in a filterable list. Moving through it shows
    /// each one live; Enter keeps it (saved like choosing it from the menu), Escape goes back.
    func showThemePicker() {
        let current = config.followsAppearance ? (config.theme.isDark ? config.themeDark : config.themeLight)
            : config.theme.name
        let items = config.themes.map { t in
            CommandPalette.Item(title: t.name,
                                detail: (t.dark ? "Dark" : "Light") + (t.own ? " · Thurm" : ""),
                                shortcut: t.name == current ? "current" : "",
                                preview: { [weak self] in self?.previewTheme(t.name) },
                                action: { [weak self] in
                                    guard let self else { return }
                                    // Saving reloads the config, which ends the preview.
                                    if !self.chooseTheme(t.name) { self.previewTheme(nil) }
                                })
        }
        let row = config.themes.firstIndex { $0.name == current } ?? 0
        CommandPalette.shared.show(items: items, over: currentController?.window,
                                   placeholder: "Search \(items.count) themes…",
                                   footer: "↑↓ preview · ↩ keep · esc cancel", initialRow: row,
                                   onCancel: { [weak self] in self?.previewTheme(nil) })
    }

    /// Picks `name`. When following the appearance, it replaces the half it belongs to.
    @discardableResult
    func chooseTheme(_ name: String) -> Bool {
        guard config.followsAppearance else {
            return setTheme(name)
        }
        let dark = config.themes.first { $0.name == name }?.dark ?? true
        let light = dark ? config.themeLight : name
        let darkName = dark ? name : config.themeDark
        return setTheme("light:\(light),dark:\(darkName)")
    }

    func toggleFollowAppearance() {
        if config.followsAppearance {
            setTheme(config.theme.name)
            return
        }
        let current = config.themeDark
        let isDark = config.themes.first { $0.name == current }?.dark ?? true
        let partner = SessionManager.themePartner(current, wantDark: !isDark)
        let light = isDark ? partner : current
        let dark = isDark ? current : partner
        setTheme("light:\(light),dark:\(dark)")
    }

    /// The light (or dark) sibling of a theme, for turning on "Match System Appearance".
    static func themePartner(_ name: String, wantDark: Bool) -> String {
        SessionStringLogic.themePartner(name, wantDark: wantDark)
    }

    // MARK: - Config, fonts, and sidebar settings

    func reloadConfig(notifyDaemon: Bool, showToast: Bool? = nil, forceThemeReload: Bool = false) {
        prePreviewTheme = nil
        if notifyDaemon {
            let epoch = Core.shared.connectionEpoch(for: localHost)
            Core.shared.requestAsync(object: "ReloadConfig", timeout: Core.mainThreadTimeout) { resp in
                guard Core.shared.connectionEpoch(for: localHost) == epoch else { return }
                if resp == nil {
                    tlog("ReloadConfig failed: daemon did not answer")
                    IrohService.shared.noteReloadFailure("Thurm's daemon did not answer.")
                } else if let dict = resp as? [String: Any], let err = dict["error"] as? String {
                    tlog("ReloadConfig failed: \(err)")
                    IrohService.shared.noteReloadFailure(err)
                } else {
                    IrohService.shared.refreshStatus()
                }
            }
        }
        let previousConfig = config
        config = AppConfig.load()
        config.loadWarnings += applyKeys()
        if let o = sidebarTabsOverride { config.sidebarTabs = o }
        if let o = activePaneBorderOverride { config.activePaneBorder = o }
        for (path, on) in sidebarListingOverride { config[keyPath: path] = on }
        if let h = sidebarHostOverride { config.sidebarHost = h.isEmpty ? nil : h }
        for (p, on) in sidebarUsageOverride {
            if on { config.sidebarUsage.insert(p) } else { config.sidebarUsage.remove(p) }
        }
        var impact = ConfigReloadImpact.diff(old: previousConfig, new: config)
        if forceThemeReload {
            impact = ConfigReloadImpact(
                invalidateFontShaper: impact.invalidateFontShaper,
                updatePaneMetrics: impact.updatePaneMetrics,
                invalidatePaneIcons: true,
                themeChanged: true
            )
        }
        applyConfigToUI(impact: impact)
        TodoStore.shared.bumpTheme()
        UsageLimits.shared.configChanged()
        Core.shared.reloadRemoteEngines()
        Remotes.shared.configChanged()
        Updater.shared.configChanged()
        TailscaleService.shared.configChanged()
        let quickError = QuickTerminal.shared.configChanged()
        let view = currentController?.content.focusedView
        let shouldShowToast = showToast ?? notifyDaemon
        if let err = config.loadError {
            view?.showToast("Config error: \(err)", duration: 8)
        } else if let err = quickError {
            view?.showToast(err, duration: 8)
        } else if let warning = config.warningSummary {
            view?.showToast(warning, duration: 8)
        } else if shouldShowToast {
            view?.showToast("Configuration reloaded")
        }
    }

    func applyConfigToUI(impact: ConfigReloadImpact = .all) {
        if impact.invalidateFontShaper {
            FontShaper.invalidateAll()
        }
        if impact.invalidatePaneIcons {
            PaneIcon.invalidateCache()
        }
        configGeneration &+= 1
        reconcileTabStyleMode()
        if impact.themeChanged || impact.invalidateFontShaper || impact.updatePaneMetrics {
            AgentStreamStore.shared.bumpThemeRevision()
        }
        for c in liveControllers {
            c.applyConfig()
            for tab in c.tabs {
                tab.appliedConfigGeneration = configGeneration
                if impact.updatePaneMetrics {
                    for view in tab.content.views.values {
                        view.metricsChanged()
                    }
                } else {
                    for view in tab.content.views.values {
                        if impact.themeChanged {
                            view.updateMarkedTextOverlay()
                        }
                        view.needsRender = true
                    }
                }
                tab.content.needsDisplay = true
            }
            c.updateTitle()
        }
        refreshSidebars()
        updateDockBadge()
        updateSecureInput()
        MenuBarController.shared.applyConfig(config)
        SettingsWindow.shared.applyTheme(config.theme, displayP3: config.displayP3)
        ThemeTweakerWindowController.shared.applyTheme(config.theme, displayP3: config.displayP3)
        SettingsWindow.shared.reload()
    }

    /// Converts multi-tab live windows cleanly between single-window hosted tabs
    /// (`sidebarTabs == true`) and native `NSWindowTabGroup` tabs (`sidebarTabs == false`)
    /// before `applyConfigToUI()` applies `applyTabStyle()` to every remaining window.
    private func reconcileTabStyleMode() {
        if config.sidebarTabs {
            var groups: [[TerminalWindowController]] = []
            for c in regularControllers where c.window != nil && !groups.contains(where: { $0.contains { $0 === c } }) {
                let g = group(of: c)
                if g.count > 1 { groups.append(g) }
            }
            guard !groups.isEmpty else { return }
            withWorkspaceSwitchBatch {
                for g in groups {
                    let selected = g.first { $0.window?.tabGroup?.selectedWindow === $0.window } ?? g[0]
                    let allTabs = g.flatMap(\.tabs).filter { !$0.isClosed }
                    let selIdx = allTabs.firstIndex { $0 === selected.selectedTab } ?? 0
                    for other in g where other !== selected {
                        other.markTabsTransferred()
                        other.window?.close()
                    }
                    selected.applyTabStyle()
                    selected.adoptHostedTabs(allTabs, selectedIndex: selIdx)
                    selected.window?.makeKeyAndOrderFront(nil)
                }
            }
        } else {
            for ws in workspaces { ws.invalidateCachedTabs() }
            let multi = regularControllers.filter { $0.tabs.count > 1 }
            guard !multi.isEmpty else { return }
            var syncedWindows: [TerminalWindow] = []
            withWorkspaceSwitchBatch {
                for c in multi {
                    let frame = c.window?.frame
                    let wsID = c.workspaceID
                    let (allTabs, selIdx) = c.keepOnlySelectedTab()
                    c.applyTabStyle()
                    guard let hostWindow = c.window else { continue }
                    // Tabs before `selIdx`: inserting each `.below` `hostWindow` preserves order
                    // `[t0, t1, ..., t_{selIdx-1}, sel]`.
                    for tab in allTabs[0..<selIdx] {
                        let nc = makeController(tabs: [tab], selectedIndex: 0, frame: frame)
                        nc.workspaceID = wsID
                        if let w = nc.window {
                            w.setFrame(hostWindow.frame, display: false)
                            hostWindow.addTabbedWindow(w, ordered: .below)
                        }
                    }
                    var anchor = hostWindow
                    if selIdx + 1 < allTabs.count {
                        for tab in allTabs[(selIdx + 1)...] {
                            let nc = makeController(tabs: [tab], selectedIndex: 0, frame: frame)
                            nc.workspaceID = wsID
                            if let w = nc.window {
                                w.setFrame(hostWindow.frame, display: false)
                                anchor.addTabbedWindow(w, ordered: .above)
                                anchor = w
                            }
                        }
                    }
                    hostWindow.tabGroup?.selectedWindow = hostWindow
                    hostWindow.makeKeyAndOrderFront(nil)
                    if let tw = hostWindow as? TerminalWindow { syncedWindows.append(tw) }
                }
            }
            for tw in syncedWindows { tw.finishWorkspaceSwitchSync() }
        }
    }

    func changeFontSize(by delta: CGFloat) {
        fontSizeOverride = SessionReconnectPolicy.nextFontSize(current: effectiveFontSize, delta: delta)
        applyConfigToUI()
    }

    func resetFontSize() {
        fontSizeOverride = nil
        applyConfigToUI()
    }

    /// Asks the target daemon (`explicitHost`, or the focused host when it provides `name`, else
    /// this Mac's daemon) to run action `name`. When running on the focused pane's daemon, passes
    /// that pane's id, selection, and pointed file; when running a local action while focused on a
    /// remote host, passes `no_pane = true` and `remote = focused.host`.
    func runUserCommand(_ name: String, args: String? = nil, host explicitHost: HostId? = nil) {
        let view = currentController?.content.focusedView
        let focused = currentController?.focusedPane
        let targetHost: HostId
        if let explicitHost {
            targetHost = explicitHost
        } else if let focused, focused.host != localHost, Extensions.shared.hasAction(name, on: focused.host) {
            targetHost = focused.host
        } else {
            targetHost = localHost
        }
        if Extensions.shared.isAvailable(for: targetHost) {
            let sameHost = focused.map { $0.host == targetHost } ?? false
            let paneId: UInt64? = sameHost ? focused?.id : nil
            let remoteMismatch = focused.map { $0.host != targetHost } ?? false
            var context: [String: Any] = [:]
            if sameHost, let view {
                if let text = view.selectedText() { context["selection"] = text }
                if let file = view.pointedFile() { context["file"] = file }
            } else if targetHost == localHost, let host = focused?.host, host != localHost {
                context["remote"] = host
            }
            Extensions.shared.run(name, args: args, pane: paneId, noPane: remoteMismatch,
                                  context: context, host: targetHost) { error in
                if let error { view?.showToast("\(name): \(error)", duration: 5) }
            }
            return
        }
        if targetHost != localHost {
            view?.showToast("\(name): \(targetHost) does not support plugin actions or is disconnected", duration: 5)
            return
        }
        var pane: Any = NSNull()
        if let focused, focused.host == localHost { pane = focused.id }
        Core.shared.requestAsync(object: ["RunCommand": ["name": name, "pane": pane]], timeout: 10) { resp in
            let error = (resp as? [String: Any]).flatMap { jsonString($0["error"]) }
                ?? (resp == nil ? "Thurm's daemon is not connected" : nil)
            if let error { view?.showToast("\(name): \(error)", duration: 5) }
        }
    }

    /// Applies `[keybindings]` and the Commands menu (the daemon's actions, or `[[commands]]`
    /// from an older daemon) to the menus; returns what could not be used.
    @discardableResult
    func applyKeys() -> [String] {
        let (keys, commands) = Extensions.shared.menuInput(keybindings: config.keybindings, commands: config.commands)
        let warnings = MainMenu.applyKeys(keys, commands: commands)
        KeySequenceRegistry.shared.reload(configKeybindings: config.keybindings, commands: config.commands)
        return warnings
    }

    func openConfigFile() {
        var path = config.configPath
        if path.isEmpty, let raw = thurm_config_path() {
            path = String(cString: raw)
            thurm_string_free(raw)
        }
        guard !path.isEmpty else { return }
        if !FileManager.default.fileExists(atPath: path) {
            _ = AppConfig.load() // writes the commented default config
        }
        let url = URL(fileURLWithPath: path)
        if !NSWorkspace.shared.open(url) {
            let textEdit = URL(fileURLWithPath: "/System/Applications/TextEdit.app")
            NSWorkspace.shared.open([url], withApplicationAt: textEdit,
                                    configuration: NSWorkspace.OpenConfiguration(), completionHandler: nil)
        }
    }

    // MARK: - Command palette

    /// Cached `SettingsDocument` keyed by `configGeneration` so opening the Command Palette or
    /// filtering settings never performs synchronous disk I/O per keystroke.
    func cachedSettingsDoc() -> SettingsDocument? {
        if let cached = cachedSettingsDocument, cachedSettingsDocGeneration == configGeneration {
            return cached
        }
        let raw = thurm_settings_json()
        let text = raw.map { String(cString: $0) } ?? ""
        if let raw { thurm_string_free(raw) }
        guard let doc = SettingsDocument(json: text) else { return cachedSettingsDocument }
        cachedSettingsDocument = doc
        cachedSettingsDocGeneration = configGeneration
        return doc
    }

    private func applyPaletteSetting(key: String, value: SettingPaletteValue) {
        if let err = Core.shared.setSetting(key, value: value.anyValue) {
            currentController?.content.focusedView?.showToast("\(key): \(err)", duration: 5)
            return
        }
        cachedSettingsDocGeneration = .max
    }

    static func browserPaletteItems(in content: TabContentView) -> [CommandPalette.Item] {
        let targets: [BrowserPaneController]
        if let focused = content.focusedBrowserController {
            targets = [focused]
        } else {
            targets = content.browserIds.compactMap { content.browserControllers[$0] }
        }
        let multi = targets.count > 1
        var items: [CommandPalette.Item] = []
        for browser in targets {
            let sid = browser.surfaceID
            let label = multi ? "Browser (\(sid))" : "Browser"
            let urlDetail = multi ? "\(sid) · \(browser.logicalURLString)" : browser.logicalURLString
            items.append(CommandPalette.Item(title: "\(label): Reload", detail: urlDetail) {
                browser.reload(hard: false)
            })
            items.append(CommandPalette.Item(title: "\(label): Hard Reload", detail: urlDetail) {
                browser.reload(hard: true)
            })
            items.append(CommandPalette.Item(title: "\(label): Focus Address Bar", detail: sid) {
                content.focusSurface(.browser(sid))
                browser.focusAddressBar()
            })
            items.append(CommandPalette.Item(title: "\(label): Toggle Console & Network", detail: sid) {
                content.focusSurface(.browser(sid))
                browser.toggleConsolePopover()
            })
            items.append(CommandPalette.Item(title: "\(label): Close Preview", detail: sid) {
                SessionManager.shared.userCloseBrowser(sid)
            })
        }
        return items
    }

    /// ⌘⇧P: every command of the main menu (as enabled for the front window, with its
    /// shortcut), action-unified Settings toggles/pickers, live Theme Tweaker, plus agent launch
    /// presets and forking the focused agent's session.
    func showCommandPalette() {
        var items = CommandPalette.menuCommands(NSApp.mainMenu)
        if let c = currentController {
            items.append(contentsOf: Self.browserPaletteItems(in: c.content))
        }
        if let c = currentController, let agent = panes[c.focusedPane]?.agent, agent.sessionId != nil {
            items.append(CommandPalette.Item(title: "Fork \(agent.name) Session", detail: "in a split") {
                SessionManager.shared.splitFocused(in: c, direction: .right, fork: true)
            })
        }
        items.append(CommandPalette.Item(
            title: "Customize Theme\u{2026}",
            detail: "Appearance \u{00B7} Live Theme Tweaker",
            searchText: "Customize Theme Live Theme Tweaker Colors Custom TOML",
            navigate: { SettingsWindow.shared.open(highlighting: "colors.theme") },
            action: { ThemeTweakerWindowController.shared.show() }
        ))
        if Core.shared.supportsProgramResumeV2() {
            items.append(CommandPalette.Item(
                title: "Program Resume\u{2026}",
                detail: "Inspect or run resumable commands from restored panes",
                searchText: "Program Resume Restore Command OSC 7577",
                navigate: { SettingsWindow.shared.open(highlighting: "session.resume_programs") },
                action: { [weak self] in
                    self?.showProgramResumePicker()
                }
            ))
        }
        items += remotePaletteItems()
        items += taskAndHandoffPaletteItems()
        for preset in presets(for: currentHost) {
            let name = preset.name
            let detail = preset.command.joined(separator: " ")
            items.append(CommandPalette.Item(title: "Launch \(name)", detail: detail) {
                SessionManager.shared.newTab(from: SessionManager.shared.currentController, preset: name)
            })
            items.append(CommandPalette.Item(title: "Launch \(name) in Split", detail: detail) {
                if let c = SessionManager.shared.currentController {
                    SessionManager.shared.splitFocused(in: c, direction: .right, preset: name)
                } else {
                    SessionManager.shared.newWindow(preset: name)
                }
            })
        }
        if let doc = cachedSettingsDoc() {
            for desc in SettingsPaletteActions.generate(from: doc) {
                switch desc.operation {
                case .setValue(let key, let value):
                    items.append(CommandPalette.Item(
                        title: desc.title,
                        detail: desc.detail,
                        searchText: desc.searchText,
                        shortcut: desc.shortcut,
                        navigate: { SettingsWindow.shared.open(highlighting: key) },
                        action: { [weak self] in
                            self?.applyPaletteSetting(key: key, value: value)
                        }
                    ))
                case .openInSettings(let key):
                    items.append(CommandPalette.Item(
                        title: desc.title,
                        detail: desc.detail,
                        searchText: desc.searchText,
                        shortcut: desc.shortcut,
                        navigate: { SettingsWindow.shared.open(highlighting: key) },
                        action: { SettingsWindow.shared.open(highlighting: key) }
                    ))
                }
            }
        }
        let blockHost: HostId = {
            guard let tab = currentController?.selectedTab else { return localHost }
            switch tab.content.focusedSurface {
            case .pane(let key):
                return key.host
            case .browser(let id):
                return tab.content.browserControllers[id]?.host
                    ?? tab.content.root.browsers.first(where: { $0.id == id })?.effectiveHost
                    ?? tab.content.floating.compactMap(\.browserSpec).first(where: { $0.id == id })?.effectiveHost
                    ?? tab.host
            case .pluginBlock(let key):
                return key.effectiveHost
            }
        }()
        for blockType in Extensions.shared.pluginBlockTypes(for: blockHost) {
            items.append(CommandPalette.Item(
                title: "New \(blockType.title) block",
                detail: blockType.plugin,
                searchText: "\(blockType.id) \(blockType.description ?? "") block plugin",
                action: {
                    Extensions.shared.openBlock(
                        host: blockHost,
                        plugin: blockType.plugin,
                        kind: blockType.id,
                        title: blockType.title
                    )
                }
            ))
        }
        CommandPalette.shared.show(items: items, over: currentController?.window,
                                   footer: "\u{21A9} run \u{00B7} \u{2318}, open setting")
    }

    /// View > Tabs in Sidebar: switch `window.tab_style` (every window follows). Saved to the
    /// config when it can be written; otherwise it switches for this session only.
    func toggleSidebarTabs() {
        let sidebar = !config.sidebarTabs
        let resp = Core.shared.request(object: ["SetSetting": ["key": "window.tab_style",
                                                               "value": sidebar ? "\"sidebar\"" : "\"native\""]])
        // Saved, the daemon answers with the config's path; the reload that follows carries it.
        // An error, no answer or anything else: switch for this session only.
        if JSON.variant(resp)?.name == "Text" {
            sidebarTabsOverride = nil
        } else {
            sidebarTabsOverride = sidebar
            config.sidebarTabs = sidebar
            applyConfigToUI()
        }
    }

    /// How the sidebar lists tabs (View > Group Tabs by Repository, Tabs from All Workspaces,
    /// Only Active Tabs, Compact Tabs, and the filter button next to the sidebar button): switch
    /// the setting `key` that `path` reads. Saved to the config when it can be written; otherwise
    /// it switches for this session only.
    func toggleSidebarListing(_ key: String, _ path: WritableKeyPath<AppConfig, Bool>) {
        let on = !config[keyPath: path]
        sidebarListingOverride[path] = toggleSetting(key, to: on)
        if sidebarListingOverride[path] != nil {
            config[keyPath: path] = on
            applyConfigToUI()
        }
    }

    /// View > Show Active Pane Border: switch `window.active_pane_border`, as
    /// `toggleSidebarListing`.
    func toggleActivePaneBorder() {
        let on = !config.activePaneBorder
        activePaneBorderOverride = toggleSetting("window.active_pane_border", to: on)
        if activePaneBorderOverride != nil {
            config.activePaneBorder = on
            applyConfigToUI()
        }
    }

    /// View > Usage Limits in Sidebar: switch `window.sidebar_usage_<provider>`, as
    /// `toggleSidebarListing`.
    func toggleSidebarUsage(_ provider: UsageProvider) {
        let on = !config.sidebarUsage.contains(provider)
        sidebarUsageOverride[provider] = toggleSetting("window.sidebar_usage_\(provider.rawValue)", to: on)
        if sidebarUsageOverride[provider] != nil {
            if on { config.sidebarUsage.insert(provider) } else { config.sidebarUsage.remove(provider) }
            applyConfigToUI()
            UsageLimits.shared.configChanged()
        }
    }

    /// Saves a switched setting. Saved, the daemon answers with the config's path and the reload
    /// that follows carries it (nil). An error, no answer or anything else: the value to keep for
    /// this session only.
    private func toggleSetting(_ key: String, to value: Bool) -> Bool? {
        let resp = Core.shared.request(object: ["SetSetting": ["key": key, "value": value ? "true" : "false"]])
        return JSON.variant(resp)?.name == "Text" ? nil : value
    }

    /// The sidebar's hosts button and View > Tabs by Host: whether the sidebar lists every
    /// host's tabs under the host, and the one host it narrows to (nil: every host). Saved as
    /// `toggleSidebarListing` saves.
    func setSidebarHosts(byHost: Bool, host: HostId?) {
        var changed = false
        if byHost != config.sidebarByHost {
            sidebarListingOverride[\.sidebarByHost] = toggleSetting("window.sidebar_by_host", to: byHost)
            if sidebarListingOverride[\.sidebarByHost] != nil {
                config.sidebarByHost = byHost
                changed = true
            }
        }
        if byHost, host != config.sidebarHost {
            let value = host ?? ""
            let resp = Core.shared.request(object: ["SetSetting": ["key": "window.sidebar_host",
                                                                   "value": Self.tomlString(value)]])
            sidebarHostOverride = JSON.variant(resp)?.name == "Text" ? nil : value
            if sidebarHostOverride != nil {
                config.sidebarHost = host
                changed = true
            }
        }
        if changed { applyConfigToUI() }
    }

    /// `s` as a TOML basic string, the value `SetSetting` parses: quotes, backslashes and
    /// control characters escaped, so any host name saves as itself.
    static func tomlString(_ s: String) -> String {
        SessionStringLogic.tomlString(s)
    }
}

/// Sidecar persistence for per-tab `muted` and `unread` flags in `UserDefaults` so restarts
/// preserve them even if the daemon re-serializes `Layout` without optional UI fields.
enum TabFlagPersistence {
    private static let mutedKey = "ThurmMutedTabPanes"
    private static let unreadKey = "ThurmUnreadTabPanes"

    private static func keyString(_ pane: PaneKey) -> String { "\(pane.host):\(pane.id)" }

    static func save(_ layout: Layout, defaults: UserDefaults = .standard) {
        let allTabs = layout.windows.flatMap(\.tabs) + layout.workspaces.flatMap(\.tabs)
        let muted = Array(Set(allTabs.filter { $0.muted == true }.flatMap(\.panes).map(keyString))).sorted()
        let unread = Array(Set(allTabs.filter { $0.unread == true }.flatMap(\.panes).map(keyString))).sorted()
        if (defaults.stringArray(forKey: mutedKey) ?? []) != muted {
            defaults.set(muted, forKey: mutedKey)
        }
        if (defaults.stringArray(forKey: unreadKey) ?? []) != unread {
            defaults.set(unread, forKey: unreadKey)
        }
    }

    static func applyingSavedFlags(to layout: Layout, defaults: UserDefaults = .standard) -> Layout {
        let muted = Set(defaults.stringArray(forKey: mutedKey) ?? [])
        let unread = Set(defaults.stringArray(forKey: unreadKey) ?? [])
        guard !muted.isEmpty || !unread.isEmpty else { return layout }
        func apply(_ tab: TabLayout) -> TabLayout {
            var copy = tab
            let keys = tab.panes.map(keyString)
            if copy.muted == nil && keys.contains(where: muted.contains) {
                copy.muted = true
            }
            if copy.unread == nil && keys.contains(where: unread.contains) {
                copy.unread = true
            }
            return copy
        }
        var out = layout
        for i in out.windows.indices {
            out.windows[i].tabs = out.windows[i].tabs.map(apply)
        }
        for i in out.workspaces.indices {
            out.workspaces[i].tabs = out.workspaces[i].tabs.map(apply)
        }
        return out
    }
}
