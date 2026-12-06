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
        manager.undoCloseManager.removeAll()
        manager.suppressedCloseUntilSeq.removeAll()
        manager.undoCloseTransport = .live
    }

    override func tearDown() async throws {
        for c in manager.liveControllers {
            c.closingWithoutConfirmation = true
            c.window?.close()
        }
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
        // Multi-host tab rejected.
        XCTAssertFalse(UndoCloseManager.isEligibleGroup(
            [pane(1, host: localHost), pane(2, host: "devbox")],
            isQuick: false, isTerminating: false, isForceClose: false,
            isConnected: { _ in true }, supportsUndoClose: { _ in true }
        ))
        // > 32 panes rejected.
        let tooMany = (1...33).map { pane(UInt64($0)) }
        XCTAssertFalse(UndoCloseManager.isEligibleGroup(
            tooMany, isQuick: false, isTerminating: false, isForceClose: false,
            isConnected: { _ in true }, supportsUndoClose: { _ in true }
        ))
        // Quick terminal / terminating / force-close / unsupported daemon rejected.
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

    private final class MockDaemon {
        var supportsUndo = true
        var stack: [(host: HostId, panes: [PaneInfo])] = []
        var closedSingle: [PaneKey] = []
        var closedGroups: [[PaneKey]] = []
        var immediateCloses: [PaneKey] = []
        var knownInfos: [PaneKey: PaneInfo] = [:]
        var eventSeq: [HostId: UInt64] = [:]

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

        func transport() -> UndoCloseTransport {
            UndoCloseTransport(
                isConnected: { _ in true },
                supportsUndoClose: { _ in self.supportsUndo },
                closePaneUndoable: { pane, _ in
                    self.closedSingle.append(pane)
                    let info = self.knownInfos[pane] ?? self.fallbackInfo(pane)
                    self.stack.append((pane.host, [info]))
                    return true
                },
                closePanesUndoable: { panes, host, _ in
                    self.closedGroups.append(panes)
                    let infos = panes.map { self.knownInfos[$0] ?? self.fallbackInfo($0) }
                    self.stack.append((host, infos))
                    return true
                },
                undoClose: { host in
                    guard let idx = self.stack.lastIndex(where: { $0.host == host }) else { return nil }
                    return self.stack.remove(at: idx).panes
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

    func testSinglePaneCloseAndUndoRestoresIntoOriginalTab() {
        let mock = MockDaemon()
        mock.knownInfos[pane(1)] = info(1, title: "one")
        mock.knownInfos[pane(2)] = info(2, title: "two", icon: "neovim", color: 0x228833)
        manager.panes = mock.knownInfos
        manager.undoCloseTransport = mock.transport()

        let ws = manager.makeWorkspace(name: "work")
        let root: SplitNode = .split(axis: .horizontal, ratio: 0.35, first: .leaf(pane(1)), second: .leaf(pane(2)))
        let c = manager.makeController(root: root, focused: pane(2), zoomed: nil, title: nil, frame: nil)
        c.workspaceID = ws.id
        let originalTab = c.selectedTab

        // Close pane 2 via Cmd+W (userClosePane).
        manager.userClosePane(pane(2))
        XCTAssertEqual(mock.closedSingle, [pane(2)])
        XCTAssertEqual(originalTab.content.paneIds, [pane(1)])
        XCTAssertEqual(manager.undoCloseManager.entries.count, 1)

        // Undo Close restores pane 2 into the same tab with its exact split layout and focuses it.
        XCTAssertTrue(manager.undoClose())
        XCTAssertTrue(c.selectedTab === originalTab)
        XCTAssertEqual(originalTab.content.paneIds, [pane(1), pane(2)])
        XCTAssertEqual(originalTab.content.focusedPane, pane(2))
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
        XCTAssertTrue(manager.undoClose())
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
        XCTAssertTrue(manager.undoClose())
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

        // Close pane 2 (pane landing), then close pane 1 (tab landing, tab1 closes).
        manager.userClosePane(pane(2))
        manager.userClosePane(pane(1))
        XCTAssertEqual(c.tabs.count, 1)

        // First undo restores [pane 1] tab.
        XCTAssertTrue(manager.undoClose())
        XCTAssertEqual(c.tabs.count, 2)
        // Second undo pops pane 2 landing whose original tab1 is closed -> falls back to new tab!
        XCTAssertTrue(manager.undoClose())
        XCTAssertEqual(c.tabs.count, 3)
        XCTAssertEqual(c.selectedTab.content.paneIds, [pane(2)])
    }

    func testCLIOriginatedUndoCloseWhenUIStackEmptyRestoresIntoNewTab() {
        let mock = MockDaemon()
        // CLI closed pane 99 directly on the daemon; UI stack has nothing.
        mock.stack.append((localHost, [info(99, title: "cli-shell")]))
        manager.undoCloseTransport = mock.transport()

        let ws = manager.makeWorkspace(name: "work")
        let c = manager.makeController(root: .leaf(pane(1)), focused: pane(1), zoomed: nil, title: nil, frame: nil)
        c.workspaceID = ws.id

        XCTAssertTrue(manager.undoCloseManager.entries.isEmpty)
        XCTAssertTrue(manager.canAttemptUndoClose)
        XCTAssertTrue(manager.undoClose())
        XCTAssertEqual(c.tabs.count, 2)
        XCTAssertEqual(c.selectedTab.content.paneIds, [pane(99)])
        XCTAssertEqual(manager.panes[pane(99)]?.title, "cli-shell")
    }

    func testQuickTerminalAndOlderDaemonFallbackToImmediateClose() {
        let mock = MockDaemon()
        mock.knownInfos[pane(1)] = info(1)
        mock.knownInfos[pane(2)] = info(2)
        manager.panes = mock.knownInfos
        manager.undoCloseTransport = mock.transport()

        // Quick terminal must never push undo landings or send ClosePaneUndoable.
        let quick = manager.makeController(
            root: .leaf(pane(1)), focused: pane(1), zoomed: nil, title: nil, frame: nil, quick: true
        )
        manager.userClosePane(pane(1))
        XCTAssertTrue(quick.isClosed)
        XCTAssertEqual(mock.immediateCloses, [pane(1)])
        XCTAssertTrue(mock.closedSingle.isEmpty)
        XCTAssertTrue(manager.undoCloseManager.entries.isEmpty)

        // Older daemon without CAP_UNDO_CLOSE falls back to sendClosePane.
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
        // Simulate event #10 arriving asynchronously after undo already restored pane 2.
        XCTAssertTrue(manager.undoClose())
        XCTAssertEqual(c.selectedTab.content.paneIds, [pane(1), pane(2)])

        manager.handlePaneClosed(pane(2), eventSequence: 10)
        XCTAssertEqual(c.selectedTab.content.paneIds, [pane(1), pane(2)], "stale PaneClosed must not remove restored pane")

        // A genuinely newer PaneClosed (#11 > cutoff 10) removes pane 2 as expected.
        manager.handlePaneClosed(pane(2), eventSequence: 11)
        XCTAssertEqual(c.selectedTab.content.paneIds, [pane(1)])
    }
}
