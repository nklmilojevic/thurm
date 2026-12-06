import AppKit
import XCTest
@testable import Thurm

@MainActor
final class UndoCloseTests: XCTestCase {
    private var manager: SessionManager { SessionManager.shared }
    private var savedWorkspaces: [Workspace] = []
    private var savedSidebarTabs = true
    private var savedConfirmClose = true
    private var savedPanes: [PaneKey: PaneInfo] = [:]

    override func setUp() async throws {
        try await super.setUp()
        _ = NSApplication.shared
        savedWorkspaces = manager.workspaces
        savedSidebarTabs = manager.config.sidebarTabs
        savedConfirmClose = manager.config.confirmClose
        savedPanes = manager.panes
        manager.config.sidebarTabs = true
        manager.config.confirmClose = false
        manager.workspaces = []
        manager.panes = [:]
        manager.inFlightUndoableCloses.removeAll()
        manager.isUndoingClose = false
        manager.queuedUndoCloses.removeAll()
        manager.undoCloseHostEpochs.removeAll()
        manager.undoCloseManager.removeAll()
        manager.suppressedCloseUntilSeq.removeAll()
        manager.undoCloseTransport = .live
    }

    override func tearDown() async throws {
        for c in manager.liveControllers {
            c.closingWithoutConfirmation = true
            c.window?.close()
        }
        manager.inFlightUndoableCloses.removeAll()
        manager.isUndoingClose = false
        manager.queuedUndoCloses.removeAll()
        manager.undoCloseHostEpochs.removeAll()
        manager.undoCloseManager.removeAll()
        manager.suppressedCloseUntilSeq.removeAll()
        manager.undoCloseTransport = .live
        manager.config.sidebarTabs = savedSidebarTabs
        manager.config.confirmClose = savedConfirmClose
        manager.workspaces = savedWorkspaces
        manager.panes = savedPanes
        Remotes.shared.pendingCloses = [:]
        try await super.tearDown()
    }

    private func pane(_ id: UInt64, host: HostId = localHost) -> PaneKey {
        PaneKey(host, id)
    }

    private func info(_ id: UInt64, host: HostId = localHost, title: String = "zsh",
                      icon: String = "terminal", color: UInt32 = 0x336699) -> PaneInfo {
        PaneInfo(
            json: [
                "id": id,
                "title": title,
                "cwd": "/tmp",
                "pid": UInt32(1000 + id),
                "foreground": ["name": "zsh"],
                "program": [
                    "id": "prog-\(id)",
                    "name": title,
                    "icon": icon,
                    "color": color,
                ],
                "alive": true,
                "at_prompt": true,
            ],
            host: host
        )!
    }

    // MARK: - UndoCloseManager unit tests

    func testManagerLIFOBoundedCapTTLExpiryAndHostDisconnect() {
        let mgr = UndoCloseManager()
        let base = Date(timeIntervalSince1970: 1_000_000)

        // Bounded cap evicts oldest beyond maxEntries (32).
        for i in 1...40 {
            let p = pane(UInt64(i))
            mgr.recordPaneClose(
                host: localHost,
                tabDragID: 1,
                workspaceID: 10,
                workspaceName: "main",
                placement: UndoPanePlacement(
                    pane: p,
                    wasFloating: false,
                    floatingCard: nil,
                    siblingAnchor: nil,
                    splitDirection: nil,
                    splitShare: nil,
                    preCloseRoot: .pane(p),
                    preCloseZoomed: nil
                ),
                ttl: 120,
                now: base
            )
        }
        XCTAssertEqual(mgr.entries.count, UndoCloseManager.maxEntries)
        XCTAssertEqual(mgr.entries.first?.paneKeys, [pane(9)])
        XCTAssertEqual(mgr.entries.last?.paneKeys, [pane(40)])

        // LIFO matching pop.
        let popped40 = mgr.consumeMatchingLanding(for: [pane(40)], host: localHost, now: base.addingTimeInterval(10))
        XCTAssertEqual(popped40?.paneKeys, [pane(40)])

        // Skipping dead entry 39 on daemon when daemon restores 38 discards 39 and returns 38.
        let popped38 = mgr.consumeMatchingLanding(for: [pane(38)], host: localHost, now: base.addingTimeInterval(10))
        XCTAssertEqual(popped38?.paneKeys, [pane(38)])
        XCTAssertEqual(mgr.entries.last?.paneKeys, [pane(37)])

        // Add remote entry with shorter TTL; prune removes expired entries deterministically.
        mgr.recordPaneClose(
            host: "devbox",
            tabDragID: 2,
            workspaceID: 20,
            workspaceName: "dev",
            placement: UndoPanePlacement(
                pane: pane(77, host: "devbox"),
                wasFloating: false,
                floatingCard: nil,
                siblingAnchor: nil,
                splitDirection: nil,
                splitShare: nil,
                preCloseRoot: .pane(pane(77, host: "devbox")),
                preCloseZoomed: nil
            ),
            ttl: 30,
            now: base
        )
        XCTAssertTrue(mgr.hasValidEntries(now: base.addingTimeInterval(29)))
        XCTAssertFalse(mgr.entries.filter { $0.host == "devbox" }.isEmpty)
        mgr.pruneExpired(now: base.addingTimeInterval(30))
        XCTAssertTrue(mgr.entries.filter { $0.host == "devbox" }.isEmpty)
        XCTAssertFalse(mgr.entries.isEmpty)

        // Add another remote entry, then disconnect localHost only -> remote entry remains.
        mgr.recordPaneClose(
            host: "devbox",
            tabDragID: 3,
            workspaceID: 20,
            workspaceName: "dev",
            placement: UndoPanePlacement(
                pane: pane(88, host: "devbox"),
                wasFloating: false,
                floatingCard: nil,
                siblingAnchor: nil,
                splitDirection: nil,
                splitShare: nil,
                preCloseRoot: .pane(pane(88, host: "devbox")),
                preCloseZoomed: nil
            ),
            ttl: 120,
            now: base.addingTimeInterval(40)
        )
        mgr.removeAll(host: localHost)
        XCTAssertEqual(mgr.entries.map(\.host), ["devbox"])
    }

