import AppKit
import XCTest
@testable import Thurm

@MainActor
final class RemoteLayoutSyncTests: XCTestCase {
    private var manager: SessionManager { SessionManager.shared }

    private var savedSessionReady = false
    private var savedWorkspaces: [Workspace] = []
    private var savedPanes: [PaneKey: PaneInfo] = [:]
    private var savedTabHistory = TabHistory()
    private var savedLastLayoutJSON: String?
    private var savedLayoutRevision: UInt64 = 0
    private var savedRemoteStates: [HostId: RemoteLayoutSyncState] = [:]
    private var savedPendingCreated: [HostId: Set<PaneKey>] = [:]
    private var savedSidebarTabs = true
    private var savedAutoBalance = true

    override func setUp() async throws {
        try await super.setUp()
        _ = NSApplication.shared
        savedSessionReady = manager.sessionReady
        savedWorkspaces = manager.workspaces
        savedPanes = manager.panes
        savedTabHistory = manager.tabHistory
        savedLastLayoutJSON = manager.lastLayoutJSON
        savedLayoutRevision = manager.layoutRevision
        savedRemoteStates = manager.remoteLayoutStates
        savedPendingCreated = manager.pendingCreatedRemotePanes
        savedSidebarTabs = manager.config.sidebarTabs
        savedAutoBalance = manager.config.autoBalance

        manager.sessionReady = true
        manager.config.sidebarTabs = true
        manager.config.autoBalance = true
        manager.workspaces = []
        manager.panes = [:]
        manager.tabHistory = TabHistory()
        manager.remoteLayoutStates = [:]
        manager.pendingCreatedRemotePanes = [:]
        manager.onLayoutSaveForTesting = nil
        manager.onRemoteLayoutSaveForTesting = nil
        manager.isReconcilingExternalLayout = false
    }

    override func tearDown() async throws {
        manager.onLayoutSaveForTesting = nil
        manager.onRemoteLayoutSaveForTesting = nil
        for c in manager.liveControllers {
            c.closingWithoutConfirmation = true
            c.window?.close()
        }
        manager.workspaces = savedWorkspaces
        manager.panes = savedPanes
        manager.tabHistory = savedTabHistory
        manager.sessionReady = savedSessionReady
        manager.lastLayoutJSON = savedLastLayoutJSON
        manager.layoutRevision = savedLayoutRevision
        manager.remoteLayoutStates = savedRemoteStates
        manager.pendingCreatedRemotePanes = savedPendingCreated
        manager.config.sidebarTabs = savedSidebarTabs
        manager.config.autoBalance = savedAutoBalance
        manager.isReconcilingExternalLayout = false
        Remotes.shared.pendingCloses = [:]
        try await super.tearDown()
    }

    private let remoteHost = "buildbox"

    private func localPane(_ id: UInt64) -> PaneKey { PaneKey(localHost, id) }
    private func remotePane(_ id: UInt64, host: HostId? = nil) -> PaneKey { PaneKey(host ?? remoteHost, id) }

    private func registerPane(_ id: UInt64, host: HostId) {
        let key = PaneKey(host, id)
        manager.panes[key] = PaneInfo(json: ["id": id], host: host)!
    }

    private func leafTab(_ id: UInt64, host: HostId = localHost, title: String? = nil) -> TabLayout {
        TabLayout(title: title, root: .pane(PaneKey(host, id)), focused: id, zoomed: nil)
    }

