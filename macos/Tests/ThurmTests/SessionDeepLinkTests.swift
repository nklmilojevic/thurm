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

    override func setUp() async throws {
        try await super.setUp()
        _ = NSApplication.shared
        savedWorkspaces = manager.workspaces
        savedPanes = manager.panes
        savedConfig = manager.config
        savedIsHostConnectedForTesting = manager.isHostConnectedForTesting
        manager.config = AppConfig()
        manager.config.sidebarTabs = true
        manager.workspaces = []
        manager.panes = [:]
        manager.isHostConnectedForTesting = { $0 == localHost }
    }

    override func tearDown() async throws {
        NSObject.cancelPreviousPerformRequests(withTarget: manager)
        for c in manager.liveControllers {
            c.closingWithoutConfirmation = true
            c.window?.close()
        }
        manager.config = savedConfig
        manager.workspaces = savedWorkspaces
        manager.panes = savedPanes
        manager.isHostConnectedForTesting = savedIsHostConnectedForTesting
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

    func testOpenSessionLinkFocusesExistingTabAndSplitPane() {
        let ws = Workspace(id: 9001, name: "Main", host: localHost)
        manager.workspaces = [ws]

        let p1 = PaneKey.local(101)
        let p2 = PaneKey.local(102)
        let p3 = PaneKey.local(103)
        let tab1 = TabItem(root: .leaf(p1), focused: p1, zoomed: nil)
        let tab2 = TabItem(
            root: .split(axis: .horizontal, ratio: 0.5, first: .leaf(p2), second: .leaf(p3)),
            focused: p2,
            zoomed: nil
        )
        let controller = makeSingleWindow(workspace: ws, tabs: [tab1, tab2], selectedIndex: 0)
        XCTAssertTrue(controller.selectedTab === tab1)
        XCTAssertEqual(controller.focusedPane, p1)

        var toasts: [String] = []
        let resolution = manager.openSessionLink(p3, toastHandler: { toasts.append($0) })
        XCTAssertEqual(resolution, .focus(p3))
        XCTAssertTrue(toasts.isEmpty)
        XCTAssertTrue(controller.selectedTab === tab2)
        XCTAssertEqual(controller.focusedPane, p3)
    }

    func testOpenSessionLinkFocusesPaneInHiddenBackgroundWorkspace() {
        let activeWS = Workspace(id: 9010, name: "Local", host: localHost)
        let remotePane = PaneKey("devbox", 77)
        let hiddenTab = TabLayout(title: "Dev", root: .pane(remotePane), focused: remotePane.id, zoomed: nil)
        let hiddenWS = Workspace(id: 9011, name: "Devbox", hiddenTabs: [hiddenTab], hiddenSelectedTab: 0, host: "devbox")
        manager.workspaces = [activeWS, hiddenWS]

        let localTab = TabItem(root: .leaf(.local(1)), focused: .local(1), zoomed: nil)
        let controller = makeSingleWindow(workspace: activeWS, tabs: [localTab], selectedIndex: 0)
        XCTAssertEqual(controller.workspaceID, activeWS.id)

        var toasts: [String] = []
        let resolution = manager.openSessionLink(remotePane, toastHandler: { toasts.append($0) })
        XCTAssertEqual(resolution, .focus(remotePane))
        XCTAssertTrue(toasts.isEmpty)
        XCTAssertEqual(controller.workspaceID, hiddenWS.id)
        XCTAssertEqual(controller.focusedPane, remotePane)
    }

    func testOpenSessionLinkMissingLocalAndRemoteHostsShowNoticeWithoutCrashing() {
        manager.config.remoteNames = ["offline-box", "online-box"]
        manager.isHostConnectedForTesting = { host in
            host == localHost || host == "online-box"
        }

        var toasts: [String] = []
        let localRes = manager.openSessionLink(.local(999), toastHandler: { toasts.append($0) })
        XCTAssertEqual(localRes, .notFound(message: "Session not found"))

        let unconfiguredRes = manager.openSessionLink(PaneKey("ghost", 1), toastHandler: { toasts.append($0) })
        XCTAssertEqual(unconfiguredRes, .notFound(message: "Host \"ghost\" is not configured"))

        let offlineRes = manager.openSessionLink(PaneKey("offline-box", 2), toastHandler: { toasts.append($0) })
        XCTAssertEqual(offlineRes, .notFound(message: "Host \"offline-box\" is not connected"))

        let onlineMissingRes = manager.openSessionLink(PaneKey("online-box", 3), toastHandler: { toasts.append($0) })
        XCTAssertEqual(onlineMissingRes, .notFound(message: "Session not found"))

        XCTAssertEqual(toasts, [
            "Session not found",
            "Host \"ghost\" is not configured",
            "Host \"offline-box\" is not connected",
            "Session not found",
        ])
        XCTAssertTrue(manager.liveControllers.isEmpty)
    }

    func testCopySessionLinkWritesCanonicalURLAndShowsToast() {
        var copied: [String] = []
        var toasts: [String] = []

        let localResult = manager.copySessionLink(
            for: .local(42),
            pasteboardWriter: { copied.append($0); return true },
            toastHandler: { toasts.append($0) }
        )
        XCTAssertEqual(localResult, "thurm://session?pane=42")

        let remoteResult = manager.copySessionLink(
            for: PaneKey("devbox", 7),
            pasteboardWriter: { copied.append($0); return true },
            toastHandler: { toasts.append($0) }
        )
        XCTAssertEqual(remoteResult, "thurm://session?host=devbox&pane=7")

        let invalidResult = manager.copySessionLink(
            for: .local(0),
            pasteboardWriter: { copied.append($0); return true },
            toastHandler: { toasts.append($0) }
        )
        XCTAssertNil(invalidResult)

        XCTAssertEqual(copied, [
            "thurm://session?pane=42",
            "thurm://session?host=devbox&pane=7",
        ])
        XCTAssertEqual(toasts, [
            "Copied session link",
            "Copied session link",
        ])
    }

    func testMainMenuAndCommandPaletteExposeCopySessionLink() throws {
        let ws = Workspace(id: 9020, name: "Palette", host: localHost)
        manager.workspaces = [ws]
        let paneTab = TabItem(root: .leaf(.local(55)), focused: .local(55), zoomed: nil)
        let controller = makeSingleWindow(workspace: ws, tabs: [paneTab], selectedIndex: 0)

        let main = MainMenu.build()
        let item = try XCTUnwrap(MainMenu.item(forAction: "copy_session_link", in: main))
        XCTAssertEqual(item.title, "Copy Session Link")
        XCTAssertEqual(item.action, #selector(TerminalWindowController.copySessionLink(_:)))
        XCTAssertTrue(controller.validateMenuItem(item))

        // Browser-only tab has sentinel focusedPane .local(0): Copy Session Link must be disabled.
        let browserSpec = BrowserSurfaceSpec(id: "b-deep-link", url: "https://example.com")
        let browserTab = TabItem(root: .browser(browserSpec), focused: .local(0), zoomed: nil, focusedBrowser: browserSpec.id)
        let browserController = makeSingleWindow(workspace: ws, tabs: [browserTab], selectedIndex: 0)
        XCTAssertFalse(browserController.validateMenuItem(item))

        // Command Palette discovers Copy Session Link from the main menu with deep-link search metadata.
        item.target = controller
        let commands = CommandPalette.menuCommands(main)
        let paletteItem = try XCTUnwrap(commands.first { $0.title == "Copy Session Link" })
        for query in ["Copy Session Link", "deep link", "thurm://session"] {
            let matches = CommandPalette.filterItems([paletteItem], query: query)
            XCTAssertEqual(matches.map(\.title), ["Copy Session Link"], "Expected query '\(query)' to match")
        }
    }

    func testPaneHeaderSidebarTabStripAndTerminalContextMenusExposeCopySessionLink() throws {
        // 1. PaneHeader menu: enabled for terminal pane, omitted for browser surface.
        let paneHeader = PaneHeader(pane: PaneKey("devbox", 8))
        let paneMenu = paneHeader.buildMoreMenu()
        let headerItem = try XCTUnwrap(paneMenu.items.first { $0.title == "Copy Session Link" })
        XCTAssertTrue(headerItem.isEnabled)

        let browserHeader = PaneHeader(surface: .browser("b-1"))
        XCTAssertNil(browserHeader.buildMoreMenu().items.first { $0.title == "Copy Session Link" })

        // 2. Sidebar tab context menu includes Copy Session Link.
        let ws = Workspace(id: 9030, name: "Menus", host: localHost)
        manager.workspaces = [ws]
        let pane = PaneKey.local(88)
        let tab = TabItem(root: .leaf(pane), focused: pane, zoomed: nil)
        let controller = makeSingleWindow(workspace: ws, tabs: [tab], selectedIndex: 0)
        let sidebar = try XCTUnwrap(controller.sidebar)
        let rowMenu = sidebar.rowMenu()
        XCTAssertNotNil(rowMenu.items.first { $0.title == "Copy Session Link" })

        // 3. TabStrip pill context menu includes enabled Copy Session Link for terminal tabs.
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

        // 4. TerminalView right-click menu includes Copy Session Link and validates it.
        let tv = try XCTUnwrap(tab.content.views[pane])
        let tvMenu = tv.contextMenu(link: nil)
        let tvCopyItem = try XCTUnwrap(tvMenu.items.first { $0.title == "Copy Session Link" })
        XCTAssertEqual(tvCopyItem.action, #selector(TerminalView.copySessionLink(_:)))
        XCTAssertTrue(tv.validateMenuItem(tvCopyItem))
    }
}
