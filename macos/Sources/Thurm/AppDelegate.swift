import AppKit

@MainActor
final class AppDelegate: NSObject, NSApplicationDelegate, NSMenuItemValidation {
    /// URLs, Finder folders, and Handoff payload that arrive before the session is up (a cold launch).
    private var sessionStarted = false
    var isSessionReadyOverride: (() -> Bool)?
    private var pendingExternalURLs: [URL] = []
    private(set) var pendingFinderOpens: [(directory: String, newWindow: Bool)] = []
    private(set) var pendingHandoffPayload: HandoffPayload?

    private var isAutomationSessionReady: Bool {
        if let override = isSessionReadyOverride {
            return override()
        }
        return sessionStarted && SessionManager.shared.sessionReady
    }

    // MARK: Lifecycle

    func applicationWillFinishLaunching(_ notification: Notification) {
        // We restore windows ourselves from the daemon's layout.
        UserDefaults.standard.register(defaults: [
            "NSQuitAlwaysKeepsWindows": false,
            "ApplePersistenceIgnoreState": true,
        ])
        NSWindow.allowsAutomaticWindowTabbing = true
        NSApp.mainMenu = MainMenu.build()
    }

    func applicationDidFinishLaunching(_ notification: Notification) {
        if offerMoveToApplications() { return }
        startUp()
    }

    /// Everything after the launch-location check.
    func startUp() {
        if MetalContext.shared == nil {
            // Every pane would stay blank.
            let alert = NSAlert()
            alert.alertStyle = .critical
            alert.messageText = "Thurm Can't Draw on This Mac"
            alert.informativeText = "Thurm needs Metal to draw terminals, and Metal is not available "
                + "on this Mac."
            alert.runModal()
            NSApp.terminate(nil)
            return
        }
        FontShaper.settings = { (SessionManager.shared.config, SessionManager.shared.effectiveFontSize) }
        FontShaper.registerBundledFonts()
        DisplayAccessibilityObserver.shared.start()
        Integrations.shared.migrateLaunchAgentIfNeeded()
        Notifications.shared.setup()
        SecureInput.shared.restoreUserPreference()
        HandoffCoordinator.shared.warmLocalHostNames()
        NSApp.servicesProvider = FinderServicesProvider.shared
        FinderServicesProvider.shared.isSessionReady = { [weak self] in
            self?.isAutomationSessionReady ?? SessionManager.shared.sessionReady
        }
        FinderServicesProvider.shared.enqueueColdLaunchOpen = { [weak self] directories, newWindow in
            self?.enqueuePendingFinderDirectories(directories, newWindow: newWindow)
        }
        // Queued URLs run once the session is restored; a failed start never restores them.
        SessionManager.shared.onSessionReady = { [weak self] in
            DispatchQueue.main.async { self?.sessionDidBecomeReady() }
        }
        SessionManager.shared.start()
        MenuBarController.shared.applyConfig(SessionManager.shared.config)
        Updater.shared.start()
        NSApp.activate()
    }

    func enqueuePendingFinderDirectories(_ directories: [String], newWindow: Bool) {
        let cap = AutomationValidation.maxFinderBatchSize
        guard pendingFinderOpens.count < cap else { return }
        var seen = Set(pendingFinderOpens.map(\.directory))
        var openedFirstInBatch = false
        for dir in directories {
            guard pendingFinderOpens.count < cap else { break }
            guard seen.insert(dir).inserted else { continue }
            let useNewWindow = newWindow && !openedFirstInBatch && pendingFinderOpens.isEmpty
            openedFirstInBatch = true
            pendingFinderOpens.append((dir, useNewWindow))
        }
    }

    @discardableResult
    func enqueuePendingHandoff(_ activity: NSUserActivity) -> Bool {
        guard let payload = HandoffPayload.decode(from: activity) else { return false }
        pendingHandoffPayload = payload
        return true
    }