    func testEligibilityRejectsMultiHostOversizedQuickAndUnsupported() {
        let localOnly = [pane(1), pane(2)]
        XCTAssertTrue(UndoCloseManager.isEligibleGroup(
            localOnly, isQuick: false, isTerminating: false, isForceClose: false,
            isConnected: { _ in true }, supportsUndoClose: { _ in true }
        ))
        XCTAssertFalse(UndoCloseManager.isEligibleGroup(
            [pane(1, host: localHost), pane(2, host: "devbox")],
            isQuick: false, isTerminating: false, isForceClose: false,
            isConnected: { _ in true }, supportsUndoClose: { _ in true }
        ))
        let tooMany = (1...33).map { pane(UInt64($0)) }
        XCTAssertFalse(UndoCloseManager.isEligibleGroup(
            tooMany, isQuick: false, isTerminating: false, isForceClose: false,
            isConnected: { _ in true }, supportsUndoClose: { _ in true }
        ))
        XCTAssertFalse(UndoCloseManager.isEligibleGroup(
            localOnly, isQuick: true, isTerminating: false, isForceClose: false,
            isConnected: { _ in true }, supportsUndoClose: { _ in true }
        ))
        XCTAssertFalse(UndoCloseManager.isEligibleGroup(
            localOnly, isQuick: false, isTerminating: true, isForceClose: false,
            isConnected: { _ in true }, supportsUndoClose: { _ in true }
        ))
        XCTAssertFalse(UndoCloseManager.isEligibleGroup(
            localOnly, isQuick: false, isTerminating: false, isForceClose: true,
            isConnected: { _ in true }, supportsUndoClose: { _ in true }
        ))
        XCTAssertFalse(UndoCloseManager.isEligibleGroup(
            localOnly, isQuick: false, isTerminating: false, isForceClose: false,
            isConnected: { _ in true }, supportsUndoClose: { _ in false }
        ))
    }

    // MARK: - SessionManager UI restore integration tests

    private final class MockDaemon: @unchecked Sendable {
        var supportsUndo = true
        var deferCompletions = false
        var failNextBatchClose = false
        var disconnectedHosts: Set<HostId> = []
        var stack: [(host: HostId, panes: [PaneInfo])] = []
        var closedSingle: [PaneKey] = []
        var closedGroups: [[PaneKey]] = []
        var immediateCloses: [PaneKey] = []
        var undoRequestHosts: [HostId] = []
        var knownInfos: [PaneKey: PaneInfo] = [:]
        var eventSeq: [HostId: UInt64] = [:]
        var deferredOps: [@MainActor @Sendable () -> Void] = []

