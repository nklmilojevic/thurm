import AppKit
import Metal
import XCTest
@testable import Thurm

@MainActor
final class PerTabInspectorTests: XCTestCase {
    private var savedSidebarTabs = true

    override func setUp() async throws {
        try await super.setUp()
        savedSidebarTabs = SessionManager.shared.config.sidebarTabs
        SessionManager.shared.config.sidebarTabs = true
    }

    override func tearDown() async throws {
        SessionManager.shared.config.sidebarTabs = savedSidebarTabs
        try await super.tearDown()
    }

    private func requireMetal() throws {
        try XCTSkipIf(MTLCreateSystemDefaultDevice() == nil, "no Metal device")
        _ = try XCTUnwrap(MetalContext.shared, "Metal pipeline initialization failed")
        _ = NSApplication.shared
    }

    private func makeTab(paneID: UInt64) -> TabItem {
        let key = PaneKey.local(paneID)
        return TabItem(root: .leaf(key), focused: key, zoomed: nil)
    }

    private func teardown(_ wc: TerminalWindowController) {
        wc.keySequenceController.teardown()
        for tab in wc.tabs {
            tab.content.detachAll()
        }
        wc.close()
    }

    func testTaskSidebarOpenStateIsPerTabAndNewTabsStartClosed() throws {
        try requireMetal()

        let tab1 = makeTab(paneID: 9701)
        let tab2 = makeTab(paneID: 9702)
        let wc = SessionManager.shared.makeController(
            tabs: [tab1, tab2],
            selectedIndex: 0,
            frame: NSRect(x: 0, y: 0, width: 1100, height: 680)
        )
        defer { teardown(wc) }
        wc.window?.makeKeyAndOrderFront(nil)

        XCTAssertTrue(wc.usesSingleWindowTabs)
        XCTAssertFalse(wc.isInspectorOpen)
        XCTAssertFalse(wc.inspectorController.state.isVisible)

        wc.toggleTodoInspector(nil)
        XCTAssertTrue(wc.isInspectorOpen)
        XCTAssertTrue(wc.isTodoInspectorOpen)
        XCTAssertEqual(wc.tabSplit?.isInspectorOpen, true)
        XCTAssertTrue(wc.inspectorController.state.isVisible)

        wc.selectTab(tab2, focus: false)
        XCTAssertFalse(wc.isInspectorOpen, "Switching to another tab must not inherit the previous tab's open Task sidebar")
        XCTAssertEqual(wc.tabSplit?.isInspectorOpen, false)
        XCTAssertFalse(wc.inspectorController.state.isVisible)

        wc.selectTab(tab1, focus: false)
        XCTAssertTrue(wc.isInspectorOpen, "Switching back to tab 1 must restore its open Task sidebar")
        XCTAssertTrue(wc.isTodoInspectorOpen)
        XCTAssertEqual(wc.tabSplit?.isInspectorOpen, true)
        XCTAssertTrue(wc.inspectorController.state.isVisible)

        let tab3 = makeTab(paneID: 9703)
        wc.insertTab(tab3, select: true)
        XCTAssertFalse(wc.isInspectorOpen, "A new tab must start with the Task sidebar closed")
        XCTAssertEqual(wc.tabSplit?.isInspectorOpen, false)
        XCTAssertFalse(wc.inspectorController.state.isVisible)
    }