    func drainPendingAutomationQueues(
        bridge: AutomationBridge = .shared,
        handoff: HandoffCoordinator = .shared
    ) {
        let pendingFolders = pendingFinderOpens
        pendingFinderOpens = []
        for (idx, item) in pendingFolders.enumerated() {
            _ = try? bridge.openTerminal(
                directory: item.directory,
                host: localHost,
                newWindow: item.newWindow,
                activate: idx == pendingFolders.count - 1
            )
        }

        if let payload = pendingHandoffPayload {
            pendingHandoffPayload = nil
            _ = handoff.continuePayload(payload)
        }
    }

    private func sessionDidBecomeReady() {
        sessionStarted = true
        let pending = pendingExternalURLs
        pendingExternalURLs = []
        pending.forEach(openExternal)

        drainPendingAutomationQueues()
        HandoffCoordinator.shared.refreshFromSession()
    }

    /// `thurm://` URLs, and files or folders from Finder (Open With, a Dock drop, `open -a Thurm`).
    func application(_ application: NSApplication, open urls: [URL]) {
        guard sessionStarted else {
            pendingExternalURLs += urls
            return
        }
        NSApp.activate()
        urls.forEach(openExternal)
    }

    /// Opened from the disk image (or translocated by Gatekeeper to a random read-only path): the
    /// daemon, the command-line tool and the login item would point at a path that disappears,
    /// and updates couldn't replace the app. Offers to copy it to Applications and relaunch
    /// from there; true when that is happening.
    private func offerMoveToApplications() -> Bool {
        let fm = FileManager.default
        let url = Bundle.main.bundleURL
        let translocated = url.path.contains("/AppTranslocation/")
        let readOnly = (try? url.resourceValues(forKeys: [.volumeIsReadOnlyKey]))?.volumeIsReadOnly == true
        guard url.pathExtension == "app", translocated || readOnly else { return false }
        let alert = NSAlert()
        alert.messageText = "Move Thurm to Applications?"
        alert.informativeText = "Thurm is running from a disk image. The session daemon, the command-line "
            + "tool and updates need it installed in Applications."
        alert.addButton(withTitle: "Move to Applications")
        alert.addButton(withTitle: "Not Now")
        guard alert.runModal() == .alertFirstButtonReturn else { return false }
        let targets = [URL(fileURLWithPath: "/Applications"),
                       fm.homeDirectoryForCurrentUser.appendingPathComponent("Applications")]
        for dir in targets {
            let dest = dir.appendingPathComponent(url.lastPathComponent)
            // Copied next to it first: an installed Thurm is only replaced by a complete copy.
            let staging = dir.appendingPathComponent(".\(url.lastPathComponent).\(UUID().uuidString)")
            do {
                try fm.createDirectory(at: dir, withIntermediateDirectories: true)
                try fm.copyItem(at: url, to: staging)
                if fm.fileExists(atPath: dest.path) {
                    _ = try fm.replaceItemAt(dest, withItemAt: staging)
                } else {
                    try fm.moveItem(at: staging, to: dest)
                }
            } catch {
                try? fm.removeItem(at: staging)
                continue
            }
            // Gatekeeper already checked this copy of the app; without the quarantine flag the
            // copy isn't translocated again.
            let xattr = Process()
            xattr.executableURL = URL(fileURLWithPath: "/usr/bin/xattr")
            xattr.arguments = ["-dr", "com.apple.quarantine", dest.path]
            if (try? xattr.run()) != nil {
                xattr.waitUntilExit()
            }
            // This copy quits only once the moved one runs; if it can't be opened, this one
            // carries on.
            NSWorkspace.shared.openApplication(at: dest, configuration: NSWorkspace.OpenConfiguration()) { app, error in
                let launched = app != nil && error == nil
                let description = error?.localizedDescription ?? ""
                DispatchQueue.main.async {
                    MainActor.assumeIsolated {
                        if launched {
                            NSApp.terminate(nil)
                            return
                        }
                        let failed = NSAlert()
                        failed.messageText = "Thurm Could Not Be Opened from Applications"
                        failed.informativeText = "It was copied to \(dest.path). \(description)"
                        failed.runModal()
                        (NSApp.delegate as? AppDelegate)?.startUp()
                    }
                }
            }
            return true
        }
        let failed = NSAlert()
        failed.messageText = "Thurm Could Not Be Moved"
        failed.informativeText = "Drag Thurm from the disk image to Applications, then open it from there."
        failed.runModal()
        return false
    }

