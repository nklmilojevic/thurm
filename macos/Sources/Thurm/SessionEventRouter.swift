import AppKit

extension SessionManager {
    // MARK: - Events

    func coreDidReceiveEvent(_ name: String, payload: Any?, host: HostId) {
        guard !isTerminating else { return }
        let dict = payload as? [String: Any]
        let key = jsonUInt64(dict?["pane"]).map { PaneKey(host, $0) }
        switch name {
        case "PaneInfo", "PaneActivity", "PaneTitles", "PaneIdentity":
            if let info = PaneInfo(json: payload, host: host) { paneInfoUpdated(info) }
        case "PaneExited":
            if let id = key {
                Notifications.shared.withdraw(pane: id)
                PendingPermissionStore.shared.evictPane(id)
                panes[id]?.alive = false
                notePaneExited(id, code: jsonInt(dict?["code"]))
                updateDockBadge()
                HandoffCoordinator.shared.refreshFromSession()
            }
        case "PaneClosed":
            if let id = key {
                PendingPermissionStore.shared.evictPane(id)
                PostRebootResumeBannerStore.shared.clearPane(id)
                Extensions.shared.clearLenses(for: id)
                handlePaneClosed(id, eventSequence: Core.shared.dispatchingEventSequence)
            }
        case "TailscaleStatusChanged":
            if host == localHost { TailscaleService.shared.update(payload) }
        case "PaneRead":
            // Read here or on a phone: off the Dock badge and out of Notification Center.
            if let id = key {
                Notifications.shared.withdraw(pane: id)
                seenAlerts.insert(id)
                updateDockBadge()
            }
        case "Bell":
            if let id = key {
                let effects = SessionNotificationPolicy.bellEffects(
                    appActive: NSApp.isActive,
                    paneFocused: isPaneFocused(id),
                    tabMuted: isPaneMuted(id)
                )
                if effects.flash { view(for: id)?.flash() }
                if effects.requestAttention {
                    NSApp.requestUserAttention(.informationalRequest)
                }
                if effects.tabAttention {
                    NotificationCenter.default.post(name: .tabAttention, object: controller(for: id)?.window)
                }
            }
        case "Notify":
            if let id = key {
                var title = jsonString(dict?["title"]) ?? "Thurm"
                if id.isRemote { title = "\(host) · \(title)" }
                let body = jsonString(dict?["body"]) ?? ""
                let permission = jsonUInt64(dict?["permission"])
                let request = jsonString(dict?["request"])
                let sound = jsonString(dict?["sound"]) ?? "default"
                let escalated = jsonBool(dict?["escalated"]) ?? false
                let policyRule = jsonString(dict?["policy_rule"])
                if let permission {
                    PendingPermissionStore.shared.recordNotifyPrompt(
                        pane: id,
                        title: title,
                        body: body,
                        permission: permission,
                        request: request
                    )
                }
                AgentStreamStore.shared.recordNotifyPrompt(
                    pane: id,
                    title: title,
                    body: body,
                    permission: permission,
                    request: request
                )
                if SessionNotificationPolicy.shouldPostNotification(
                    enabled: config.notificationsEnabled,
                    appActive: NSApp.isActive,
                    paneFocused: isPaneFocused(id),
                    tabMuted: isPaneMuted(id)
                ) {
                    Notifications.shared.post(pane: id, title: title, body: body,
                                              sound: sound,
                                              permission: permission,
                                              escalated: escalated,
                                              policyRule: policyRule)
                }
            }
        case "PolicyAuditAdded":
            if host == localHost {
                PolicyAuditFeedStore.shared.recordLiveEvent(payload)
            }
        case "ClipboardStore":
            // The user's own selection always; a program's OSC 52 write per the Mac's policy.
            let isUser = jsonBool(dict?["user"]) == true
            if let text = jsonString(dict?["text"]),
               isUser || Remotes.shared.clipboardWriteAllowed(host) {
                PasteboardCache.shared.writeString(text)
                if isUser, let id = key {
                    view(for: id)?.triggerCopyPulse()
                }
            }
        case "ClipboardSpoolReady":
            if let id = key,
               let blobId = jsonUInt64(dict?["id"]),
               let bytes = jsonUInt64(dict?["bytes"]) {
                clipboardSpool.handleSpoolReady(
                    id,
                    id: blobId,
                    bytes: bytes,
                    inline: jsonString(dict?["inline"])
                )
            }
        case "ClipboardWrite":
            if let key, let id = jsonUInt64(dict?["id"]) {
                Remotes.shared.clipboardWrite(key, id: id, text: jsonString(dict?["text"]))
            }
        case "ClipboardRequest":
            if let id = key { Remotes.shared.clipboardRequest(id) }
        case "PortsChanged":
            remotePortsChanged(dict, host: host)
        case "ClipboardQuery":
            if let key, let id = jsonUInt64(dict?["id"]), let mime = jsonString(dict?["mime"]) {
                Remotes.shared.clipboardQuery(key, id: id, mime: mime)
            }
        case "Ui":
            handleUi(payload, host: host)
        case "LayoutChanged":
            if host == localHost {
                handleExternalLayoutChanged()
            } else {
                handleExternalRemoteLayoutChanged(host: host)
            }
        case "Ext":
            if let dict { Extensions.shared.handle(dict, host: host) }
        case "ConfigReloaded":
            // A remote daemon's config is its own business.
            if host == localHost {
                reloadConfig(notifyDaemon: false)
                IrohService.shared.refreshStatus()
            }
        case "TodoChanged":
            TodoStore.shared.applyEvent(payload, host: host)
        case "AgentStream", "AgentStreamV2":
            AgentStreamStore.shared.applyEvent(name: name, payload: payload, host: host)
        case "ShareControlRequested":
            if host == localHost {
                ShareApprovalCoordinator.shared.handleControlRequested(payload, host: host)
            }
        case "ShareControlUpdated":
            if host == localHost {
                ShareApprovalCoordinator.shared.handleControlUpdated(payload, host: host)
            }
        case "ShareRevoked":
            if host == localHost {
                ShareApprovalCoordinator.shared.handleShareRevoked(payload, host: host)
            }
        case "Disconnected":
            PostRebootResumeBannerStore.shared.clearHost(host)
            if host == localHost {
                ShareApprovalCoordinator.shared.handleDisconnect(host: host)
            }
            handleDisconnect(host: host)
        default:
            // Attach / Output / Resized are consumed by the Rust core.
            break
        }
    }

