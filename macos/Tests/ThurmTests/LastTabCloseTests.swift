import AppKit
import XCTest
@testable import Thurm

/// Closing the last tab of a workspace shows another workspace instead of closing the window.
@MainActor
final class LastTabCloseTests: XCTestCase {
    private var manager: SessionManager { SessionManager.shared }
    private var savedWorkspaces: [Workspace] = []
    private var savedSidebarTabs = true

    override func setUp() async throws {
        try await super.setUp()
        savedWorkspaces = manager.workspaces
        savedSidebarTabs = manager.config.sidebarTabs
        manager.config.sidebarTabs = true
        manager.workspaces = []
    }

    override func tearDown() async throws {
        for c in manager.liveControllers {
            c.closingWithoutConfirmation = true
            c.window?.close()
        }
        manager.config.sidebarTabs = savedSidebarTabs
        manager.workspaces = savedWorkspaces
        Remotes.shared.pendingCloses = [:]
        try await super.tearDown()
    }

    private func pane(_ id: UInt64) -> PaneKey { PaneKey(localHost, id) }

    /// A shown workspace with one tab on pane 1, and a hidden one, used earlier, on pane 2.
    private func twoWorkspaces() -> (TerminalWindowController, shown: Workspace, hidden: Workspace) {
        let hidden = manager.makeWorkspace(name: "hidden")
        hidden.hiddenTabs = [TabLayout(title: nil, root: .pane(pane(2)), focused: 2, zoomed: nil)]
        hidden.lastActive = Date(timeIntervalSinceNow: -60)
        let shown = manager.makeWorkspace(name: "shown")
        let c = manager.makeController(root: .leaf(pane(1)), focused: pane(1), zoomed: nil, title: nil, frame: nil)
        c.workspaceID = shown.id
        return (c, shown, hidden)
    }

    private func assertSwitched(from c: TerminalWindowController, originalWindow: NSWindow?,
                                shown: Workspace, hidden: Workspace, expectSameWindow: Bool,
                                file: StaticString = #filePath, line: UInt = #line) {
        if expectSameWindow {
            XCTAssertFalse(c.isClosed, "single-window sidebar mode reuses the window", file: file, line: line)
        } else {
            XCTAssertTrue(c.isClosed, file: file, line: line)
        }
        XCTAssertNil(manager.workspace(shown.id), "the emptied workspace goes", file: file, line: line)
        let now = manager.controllerShowing(hidden)
        XCTAssertNotNil(now, "the hidden workspace is shown", file: file, line: line)
        if expectSameWindow {
            XCTAssertTrue(now === c, file: file, line: line)
            XCTAssertTrue(now?.window === originalWindow, file: file, line: line)
        }
        XCTAssertEqual(now?.content.paneIds, [pane(2)], file: file, line: line)
        XCTAssertTrue(hidden.hiddenTabs.isEmpty, file: file, line: line)
    }

    func testClosingLastTabShowsPreviousWorkspace() throws {
        let (c, shown, hidden) = twoWorkspaces()
        let window = try XCTUnwrap(c.window)
        XCTAssertFalse(c.windowShouldClose(window))
        assertSwitched(from: c, originalWindow: window, shown: shown, hidden: hidden, expectSameWindow: true)
    }

    func testLastPaneGoingShowsPreviousWorkspace() {
        let (c, shown, hidden) = twoWorkspaces()
        let window = c.window
        manager.removePaneFromUI(pane(1))
        assertSwitched(from: c, originalWindow: window, shown: shown, hidden: hidden, expectSameWindow: true)
    }

    func testClosingLastTabShowsPreviousWorkspaceInNativeMode() throws {
        manager.config.sidebarTabs = false
        let (c, shown, hidden) = twoWorkspaces()
        let window = try XCTUnwrap(c.window)
        XCTAssertFalse(c.windowShouldClose(window))
        assertSwitched(from: c, originalWindow: window, shown: shown, hidden: hidden, expectSameWindow: false)
    }