    func testRemoteSplitFloatDockReconciliationMatchesLiveWorkflowWithoutEchoOrIDCollision() {
        registerPane(1, host: localHost)
        registerPane(217, host: remoteHost)
        registerPane(261, host: remoteHost)

        // Local workspace uses ID 2 (same numeric ID as the remote daemon's workspace 2).
        let localWS = Workspace(id: 2, name: "local-main", host: localHost)
        localWS.hiddenTabs = [leafTab(1, host: localHost)]

        // Remote workspace on this Mac initially only knows pane 217 (local ID 5, unlinked yet).
        let remoteWS = Workspace(id: 5, name: remoteHost, host: remoteHost)
        manager.workspaces = [localWS, remoteWS]

        let live = manager.makeController(
            root: .leaf(remotePane(217)),
            focused: remotePane(217),
            zoomed: nil,
            title: nil,
            frame: nil
        )
        live.workspaceID = remoteWS.id

        var remoteSaves: [(host: HostId, json: String, blocking: Bool)] = []
        manager.onRemoteLayoutSaveForTesting = { host, json, blocking in
            remoteSaves.append((host, json, blocking))
        }

        // 1. Peer splits pane 261 next to 217 on the remote host.
        let splitIncoming = Layout(
            windows: [
                WindowLayout(
                    frame: [0, 0, 900, 700],
                    tabs: [
                        TabLayout(
                            title: nil,
                            root: .split(dir: .right, ratio: 0.5, first: .pane(localPane(217)), second: .pane(localPane(261))),
                            focused: 261,
                            zoomed: nil
                        ),
                    ],
                    selectedTab: 0,
                    fullscreen: false,
                    workspace: 2
                ),
            ],
            workspaces: [
                WorkspaceLayout(id: 2, name: "alpha-ws", lastActive: 1_700_000_010, tabs: [], selectedTab: 0),
            ],
            quick: nil
        )
        manager.reconcileRemoteLayout(splitIncoming, revision: 10, host: remoteHost)

        XCTAssertEqual(remoteWS.remoteWorkspaceID, 2)
        XCTAssertEqual(remoteWS.name, "alpha-ws")
        XCTAssertEqual(localWS.id, 2)
        XCTAssertEqual(localWS.name, "local-main", "local workspace sharing numeric ID 2 must remain untouched")
        XCTAssertEqual(localWS.hiddenTabs.first?.panes, [localPane(1)])
        XCTAssertEqual(live.tabs.count, 1)
        XCTAssertEqual(live.content.root.panes, [remotePane(217), remotePane(261)])
        XCTAssertTrue(live.content.floating.isEmpty)
        XCTAssertEqual(remoteSaves.count, 0, "reconciling remote layout must not echo SetLayout back")

        // 2. Peer floats pane 261 on the remote host.
        let floatIncoming = Layout(
            windows: [
                WindowLayout(
                    frame: [0, 0, 900, 700],
                    tabs: [
                        TabLayout(
                            title: nil,
                            root: .pane(localPane(217)),
                            focused: 261,
                            zoomed: nil,
                            floating: [FloatingPane(pane: localPane(261), frame: [0.22, 0.18, 0.56, 0.6])],
                            floatingHidden: false
                        ),
                    ],
                    selectedTab: 0,
                    fullscreen: false,
                    workspace: 2
                ),
            ],
            workspaces: [
                WorkspaceLayout(id: 2, name: "alpha-ws", lastActive: 1_700_000_020, tabs: [], selectedTab: 0),
            ],
            quick: nil
        )
        manager.reconcileRemoteLayout(floatIncoming, revision: 11, host: remoteHost)

        XCTAssertEqual(live.tabs.count, 1)
        XCTAssertEqual(live.content.root.panes, [remotePane(217)])
        XCTAssertEqual(live.content.floating.map(\.pane), [remotePane(261)])
        XCTAssertEqual(live.content.visiblePaneIds, [remotePane(217), remotePane(261)])
        XCTAssertEqual(remoteSaves.count, 0)

        // 3. Stale revision (10 <= 11) must be ignored.
        manager.reconcileRemoteLayout(splitIncoming, revision: 10, host: remoteHost)
        XCTAssertEqual(live.content.floating.map(\.pane), [remotePane(261)], "stale revision must not revert floating card")

        // 4. Peer docks pane 261 back into splits on the remote host.
        manager.reconcileRemoteLayout(splitIncoming, revision: 12, host: remoteHost)

        XCTAssertEqual(live.tabs.count, 1)
        XCTAssertEqual(live.content.root.panes, [remotePane(217), remotePane(261)])
        XCTAssertTrue(live.content.floating.isEmpty)
        XCTAssertEqual(live.content.visiblePaneIds, [remotePane(217), remotePane(261)])
        XCTAssertEqual(remoteSaves.count, 0)
    }