        private func fallbackInfo(_ pane: PaneKey) -> PaneInfo {
            PaneInfo(
                json: [
                    "id": pane.id,
                    "title": "restored-\(pane.id)",
                    "cwd": "/tmp",
                    "pid": 100,
                    "foreground": ["name": "zsh"],
                    "alive": true,
                    "at_prompt": true,
                ],
                host: pane.host
            )!
        }

        @MainActor
        func flushNextDeferred() {
            guard !deferredOps.isEmpty else { return }
            let op = deferredOps.removeFirst()
            op()
        }

        func transport() -> UndoCloseTransport {
            UndoCloseTransport(
                isConnected: { !self.disconnectedHosts.contains($0) },
                supportsUndoClose: { _ in self.supportsUndo },
                closePaneUndoableAsync: { pane, _, completion in
                    let work: @MainActor @Sendable () -> Void = {
                        self.closedSingle.append(pane)
                        let info = self.knownInfos[pane] ?? self.fallbackInfo(pane)
                        self.stack.append((pane.host, [info]))
                        completion(true)
                    }
                    if self.deferCompletions { self.deferredOps.append(work) } else { work() }
                },
                closePanesUndoableAsync: { panes, host, _, completion in
                    let work: @MainActor @Sendable () -> Void = {
                        self.closedGroups.append(panes)
                        if self.failNextBatchClose {
                            self.failNextBatchClose = false
                            completion(false)
                            return
                        }
                        let infos = panes.map { self.knownInfos[$0] ?? self.fallbackInfo($0) }
                        self.stack.append((host, infos))
                        completion(true)
                    }
                    if self.deferCompletions { self.deferredOps.append(work) } else { work() }
                },
                undoCloseAsync: { host, completion in
                    let work: @MainActor @Sendable () -> Void = {
                        self.undoRequestHosts.append(host)
                        guard let idx = self.stack.lastIndex(where: { $0.host == host }) else {
                            completion(nil)
                            return
                        }
                        completion(self.stack.remove(at: idx).panes)
                    }
                    if self.deferCompletions { self.deferredOps.append(work) } else { work() }
                },
                sendClosePane: { pane in
                    self.immediateCloses.append(pane)
                },
                currentEventSeq: { host in
                    self.eventSeq[host] ?? 0
                }
            )
        }
    }

    func testSinglePaneCloseAndUndoRestoresIntoOriginalTabAndPreservesZoom() {
        let mock = MockDaemon()
        mock.knownInfos[pane(1)] = info(1, title: "one")
        mock.knownInfos[pane(2)] = info(2, title: "two", icon: "neovim", color: 0x228833)
        manager.panes = mock.knownInfos
        manager.undoCloseTransport = mock.transport()

        let ws = manager.makeWorkspace(name: "work")
        let root: SplitNode = .split(axis: .horizontal, ratio: 0.35, first: .leaf(pane(1)), second: .leaf(pane(2)))
        let c = manager.makeController(root: root, focused: pane(2), zoomed: pane(2), title: nil, frame: nil)
        c.workspaceID = ws.id
        let originalTab = c.selectedTab

        // Close zoomed pane 2 via Cmd+W (userClosePane).
        manager.userClosePane(pane(2))
        XCTAssertEqual(mock.closedSingle, [pane(2)])
        XCTAssertEqual(originalTab.content.paneIds, [pane(1)])
        XCTAssertNil(originalTab.content.zoomedPane)
        XCTAssertEqual(manager.undoCloseManager.entries.count, 1)

        // Undo Close restores pane 2 into the same tab with its exact split layout, focus, and zoom state.
        var didRestore = false
        manager.undoClose { didRestore = $0 }
        XCTAssertTrue(didRestore)
        XCTAssertTrue(c.selectedTab === originalTab)
        XCTAssertEqual(originalTab.content.paneIds, [pane(1), pane(2)])
        XCTAssertEqual(originalTab.content.focusedPane, pane(2))
        XCTAssertEqual(originalTab.content.zoomedPane, pane(2))
        if case .split(let dir, let ratio, _, _) = originalTab.content.root.layoutNode {
            XCTAssertEqual(dir, .right)
            XCTAssertEqual(ratio, 0.35, accuracy: 0.01)
        } else {
            XCTFail("expected split layout preserved")
        }
        XCTAssertEqual(manager.panes[pane(2)]?.program?.icon, "neovim")
        XCTAssertEqual(manager.panes[pane(2)]?.program?.color, 0x228833)
    }