    func testTabsPreserveIndependentInspectorModesAndClosingSelectedTabSyncsNeighbor() throws {
        try requireMetal()

        let tab1 = makeTab(paneID: 9711)
        let tab2 = makeTab(paneID: 9712)
        let tab3 = makeTab(paneID: 9713)
        let wc = SessionManager.shared.makeController(
            tabs: [tab1, tab2, tab3],
            selectedIndex: 0,
            frame: NSRect(x: 0, y: 0, width: 1100, height: 680)
        )
        defer { teardown(wc) }
        wc.window?.makeKeyAndOrderFront(nil)

        wc.setTodoInspector(open: true, list: .named("sprint"), host: localHost)
        XCTAssertTrue(wc.isInspectorOpen)
        XCTAssertEqual(wc.inspectorMode, .tasks)
        XCTAssertEqual(wc.inspectorController.todoState.pinnedList?.key, .named("sprint"))

        wc.selectTab(tab2, focus: false)
        XCTAssertFalse(wc.isInspectorOpen)
        wc.toggleDiffInspector(nil)
        XCTAssertTrue(wc.isInspectorOpen)
        XCTAssertEqual(wc.inspectorMode, .diff)
        XCTAssertNil(wc.inspectorController.todoState.pinnedList)
        XCTAssertTrue(wc.inspectorController.diffState.isActive)

        wc.selectTab(tab3, focus: false)
        XCTAssertFalse(wc.isInspectorOpen)
        XCTAssertFalse(wc.inspectorController.diffState.isActive)

        wc.selectTab(tab1, focus: false)
        XCTAssertTrue(wc.isInspectorOpen)
        XCTAssertEqual(wc.inspectorMode, .tasks)
        XCTAssertEqual(wc.inspectorController.todoState.pinnedList?.key, .named("sprint"))
        XCTAssertFalse(wc.inspectorController.diffState.isActive)

        _ = wc.removeTab(tab1, detach: true, notifySelection: false)
        XCTAssertTrue(wc.selectedTab === tab2)
        XCTAssertTrue(wc.isInspectorOpen)
        XCTAssertEqual(wc.inspectorMode, .diff)
        XCTAssertTrue(wc.inspectorController.diffState.isActive)

        _ = wc.removeTab(tab2, detach: true, notifySelection: false)
        XCTAssertTrue(wc.selectedTab === tab3)
        XCTAssertFalse(wc.isInspectorOpen)
        XCTAssertEqual(wc.tabSplit?.isInspectorOpen, false)
        XCTAssertFalse(wc.inspectorController.state.isVisible)
        XCTAssertFalse(wc.inspectorController.diffState.isActive)
    }

    func testReplaceTabsAndMenuValidationReflectSelectedTabInspectorState() throws {
        try requireMetal()

        let wsATab = makeTab(paneID: 9721)
        let wsBTab = makeTab(paneID: 9722)
        let wc = SessionManager.shared.makeController(
            tabs: [wsATab],
            selectedIndex: 0,
            frame: NSRect(x: 0, y: 0, width: 1100, height: 680)
        )
        defer {
            wsATab.content.detachAll()
            wsBTab.content.detachAll()
            teardown(wc)
        }
        wc.window?.makeKeyAndOrderFront(nil)

        let main = MainMenu.build()
        let todoItem = try XCTUnwrap(MainMenu.item(forAction: "toggle_todo_inspector", in: main))
        let delegate = AppDelegate()

        wc.toggleTodoInspector(nil)
        XCTAssertTrue(wc.isInspectorOpen)
        XCTAssertTrue(delegate.validateMenuItem(todoItem))
        XCTAssertEqual(todoItem.title, "Hide Todo Inspector")

        let (parked, _) = wc.replaceTabs([wsBTab], selectedIndex: 0, workspaceID: 99)
        XCTAssertFalse(wc.isInspectorOpen)
        XCTAssertEqual(wc.tabSplit?.isInspectorOpen, false)
        XCTAssertTrue(delegate.validateMenuItem(todoItem))
        XCTAssertEqual(todoItem.title, "Show Todo Inspector")

        _ = wc.replaceTabs(parked, selectedIndex: 0, workspaceID: 0)
        XCTAssertTrue(wc.isInspectorOpen)
        XCTAssertTrue(wc.isTodoInspectorOpen)
        XCTAssertEqual(wc.tabSplit?.isInspectorOpen, true)
        XCTAssertTrue(delegate.validateMenuItem(todoItem))
        XCTAssertEqual(todoItem.title, "Hide Todo Inspector")
    }

