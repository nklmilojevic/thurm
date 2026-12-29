import AppKit
import CThurm

/// Injectable singleton/Core boundary for `SessionManager.prepareForTermination()` so tests
/// can verify termination behavior without mutating shared global singletons.
struct TerminationTransport: Sendable {
    var clearAgentStreamHost: @MainActor @Sendable (HostId) -> Void
    var requestShutdownKillPanes: @MainActor @Sendable () -> Void
    var stopRemotes: @MainActor @Sendable () -> Void
    var clearRetained: @MainActor @Sendable () -> Void
    var disconnectAllAndWait: @MainActor @Sendable (UInt64) -> Void
    var releaseSecureInput: @MainActor @Sendable () -> Void

    static let live = TerminationTransport(
        clearAgentStreamHost: { AgentStreamStore.shared.clearHost($0) },
        requestShutdownKillPanes: {
            Core.shared.request(object: ["Shutdown": ["kill_panes": true]], timeout: 3)
        },
        stopRemotes: { Remotes.shared.stop() },
        clearRetained: { Core.shared.clearRetained() },
        disconnectAllAndWait: { Core.shared.disconnectAllAndWait(timeoutMs: $0) },
        releaseSecureInput: { SecureInput.shared.releaseAll() }
    )
}

/// Owns the appearance KVO and Secure Input notification registrations for `SessionManager`
/// so startup and termination teardown stay paired and testable in isolation.
@MainActor
final class SessionSystemObservers {
    private var appearanceObservation: NSKeyValueObservation?
    private weak var secureInputTarget: AnyObject?
    private var secureInputCenter: NotificationCenter?

    var hasAppearanceObservationForTesting: Bool { appearanceObservation != nil }

    func registerSecureInputObserver(
        target: AnyObject,
        selector: Selector,
        center: NotificationCenter = .default
    ) {
        if let prevTarget = secureInputTarget, let prevCenter = secureInputCenter {
            prevCenter.removeObserver(prevTarget, name: SecureInput.didChangeNotification, object: nil)
        }
        secureInputTarget = target
        secureInputCenter = center
        center.addObserver(target, selector: selector, name: SecureInput.didChangeNotification, object: nil)
    }

    func setAppearanceObservation(_ observation: NSKeyValueObservation?) {
        appearanceObservation?.invalidate()
        appearanceObservation = observation
    }

    func invalidateAll() {
        appearanceObservation?.invalidate()
        appearanceObservation = nil
        if let target = secureInputTarget, let center = secureInputCenter {
            center.removeObserver(target, name: SecureInput.didChangeNotification, object: nil)
        }
        secureInputTarget = nil
        secureInputCenter = nil
    }
}

extension SessionManager {
    // MARK: - Startup