    func testSinglePaneUndoSplitsBesideFocusedWhenTabLayoutChanged() {
        let mock = MockDaemon()
        mock.knownInfos[pane(1)] = info(1)
        mock.knownInfos[pane(2)] = info(2)
        mock.knownInfos[pane(3)] = info(3)
        manager.panes = mock.knownInfos
        manager.undoCloseTransport = mock.transport()

        let ws = manager.makeWorkspace(name: "work")
        let root: SplitNode = .split(axis: .horizontal, ratio: 0.5, first: .leaf(pane(1)), second: .leaf(pane(2)))
        let c = manager.makeController(root: root, focused: pane(2), zoomed: nil, title: nil, frame: nil)
        c.workspaceID = ws.id
        let originalTab = c.selectedTab

        manager.userClosePane(pane(2))
        XCTAssertEqual(originalTab.content.paneIds, [pane(1)])

        // Mutate the tab layout while pane 2 is quarantined (add split pane 3 below pane 1).
        originalTab.content.split(target: pane(1), newPane: pane(3), direction: .down)
        XCTAssertEqual(originalTab.content.paneIds, [pane(1), pane(3)])

        // Undo still restores pane 2 cleanly into originalTab!
        var didRestore = false
        manager.undoClose { didRestore = $0 }
        XCTAssertTrue(didRestore)
        XCTAssertEqual(Set(originalTab.content.paneIds), Set([pane(1), pane(2), pane(3)]))
        XCTAssertEqual(originalTab.content.focusedPane, pane(2))
    }

    func testWholeTabCloseAndUndoPreservesMetadataLayoutAndTabIndex() throws {
        let mock = MockDaemon()
        mock.knownInfos[pane(1)] = info(1, title: "tab1")
        mock.knownInfos[pane(2)] = info(2, title: "left", icon: "cargo", color: 0xAA5511)
        mock.knownInfos[pane(3)] = info(3, title: "right")
        mock.knownInfos[pane(4)] = info(4, title: "tab3")
        manager.panes = mock.knownInfos
        manager.undoCloseTransport = mock.transport()

        let ws = manager.makeWorkspace(name: "work")
        let tab1 = TabItem(root: .leaf(pane(1)), focused: pane(1), zoomed: nil)
        let tab2 = TabItem(
            root: .split(axis: .horizontal, ratio: 0.4, first: .leaf(pane(2)), second: .leaf(pane(3))),
            focused: pane(2),
            zoomed: nil,
            floating: [FloatingPane(pane: pane(5), frame: [0.1, 0.1, 0.4, 0.4])],
            title: "Custom Build"
        )
        tab2.pinned = true
        tab2.muted = true
        tab2.unread = true
        let tab3 = TabItem(root: .leaf(pane(4)), focused: pane(4), zoomed: nil)

        let c = manager.makeController(tabs: [tab1, tab2, tab3], selectedIndex: 1, frame: nil)
        c.workspaceID = ws.id

        // Close selected tab2 via windowShouldClose (Cmd+Shift+W).
        let window = try XCTUnwrap(c.window)
        XCTAssertFalse(c.windowShouldClose(window))
        XCTAssertEqual(c.tabs.count, 2)
        XCTAssertEqual(mock.closedGroups, [[pane(2), pane(3), pane(5)]])

        // Undo Close recreates tab2 at index 1 with all metadata, splits, floating pane, icon/color.
        var didRestore = false
        manager.undoClose { didRestore = $0 }
        XCTAssertTrue(didRestore)
        XCTAssertEqual(c.tabs.count, 3)
        let restored = c.tabs[1]
        XCTAssertTrue(c.selectedTab === restored)
        XCTAssertEqual(restored.titleOverride, "Custom Build")
        XCTAssertTrue(restored.pinned)
        XCTAssertTrue(restored.muted)
        XCTAssertTrue(restored.unread)
        XCTAssertEqual(restored.content.paneIds, [pane(2), pane(3), pane(5)])
        XCTAssertEqual(restored.content.floating.map(\.pane), [pane(5)])
        XCTAssertEqual(manager.panes[pane(2)]?.program?.icon, "cargo")
        XCTAssertEqual(manager.panes[pane(2)]?.program?.color, 0xAA5511)
    }