    func applicationShouldTerminate(_ sender: NSApplication) -> NSApplication.TerminateReply {
        SessionManager.shared.prepareForTermination()
        return .terminateNow
    }

    func applicationWillTerminate(_ notification: Notification) {
        Updater.shared.stopBackgroundWork()
        HandoffCoordinator.shared.invalidate()
        DiagnosticsWindowController.shared.stopTimersForTermination()
        SecureInput.shared.releaseAll()
        BrowserManager.shared.cancelAllExtRequests()
        for id in Array(BrowserManager.shared.controllers.keys) {
            BrowserManager.shared.closeSurface(id: id)
        }
    }

    func applicationShouldTerminateAfterLastWindowClosed(_ sender: NSApplication) -> Bool {
        let cfg = SessionManager.shared.config
        return cfg.quitAfterLastWindow && cfg.appIconVisibility != .menuBarOnly
    }

    func applicationShouldHandleReopen(_ sender: NSApplication, hasVisibleWindows flag: Bool) -> Bool {
        if !flag && SessionManager.shared.regularControllers.isEmpty {
            SessionManager.shared.newWindow()
        }
        return true
    }

    func applicationDidBecomeActive(_ notification: Notification) {
        SessionManager.shared.appDidBecomeActive()
        HandoffCoordinator.shared.refreshFromSession()
    }

    func applicationDidResignActive(_ notification: Notification) {
        SessionManager.shared.appDidResignActive()
        HandoffCoordinator.shared.resignActive()
    }

    // MARK: Scripting & Continuity Handoff

    func application(_ sender: NSApplication, delegateHandlesKey key: String) -> Bool {
        ScriptingBridgeHandler.handlesKey(key)
    }

    func application(_ application: NSApplication, willContinueUserActivityWithType userActivityType: String) -> Bool {
        HandoffCoordinator.canContinueActivityType(userActivityType)
    }

    func application(
        _ application: NSApplication,
        continue userActivity: NSUserActivity,
        restorationHandler: @escaping ([any NSUserActivityRestoring]) -> Void
    ) -> Bool {
        guard HandoffCoordinator.canContinueActivityType(userActivity.activityType) else {
            return false
        }
        guard isAutomationSessionReady else {
            return enqueuePendingHandoff(userActivity)
        }
        return HandoffCoordinator.shared.handleIncoming(userActivity)
    }

    func application(
        _ application: NSApplication,
        didFailToContinueUserActivityWithType userActivityType: String,
        error: any Error
    ) {
        tlog("handoff continue failed (\(userActivityType)): \(error.localizedDescription)")
    }

    func applicationSupportsSecureRestorableState(_ app: NSApplication) -> Bool {
        true
    }

    func applicationDockMenu(_ sender: NSApplication) -> NSMenu? {
        MenuBarController.shared.buildDockMenu()
    }

    /// Opens a file or folder, or runs a `thurm://` route. Invalid input does nothing.
    private func openExternal(_ url: URL) {
        let session = SessionManager.shared
        let request: ExternalRequest
        if url.isFileURL {
            guard let dir = ExternalRoute.directory(forOpened: url) else { return }
            request = .tab(cwd: dir)
        } else {
            guard let parsed = ExternalRoute.parse(url) else { return }
            request = parsed
        }
        let front = session.currentRegularController
        let focusedIsRemote = front.map { session.workspace($0.workspaceID)?.isRemote ?? ($0.host != localHost) }
            ?? false
        switch ExternalRoute.placement(for: request, focusedIsRemote: focusedIsRemote, hasWindow: front != nil) {
        case .tab(let cwd, let local):
            session.newTab(from: session.currentController, cwd: cwd, host: local ? localHost : nil, reveal: local)
        case .split(let cwd, let direction):
            if let c = front { session.splitFocused(in: c, direction: direction, cwd: cwd) }
        case .newWorkspace(let cwd):
            session.newWorkspace(cwd: cwd)
        case .settings:
            SettingsWindow.shared.show()
        case .workspace(let name):
            session.showWorkspace(named: name)
        case .session(let target):
            session.openSessionLinkWhenReady(target)
        }
    }