    func testDividerCollapseAndModeSwitchUpdateOnlySelectedTab() throws {
        try requireMetal()

        let tab1 = makeTab(paneID: 9731)
        let tab2 = makeTab(paneID: 9732)
        let wc = SessionManager.shared.makeController(
            tabs: [tab1, tab2],
            selectedIndex: 0,
            frame: NSRect(x: 0, y: 0, width: 1100, height: 680)
        )
        defer { teardown(wc) }
        wc.window?.makeKeyAndOrderFront(nil)

        wc.toggleTodoInspector(nil)
        wc.inspectorController.mode = .diff
        XCTAssertEqual(wc.inspectorMode, .diff)

        wc.selectTab(tab2, focus: false)
        XCTAssertFalse(wc.isInspectorOpen)
        XCTAssertEqual(wc.inspectorMode, .tasks)

        wc.selectTab(tab1, focus: false)
        XCTAssertTrue(wc.isInspectorOpen)
        XCTAssertEqual(wc.inspectorMode, .diff)

        let split = try XCTUnwrap(wc.tabSplit)
        split.setInspectorOpen(true, animated: false)
        let inspectorItem = try XCTUnwrap(split.splitViewItems.last)
        inspectorItem.isCollapsed = true
        XCTAssertFalse(wc.isInspectorOpen)

        wc.selectTab(tab2, focus: false)
        wc.selectTab(tab1, focus: false)
        XCTAssertFalse(wc.isInspectorOpen, "Divider-collapsed inspector must stay closed after switching tabs")
    }

    func testTearOffPreservesTabInspectorStateWithoutOpeningSourceWindow() throws {
        try requireMetal()

        let tab1 = makeTab(paneID: 9741)
        let tab2 = makeTab(paneID: 9742)
        let wc = SessionManager.shared.makeController(
            tabs: [tab1, tab2],
            selectedIndex: 0,
            frame: NSRect(x: 0, y: 0, width: 1100, height: 680)
        )
        var tornOff: TerminalWindowController?
        defer {
            if let tornOff { teardown(tornOff) }
            teardown(wc)
        }
        wc.window?.makeKeyAndOrderFront(nil)

        wc.toggleTodoInspector(nil)
        XCTAssertTrue(wc.isInspectorOpen)

        tornOff = SessionManager.shared.tearOffTabToNewWindow(tab1)
        let newWC = try XCTUnwrap(tornOff)
        XCTAssertTrue(newWC.isInspectorOpen, "Torn-off tab must keep its open Task sidebar in the new window")
        XCTAssertTrue(newWC.isTodoInspectorOpen)
        XCTAssertEqual(newWC.tabSplit?.isInspectorOpen, true)

        XCTAssertTrue(wc.selectedTab === tab2)
        XCTAssertFalse(wc.isInspectorOpen, "Remaining tab in source window must stay closed after tearing off open tab")
        XCTAssertEqual(wc.tabSplit?.isInspectorOpen, false)
    }