    func testLastPaneGoingShowsPreviousWorkspaceInNativeMode() {
        manager.config.sidebarTabs = false
        let (c, shown, hidden) = twoWorkspaces()
        let window = c.window
        manager.removePaneFromUI(pane(1))
        assertSwitched(from: c, originalWindow: window, shown: shown, hidden: hidden, expectSameWindow: false)
    }

    func testLastWorkspaceStillCloses() throws {
        let shown = manager.makeWorkspace(name: "only")
        let c = manager.makeController(root: .leaf(pane(1)), focused: pane(1), zoomed: nil, title: nil, frame: nil)
        c.workspaceID = shown.id
        XCTAssertTrue(c.windowShouldClose(try XCTUnwrap(c.window)))
        manager.removePaneFromUI(pane(1))
        XCTAssertTrue(c.isClosed)
        XCTAssertNotNil(manager.workspace(shown.id))
    }

    func testCloseWorkspaceAndShowNextSkipEmptyDisconnectedRemoteWorkspace() throws {
        let savedIsConnected = TabSidebarViewController.isConnected
        defer { TabSidebarViewController.isConnected = savedIsConnected }
        TabSidebarViewController.isConnected = { _ in false }

        // Most-recent hidden workspace is an empty disconnected remote workspace.
        let deadRemote = manager.makeWorkspace(name: "dead-remote", host: "offline-box")
        deadRemote.lastActive = Date(timeIntervalSinceNow: -10)
        // Older hidden workspace is valid and local.
        let validLocal = manager.makeWorkspace(name: "valid-local")
        validLocal.hiddenTabs = [TabLayout(title: nil, root: .pane(pane(2)), focused: 2, zoomed: nil)]
        validLocal.lastActive = Date(timeIntervalSinceNow: -60)

        let shown = manager.makeWorkspace(name: "shown")
        let c = manager.makeController(root: .leaf(pane(1)), focused: pane(1), zoomed: nil, title: nil, frame: nil)
        c.workspaceID = shown.id

        // showNextWorkspace skips `deadRemote` and switches cleanly to `validLocal`.
        XCTAssertTrue(manager.showNextWorkspace(closing: c))
        XCTAssertEqual(c.workspaceID, validLocal.id)
        XCTAssertNil(manager.workspace(shown.id))

        // Now only `deadRemote` remains: showNextWorkspace returns false without stranding workspaceID == 0.
        XCTAssertFalse(manager.showNextWorkspace(closing: c))
        XCTAssertEqual(c.workspaceID, validLocal.id)

        // Closing the workspace via closeWorkspaceAfterConfirmation closes the window instead of stranding at 0.
        manager.closeWorkspaceAfterConfirmation(validLocal)
        XCTAssertTrue(c.isClosed)
        XCTAssertNil(manager.workspace(validLocal.id))
    }

    func testCloseWorkspaceSkipsEmptyDisconnectedRemoteAndSwitchesToValidHidden() {
        let savedIsConnected = TabSidebarViewController.isConnected
        defer { TabSidebarViewController.isConnected = savedIsConnected }
        TabSidebarViewController.isConnected = { _ in false }

        let deadRemote = manager.makeWorkspace(name: "dead-remote", host: "offline-box")
        deadRemote.lastActive = Date(timeIntervalSinceNow: -10)
        let validHidden = manager.makeWorkspace(name: "valid-hidden")
        validHidden.hiddenTabs = [TabLayout(title: nil, root: .pane(pane(20)), focused: 20, zoomed: nil)]
        validHidden.lastActive = Date(timeIntervalSinceNow: -60)

        let shown = manager.makeWorkspace(name: "shown")
        let c = manager.makeController(root: .leaf(pane(10)), focused: pane(10), zoomed: nil, title: nil, frame: nil)
        c.workspaceID = shown.id

        manager.closeWorkspaceAfterConfirmation(shown)
        XCTAssertFalse(c.isClosed)
        XCTAssertEqual(c.workspaceID, validHidden.id)
        XCTAssertEqual(c.content.paneIds, [pane(20)])
    }
}
