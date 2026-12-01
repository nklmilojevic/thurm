import AppKit
import XCTest
@testable import Thurm

@MainActor
final class SiblingCloseFocusTests: XCTestCase {
    private var manager: SessionManager { SessionManager.shared }

    private var savedSessionReady = false
    private var savedWorkspaces: [Workspace] = []
    private var savedPanes: [PaneKey: PaneInfo] = [:]
    private var savedTabHistory = TabHistory()
    private var savedLastLayoutJSON: String?
    private var savedLayoutRevision: UInt64 = 0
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
        savedSidebarTabs = manager.config.sidebarTabs
        savedAutoBalance = manager.config.autoBalance

        manager.sessionReady = true
        manager.config.sidebarTabs = true
        manager.config.autoBalance = true
        manager.workspaces = []
        manager.panes = [:]
        manager.tabHistory = TabHistory()
        manager.onLayoutSaveForTesting = { _, _, _ in }
        manager.layoutSaveInFlight = false
        manager.pendingLayoutSave = false
        manager.layoutFetchInFlight = false
        manager.pendingExternalLayoutSync = false
        manager.isReconcilingExternalLayout = false
    }

    override func tearDown() async throws {
        manager.onLayoutSaveForTesting = nil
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
        manager.config.sidebarTabs = savedSidebarTabs
        manager.config.autoBalance = savedAutoBalance
        manager.layoutSaveInFlight = false
        manager.pendingLayoutSave = false
        manager.layoutFetchInFlight = false
        manager.pendingExternalLayoutSync = false
        manager.isReconcilingExternalLayout = false
        try await super.tearDown()
    }

    private func pane(_ id: UInt64) -> PaneKey { PaneKey(localHost, id) }

    private func registerPane(_ id: UInt64) {
        let key = pane(id)
        manager.panes[key] = PaneInfo(json: ["id": id])!
    }

    private func mouseDownEvent(in view: NSView, window: NSWindow) throws -> NSEvent {
        let point = view.convert(NSPoint(x: 10, y: 10), to: nil)
        return try XCTUnwrap(NSEvent.mouseEvent(
            with: .leftMouseDown,
            location: point,
            modifierFlags: [],
            timestamp: ProcessInfo.processInfo.systemUptime,
            windowNumber: window.windowNumber,
            context: nil,
            eventNumber: 1,
            clickCount: 1,
            pressure: 1
        ))
    }

    private func keyDownEvent(in window: NSWindow, characters: String, keyCode: UInt16) throws -> NSEvent {
        try XCTUnwrap(NSEvent.keyEvent(
            with: .keyDown,
            location: .zero,
            modifierFlags: [],
            timestamp: ProcessInfo.processInfo.systemUptime,
            windowNumber: window.windowNumber,
            context: nil,
            characters: characters,
            charactersIgnoringModifiers: characters,
            isARepeat: false,
            keyCode: keyCode
        ))
    }

    func testExternalPaneClosedDoesNotEmitDaemonFocusUntilUserInteracts() throws {
        let paneA = pane(1)
        let paneB = pane(2)
        registerPane(1)
        registerPane(2)

        let c = manager.makeController(
            root: .split(axis: .horizontal, ratio: 0.5, first: .leaf(paneA), second: .leaf(paneB)),
            focused: paneB,
            zoomed: nil,
            title: nil,
            frame: nil
        )
        let window = try XCTUnwrap(c.window)
        let viewA = try XCTUnwrap(c.content.views[paneA])
        let viewB = try XCTUnwrap(c.content.views[paneB])

        var recorded: [(PaneKey, Bool)] = []
        viewA.focusReportEnvOverrideForTesting = { true }
        viewA.focusSenderForTesting = { key, focused in
            recorded.append((key, focused))
        }
        viewB.focusReportEnvOverrideForTesting = { true }
        viewB.focusSenderForTesting = { _, _ in }

        XCTAssertTrue(window.makeFirstResponder(viewB))
        recorded.removeAll()

        manager.coreDidReceiveEvent("PaneClosed", payload: ["pane": paneB.number], host: localHost)

        XCTAssertEqual(c.content.focusedPane, paneA)
        XCTAssertTrue(window.firstResponder === viewA)
        XCTAssertTrue(recorded.isEmpty, "external PaneClosed must not emit synthetic Focus(true): \(recorded)")

        let down = try mouseDownEvent(in: viewA, window: window)
        viewA.mouseDown(with: down)

        XCTAssertEqual(recorded.count, 1)
        XCTAssertEqual(recorded.first?.0, paneA)
        XCTAssertEqual(recorded.first?.1, true)
    }

    func testExternalPaneClosedAllowsWindowDidBecomeKeyToRestoreDaemonFocus() throws {
        let paneA = pane(3)
        let paneB = pane(4)
        registerPane(3)
        registerPane(4)

        let c = manager.makeController(
            root: .split(axis: .horizontal, ratio: 0.5, first: .leaf(paneA), second: .leaf(paneB)),
            focused: paneB,
            zoomed: nil,
            title: nil,
            frame: nil
        )
        let window = try XCTUnwrap(c.window)
        let viewA = try XCTUnwrap(c.content.views[paneA])
        let viewB = try XCTUnwrap(c.content.views[paneB])

        var recorded: [(PaneKey, Bool)] = []
        viewA.focusReportEnvOverrideForTesting = { true }
        viewA.focusSenderForTesting = { key, focused in
            recorded.append((key, focused))
        }
        viewB.focusReportEnvOverrideForTesting = { true }
        viewB.focusSenderForTesting = { _, _ in }

        XCTAssertTrue(window.makeFirstResponder(viewB))
        recorded.removeAll()

        manager.coreDidReceiveEvent("PaneClosed", payload: ["pane": paneB.number], host: localHost)
        XCTAssertTrue(recorded.isEmpty)

        c.windowDidBecomeKey(Notification(name: NSWindow.didBecomeKeyNotification, object: window))

        XCTAssertEqual(recorded.count, 1)
        XCTAssertEqual(recorded.first?.0, paneA)
        XCTAssertEqual(recorded.first?.1, true)
    }

    func testExternalPaneClosedLastPaneOfSelectedSidebarTabSuppressesDaemonFocus() throws {
        registerPane(10)
        registerPane(11)
        let ws = Workspace(id: 1, name: "Main")
        manager.workspaces = [ws]

        let first = TabItem(root: .leaf(pane(10)), focused: pane(10), zoomed: nil, title: nil)
        let second = TabItem(root: .leaf(pane(11)), focused: pane(11), zoomed: nil, title: nil)
        let c = manager.makeController(tabs: [first, second], selectedIndex: 0, frame: nil)
        c.workspaceID = ws.id
        let window = try XCTUnwrap(c.window)
        let view11 = try XCTUnwrap(second.content.views[pane(11)])

        var recorded: [(PaneKey, Bool)] = []
        view11.focusReportEnvOverrideForTesting = { true }
        view11.focusSenderForTesting = { key, focused in
            recorded.append((key, focused))
        }

        manager.coreDidReceiveEvent("PaneClosed", payload: ["pane": NSNumber(value: 10)], host: localHost)

        XCTAssertEqual(c.content.focusedPane, pane(11))
        XCTAssertTrue(window.firstResponder === view11)
        XCTAssertTrue(recorded.isEmpty, "external tab-closing PaneClosed must not emit Focus(true): \(recorded)")

        let down = try mouseDownEvent(in: view11, window: window)
        view11.mouseDown(with: down)

        XCTAssertEqual(recorded.count, 1)
        XCTAssertEqual(recorded.first?.0, pane(11))
        XCTAssertEqual(recorded.first?.1, true)
    }

    func testReconcileExternalLayoutDoesNotEmitDaemonFocusUntilUserInteracts() throws {
        registerPane(20)
        registerPane(21)
        let ws = Workspace(id: 1, name: "Main")
        manager.workspaces = [ws]

        let first = TabItem(root: .leaf(pane(20)), focused: pane(20), zoomed: nil, title: nil)
        let second = TabItem(root: .leaf(pane(21)), focused: pane(21), zoomed: nil, title: nil)
        let c = manager.makeController(tabs: [first, second], selectedIndex: 0, frame: nil)
        c.workspaceID = ws.id
        let window = try XCTUnwrap(c.window)
        let view21 = try XCTUnwrap(second.content.views[pane(21)])

        var recorded: [(PaneKey, Bool)] = []
        view21.focusReportEnvOverrideForTesting = { true }
        view21.focusSenderForTesting = { key, focused in
            recorded.append((key, focused))
        }

        let incoming = Layout(
            windows: [
                WindowLayout(
                    frame: nil,
                    tabs: [TabLayout(title: nil, root: .pane(pane(21)), focused: 21, zoomed: nil)],
                    selectedTab: 0,
                    fullscreen: false,
                    workspace: ws.id
                ),
            ],
            workspaces: [],
            quick: nil
        )
        manager.reconcileExternalLayout(incoming, revision: 12)

        XCTAssertEqual(c.content.focusedPane, pane(21))
        XCTAssertTrue(window.firstResponder === view21)
        XCTAssertTrue(recorded.isEmpty, "reconcileExternalLayout must not emit synthetic Focus(true): \(recorded)")

        let down = try mouseDownEvent(in: view21, window: window)
        view21.mouseDown(with: down)

        XCTAssertEqual(recorded.count, 1)
        XCTAssertEqual(recorded.first?.0, pane(21))
        XCTAssertEqual(recorded.first?.1, true)
    }

    func testExternalPaneClosedKeyboardTypingRestoresDaemonFocusBeforeKeystroke() throws {
        let paneA = pane(30)
        let paneB = pane(31)
        registerPane(30)
        registerPane(31)

        let c = manager.makeController(
            root: .split(axis: .horizontal, ratio: 0.5, first: .leaf(paneA), second: .leaf(paneB)),
            focused: paneB,
            zoomed: nil,
            title: nil,
            frame: nil
        )
        let window = try XCTUnwrap(c.window)
        let viewA = try XCTUnwrap(c.content.views[paneA])
        let viewB = try XCTUnwrap(c.content.views[paneB])

        var recorded: [(PaneKey, Bool)] = []
        var ordered: [String] = []
        viewA.focusReportEnvOverrideForTesting = { true }
        viewA.focusSenderForTesting = { key, focused in
            recorded.append((key, focused))
            ordered.append("focus:\(key.number):\(focused)")
        }
        viewA.keySenderForTesting = { key, _, code, _, action, text in
            ordered.append("key:\(key.number):\(code):\(action):\(text ?? "")")
        }
        viewB.focusReportEnvOverrideForTesting = { true }
        viewB.focusSenderForTesting = { _, _ in }

        XCTAssertTrue(window.makeFirstResponder(viewB))
        recorded.removeAll()
        ordered.removeAll()

        manager.coreDidReceiveEvent("PaneClosed", payload: ["pane": paneB.number], host: localHost)

        XCTAssertEqual(c.content.focusedPane, paneA)
        XCTAssertTrue(window.firstResponder === viewA)
        XCTAssertTrue(recorded.isEmpty, "external PaneClosed must not emit synthetic Focus(true): \(recorded)")

        let keyA = try keyDownEvent(in: window, characters: "a", keyCode: 0)
        viewA.keyDown(with: keyA)

        XCTAssertEqual(recorded.count, 1)
        XCTAssertEqual(recorded.first?.0, paneA)
        XCTAssertEqual(recorded.first?.1, true)
        XCTAssertEqual(ordered, [
            "focus:\(paneA.number):true",
            "key:\(paneA.number):97:\(KeyActionCode.press):a",
        ])

        // Steady-state follow-up keystroke must short-circuit without emitting duplicate Focus(true).
        let keyB = try keyDownEvent(in: window, characters: "b", keyCode: 11)
        viewA.keyDown(with: keyB)

        XCTAssertEqual(recorded.count, 1)
        XCTAssertEqual(ordered, [
            "focus:\(paneA.number):true",
            "key:\(paneA.number):97:\(KeyActionCode.press):a",
            "key:\(paneA.number):98:\(KeyActionCode.press):b",
        ])
    }
}