    // MARK: Actions

    @objc func newTab(_ sender: Any?) {
        SessionManager.shared.newTab(from: SessionManager.shared.currentController)
    }

    @objc func closeCurrent(_ sender: Any?) {
        closeWindowOrPane(NSApp.keyWindow ?? NSApp.mainWindow, sender: sender)
    }

    func closeWindowOrPane(_ window: NSWindow?, sender: Any? = nil) {
        guard let window else { return }
        if let terminal = window.windowController as? TerminalWindowController {
            terminal.closePane(sender)
        } else if window.styleMask.contains(.closable) {
            window.performClose(sender)
        }
    }

    func validateCloseCurrent(_ menuItem: NSMenuItem, for window: NSWindow?) -> Bool {
        guard let window else {
            menuItem.title = "Close Window"
            return false
        }
        if let terminal = window.windowController as? TerminalWindowController {
            menuItem.title = "Close Pane"
            return !terminal.isClosed
        }
        menuItem.title = "Close Window"
        return window.styleMask.contains(.closable)
    }

    @objc func undoClose(_ sender: Any?) {
        SessionManager.shared.undoClose()
    }

    @objc func openConfig(_ sender: Any?) {
        SessionManager.shared.openConfigFile()
    }

    @objc func showSettings(_ sender: Any?) {
        SettingsWindow.shared.show()
        MenuBarController.shared.activateAppForWindowFocus()
    }

    @objc func showDiagnostics(_ sender: Any?) {
        DiagnosticsWindowController.shared.show()
    }

    @objc func copyDebugInfo(_ sender: Any?) {
        _ = DebugInfoExporter.copyDebugInfo()
        SessionManager.shared.currentController?.content.focusedView?.showToast(
            "Copied sanitized debug info", duration: 2.5)
    }

    @objc func reloadConfig(_ sender: Any?) {
        SessionManager.shared.reloadConfig(notifyDaemon: true)
    }

    /// A Commands menu item: the `[[commands]]` or plugin action it names.
    @objc func runUserCommand(_ sender: NSMenuItem) {
        if let entry = sender.representedObject as? [String: String], let name = entry["name"] {
            SessionManager.shared.runUserCommand(name, args: entry["args"], host: entry["host"])
        } else if let name = sender.representedObject as? String {
            SessionManager.shared.runUserCommand(name)
        }
    }

    @objc func showRemotes(_ sender: Any?) {
        RemoteHosts.shared.show()
    }

    @objc func forwardPort(_ sender: Any?) {
        SessionManager.shared.showForwardPortPicker()
    }

    @objc func closePortForward(_ sender: Any?) {
        SessionManager.shared.showClosePortForwardPicker()
    }

    @objc func showProcesses(_ sender: Any?) {
        ProcessPanel.shared.show()
    }

    @objc func toggleSidebarTabs(_ sender: Any?) {
        SessionManager.shared.toggleSidebarTabs()
    }

    @objc func toggleSidebarGroupByRepo(_ sender: Any?) {
        SessionManager.shared.toggleSidebarListing("window.sidebar_group_by_repo", \.sidebarGroupByRepo)
    }

    @objc func toggleSidebarAllWorkspaces(_ sender: Any?) {
        SessionManager.shared.toggleSidebarListing("window.sidebar_all_workspaces", \.sidebarAllWorkspaces)
    }

    @objc func toggleSidebarByHost(_ sender: Any?) {
        let config = SessionManager.shared.config
        SessionManager.shared.setSidebarHosts(byHost: !config.sidebarByHost, host: config.sidebarHost)
    }

    @objc func toggleSidebarActiveOnly(_ sender: Any?) {
        SessionManager.shared.toggleSidebarListing("window.sidebar_active_only", \.sidebarActiveOnly)
    }

    @objc func toggleSidebarCompact(_ sender: Any?) {
        SessionManager.shared.toggleSidebarListing("window.sidebar_compact", \.sidebarCompact)
    }