    func testClosingLastWindowReopensViaAppDelegateAndPreservesUnreadAndNativeTabMetadata() throws {
        // (a) Sidebar mode: close the sole window's tab and reopen via AppDelegate.undoClose.
        let mock = MockDaemon()
        mock.knownInfos[pane(1)] = info(1, title: "last-win")
        manager.panes = mock.knownInfos
        manager.undoCloseTransport = mock.transport()

        let ws = manager.makeWorkspace(name: "solo")
        let tab = TabItem(root: .leaf(pane(1)), focused: pane(1), zoomed: nil, title: "Solo Tab")
        tab.pinned = true
        tab.muted = true
        tab.unread = true
        let c = manager.makeController(tabs: [tab], selectedIndex: 0, frame: nil)
        c.workspaceID = ws.id

        let win = try XCTUnwrap(c.window)
        XCTAssertTrue(c.windowShouldClose(win))
        win.close()
        XCTAssertTrue(manager.liveControllers.isEmpty)

        let delegate = AppDelegate()
        delegate.undoClose(nil)
        XCTAssertEqual(manager.liveControllers.count, 1)
        let reopened = try XCTUnwrap(manager.liveControllers.first)
        XCTAssertEqual(reopened.workspaceID, ws.id)
        XCTAssertEqual(reopened.selectedTab.titleOverride, "Solo Tab")
        XCTAssertTrue(reopened.selectedTab.pinned)
        XCTAssertTrue(reopened.selectedTab.muted)
        XCTAssertTrue(reopened.selectedTab.unread)
        XCTAssertEqual(reopened.selectedTab.content.paneIds, [pane(1)])
    }

    func testNativeTabsRestoreWithExistingHiddenTabsPreservesWorkspaceIDAndFloatingHidden() {
        manager.config.sidebarTabs = false
        let mock = MockDaemon()
        mock.knownInfos[pane(10)] = info(10, title: "hidden-existing")
        mock.knownInfos[pane(11)] = info(11, title: "hidden-float")
        mock.knownInfos[pane(12)] = info(12, title: "restored-native")
        manager.panes = mock.knownInfos
        manager.undoCloseTransport = mock.transport()

        let ws = manager.makeWorkspace(name: "native-ws")
        ws.hiddenTabs = [
            TabLayout(
                title: "Existing Native",
                root: .pane(pane(10)),
                focused: 10,
                zoomed: nil,
                floating: [FloatingPane(pane: pane(11), frame: [0.1, 0.1, 0.4, 0.4])],
                floatingHidden: true
            ),
        ]
        // Record a tab close at index 1 in `ws` while no regular window is open.
        var closedTab = TabLayout(title: "Restored Native", root: .pane(pane(12)), focused: 12, zoomed: nil)
        closedTab.unread = true
        manager.undoCloseManager.recordTabClose(
            host: localHost,
            snapshot: UndoTabSnapshot(layout: closedTab, workspaceID: ws.id, workspaceName: ws.name, tabIndex: 1)
        )
        mock.stack.append((localHost, [info(12, title: "restored-native")]))

        var didRestore = false
        manager.undoClose { didRestore = $0 }
        XCTAssertTrue(didRestore)

        let regular = manager.regularControllers
        XCTAssertEqual(regular.count, 2)
        for ctrl in regular {
            XCTAssertEqual(ctrl.workspaceID, ws.id, "every native tab controller must carry ws.id")
        }
        let existingCtrl = regular.first { $0.content.paneIds.contains(pane(10)) }
        XCTAssertEqual(existingCtrl?.content.floatingHidden, true)
        let restoredCtrl = regular.first { $0.content.paneIds == [pane(12)] }
        XCTAssertEqual(restoredCtrl?.selectedTab.unread, true)
        XCTAssertEqual(restoredCtrl?.selectedTab.titleOverride, "Restored Native")
    }

    func testPaneClosedBeforeTabCloseRestoresIntoNewTabWhenOriginalTabGone() throws {
        let mock = MockDaemon()
        mock.knownInfos[pane(1)] = info(1)
        mock.knownInfos[pane(2)] = info(2)
        mock.knownInfos[pane(3)] = info(3)
        manager.panes = mock.knownInfos
        manager.undoCloseTransport = mock.transport()

        let ws = manager.makeWorkspace(name: "work")
        let tab1 = TabItem(
            root: .split(axis: .horizontal, ratio: 0.5, first: .leaf(pane(1)), second: .leaf(pane(2))),
            focused: pane(2),
            zoomed: nil
        )
        let tab2 = TabItem(root: .leaf(pane(3)), focused: pane(3), zoomed: nil)
        let c = manager.makeController(tabs: [tab1, tab2], selectedIndex: 0, frame: nil)
        c.workspaceID = ws.id

        manager.userClosePane(pane(2))
        manager.userClosePane(pane(1))
        XCTAssertEqual(c.tabs.count, 1)

        manager.undoClose()
        XCTAssertEqual(c.tabs.count, 2)
        manager.undoClose()
        XCTAssertEqual(c.tabs.count, 3)
        XCTAssertEqual(c.selectedTab.content.paneIds, [pane(2)])
    }

