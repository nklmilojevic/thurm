import AppKit
import XCTest
@testable import Thurm

@MainActor
final class SessionDeepLinkTests: XCTestCase {
    private var manager: SessionManager { SessionManager.shared }
    private var savedWorkspaces: [Workspace] = []
    private var savedPanes: [PaneKey: PaneInfo] = [:]
    private var savedConfig = AppConfig()
    private var savedIsHostConnectedForTesting: ((HostId) -> Bool)?
    private var savedSessionLinkTransport = SessionLinkTransport.live
    private var savedReconciliationTimeout: TimeInterval = 15.0
    private var savedUndoCloseTransport = UndoCloseTransport.live

    override func setUp() async throws {
        try await super.setUp()
        _ = NSApplication.shared
        savedWorkspaces = manager.workspaces
        savedPanes = manager.panes
        savedConfig = manager.config
        savedIsHostConnectedForTesting = manager.isHostConnectedForTesting
        savedSessionLinkTransport = manager.sessionLinkTransport
        savedReconciliationTimeout = manager.sessionLinkReconciliationTimeout
        savedUndoCloseTransport = manager.undoCloseTransport
        manager.clearPendingRemoteSessionLinks()
        manager.config = AppConfig()
        manager.config.sidebarTabs = true
        manager.workspaces = []
        manager.panes = [:]
        manager.isHostConnectedForTesting = { $0 == localHost }
        manager.sessionLinkTransport = SessionLinkTransport(
            isConnected: { $0 == localHost },
            isConnecting: { _ in false },
            supportsPaneUID: { _ in true },
            connectionEpoch: { _ in 1 },
            remoteStatus: { _ in nil },
            fetchPaneInfoAsync: { _, completion in completion(nil) }
        )
    }

    override func tearDown() async throws {
        NSObject.cancelPreviousPerformRequests(withTarget: manager)
        manager.clearPendingRemoteSessionLinks()
        manager.undoCloseManager.removeAll()
        for c in manager.liveControllers {
            c.closingWithoutConfirmation = true
            c.window?.close()
        }
        BrowserManager.shared.resetAllForTesting()
        manager.config = savedConfig
        manager.workspaces = savedWorkspaces
        manager.panes = savedPanes
        manager.isHostConnectedForTesting = savedIsHostConnectedForTesting
        manager.sessionLinkTransport = savedSessionLinkTransport
        manager.sessionLinkReconciliationTimeout = savedReconciliationTimeout
        manager.undoCloseTransport = savedUndoCloseTransport
        try await super.tearDown()
    }

    private func makeSingleWindow(workspace: Workspace, tabs: [TabItem], selectedIndex: Int = 0) -> TerminalWindowController {
        let c = manager.makeController(
            tabs: tabs,
            selectedIndex: selectedIndex,
            frame: NSRect(x: 120, y: 120, width: 900, height: 600)
        )
        c.workspaceID = workspace.id
        c.window?.layoutIfNeeded()
        return c
    }

    private func makePaneInfo(_ key: PaneKey, uid: String? = nil, title: String = "zsh") -> PaneInfo {
        let json: [String: Any] = ["id": key.id, "title": title, "alive": true]
        if let uid {
            return PaneInfo(json: ["info": json, "uid": uid], host: key.host)!
        }
        return PaneInfo(json: json, host: key.host)!
    }

    func testPaneInfoDecodesPaneIdentityUID() throws {
        let wrapped = try XCTUnwrap(PaneInfo(
            json: [
                "info": ["id": 7, "title": "zsh", "alive": true],
                "updated_at_ms": 1234,
                "shell_title": "zsh ~/code",
                "uid": "0123456789abcdef0123456789abcdef",
            ],
            host: "devbox"
        ))
        XCTAssertEqual(wrapped.key, PaneKey("devbox", 7))
        XCTAssertEqual(wrapped.uid, "0123456789abcdef0123456789abcdef")
        XCTAssertEqual(wrapped.shellTitle, "zsh ~/code")

        let emptyUID = try XCTUnwrap(PaneInfo(json: ["info": ["id": 8], "uid": ""], host: localHost))
        XCTAssertNil(emptyUID.uid)
    }

    func testOpenSessionLinkFocusesExistingTabAndSplitPane() {
        let ws = Workspace(id: 9001, name: "Main", host: localHost)
        manager.workspaces = [ws]

        let p1 = PaneKey.local(101)
        let p2 = PaneKey.local(102)
        let p3 = PaneKey.local(103)
        manager.panes[p3] = makePaneInfo(p3, uid: "uid-pane-103")
        let tab1 = TabItem(root: .leaf(p1), focused: p1, zoomed: nil)
        let tab2 = TabItem(
            root: .split(axis: .horizontal, ratio: 0.5, first: .leaf(p2), second: .leaf(p3)),
            focused: p2,
            zoomed: nil
        )
        let controller = makeSingleWindow(workspace: ws, tabs: [tab1, tab2], selectedIndex: 0)
        XCTAssertTrue(controller.selectedTab === tab1)
        XCTAssertEqual(controller.focusedPane, p1)

        var alerts: [NSAlert] = []
        let resolution = manager.openSessionLink(
            SessionLinkTarget(p3, uid: "uid-pane-103"),
            alertPresenter: { alerts.append($0) }
        )
        XCTAssertEqual(resolution, .focus(p3))
        XCTAssertTrue(alerts.isEmpty)
        XCTAssertTrue(controller.selectedTab === tab2)
        XCTAssertEqual(controller.focusedPane, p3)
    }

    func testStaleSessionLinkDoesNotFocusDifferentSessionReusingSamePaneID() throws {
        let ws = Workspace(id: 9005, name: "Reuse", host: "ssh-box")
        manager.workspaces = [ws]
        manager.config.remoteNames = ["ssh-box"]
        manager.isHostConnectedForTesting = { $0 == localHost || $0 == "ssh-box" }

        let reusedKey = PaneKey("ssh-box", 1)
        let otherKey = PaneKey("ssh-box", 2)
        let firstUID = "aaaa1111bbbb2222cccc3333dddd4444"
        let secondUID = "99998888777766665555444433332222"

        // First session gets pane 1 with firstUID; copy its link.
        manager.panes[reusedKey] = makePaneInfo(reusedKey, uid: firstUID, title: "session-1")
        manager.panes[otherKey] = makePaneInfo(otherKey, uid: "other-pane-uid", title: "other")
        let copied = try XCTUnwrap(manager.copySessionLink(
            for: reusedKey,
            pasteboardWriter: { _ in true },
            toastHandler: { _ in }
        ))
        XCTAssertEqual(copied, "thurm://session?host=ssh-box&pane=1&uid=\(firstUID)")
        guard case .session(let firstLinkTarget)? = ExternalRoute.parse(try XCTUnwrap(URL(string: copied))) else {
            return XCTFail("Expected copied URL to parse as .session")
        }

        // Daemon restarts without snapshot or direct SSH reconnects: a new shell reuses pane ID 1
        // with a different non-reused UID while tab 2 is focused.
        manager.panes[reusedKey] = makePaneInfo(reusedKey, uid: secondUID, title: "session-2")
        let reusedTab = TabItem(root: .leaf(reusedKey), focused: reusedKey, zoomed: nil)
        let otherTab = TabItem(root: .leaf(otherKey), focused: otherKey, zoomed: nil)
        let controller = makeSingleWindow(workspace: ws, tabs: [reusedTab, otherTab], selectedIndex: 1)
        XCTAssertTrue(controller.selectedTab === otherTab)
        XCTAssertEqual(controller.focusedPane, otherKey)

        var alerts: [NSAlert] = []
        let staleResolution = manager.openSessionLink(firstLinkTarget, alertPresenter: { alerts.append($0) })
        XCTAssertEqual(staleResolution, .notFound(message: "Session not found"))
        XCTAssertEqual(alerts.map(\.messageText), ["Session not found"])
        // Must NOT focus the newer shell that reused pane ID 1.
        XCTAssertTrue(controller.selectedTab === otherTab)
        XCTAssertEqual(controller.focusedPane, otherKey)

        // When the same session is restored with its preserved UID, the original link still focuses it.
        manager.panes[reusedKey] = makePaneInfo(reusedKey, uid: firstUID, title: "session-1-restored")
        let restoredResolution = manager.openSessionLink(firstLinkTarget, alertPresenter: { alerts.append($0) })
        XCTAssertEqual(restoredResolution, .focus(reusedKey))
        XCTAssertTrue(controller.selectedTab === reusedTab)
        XCTAssertEqual(controller.focusedPane, reusedKey)
    }

    func testOpenSessionLinkFocusesPaneInHiddenBackgroundWorkspace() {
        let activeWS = Workspace(id: 9010, name: "Local", host: localHost)
        let remotePane = PaneKey("devbox", 77)
        manager.config.remoteNames = ["devbox"]
        manager.isHostConnectedForTesting = { $0 == localHost || $0 == "devbox" }
        manager.panes[remotePane] = makePaneInfo(remotePane, uid: "uid-remote-77")
        let hiddenTab = TabLayout(title: "Dev", root: .pane(remotePane), focused: remotePane.id, zoomed: nil)
        let hiddenWS = Workspace(id: 9011, name: "Devbox", hiddenTabs: [hiddenTab], hiddenSelectedTab: 0, host: "devbox")
        manager.workspaces = [activeWS, hiddenWS]

        let localTab = TabItem(root: .leaf(.local(1)), focused: .local(1), zoomed: nil)
        let controller = makeSingleWindow(workspace: activeWS, tabs: [localTab], selectedIndex: 0)
        XCTAssertEqual(controller.workspaceID, activeWS.id)

        var alerts: [NSAlert] = []
        let resolution = manager.openSessionLink(
            SessionLinkTarget(remotePane, uid: "uid-remote-77"),
            alertPresenter: { alerts.append($0) }
        )
        XCTAssertEqual(resolution, .focus(remotePane))
        XCTAssertTrue(alerts.isEmpty)
        XCTAssertEqual(controller.workspaceID, hiddenWS.id)
        XCTAssertEqual(controller.focusedPane, remotePane)
    }

    func testOpenSessionLinkMissingHostsAndOrderedOutWindowPresentAlertWithoutCreatingPane() throws {
        manager.config.remoteNames = ["offline-box", "online-box"]
        manager.isHostConnectedForTesting = { host in
            host == localHost || host == "online-box"
        }

        // 1. No terminal windows open at all: production path presents warning alerts and never creates a pane.
        var alerts: [NSAlert] = []
        let localRes = manager.openSessionLink(.local(999), alertPresenter: { alerts.append($0) })
        XCTAssertEqual(localRes, .notFound(message: "Session not found"))

        let unconfiguredRes = manager.openSessionLink(PaneKey("ghost", 1), alertPresenter: { alerts.append($0) })
        XCTAssertEqual(unconfiguredRes, .notFound(message: "Host \"ghost\" is not configured"))

        let offlineRes = manager.openSessionLink(PaneKey("offline-box", 2), alertPresenter: { alerts.append($0) })
        XCTAssertEqual(offlineRes, .notFound(message: "Host \"offline-box\" is not connected"))

        let onlineMissingRes = manager.openSessionLink(PaneKey("online-box", 3), alertPresenter: { alerts.append($0) })
        XCTAssertEqual(onlineMissingRes, .notFound(message: "Session not found"))

        XCTAssertEqual(alerts.map(\.messageText), [
            "Session not found",
            "Host \"ghost\" is not configured",
            "Host \"offline-box\" is not connected",
            "Session not found",
        ])
        XCTAssertTrue(alerts.allSatisfy { $0.alertStyle == .warning })
        XCTAssertTrue(manager.liveControllers.isEmpty)

        // 2. An ordered-out (non-visible) terminal window must NOT swallow the notice in a hidden toast:
        //    production `visibleToastView` rejects it and falls back to the warning alert without creating a pane.
        let ws = Workspace(id: 9015, name: "HiddenWin", host: localHost)
        manager.workspaces = [ws]
        let existingTab = TabItem(root: .leaf(.local(1)), focused: .local(1), zoomed: nil)
        let controller = makeSingleWindow(workspace: ws, tabs: [existingTab], selectedIndex: 0)
        controller.window?.orderOut(nil)
        XCTAssertFalse(try XCTUnwrap(controller.window).isVisible)
        XCTAssertNil(SessionManager.visibleToastView(preferred: controller.content.focusedView))

        alerts.removeAll()
        var toastedViews: [TerminalView] = []
        let orderedOutRes = manager.openSessionLink(
            .local(404),
            toastTarget: controller.content.focusedView,
            toastHandler: { view, _ in toastedViews.append(view) },
            alertPresenter: { alerts.append($0) }
        )
        XCTAssertEqual(orderedOutRes, .notFound(message: "Session not found"))
        XCTAssertTrue(toastedViews.isEmpty, "Ordered-out terminal view must not receive an invisible toast")
        XCTAssertEqual(alerts.map(\.messageText), ["Session not found"])
        XCTAssertEqual(manager.liveControllers.count, 1)
        XCTAssertEqual(controller.tabs.count, 1)
    }