    @objc func toggleActivePaneBorder(_ sender: Any?) {
        SessionManager.shared.toggleActivePaneBorder()
    }

    @objc func toggleSidebarUsageClaude(_ sender: Any?) {
        SessionManager.shared.toggleSidebarUsage(.claude)
    }

    @objc func toggleSidebarUsageCodex(_ sender: Any?) {
        SessionManager.shared.toggleSidebarUsage(.codex)
    }

    @objc func toggleSidebarUsageAgy(_ sender: Any?) {
        SessionManager.shared.toggleSidebarUsage(.agy)
    }

    @objc func newWorkspace(_ sender: Any?) {
        SessionManager.shared.newWorkspace()
    }

    @objc func newAgentTask(_ sender: Any?) {
        NewTaskSheetPresenter.shared.present(mode: .single)
    }

    @objc func compareAgentsInArena(_ sender: Any?) {
        NewTaskSheetPresenter.shared.present(mode: .compare)
    }

    @objc func switchWorkspace(_ sender: Any?) {
        SessionManager.shared.showWorkspaceSwitcher()
    }

    @objc func tabBack(_ sender: Any?) {
        SessionManager.shared.goBackInTabHistory()
    }

    @objc func tabForward(_ sender: Any?) {
        SessionManager.shared.goForwardInTabHistory()
    }

    @objc func goToAnything(_ sender: Any?) {
        SessionManager.shared.showNavigationPicker()
    }

    @objc func switchAgent(_ sender: Any?) {
        SessionManager.shared.showAgentPicker()
    }

    @objc func showAgentAttentionInbox(_ sender: Any?) {
        SessionManager.shared.showAgentAttentionInbox()
    }

    @objc func peekNextWaitingAgent(_ sender: Any?) {
        BringToMiddleCoordinator.shared.peekNextWaiting(from: SessionManager.shared.currentRegularController)
    }

    @objc func renameWorkspace(_ sender: Any?) {
        if let ws = SessionManager.shared.currentWorkspace { SessionManager.shared.renameWorkspace(ws) }
    }

    @objc func closeWorkspace(_ sender: Any?) {
        if let ws = SessionManager.shared.currentWorkspace { SessionManager.shared.closeWorkspace(ws) }
    }

    /// Cmd+B: collapse or expand the vertical tab sidebar of the front window.
    @objc func toggleTabSidebar(_ sender: Any?) {
        SessionManager.shared.currentController?.tabSplit?.toggleSidebarAnimated()
    }

    /// Cmd+Option+B: collapse or expand the right-side todo inspector drawer of the front window.
    @objc func toggleTodoInspector(_ sender: Any?) {
        SessionManager.shared.currentController?.toggleTodoInspector(sender)
    }

    /// Cmd+Option+G: collapse or expand the right-side git diff inspector drawer of the front window.
    @objc func toggleDiffInspector(_ sender: Any?) {
        SessionManager.shared.currentController?.toggleDiffInspector(sender)
    }

    @objc func toggleQuickTerminal(_ sender: Any?) {
        QuickTerminal.shared.toggle()
    }

    @objc func toggleSecureInput(_ sender: Any?) {
        SecureInput.shared.toggleGlobal()
    }

    @objc func showCommandPalette(_ sender: Any?) {
        SessionManager.shared.showCommandPalette()
    }

    @objc func increaseFontSize(_ sender: Any?) {
        SessionManager.shared.changeFontSize(by: 1)
    }

    @objc func decreaseFontSize(_ sender: Any?) {
        SessionManager.shared.changeFontSize(by: -1)
    }

    @objc func resetFontSize(_ sender: Any?) {
        SessionManager.shared.resetFontSize()
    }

    @objc func newBrowserPreview(_ sender: Any?) {
        SessionManager.shared.showNewBrowserPreviewPicker(in: SessionManager.shared.currentController)
    }

    // MARK: NSMenuItemValidation