    func testRemoteReconnectLayoutSyncPlacesPaneInSplitTabInsteadOfSeparateOrphanTab() {
        registerPane(217, host: remoteHost)
        registerPane(254, host: remoteHost)
        registerPane(261, host: remoteHost)

        // Local restored session only knew about pane 217 in buildbox's workspace.
        let remoteWS = Workspace(id: 1, name: remoteHost, host: remoteHost)
        manager.workspaces = [remoteWS]
        let live = manager.makeController(
            root: .leaf(remotePane(217)),
            focused: remotePane(217),
            zoomed: nil,
            title: nil,
            frame: nil
        )
        live.workspaceID = remoteWS.id

        // On reconnect, remote daemon reports workspace 2 with (217 + floating 261) and hidden workspace 4 with 254.
        let remoteLayout = Layout(
            windows: [
                WindowLayout(
                    frame: [0, 74, 897, 735],
                    tabs: [
                        TabLayout(
                            title: nil,
                            root: .pane(localPane(217)),
                            focused: 261,
                            zoomed: nil,
                            floating: [FloatingPane(pane: localPane(261), frame: [0.22, 0.18, 0.56, 0.6])]
                        ),
                    ],
                    selectedTab: 0,
                    fullscreen: false,
                    workspace: 2
                ),
            ],
            workspaces: [
                WorkspaceLayout(id: 2, name: "ws-primary", lastActive: 1_700_000_100, tabs: [], selectedTab: 0),
                WorkspaceLayout(id: 4, name: "ws-secondary", lastActive: 1_700_000_050, tabs: [leafTab(254)], selectedTab: 0),
            ],
            quick: nil
        )
        let listed: Set<PaneKey> = [remotePane(217), remotePane(254), remotePane(261)]
        manager.reconcileRemoteLayout(remoteLayout, revision: 5, host: remoteHost, livePanes: listed)

        // No unknown orphan panes remain after reconciliation.
        var known = Set(manager.liveTabs.flatMap { $0.content.paneIds })
        known.formUnion(manager.workspaces.flatMap { $0.hiddenTabs.flatMap(\.panes) })
        XCTAssertEqual(known, listed, "all live remote panes should be placed by remote layout sync")

        // Pane 261 is floating inside pane 217's tab — NOT a separate tab.
        XCTAssertEqual(live.tabs.count, 1)
        XCTAssertEqual(live.content.root.panes, [remotePane(217)])
        XCTAssertEqual(live.content.floating.map(\.pane), [remotePane(261)])

        // Workspace 4 was created as a hidden remote workspace holding pane 254.
        let secondary = manager.workspaces.first { $0.host == remoteHost && $0.remoteWorkspaceID == 4 }
        XCTAssertNotNil(secondary)
        XCTAssertEqual(secondary?.name, "ws-secondary")
        XCTAssertEqual(secondary?.hiddenTabs.first?.panes, [remotePane(254)])
    }