    func paneInfoUpdated(_ info: PaneInfo) {
        let key = info.key
        let old = panes[key]
        // A dead pane we no longer know: an older daemon's last word after PaneClosed. Kept,
        // its agent would hold the Dock badge with no tab to read it in.
        let liveTab = tab(for: key)
        let plan = SessionPaneUpdatePlan.plan(
            old: old,
            new: info,
            hasLiveTab: liveTab != nil,
            isSelectedTab: liveTab?.isSelected == true,
            sidebarAllWorkspaces: config.sidebarAllWorkspaces,
            sidebarByHost: config.sidebarByHost,
            sidebarActiveOnly: config.sidebarActiveOnly,
            isFocused: (old == nil && !info.alive) ? false : isPaneFocused(key),
            iconChanged: PaneIcon(old) != PaneIcon(info),
            isMuted: isPaneMuted(key)
        )
        if plan.shouldIgnore { return }
        panes[key] = info
        PendingPermissionStore.shared.syncPaneInfo(info)
        AgentPromptQueue.shared.handlePaneInfoUpdated(info)
        AgentStreamStore.shared.notePaneInfoUpdated(info)
        var needsSidebarRefresh = plan.needsFullSidebarRefresh
        if let t = liveTab {
            if plan.shownProgressChanged { t.content.views[key]?.setProgress(plan.shownProgress) }
            if plan.shouldUpdateSelectedTitle { t.windowController?.updateTitle() }
            t.content.syncAgentChatMode(for: key, info: info)
            t.content.views[key]?.updatePermissionDockOverlay()
            if plan.shouldRefreshHeadersAndToast {
                t.content.refreshHeaders()
                t.content.views[key]?.maybeShowRestoredToast()
            }
        }
        // A handoff's agent finished or asks for something: bring its commits back.
        if plan.agentSettled { Remotes.shared.agentSettled(key) }
        if plan.shouldPostDoneAttention {
            NotificationCenter.default.post(name: .tabAttention, object: controller(for: key)?.window)
        }
        // A new state, message, or permission prompt is unread again.
        if plan.shouldClearSeenAlert { seenAlerts.remove(key) }
        // Answered, or retired by keys typed in the pane: its buttons would do nothing.
        if plan.shouldWithdrawPermission { Notifications.shared.withdrawPermission(pane: key) }
        if plan.shouldRequestUserAttention { NSApp.requestUserAttention(.informationalRequest) }
        updateDockBadge()
        // High-frequency OSC 9;4 progress-only ticks update sidebar progress bars in place so
        // they never trigger full `buildGroups` + outline reloads. When All Workspaces or By Host
        // is enabled, non-progress updates on parked/hidden workspaces still refresh the sidebar.
        if plan.shouldAttemptInPlaceSidebarProgress {
            for c in liveControllers {
                if let sidebar = c.sidebar, !sidebar.updateProgress(for: key) {
                    needsSidebarRefresh = true
                }
            }
        }
        if needsSidebarRefresh { refreshSidebars() }
        // Progress, git, the directory or the program: only the card shows those.
        TabHoverCard.shared.refresh()
        if plan.shouldUpdateSecureInput { updateSecureInput() }
        // Not at launch (no `old`): those agents were where they are when the app quit.
        if plan.agentJustStarted { agentStarted(key) }
    }