    func testBackgroundTabTodoInspectorCommandRoutesThroughSessionEventRouter() throws {
        try requireMetal()

        let sm = SessionManager.shared
        let savedWorkspaces = sm.workspaces
        let savedHiddenInspector = sm.hiddenTabInspectorByPane
        let tab1 = makeTab(paneID: 9751)
        let tab2 = makeTab(paneID: 9752)
        let cachedTab = makeTab(paneID: 9753)
        let hiddenPane = PaneKey.local(9754)
        let hiddenLayout = TabLayout(title: nil, root: .pane(hiddenPane), focused: hiddenPane.id, zoomed: nil)
        let wc = sm.makeController(
            tabs: [tab1, tab2],
            selectedIndex: 0,
            frame: NSRect(x: 0, y: 0, width: 1100, height: 680)
        )
        let parkedWS = Workspace(id: 97_500, name: "Parked", host: localHost)
        parkedWS.parkTabs([cachedTab], selected: 0)
        let hiddenWS = Workspace(id: 97_501, name: "Hidden", hiddenTabs: [hiddenLayout], hiddenSelectedTab: 0, host: localHost)
        sm.workspaces.append(contentsOf: [parkedWS, hiddenWS])
        defer {
            cachedTab.content.detachAll()
            sm.workspaces = savedWorkspaces
            sm.hiddenTabInspectorByPane = savedHiddenInspector
            teardown(wc)
        }
        wc.window?.makeKeyAndOrderFront(nil)

        XCTAssertFalse(wc.isInspectorOpen)

        sm.coreDidReceiveEvent(
            "Ui",
            payload: ["TodoInspector": ["pane": UInt64(9752), "list": ["named": "bg"], "open": true]],
            host: localHost
        )
        XCTAssertTrue(wc.selectedTab === tab1)
        XCTAssertFalse(wc.isInspectorOpen)
        XCTAssertEqual(wc.tabSplit?.isInspectorOpen, false)
        XCTAssertNil(wc.inspectorController.todoState.pinnedList)

        sm.coreDidReceiveEvent(
            "Ui",
            payload: ["TodoInspector": ["pane": UInt64(9753), "list": ["named": "cached"], "open": true]],
            host: localHost
        )
        XCTAssertFalse(wc.isInspectorOpen)
        XCTAssertTrue(cachedTab.inspector.isOpen)
        XCTAssertEqual(cachedTab.inspector.mode, .tasks)
        XCTAssertEqual(cachedTab.inspector.pinnedList, PinnedTodoList(host: localHost, key: .named("cached")))

        sm.coreDidReceiveEvent(
            "Ui",
            payload: ["TodoInspector": ["pane": hiddenPane.id, "list": ["named": "hidden"], "open": true]],
            host: localHost
        )
        XCTAssertFalse(wc.isInspectorOpen)
        let restoredHiddenTab = TabItem(layout: hiddenLayout)
        defer { restoredHiddenTab.content.detachAll() }
        XCTAssertTrue(restoredHiddenTab.inspector.isOpen)
        XCTAssertEqual(restoredHiddenTab.inspector.mode, .tasks)
        XCTAssertEqual(restoredHiddenTab.inspector.pinnedList, PinnedTodoList(host: localHost, key: .named("hidden")))

        sm.coreDidReceiveEvent(
            "Ui",
            payload: ["TodoInspector": ["pane": UInt64(999_999), "list": ["named": "stale"], "open": true]],
            host: localHost
        )
        XCTAssertFalse(wc.isInspectorOpen)
        XCTAssertNil(wc.inspectorController.todoState.pinnedList)

        wc.selectTab(tab2, focus: false)
        XCTAssertTrue(wc.isInspectorOpen)
        XCTAssertTrue(wc.isTodoInspectorOpen)
        XCTAssertEqual(wc.tabSplit?.isInspectorOpen, true)
        XCTAssertEqual(wc.inspectorController.todoState.pinnedList?.key, .named("bg"))

        // Moving one pane out of a hidden two-pane tab with an open pinned inspector keeps
        // the pending inspector state on the original tab and leaves the new tab closed.
        let hiddenP1 = PaneKey.local(9755)
        let hiddenP2 = PaneKey.local(9756)
        let splitHiddenLayout = TabLayout(
            title: nil,
            root: .split(dir: .right, ratio: 0.5, first: .pane(hiddenP1), second: .pane(hiddenP2)),
            focused: hiddenP1.id,
            zoomed: nil
        )
        let splitHiddenWS = Workspace(
            id: 97_502,
            name: "HiddenSplit",
            hiddenTabs: [splitHiddenLayout],
            hiddenSelectedTab: 0,
            host: localHost
        )
        sm.workspaces.append(splitHiddenWS)

        sm.coreDidReceiveEvent(
            "Ui",
            payload: ["TodoInspector": ["pane": hiddenP1.id, "list": ["named": "split-hidden"], "open": true]],
            host: localHost
        )
        sm.coreDidReceiveEvent(
            "Ui",
            payload: ["MoveToNewTab": ["pane": hiddenP2.id, "background": true]],
            host: localHost
        )
        XCTAssertEqual(splitHiddenWS.hiddenTabs.count, 2)
        let remainingTab = TabItem(layout: splitHiddenWS.hiddenTabs[0])
        let movedTab = TabItem(layout: splitHiddenWS.hiddenTabs[1])
        defer {
            remainingTab.content.detachAll()
            movedTab.content.detachAll()
        }
        XCTAssertTrue(remainingTab.inspector.isOpen)
        XCTAssertEqual(remainingTab.inspector.mode, .tasks)
        XCTAssertEqual(remainingTab.inspector.pinnedList, PinnedTodoList(host: localHost, key: .named("split-hidden")))
        XCTAssertFalse(movedTab.inspector.isOpen)
        XCTAssertNil(movedTab.inspector.pinnedList)
    }