    func testBidirectionalRemoteSavePreservesRemoteFrameQuickThirdPartyAndSuppressesFocusChurn() throws {
        registerPane(10, host: remoteHost)
        registerPane(11, host: remoteHost)

        let remoteWS = Workspace(id: 3, name: remoteHost, host: remoteHost)
        manager.workspaces = [remoteWS]
        let live = manager.makeController(
            root: .leaf(remotePane(10)),
            focused: remotePane(10),
            zoomed: nil,
            title: nil,
            frame: nil
        )
        live.workspaceID = remoteWS.id

        let thirdPartyWS = WorkspaceLayout(
            id: 9,
            name: "other-host",
            lastActive: 1_700_000_001,
            tabs: [leafTab(99, host: "thirdparty")],
            selectedTab: 0,
            host: "thirdparty"
        )
        let initialRemote = Layout(
            windows: [
                WindowLayout(
                    frame: [12, 34, 1200, 800],
                    tabs: [
                        TabLayout(
                            title: "work",
                            root: .split(dir: .right, ratio: 0.5, first: .pane(localPane(10)), second: .pane(localPane(11))),
                            focused: 10,
                            zoomed: nil
                        ),
                    ],
                    selectedTab: 0,
                    fullscreen: true,
                    workspace: 7
                ),
            ],
            workspaces: [
                WorkspaceLayout(id: 7, name: "remote-ws", lastActive: 1_700_000_555, tabs: [], selectedTab: 0),
                thirdPartyWS,
            ],
            quick: leafTab(77, host: localHost)
        )
        manager.reconcileRemoteLayout(initialRemote, revision: 3, host: remoteHost)

        var saves: [(host: HostId, json: String, blocking: Bool)] = []
        manager.onRemoteLayoutSaveForTesting = { host, json, blocking in
            saves.append((host, json, blocking))
        }

        // Bumping local workspace lastActive (as controllerBecameKey does) must NOT trigger a remote save.
        remoteWS.lastActive = Date(timeIntervalSince1970: 1_800_000_000)
        manager.saveLayoutNow(force: false)
        XCTAssertTrue(saves.isEmpty, "focusing a remote window must not dirty remote layout JSON")

        // Now float pane 11 from this Mac and save.
        XCTAssertTrue(live.content.setFloating(remotePane(11), true))
        manager.saveLayoutNow(force: false)

        XCTAssertEqual(saves.count, 1)
        XCTAssertEqual(saves[0].host, remoteHost)
        let exported = try XCTUnwrap(Layout.from(json: saves[0].json))
        XCTAssertEqual(exported.windows.count, 1)
        XCTAssertEqual(exported.windows[0].frame, [12, 34, 1200, 800])
        XCTAssertTrue(exported.windows[0].fullscreen)
        XCTAssertEqual(exported.windows[0].workspace, 7)
        XCTAssertEqual(exported.windows[0].tabs.first?.root, .pane(localPane(10)))
        XCTAssertEqual(exported.windows[0].tabs.first?.floating?.map(\.pane), [localPane(11)])
        XCTAssertEqual(exported.quick, leafTab(77, host: localHost))
        XCTAssertEqual(exported.workspaces.first(where: { $0.id == 7 })?.lastActive, 1_700_000_555)
        XCTAssertEqual(exported.workspaces.first(where: { $0.id == 9 }), thirdPartyWS)

        // Second non-forced save without further changes is a no-op.
        manager.saveLayoutNow(force: false)
        XCTAssertEqual(saves.count, 1)
    }

    func testRemoteImportIgnoresThirdPartyPanesAndPreservesLocalHandoffID() throws {
        registerPane(20, host: remoteHost)
        registerPane(21, host: remoteHost)

        let remoteWS = Workspace(id: 1, name: remoteHost, host: remoteHost)
        manager.workspaces = [remoteWS]
        let live = manager.makeController(
            root: .leaf(remotePane(20)),
            focused: remotePane(20),
            zoomed: nil,
            title: nil,
            frame: nil
        )
        live.workspaceID = remoteWS.id
        live.selectedTab.handoffID = "handoff-local-123"

        // Remote layout contains a third-party remote workspace plus a remote-of-remote leaf.
        let incoming = Layout(
            windows: [
                WindowLayout(
                    frame: nil,
                    tabs: [
                        TabLayout(
                            title: nil,
                            root: .split(dir: .right, ratio: 0.5, first: .pane(localPane(20)), second: .pane(localPane(21))),
                            focused: 21,
                            zoomed: nil,
                            floating: [FloatingPane(pane: PaneKey("nested", 500), frame: [0.1, 0.1, 0.5, 0.5])]
                        ),
                    ],
                    selectedTab: 0,
                    fullscreen: false,
                    workspace: 1
                ),
            ],
            workspaces: [
                WorkspaceLayout(id: 1, name: "work", lastActive: 100, tabs: [], selectedTab: 0),
                WorkspaceLayout(id: 2, name: "nested-ws", lastActive: 100, tabs: [leafTab(501, host: "nested")], selectedTab: 0, host: "nested"),
            ],
            quick: nil
        )

        manager.reconcileRemoteLayout(incoming, revision: 4, host: remoteHost)

        // Nested remote panes/workspaces are excluded; buildbox panes synced; local handoffID preserved.
        XCTAssertEqual(live.content.paneIds, [remotePane(20), remotePane(21)])
        XCTAssertEqual(live.selectedTab.handoffID, "handoff-local-123")
        XCTAssertFalse(manager.workspaces.contains { $0.name == "nested-ws" })

        // Exported layout strips this Mac's local handoffID so it doesn't pollute the remote daemon.
        let exported = try XCTUnwrap(manager.buildRemoteLayout(for: remoteHost))
        XCTAssertNil(exported.windows.first?.tabs.first?.handoff)
    }