    func start() {
        config = AppConfig.load()
        config.loadWarnings += applyKeys()
        if let err = config.loadError { tlog("config: \(err)") }
        Core.shared.delegate = self
        systemObservers.registerSecureInputObserver(target: self, selector: #selector(secureInputChanged(_:)))
        // Record enabled configured remote hosts as awaiting initial startup pane reconciliation
        // before connectOrAsk()/restoreSession() can signal onSessionReady so cold-launch remote
        // deep links wait for finishRemoteConnected instead of failing while saved tabs lack UIDs,
        // without stalling on initially disabled Direct hosts that will not auto-connect.
        seedStartupPendingRemoteHosts(from: config)
        guard connectOrAsk() else {
            startupPendingRemoteHosts.removeAll()
            return
        }
        systemObservers.setAppearanceObservation(NSApp.observe(\.effectiveAppearance) { _, _ in
            DispatchQueue.main.async {
                MainActor.assumeIsolated { SessionManager.shared.appearanceChanged() }
            }
        })
        installWorkspaceDisplayObservers()
        // The reconnect timer keeps running during connectOrAsk's alerts: it may have restored
        // the session already (restoring twice opens every window twice).
        if !sessionReady { restoreSession() }
        // Remote hosts connect in the background; their tabs show "reconnecting" until then.
        Remotes.shared.start()
        UsageLimits.shared.configChanged()
        // Safety net only: tab changes save through the tab group's KVO.
        periodicTimer = Timer.scheduledTimer(timeInterval: 15, target: self, selector: #selector(periodicSave),
                                             userInfo: nil, repeats: true)
        if let err = config.loadError {
            currentController?.content.focusedView?.showToast("Config error: \(err)", duration: 8)
        } else if let err = QuickTerminal.shared.configChanged() {
            currentController?.content.focusedView?.showToast(err, duration: 8)
        } else if let warning = config.warningSummary {
            currentController?.content.focusedView?.showToast(warning, duration: 8)
        }
    }

    /// Connects, asking the user to retry or quit when the daemon is unreachable.
    private func connectOrAsk() -> Bool {
        while true {
            if connectAndHello() { return true }
            if helloRefusedForVersion {
                helloRefusedForVersion = false
                let alert = NSAlert()
                alert.messageText = "Restart the session daemon?"
                alert.informativeText = "Thurm was updated, but the session daemon still runs the previous "
                    + "version. Restarting it closes the programs running in your tabs; tabs, splits, "
                    + "scrollback and working directories come back."
                alert.addButton(withTitle: "Restart Daemon")
                alert.addButton(withTitle: "Quit")
                let restart = alert.runModal() == .alertFirstButtonReturn
                // Reconnect timers keep running during the alert and may have started a
                // compatible daemon already (if the old one went away meanwhile).
                if Core.shared.isConnected || connectAndHello() { return true }
                if restart {
                    if !thurm_terminate_daemon() { tlog("could not stop the old daemon") }
                    continue
                }
                NSApp.terminate(nil)
                return false
            }
            let alert = NSAlert()
            alert.messageText = "Cannot connect to the Thurm session daemon"
            alert.informativeText = Core.shared.lastError ?? "thurmd could not be started."
            alert.alertStyle = .critical
            alert.addButton(withTitle: "Retry")
            alert.addButton(withTitle: "Quit")
            if alert.runModal() != .alertFirstButtonReturn {
                NSApp.terminate(nil)
                return false
            }
        }
    }

    private func installWorkspaceDisplayObservers() {
        removeWorkspaceDisplayObservers()
        let nc = NSWorkspace.shared.notificationCenter
        let names: [Notification.Name] = [
            NSWorkspace.activeSpaceDidChangeNotification,
            NSWorkspace.screensDidWakeNotification,
            NSWorkspace.didWakeNotification,
        ]
        workspaceDisplayObservers = names.map { name in
            nc.addObserver(forName: name, object: nil, queue: .main) { _ in
                MainActor.assumeIsolated {
                    SessionManager.shared.invalidateVisiblePresentedFrames()
                }
            }
        }
    }

    private func removeWorkspaceDisplayObservers() {
        let nc = NSWorkspace.shared.notificationCenter
        for obs in workspaceDisplayObservers {
            nc.removeObserver(obs)
        }
        workspaceDisplayObservers = []
    }

    private func connectAndHello() -> Bool {
        Self.performConnectAndHello(
            connect: { Core.shared.connect() },
            lastError: { Core.shared.lastError },
            sendHello: { _ in
                Core.shared.helloResponse()
            },
            disconnect: { Core.shared.disconnect() },
            upgradeInPlace: { self.upgradeDaemonInPlace() },
            helloRefused: { self.helloRefused($0) },
            setLocalDaemonBuild: { Notices.shared.localDaemonBuild = $0 },
            onConnected: {
                self.syncUiWindowState(force: true)
                self.sendAppearance()
                Extensions.shared.connected()
                PhonePairing.flushPendingPushRevokes(for: localHost, completion: {
                    IrohService.shared.refreshStatus()
                })
            }
        )
    }

    static func performConnectAndHello(
        buildId: String = Core.buildId,
        protocolVersion: UInt32 = thurm_protocol_version(),
        connect: () -> Bool,
        lastError: () -> String?,
        sendHello: (UInt32) -> Any?,
        disconnect: () -> Void,
        upgradeInPlace: () -> Bool,
        helloRefused: (String) -> Bool,
        setLocalDaemonBuild: (String?) -> Void,
        onConnected: () -> Void
    ) -> Bool {
        SessionHelloCoordinator.performConnectAndHello(
            buildId: buildId,
            protocolVersion: protocolVersion,
            connect: connect,
            lastError: lastError,
            sendHello: sendHello,
            disconnect: disconnect,
            upgradeInPlace: upgradeInPlace,
            helloRefused: helloRefused,
            setLocalDaemonBuild: setLocalDaemonBuild,
            isNewerBuild: { Notices.isNewer($0, than: $1) },
            onConnected: onConnected,
            log: { tlog($0) }
        )
    }

    /// The daemon refused our Hello. After an update it still runs the previous build: replace
    /// it in place, or (too old for that) have `connectOrAsk` offer a restart.
    private func helloRefused(_ e: String) -> Bool {
        tlog("Hello rejected: \(e)")
        if e.contains("protocol mismatch") {
            if upgradeDaemonInPlace() { return connectAndHello() }
            helloRefusedForVersion = true
        }
        Core.shared.lastError = "The running thurmd refused the connection: \(e). Quit Thurm and run `thurm daemon stop` (the layout is restored), then open Thurm again."
        return false
    }

    /// Replaces the running daemon with the bundled one; every pane keeps its processes.
    /// Blocks until the new daemon answers (normally well under a second).
    private func upgradeDaemonInPlace() -> Bool {
        guard !daemonUpgradeTried, let path = Core.daemonPath else { return false }
        daemonUpgradeTried = true
        let rc = path.withCString { thurm_upgrade_daemon($0) }
        tlog(rc == 0 ? "thurmd upgraded in place" : "in-place daemon upgrade not possible (\(rc))")
        return rc == 0
    }

    /// The daemon stayed on an older build (see `Notices`): restart it, or try the in-place
    /// upgrade again.
    func offerDaemonRestart() {
        guard let build = Notices.shared.localDaemonBuild, !replacingDaemon, let path = Core.daemonPath else { return }
        let alert = NSAlert()
        alert.messageText = "Restart the session daemon?"
        alert.informativeText = "It still runs Thurm \(build) and could not be replaced in place, so features of "
            + "\(Core.buildId) that need it don't work yet. Restarting it closes the programs running in your "
            + "tabs; tabs, splits, scrollback and working directories come back."
        alert.addButton(withTitle: "Restart Daemon")
        alert.addButton(withTitle: "Try in Place Again")
        alert.addButton(withTitle: "Cancel")
        let choice = alert.runModal()
        guard choice == .alertFirstButtonReturn || choice == .alertSecondButtonReturn else { return }
        let restart = choice == .alertFirstButtonReturn
        replacingDaemon = true
        DispatchQueue.global(qos: .userInitiated).async {
            let ok = restart ? thurm_terminate_daemon() : path.withCString { thurm_upgrade_daemon($0) } == 0
            DispatchQueue.main.async {
                MainActor.assumeIsolated {
                    tlog(restart ? "restarting thurmd: \(ok ? "stopped" : "could not stop it")"
                                 : "thurmd upgrade retried: \(ok ? "upgraded" : "not possible")")
                    self.replacingDaemon = false
                    if !ok {
                        let what = restart ? "The daemon could not be stopped" : "The daemon could not be replaced in place"
                        self.currentController?.content.focusedView?.showToast("\(what) (see thurmd.log)", duration: 6)
                    }
                    // A replaced daemon dropped the connection; a new one starts if none runs.
                    if !Core.shared.isConnected {
                        self.reconnectAttempt = 0
                        self.attemptReconnect()
                    }
                }
            }
        }
    }

    // MARK: - Reconnect

    func handleDisconnect(host: HostId) {
        guard !isTerminating else { return }
        undoCloseHostEpochs[host, default: 0] += 1
        inFlightUndoableCloses.removeValue(forKey: host)
        undoCloseManager.removeAll(host: host)
        suppressedCloseUntilSeq = suppressedCloseUntilSeq.filter { $0.key.host != host }
        clipboardSpool.cancel(host: host)
        PendingPermissionStore.shared.evictHost(host)
        AgentStreamStore.shared.clearHost(host)
        TodoStore.shared.clearHost(host)
        if host != localHost {
            Remotes.shared.connectionLost(host)
            drainQueuedUndoCloseIfReady()
            return
        }
        Extensions.shared.disconnected()
        IrohService.shared.handleLocalDisconnect()
        lastReportedUiWindow = nil
        lastLayoutJSON = nil
        layoutRevision = 0
        layoutSaveInFlight = false
        pendingLayoutSave = false
        layoutFetchInFlight = false
        pendingExternalLayoutSync = false
        Core.shared.disconnect()
        BringToMiddleCoordinator.shared.refresh()
        drainQueuedUndoCloseIfReady()
        HandoffCoordinator.shared.refreshFromSession()
        if replacingDaemon {
            tlog("lost connection to thurmd while replacing it")
            return
        }
        tlog("lost connection to thurmd; reconnecting")
        reconnectAttempt = 0
        currentController?.content.focusedView?.showToast("Daemon connection lost, reconnecting…", duration: 3)
        attemptReconnect()
    }

    @objc private func attemptReconnect() {
        // `offerDaemonRestart` reconnects once the daemon is replaced.
        guard !isTerminating, !replacingDaemon, !Core.shared.isConnected else { return }
        if connectAndHello() {
            resync()
            return
        }
        reconnectAttempt += 1
        let delay = SessionReconnectPolicy.reconnectDelay(attempt: reconnectAttempt)
        perform(#selector(attemptReconnect), with: nil, afterDelay: delay)
    }

    /// After reconnecting: drop views of vanished panes, resubscribe the rest.
    private func resync() {
        // Without an answer, keep every view: an empty list would drop them all.
        guard let infos = fetchPanes() else {
            tlog("resync: ListPanes failed")
            return
        }
        guard applyLocalResyncPanes(infos) else {
            sessionReady = false
            restoreSession()
            return
        }
        for c in liveControllers { c.updateTitle() }
        currentController?.content.focusedView?.showToast("Reconnected")
        TailscaleService.shared.refresh()
        if let current = fetchLayoutVersioned() {
            layoutRevision = current.rev
        }
        syncUiWindowState(force: true)
        saveLayoutNow(force: true)
        focusChanged()
    }

    /// Production local-resync sequence: updates `panes`, syncs permissions, snapshots active
    /// local Chat panes before pruning vanished tabs (so sibling tabs promoted during removal are
    /// not double-subscribed), reconciles fresh metadata, and resubscribes surviving terminals
    /// and previously active Chat panes. Returns `false` when no live window remains.
    @discardableResult
    func applyLocalResyncPanes(_ infos: [PaneInfo], resubscribeTerminalViews: Bool = true) -> Bool {
        panes = panes.filter { $0.key.isRemote }
        for info in infos { panes[info.key] = info }
        PendingPermissionStore.shared.syncFromPanes(Array(panes.values), hostFilter: localHost)
        let preReconcileChatPanes = localChatPaneIds()
        TerminalView.withoutDaemonFocusReporting {
            for t in liveTabs {
                for id in t.content.paneIds where !id.isRemote && panes[id] == nil {
                    AgentStreamStore.shared.clearPane(id)
                    removePaneFromUI(id)
                }
            }
        }
        for ws in workspaces where !isShown(ws) {
            let vanishedLocal = ws.hiddenTabs
                .flatMap { $0.panes }
                .filter { !$0.isRemote && panes[$0] == nil }
            for id in vanishedLocal {
                AgentStreamStore.shared.clearPane(id)
            }
            ws.retainHiddenPanes { $0.isRemote || panes[$0] != nil }
        }
        reconcileLocalPaneInfosAfterResync(infos)
        AgentStreamStore.shared.noteHostResynced(localHost)
        BringToMiddleCoordinator.shared.refresh()
        if liveControllers.isEmpty {
            return false
        }
        if resubscribeTerminalViews {
            for t in liveTabs {
                for view in t.content.views.values where !view.pane.isRemote {
                    view.resubscribe()
                }
            }
            for ws in workspaces where !isShown(ws) {
                for tab in ws.cachedTabs ?? [] {
                    for view in tab.content.views.values where !view.pane.isRemote {
                        view.resubscribe()
                    }
                }
            }
        }
        resubscribeLocalChatPanes(previouslyActive: preReconcileChatPanes)
        return true
    }

    /// Snapshot of local panes currently in Chat mode across live and cached tabs.
    func localChatPaneIds() -> Set<PaneKey> {
        var active = Set<PaneKey>()
        for t in liveTabs {
            for pane in t.content.chatPanes where !pane.isRemote {
                active.insert(pane)
            }
        }
        for ws in workspaces where !isShown(ws) {
            for tab in ws.cachedTabs ?? [] {
                for pane in tab.content.chatPanes where !pane.isRemote {
                    active.insert(pane)
                }
            }
        }
        return active
    }

    /// Reconciles local draft identity and agent chat mode with fresh post-reconnect `ListPanes`
    /// snapshots before resubscribing chat panes. Hidden cached tabs, unselected/invisible tabs,
    /// and panes hidden behind a zoomed split or minimized floating card reconcile existing Chat
    /// views without auto-activating Terminal-mode panes so reconnect does not subscribe to or
    /// acknowledge unread background agents.
    func reconcileLocalPaneInfosAfterResync(_ infos: [PaneInfo]) {
        for info in infos where !info.key.isRemote {
            AgentStreamStore.shared.notePaneInfoUpdated(info)
            if let tab = tab(for: info.key) {
                let isVisible = tab.isSelected
                    && tab.windowController?.window?.isVisible == true
                    && tab.content.visiblePaneIds.contains(info.key)
                tab.content.syncAgentChatMode(for: info.key, info: info, allowAutoActivate: isVisible)
            } else {
                for ws in workspaces where !isShown(ws) {
                    for tab in ws.cachedTabs ?? [] where tab.content.views[info.key] != nil {
                        tab.content.syncAgentChatMode(for: info.key, info: info, allowAutoActivate: false)
                    }
                }
            }
        }
    }

    /// Resubscribes only local panes that were already in Chat before reconciliation and remain in
    /// Chat afterward; newly activated panes were already subscribed by `setChatActive`.
    func resubscribeLocalChatPanes(previouslyActive: Set<PaneKey>) {
        for t in liveTabs {
            for pane in t.content.chatPanes where !pane.isRemote && previouslyActive.contains(pane) {
                AgentStreamStore.shared.subscribe(pane)
            }
        }
        for ws in workspaces where !isShown(ws) {
            for tab in ws.cachedTabs ?? [] {
                for pane in tab.content.chatPanes where !pane.isRemote && previouslyActive.contains(pane) {
                    AgentStreamStore.shared.subscribe(pane)
                }
            }
        }
    }

    // MARK: - Termination

    func prepareForTermination() {
        guard !isTerminating else { return }
        undoCloseGlobalEpoch += 1
        inFlightUndoableCloses.removeAll()
        isUndoingClose = false
        let queued = queuedUndoCloses
        queuedUndoCloses.removeAll()
        undoCloseManager.removeAll()
        suppressedCloseUntilSeq.removeAll()
        for q in queued {
            q?(false)
        }
        clipboardSpool.cancel()
        for host in panes.keys.map(\.host) {
            terminationTransport.clearAgentStreamHost(host)
        }
        terminationTransport.clearAgentStreamHost(localHost)
        NSObject.cancelPreviousPerformRequests(withTarget: self)
        saveLayoutNow(force: true, blocking: true)
        isTerminating = true
        cancelAllPrewarmScheduling()
        removeWorkspaceDisplayObservers()
        systemObservers.invalidateAll()
        periodicTimer?.invalidate()
        periodicTimer = nil
        if SessionReconnectPolicy.shouldKillPanesOnTermination(
            quitTerminates: config.quitTerminates,
            isRelaunchingForUpdate: Updater.shared.isRelaunchingForUpdate
        ) {
            terminationTransport.requestShutdownKillPanes()
        }
        for t in liveTabs {
            t.content.detachAll()
        }
        for ws in workspaces {
            ws.invalidateCachedTabs()
        }
        // Remote daemons keep their panes; direct hosts close cleanly within a bounded timeout.
        terminationTransport.stopRemotes()
        terminationTransport.clearRetained()
        terminationTransport.disconnectAllAndWait(3500)
        terminationTransport.releaseSecureInput()
    }

    // MARK: - Errors

    func showError(_ message: String, response: Any?) {
        let alert = NSAlert()
        alert.messageText = message
        if let d = response as? [String: Any], let e = d["error"] as? String {
            alert.informativeText = e
        } else if response == nil {
            alert.informativeText = "Not connected to the Thurm daemon."
        }
        alert.alertStyle = .warning
        alert.runModal()
    }
}