    func testTabStyleRoundTripPreservesSelectedTabInspectorStateAndUnsentDiffReview() throws {
        try requireMetal()

        let tab1 = makeTab(paneID: 9761)
        let wc = SessionManager.shared.makeController(
            tabs: [tab1],
            selectedIndex: 0,
            frame: NSRect(x: 0, y: 0, width: 1100, height: 680)
        )
        defer { teardown(wc) }
        wc.window?.makeKeyAndOrderFront(nil)

        wc.toggleDiffInspector(nil)
        XCTAssertTrue(wc.isInspectorOpen)
        XCTAssertEqual(wc.inspectorMode, .diff)
        XCTAssertEqual(wc.tabSplit?.isInspectorOpen, true)

        let reviewFile = GitDiffFile(path: "Sources/A.swift", status: .modified)
        wc.inspectorController.diffState.scope = .staged
        wc.inspectorController.diffState.reviewCoordinator.beginFileReview(
            file: reviewFile,
            diffState: wc.inspectorController.diffState
        )
        wc.inspectorController.diffState.reviewCoordinator.commentDraft = "Keep this unsent review"

        SessionManager.shared.config.sidebarTabs = false
        wc.applyTabStyle()
        XCTAssertNil(wc.tabSplit)
        XCTAssertTrue(wc.isInspectorOpen)
        XCTAssertEqual(wc.inspectorMode, .diff)
        XCTAssertTrue(wc.inspectorController.state.isVisible)
        XCTAssertEqual(wc.inspectorController.diffState.scope, .staged)
        XCTAssertEqual(wc.inspectorController.diffState.reviewCoordinator.activeTarget, .file(path: "Sources/A.swift"))
        XCTAssertEqual(wc.inspectorController.diffState.reviewCoordinator.commentDraft, "Keep this unsent review")

        SessionManager.shared.config.sidebarTabs = true
        wc.applyTabStyle()
        XCTAssertNotNil(wc.tabSplit)
        XCTAssertTrue(wc.isInspectorOpen)
        XCTAssertEqual(wc.tabSplit?.isInspectorOpen, true)
        XCTAssertTrue(wc.inspectorController.state.isVisible)
        XCTAssertEqual(wc.inspectorController.diffState.scope, .staged)
        XCTAssertEqual(wc.inspectorController.diffState.reviewCoordinator.activeTarget, .file(path: "Sources/A.swift"))
        XCTAssertEqual(wc.inspectorController.diffState.reviewCoordinator.commentDraft, "Keep this unsent review")

        // Verify lazy controller recreation also preserves an unsent draft and scope when closed during style switch.
        wc.setInspector(open: false, mode: nil, animated: false)
        SessionManager.shared.config.sidebarTabs = false
        wc.applyTabStyle()
        XCTAssertFalse(wc.isInspectorOpen)
        wc.toggleDiffInspector(nil)
        XCTAssertEqual(wc.inspectorController.diffState.scope, .staged)
        XCTAssertEqual(wc.inspectorController.diffState.reviewCoordinator.activeTarget, .file(path: "Sources/A.swift"))
        XCTAssertEqual(wc.inspectorController.diffState.reviewCoordinator.commentDraft, "Keep this unsent review")

        SessionManager.shared.config.sidebarTabs = true
        wc.applyTabStyle()
        // Drain pending AppKit split animation completions so detached split wrappers cannot crash later.
        RunLoop.main.run(until: Date().addingTimeInterval(0.35))
        XCTAssertTrue(wc.isInspectorOpen)
        XCTAssertEqual(wc.tabSplit?.isInspectorOpen, true)
    }
}