    func testRemoteVersionedSaveConflictReconcilesAndFailureRetries() throws {
        registerPane(30, host: remoteHost)
        registerPane(31, host: remoteHost)

        let remoteWS = Workspace(id: 1, name: remoteHost, host: remoteHost, remoteWorkspaceID: 2)
        manager.workspaces = [remoteWS]
        let live = manager.makeController(
            root: .leaf(remotePane(30)),
            focused: remotePane(30),
            zoomed: nil,
            title: nil,
            frame: nil
        )
        live.workspaceID = remoteWS.id

        let base = Layout(
            windows: [WindowLayout(frame: nil, tabs: [leafTab(30)], selectedTab: 0, fullscreen: false, workspace: 2)],
            workspaces: [WorkspaceLayout(id: 2, name: "main", lastActive: 10, tabs: [], selectedTab: 0)],
            quick: nil
        )
        manager.reconcileRemoteLayout(base, revision: 1, host: remoteHost)

        // Conflict response with authoritative rev 2 (floating pane 31) must reconcile immediately.
        let authoritative = Layout(
            windows: [
                WindowLayout(
                    frame: nil,
                    tabs: [
                        TabLayout(
                            title: nil,
                            root: .pane(localPane(30)),
                            focused: 31,
                            zoomed: nil,
                            floating: [FloatingPane(pane: localPane(31), frame: [0.2, 0.2, 0.5, 0.5])]
                        ),
                    ],
                    selectedTab: 0,
                    fullscreen: false,
                    workspace: 2
                ),
            ],
            workspaces: [WorkspaceLayout(id: 2, name: "main", lastActive: 10, tabs: [], selectedTab: 0)],
            quick: nil
        )
        let authJSON = try XCTUnwrap(authoritative.jsonString())

        manager.handleVersionedRemoteLayoutSaveResult(
            host: remoteHost,
            resp: ["LayoutUpdate": ["applied": false, "rev": NSNumber(value: 2), "json": authJSON]],
            expectedRev: 1,
            sentLayout: base
        )
        XCTAssertEqual(manager.remoteLayoutStates[remoteHost]?.revision, 2)
        XCTAssertEqual(live.content.floating.map(\.pane), [remotePane(31)])

        // Failed/timed-out save clears lastLayoutJSON and replays coalesced pendingSave.
        var saves: [String] = []
        manager.onRemoteLayoutSaveForTesting = { host, json, _ in
            if host == self.remoteHost { saves.append(json) }
        }
        manager.remoteLayoutStates[remoteHost]?.pendingSave = true
        manager.handleVersionedRemoteLayoutSaveResult(
            host: remoteHost,
            resp: nil,
            expectedRev: 2,
            sentLayout: authoritative
        )
        XCTAssertEqual(manager.remoteLayoutStates[remoteHost]?.pendingSave, false)
        XCTAssertEqual(saves.count, 1)
    }