    /// Commands sent by the `thurm` CLI through a daemon (`host`'s: its pane ids).
    func swapPanes(_ a: PaneKey, _ b: PaneKey) {
        guard a != b, let ta = tab(for: a), let tb = tab(for: b) else { return }
        if ta === tb {
            ta.content.swap(a, b)
        } else {
            let history = tabHistory
            ta.content.replace(a, with: b)
            tb.content.replace(b, with: a)
            tabHistory = history
            tabHistory.swapPanes(a, b)
            // Each pane's old view let go of it after its new one took it.
            ta.content.views[b]?.resubscribe()
            tb.content.views[a]?.resubscribe()
            if ta.isSelected { ta.windowController?.updateTitle() }
            if tb.isSelected { tb.windowController?.updateTitle() }
            focusChanged()
        }
        scheduleLayoutSave()
    }

    private func handleUi(_ payload: Any?, host daemon: HostId) {
        guard let v = JSON.variant(payload), let d = v.payload as? [String: Any] else { return }
        let key = { (field: String) in jsonUInt64(d[field]).map { PaneKey(daemon, $0) } }
        switch v.name {
        case "OpenLayout":
            guard let requestID = jsonUInt64(d["request_id"]) else { return }
            var failure: String? = "the desktop could not install the layout"
            defer {
                Core.shared.send(object: ["LayoutApplied": [
                    "request_id": requestID,
                    "error": failure.map { $0 as Any } ?? NSNull()
                ]], host: daemon)
            }
            guard let json = jsonString(d["json"]), let data = json.data(using: .utf8),
                  var tab = try? JSONDecoder().decode(TabLayout.self, from: data) else { return }
            func onHost(_ node: LayoutNode) -> LayoutNode {
                switch node {
                case .pane(let pane): return .pane(PaneKey(daemon, pane.id))
                case .browser(var spec):
                    if daemon != localHost && spec.host == nil { spec.host = daemon }
                    return .browser(spec)
                case .pluginBlock(var spec):
                    if daemon != localHost && spec.host == nil { spec.host = daemon }
                    return .pluginBlock(spec)
                case .split(let dir, let ratio, let first, let second):
                    return .split(dir: dir, ratio: ratio, first: onHost(first), second: onHost(second))
                }
            }
            tab.root = onHost(tab.root)
            if daemon != localHost, let floatingBrowsers = tab.floatingBrowsers {
                tab.floatingBrowsers = floatingBrowsers.map { card in
                    var next = card
                    if next.host == nil { next.host = daemon }
                    return next
                }
            }
            if daemon != localHost, let floatingPluginBlocks = tab.floatingPluginBlocks {
                tab.floatingPluginBlocks = floatingPluginBlocks.map { card in
                    var next = card
                    if next.host == nil { next.host = daemon }
                    return next
                }
            }
            guard let sanitized = tab.sanitizingBrowsers() else {
                failure = "invalid browser layout"
                return
            }
            tab = sanitized
            let moved = Set(tab.root.panes)
            for pane in tab.root.panes {
                guard let info = fetchPaneInfo(pane) else {
                    failure = "a layout pane no longer exists"
                    return
                }
                panes[pane] = info
            }
            guard JSON.variant(Core.shared.request(object: ["CommitLayout": [
                "request_id": requestID
            ]], host: daemon))?.name == "Ok" else {
                failure = "layout was cancelled before installation"
                return
            }
            var emptied: [TabItem] = []
            for pane in tab.root.panes {
                if let t = self.tab(for: pane) {
                    if t.content.remove(pane: pane) {
                        emptied.append(t)
                    } else if t.isSelected {
                        t.windowController?.updateTitle()
                    }
                }
            }
            for ws in workspaces {
                ws.retainHiddenPanes { !moved.contains($0) }
            }
            for pane in moved {
                hiddenTabInspectorByPane.removeValue(forKey: pane)
            }
            let hadPluginBlocks = !(tab.floatingPluginBlocks ?? []).isEmpty
                || tab.focusedPluginBlock != nil
                || tab.zoomedPluginBlock != nil
            let ws = makeWorkspace(name: tab.title, host: daemon)
            ws.hiddenTabs = [tab]
            openWorkspaceInNewWindow(ws)
            if hadPluginBlocks,
               let opened = controllerShowing(ws)?.selectedTab {
                opened.content.applyLayout(tab)
            }
            // Open the new window before closing an empty last window.
            for t in emptied {
                guard let c = t.windowController else { continue }
                if c.usesSingleWindowTabs && c.tabs.count > 1 {
                    _ = c.removeTab(t, detach: true)
                } else {
                    c.closingWithoutConfirmation = true
                    c.window?.close()
                }
            }
            saveLayoutNow()
            if tab.root.panes.allSatisfy({ self.tab(for: $0)?.workspaceID == ws.id }) {
                failure = nil
            }
        case "NewTab":
            guard let pane = key("pane") else { return }
            let ownWorkspace = jsonBool(d["new_window"]) ?? false
            if let t = tab(for: pane), let c = t.windowController {
                // Adopted while the app started (this command launched it): `--window` still
                // gets its own workspace, unless that would leave the window without a tab.
                if ownWorkspace, t.content.paneIds.count == 1, windowTabs(of: c).count > 1 {
                    moveTabToNewWorkspace(t)
                    saveLayoutNow()
                } else {
                    focusPane(pane, activate: true)
                }
                return
            }
            if hiddenTabLocation(for: pane) != nil {
                focusPane(pane, activate: true)
                saveLayoutNow()
                return
            }
            if panes[pane] == nil, let info = fetchPaneInfo(pane) { panes[pane] = info }
            // Launched by this command, the app may have adopted the pane as an orphan already:
            // it moves to where the command says.
            takeHiddenTab(pane)
            if ownWorkspace {
                // `thurm new-tab --window`: its own workspace, in the background (Thurm stays
                // where it is too).
                newWindow(pane: pane, background: true)
            } else {
                // `thurm handoff` opened it: tag and group it.
                newTab(from: currentController, pane: pane,
                       handoff: Remotes.shared.handoff(host: daemon, pane: pane.id)?.id)
                NSApp.activate()
            }
            saveLayoutNow()
        case "Split":
            guard let pane = key("pane") else { return }
            if tab(for: pane) != nil || hiddenTabLocation(for: pane) != nil {
                focusPane(pane, activate: true)
                saveLayoutNow()
                return
            }
            if panes[pane] == nil, let info = fetchPaneInfo(pane) { panes[pane] = info }
            let dir = SplitDirName(rawValue: jsonString(d["dir"]) ?? "right") ?? .right
            let target = key("target")
            if let target {
                if let host = tab(for: target) {
                    host.content.split(target: target, newPane: pane, direction: dir)
                } else if let (ws, idx) = hiddenTabLocation(for: target) {
                    splitHiddenTab(in: ws, at: idx, target: target, newPane: pane, direction: dir)
                } else {
                    newTab(from: currentRegularController, pane: pane)
                }
            } else if let host = currentRegularController?.host == daemon ? currentRegularController?.selectedTab : nil {
                host.content.split(target: nil, newPane: pane, direction: dir)
            } else {
                newTab(from: currentRegularController, pane: pane)
            }
            saveLayoutNow()
        case "Focus":
            if let pane = key("pane") { focusPane(pane, activate: true) }
        case "Equalize":
            if let pane = key("pane") {
                if let t = tab(for: pane) {
                    t.content.equalize()
                    saveLayoutNow()
                } else if let (ws, idx) = hiddenTabLocation(for: pane) {
                    equalizeHiddenTab(in: ws, at: idx)
                    saveLayoutNow()
                }
            }
        case "Scroll":
            // The viewport lives in the app's copy of the terminal.
            if let pane = key("pane"), let scroll = d["scroll"] {
                Core.shared.send(object: ["Scroll": ["pane": pane.number, "scroll": scroll]], host: daemon)
            }
        case "SetTabTitle":
            if let pane = key("pane") {
                let title = jsonString(d["title"])
                if let t = tab(for: pane) {
                    t.titleOverride = (title?.isEmpty ?? true) ? nil : title
                    saveLayoutNow()
                } else if let (ws, idx) = hiddenTabLocation(for: pane) {
                    setHiddenTabTitle(in: ws, at: idx, title: title)
                    saveLayoutNow()
                }
            }
        case "RenameWorkspace":
            let name = (jsonString(d["name"]) ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
            if let pane = key("pane"), !name.isEmpty, let ws = workspace(containing: pane) {
                ws.name = name
                refreshSidebars()
                saveLayoutNow()
            }
        case "Open":
            // `thurm new-tab` / `split` with options (`--background`, `--size`).
            guard let pane = key("pane") else { return }
            let background = jsonBool(d["background"]) ?? false
            if tab(for: pane) != nil || hiddenTabLocation(for: pane) != nil {
                if !background { focusPane(pane, activate: true) }
                saveLayoutNow()
                return
            }
            if panes[pane] == nil, let info = fetchPaneInfo(pane) { panes[pane] = info }
            takeHiddenTab(pane)
            let share = jsonUInt64(d["percent"]).map { CGFloat(min(99, max(1, $0))) / 100 }
            if let dir = jsonString(d["split"]).flatMap(SplitDirName.init(rawValue:)) {
                let target = key("target")
                if let target {
                    if let host = tab(for: target) {
                        host.content.split(target: target, newPane: pane, direction: dir, share: share,
                                           takeFocus: !background)
                    } else if let (ws, idx) = hiddenTabLocation(for: target) {
                        splitHiddenTab(in: ws, at: idx, target: target, newPane: pane, direction: dir,
                                       share: share, takeFocus: !background)
                        if !background { focusPane(pane, activate: false) }
                    } else {
                        newTab(from: currentRegularController, pane: pane, background: background)
                    }
                } else if let host = currentRegularController?.host == daemon ? currentRegularController?.selectedTab : nil {
                    host.content.split(target: nil, newPane: pane, direction: dir, share: share,
                                       takeFocus: !background)
                } else {
                    newTab(from: currentRegularController, pane: pane, background: background)
                }
            } else if jsonBool(d["new_window"]) ?? false {
                newWindow(pane: pane, background: true)
            } else {
                newCommandTab(pane, target: key("target"), background: background)
            }
            saveLayoutNow()
            if !background { NSApp.activate() }
        case "Zoom":
            if let pane = key("pane") {
                if let t = tab(for: pane) {
                    t.content.zoom(pane, jsonBool(d["zoom"]))
                    saveLayoutNow()
                } else if let (ws, idx) = hiddenTabLocation(for: pane) {
                    zoomHiddenTab(in: ws, at: idx, pane: pane, on: jsonBool(d["zoom"]))
                    saveLayoutNow()
                }
            }
        case "MovePane":
            guard let pane = key("pane"), let target = key("target"), pane != target,
                  let from = tab(for: pane), let to = tab(for: target),
                  !from.isQuick, !to.isQuick,
                  let dir = SplitDirName(rawValue: jsonString(d["dir"]) ?? "right") else { return }
            let share = jsonUInt64(d["percent"]).map { CGFloat(min(99, max(1, $0))) / 100 }
            if from === to {
                to.content.move(pane, nextTo: target, direction: dir, share: share)
            } else {
                // Out of its tab first, so its view there lets go of the pane before the new one
                // takes it; an emptied tab closes once the pane is in its new place.
                let emptied = from.content.remove(pane: pane)
                to.content.split(target: target, newPane: pane, direction: dir, share: share, takeFocus: false)
                if to.isSelected { to.windowController?.updateTitle() }
                if emptied, let fc = from.windowController {
                    if fc.usesSingleWindowTabs && fc.tabs.count > 1 {
                        _ = fc.removeTab(from, detach: true)
                    } else {
                        fc.closingWithoutConfirmation = true
                        fc.window?.close()
                    }
                } else if from.isSelected {
                    from.windowController?.updateTitle()
                }
                focusChanged()
            }
            saveLayoutNow()
        case "AgentWall":
            if let pane = key("pane"), let c = controller(for: pane) {
                toggleAgentWall(in: c, on: jsonBool(d["on"]))
                saveLayoutNow()
            }
        case "Float":
            guard let pane = key("pane") else { return }
            if let t = tab(for: pane), !t.isQuick || t.content.isFloating(pane) {
                t.content.setFloating(pane, jsonBool(d["on"]))
                saveLayoutNow()
            } else if let (ws, idx) = hiddenTabLocation(for: pane) {
                floatHiddenTab(in: ws, at: idx, pane: pane, on: jsonBool(d["on"]))
                saveLayoutNow()
            }
        case "OpenFloating", "OpenFloatingAt":
            // `thurm new-float`, with `--frame` or `--cells` for `OpenFloatingAt`.
            guard let pane = key("pane") else { return }
            let background = jsonBool(d["background"]) ?? false
            let place = FloatPlace(json: d["place"])
            if let t = tab(for: pane) {
                if let place, !t.isQuick { t.content.placeFloating(pane, at: place) }
                if !background { focusPane(pane, activate: true) }
                saveLayoutNow()
                return
            }
            if let (ws, idx) = hiddenTabLocation(for: pane) {
                if let place { placeHiddenTab(in: ws, at: idx, pane: pane, place: place) }
                if !background { focusPane(pane, activate: true) }
                saveLayoutNow()
                return
            }
            if panes[pane] == nil, let info = fetchPaneInfo(pane) { panes[pane] = info }
            takeHiddenTab(pane)
            // Placed in cells, it goes on the tab of the pane it counts from.
            var anchor: UInt64? = nil
            if case let .cells(a, _, _, _) = place { anchor = a }
            let targetKey = anchor.map { PaneKey(daemon, $0) } ?? key("target")
            if let host = targetKey.flatMap({ tab(for: $0) })
                ?? (targetKey == nil && currentRegularController?.host == daemon ? currentRegularController?.selectedTab : nil),
               !host.isQuick, let hc = host.windowController {
                host.content.addNewFloating(pane, place: place, takeFocus: !background)
                if host.isSelected { hc.updateTitle() } else { refreshSidebars() }
                if !background {
                    if hc.usesSingleWindowTabs && !host.isSelected { hc.selectTab(host, focus: false) }
                    hc.window?.makeKeyAndOrderFront(nil)
                }
            } else if let targetKey, let (ws, idx) = hiddenTabLocation(for: targetKey) {
                openFloatingInHiddenTab(in: ws, at: idx, pane: pane, place: place,
                                        takeFocus: !background, minimized: false)
                if !background { focusPane(pane, activate: false) }
            } else {
                newTab(from: currentRegularController, pane: pane, background: background)
            }
            saveLayoutNow()
            if !background { NSApp.activate() }
        case "OpenFloatingMinimized":
            // `thurm new-float --minimized`: a chip from the start, that never takes the focus.
            guard let pane = key("pane") else { return }
            let place = FloatPlace(json: d["place"])
            if let t = tab(for: pane) {
                if !t.isQuick { t.content.minimize(pane, true, at: place) }
                saveLayoutNow()
                return
            }
            if let (ws, idx) = hiddenTabLocation(for: pane) {
                minimizeHiddenTab(in: ws, at: idx, pane: pane, minimized: true, place: place)
                saveLayoutNow()
                return
            }
            if panes[pane] == nil, let info = fetchPaneInfo(pane) { panes[pane] = info }
            takeHiddenTab(pane)
            var anchor: UInt64? = nil
            if case let .cells(a, _, _, _) = place { anchor = a }
            let targetKey = anchor.map { PaneKey(daemon, $0) } ?? key("target")
            if let host = targetKey.flatMap({ tab(for: $0) })
                ?? (targetKey == nil && currentRegularController?.host == daemon ? currentRegularController?.selectedTab : nil),
               !host.isQuick {
                host.content.addNewFloating(pane, place: place, takeFocus: false, minimized: true)
                if host.isSelected { host.windowController?.updateTitle() } else { refreshSidebars() }
            } else if let targetKey, let (ws, idx) = hiddenTabLocation(for: targetKey) {
                openFloatingInHiddenTab(in: ws, at: idx, pane: pane, place: place,
                                        takeFocus: false, minimized: true)
            } else {
                newTab(from: currentRegularController, pane: pane, background: true)
            }
            saveLayoutNow()
        case "MinimizeFloating":
            // `thurm float --minimize/--restore`.
            guard let pane = key("pane") else { return }
            let minimized = jsonBool(d["minimized"]) ?? true
            let place = FloatPlace(json: d["place"])
            if let t = tab(for: pane), !t.isQuick || t.content.isFloating(pane) {
                t.content.minimize(pane, minimized, at: place)
                saveLayoutNow()
            } else if let (ws, idx) = hiddenTabLocation(for: pane) {
                minimizeHiddenTab(in: ws, at: idx, pane: pane, minimized: minimized, place: place)
                saveLayoutNow()
            }
        case "PlaceFloating":
            // `thurm float --frame/--cells`.
            guard let pane = key("pane"), let place = FloatPlace(json: d["place"]) else { return }
            if let t = tab(for: pane), !t.isQuick {
                t.content.placeFloating(pane, at: place)
                saveLayoutNow()
            } else if let (ws, idx) = hiddenTabLocation(for: pane) {
                placeHiddenTab(in: ws, at: idx, pane: pane, place: place)
                saveLayoutNow()
            }
        case "SwapPanes":
            guard let a = key("a"), let b = key("b") else { return }
            swapPanes(a, b)
            saveLayoutNow()
        case "TodoInspector":
            let pane = key("pane")
            let list = TodoListKey.decode(d["list"])
            let open = jsonBool(d["open"])
            let hostForList = list != nil ? daemon : nil
            guard let pane else {
                guard let controller = currentRegularController ?? controllers.first(where: { !$0.isQuick }) else { return }
                controller.setTodoInspector(open: open, list: list, host: hostForList)
                return
            }
            if let targetTab = tab(for: pane) {
                if let controller = targetTab.windowController {
                    controller.setTodoInspector(open: open, list: list, host: hostForList, for: targetTab)
                } else {
                    targetTab.applyTodoInspectorCommand(open: open, list: list, host: hostForList)
                }
                return
            }
            if let cachedTab = workspaces.compactMap(\.cachedTabs).joined().first(where: { $0.content.views[pane] != nil }) {
                cachedTab.applyTodoInspectorCommand(open: open, list: list, host: hostForList)
                return
            }
            if let (ws, idx) = hiddenTabLocation(for: pane), ws.hiddenTabs.indices.contains(idx) {
                let hiddenPanes = ws.hiddenTabs[idx].panes
                var state = hiddenPanes.compactMap { self.hiddenTabInspectorByPane[$0] }.first ?? TabInspectorState()
                state.applyTodoCommand(open: open, list: list, host: hostForList)
                storePendingHiddenTabInspector(state, for: hiddenPanes)
            }
        case "BrowserOpen", "BrowserNavigate", "BrowserClose":
            BrowserManager.shared.handleUiCommand(v.name, payload: d, sourceHost: daemon)
        case "MoveToNewTab":
            guard let pane = key("pane") else { return }
            let target = key("target")
            let background = jsonBool(d["background"]) ?? false
            if let from = tab(for: pane) {
                guard !from.isQuick else { return }
                if from.content.paneIds.count <= 1 {
                    if !background { focusPane(pane, activate: true) }
                    saveLayoutNow()
                    return
                }
                // Resolve destination controller before mutating `from` (target commonly equals pane).
                let hostController = target.flatMap { tab(for: $0)?.windowController } ?? from.windowController
                _ = from.content.remove(pane: pane)
                if from.isSelected { from.windowController?.updateTitle() }
                newTab(from: hostController ?? currentRegularController, pane: pane, background: background)
                saveLayoutNow()
            } else if let (ws, idx) = hiddenTabLocation(for: pane) {
                moveHiddenTabPaneToNewTab(in: ws, at: idx, pane: pane, background: background)
                saveLayoutNow()
            }
        case "ResizeSplit":
            guard let pane = key("pane"),
                  let dir = jsonString(d["dir"]).flatMap(SplitDirName.init(rawValue:)) else { return }
            let deltaCells = jsonInt(d["delta_cells"]) ?? 0
            let targetCells = jsonInt(d["target_cells"])
            if let t = tab(for: pane) {
                t.content.resizePane(pane, dir: dir, deltaCells: deltaCells, targetCells: targetCells)
                saveLayoutNow()
            } else if let (ws, idx) = hiddenTabLocation(for: pane) {
                resizeSplitHiddenTab(in: ws, at: idx, pane: pane, dir: dir, deltaCells: deltaCells, targetCells: targetCells)
                saveLayoutNow()
            }
        case "MovePaneToEdge":
            guard let pane = key("pane"),
                  let dir = jsonString(d["dir"]).flatMap(SplitDirName.init(rawValue:)) else { return }
            if let t = tab(for: pane), !t.isQuick {
                t.content.moveToEdge(pane, dir)
                saveLayoutNow()
            } else if let (ws, idx) = hiddenTabLocation(for: pane) {
                movePaneToEdgeHiddenTab(in: ws, at: idx, pane: pane, dir: dir)
                saveLayoutNow()
            }
        default:
            tlog("unknown UI command \(v.name)")
        }
    }

    private func moveHiddenTabPaneToNewTab(in ws: Workspace, at index: Int, pane: PaneKey, background: Bool) {
        let tabPaneCount: Int
        if let cached = ws.cachedTabs, cached.indices.contains(index) {
            tabPaneCount = cached[index].content.paneIds.count
        } else if ws.hiddenTabs.indices.contains(index) {
            tabPaneCount = ws.hiddenTabs[index].panes.count
        } else {
            return
        }
        guard tabPaneCount > 1 else {
            if !background { focusPane(pane, activate: true) }
            return
        }
        hiddenTabInspectorByPane.removeValue(forKey: pane)
        mutateHiddenTab(in: ws, at: index, cachedAction: { tab in
            _ = tab.content.remove(pane: pane)
        }, layoutAction: { tab in
            var floating = tab.floating ?? []
            var removedFromFloating = false
            if let fi = floating.firstIndex(where: { $0.pane == pane }) {
                floating.remove(at: fi)
                removedFromFloating = true
            }
            if !removedFromFloating {
                var nextRoot = SplitNode(layout: tab.root).removing(pane)
                    ?? floating.popLast().map { SplitNode.leaf($0.pane) }
                if config.autoBalance, let r = nextRoot {
                    nextRoot = r.equalized()
                }
                if let nextRoot {
                    tab.root = nextRoot.layoutNode
                }
            }
            tab.floating = floating.isEmpty ? nil : floating
            if floating.isEmpty { tab.floatingHidden = nil }
            if tab.zoomed == pane.id { tab.zoomed = nil }
            if tab.focused == pane.id {
                tab.focused = tab.root.panes.first?.id ?? floating.first?.pane.id ?? 0
            }
        })
        ws.appendParkedTab(TabItem(root: .leaf(pane), focused: pane, zoomed: nil))
        if !background {
            ws.hiddenSelectedTab = max(0, ws.hiddenTabs.count - 1)
            focusPane(pane, activate: true)
        }
        refreshSidebars()
    }

    private func resizeSplitHiddenTab(in ws: Workspace, at index: Int, pane: PaneKey, dir: SplitDirName,
                                      deltaCells: Int, targetCells: Int?) {
        mutateHiddenTab(in: ws, at: index, cachedAction: { tab in
            tab.content.resizePane(pane, dir: dir, deltaCells: deltaCells, targetCells: targetCells)
        }, layoutAction: { tab in
            let axis: SplitAxis = (dir == .left || dir == .right) ? .horizontal : .vertical
            let node = SplitNode(layout: tab.root)
            if let targetCells {
                if targetCells == 0 || targetCells >= Int(UInt16.max) {
                    let (updated, changed) = node.settingPaneShare(pane, axis: axis, targetFraction: 0.95, maximizeAncestors: true)
                    if changed { tab.root = updated.layoutNode }
                } else {
                    let bounds = CGRect(origin: .zero, size: currentRegularController?.content.bounds.size ?? defaultContentSize())
                    guard let container = node.enclosingSplitContainer(for: pane, axis: axis, in: bounds, gap: TabContentView.gap) else {
                        return
                    }
                    let metrics = TerminalView.gridMetrics(scale: NSScreen.main?.backingScaleFactor ?? 2)
                    let cellDim = max(1, axis == .horizontal ? (metrics?.cell.width ?? 8) : (metrics?.cell.height ?? 16))
                    let avail = max(1, (axis == .horizontal ? container.width : container.height) - TabContentView.gap)
                    let targetFraction = min(0.95, max(0.05, (CGFloat(targetCells) * cellDim) / avail))
                    let (updated, changed) = node.settingPaneShare(pane, axis: axis, targetFraction: targetFraction, maximizeAncestors: false)
                    if changed { tab.root = updated.layoutNode }
                }
            } else if deltaCells != 0 {
                let bounds = CGRect(origin: .zero, size: currentRegularController?.content.bounds.size ?? defaultContentSize())
                guard let container = node.enclosingSplitContainer(for: pane, axis: axis, in: bounds, gap: TabContentView.gap) else {
                    return
                }
                let metrics = TerminalView.gridMetrics(scale: NSScreen.main?.backingScaleFactor ?? 2)
                let cellDim = max(1, axis == .horizontal ? (metrics?.cell.width ?? 8) : (metrics?.cell.height ?? 16))
                let avail = max(1, (axis == .horizontal ? container.width : container.height) - TabContentView.gap)
                let deltaFraction = (CGFloat(deltaCells) * cellDim) / avail
                let (updated, changed) = node.resizingPane(pane, axis: axis, deltaFraction: deltaFraction)
                if changed { tab.root = updated.layoutNode }
            }
        })
    }

    private func movePaneToEdgeHiddenTab(in ws: Workspace, at index: Int, pane: PaneKey, dir: SplitDirName) {
        mutateHiddenTab(in: ws, at: index, cachedAction: { tab in
            tab.content.moveToEdge(pane, dir)
        }, layoutAction: { tab in
            var floating = tab.floating ?? []
            if let fi = floating.firstIndex(where: { $0.pane == pane }) {
                floating.remove(at: fi)
                tab.floating = floating.isEmpty ? nil : floating
                if floating.isEmpty { tab.floatingHidden = nil }
                tab.root = SplitNode(layout: tab.root).wrapping(pane, edge: dir).layoutNode
                tab.zoomed = nil
            } else if let rest = SplitNode(layout: tab.root).removing(pane) {
                tab.root = rest.wrapping(pane, edge: dir).layoutNode
                tab.zoomed = nil
            }
        })
    }
}