    func validateMenuItem(_ menuItem: NSMenuItem) -> Bool {
        if menuItem.action == #selector(closeCurrent(_:)) {
            return validateCloseCurrent(menuItem, for: NSApp.keyWindow ?? NSApp.mainWindow)
        }
        if menuItem.action == #selector(undoClose(_:)) {
            return SessionManager.shared.canAttemptUndoClose
        }
        if menuItem.action == #selector(toggleSecureInput(_:)) {
            menuItem.state = SecureInput.shared.globalEnabled ? .on : .off
        }
        if menuItem.action == #selector(tabBack(_:)) {
            return SessionManager.shared.canGoBackInTabHistory
        }
        if menuItem.action == #selector(tabForward(_:)) {
            return SessionManager.shared.canGoForwardInTabHistory
        }
        if menuItem.action == #selector(forwardPort(_:)) {
            return SessionManager.shared.forwardHost != .none
        }
        if menuItem.action == #selector(renameWorkspace(_:)) || menuItem.action == #selector(closeWorkspace(_:)) {
            return SessionManager.shared.currentWorkspace != nil
        }
        if menuItem.action == #selector(toggleTabSidebar(_:)) {
            guard let split = SessionManager.shared.currentController?.tabSplit else {
                menuItem.title = "Hide Sidebar"
                return false
            }
            menuItem.title = split.sidebarCollapsed ? "Show Sidebar" : "Hide Sidebar"
        }
        if menuItem.action == #selector(toggleTodoInspector(_:)) {
            guard let ctrl = SessionManager.shared.currentController, !ctrl.isQuick else {
                menuItem.title = "Show Todo Inspector"
                return false
            }
            menuItem.title = (ctrl.isInspectorOpen && ctrl.inspectorMode == .tasks)
                ? "Hide Todo Inspector"
                : "Show Todo Inspector"
        }
        if menuItem.action == #selector(toggleDiffInspector(_:)) {
            guard let ctrl = SessionManager.shared.currentController, !ctrl.isQuick else {
                menuItem.title = "Show Diff Inspector"
                return false
            }
            menuItem.title = (ctrl.isInspectorOpen && ctrl.inspectorMode == .diff)
                ? "Hide Diff Inspector"
                : "Show Diff Inspector"
        }
        if menuItem.action == #selector(toggleSidebarTabs(_:)) {
            menuItem.state = SessionManager.shared.config.sidebarTabs ? .on : .off
        }
        if menuItem.action == #selector(toggleActivePaneBorder(_:)) {
            menuItem.state = SessionManager.shared.config.activePaneBorder ? .on : .off
        }
        let listing: [Selector: KeyPath<AppConfig, Bool>] = [
            #selector(toggleSidebarGroupByRepo(_:)): \.sidebarGroupByRepo,
            #selector(toggleSidebarAllWorkspaces(_:)): \.sidebarAllWorkspaces,
            #selector(toggleSidebarByHost(_:)): \.sidebarByHost,
            #selector(toggleSidebarActiveOnly(_:)): \.sidebarActiveOnly,
            #selector(toggleSidebarCompact(_:)): \.sidebarCompact,
        ]
        if let action = menuItem.action, let path = listing[action] {
            let config = SessionManager.shared.config
            menuItem.state = config[keyPath: path] ? .on : .off
            // Every workspace's tabs are listed under the workspace, not the repository; by host,
            // every workspace is listed under its host.
            let overridden = (action == #selector(toggleSidebarGroupByRepo(_:))
                && (config.sidebarAllWorkspaces || config.sidebarByHost))
                || (action == #selector(toggleSidebarAllWorkspaces(_:)) && config.sidebarByHost)
            return config.sidebarTabs && !overridden
        }
        let usage: [Selector: UsageProvider] = [#selector(toggleSidebarUsageClaude(_:)): .claude,
                                                #selector(toggleSidebarUsageCodex(_:)): .codex,
                                                #selector(toggleSidebarUsageAgy(_:)): .agy]
        if let action = menuItem.action, let provider = usage[action] {
            menuItem.state = SessionManager.shared.config.sidebarUsage.contains(provider) ? .on : .off
            return SessionManager.shared.config.sidebarTabs
        }
        if menuItem.action == #selector(newBrowserPreview(_:)) {
            return SessionManager.shared.currentController?.isQuick != true
        }
        return true
    }
}