    func testPendingCreatedRemotePaneSurvivesInterveningExternalLayoutChange() {
        registerPane(40, host: remoteHost)
        registerPane(41, host: remoteHost)

        let remoteWS = Workspace(id: 1, name: remoteHost, host: remoteHost, remoteWorkspaceID: 1)
        manager.workspaces = [remoteWS]
        let live = manager.makeController(
            root: .split(axis: .horizontal, ratio: 0.5, first: .leaf(remotePane(40)), second: .leaf(remotePane(41))),
            focused: remotePane(41),
            zoomed: nil,
            title: nil,
            frame: nil
        )
        live.workspaceID = remoteWS.id

        // Pane 41 was just created locally on this Mac and hasn't been confirmed in a remote save yet.
        manager.remoteLayoutStates[remoteHost] = RemoteLayoutSyncState(synced: true, revision: 1)
        manager.pendingCreatedRemotePanes[remoteHost] = [remotePane(41)]

        // Intervening external LayoutChanged (rev 2) arrives before Mac's save — only knows pane 40.
        let saveExpectation = expectation(description: "follow-up debounced save pushes preserved pending pane")
        var pushedJSON: String?
        manager.onRemoteLayoutSaveForTesting = { host, json, _ in
            if host == self.remoteHost && pushedJSON == nil {
                pushedJSON = json
                saveExpectation.fulfill()
            }
        }
        let intervening = Layout(
            windows: [WindowLayout(frame: nil, tabs: [leafTab(40, title: "renamed")], selectedTab: 0, fullscreen: false, workspace: 1)],
            workspaces: [WorkspaceLayout(id: 1, name: "main", lastActive: 10, tabs: [], selectedTab: 0)],
            quick: nil
        )
        manager.reconcileRemoteLayout(intervening, revision: 2, host: remoteHost)

        // Pane 41 must still be split next to 40, and lastLayoutJSON must be cleared for follow-up save.
        XCTAssertEqual(live.content.root.panes, [remotePane(40), remotePane(41)])
        XCTAssertEqual(live.selectedTab.titleOverride, "renamed")
        XCTAssertNil(manager.remoteLayoutStates[remoteHost]?.lastLayoutJSON)

        wait(for: [saveExpectation], timeout: 2.0)
        let saved = pushedJSON.flatMap { Layout.from(json: $0) }
        XCTAssertEqual(saved?.windows.first?.tabs.first?.panes, [localPane(40), localPane(41)])
        XCTAssertNil(manager.pendingCreatedRemotePanes[remoteHost], "confirmed save clears pending remote pane")
    }

    func testUnsyncedRemoteNeverPushesAndEmptyRemoteLayoutPreservesTabs() {
        registerPane(60, host: remoteHost)

        let remoteWS = Workspace(id: 1, name: remoteHost, host: remoteHost)
        manager.workspaces = [remoteWS]
        let live = manager.makeController(
            root: .leaf(remotePane(60)),
            focused: remotePane(60),
            zoomed: nil,
            title: nil,
            frame: nil
        )
        live.workspaceID = remoteWS.id

        var saves: [String] = []
        manager.onRemoteLayoutSaveForTesting = { host, json, _ in
            if host == self.remoteHost { saves.append(json) }
        }

        // Before initial sync, remote saves stay gated.
        manager.remoteLayoutStates[remoteHost] = RemoteLayoutSyncState(synced: false)
        manager.saveLayoutNow(force: true)
        XCTAssertTrue(saves.isEmpty, "must never push SetLayout before initial remote layout sync")

        // Headless daemon returns an empty layout: existing remote tab is kept and sync is now enabled.
        manager.reconcileRemoteLayout(Layout(windows: []), revision: 0, host: remoteHost)
        XCTAssertEqual(live.content.paneIds, [remotePane(60)])
        XCTAssertEqual(manager.remoteLayoutStates[remoteHost]?.synced, true)

        // Now saving pushes Mac's adopted tab to the headless remote daemon.
        manager.saveLayoutNow(force: false)
        XCTAssertEqual(saves.count, 1)
    }

    func testRemoteLayoutReconcileDoesNotEmitSyntheticDaemonFocus() {
        registerPane(70, host: remoteHost)
        registerPane(71, host: remoteHost)

        let remoteWS = Workspace(id: 1, name: remoteHost, host: remoteHost, remoteWorkspaceID: 1)
        manager.workspaces = [remoteWS]
        let live = manager.makeController(
            root: .leaf(remotePane(70)),
            focused: remotePane(70),
            zoomed: nil,
            title: nil,
            frame: nil
        )
        live.workspaceID = remoteWS.id

        var recordedFocus: [(PaneKey, Bool)] = []
        live.content.views[remotePane(70)]?.focusSenderForTesting = { pane, focused in
            recordedFocus.append((pane, focused))
        }

        let incoming = Layout(
            windows: [
                WindowLayout(
                    frame: nil,
                    tabs: [
                        TabLayout(
                            title: nil,
                            root: .pane(localPane(70)),
                            focused: 71,
                            zoomed: nil,
                            floating: [FloatingPane(pane: localPane(71), frame: [0.22, 0.18, 0.56, 0.6])]
                        ),
                    ],
                    selectedTab: 0,
                    fullscreen: false,
                    workspace: 1
                ),
            ],
            workspaces: [WorkspaceLayout(id: 1, name: "main", lastActive: 10, tabs: [], selectedTab: 0)],
            quick: nil
        )
        manager.reconcileRemoteLayout(incoming, revision: 1, host: remoteHost)

        XCTAssertEqual(live.content.floating.map(\.pane), [remotePane(71)])
        XCTAssertTrue(recordedFocus.isEmpty, "remote reconciliation must not emit synthetic daemon focus: \(recordedFocus)")
    }