    func testCLIOriginatedUndoCloseWhenUIStackEmptyOrRemoteStaleFallsBackToLocalHost() {
        let mock = MockDaemon()
        mock.stack.append((localHost, [info(99, title: "cli-shell")]))
        manager.undoCloseTransport = mock.transport()

        let ws = manager.makeWorkspace(name: "work")
        let c = manager.makeController(root: .leaf(pane(1)), focused: pane(1), zoomed: nil, title: nil, frame: nil)
        c.workspaceID = ws.id

        // Even if a stale remote UI landing fails/returns empty, fallbackHost (localHost) is still tried!
        manager.undoCloseManager.recordTabClose(
            host: "stale-remote",
            snapshot: UndoTabSnapshot(
                layout: TabLayout(title: nil, root: .pane(pane(50, host: "stale-remote")), focused: 50, zoomed: nil),
                workspaceID: 999,
                workspaceName: "remote",
                tabIndex: 0
            )
        )

        var didRestore = false
        manager.undoClose { didRestore = $0 }
        XCTAssertTrue(didRestore)
        XCTAssertEqual(c.tabs.count, 2)
        XCTAssertEqual(c.selectedTab.content.paneIds, [pane(99)])
        XCTAssertEqual(manager.panes[pane(99)]?.title, "cli-shell")
    }

    func testAsyncSerializationForCloseThenImmediateUndoAndRapidCmdShiftT() {
        let mock = MockDaemon()
        mock.deferCompletions = true
        mock.knownInfos[pane(1)] = info(1)
        mock.knownInfos[pane(2)] = info(2)
        mock.knownInfos[pane(3)] = info(3)
        manager.panes = mock.knownInfos
        manager.undoCloseTransport = mock.transport()

        let ws = manager.makeWorkspace(name: "work")
        let tab1 = TabItem(root: .leaf(pane(1)), focused: pane(1), zoomed: nil)
        let tab2 = TabItem(root: .leaf(pane(2)), focused: pane(2), zoomed: nil)
        let tab3 = TabItem(root: .leaf(pane(3)), focused: pane(3), zoomed: nil)
        let c = manager.makeController(tabs: [tab1, tab2, tab3], selectedIndex: 2, frame: nil)
        c.workspaceID = ws.id

        // Close pane 3 and pane 2 while daemon replies are still deferred.
        manager.userClosePane(pane(3))
        manager.userClosePane(pane(2))
        XCTAssertEqual(manager.inFlightUndoableCloses[localHost], 2)
        XCTAssertEqual(c.tabs.count, 1)

        // Rapidly press Cmd+Shift+T twice before the closes even complete!
        var undoResults: [Bool] = []
        manager.undoClose { undoResults.append($0) }
        manager.undoClose { undoResults.append($0) }
        XCTAssertEqual(manager.queuedUndoCloses.count, 2)
        XCTAssertFalse(manager.isUndoingClose)

        // Complete close #1 (pane 3): close #2 is still in flight so undo waits.
        mock.flushNextDeferred()
        XCTAssertEqual(manager.inFlightUndoableCloses[localHost], 1)
        XCTAssertEqual(c.tabs.count, 1)

        // Complete close #2 (pane 2): undo #1 now automatically dispatches!
        mock.flushNextDeferred()
        XCTAssertNil(manager.inFlightUndoableCloses[localHost])
        XCTAssertTrue(manager.isUndoingClose)
        XCTAssertEqual(manager.queuedUndoCloses.count, 1)

        // Complete undo #1 -> pane 2 restored, undo #2 automatically dispatches!
        mock.flushNextDeferred()
        XCTAssertEqual(c.tabs.count, 2)
        XCTAssertTrue(manager.isUndoingClose)
        XCTAssertEqual(manager.queuedUndoCloses.count, 0)
        XCTAssertEqual(undoResults, [true])

        // Complete undo #2 -> pane 3 restored!
        mock.flushNextDeferred()
        XCTAssertEqual(c.tabs.count, 3)
        XCTAssertFalse(manager.isUndoingClose)
        XCTAssertEqual(undoResults, [true, true])
    }

