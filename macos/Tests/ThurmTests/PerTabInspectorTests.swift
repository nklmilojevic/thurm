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

    func testBackgroundTabTodoInspectorCommandDoesNotOpenSelectedTab() throws {
        try requireMetal()

        let tab1 = makeTab(paneID: 9751)
        let tab2 = makeTab(paneID: 9752)
        let wc = SessionManager.shared.makeController(
            tabs: [tab1, tab2],
            selectedIndex: 0,
            frame: NSRect(x: 0, y: 0, width: 1100, height: 680)
        )
        defer { teardown(wc) }
        wc.window?.makeKeyAndOrderFront(nil)

        XCTAssertFalse(wc.isInspectorOpen)

        wc.setTodoInspector(open: true, list: .named("bg"), host: localHost, for: tab2)
        XCTAssertTrue(wc.selectedTab === tab1)
        XCTAssertFalse(wc.isInspectorOpen)
        XCTAssertEqual(wc.tabSplit?.isInspectorOpen, false)
        XCTAssertNil(wc.inspectorController.todoState.pinnedList)

        wc.selectTab(tab2, focus: false)
        XCTAssertTrue(wc.isInspectorOpen)
        XCTAssertTrue(wc.isTodoInspectorOpen)
        XCTAssertEqual(wc.tabSplit?.isInspectorOpen, true)
        XCTAssertEqual(wc.inspectorController.todoState.pinnedList?.key, .named("bg"))
    }

    func testTabStyleRoundTripPreservesSelectedTabInspectorState() throws {
        try requireMetal()

        let tab1 = makeTab(paneID: 9761)
        let wc = SessionManager.shared.makeController(
            tabs: [tab1],
            selectedIndex: 0,
            frame: NSRect(x: 0, y: 0, width: 1100, height: 680)
        )
        defer { teardown(wc) }
        wc.window?.makeKeyAndOrderFront(nil)

        wc.toggleTodoInspector(nil)
        XCTAssertTrue(wc.isInspectorOpen)
        XCTAssertEqual(wc.tabSplit?.isInspectorOpen, true)

        SessionManager.shared.config.sidebarTabs = false
        wc.applyTabStyle()
        XCTAssertNil(wc.tabSplit)
        XCTAssertTrue(wc.isInspectorOpen)
        XCTAssertTrue(wc.inspectorController.state.isVisible)

        SessionManager.shared.config.sidebarTabs = true
        wc.applyTabStyle()
        XCTAssertNotNil(wc.tabSplit)
        XCTAssertTrue(wc.isInspectorOpen)
        XCTAssertEqual(wc.tabSplit?.isInspectorOpen, true)
        XCTAssertTrue(wc.inspectorController.state.isVisible)

        // Drain pending AppKit split animation completions so detached split wrappers cannot crash later.
        RunLoop.main.run(until: Date().addingTimeInterval(0.35))
        XCTAssertTrue(wc.isInspectorOpen)
        XCTAssertEqual(wc.tabSplit?.isInspectorOpen, true)
    }
}