    func testCopySessionLinkWritesCanonicalURLWithUIDAndShowsToast() {
        var copied: [String] = []
        var toasts: [String] = []
        let localUID = "11112222333344445555666677778888"
        let remoteUID = "abcdef0123456789abcdef0123456789"
        manager.panes[.local(42)] = makePaneInfo(.local(42), uid: localUID)
        manager.panes[PaneKey("devbox", 7)] = makePaneInfo(PaneKey("devbox", 7), uid: remoteUID)

        let localResult = manager.copySessionLink(
            for: .local(42),
            pasteboardWriter: { copied.append($0); return true },
            toastHandler: { toasts.append($0) }
        )
        XCTAssertEqual(localResult, "thurm://session?pane=42&uid=\(localUID)")

        let remoteResult = manager.copySessionLink(
            for: PaneKey("devbox", 7),
            pasteboardWriter: { copied.append($0); return true },
            toastHandler: { toasts.append($0) }
        )
        XCTAssertEqual(remoteResult, "thurm://session?host=devbox&pane=7&uid=\(remoteUID)")

        // Legacy daemon without CAP_PANE_UID must NOT silently copy an unpinned URL.
        manager.sessionLinkTransport = SessionLinkTransport(
            isConnected: { $0 == localHost },
            isConnecting: { _ in false },
            supportsPaneUID: { _ in false },
            connectionEpoch: { _ in 1 },
            remoteStatus: { _ in nil },
            fetchPaneInfoAsync: { _, completion in
                XCTFail("Should not query PaneInfo when daemon lacks CAP_PANE_UID")
                completion(nil)
            }
        )
        let legacyResult = manager.copySessionLink(
            for: .local(99),
            pasteboardWriter: { copied.append($0); return true },
            toastHandler: { toasts.append($0) }
        )
        XCTAssertNil(legacyResult)

        // Disconnected remote host without cached UID must NOT silently copy an unpinned URL.
        let offlineResult = manager.copySessionLink(
            for: PaneKey("offline-box", 5),
            pasteboardWriter: { copied.append($0); return true },
            toastHandler: { toasts.append($0) }
        )
        XCTAssertNil(offlineResult)

        let invalidResult = manager.copySessionLink(
            for: .local(0),
            pasteboardWriter: { copied.append($0); return true },
            toastHandler: { toasts.append($0) }
        )
        XCTAssertNil(invalidResult)

        XCTAssertEqual(copied, [
            "thurm://session?pane=42&uid=\(localUID)",
            "thurm://session?host=devbox&pane=7&uid=\(remoteUID)",
        ])
        XCTAssertEqual(toasts, [
            "Copied session link",
            "Copied session link",
            "Session link unavailable — update daemon to copy verified links",
            "Session link unavailable — host is not connected",
        ])
    }

    func testCopySessionLinkFetchesMissingMetadataAsyncGuardedByConnectionEpoch() throws {
        let pane = PaneKey("devbox", 14)
        let fetchedUID = "fedcba9876543210fedcba9876543210"
        manager.isHostConnectedForTesting = { $0 == localHost || $0 == "devbox" }

        // Helper box so @MainActor test closures stay Swift-6-warning-free.
        @MainActor final class StateBox<T> {
            var value: T
            init(_ value: T) { self.value = value }
        }
        let currentEpoch = StateBox(10)
        let pendingFetch = StateBox<(@MainActor @Sendable (PaneInfo?) -> Void)?>(nil)
        manager.sessionLinkTransport = SessionLinkTransport(
            isConnected: { $0 == localHost || $0 == "devbox" },
            isConnecting: { _ in false },
            supportsPaneUID: { _ in true },
            connectionEpoch: { _ in currentEpoch.value },
            remoteStatus: { _ in nil },
            fetchPaneInfoAsync: { requested, completion in
                XCTAssertEqual(requested, pane)
                pendingFetch.value = completion
            }
        )

        // 1. Missing cached metadata on an identity-capable connection loads PaneInfo asynchronously
        //    and copies the verified UID-bearing URL when the connection epoch still matches.
        var copied: [String] = []
        var toasts: [String] = []
        var completed: [String?] = []
        let syncResult = manager.copySessionLink(
            for: pane,
            pasteboardChangeCount: { 42 },
            pasteboardWriter: { copied.append($0); return true },
            toastHandler: { toasts.append($0) },
            completion: { completed.append($0) }
        )
        XCTAssertNil(syncResult, "Missing metadata must resolve asynchronously, never copy nil-UID synchronously")
        XCTAssertTrue(copied.isEmpty)
        XCTAssertNotNil(pendingFetch.value)

        let fetchedInfo = makePaneInfo(pane, uid: fetchedUID, title: "remote-zsh")
        pendingFetch.value?(fetchedInfo)
        XCTAssertEqual(copied, ["thurm://session?host=devbox&pane=14&uid=\(fetchedUID)"])
        XCTAssertEqual(toasts, ["Copied session link"])
        XCTAssertEqual(completed, ["thurm://session?host=devbox&pane=14&uid=\(fetchedUID)"])
        XCTAssertNil(
            manager.panes[pane],
            "Async copy reply must not populate or reinsert pane metadata (e.g. after a pane closes)"
        )

        // 1b. If a newer live PaneInfo update arrives before the delayed copy reply completes,
        //     the delayed copy must NOT replace the newer live pane metadata.
        copied.removeAll()
        toasts.removeAll()
        completed.removeAll()
        pendingFetch.value = nil
        _ = manager.copySessionLink(
            for: pane,
            pasteboardChangeCount: { 42 },
            pasteboardWriter: { copied.append($0); return true },
            toastHandler: { toasts.append($0) },
            completion: { completed.append($0) }
        )
        XCTAssertNotNil(pendingFetch.value)
        let newerLiveInfo = makePaneInfo(pane, uid: fetchedUID, title: "live-updated-title")
        manager.panes[pane] = newerLiveInfo
        let staleReplyInfo = makePaneInfo(pane, uid: fetchedUID, title: "stale-snapshot-title")
        pendingFetch.value?(staleReplyInfo)
        XCTAssertEqual(copied, ["thurm://session?host=devbox&pane=14&uid=\(fetchedUID)"])
        XCTAssertEqual(toasts, ["Copied session link"])
        XCTAssertEqual(completed, ["thurm://session?host=devbox&pane=14&uid=\(fetchedUID)"])
        XCTAssertEqual(
            manager.panes[pane]?.title,
            "live-updated-title",
            "Delayed copy reply must not overwrite newer live pane metadata"
        )

        // 2. If the connection epoch advances while PaneInfo is in flight, refuse the stale reply.
        manager.panes.removeValue(forKey: pane)
        copied.removeAll()
        toasts.removeAll()
        completed.removeAll()
        pendingFetch.value = nil
        _ = manager.copySessionLink(
            for: pane,
            pasteboardChangeCount: { 42 },
            pasteboardWriter: { copied.append($0); return true },
            toastHandler: { toasts.append($0) },
            completion: { completed.append($0) }
        )
        XCTAssertNotNil(pendingFetch.value)
        currentEpoch.value = 11
        pendingFetch.value?(fetchedInfo)
        XCTAssertTrue(copied.isEmpty)
        XCTAssertEqual(toasts, ["Session link unavailable — could not verify session identity"])
        XCTAssertEqual(completed, [nil])

        // 3. If the daemon returns a PaneInfo without a valid UID, refuse and show notice.
        copied.removeAll()
        toasts.removeAll()
        completed.removeAll()
        pendingFetch.value = nil
        _ = manager.copySessionLink(
            for: pane,
            pasteboardChangeCount: { 42 },
            pasteboardWriter: { copied.append($0); return true },
            toastHandler: { toasts.append($0) },
            completion: { completed.append($0) }
        )
        pendingFetch.value?(makePaneInfo(pane, uid: nil, title: "no-uid"))
        XCTAssertTrue(copied.isEmpty)
        XCTAssertEqual(toasts, ["Session link unavailable — could not verify session identity"])
        XCTAssertEqual(completed, [nil])

        // 4. If the daemon returns a valid UID for a DIFFERENT pane on the same host, refuse.
        copied.removeAll()
        toasts.removeAll()
        completed.removeAll()
        pendingFetch.value = nil
        _ = manager.copySessionLink(
            for: pane,
            pasteboardChangeCount: { 42 },
            pasteboardWriter: { copied.append($0); return true },
            toastHandler: { toasts.append($0) },
            completion: { completed.append($0) }
        )
        let deliverWrongPaneReply = try XCTUnwrap(pendingFetch.value)
        deliverWrongPaneReply(makePaneInfo(PaneKey("devbox", 99), uid: fetchedUID, title: "wrong-pane"))
        XCTAssertTrue(copied.isEmpty)
        XCTAssertEqual(toasts, ["Session link unavailable — could not verify session identity"])
        XCTAssertEqual(completed, [nil])
    }

    func testDelayedSessionLinkCopyDoesNotOverwriteNewerCopyOrPasteboardChange() throws {
        @MainActor final class StateBox<T> {
            var value: T
            init(_ value: T) { self.value = value }
        }
        let slowPane = PaneKey("devbox", 21)
        let slowPane2 = PaneKey("devbox", 22)
        let fastPane = PaneKey("devbox", 23)
        let slowUID = "aaaa0000bbbb1111cccc2222dddd3333"
        let slowUID2 = "eeee0000ffff11112222333344445555"
        let fastUID = "1234567890abcdef1234567890abcdef"

        manager.isHostConnectedForTesting = { $0 == localHost || $0 == "devbox" }
        manager.panes[fastPane] = makePaneInfo(fastPane, uid: fastUID, title: "fast")

        let pendingFetches = StateBox<[PaneKey: @MainActor @Sendable (PaneInfo?) -> Void]>([:])
        manager.sessionLinkTransport = SessionLinkTransport(
            isConnected: { $0 == localHost || $0 == "devbox" },
            isConnecting: { _ in false },
            supportsPaneUID: { _ in true },
            connectionEpoch: { _ in 7 },
            remoteStatus: { _ in nil },
            fetchPaneInfoAsync: { requested, completion in
                pendingFetches.value[requested] = completion
            }
        )

        // Use an isolated pasteboard so this test exercises real NSPasteboard.changeCount
        // without touching the user's general pasteboard.
        let pasteboard = NSPasteboard.withUniqueName()
        defer { pasteboard.releaseGlobally() }

        // 1. Intervening external clipboard write survives a delayed PaneInfo reply.
        var toasts: [String] = []
        var slowCompleted: [String?] = []
        _ = manager.copySessionLink(
            for: slowPane,
            pasteboard: pasteboard,
            toastHandler: { toasts.append($0) },
            completion: { slowCompleted.append($0) }
        )
        XCTAssertNotNil(pendingFetches.value[slowPane])

        XCTAssertTrue(PasteboardCache.shared.writeString("user copied other text", to: pasteboard))
        pendingFetches.value[slowPane]?(makePaneInfo(slowPane, uid: slowUID, title: "slow"))
        XCTAssertEqual(slowCompleted, [nil])
        XCTAssertTrue(toasts.isEmpty, "Superseded delayed copy must not show a toast")
        XCTAssertEqual(
            pasteboard.string(forType: .string),
            "user copied other text",
            "External clipboard write must survive delayed PaneInfo reply"
        )

        // 2. A newer synchronous cached session-link copy survives a slower in-flight copy,
        //    both on a real pasteboard and via injectable clipboard closures with constant changeCount.
        toasts.removeAll()
        slowCompleted.removeAll()
        pendingFetches.value.removeAll()
        _ = manager.copySessionLink(
            for: slowPane,
            pasteboard: pasteboard,
            toastHandler: { toasts.append($0) },
            completion: { slowCompleted.append($0) }
        )
        let fastURL = try XCTUnwrap(manager.copySessionLink(
            for: fastPane,
            pasteboard: pasteboard,
            toastHandler: { toasts.append($0) }
        ))
        XCTAssertEqual(fastURL, "thurm://session?host=devbox&pane=23&uid=\(fastUID)")
        XCTAssertEqual(pasteboard.string(forType: .string), fastURL)

        pendingFetches.value[slowPane]?(makePaneInfo(slowPane, uid: slowUID, title: "slow"))
        XCTAssertEqual(slowCompleted, [nil])
        XCTAssertEqual(toasts, ["Copied session link"])
        XCTAssertEqual(
            pasteboard.string(forType: .string),
            fastURL,
            "Newer cached session-link copy must survive delayed PaneInfo reply"
        )

        // 2b. Verify request token alone blocks overwrite via injectable seam even if changeCount stays fixed.
        var written: [String] = []
        toasts.removeAll()
        slowCompleted.removeAll()
        pendingFetches.value.removeAll()
        _ = manager.copySessionLink(
            for: slowPane,
            pasteboardChangeCount: { 100 },
            pasteboardWriter: { written.append($0); return true },
            toastHandler: { toasts.append($0) },
            completion: { slowCompleted.append($0) }
        )
        _ = manager.copySessionLink(
            for: fastPane,
            pasteboardChangeCount: { 100 },
            pasteboardWriter: { written.append($0); return true },
            toastHandler: { toasts.append($0) }
        )
        pendingFetches.value[slowPane]?(makePaneInfo(slowPane, uid: slowUID, title: "slow"))
        XCTAssertEqual(slowCompleted, [nil])
        XCTAssertEqual(written, [fastURL])
        XCTAssertEqual(toasts, ["Copied session link"])

        // 3. When two async lookups overlap, the older reply is discarded and the newer one publishes.
        toasts.removeAll()
        var firstCompleted: [String?] = []
        var secondCompleted: [String?] = []
        pendingFetches.value.removeAll()
        _ = manager.copySessionLink(
            for: slowPane,
            pasteboard: pasteboard,
            toastHandler: { toasts.append($0) },
            completion: { firstCompleted.append($0) }
        )
        _ = manager.copySessionLink(
            for: slowPane2,
            pasteboard: pasteboard,
            toastHandler: { toasts.append($0) },
            completion: { secondCompleted.append($0) }
        )
        pendingFetches.value[slowPane]?(makePaneInfo(slowPane, uid: slowUID, title: "slow-1"))
        XCTAssertEqual(firstCompleted, [nil])
        XCTAssertTrue(toasts.isEmpty)

        pendingFetches.value[slowPane2]?(makePaneInfo(slowPane2, uid: slowUID2, title: "slow-2"))
        let expectedSecondURL = "thurm://session?host=devbox&pane=22&uid=\(slowUID2)"
        XCTAssertEqual(secondCompleted, [expectedSecondURL])
        XCTAssertEqual(toasts, ["Copied session link"])
        XCTAssertEqual(pasteboard.string(forType: .string), expectedSecondURL)
    }