    func testFailedAsyncUndoableBatchCloseFallsBackToImmediateClose() {
        let mock = MockDaemon()
        mock.deferCompletions = true
        mock.failNextBatchClose = true
        mock.knownInfos[pane(1)] = info(1)
        mock.knownInfos[pane(2)] = info(2)
        mock.knownInfos[pane(3)] = info(3)
        manager.panes = mock.knownInfos
        manager.undoCloseTransport = mock.transport()

        let ws = manager.makeWorkspace(name: "work")
        let tab1 = TabItem(
            root: .split(axis: .horizontal, ratio: 0.5, first: .leaf(pane(1)), second: .leaf(pane(2))),
            focused: pane(1),
            zoomed: nil
        )
        let tab2 = TabItem(root: .leaf(pane(3)), focused: pane(3), zoomed: nil)
        let c = manager.makeController(tabs: [tab1, tab2], selectedIndex: 0, frame: nil)
        c.workspaceID = ws.id

        manager.closeTabPanes(tab1, in: c, handoffRemove: nil)
        XCTAssertEqual(manager.inFlightUndoableCloses[localHost], 1)
        XCTAssertEqual(manager.undoCloseManager.entries.count, 1)
        XCTAssertTrue(mock.immediateCloses.isEmpty)

        // Rejected async batch must roll back landing AND send fallback ClosePane for every pane.
        mock.flushNextDeferred()
        XCTAssertNil(manager.inFlightUndoableCloses[localHost])
        XCTAssertTrue(manager.undoCloseManager.entries.isEmpty)
        XCTAssertEqual(mock.immediateCloses, [pane(1), pane(2)])
    }

    func testDisconnectWhileCloseInFlightAndUndoQueuedDrainsCleanly() {
        let mock = MockDaemon()
        mock.deferCompletions = true
        let remoteHost: HostId = "devbox"
        mock.knownInfos[pane(10, host: remoteHost)] = info(10, host: remoteHost)
        mock.knownInfos[pane(20, host: remoteHost)] = info(20, host: remoteHost)
        mock.knownInfos[pane(1)] = info(1)
        mock.knownInfos[pane(2)] = info(2)
        manager.panes = mock.knownInfos
        manager.undoCloseTransport = mock.transport()

        let remoteWs = manager.makeWorkspace(name: "remote", host: remoteHost)
        let rc = manager.makeController(
            root: .split(axis: .horizontal, ratio: 0.5, first: .leaf(pane(10, host: remoteHost)), second: .leaf(pane(20, host: remoteHost))),
            focused: pane(10, host: remoteHost),
            zoomed: nil,
            title: nil,
            frame: nil
        )
        rc.workspaceID = remoteWs.id

        let localWs = manager.makeWorkspace(name: "local")
        let localTab1 = TabItem(root: .leaf(pane(1)), focused: pane(1), zoomed: nil)
        let localTab2 = TabItem(root: .leaf(pane(2)), focused: pane(2), zoomed: nil)
        let lc = manager.makeController(tabs: [localTab1, localTab2], selectedIndex: 1, frame: nil)
        lc.workspaceID = localWs.id

        // Close remote pane while response is deferred, then queue two Cmd+Shift+T requests.
        manager.userClosePane(pane(10, host: remoteHost))
        XCTAssertEqual(manager.inFlightUndoableCloses[remoteHost], 1)

        var queuedResults: [Bool] = []
        manager.undoClose { queuedResults.append($0) }
        manager.undoClose { queuedResults.append($0) }
        XCTAssertEqual(manager.queuedUndoCloses.count, 2)

        // Remote disconnects before close completes: queued undo requests drain cleanly immediately.
        mock.disconnectedHosts.insert(remoteHost)
        manager.handleDisconnect(host: remoteHost)
        XCTAssertNil(manager.inFlightUndoableCloses[remoteHost])
        XCTAssertTrue(manager.undoCloseManager.entries.isEmpty)

        // Fallback probes localHost once (empty stack) and drains all queued callers with false,
        // without firing redundant RPCs for the second queued caller.
        XCTAssertEqual(mock.deferredOps.count, 2) // [stale remote close, single fallback localHost undo]
        mock.flushNextDeferred() // stale remote close dropped by host epoch guard
        XCTAssertTrue(mock.immediateCloses.isEmpty)
        mock.flushNextDeferred() // single localHost fallback returns nil
        XCTAssertEqual(mock.undoRequestHosts, [localHost])
        XCTAssertEqual(queuedResults, [false, false])
        XCTAssertTrue(manager.queuedUndoCloses.isEmpty)
        XCTAssertFalse(manager.isUndoingClose)

        // A later unrelated local close must NOT be auto-undone by anything left in the queue!
        mock.deferCompletions = false
        manager.userClosePane(pane(2))
        XCTAssertEqual(lc.tabs.count, 1)
        XCTAssertEqual(mock.undoRequestHosts, [localHost])
    }