    func testNativeTabModeReconcilesAddedAndFloatingRemoteTabs() {
        manager.config.sidebarTabs = false
        registerPane(80, host: remoteHost)
        registerPane(81, host: remoteHost)
        registerPane(82, host: remoteHost)

        let remoteWS = Workspace(id: 1, name: remoteHost, host: remoteHost, remoteWorkspaceID: 1)
        manager.workspaces = [remoteWS]
        let live = manager.makeController(
            root: .leaf(remotePane(80)),
            focused: remotePane(80),
            zoomed: nil,
            title: nil,
            frame: nil
        )
        live.workspaceID = remoteWS.id

        let incoming = Layout(
            windows: [
                WindowLayout(
                    frame: nil,
                    tabs: [
                        TabLayout(
                            title: nil,
                            root: .pane(localPane(80)),
                            focused: 81,
                            zoomed: nil,
                            floating: [FloatingPane(pane: localPane(81), frame: [0.2, 0.2, 0.5, 0.5])]
                        ),
                        leafTab(82),
                    ],
                    selectedTab: 0,
                    fullscreen: false,
                    workspace: 1
                ),
            ],
            workspaces: [WorkspaceLayout(id: 1, name: "main", lastActive: 10, tabs: [], selectedTab: 0)],
            quick: nil
        )
        manager.reconcileRemoteLayout(incoming, revision: 1, host: remoteHost)

        let controllers = manager.regularControllers.filter { $0.workspaceID == remoteWS.id }
        XCTAssertEqual(controllers.count, 2)
        XCTAssertEqual(live.content.root.panes, [remotePane(80)])
        XCTAssertEqual(live.content.floating.map(\.pane), [remotePane(81)])
        XCTAssertTrue(controllers.contains { $0.content.paneIds == [remotePane(82)] })
    }

    func testRemoteLayoutSyncSkipsDirectHosts() {
        Core.shared.setDirectHost(remoteHost, isDirect: true)
        defer { Core.shared.setDirectHost(remoteHost, isDirect: false) }

        registerPane(90, host: remoteHost)
        let directWS = Workspace(id: 1, name: remoteHost, host: remoteHost)
        manager.workspaces = [directWS]
        let live = manager.makeController(
            root: .leaf(remotePane(90)),
            focused: remotePane(90),
            zoomed: nil,
            title: nil,
            frame: nil
        )
        live.workspaceID = directWS.id

        var savedHosts: [HostId] = []
        manager.onRemoteLayoutSaveForTesting = { host, _, _ in
            savedHosts.append(host)
        }

        let incoming = Layout(
            windows: [WindowLayout(frame: nil, tabs: [leafTab(90)], selectedTab: 0, fullscreen: false, workspace: 5)],
            workspaces: [WorkspaceLayout(id: 5, name: "renamed-remotely", lastActive: 100, tabs: [], selectedTab: 0)],
            quick: nil
        )
        manager.reconcileRemoteLayout(incoming, revision: 1, host: remoteHost)
        XCTAssertNil(manager.remoteLayoutStates[remoteHost], "direct hosts must not initialize remoteLayoutStates")
        XCTAssertEqual(directWS.name, remoteHost, "reconcileRemoteLayout must skip direct hosts")

        manager.remoteLayoutStates[remoteHost] = RemoteLayoutSyncState(synced: true, revision: 1)
        manager.saveRemoteLayoutsNow(force: true)
        manager.saveRemoteLayout(for: remoteHost, force: true)
        manager.handleExternalRemoteLayoutChanged(host: remoteHost)
        manager.syncExternalRemoteLayout(host: remoteHost)
        XCTAssertTrue(savedHosts.isEmpty, "direct hosts must never push SetLayout")
    }
}
