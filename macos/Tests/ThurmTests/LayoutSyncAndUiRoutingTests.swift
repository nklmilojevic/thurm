import AppKit
import XCTest
@testable import Thurm

@MainActor
final class LayoutSyncAndUiRoutingTests: XCTestCase {
    private var manager: SessionManager { SessionManager.shared }

    private var savedSessionReady = false
    private var savedWorkspaces: [Workspace] = []
    private var savedPanes: [PaneKey: PaneInfo] = [:]
    private var savedTabHistory = TabHistory()
    private var savedLastLayoutJSON: String?
    private var savedLayoutRevision: UInt64 = 0
    private var savedLastReportedUiWindow: Bool?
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
        savedLastReportedUiWindow = manager.lastReportedUiWindow
        savedSidebarTabs = manager.config.sidebarTabs
        savedAutoBalance = manager.config.autoBalance

        manager.sessionReady = true
        manager.config.sidebarTabs = true
        manager.config.autoBalance = true
        manager.workspaces = []
        manager.panes = [:]
        manager.tabHistory = TabHistory()
        manager.onLayoutSaveForTesting = nil
        manager.onUiWindowReportedForTesting = nil
        manager.lastReportedUiWindow = nil
        manager.layoutSaveInFlight = false
        manager.pendingLayoutSave = false
        manager.layoutFetchInFlight = false
        manager.pendingExternalLayoutSync = false
        manager.isReconcilingExternalLayout = false
    }

    override func tearDown() async throws {
        manager.onLayoutSaveForTesting = nil
        manager.onUiWindowReportedForTesting = nil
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
        manager.lastReportedUiWindow = savedLastReportedUiWindow
        manager.config.sidebarTabs = savedSidebarTabs
        manager.config.autoBalance = savedAutoBalance
        manager.layoutSaveInFlight = false
        manager.pendingLayoutSave = false
        manager.layoutFetchInFlight = false
        manager.pendingExternalLayoutSync = false
        manager.isReconcilingExternalLayout = false
        Remotes.shared.pendingCloses = [:]
        try await super.tearDown()
    }

    private func pane(_ id: UInt64) -> PaneKey { PaneKey(localHost, id) }

    private func registerPane(_ id: UInt64) {
        let k = pane(id)
        manager.panes[k] = PaneInfo(json: ["id": id])!
    }

    private func leafTab(_ id: UInt64, title: String? = nil) -> TabLayout {
        TabLayout(title: title, root: .pane(pane(id)), focused: id, zoomed: nil)
    }

    func testHiddenWorkspaceUiSplitZoomEqualizeTitleFloatAndImmediateSaveFlush() {
        registerPane(1)
        registerPane(10)
        registerPane(11)
        registerPane(20)
        registerPane(21)

        // Start a controller on ws3 so switching away to ws1 warms ws3.cachedTabs.
        let ws1 = Workspace(id: 1, name: "Active")
        ws1.hiddenTabs = [leafTab(1)]
        let ws2 = Workspace(id: 2, name: "HiddenDisk")
        ws2.hiddenTabs = [leafTab(10)]
        let ws3 = Workspace(id: 3, name: "HiddenWarm")

        manager.workspaces = [ws1, ws2, ws3]

        let live = manager.makeController(
            root: .leaf(pane(20)),
            focused: pane(20),
            zoomed: nil,
            title: nil,
            frame: nil
        )
        live.workspaceID = ws3.id
        manager.switchWorkspace(in: live, to: ws1)
        XCTAssertEqual(ws3.cachedTabs?.first?.content.paneIds, [pane(20)])

        var saves: [(json: String, force: Bool, blocking: Bool)] = []
        manager.onLayoutSaveForTesting = { json, force, blocking in
            saves.append((json, force, blocking))
        }

        // Split inside hiddenTabs (workspace 2).
        manager.coreDidReceiveEvent(
            "Ui",
            payload: ["Split": [
                "pane": NSNumber(value: 11),
                "target": NSNumber(value: 10),
                "dir": "right",
            ]],
            host: localHost
        )
        XCTAssertEqual(live.content.paneIds, [pane(1)], "active window must not be hijacked")
        XCTAssertEqual(ws2.hiddenTabs.first?.panes, [pane(10), pane(11)])
        XCTAssertEqual(saves.count, 1, "Ui Split must flush saveLayoutNow synchronously")

        // Zoom, SetTabTitle, Float on hidden workspace 2.
        var prevCount = saves.count
        manager.coreDidReceiveEvent(
            "Ui",
            payload: ["Zoom": ["pane": NSNumber(value: 10), "zoom": true]],
            host: localHost
        )
        XCTAssertEqual(ws2.hiddenTabs.first?.zoomed, 10)
        XCTAssertEqual(saves.count, prevCount + 1)

        prevCount = saves.count
        manager.coreDidReceiveEvent(
            "Ui",
            payload: ["SetTabTitle": ["pane": NSNumber(value: 10), "title": "ops"]],
            host: localHost
        )
        XCTAssertEqual(ws2.hiddenTabs.first?.title, "ops")
        XCTAssertEqual(saves.count, prevCount + 1)

        prevCount = saves.count
        manager.coreDidReceiveEvent(
            "Ui",
            payload: ["Float": ["pane": NSNumber(value: 11), "on": true]],
            host: localHost
        )
        XCTAssertEqual(ws2.hiddenTabs.first?.floating?.map(\.pane), [pane(11)])
        XCTAssertEqual(saves.count, prevCount + 1)

        // Split inside warm cachedTabs (workspace 3).
        prevCount = saves.count
        manager.coreDidReceiveEvent(
            "Ui",
            payload: ["Split": [
                "pane": NSNumber(value: 21),
                "target": NSNumber(value: 20),
                "dir": "down",
            ]],
            host: localHost
        )
        XCTAssertEqual(ws3.cachedTabs?.first?.content.paneIds, [pane(20), pane(21)])
        XCTAssertEqual(ws3.hiddenTabs.first?.panes, [pane(20), pane(21)])
        XCTAssertEqual(saves.count, prevCount + 1)
    }

    func testExplicitTargetUiSplitMissingPaneDoesNotHijackUnrelatedLiveTab() {
        registerPane(1)
        registerPane(99)
        let ws1 = Workspace(id: 1, name: "Active")
        manager.workspaces = [ws1]
        let live = manager.makeController(
            root: .leaf(pane(1)),
            focused: pane(1),
            zoomed: nil,
            title: nil,
            frame: nil
        )
        live.workspaceID = ws1.id

        manager.coreDidReceiveEvent(
            "Ui",
            payload: ["Split": [
                "pane": NSNumber(value: 99),
                "target": NSNumber(value: 999),
                "dir": "right",
            ]],
            host: localHost
        )
        // Must open in its own tab rather than splitting the unrelated pane(1).
        XCTAssertEqual(live.tabs.first?.content.paneIds, [pane(1)])
        XCTAssertEqual(live.tabs.count, 2)
        XCTAssertEqual(live.tabs.last?.content.paneIds, [pane(99)])
    }

    func testSyncUiWindowStateTracksRegularWindows() {
        var reported: [Bool] = []
        manager.onUiWindowReportedForTesting = { reported.append($0) }

        manager.syncUiWindowState(force: true)
        XCTAssertEqual(reported, [false])
        XCTAssertEqual(manager.lastReportedUiWindow, false)

        let c = manager.makeController(
            root: .leaf(pane(1)),
            focused: pane(1),
            zoomed: nil,
            title: nil,
            frame: nil
        )
        XCTAssertEqual(reported, [false, true])
        XCTAssertEqual(manager.lastReportedUiWindow, true)

        c.closingWithoutConfirmation = true
        c.window?.close()
        XCTAssertEqual(reported, [false, true, false])
        XCTAssertEqual(manager.lastReportedUiWindow, false)
    }

    func testReconcileExternalLayoutUpdatesLiveAndHiddenWithoutSaveEcho() {
        registerPane(1)
        registerPane(2)
        registerPane(20)
        registerPane(21)

        let ws1 = Workspace(id: 1, name: "Main")
        let ws2 = Workspace(id: 2, name: "Secondary")
        ws2.hiddenTabs = [leafTab(20)]
        manager.workspaces = [ws1, ws2]

        let live = manager.makeController(
            root: .leaf(pane(1)),
            focused: pane(1),
            zoomed: nil,
            title: nil,
            frame: nil
        )
        live.workspaceID = 1

        var saveCalls = 0
        manager.onLayoutSaveForTesting = { _, _, _ in saveCalls += 1 }

        let incoming = Layout(
            windows: [
                WindowLayout(
                    frame: nil,
                    tabs: [
                        TabLayout(
                            title: "synced",
                            root: .split(dir: .right, ratio: 0.65, first: .pane(pane(1)), second: .pane(pane(2))),
                            focused: 2,
                            zoomed: nil
                        ),
                    ],
                    selectedTab: 0,
                    fullscreen: false,
                    workspace: 1
                ),
            ],
            workspaces: [
                WorkspaceLayout(
                    id: 2,
                    name: "Secondary",
                    lastActive: 0,
                    tabs: [
                        TabLayout(
                            title: nil,
                            root: .split(dir: .down, ratio: 0.5, first: .pane(pane(20)), second: .pane(pane(21))),
                            focused: 21,
                            zoomed: nil
                        ),
                    ],
                    selectedTab: 0
                ),
            ],
            quick: nil
        )
        manager.reconcileExternalLayout(incoming, revision: 7)

        XCTAssertEqual(manager.layoutRevision, 7)
        XCTAssertEqual(live.content.paneIds, [pane(1), pane(2)])
        XCTAssertEqual(live.content.focusedPane, pane(2))
        XCTAssertEqual(live.titleOverride, "synced")
        XCTAssertEqual(ws2.hiddenTabs.first?.panes, [pane(20), pane(21)])
        XCTAssertEqual(saveCalls, 0, "external reconciliation must not echo SetLayout back")
    }

    func testReconcileExternalLayoutWhenWindowlessKeepsNoOpenWindows() {
        registerPane(1)
        registerPane(2)
        XCTAssertTrue(manager.regularControllers.isEmpty)

        let incoming = Layout(
            windows: [],
            workspaces: [
                WorkspaceLayout(
                    id: 1,
                    name: "Main",
                    lastActive: 0,
                    tabs: [
                        TabLayout(
                            title: nil,
                            root: .split(dir: .right, ratio: 0.5, first: .pane(pane(1)), second: .pane(pane(2))),
                            focused: 1,
                            zoomed: nil
                        ),
                    ],
                    selectedTab: 0
                ),
            ],
            quick: nil
        )
        manager.reconcileExternalLayout(incoming, revision: 9)

        XCTAssertEqual(manager.layoutRevision, 9)
        XCTAssertTrue(manager.regularControllers.isEmpty)
        XCTAssertEqual(manager.workspaces.first?.hiddenTabs.first?.panes, [pane(1), pane(2)])
    }

    func testReconcileExternalLayoutWhenWindowlessCreatesAndRetainsSpecifiedWorkspaceID() {
        registerPane(1)
        XCTAssertTrue(manager.regularControllers.isEmpty)
        XCTAssertTrue(manager.workspaces.isEmpty)

        let incoming = Layout(
            windows: [
                WindowLayout(
                    frame: nil,
                    tabs: [leafTab(1)],
                    selectedTab: 0,
                    fullscreen: false,
                    workspace: 10
                ),
            ],
            workspaces: [],
            quick: nil
        )
        manager.reconcileExternalLayout(incoming, revision: 10)

        XCTAssertTrue(manager.regularControllers.isEmpty)
        XCTAssertEqual(manager.workspaces.map(\.id), [10])
        XCTAssertEqual(manager.workspace(10)?.hiddenTabs.first?.panes, [pane(1)])
        XCTAssertEqual(manager.makeWorkspace().id, 11)
    }

    func testReconcileExternalLayoutWhenWindowlessPreservesExistingWorkspaceAndCreatesNewWorkspaceSeparately() {
        registerPane(1)
        registerPane(2)
        let ws1 = Workspace(id: 1, name: "Existing")
        ws1.hiddenTabs = [leafTab(1)]
        manager.workspaces = [ws1]
        XCTAssertTrue(manager.regularControllers.isEmpty)

        let incoming = Layout(
            windows: [
                WindowLayout(
                    frame: nil,
                    tabs: [leafTab(2)],
                    selectedTab: 0,
                    fullscreen: false,
                    workspace: 20
                ),
            ],
            workspaces: [
                WorkspaceLayout(
                    id: 1,
                    name: "Existing",
                    lastActive: 0,
                    tabs: [leafTab(1)],
                    selectedTab: 0
                ),
            ],
            quick: nil
        )
        manager.reconcileExternalLayout(incoming, revision: 11)

        XCTAssertEqual(Set(manager.workspaces.map(\.id)), [1, 20])
        XCTAssertEqual(manager.workspace(1)?.hiddenTabs.first?.panes, [pane(1)])
        XCTAssertEqual(manager.workspace(20)?.hiddenTabs.first?.panes, [pane(2)])
    }

    func testReconcileExternalLayoutWhenWindowlessRetainsZeroWorkspaceWindowAcrossCleanup() {
        registerPane(1)
        registerPane(2)
        XCTAssertTrue(manager.regularControllers.isEmpty)
        XCTAssertTrue(manager.workspaces.isEmpty)

        // Probe 3: workspace == 0 with empty incoming.workspaces creates and retains a workspace.
        let incoming = Layout(
            windows: [
                WindowLayout(
                    frame: nil,
                    tabs: [leafTab(1)],
                    selectedTab: 0,
                    fullscreen: false,
                    workspace: 0
                ),
            ],
            workspaces: [],
            quick: nil
        )
        manager.reconcileExternalLayout(incoming, revision: 12)

        XCTAssertEqual(manager.workspaces.count, 1)
        XCTAssertNotEqual(manager.workspaces.first?.id, 0)
        XCTAssertEqual(manager.workspaces.first?.hiddenTabs.first?.panes, [pane(1)])

        // Also ensure workspace == 0 does not clobber a workspace listed in incoming.workspaces.
        let mixed = Layout(
            windows: [
                WindowLayout(
                    frame: nil,
                    tabs: [leafTab(2)],
                    selectedTab: 0,
                    fullscreen: false,
                    workspace: 0
                ),
            ],
            workspaces: [
                WorkspaceLayout(
                    id: 1,
                    name: "Existing",
                    lastActive: 0,
                    tabs: [leafTab(1)],
                    selectedTab: 0
                ),
            ],
            quick: nil
        )
        manager.reconcileExternalLayout(mixed, revision: 13)

        XCTAssertEqual(manager.workspaces.count, 2)
        XCTAssertEqual(manager.workspace(1)?.hiddenTabs.first?.panes, [pane(1)])
        let extra = manager.workspaces.first { $0.id != 1 }
        XCTAssertEqual(extra?.hiddenTabs.first?.panes, [pane(2)])
    }

    func testFailedVersionedLayoutSaveClearsCacheAndRetriesPendingSave() {
        registerPane(1)
        let ws1 = Workspace(id: 1, name: "Main")
        ws1.hiddenTabs = [leafTab(1)]
        manager.workspaces = [ws1]

        // Simulate a failed/timed-out SetLayoutIfMatch (resp == nil) when no pending save exists:
        // lastLayoutJSON must be cleared so subsequent non-forced saves do not skip sending.
        manager.lastLayoutJSON = manager.buildLayout().jsonString()
        XCTAssertNotNil(manager.lastLayoutJSON)
        manager.pendingLayoutSave = false

        var saves: [(json: String, force: Bool, blocking: Bool)] = []
        manager.onLayoutSaveForTesting = { json, force, blocking in
            saves.append((json, force, blocking))
        }

        manager.handleVersionedLayoutSaveResult(resp: nil, expectedRev: 1)
        XCTAssertNil(manager.lastLayoutJSON, "failed versioned save must clear lastLayoutJSON")
        XCTAssertTrue(saves.isEmpty, "without pendingLayoutSave, no immediate retry is needed")

        // Next non-forced save now sees lastLayoutJSON == nil and sends the layout.
        manager.saveLayoutNow(force: false)
        XCTAssertEqual(saves.count, 1)
        XCTAssertEqual(saves.last?.force, false)

        // When pendingLayoutSave was coalesced while in-flight, a failed/timed-out reply
        // clears lastLayoutJSON and replays saveLayoutNow(force: true) immediately.
        saves.removeAll()
        manager.lastLayoutJSON = manager.buildLayout().jsonString()
        manager.pendingLayoutSave = true

        manager.handleVersionedLayoutSaveResult(resp: ["Error": "timeout"], expectedRev: 2)
        XCTAssertFalse(manager.pendingLayoutSave)
        XCTAssertEqual(saves.count, 1)
        XCTAssertEqual(saves.last?.force, true)
    }
}