    func testQuickTerminalAndOlderDaemonFallbackToImmediateClose() {
        let mock = MockDaemon()
        mock.knownInfos[pane(1)] = info(1)
        mock.knownInfos[pane(2)] = info(2)
        manager.panes = mock.knownInfos
        manager.undoCloseTransport = mock.transport()

        let quick = manager.makeController(
            root: .leaf(pane(1)), focused: pane(1), zoomed: nil, title: nil, frame: nil, quick: true
        )
        manager.userClosePane(pane(1))
        XCTAssertTrue(quick.isClosed)
        XCTAssertEqual(mock.immediateCloses, [pane(1)])
        XCTAssertTrue(mock.closedSingle.isEmpty)
        XCTAssertTrue(manager.undoCloseManager.entries.isEmpty)

        mock.supportsUndo = false
        let ws = manager.makeWorkspace(name: "legacy")
        let c = manager.makeController(root: .leaf(pane(2)), focused: pane(2), zoomed: nil, title: nil, frame: nil)
        c.workspaceID = ws.id
        manager.userClosePane(pane(2))
        XCTAssertEqual(mock.immediateCloses, [pane(1), pane(2)])
        XCTAssertTrue(manager.undoCloseManager.entries.isEmpty)
    }

    func testHostDisconnectClearsEntriesForHost() {
        let mock = MockDaemon()
        manager.undoCloseTransport = mock.transport()
        let now = Date()
        manager.undoCloseManager.recordTabClose(
            host: "devbox",
            snapshot: UndoTabSnapshot(
                layout: TabLayout(title: nil, root: .pane(pane(5, host: "devbox")), focused: 5, zoomed: nil),
                workspaceID: 1,
                workspaceName: "remote",
                tabIndex: 0
            ),
            now: now
        )
        manager.undoCloseManager.recordTabClose(
            host: localHost,
            snapshot: UndoTabSnapshot(
                layout: TabLayout(title: nil, root: .pane(pane(6)), focused: 6, zoomed: nil),
                workspaceID: 2,
                workspaceName: "local",
                tabIndex: 0
            ),
            now: now
        )

        manager.handleDisconnect(host: "devbox")
        XCTAssertEqual(manager.undoCloseManager.entries.map(\.host), [localHost])
    }

    func testMenuItemValidationAndCommandPaletteExposeUndoClose() throws {
        let main = MainMenu.build()
        let item = try XCTUnwrap(MainMenu.item(forAction: "undo_close", in: main))
        XCTAssertEqual(item.keyEquivalent, "t")
        XCTAssertEqual(item.keyEquivalentModifierMask, [.command, .shift])

        let mock = MockDaemon()
        mock.supportsUndo = false
        manager.undoCloseTransport = mock.transport()
        let delegate = AppDelegate()
        XCTAssertFalse(delegate.validateMenuItem(item))

        mock.supportsUndo = true
        XCTAssertTrue(delegate.validateMenuItem(item))
    }

    func testStalePaneClosedBeforeRestoreIsIgnoredWhileLaterPaneClosedRemovesPane() {
        let mock = MockDaemon()
        mock.knownInfos[pane(1)] = info(1)
        mock.knownInfos[pane(2)] = info(2)
        mock.eventSeq[localHost] = 10
        manager.panes = mock.knownInfos
        manager.undoCloseTransport = mock.transport()

        let ws = manager.makeWorkspace(name: "work")
        let c = manager.makeController(
            root: .split(axis: .horizontal, ratio: 0.5, first: .leaf(pane(1)), second: .leaf(pane(2))),
            focused: pane(2),
            zoomed: nil,
            title: nil,
            frame: nil
        )
        c.workspaceID = ws.id

        manager.userClosePane(pane(2))
        manager.undoClose()
        XCTAssertEqual(c.selectedTab.content.paneIds, [pane(1), pane(2)])

        manager.handlePaneClosed(pane(2), eventSequence: 10)
        XCTAssertEqual(c.selectedTab.content.paneIds, [pane(1), pane(2)], "stale PaneClosed must not remove restored pane")

        manager.handlePaneClosed(pane(2), eventSequence: 11)
        XCTAssertEqual(c.selectedTab.content.paneIds, [pane(1)])
    }
}