    func testColdLaunchRemoteLinkSurvivesReconnectingAndAutomaticRetriesBeforeFocusing() throws {
        @MainActor final class StateBox<T> {
            var value: T
            init(_ value: T) { self.value = value }
        }
        let remoteHost = "retry-box"
        let pane = PaneKey(remoteHost, 9)
        let otherPane = PaneKey(remoteHost, 10)
        let expectedUID = "fedc0123ba987654fedc0123ba987654"

        defer {
            Remotes.shared.clearRetryState(remoteHost)
            Remotes.shared.setStatusForTesting(nil, for: remoteHost)
        }

        let ws = Workspace(id: 9055, name: "RetryBox", host: remoteHost)
        manager.workspaces = [ws]
        manager.config.remoteNames = [remoteHost]
        let tabOther = TabItem(root: .leaf(otherPane), focused: otherPane, zoomed: nil)
        let tabTarget = TabItem(root: .leaf(pane), focused: pane, zoomed: nil)
        let controller = makeSingleWindow(workspace: ws, tabs: [tabOther, tabTarget], selectedIndex: 0)
        XCTAssertTrue(controller.selectedTab === tabOther)

        let remoteConnected = StateBox(false)
        manager.isHostConnectedForTesting = { $0 == localHost || ($0 == remoteHost && remoteConnected.value) }
        manager.sessionLinkTransport = SessionLinkTransport(
            isConnected: { $0 == localHost || ($0 == remoteHost && remoteConnected.value) },
            isConnecting: { _ in false },
            hasPendingRetry: { Remotes.shared.connectRetries[$0] != nil },
            supportsPaneUID: { _ in true },
            connectionEpoch: { _ in 1 },
            remoteStatus: { Remotes.shared.statuses[$0] },
            fetchPaneInfoAsync: { _, completion in completion(nil) }
        )
        manager.startupPendingRemoteHosts = [remoteHost]
        manager.sessionLinkReconciliationTimeout = 5.0

        // 1. connecting -> reconnecting (supervisor starting daemon over SSH) -> automatic retries
        //    -> connected -> initial pane snapshot focuses the restored tab.
        Remotes.shared.handleStatusForTesting([
            "name": remoteHost,
            "host": remoteHost,
            "phase": "connecting",
            "transport": "tailnet",
        ])

        var notices: [String] = []
        var resolved: [ExternalRoute.SessionLinkResolution] = []
        let target = SessionLinkTarget(pane, uid: expectedUID)
        XCTAssertNil(manager.openSessionLinkWhenReady(
            target,
            toastHandler: { _, msg in notices.append(msg) },
            alertPresenter: { notices.append($0.messageText) },
            onResolved: { resolved.append($0) }
        ))
        XCTAssertEqual(manager.pendingRemoteSessionLinks[remoteHost]?.count, 1)

        // Supervisor reports `reconnecting` while starting remote daemon: must NOT drain queue or
        // clear startup readiness.
        Remotes.shared.handleStatusForTesting([
            "name": remoteHost,
            "host": remoteHost,
            "phase": "reconnecting",
            "transport": "tailnet",
        ])
        XCTAssertTrue(manager.startupPendingRemoteHosts.contains(remoteHost))
        XCTAssertTrue(manager.isAwaitingRemoteReconciliation(for: remoteHost))
        XCTAssertEqual(manager.pendingRemoteSessionLinks[remoteHost]?.count, 1)
        XCTAssertTrue(resolved.isEmpty)
        XCTAssertTrue(notices.isEmpty)

        // A second cold-launch link arriving while already in `reconnecting` also queues instead
        // of failing immediately.
        var secondResolved: [ExternalRoute.SessionLinkResolution] = []
        XCTAssertNil(manager.openSessionLinkWhenReady(
            target,
            toastHandler: { _, msg in notices.append(msg) },
            alertPresenter: { notices.append($0.messageText) },
            onResolved: { secondResolved.append($0) }
        ))
        XCTAssertEqual(manager.pendingRemoteSessionLinks[remoteHost]?.count, 2)

        // Swift automatic retry branches (`connectFailed` and transient `connectDirectFailed`)
        // must also retain queued links rather than draining them prematurely.
        var scheduledRetries = 0
        Remotes.shared.connectFailed(remoteHost, "daemon still starting") { _, _, _ in
            scheduledRetries += 1
        }
        XCTAssertEqual(scheduledRetries, 1)
        XCTAssertEqual(manager.pendingRemoteSessionLinks[remoteHost]?.count, 2)
        XCTAssertTrue(manager.isAwaitingRemoteReconciliation(for: remoteHost))

        let transientErr = DirectHostConnectError(
            kind: .failed,
            message: "connection refused",
            fingerprint: nil,
            url: nil
        )
        Remotes.shared.connectDirectFailed(remoteHost, transientErr) { _, _, _ in
            scheduledRetries += 1
        }
        XCTAssertEqual(scheduledRetries, 2)
        XCTAssertEqual(manager.pendingRemoteSessionLinks[remoteHost]?.count, 2)
        XCTAssertTrue(manager.isAwaitingRemoteReconciliation(for: remoteHost))
        XCTAssertTrue(resolved.isEmpty)
        XCTAssertTrue(notices.isEmpty)

        // Even if startupPendingRemoteHosts were already cleared and the supervisor status is a
        // direct connecting state (with isConnecting == false), an active scheduled retry
        // (`connectRetries[host] != nil`) is still the sole reason reconciliation stays pending.
        manager.startupPendingRemoteHosts.remove(remoteHost)
        Remotes.shared.setStatusForTesting(
            RemoteStatus(name: remoteHost, host: remoteHost, phase: "connecting", transport: "direct"),
            for: remoteHost
        )
        XCTAssertTrue(manager.isAwaitingRemoteReconciliation(for: remoteHost))
        manager.startupPendingRemoteHosts.insert(remoteHost)

        // Now the host connects and delivers the initial pane snapshot through production
        // `finishRemoteConnected`: the second open superseded the first, so only the newer open resolves.
        Remotes.shared.clearRetryState(remoteHost)
        remoteConnected.value = true
        Remotes.shared.setStatusForTesting(
            RemoteStatus(name: remoteHost, host: remoteHost, phase: "connected", transport: "tailnet"),
            for: remoteHost
        )
        manager.finishRemoteConnected(
            remoteHost,
            epoch: 1,
            fetched: [makePaneInfo(pane, uid: expectedUID, title: "remote-zsh")],
            remoteLayout: nil,
            isDirectHost: false
        )
        XCTAssertTrue(resolved.isEmpty, "Earlier queued open must be superseded by the newer open")
        XCTAssertEqual(secondResolved, [.focus(pane)])
        XCTAssertTrue(notices.isEmpty)
        XCTAssertNil(manager.pendingRemoteSessionLinks[remoteHost])
        XCTAssertTrue(controller.selectedTab === tabTarget)
        XCTAssertEqual(controller.focusedPane, pane)

        // 2. Attention-class `connectDirectFailed` MUST still drain queued links immediately.
        manager.panes.removeValue(forKey: pane)
        remoteConnected.value = false
        Remotes.shared.setStatusForTesting(
            RemoteStatus(name: remoteHost, host: remoteHost, phase: "connecting", transport: "direct"),
            for: remoteHost
        )
        manager.startupPendingRemoteHosts = [remoteHost]
        notices.removeAll()
        resolved.removeAll()
        XCTAssertNil(manager.openSessionLinkWhenReady(
            target,
            toastHandler: { _, msg in notices.append(msg) },
            alertPresenter: { notices.append($0.messageText) },
            onResolved: { resolved.append($0) }
        ))
        let attentionErr = DirectHostConnectError(
            kind: .authFailed,
            message: "publickey rejected",
            fingerprint: nil,
            url: nil
        )
        Remotes.shared.connectDirectFailed(remoteHost, attentionErr) { _, _, _ in
            XCTFail("Attention-class error must not schedule automatic retry")
        }
        XCTAssertEqual(resolved, [.notFound(message: "Host \"retry-box\" is not connected")])
        XCTAssertEqual(notices, ["Host \"retry-box\" is not connected"])
        XCTAssertNil(manager.pendingRemoteSessionLinks[remoteHost])
        XCTAssertFalse(manager.isAwaitingRemoteReconciliation(for: remoteHost))
    }

    func testColdLaunchRemoteLinkWaitsForInitialPaneReconciliationAndHandlesFailureAndTimeout() throws {
        @MainActor final class StateBox<T> {
            var value: T
            init(_ value: T) { self.value = value }
        }
        let remoteHost = "devbox"
        let pane = PaneKey(remoteHost, 7)
        let otherPane = PaneKey(remoteHost, 8)
        let expectedUID = "0123456789abcdef0123456789abcdef"

        let ws = Workspace(id: 9050, name: "Devbox", host: remoteHost)
        manager.workspaces = [ws]
        manager.config.remoteNames = [remoteHost]
        // Restored saved remote tabs exist in the window, while remote PaneInfo has not yet arrived.
        let tabOther = TabItem(root: .leaf(otherPane), focused: otherPane, zoomed: nil)
        let tabTarget = TabItem(root: .leaf(pane), focused: pane, zoomed: nil)
        let controller = makeSingleWindow(workspace: ws, tabs: [tabOther, tabTarget], selectedIndex: 0)
        XCTAssertTrue(controller.selectedTab === tabOther)

        let remoteConnected = StateBox(false)
        let remoteStatus = StateBox<RemoteStatus?>(
            RemoteStatus(name: remoteHost, host: remoteHost, phase: "connecting")
        )
        manager.isHostConnectedForTesting = { $0 == localHost || ($0 == remoteHost && remoteConnected.value) }
        manager.sessionLinkTransport = SessionLinkTransport(
            isConnected: { $0 == localHost || ($0 == remoteHost && remoteConnected.value) },
            isConnecting: { $0 == remoteHost && !remoteConnected.value },
            supportsPaneUID: { _ in true },
            connectionEpoch: { _ in 1 },
            remoteStatus: { $0 == remoteHost ? remoteStatus.value : nil },
            fetchPaneInfoAsync: { _, completion in completion(nil) }
        )
        manager.startupPendingRemoteHosts = [remoteHost]
        manager.sessionLinkReconciliationTimeout = 5.0

        // 1. Cold-launch link arrives before finishRemoteConnected: must queue instead of failing.
        var notices: [String] = []
        var resolved: [ExternalRoute.SessionLinkResolution] = []
        let target = SessionLinkTarget(pane, uid: expectedUID)
        let immediate = manager.openSessionLinkWhenReady(
            target,
            toastHandler: { _, msg in notices.append(msg) },
            alertPresenter: { notices.append($0.messageText) },
            onResolved: { resolved.append($0) }
        )
        XCTAssertNil(immediate, "Pinned remote link must wait for initial remote pane reconciliation")
        XCTAssertTrue(notices.isEmpty)
        XCTAssertTrue(resolved.isEmpty)
        XCTAssertEqual(manager.pendingRemoteSessionLinks[remoteHost]?.count, 1)

        // Initial remote pane snapshot arrives through production `finishRemoteConnected` with
        // matching UID -> queued link focuses the tab!
        remoteConnected.value = true
        remoteStatus.value = RemoteStatus(name: remoteHost, host: remoteHost, phase: "connected")
        manager.finishRemoteConnected(
            remoteHost,
            epoch: 1,
            fetched: [
                makePaneInfo(otherPane, uid: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb", title: "other"),
                makePaneInfo(pane, uid: expectedUID, title: "remote-shell"),
            ],
            remoteLayout: nil,
            isDirectHost: false
        )
        XCTAssertEqual(resolved, [.focus(pane)])
        XCTAssertTrue(notices.isEmpty)
        XCTAssertNil(manager.pendingRemoteSessionLinks[remoteHost])
        XCTAssertTrue(controller.selectedTab === tabTarget)
        XCTAssertEqual(controller.focusedPane, pane)

        // 1b. Production reconnect placement path: target pane is initially ABSENT from the tab
        //     layout and is adopted by `finishRemoteConnected` before the queued link drains.
        let unplacedPane = PaneKey(remoteHost, 99)
        let unplacedUID = "99999999888888887777777766666666"
        XCTAssertFalse(manager.hasSessionPane(unplacedPane))
        remoteConnected.value = false
        remoteStatus.value = RemoteStatus(name: remoteHost, host: remoteHost, phase: "connecting")
        manager.startupPendingRemoteHosts = [remoteHost]
        notices.removeAll()
        resolved.removeAll()
        XCTAssertNil(manager.openSessionLinkWhenReady(
            SessionLinkTarget(unplacedPane, uid: unplacedUID),
            toastHandler: { _, msg in notices.append(msg) },
            alertPresenter: { notices.append($0.messageText) },
            onResolved: { resolved.append($0) }
        ))
        XCTAssertEqual(manager.pendingRemoteSessionLinks[remoteHost]?.count, 1)
        XCTAssertFalse(manager.hasSessionPane(unplacedPane))

        remoteConnected.value = true
        remoteStatus.value = RemoteStatus(name: remoteHost, host: remoteHost, phase: "connected")
        manager.finishRemoteConnected(
            remoteHost,
            epoch: 1,
            fetched: [
                makePaneInfo(otherPane, uid: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb", title: "other"),
                makePaneInfo(pane, uid: expectedUID, title: "remote-shell"),
                makePaneInfo(unplacedPane, uid: unplacedUID, title: "newly-adopted"),
            ],
            remoteLayout: nil,
            isDirectHost: false
        )
        XCTAssertTrue(manager.hasSessionPane(unplacedPane))
        XCTAssertEqual(resolved, [.focus(unplacedPane)])
        XCTAssertTrue(notices.isEmpty)
        XCTAssertEqual(controller.focusedPane, unplacedPane)

        // 2. Terminal connection failure drains queued target immediately with failure feedback.
        manager.panes.removeValue(forKey: pane)
        remoteConnected.value = false
        remoteStatus.value = RemoteStatus(name: remoteHost, host: remoteHost, phase: "connecting")
        manager.startupPendingRemoteHosts = [remoteHost]
        notices.removeAll()
        resolved.removeAll()
        XCTAssertNil(manager.openSessionLinkWhenReady(
            target,
            toastHandler: { _, msg in notices.append(msg) },
            alertPresenter: { notices.append($0.messageText) },
            onResolved: { resolved.append($0) }
        ))
        remoteStatus.value = RemoteStatus(name: remoteHost, host: remoteHost, phase: "needs_attention")
        manager.noteRemoteReconciliationFailed(remoteHost)
        XCTAssertEqual(resolved, [.notFound(message: "Host \"devbox\" is not connected")])
        XCTAssertEqual(notices, ["Host \"devbox\" is not connected"])
        XCTAssertNil(manager.pendingRemoteSessionLinks[remoteHost])

        // 3. When host is already in a terminal phase, openSessionLinkWhenReady fails immediately without queuing.
        notices.removeAll()
        resolved.removeAll()
        let terminalResult = manager.openSessionLinkWhenReady(
            target,
            toastHandler: { _, msg in notices.append(msg) },
            alertPresenter: { notices.append($0.messageText) },
            onResolved: { resolved.append($0) }
        )
        XCTAssertEqual(terminalResult, .notFound(message: "Host \"devbox\" is not connected"))
        XCTAssertEqual(notices, ["Host \"devbox\" is not connected"])
        XCTAssertNil(manager.pendingRemoteSessionLinks[remoteHost])

        // 4. Bounded timeout clears queued target and reports failure when reconciliation never finishes.
        remoteStatus.value = RemoteStatus(name: remoteHost, host: remoteHost, phase: "connecting")
        manager.startupPendingRemoteHosts = [remoteHost]
        manager.sessionLinkReconciliationTimeout = 0.05
        notices.removeAll()
        resolved.removeAll()
        let exp = expectation(description: "reconciliation timeout drains queued link")
        XCTAssertNil(manager.openSessionLinkWhenReady(
            target,
            toastHandler: { _, msg in notices.append(msg) },
            alertPresenter: { notices.append($0.messageText) },
            onResolved: { res in
                resolved.append(res)
                exp.fulfill()
            }
        ))
        wait(for: [exp], timeout: 1.0)
        XCTAssertEqual(resolved, [.notFound(message: "Host \"devbox\" is not connected")])
        XCTAssertEqual(notices, ["Host \"devbox\" is not connected"])
        XCTAssertNil(manager.pendingRemoteSessionLinks[remoteHost])
    }

    func testReopeningExpiredRemoteLinkWhileSupervisorReconnectingWaitsAndFocusesOnSnapshot() throws {
        @MainActor final class StateBox<T> {
            var value: T
            init(_ value: T) { self.value = value }
        }
        let remoteHost = "tailnet-box"
        let pane = PaneKey(remoteHost, 12)
        let otherPane = PaneKey(remoteHost, 13)
        let expectedUID = "00112233445566778899aabbccddeeff"

        let ws = Workspace(id: 9058, name: "TailnetBox", host: remoteHost)
        manager.workspaces = [ws]
        manager.config.remoteNames = [remoteHost]
        let tabOther = TabItem(root: .leaf(otherPane), focused: otherPane, zoomed: nil)
        let tabTarget = TabItem(root: .leaf(pane), focused: pane, zoomed: nil)
        let controller = makeSingleWindow(workspace: ws, tabs: [tabOther, tabTarget], selectedIndex: 0)
        XCTAssertTrue(controller.selectedTab === tabOther)

        let remoteConnected = StateBox(false)
        let remoteStatus = StateBox<RemoteStatus?>(
            RemoteStatus(
                name: remoteHost,
                host: remoteHost,
                phase: "reconnecting",
                retryAt: Date().addingTimeInterval(2),
                transport: "tailnet"
            )
        )
        manager.isHostConnectedForTesting = { $0 == localHost || ($0 == remoteHost && remoteConnected.value) }
        manager.sessionLinkTransport = SessionLinkTransport(
            isConnected: { $0 == localHost || ($0 == remoteHost && remoteConnected.value) },
            isConnecting: { _ in false },
            hasPendingRetry: { _ in false },
            supportsPaneUID: { _ in true },
            connectionEpoch: { _ in 1 },
            remoteStatus: { $0 == remoteHost ? remoteStatus.value : nil },
            fetchPaneInfoAsync: { _, completion in completion(nil) }
        )

        // 1. Expire the only queued link during cold launch so startupPendingRemoteHosts is cleared.
        manager.startupPendingRemoteHosts = [remoteHost]
        manager.sessionLinkReconciliationTimeout = 0.05
        let target = SessionLinkTarget(pane, uid: expectedUID)
        var notices: [String] = []
        var resolved: [ExternalRoute.SessionLinkResolution] = []
        let expiredExp = expectation(description: "first queued link expires")
        XCTAssertNil(manager.openSessionLinkWhenReady(
            target,
            toastHandler: { _, msg in notices.append(msg) },
            alertPresenter: { notices.append($0.messageText) },
            onResolved: { res in
                resolved.append(res)
                expiredExp.fulfill()
            }
        ))
        wait(for: [expiredExp], timeout: 1.0)
        XCTAssertEqual(resolved, [.notFound(message: "Host \"tailnet-box\" is not connected")])
        XCTAssertEqual(notices, ["Host \"tailnet-box\" is not connected"])
        XCTAssertNil(manager.pendingRemoteSessionLinks[remoteHost])
        XCTAssertFalse(
            manager.startupPendingRemoteHosts.contains(remoteHost),
            "Expiring the last queued link clears startupPendingRemoteHosts"
        )

        // 2. Non-direct supervisor still in reconnecting/connecting is recognized as pending
        //    reconciliation even with isConnecting == false and hasPendingRetry == false, while
        //    direct offline hosts and terminal phases are NOT.
        XCTAssertTrue(manager.isAwaitingRemoteReconciliation(for: remoteHost))
        remoteStatus.value = RemoteStatus(name: remoteHost, host: remoteHost, phase: "connecting", transport: "tailnet")
        XCTAssertTrue(manager.isAwaitingRemoteReconciliation(for: remoteHost))
        remoteStatus.value = RemoteStatus(name: remoteHost, host: remoteHost, phase: "reconnecting", transport: "direct")
        XCTAssertFalse(manager.isAwaitingRemoteReconciliation(for: remoteHost))
        remoteStatus.value = RemoteStatus(name: remoteHost, host: remoteHost, phase: "needs_attention", transport: "tailnet")
        XCTAssertFalse(manager.isAwaitingRemoteReconciliation(for: remoteHost))

        // 3. Reopen the link while the tailnet supervisor is still reconnecting (with its own
        //    bounded wait budget), then deliver the matching pane snapshot and verify focus.
        remoteStatus.value = RemoteStatus(
            name: remoteHost,
            host: remoteHost,
            phase: "reconnecting",
            retryAt: Date().addingTimeInterval(2),
            transport: "tailnet"
        )
        manager.sessionLinkReconciliationTimeout = 5.0
        notices.removeAll()
        resolved.removeAll()
        XCTAssertNil(manager.openSessionLinkWhenReady(
            target,
            toastHandler: { _, msg in notices.append(msg) },
            alertPresenter: { notices.append($0.messageText) },
            onResolved: { resolved.append($0) }
        ))
        XCTAssertEqual(manager.pendingRemoteSessionLinks[remoteHost]?.count, 1)
        XCTAssertTrue(resolved.isEmpty)
        XCTAssertTrue(notices.isEmpty)

        remoteConnected.value = true
        remoteStatus.value = RemoteStatus(name: remoteHost, host: remoteHost, phase: "connected", transport: "tailnet")
        manager.finishRemoteConnected(
            remoteHost,
            epoch: 1,
            fetched: [makePaneInfo(pane, uid: expectedUID, title: "remote-shell")],
            remoteLayout: nil,
            isDirectHost: false
        )
        XCTAssertEqual(resolved, [.focus(pane)])
        XCTAssertTrue(notices.isEmpty)
        XCTAssertNil(manager.pendingRemoteSessionLinks[remoteHost])
        XCTAssertTrue(controller.selectedTab === tabTarget)
        XCTAssertEqual(controller.focusedPane, pane)
    }

    func testOpenSessionLinkWhenReadyVerifiesMissingCachedUIDAfterCopyWithoutMutatingCache() throws {
        @MainActor final class StateBox<T> {
            var value: T
            init(_ value: T) { self.value = value }
        }
        let remoteHost = "devbox"
        let pane = PaneKey(remoteHost, 14)
        let otherPane = PaneKey(remoteHost, 15)
        let expectedUID = "fedcba9876543210fedcba9876543210"

        let ws = Workspace(id: 9059, name: "Devbox", host: remoteHost)
        manager.workspaces = [ws]
        manager.config.remoteNames = [remoteHost]
        // Tab is placed (e.g. via syncExternalRemoteLayout), while live metadata in `panes` has
        // not yet arrived from refreshMissingRemotePaneInfos.
        let tabOther = TabItem(root: .leaf(otherPane), focused: otherPane, zoomed: nil)
        let tabTarget = TabItem(root: .leaf(pane), focused: pane, zoomed: nil)
        let controller = makeSingleWindow(workspace: ws, tabs: [tabOther, tabTarget], selectedIndex: 0)
        XCTAssertTrue(controller.selectedTab === tabOther)
        XCTAssertNil(manager.panes[pane])

        let remoteConnected = StateBox(true)
        let currentEpoch = StateBox(42)
        let pendingFetch = StateBox<(@MainActor @Sendable (PaneInfo?) -> Void)?>(nil)
        manager.isHostConnectedForTesting = { $0 == localHost || ($0 == remoteHost && remoteConnected.value) }
        manager.sessionLinkTransport = SessionLinkTransport(
            isConnected: { $0 == localHost || ($0 == remoteHost && remoteConnected.value) },
            isConnecting: { _ in false },
            supportsPaneUID: { _ in true },
            connectionEpoch: { _ in currentEpoch.value },
            remoteStatus: { $0 == remoteHost ? RemoteStatus(name: remoteHost, host: remoteHost, phase: "connected", transport: "tailnet") : nil },
            fetchPaneInfoAsync: { requested, completion in
                XCTAssertEqual(requested, pane)
                pendingFetch.value = completion
            }
        )

        // 1. Copy Session Link with no cached UID: resolves UID via PaneInfo RPC without caching it.
        var copied: [String] = []
        var copyToasts: [String] = []
        XCTAssertNil(manager.copySessionLink(
            for: pane,
            pasteboardChangeCount: { 7 },
            pasteboardWriter: { copied.append($0); return true },
            toastHandler: { copyToasts.append($0) }
        ))
        XCTAssertNotNil(pendingFetch.value)
        pendingFetch.value?(makePaneInfo(pane, uid: expectedUID, title: "remote-shell"))
        pendingFetch.value = nil
        XCTAssertEqual(copied, ["thurm://session?host=devbox&pane=14&uid=\(expectedUID)"])
        XCTAssertEqual(copyToasts, ["Copied session link"])
        XCTAssertNil(manager.panes[pane])

        let copiedURL = try XCTUnwrap(copied.first)
        guard case .session(let target)? = ExternalRoute.parse(try XCTUnwrap(URL(string: copiedURL))) else {
            return XCTFail("Expected copied URL to parse as .session")
        }

        // 2. Open the copied link before any live metadata update arrives: verifies identity via
        //    PaneInfo RPC, focuses the placed tab, and does not insert the RPC snapshot into panes.
        var notices: [String] = []
        var resolved: [ExternalRoute.SessionLinkResolution] = []
        XCTAssertNil(manager.openSessionLinkWhenReady(
            target,
            toastHandler: { _, msg in notices.append(msg) },
            alertPresenter: { notices.append($0.messageText) },
            onResolved: { resolved.append($0) }
        ))
        XCTAssertNotNil(pendingFetch.value)
        pendingFetch.value?(makePaneInfo(pane, uid: expectedUID, title: "remote-shell"))
        pendingFetch.value = nil
        XCTAssertEqual(resolved, [.focus(pane)])
        XCTAssertTrue(notices.isEmpty)
        XCTAssertTrue(controller.selectedTab === tabTarget)
        XCTAssertEqual(controller.focusedPane, pane)
        XCTAssertNil(manager.panes[pane], "Open verification RPC must not write snapshot into live panes cache")

        // 3. Stale connection epoch must refuse focus and show failure feedback.
        controller.selectTab(tabOther)
        XCTAssertTrue(controller.selectedTab === tabOther)
        notices.removeAll()
        resolved.removeAll()
        XCTAssertNil(manager.openSessionLinkWhenReady(
            target,
            toastHandler: { _, msg in notices.append(msg) },
            alertPresenter: { notices.append($0.messageText) },
            onResolved: { resolved.append($0) }
        ))
        currentEpoch.value = 43
        pendingFetch.value?(makePaneInfo(pane, uid: expectedUID, title: "remote-shell"))
        pendingFetch.value = nil
        XCTAssertEqual(resolved, [.notFound(message: "Session not found")])
        XCTAssertEqual(notices, ["Session not found"])
        XCTAssertTrue(controller.selectedTab === tabOther)
        XCTAssertNil(manager.panes[pane])

        // 4. Mismatched UID or mismatched pane key must refuse focus.
        notices.removeAll()
        resolved.removeAll()
        XCTAssertNil(manager.openSessionLinkWhenReady(
            target,
            toastHandler: { _, msg in notices.append(msg) },
            alertPresenter: { notices.append($0.messageText) },
            onResolved: { resolved.append($0) }
        ))
        pendingFetch.value?(makePaneInfo(pane, uid: "11111111222222223333333344444444", title: "reused"))
        pendingFetch.value = nil
        XCTAssertEqual(resolved, [.notFound(message: "Session not found")])
        XCTAssertEqual(notices, ["Session not found"])
        XCTAssertTrue(controller.selectedTab === tabOther)

        notices.removeAll()
        resolved.removeAll()
        XCTAssertNil(manager.openSessionLinkWhenReady(
            target,
            toastHandler: { _, msg in notices.append(msg) },
            alertPresenter: { notices.append($0.messageText) },
            onResolved: { resolved.append($0) }
        ))
        pendingFetch.value?(makePaneInfo(otherPane, uid: expectedUID, title: "wrong-key"))
        pendingFetch.value = nil
        XCTAssertEqual(resolved, [.notFound(message: "Session not found")])
        XCTAssertEqual(notices, ["Session not found"])
        XCTAssertTrue(controller.selectedTab === tabOther)

        // 5. Host disconnecting while verification is in flight reports not connected and does not focus.
        notices.removeAll()
        resolved.removeAll()
        XCTAssertNil(manager.openSessionLinkWhenReady(
            target,
            toastHandler: { _, msg in notices.append(msg) },
            alertPresenter: { notices.append($0.messageText) },
            onResolved: { resolved.append($0) }
        ))
        remoteConnected.value = false
        pendingFetch.value?(makePaneInfo(pane, uid: expectedUID, title: "remote-shell"))
        pendingFetch.value = nil
        XCTAssertEqual(resolved, [.notFound(message: "Host \"devbox\" is not connected")])
        XCTAssertEqual(notices, ["Host \"devbox\" is not connected"])
        XCTAssertTrue(controller.selectedTab === tabOther)

        // 6. Pane closed/unplaced while verification is in flight refuses focus.
        remoteConnected.value = true
        manager.undoCloseTransport = UndoCloseTransport(
            isConnected: { _ in true },
            supportsUndoClose: { _ in false },
            closePaneUndoableAsync: { _, _, done in done(false) },
            closePanesUndoableAsync: { _, _, _, done in done(false) },
            undoCloseAsync: { _, done in done(nil) },
            sendClosePane: { _ in },
            currentEventSeq: { _ in 1 }
        )
        notices.removeAll()
        resolved.removeAll()
        XCTAssertNil(manager.openSessionLinkWhenReady(
            target,
            toastHandler: { _, msg in notices.append(msg) },
            alertPresenter: { notices.append($0.messageText) },
            onResolved: { resolved.append($0) }
        ))
        manager.closeTab(tabTarget)
        XCTAssertFalse(manager.hasSessionPane(pane))
        pendingFetch.value?(makePaneInfo(pane, uid: expectedUID, title: "remote-shell"))
        pendingFetch.value = nil
        XCTAssertEqual(resolved, [.notFound(message: "Session not found")])
        XCTAssertEqual(notices, ["Session not found"])
        XCTAssertTrue(controller.selectedTab === tabOther)
        XCTAssertNil(manager.panes[pane])
    }

    func testUndoCloseWithIdentityPreservesHeldExitedPaneUIDWhenEventArrivesBeforeReply() throws {
        let ws = Workspace(id: 9060, name: "UndoUID", host: localHost)
        manager.workspaces = [ws]

        let pKeep = PaneKey.local(201)
        let pHeld = PaneKey.local(202)
        let heldUID = "aabbccdd11223344556677889900ffaa"

        let heldPayload: [String: Any] = [
            "info": ["id": pHeld.id, "title": "done-job", "alive": false],
            "shell_title": "finished-job",
            "uid": heldUID,
        ]
        let heldInfo = try XCTUnwrap(PaneInfo(json: heldPayload, host: localHost))
        manager.panes[pKeep] = makePaneInfo(pKeep, uid: "keep-uid-201")
        manager.panes[pHeld] = heldInfo

        // Copy pinned link before closing the held, exited pane.
        let copiedBefore = try XCTUnwrap(manager.copySessionLink(
            for: pHeld,
            pasteboardWriter: { _ in true },
            toastHandler: { _ in }
        ))
        XCTAssertEqual(copiedBefore, "thurm://session?pane=202&uid=\(heldUID)")
        guard case .session(let pinnedTarget)? = ExternalRoute.parse(try XCTUnwrap(URL(string: copiedBefore))) else {
            return XCTFail("Expected pinned session target")
        }

        // Verify Core.parseUndoCloseReply decodes UndoRestoredWithIdentity with uid and shellTitle.
        let replyJSON: [String: Any] = [
            "UndoRestoredWithIdentity": [
                "panes": [
                    [
                        "info": ["id": pHeld.id, "title": "done-job", "alive": false],
                        "updated_at_ms": NSNull(),
                        "shell_title": "finished-job",
                        "uid": heldUID,
                    ],
                ],
            ],
        ]
        let parsedReply = try XCTUnwrap(Core.parseUndoCloseReply(replyJSON, host: localHost))
        XCTAssertEqual(parsedReply.count, 1)
        XCTAssertEqual(parsedReply[0].key, pHeld)
        XCTAssertEqual(parsedReply[0].uid, heldUID)
        XCTAssertEqual(parsedReply[0].shellTitle, "finished-job")
        XCTAssertFalse(parsedReply[0].alive)

        let tabKeep = TabItem(root: .leaf(pKeep), focused: pKeep, zoomed: nil)
        let tabHeld = TabItem(root: .leaf(pHeld), focused: pHeld, zoomed: nil)
        let controller = makeSingleWindow(workspace: ws, tabs: [tabKeep, tabHeld], selectedIndex: 1)

        // Simulate UndoClose where Event::PaneIdentity arrives before the UndoRestoredWithIdentity reply.
        @MainActor final class CallbackBox {
            var fn: (@MainActor @Sendable ([PaneInfo]?) -> Void)?
        }
        let undoReplyCallback = CallbackBox()
        manager.undoCloseTransport = UndoCloseTransport(
            isConnected: { $0 == localHost },
            supportsUndoClose: { $0 == localHost },
            closePaneUndoableAsync: { _, _, done in done(true) },
            closePanesUndoableAsync: { _, _, _, done in done(true) },
            undoCloseAsync: { _, done in undoReplyCallback.fn = done },
            sendClosePane: { _ in },
            currentEventSeq: { _ in 0 }
        )

        manager.closeTab(tabHeld)
        XCTAssertEqual(controller.tabs.count, 1)
        XCTAssertNil(manager.panes[pHeld])

        var undoFinished = false
        manager.undoClose { ok in undoFinished = ok }
        XCTAssertNotNil(undoReplyCallback.fn)

        // Event::PaneIdentity arrives via coreDidReceiveEvent before the UndoClose reply completes
        // (for an exited held pane with no restored tab yet, the event must leave panes[pHeld] nil,
        // proving UndoRestoredWithIdentity MUST carry the UID and shellTitle in the undo reply).
        manager.coreDidReceiveEvent("PaneIdentity", payload: heldPayload, host: localHost)
        XCTAssertNil(
            manager.panes[pHeld],
            "Pre-reply PaneIdentity event for an unplaced exited pane must leave manager.panes empty"
        )

        // Now deliver the UndoRestoredWithIdentity reply.
        undoReplyCallback.fn?(parsedReply)
        XCTAssertTrue(undoFinished)
        XCTAssertEqual(manager.panes[pHeld]?.uid, heldUID)
        XCTAssertEqual(manager.panes[pHeld]?.shellTitle, "finished-job")

        // Switch focus away and verify the previously copied pinned link still focuses the restored pane.
        controller.selectTab(tabKeep)
        XCTAssertEqual(controller.focusedPane, pKeep)
        var alerts: [NSAlert] = []
        let resolution = manager.openSessionLink(pinnedTarget, alertPresenter: { alerts.append($0) })
        XCTAssertEqual(resolution, .focus(pHeld))
        XCTAssertTrue(alerts.isEmpty)
        XCTAssertEqual(controller.focusedPane, pHeld)

        // Copying another link immediately after undo still produces a UID-pinned URL.
        let copiedAfter = manager.copySessionLink(
            for: pHeld,
            pasteboardWriter: { _ in true },
            toastHandler: { _ in }
        )
        XCTAssertEqual(copiedAfter, copiedBefore)
    }

    func testMainMenuAndCommandPaletteExposeCopySessionLinkAndRejectClosedBrowserCompanion() throws {
        let ws = Workspace(id: 9020, name: "Palette", host: localHost)
        manager.workspaces = [ws]
        let paneTab = TabItem(root: .leaf(.local(55)), focused: .local(55), zoomed: nil)
        let controller = makeSingleWindow(workspace: ws, tabs: [paneTab], selectedIndex: 0)

        let main = MainMenu.build()
        let item = try XCTUnwrap(MainMenu.item(forAction: "copy_session_link", in: main))
        XCTAssertEqual(item.title, "Copy Session Link")
        XCTAssertEqual(item.action, #selector(TerminalWindowController.copySessionLink(_:)))
        XCTAssertTrue(controller.validateMenuItem(item))

        // Browser-only tab with sentinel focusedPane .local(0): Copy Session Link must be disabled.
        let browserSpec = BrowserSurfaceSpec(id: "b-deep-link", url: "https://example.com")
        let browserTab = TabItem(root: .browser(browserSpec), focused: .local(0), zoomed: nil, focusedBrowser: browserSpec.id)
        let browserController = makeSingleWindow(workspace: ws, tabs: [browserTab], selectedIndex: 0)
        XCTAssertFalse(browserController.validateMenuItem(item))

        // Browser-only tab with a nonzero pairedPaneKey whose companion shell is closed/absent:
        // focusedPane falls back to .local(42), but sessionLinkPane must reject it across
        // Shell menu, TabStrip pill menu, and sidebar.
        let orphanedSpec = BrowserSurfaceSpec(
            id: "b-orphaned-companion",
            url: "https://example.com",
            host: localHost,
            pane: 42
        )
        let orphanedTab = TabItem(
            root: .browser(orphanedSpec),
            focused: .local(0),
            zoomed: nil,
            focusedBrowser: orphanedSpec.id
        )
        let orphanedController = makeSingleWindow(workspace: ws, tabs: [orphanedTab], selectedIndex: 0)
        XCTAssertEqual(orphanedTab.focusedPane, .local(42))
        XCTAssertNil(orphanedTab.sessionLinkPane)
        XCTAssertFalse(orphanedController.validateMenuItem(item))

        let event = try XCTUnwrap(NSEvent.mouseEvent(
            with: .rightMouseDown,
            location: .zero,
            modifierFlags: [],
            timestamp: 0,
            windowNumber: orphanedController.window?.windowNumber ?? 0,
            context: nil,
            eventNumber: 0,
            clickCount: 1,
            pressure: 1
        ))
        let orphanPill = TabPill()
        orphanPill.tab = TabTrack.Tab(
            window: orphanedController.window,
            title: "Browser",
            icon: .shell,
            behind: [],
            status: nil,
            selected: true
        )
        let orphanPillMenu = try XCTUnwrap(orphanPill.menu(for: event))
        let orphanPillCopy = try XCTUnwrap(orphanPillMenu.items.first { $0.title == "Copy Session Link" })
        XCTAssertFalse(orphanPillCopy.isEnabled)

        // Command Palette discovers Copy Session Link from the main menu with deep-link search metadata.
        item.target = controller
        let commands = CommandPalette.menuCommands(main)
        let paletteItem = try XCTUnwrap(commands.first { $0.title == "Copy Session Link" })
        for query in ["Copy Session Link", "deep link", "thurm://session"] {
            let matches = CommandPalette.filterItems([paletteItem], query: query)
            XCTAssertEqual(matches.map(\.title), ["Copy Session Link"], "Expected query '\(query)' to match")
        }
    }

    func testSidebarContextMenuValidatesAndCopiesClickedNonSelectedAndHiddenTabRows() throws {
        manager.config.sidebarAllWorkspaces = true

        let activeWS = Workspace(id: 9030, name: "LocalWS", host: localHost)
        let selectedPane = PaneKey.local(88)
        let otherVisiblePane = PaneKey.local(89)
        let hiddenPane = PaneKey.local(77)

        manager.panes[selectedPane] = makePaneInfo(selectedPane, uid: "uid-selected-88", title: "selected")
        manager.panes[otherVisiblePane] = makePaneInfo(otherVisiblePane, uid: "uid-other-89", title: "other")
        manager.panes[hiddenPane] = makePaneInfo(hiddenPane, uid: "uid-hidden-77", title: "hidden-shell")

        let orphanedSpec = BrowserSurfaceSpec(
            id: "b-sidebar-orphan",
            url: "https://example.com",
            host: localHost,
            pane: 42
        )

        let hiddenBrowserSpec = BrowserSurfaceSpec(
            id: "b-sidebar-hidden",
            url: "https://example.com",
            host: localHost,
            pane: 78
        )
        let hiddenTerminalTab = TabLayout(
            title: "HiddenTerminal",
            root: .pane(hiddenPane),
            focused: hiddenPane.id,
            zoomed: nil
        )
        let hiddenBrowserTab = TabLayout(
            title: "HiddenBrowser",
            root: .browser(hiddenBrowserSpec),
            focused: 0,
            zoomed: nil,
            focusedBrowser: hiddenBrowserSpec.id
        )
        let hiddenWS = Workspace(
            id: 9031,
            name: "HiddenWS",
            hiddenTabs: [hiddenTerminalTab, hiddenBrowserTab],
            hiddenSelectedTab: 0,
            host: localHost
        )
        manager.workspaces = [activeWS, hiddenWS]

        let selectedTab = TabItem(root: .leaf(selectedPane), focused: selectedPane, zoomed: nil)
        let otherVisibleTab = TabItem(root: .leaf(otherVisiblePane), focused: otherVisiblePane, zoomed: nil)
        let browserOnlyTab = TabItem(
            root: .browser(orphanedSpec),
            focused: .local(0),
            zoomed: nil,
            focusedBrowser: orphanedSpec.id
        )
        let controller = makeSingleWindow(
            workspace: activeWS,
            tabs: [selectedTab, otherVisibleTab, browserOnlyTab],
            selectedIndex: 0
        )
        let sidebar = try XCTUnwrap(controller.sidebar)
        sidebar.reload()

        func rowIndex(matching predicate: (SidebarTab) -> Bool) -> Int? {
            for row in 0..<sidebar.outline.numberOfRows {
                if let box = sidebar.outline.item(atRow: row) as? TabBox, predicate(box.tab) {
                    return row
                }
            }
            return nil
        }

        let otherVisibleRow = try XCTUnwrap(rowIndex { $0.tab === otherVisibleTab })
        let browserVisibleRow = try XCTUnwrap(rowIndex { $0.tab === browserOnlyTab })
        let hiddenTerminalRow = try XCTUnwrap(rowIndex {
            $0.hidden?.workspace == hiddenWS.id && $0.hidden?.index == 0
        })
        let hiddenBrowserRow = try XCTUnwrap(rowIndex {
            $0.hidden?.workspace == hiddenWS.id && $0.hidden?.index == 1
        })

        let rowMenu = sidebar.rowMenu()
        let copyItem = try XCTUnwrap(rowMenu.items.first { $0.title == "Copy Session Link" })

        var written: [String] = []
        sidebar.sessionLinkPasteboardWriterForTesting = { value in
            written.append(value)
            return true
        }

        // 1. Clicking a hidden background-workspace terminal tab copies that hidden tab's pane,
        //    NOT the currently selected pane (.local(88)).
        sidebar.clickedRowOverrideForTesting = hiddenTerminalRow
        XCTAssertTrue(sidebar.validateMenuItem(copyItem))
        sidebar.copySessionLinkClicked(copyItem)
        XCTAssertEqual(written, ["thurm://session?pane=77&uid=uid-hidden-77"])

        // 2. Clicking a non-selected visible tab copies that tab's pane, NOT the selected pane.
        written.removeAll()
        sidebar.clickedRowOverrideForTesting = otherVisibleRow
        XCTAssertTrue(sidebar.validateMenuItem(copyItem))
        sidebar.copySessionLinkClicked(copyItem)
        XCTAssertEqual(written, ["thurm://session?pane=89&uid=uid-other-89"])

        // 3. Clicking a visible browser-only tab with closed companion pane 42 is disabled and writes nothing.
        written.removeAll()
        sidebar.clickedRowOverrideForTesting = browserVisibleRow
        XCTAssertFalse(sidebar.validateMenuItem(copyItem))
        sidebar.copySessionLinkClicked(copyItem)
        XCTAssertTrue(written.isEmpty)

        // 4. Clicking a hidden browser-only tab is disabled and writes nothing.
        sidebar.clickedRowOverrideForTesting = hiddenBrowserRow
        XCTAssertFalse(sidebar.validateMenuItem(copyItem))
        sidebar.copySessionLinkClicked(copyItem)
        XCTAssertTrue(written.isEmpty)
    }

    func testPaneHeaderTabStripAndTerminalContextMenusExposeCopySessionLink() throws {
        // 1. PaneHeader menu: enabled for terminal pane, omitted for browser surface.
        let paneHeader = PaneHeader(pane: PaneKey("devbox", 8))
        let paneMenu = paneHeader.buildMoreMenu()
        let headerItem = try XCTUnwrap(paneMenu.items.first { $0.title == "Copy Session Link" })
        XCTAssertTrue(headerItem.isEnabled)

        let browserHeader = PaneHeader(surface: .browser("b-1"))
        XCTAssertNil(browserHeader.buildMoreMenu().items.first { $0.title == "Copy Session Link" })

        // 2. TabStrip pill context menu includes enabled Copy Session Link for terminal tabs.
        let ws = Workspace(id: 9040, name: "Menus", host: localHost)
        manager.workspaces = [ws]
        let pane = PaneKey.local(88)
        let tab = TabItem(root: .leaf(pane), focused: pane, zoomed: nil)
        let controller = makeSingleWindow(workspace: ws, tabs: [tab], selectedIndex: 0)
        let event = try XCTUnwrap(NSEvent.mouseEvent(
            with: .rightMouseDown,
            location: .zero,
            modifierFlags: [],
            timestamp: 0,
            windowNumber: controller.window?.windowNumber ?? 0,
            context: nil,
            eventNumber: 0,
            clickCount: 1,
            pressure: 1
        ))
        let pill = TabPill()
        pill.tab = TabTrack.Tab(
            window: controller.window,
            title: "Shell",
            icon: .shell,
            behind: [],
            status: nil,
            selected: true
        )
        let pillMenu = try XCTUnwrap(pill.menu(for: event))
        let pillCopyItem = try XCTUnwrap(pillMenu.items.first { $0.title == "Copy Session Link" })
        XCTAssertTrue(pillCopyItem.isEnabled)

        // 3. TerminalView right-click menu includes Copy Session Link and validates it.
        let tv = try XCTUnwrap(tab.content.views[pane])
        let tvMenu = tv.contextMenu(link: nil)
        let tvCopyItem = try XCTUnwrap(tvMenu.items.first { $0.title == "Copy Session Link" })
        XCTAssertEqual(tvCopyItem.action, #selector(TerminalView.copySessionLink(_:)))
        XCTAssertTrue(tv.validateMenuItem(tvCopyItem))
    }

    func testDelayedUncachedLinkVerificationDoesNotOverrideNewerCachedOpenOnSameEpoch() throws {
        let ws = Workspace(id: 9045, name: "NavOrder", host: localHost)
        manager.workspaces = [ws]
        let paneA = PaneKey.local(101)
        let paneB = PaneKey.local(102)
        let uidA = "11111111111111111111111111111111"
        let uidB = "22222222222222222222222222222222"
        // paneA has no cached PaneInfo yet; paneB has a cached UID on the same local epoch.
        manager.panes[paneB] = makePaneInfo(paneB, uid: uidB, title: "Pane B")
        let tabA = TabItem(root: .leaf(paneA), focused: paneA, zoomed: nil)
        let tabB = TabItem(root: .leaf(paneB), focused: paneB, zoomed: nil)
        let controller = makeSingleWindow(workspace: ws, tabs: [tabA, tabB], selectedIndex: 0)

        var pendingFetchCompletion: (@MainActor (PaneInfo?) -> Void)?
        manager.sessionLinkTransport = SessionLinkTransport(
            isConnected: { $0 == localHost },
            isConnecting: { _ in false },
            hasPendingRetry: { _ in false },
            supportsPaneUID: { _ in true },
            connectionEpoch: { _ in 7 },
            remoteStatus: { _ in nil },
            fetchPaneInfoAsync: { requestedPane, completion in
                XCTAssertEqual(requestedPane, paneA)
                pendingFetchCompletion = completion
            }
        )

        var firstNotices: [String] = []
        var firstResolved: ExternalRoute.SessionLinkResolution?
        let immediateFirst = manager.openSessionLinkWhenReady(
            SessionLinkTarget(paneA, uid: uidA),
            toastHandler: { _, msg in firstNotices.append(msg) },
            alertPresenter: { firstNotices.append($0.messageText) },
            onResolved: { firstResolved = $0 }
        )
        XCTAssertNil(immediateFirst)
        let deliverFirstReply = try XCTUnwrap(pendingFetchCompletion)

        // User opens a second link whose UID is already cached on the same epoch: focuses paneB immediately.
        var secondResolved: ExternalRoute.SessionLinkResolution?
        let immediateSecond = manager.openSessionLinkWhenReady(
            SessionLinkTarget(paneB, uid: uidB),
            onResolved: { secondResolved = $0 }
        )
        XCTAssertEqual(immediateSecond, .focus(paneB))
        XCTAssertEqual(secondResolved, .focus(paneB))
        XCTAssertEqual(controller.selectedTabIndex, 1)
        XCTAssertEqual(controller.selectedTab.focusedPane, paneB)

        // Delayed reply for the superseded first link arrives: must neither switch focus nor emit feedback.
        deliverFirstReply(makePaneInfo(paneA, uid: uidA, title: "Pane A"))
        XCTAssertNil(firstResolved)
        XCTAssertTrue(firstNotices.isEmpty, "Superseded open must not emit toast or alert feedback")
        XCTAssertEqual(controller.selectedTabIndex, 1)
        XCTAssertEqual(controller.selectedTab.focusedPane, paneB)
    }

    func testCopySessionLinkReportsClipboardWriteFailureAndFallsBackToWindowAlertWhenNoToastHost() throws {
        let pane = PaneKey.local(41)
        let uid = "11223344556677889900aabbccddeeff"
        let ws = Workspace(id: 9091, name: "CopyFeedback", host: localHost)
        manager.workspaces = [ws]
        manager.panes[pane] = makePaneInfo(pane, uid: uid, title: "shell")
        let tab = TabItem(root: .leaf(pane), focused: pane, zoomed: nil)
        let controller = makeSingleWindow(workspace: ws, tabs: [tab], selectedIndex: 0)

        // 1. Pasteboard write failure emits an explicit failure notice instead of silence/success.
        var toasts: [String] = []
        var completed: [String?] = []
        let failed = manager.copySessionLink(
            for: pane,
            pasteboardWriter: { _ in false },
            toastHandler: { toasts.append($0) },
            completion: { completed.append($0) }
        )
        XCTAssertNil(failed)
        XCTAssertEqual(toasts, ["Could not copy session link to the clipboard"])
        XCTAssertEqual(completed, [nil])

        // 2. Chat-only window with its terminal drawer closed (`TerminalView` hidden so
        //    `visibleToastView` returns nil) and an older daemon without CAP_PANE_UID: copy failure
        //    falls back to a window-level alert on the initiating window without touching pasteboard.
        let chatPane = PaneKey.local(42)
        let chatTab = TabItem(root: .leaf(chatPane), focused: chatPane, zoomed: nil)
        let chatController = makeSingleWindow(workspace: ws, tabs: [chatTab], selectedIndex: 0)
        chatController.window?.makeKeyAndOrderFront(nil)
        // Hide all terminal views (mirroring a chat-only window whose terminal drawer is closed).
        controller.content.focusedView?.isHidden = true
        chatController.content.focusedView?.isHidden = true
        let hiddenView = try XCTUnwrap(chatController.content.focusedView)
        XCTAssertNil(SessionManager.visibleToastView(preferred: hiddenView))

        manager.sessionLinkTransport = SessionLinkTransport(
            isConnected: { $0 == localHost },
            isConnecting: { _ in false },
            supportsPaneUID: { _ in false },
            connectionEpoch: { _ in 1 },
            remoteStatus: { _ in nil },
            fetchPaneInfoAsync: { _, completion in completion(nil) }
        )
        var wroteClipboard = false
        var presentedAlerts: [(message: String, info: String, window: NSWindow?)] = []
        let legacyCopy = manager.copySessionLink(
            for: chatPane,
            toastIn: hiddenView,
            pasteboardWriter: { _ in wroteClipboard = true; return true },
            alertPresenter: { alert, window in
                presentedAlerts.append((alert.messageText, alert.informativeText, window))
            }
        )
        XCTAssertNil(legacyCopy)
        XCTAssertFalse(wroteClipboard)
        XCTAssertEqual(presentedAlerts.count, 1)
        XCTAssertEqual(presentedAlerts[0].message, "Could not copy session link")
        XCTAssertEqual(
            presentedAlerts[0].info,
            "Session link unavailable — update daemon to copy verified links"
        )
        XCTAssertTrue(presentedAlerts[0].window === chatController.window)

        // 3. Same chat-only hidden-terminal window when copy succeeds: displays a transient
        //    nonmodal window-level confirmation on `chatController.window` and no failure alert.
        let chatUID = "ffeeddccbbaa99887766554433221100"
        manager.panes[chatPane] = makePaneInfo(chatPane, uid: chatUID, title: "chat-shell")
        manager.sessionLinkTransport = SessionLinkTransport(
            isConnected: { $0 == localHost },
            isConnecting: { _ in false },
            supportsPaneUID: { _ in true },
            connectionEpoch: { _ in 1 },
            remoteStatus: { _ in nil },
            fetchPaneInfoAsync: { _, completion in completion(nil) }
        )
        var copiedSuccessURLs: [String] = []
        var unexpectedAlerts = 0
        let succeeded = manager.copySessionLink(
            for: chatPane,
            toastIn: hiddenView,
            pasteboardWriter: { copiedSuccessURLs.append($0); return true },
            alertPresenter: { _, _ in unexpectedAlerts += 1 }
        )
        XCTAssertEqual(succeeded, "thurm://session?pane=42&uid=\(chatUID)")
        XCTAssertEqual(copiedSuccessURLs, ["thurm://session?pane=42&uid=\(chatUID)"])
        XCTAssertEqual(unexpectedAlerts, 0)
        let contentView = try XCTUnwrap(chatController.window?.contentView)
        let windowToast = try XCTUnwrap(contentView.subviews.first {
            $0.identifier?.rawValue == SessionManager.windowToastAccessibilityIdentifier
        })
        XCTAssertEqual(windowToast.accessibilityLabel(), "Copied session link")
    }

    func testPinnedRemoteLinkDoesNotTrustCachedUIDDuringReconnectAndReconciliation() throws {
        @MainActor final class StateBox<T> {
            var value: T
            init(_ value: T) { self.value = value }
        }
        let remoteHost = "reconn-box"
        let pane = PaneKey(remoteHost, 7)
        let otherPane = PaneKey(remoteHost, 8)
        let oldUID = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
        let newUID = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"

        let ws = Workspace(id: 9092, name: "Reconn", host: remoteHost)
        manager.workspaces = [ws]
        manager.config.remoteNames = [remoteHost]
        // Tab was previously placed with cached UID A.
        manager.panes[pane] = makePaneInfo(pane, uid: oldUID, title: "old-shell")
        manager.panes[otherPane] = makePaneInfo(otherPane, uid: "cccccccccccccccccccccccccccccccc", title: "other")
        let tabOther = TabItem(root: .leaf(otherPane), focused: otherPane, zoomed: nil)
        let tabTarget = TabItem(root: .leaf(pane), focused: pane, zoomed: nil)
        let controller = makeSingleWindow(workspace: ws, tabs: [tabOther, tabTarget], selectedIndex: 0)
        XCTAssertTrue(controller.selectedTab === tabOther)

        let remoteConnected = StateBox(true)
        let epoch = StateBox(2)
        let remoteStatus = StateBox<RemoteStatus?>(
            RemoteStatus(name: remoteHost, host: remoteHost, phase: "connected", transport: "tailnet")
        )
        let pendingFetch = StateBox<(@MainActor @Sendable (PaneInfo?) -> Void)?>(nil)
        manager.isHostConnectedForTesting = { $0 == localHost || ($0 == remoteHost && remoteConnected.value) }
        manager.sessionLinkTransport = SessionLinkTransport(
            isConnected: { $0 == localHost || ($0 == remoteHost && remoteConnected.value) },
            isConnecting: { _ in false },
            supportsPaneUID: { _ in true },
            connectionEpoch: { $0 == remoteHost ? epoch.value : 1 },
            remoteStatus: { $0 == remoteHost ? remoteStatus.value : nil },
            fetchPaneInfoAsync: { _, completion in pendingFetch.value = completion }
        )

        // 1. Active reconciliation on epoch 2: even though `panes[pane]` still holds cached `oldUID`,
        //    opening the old pinned link MUST queue instead of focusing against stale metadata.
        manager.reconcilingRemoteEpochs[remoteHost] = 2
        var notices: [String] = []
        var resolved: [ExternalRoute.SessionLinkResolution] = []
        let oldTarget = SessionLinkTarget(pane, uid: oldUID)
        XCTAssertNil(manager.openSessionLinkWhenReady(
            oldTarget,
            toastHandler: { _, msg in notices.append(msg) },
            alertPresenter: { notices.append($0.messageText) },
            onResolved: { resolved.append($0) }
        ))
        XCTAssertEqual(manager.pendingRemoteSessionLinks[remoteHost]?.count, 1)
        XCTAssertTrue(controller.selectedTab === tabOther, "Must not focus tab from stale cached UID while reconciling")

        // Reconciliation finishes with UID B on the same pane number 7 -> old UID A link MUST fail.
        manager.finishRemoteConnected(
            remoteHost,
            epoch: 2,
            fetched: [
                makePaneInfo(otherPane, uid: "cccccccccccccccccccccccccccccccc", title: "other"),
                makePaneInfo(pane, uid: newUID, title: "new-shell"),
            ],
            remoteLayout: nil,
            isDirectHost: false
        )
        XCTAssertEqual(resolved, [.notFound(message: "Session not found")])
        XCTAssertEqual(notices, ["Session not found"])
        XCTAssertTrue(controller.selectedTab === tabOther, "Old UID link must not focus reused pane number with UID B")
        XCTAssertEqual(manager.panes[pane]?.uid, newUID)

        // 2. While disconnected with cached `newUID`, a direct pinned link MUST NOT focus.
        remoteConnected.value = false
        remoteStatus.value = RemoteStatus(name: remoteHost, host: remoteHost, phase: "disabled", transport: "tailnet")
        notices.removeAll()
        let offlineRes = manager.openSessionLink(
            SessionLinkTarget(pane, uid: newUID),
            toastHandler: { _, msg in notices.append(msg) },
            alertPresenter: { notices.append($0.messageText) }
        )
        XCTAssertEqual(offlineRes, .notFound(message: "Host \"reconn-box\" is not connected"))
        XCTAssertTrue(controller.selectedTab === tabOther)

        // 3. Delayed PaneInfo lookup returning after a newer reconciliation has started defers to
        //    that reconciliation instead of applying the stale lookup result.
        manager.panes.removeValue(forKey: pane)
        remoteConnected.value = true
        remoteStatus.value = RemoteStatus(name: remoteHost, host: remoteHost, phase: "connected", transport: "tailnet")
        notices.removeAll()
        resolved.removeAll()
        XCTAssertNil(manager.openSessionLinkWhenReady(
            oldTarget,
            toastHandler: { _, msg in notices.append(msg) },
            alertPresenter: { notices.append($0.messageText) },
            onResolved: { resolved.append($0) }
        ))
        let deliverDelayedLookup = try XCTUnwrap(pendingFetch.value)
        // New reconnect epoch 3 starts reconciling before the delayed reply arrives.
        epoch.value = 3
        manager.reconcilingRemoteEpochs[remoteHost] = 3
        deliverDelayedLookup(makePaneInfo(pane, uid: oldUID, title: "stale-reply"))
        XCTAssertTrue(resolved.isEmpty, "Delayed lookup during newer reconciliation must queue, not resolve")
        XCTAssertEqual(manager.pendingRemoteSessionLinks[remoteHost]?.count, 1)
        XCTAssertTrue(controller.selectedTab === tabOther)

        manager.finishRemoteConnected(
            remoteHost,
            epoch: 3,
            fetched: [
                makePaneInfo(otherPane, uid: "cccccccccccccccccccccccccccccccc", title: "other"),
                makePaneInfo(pane, uid: newUID, title: "new-shell-3"),
            ],
            remoteLayout: nil,
            isDirectHost: false
        )
        XCTAssertEqual(resolved, [.notFound(message: "Session not found")])
        XCTAssertTrue(controller.selectedTab === tabOther)
    }

    func testQueuedRemoteLinkFailureToastSurvivesGonePanesToastInFinishRemoteConnected() throws {
        let remoteHost = "gone-box"
        let livePane = PaneKey(remoteHost, 1)
        let vanishedPane = PaneKey(remoteHost, 2)
        let ws = Workspace(id: 9093, name: "Gone", host: remoteHost)
        manager.workspaces = [ws]
        manager.config.remoteNames = [remoteHost]
        let tabLive = TabItem(root: .leaf(livePane), focused: livePane, zoomed: nil)
        let tabVanished = TabItem(root: .leaf(vanishedPane), focused: vanishedPane, zoomed: nil)
        let controller = makeSingleWindow(workspace: ws, tabs: [tabLive, tabVanished], selectedIndex: 0)
        controller.window?.makeKeyAndOrderFront(nil)

        manager.isHostConnectedForTesting = { $0 == localHost || $0 == remoteHost }
        manager.sessionLinkTransport = SessionLinkTransport(
            isConnected: { $0 == localHost || $0 == remoteHost },
            isConnecting: { _ in false },
            supportsPaneUID: { _ in true },
            connectionEpoch: { _ in 1 },
            remoteStatus: { _ in RemoteStatus(name: remoteHost, host: remoteHost, phase: "connected", transport: "ssh") },
            fetchPaneInfoAsync: { _, completion in completion(nil) }
        )
        manager.reconcilingRemoteEpochs[remoteHost] = 1

        var resolved: [ExternalRoute.SessionLinkResolution] = []
        XCTAssertNil(manager.openSessionLinkWhenReady(
            SessionLinkTarget(vanishedPane, uid: "dddddddddddddddddddddddddddddddd"),
            toastTarget: controller.content.focusedView,
            onResolved: { resolved.append($0) }
        ))
        XCTAssertEqual(manager.pendingRemoteSessionLinks[remoteHost]?.count, 1)

        // Reconciliation reports only `livePane`, so `vanishedPane` is removed (`gone == 1`), triggering
        // the gone-panes toast BEFORE draining the queued link so "Session not found" remains visible.
        manager.finishRemoteConnected(
            remoteHost,
            epoch: 1,
            fetched: [makePaneInfo(livePane, uid: "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee", title: "still-here")],
            remoteLayout: nil,
            isDirectHost: false
        )
        XCTAssertEqual(resolved, [.notFound(message: "Session not found")])
        let focusedView = try XCTUnwrap(controller.content.focusedView)
        let toastBox = try XCTUnwrap(focusedView.toastView)
        let label = toastBox.subviews.compactMap { $0 as? NSTextField }.first
        XCTAssertEqual(
            label?.stringValue,
            "Session not found",
            "Gone-panes toast must not overwrite the user's explicit Session not found link toast"
        )
    }

    func testNonDirectNotInstalledAndUpgradeNeededKeepLinksPendingBeforeRetryAt() throws {
        @MainActor final class StateBox<T> {
            var value: T
            init(_ value: T) { self.value = value }
        }
        let remoteHost = "install-box"
        defer { Remotes.shared.setStatusForTesting(nil, for: remoteHost) }
        let pane = PaneKey(remoteHost, 31)
        let expectedUID = "31313131313131313131313131313131"

        let ws = Workspace(id: 9094, name: "Install", host: remoteHost)
        manager.workspaces = [ws]
        manager.config.remoteNames = [remoteHost]
        let tabTarget = TabItem(root: .leaf(pane), focused: pane, zoomed: nil)
        let controller = makeSingleWindow(workspace: ws, tabs: [tabTarget], selectedIndex: 0)

        let remoteConnected = StateBox(false)
        manager.isHostConnectedForTesting = { $0 == localHost || ($0 == remoteHost && remoteConnected.value) }
        manager.sessionLinkTransport = SessionLinkTransport(
            isConnected: { $0 == localHost || ($0 == remoteHost && remoteConnected.value) },
            isConnecting: { _ in false },
            supportsPaneUID: { _ in true },
            connectionEpoch: { _ in 1 },
            remoteStatus: { Remotes.shared.statuses[$0] },
            fetchPaneInfoAsync: { _, completion in completion(nil) }
        )
        manager.startupPendingRemoteHosts = [remoteHost]

        var notices: [String] = []
        var resolved: [ExternalRoute.SessionLinkResolution] = []
        XCTAssertNil(manager.openSessionLinkWhenReady(
            SessionLinkTarget(pane, uid: expectedUID),
            toastHandler: { _, msg in notices.append(msg) },
            alertPresenter: { notices.append($0.messageText) },
            onResolved: { resolved.append($0) }
        ))
        XCTAssertEqual(manager.pendingRemoteSessionLinks[remoteHost]?.count, 1)

        // First status callback reports `not_installed` WITHOUT `retry_at`: non-direct supervisor
        // will schedule a retry, so pending links must stay queued.
        Remotes.shared.handleStatusForTesting([
            "name": remoteHost,
            "host": remoteHost,
            "phase": "not_installed",
            "transport": "ssh",
        ])
        XCTAssertTrue(manager.isAwaitingRemoteReconciliation(for: remoteHost))
        XCTAssertEqual(manager.pendingRemoteSessionLinks[remoteHost]?.count, 1)
        XCTAssertTrue(resolved.isEmpty)
        XCTAssertTrue(notices.isEmpty)

        // Same for `upgrade_needed` without `retry_at` on a non-direct host.
        Remotes.shared.handleStatusForTesting([
            "name": remoteHost,
            "host": remoteHost,
            "phase": "upgrade_needed",
            "transport": "tailnet",
        ])
        XCTAssertTrue(manager.isAwaitingRemoteReconciliation(for: remoteHost))
        XCTAssertEqual(manager.pendingRemoteSessionLinks[remoteHost]?.count, 1)
        XCTAssertTrue(resolved.isEmpty)
        XCTAssertTrue(notices.isEmpty)

        // Once installation/upgrade completes and reconciliation delivers the pane, the queued link focuses.
        remoteConnected.value = true
        Remotes.shared.setStatusForTesting(
            RemoteStatus(name: remoteHost, host: remoteHost, phase: "connected", transport: "tailnet"),
            for: remoteHost
        )
        manager.finishRemoteConnected(
            remoteHost,
            epoch: 1,
            fetched: [makePaneInfo(pane, uid: expectedUID, title: "upgraded-shell")],
            remoteLayout: nil,
            isDirectHost: false
        )
        XCTAssertEqual(resolved, [.focus(pane)])
        XCTAssertTrue(notices.isEmpty)
        XCTAssertEqual(controller.focusedPane, pane)
    }

    func testQueuedRemoteLinkDoesNotOverrideNewerLocalOrReverseOrderRemoteOpen() throws {
        @MainActor final class StateBox<T> {
            var value: T
            init(_ value: T) { self.value = value }
        }
        let remoteA = "host-a"
        let remoteB = "host-b"
        let paneLocal = PaneKey.local(60)
        let paneA = PaneKey(remoteA, 61)
        let paneB = PaneKey(remoteB, 62)
        let uidLocal = "60606060606060606060606060606060"
        let uidA = "61616161616161616161616161616161"
        let uidB = "62626262626262626262626262626262"

        let ws = Workspace(id: 9095, name: "Superseded", host: localHost)
        manager.workspaces = [ws]
        manager.config.remoteNames = [remoteA, remoteB]
        manager.panes[paneLocal] = makePaneInfo(paneLocal, uid: uidLocal, title: "local")
        let tabA = TabItem(root: .leaf(paneA), focused: paneA, zoomed: nil)
        let tabLocal = TabItem(root: .leaf(paneLocal), focused: paneLocal, zoomed: nil)
        let tabB = TabItem(root: .leaf(paneB), focused: paneB, zoomed: nil)
        let controller = makeSingleWindow(workspace: ws, tabs: [tabA, tabLocal, tabB], selectedIndex: 0)

        let connected = StateBox<Set<HostId>>([localHost])
        manager.isHostConnectedForTesting = { connected.value.contains($0) }
        manager.sessionLinkTransport = SessionLinkTransport(
            isConnected: { connected.value.contains($0) },
            isConnecting: { $0 != localHost && !connected.value.contains($0) },
            supportsPaneUID: { _ in true },
            connectionEpoch: { _ in 1 },
            remoteStatus: { _ in nil },
            fetchPaneInfoAsync: { _, completion in completion(nil) }
        )
        manager.startupPendingRemoteHosts = [remoteA, remoteB]

        // 1. Queued remote link followed by an immediately resolved cached local link.
        var remoteANotices: [String] = []
        var remoteAResolved: [ExternalRoute.SessionLinkResolution] = []
        XCTAssertNil(manager.openSessionLinkWhenReady(
            SessionLinkTarget(paneA, uid: uidA),
            toastHandler: { _, msg in remoteANotices.append(msg) },
            alertPresenter: { remoteANotices.append($0.messageText) },
            onResolved: { remoteAResolved.append($0) }
        ))
        let localRes = manager.openSessionLinkWhenReady(SessionLinkTarget(paneLocal, uid: uidLocal))
        XCTAssertEqual(localRes, .focus(paneLocal))
        XCTAssertTrue(controller.selectedTab === tabLocal)

        // Remote A finishes reconciling: superseded link must NOT steal focus or emit feedback.
        connected.value.insert(remoteA)
        manager.finishRemoteConnected(
            remoteA,
            epoch: 1,
            fetched: [makePaneInfo(paneA, uid: uidA, title: "remote-a")],
            remoteLayout: nil,
            isDirectHost: false
        )
        XCTAssertTrue(remoteAResolved.isEmpty)
        XCTAssertTrue(remoteANotices.isEmpty)
        XCTAssertTrue(controller.selectedTab === tabLocal, "Superseded queued remote link must not steal focus from local tab")

        // 2. Two queued remote links (host A then host B) finishing in reverse order (B then A).
        connected.value.remove(remoteA)
        manager.startupPendingRemoteHosts = [remoteA, remoteB]
        remoteANotices.removeAll()
        remoteAResolved.removeAll()
        var remoteBResolved: [ExternalRoute.SessionLinkResolution] = []
        XCTAssertNil(manager.openSessionLinkWhenReady(
            SessionLinkTarget(paneA, uid: uidA),
            toastHandler: { _, msg in remoteANotices.append(msg) },
            alertPresenter: { remoteANotices.append($0.messageText) },
            onResolved: { remoteAResolved.append($0) }
        ))
        XCTAssertNil(manager.openSessionLinkWhenReady(
            SessionLinkTarget(paneB, uid: uidB),
            onResolved: { remoteBResolved.append($0) }
        ))
        connected.value.insert(remoteB)
        manager.finishRemoteConnected(
            remoteB,
            epoch: 1,
            fetched: [makePaneInfo(paneB, uid: uidB, title: "remote-b")],
            remoteLayout: nil,
            isDirectHost: false
        )
        XCTAssertEqual(remoteBResolved, [.focus(paneB)])
        XCTAssertTrue(controller.selectedTab === tabB)

        connected.value.insert(remoteA)
        manager.finishRemoteConnected(
            remoteA,
            epoch: 1,
            fetched: [makePaneInfo(paneA, uid: uidA, title: "remote-a")],
            remoteLayout: nil,
            isDirectHost: false
        )
        XCTAssertTrue(remoteAResolved.isEmpty)
        XCTAssertTrue(remoteANotices.isEmpty)
        XCTAssertTrue(controller.selectedTab === tabB, "Older queued remote A link must not override newer remote B link")
    }

    func testColdLaunchDisabledDirectHostDoesNotQueueLink() throws {
        let cfg = AppConfig()
        cfg.apply([
            "config": [
                "remote": [
                    ["name": "disabled-direct", "host": "10.0.0.1", "mode": "direct", "enabled": false],
                    ["name": "enabled-direct", "host": "10.0.0.2", "mode": "direct", "enabled": true],
                    ["name": "default-enabled", "host": "10.0.0.3", "mode": "direct"],
                ],
            ],
        ])
        XCTAssertEqual(cfg.remoteNames, ["disabled-direct", "enabled-direct", "default-enabled"])
        XCTAssertEqual(cfg.enabledRemoteNames, ["enabled-direct", "default-enabled"])

        manager.config = cfg
        manager.seedStartupPendingRemoteHosts(from: cfg)
        XCTAssertFalse(manager.startupPendingRemoteHosts.contains("disabled-direct"))
        XCTAssertTrue(manager.startupPendingRemoteHosts.contains("enabled-direct"))
        XCTAssertTrue(manager.startupPendingRemoteHosts.contains("default-enabled"))

        // No supervisor status emitted for the initially disabled Direct host.
        var notices: [String] = []
        var resolved: [ExternalRoute.SessionLinkResolution] = []
        let target = SessionLinkTarget(
            PaneKey("disabled-direct", 5),
            uid: "55555555555555555555555555555555"
        )
        let immediate = manager.openSessionLinkWhenReady(
            target,
            toastHandler: { _, msg in notices.append(msg) },
            alertPresenter: { notices.append($0.messageText) },
            onResolved: { resolved.append($0) }
        )
        XCTAssertEqual(immediate, .notFound(message: "Host \"disabled-direct\" is not connected"))
        XCTAssertEqual(resolved, [.notFound(message: "Host \"disabled-direct\" is not connected")])
        XCTAssertEqual(notices, ["Host \"disabled-direct\" is not connected"])
        XCTAssertNil(manager.pendingRemoteSessionLinks["disabled-direct"])
    }

    func testIncomingSpacedAliasSessionLinkResolvesConfiguredCanonicalRemoteWithoutGuessing() throws {
        let uid = "abcdef0123456789abcdef0123456789"
        let canonicalKey = PaneKey("Work-Mac", 7)
        let localKey = PaneKey.local(1)

        let cfg = AppConfig()
        cfg.apply([
            "config": [
                "remote": [
                    ["name": "Work-Mac", "host": "work.internal", "aliases": ["Work Mac"]],
                    ["name": "Dev-Box", "host": "dev.internal"],
                ],
            ],
        ])
        XCTAssertEqual(cfg.remoteSessionLinkAliases["Work Mac"], "Work-Mac")
        manager.config = cfg

        let ws = Workspace(id: 1, name: "Main", host: localHost)
        manager.panes[localKey] = makePaneInfo(localKey, uid: "11111111111111111111111111111111", title: "local")
        manager.panes[canonicalKey] = makePaneInfo(canonicalKey, uid: uid, title: "work-shell")
        let localTab = TabItem(root: .leaf(localKey), focused: localKey, zoomed: nil)
        let remoteTab = TabItem(root: .leaf(canonicalKey), focused: canonicalKey, zoomed: nil)
        let controller = makeSingleWindow(workspace: ws, tabs: [localTab, remoteTab], selectedIndex: 0)

        manager.isHostConnectedForTesting = { $0 == "Work-Mac" || $0 == "Dev-Box" || $0 == localHost }
        manager.sessionLinkTransport = SessionLinkTransport(
            isConnected: { $0 == "Work-Mac" || $0 == "Dev-Box" || $0 == localHost },
            isConnecting: { _ in false },
            supportsPaneUID: { _ in true },
            connectionEpoch: { _ in 1 },
            remoteStatus: { _ in nil },
            fetchPaneInfoAsync: { _, completion in completion(nil) }
        )

        // Incoming percent-encoded alias from iOS ("Work Mac") resolves through explicit alias
        // mapping to canonical "Work-Mac" and focuses the UID-matching pane.
        let url = try XCTUnwrap(URL(string: "thurm://session?host=Work%20Mac&pane=7&uid=\(uid)"))
        guard case .session(let target)? = ExternalRoute.parse(url) else {
            return XCTFail("Expected ExternalRoute.parse to accept percent-encoded spaced alias")
        }
        XCTAssertEqual(target.pane.host, "Work Mac")

        var resolved: [ExternalRoute.SessionLinkResolution] = []
        let outcome = manager.openSessionLinkWhenReady(
            target,
            toastHandler: { _, _ in },
            alertPresenter: { _ in },
            onResolved: { resolved.append($0) }
        )
        XCTAssertEqual(outcome, .focus(canonicalKey))
        XCTAssertEqual(resolved, [.focus(canonicalKey)])
        XCTAssertTrue(controller.selectedTab === remoteTab)
        XCTAssertEqual(controller.selectedTab.focusedPane, canonicalKey)

        // Unmapped spaced alias ("Dev Box") must NOT guess "Dev-Box" by replacing spaces.
        let unmappedURL = try XCTUnwrap(URL(string: "thurm://session?host=Dev%20Box&pane=7&uid=\(uid)"))
        guard case .session(let unmappedTarget)? = ExternalRoute.parse(unmappedURL) else {
            return XCTFail("Expected ExternalRoute.parse to decode Dev%20Box")
        }
        let unmappedOutcome = manager.openSessionLinkWhenReady(
            unmappedTarget,
            toastHandler: { _, _ in },
            alertPresenter: { _ in }
        )
        XCTAssertEqual(unmappedOutcome, .notFound(message: "Host \"Dev Box\" is not configured"))
    }
}
