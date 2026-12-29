import AppKit
import XCTest
@testable import Thurm

@MainActor
final class TabTearOffMuteUnreadTests: XCTestCase {
    private var manager: SessionManager { SessionManager.shared }
    private var savedWorkspaces: [Workspace] = []
    private var savedPanes: [PaneKey: PaneInfo] = [:]
    private var savedConfig = AppConfig()
    private var savedSeenAlerts: Set<PaneKey> = []
    private var savedOnPostForTesting: ((PaneKey, String, String, String, UInt64?) -> Void)?

    override func setUp() async throws {
        try await super.setUp()
        _ = NSApplication.shared
        savedWorkspaces = manager.workspaces
        savedPanes = manager.panes
        savedConfig = manager.config
        savedSeenAlerts = manager.seenAlerts
        savedOnPostForTesting = Notifications.shared.onPostForTesting
        manager.config = AppConfig()
        manager.config.sidebarTabs = true
        manager.config.notificationsEnabled = true
        manager.workspaces = []
        manager.panes = [:]
        manager.seenAlerts = []
        Remotes.shared.pendingCloses = [:]
        Notifications.shared.onPostForTesting = nil
    }

    override func tearDown() async throws {
        NSObject.cancelPreviousPerformRequests(withTarget: manager)
        Notifications.shared.onPostForTesting = savedOnPostForTesting
        for c in manager.liveControllers {
            c.closingWithoutConfirmation = true
            c.window?.close()
        }
        manager.config = savedConfig
        manager.workspaces = savedWorkspaces
        manager.panes = savedPanes
        manager.seenAlerts = savedSeenAlerts
        Remotes.shared.pendingCloses = [:]
        manager.updateDockBadge()
        try await super.tearDown()
    }

    private func pane(_ id: UInt64, host: HostId = localHost) -> PaneKey { PaneKey(host, id) }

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

    // MARK: - Tear-Off Geometry & Single-Tab Guard

    func testTearOffThresholdGeometryAndSingleTabGuard() {
        let barBounds = CGRect(x: 0, y: 0, width: 500, height: 32)
        XCTAssertEqual(TabTearOffPolicy.verticalDistanceOutsideBounds(y: 16, bounds: barBounds), 0)
        XCTAssertEqual(TabTearOffPolicy.verticalDistanceOutsideBounds(y: 0, bounds: barBounds), 0)
        XCTAssertEqual(TabTearOffPolicy.verticalDistanceOutsideBounds(y: 32, bounds: barBounds), 0)
        XCTAssertEqual(TabTearOffPolicy.verticalDistanceOutsideBounds(y: -40, bounds: barBounds), 40)
        XCTAssertEqual(TabTearOffPolicy.verticalDistanceOutsideBounds(y: 72, bounds: barBounds), 40)

        XCTAssertFalse(TabTearOffPolicy.shouldTearOff(y: 71.9, bounds: barBounds, tabCount: 2))
        XCTAssertTrue(TabTearOffPolicy.shouldTearOff(y: 72.0, bounds: barBounds, tabCount: 2))
        XCTAssertTrue(TabTearOffPolicy.shouldTearOff(y: -40.0, bounds: barBounds, tabCount: 3))
        XCTAssertFalse(TabTearOffPolicy.shouldTearOff(y: 80.0, bounds: barBounds, tabCount: 1),
                       "sole tab must never tear off")
        XCTAssertFalse(TabTearOffPolicy.shouldTearOff(y: 80.0, bounds: barBounds, tabCount: 0))
    }

    func testTornOffWindowFrameClampsToVisibleScreen() {
        let screen = CGRect(x: 0, y: 0, width: 1440, height: 900)
        let frame = SessionReconnectPolicy.tornOffWindowFrame(
            size: CGSize(width: 900, height: 600),
            dropPoint: CGPoint(x: 1400, y: 100),
            sourceFrame: nil,
            screens: [screen],
            preferredScreen: screen
        )
        XCTAssertTrue(screen.contains(frame))
        XCTAssertEqual(frame.size, CGSize(width: 900, height: 600))
    }

    func testSingleTabCannotTearOffIntoEmptyWindow() {
        let ws = manager.makeWorkspace(name: "sole")
        let tab = TabItem(root: .leaf(pane(1)), focused: pane(1), zoomed: nil)
        let c = makeSingleWindow(workspace: ws, tabs: [tab])

        XCTAssertFalse(manager.canTearOffTab(tab))
        XCTAssertNil(manager.tearOffTabToNewWindow(tab))
        XCTAssertEqual(manager.liveControllers.count, 1)
        XCTAssertFalse(c.isClosed)
        XCTAssertEqual(c.tabs.count, 1)

        let item = NSMenuItem(title: "Move Tab to New Window", action: #selector(TerminalWindowController.moveTabToNewWindow(_:)), keyEquivalent: "")
        XCTAssertFalse(c.validateMenuItem(item))

        let quick = manager.makeController(root: .leaf(pane(2)), focused: pane(2), zoomed: nil, title: nil, frame: nil, quick: true)
        XCTAssertFalse(manager.canTearOffTab(quick.selectedTab))
    }

    // MARK: - Tab Tear-Off Transfers Multi-Pane Splits & Survives foldExtraWindows

    func testTearOffMultiPaneSplitTabInSidebarModeSurvivesFoldExtraWindows() throws {
        let ws = manager.makeWorkspace(name: "main")
        let tab1 = TabItem(root: .leaf(pane(1)), focused: pane(1), zoomed: nil, title: "one")
        let split = SplitNode.split(axis: .horizontal, ratio: 0.4, first: .leaf(pane(2)), second: .leaf(pane(3)))
        let card = FloatingPane(pane: pane(4), frame: [0.1, 0.2, 0.4, 0.4])
        let tab2 = TabItem(root: split, focused: pane(3), zoomed: pane(3), floating: [card], title: "splits")
        tab2.muted = true
        let originalContent = tab2.content
        let originalView2 = try XCTUnwrap(tab2.content.views[pane(2)])
        let originalView3 = try XCTUnwrap(tab2.content.views[pane(3)])

        let c1 = makeSingleWindow(workspace: ws, tabs: [tab1, tab2], selectedIndex: 0)
        XCTAssertTrue(manager.canTearOffTab(tab2))

        let torn = try XCTUnwrap(manager.tearOffTabToNewWindow(tab2, at: NSPoint(x: 500, y: 400)))
        XCTAssertTrue(torn !== c1)
        XCTAssertEqual(manager.liveControllers.count, 2)
        XCTAssertNotEqual(torn.workspaceID, c1.workspaceID)
        XCTAssertNotNil(manager.workspace(torn.workspaceID))

        // Exact TabItem, TabContentView, TerminalViews, splits, floating panes, zoom, focus, and flags preserved.
        XCTAssertEqual(c1.tabs.count, 1)
        XCTAssertTrue(c1.selectedTab === tab1)
        XCTAssertTrue(torn.selectedTab === tab2)
        XCTAssertTrue(torn.content === originalContent)
        XCTAssertTrue(torn.content.views[pane(2)] === originalView2)
        XCTAssertTrue(torn.content.views[pane(3)] === originalView3)
        XCTAssertEqual(torn.content.paneIds, [pane(2), pane(3), pane(4)])
        XCTAssertEqual(torn.content.focusedPane, pane(3))
        XCTAssertEqual(torn.content.zoomedPane, pane(3))
        XCTAssertTrue(torn.muted)
        XCTAssertFalse(tab2.isClosed)
        XCTAssertTrue(Remotes.shared.pendingCloses.values.allSatisfy(\.isEmpty), "zero PTY closes")

        // Survives foldExtraWindows!
        manager.foldExtraWindows()
        XCTAssertEqual(manager.liveControllers.count, 2)
        XCTAssertFalse(c1.isClosed)
        XCTAssertFalse(torn.isClosed)
        XCTAssertTrue(torn.selectedTab === tab2)
    }

    func testTearOffInNativeModeAndFoldOnlyDuplicates() throws {
        manager.config.sidebarTabs = false
        let ws = manager.makeWorkspace(name: "native")
        let c1 = manager.makeController(root: .leaf(pane(1)), focused: pane(1), zoomed: nil, title: "one", frame: nil)
        c1.workspaceID = ws.id
        let split = SplitNode.split(axis: .vertical, ratio: 0.5, first: .leaf(pane(2)), second: .leaf(pane(3)))
        let c2 = manager.makeController(root: split, focused: pane(3), zoomed: nil, title: "two", frame: nil)
        manager.attachAsTab(c2, to: c1)
        XCTAssertEqual(manager.group(of: c1).count, 2)

        let torn = try XCTUnwrap(manager.tearOffTabToNewWindow(c2.selectedTab, at: NSPoint(x: 400, y: 400)))
        XCTAssertTrue(torn === c2)
        XCTAssertEqual(manager.group(of: c1).count, 1)
        XCTAssertEqual(manager.group(of: torn).count, 1)
        XCTAssertNotEqual(torn.workspaceID, c1.workspaceID)
        XCTAssertEqual(torn.content.paneIds, [pane(2), pane(3)])
        XCTAssertEqual(torn.content.focusedPane, pane(3))

        manager.foldExtraWindows()
        XCTAssertFalse(c1.isClosed)
        XCTAssertFalse(torn.isClosed)

        // An uncoordinated extra window sharing the same workspaceID IS folded.
        let dup = manager.makeController(root: .leaf(pane(4)), focused: pane(4), zoomed: nil, title: "dup", frame: nil)
        dup.workspaceID = c1.workspaceID
        manager.foldExtraWindows()
        XCTAssertTrue(dup.isClosed)
        XCTAssertFalse(c1.isClosed)
        XCTAssertFalse(torn.isClosed)
    }

    func testMergeWindowsMovesTabBackAndCleansSourceWorkspace() throws {
        let ws = manager.makeWorkspace(name: "main")
        let tab1 = TabItem(root: .leaf(pane(1)), focused: pane(1), zoomed: nil)
        let tab2 = TabItem(root: .leaf(pane(2)), focused: pane(2), zoomed: nil)
        let c1 = makeSingleWindow(workspace: ws, tabs: [tab1, tab2], selectedIndex: 0)
        let torn = try XCTUnwrap(manager.tearOffTabToNewWindow(tab2))
        let tornWsID = torn.workspaceID
        XCTAssertTrue(manager.canMergeWindows(into: c1))

        manager.mergeAllWindows(into: c1)
        XCTAssertTrue(torn.isClosed)
        XCTAssertNil(manager.workspace(tornWsID))
        XCTAssertEqual(c1.tabs.count, 2)
        XCTAssertEqual(c1.tabs.map(\.focusedPane), [pane(1), pane(2)])
        XCTAssertFalse(manager.canMergeWindows(into: c1))
    }

    // MARK: - Per-Tab Mute & Notification/Sound/Bell/Badge Suppression

    func testMutedTabSuppressesNotificationsSoundBellAttentionAndDockBadge() {
        let ws = manager.makeWorkspace(name: "work")
        let pMuted = pane(10)
        let pLoud = pane(11)
        let mutedTab = TabItem(root: .leaf(pMuted), focused: pMuted, zoomed: nil, title: "muted")
        let loudTab = TabItem(root: .leaf(pLoud), focused: pLoud, zoomed: nil, title: "loud")
        let c = makeSingleWindow(workspace: ws, tabs: [mutedTab, loudTab], selectedIndex: 1)

        var posted: [(PaneKey, String, String)] = []
        Notifications.shared.onPostForTesting = { key, title, body, sound, _ in
            posted.append((key, title, sound))
            _ = body
        }
        var attentionWindows: [NSWindow?] = []
        let observer = NotificationCenter.default.addObserver(forName: .tabAttention, object: nil, queue: .main) { note in
            let window = note.object as? NSWindow
            MainActor.assumeIsolated {
                attentionWindows.append(window)
            }
        }
        defer { NotificationCenter.default.removeObserver(observer) }

        manager.toggleMute(mutedTab)
        XCTAssertTrue(mutedTab.muted)
        XCTAssertTrue(manager.isPaneMuted(pMuted))
        XCTAssertFalse(manager.isPaneMuted(pLoud))

        // Bell on muted tab suppresses tabAttention & bellEffects.
        manager.coreDidReceiveEvent("Bell", payload: ["pane": pMuted.id], host: localHost)
        XCTAssertTrue(attentionWindows.isEmpty)
        let mutedBell = SessionNotificationPolicy.bellEffects(appActive: false, paneFocused: false, tabMuted: true)
        XCTAssertEqual(mutedBell.flash, false)
        XCTAssertEqual(mutedBell.requestAttention, false)
        XCTAssertEqual(mutedBell.tabAttention, false)

        // Notify on muted tab is suppressed; Notify on unmuted tab delivers with sound.
        manager.coreDidReceiveEvent("Notify", payload: ["pane": pMuted.id, "title": "Build", "body": "Done", "sound": "Ping"], host: localHost)
        XCTAssertTrue(posted.isEmpty)

        c.selectTab(mutedTab) // make loudTab inactive so loudTab is not focused
        manager.coreDidReceiveEvent("Notify", payload: ["pane": pLoud.id, "title": "Agent", "body": "Ready", "sound": "Ping"], host: localHost)
        XCTAssertEqual(posted.count, 1)
        XCTAssertEqual(posted[0].0, pLoud)
        XCTAssertEqual(posted[0].2, "Ping")

        // Live PaneInfo updates still update `manager.panes` and tab title/agent status,
        // while suppressing Dock badge & attention on muted tab!
        manager.coreDidReceiveEvent("PaneInfo", payload: [
            "id": pMuted.id, "title": "claude-muted", "alive": true,
            "agent": ["name": "Claude Code", "kind": "claude", "status": "Working"],
        ], host: localHost)
        manager.coreDidReceiveEvent("PaneInfo", payload: [
            "id": pMuted.id, "title": "claude-muted-done", "alive": true,
            "agent": ["name": "Claude Code", "kind": "claude", "status": "Done"],
        ], host: localHost)
        XCTAssertEqual(manager.panes[pMuted]?.agent?.status, .done)
        XCTAssertEqual(manager.panes[pMuted]?.displayTitle, "claude-muted-done")
        XCTAssertTrue(attentionWindows.isEmpty, "muted Done does not post tabAttention")
        XCTAssertNil(NSApp.dockTile.badgeLabel, "muted tab does not increment Dock badge")

        // Unmuted inactive tab increments Dock badge & posts tabAttention on Done.
        manager.coreDidReceiveEvent("PaneInfo", payload: [
            "id": pLoud.id, "title": "claude-loud", "alive": true,
            "agent": ["name": "Claude Code", "kind": "claude", "status": "Working"],
        ], host: localHost)
        manager.coreDidReceiveEvent("PaneInfo", payload: [
            "id": pLoud.id, "title": "claude-loud-done", "alive": true,
            "agent": ["name": "Claude Code", "kind": "claude", "status": "Done"],
        ], host: localHost)
        XCTAssertEqual(attentionWindows.count, 1)
        XCTAssertEqual(NSApp.dockTile.badgeLabel, "1")

        // Muting loudTab clears its Dock badge contribution immediately.
        manager.toggleMute(loudTab)
        XCTAssertNil(NSApp.dockTile.badgeLabel)
    }

    func testMutedHiddenWorkspaceTabSuppressesNotificationsAndBadge() {
        let shownWS = manager.makeWorkspace(name: "shown")
        _ = makeSingleWindow(workspace: shownWS, tabs: [TabItem(root: .leaf(pane(1)), focused: pane(1), zoomed: nil)])

        let hiddenWS = manager.makeWorkspace(name: "hidden")
        let pHidden = pane(99)
        hiddenWS.hiddenTabs = [TabLayout(title: "bg", root: .pane(pHidden), focused: pHidden.id, zoomed: nil, muted: true)]
        XCTAssertTrue(manager.isMuted(HiddenTab(workspace: hiddenWS.id, index: 0)))
        XCTAssertTrue(manager.isPaneMuted(pHidden))

        var posted = 0
        Notifications.shared.onPostForTesting = { _, _, _, _, _ in posted += 1 }
        manager.coreDidReceiveEvent("Notify", payload: ["pane": pHidden.id, "title": "Hi", "body": "There"], host: localHost)
        XCTAssertEqual(posted, 0)

        manager.coreDidReceiveEvent("PaneInfo", payload: [
            "id": pHidden.id, "title": "agent", "alive": true,
            "agent": ["name": "Claude Code", "kind": "claude", "status": "Done"],
        ], host: localHost)
        XCTAssertNil(NSApp.dockTile.badgeLabel)
    }

    // MARK: - Mark as Unread & Clear-on-Focus / Interaction

    func testMarkInactiveTabUnreadClearsWhenFocused() {
        let ws = manager.makeWorkspace(name: "ws")
        let tab1 = TabItem(root: .leaf(pane(1)), focused: pane(1), zoomed: nil, title: "one")
        let tab2 = TabItem(root: .leaf(pane(2)), focused: pane(2), zoomed: nil, title: "two")
        let c = makeSingleWindow(workspace: ws, tabs: [tab1, tab2], selectedIndex: 0)

        manager.markTabUnread(tab2)
        XCTAssertTrue(tab2.unread)
        XCTAssertFalse(tab2.keepUnreadUntilFocusLeavesOrInteracted)
        XCTAssertEqual(manager.unreadTabCount(in: ws), 1)
        XCTAssertEqual(NSApp.dockTile.badgeLabel, "1")

        c.selectTab(tab2)
        XCTAssertFalse(tab2.unread, "switching into an unread inactive tab clears unread")
        XCTAssertEqual(manager.unreadTabCount(in: ws), 0)
        XCTAssertNil(NSApp.dockTile.badgeLabel)
    }

    func testMarkActiveTabUnreadStaysUntilSwitchAwayAndReturnOrInteraction() {
        let ws = manager.makeWorkspace(name: "ws")
        let tab1 = TabItem(root: .leaf(pane(1)), focused: pane(1), zoomed: nil, title: "one")
        let tab2 = TabItem(root: .leaf(pane(2)), focused: pane(2), zoomed: nil, title: "two")
        let c = makeSingleWindow(workspace: ws, tabs: [tab1, tab2], selectedIndex: 0)

        // Marking the currently active tab unread keeps it unread right away.
        manager.markTabUnread(tab1)
        XCTAssertTrue(tab1.unread)
        XCTAssertTrue(tab1.keepUnreadUntilFocusLeavesOrInteracted)
        XCTAssertEqual(NSApp.dockTile.badgeLabel, "1")

        // Switching away keeps tab1 unread while clearing the active-tab sticky guard.
        c.selectTab(tab2)
        XCTAssertTrue(tab1.unread)
        XCTAssertFalse(tab1.keepUnreadUntilFocusLeavesOrInteracted)

        // Returning to tab1 auto-clears unread.
        c.selectTab(tab1)
        XCTAssertFalse(tab1.unread)
        XCTAssertNil(NSApp.dockTile.badgeLabel)

        // Marking active tab1 unread again, then interacting/typing in its pane clears unread.
        manager.markTabUnread(tab1)
        XCTAssertTrue(tab1.unread)
        XCTAssertTrue(tab1.keepUnreadUntilFocusLeavesOrInteracted)
        manager.paneDidReceiveUserInteraction(pane(1))
        XCTAssertFalse(tab1.unread)
        XCTAssertFalse(tab1.keepUnreadUntilFocusLeavesOrInteracted)
        XCTAssertNil(NSApp.dockTile.badgeLabel)
    }

    // MARK: - Persistence & Backward-Compatible Decoding + UI Rows

    func testSessionPersistenceRoundTripAndLegacyDecoding() throws {
        let legacyJSON = #"{"root":{"type":"pane","id":1},"focused":1}"#
        let legacy = try JSONDecoder().decode(TabLayout.self, from: Data(legacyJSON.utf8))
        XCTAssertNil(legacy.muted)
        XCTAssertNil(legacy.unread)
        let legacyEncoded = String(decoding: try JSONEncoder().encode(legacy), as: UTF8.self)
        XCTAssertFalse(legacyEncoded.contains("muted"))
        XCTAssertFalse(legacyEncoded.contains("unread"))

        let tab = TabItem(root: .leaf(pane(7)), focused: pane(7), zoomed: nil, title: "tab7")
        tab.muted = true
        tab.unread = true
        let layout = tab.tabLayout()
        XCTAssertEqual(layout.muted, true)
        XCTAssertEqual(layout.unread, true)

        let data = try JSONEncoder().encode(layout)
        let decoded = try JSONDecoder().decode(TabLayout.self, from: data)
        XCTAssertEqual(decoded, layout)

        let restored = TabItem(layout: decoded)
        XCTAssertTrue(restored.muted)
        XCTAssertTrue(restored.unread)

        // Sidecar UserDefaults persistence fallback when daemon strips optional fields.
        let suiteName = "TabTearOffMuteUnreadTests.\(UUID().uuidString)"
        let defaults = try XCTUnwrap(UserDefaults(suiteName: suiteName))
        defer { defaults.removePersistentDomain(forName: suiteName) }
        let fullLayout = Layout(windows: [WindowLayout(frame: nil, tabs: [layout], selectedTab: 0, fullscreen: false, workspace: 1)])
        TabFlagPersistence.save(fullLayout, defaults: defaults)
        let stripped = Layout(windows: [WindowLayout(frame: nil, tabs: [legacy.withPane(7)], selectedTab: 0, fullscreen: false, workspace: 1)])
        let reapplied = TabFlagPersistence.applyingSavedFlags(to: stripped, defaults: defaults)
        XCTAssertEqual(reapplied.windows[0].tabs[0].muted, true)
        XCTAssertEqual(reapplied.windows[0].tabs[0].unread, true)
    }

    func testSidebarRowShowsMuteAndUnreadIndicators() {
        let row = TabRowView()
        row.frame = NSRect(x: 0, y: 0, width: 220, height: TabRowView.normalHeight)
        let tab = SidebarTab(controller: nil, title: "dev", selected: false, muted: true, unread: true)
        row.configure(tab)
        row.layoutSubtreeIfNeeded()

        let muteImg = row.subviews.compactMap { $0 as? NSImageView }.first { $0.image?.accessibilityDescription == "Muted" }
        let unreadDot = row.subviews.first { $0.accessibilityIdentifier() == "TabRowUnreadDot" }
        XCTAssertNotNil(muteImg)
        XCTAssertNotNil(unreadDot)
        XCTAssertEqual(muteImg?.isHidden, false)
        XCTAssertEqual(unreadDot?.isHidden, false)

        let clearTab = SidebarTab(controller: nil, title: "dev", selected: false, muted: false, unread: false)
        row.configure(clearTab)
        XCTAssertEqual(muteImg?.isHidden, true)
        XCTAssertEqual(unreadDot?.isHidden, true)
    }

    func testCommandPaletteAndMenuIncludeNewTabActions() throws {
        let main = MainMenu.build()
        let ws = manager.makeWorkspace(name: "menu")
        let tab1 = TabItem(root: .leaf(pane(1)), focused: pane(1), zoomed: nil)
        let tab2 = TabItem(root: .leaf(pane(2)), focused: pane(2), zoomed: nil)
        let c = makeSingleWindow(workspace: ws, tabs: [tab1, tab2], selectedIndex: 0)
        let window = try XCTUnwrap(c.window as? TerminalWindow)

        // Bindings to all new actions resolve with zero warnings.
        let warnings = MainMenu.applyKeys([
            "cmd+ctrl+shift+w": "move_tab_to_new_window",
            "cmd+ctrl+shift+m": "toggle_mute_tab",
            "cmd+ctrl+shift+u": "mark_tab_unread",
        ], commands: [], in: main)
        XCTAssertEqual(warnings, [])
        MainMenu.applyKeys([:], commands: [], in: main)

        let moveWin = try XCTUnwrap(MainMenu.item(forAction: "move_tab_to_new_window", in: main))
        let mergeWin = try XCTUnwrap(MainMenu.item(forAction: "merge_all_windows", in: main))
        let muteItem = try XCTUnwrap(MainMenu.item(forAction: "toggle_mute_tab", in: main))
        let unreadItem = try XCTUnwrap(MainMenu.item(forAction: "mark_tab_unread", in: main))

        // Validate enabled state & dynamic titles directly against the controller & window.
        XCTAssertTrue(window.validateUserInterfaceItem(moveWin))
        XCTAssertFalse(window.validateUserInterfaceItem(mergeWin))
        XCTAssertTrue(c.validateMenuItem(muteItem))
        XCTAssertEqual(muteItem.title, "Mute Tab")
        XCTAssertTrue(c.validateMenuItem(unreadItem))
        XCTAssertEqual(unreadItem.title, "Mark Tab as Unread")

        // Target items explicitly on `window`/`c` so `CommandPalette.menuCommands` resolves
        // responder validation even in a headless `xctest` process without an active key window.
        moveWin.target = window
        muteItem.target = c
        unreadItem.target = c
        let commands = CommandPalette.menuCommands(main)
        let titles = Set(commands.map(\.title))
        XCTAssertTrue(titles.contains("Move Tab to New Window"))
        XCTAssertTrue(titles.contains("Mute Tab"))
        XCTAssertTrue(titles.contains("Mark Tab as Unread"))

        // Toggling mute & unread updates menu titles dynamically.
        c.toggleMuteTab(nil)
        c.toggleUnreadTab(nil)
        XCTAssertTrue(tab1.muted)
        XCTAssertTrue(tab1.unread)
        XCTAssertTrue(c.validateMenuItem(muteItem))
        XCTAssertEqual(muteItem.title, "Unmute Tab")
        XCTAssertTrue(c.validateMenuItem(unreadItem))
        XCTAssertEqual(unreadItem.title, "Mark Tab as Read")
    }

    // MARK: - Regression Tests for Findings #1 - #7

    func testInactiveNativeTabAndBackgroundWindowUnreadDoNotStickAndClearOnFocus() {
        // 1. Native mode: marking an inactive sibling tab unread must NOT set sticky guard.
        manager.config.sidebarTabs = false
        let ws = manager.makeWorkspace(name: "native")
        let c1 = manager.makeController(root: .leaf(pane(1)), focused: pane(1), zoomed: nil, title: "one", frame: nil)
        c1.workspaceID = ws.id
        let c2 = manager.makeController(root: .leaf(pane(2)), focused: pane(2), zoomed: nil, title: "two", frame: nil)
        manager.attachAsTab(c2, to: c1)
        c1.window?.tabGroup?.selectedWindow = c1.window
        manager.controllerBecameKey(c1)

        manager.markTabUnread(c2.selectedTab)
        XCTAssertTrue(c2.unread)
        XCTAssertFalse(c2.selectedTab.keepUnreadUntilFocusLeavesOrInteracted,
                       "inactive native tab must not keep sticky active guard")

        c1.window?.tabGroup?.selectedWindow = c2.window
        manager.nativeTabSelected(c2)
        XCTAssertFalse(c2.unread, "switching to inactive native tab must clear unread")

        // 2. Multi-window sidebar mode: background window's selected tab is inactive.
        manager.config.sidebarTabs = true
        let wsA = manager.makeWorkspace(name: "winA")
        let wsB = manager.makeWorkspace(name: "winB")
        let winA = makeSingleWindow(workspace: wsA, tabs: [TabItem(root: .leaf(pane(10)), focused: pane(10), zoomed: nil)])
        let winB = makeSingleWindow(workspace: wsB, tabs: [TabItem(root: .leaf(pane(20)), focused: pane(20), zoomed: nil)])
        manager.controllerBecameKey(winA)

        manager.markTabUnread(winB.selectedTab)
        XCTAssertTrue(winB.unread)
        XCTAssertFalse(winB.selectedTab.keepUnreadUntilFocusLeavesOrInteracted)
        manager.controllerBecameKey(winB)
        XCTAssertFalse(winB.unread, "focusing background window clears its unread flag")
    }

    func testAppResignAndBecomeActiveClearsStickyUnread() {
        let ws = manager.makeWorkspace(name: "ws")
        let tab = TabItem(root: .leaf(pane(1)), focused: pane(1), zoomed: nil)
        let c = makeSingleWindow(workspace: ws, tabs: [tab])
        manager.controllerBecameKey(c)

        manager.markTabUnread(tab)
        XCTAssertTrue(tab.unread)
        XCTAssertTrue(tab.keepUnreadUntilFocusLeavesOrInteracted)

        manager.appDidResignActive()
        XCTAssertFalse(tab.keepUnreadUntilFocusLeavesOrInteracted)
        XCTAssertTrue(tab.unread)

        manager.appDidBecomeActive()
        XCTAssertFalse(tab.unread)
    }

    func testMergeAllWindowsPreservesAnchorSelectionAndUnreadFlags() throws {
        let ws = manager.makeWorkspace(name: "main")
        let tab1 = TabItem(root: .leaf(pane(1)), focused: pane(1), zoomed: nil, title: "one")
        let tab2 = TabItem(root: .leaf(pane(2)), focused: pane(2), zoomed: nil, title: "two")
        let anchor = makeSingleWindow(workspace: ws, tabs: [tab1, tab2], selectedIndex: 0)
        let torn = try XCTUnwrap(manager.tearOffTabToNewWindow(tab2))

        manager.setMuted(tab2, true)
        manager.markTabUnread(tab2)
        XCTAssertTrue(tab2.unread)
        XCTAssertTrue(tab2.muted)

        manager.mergeAllWindows(into: anchor)
        XCTAssertTrue(torn.isClosed)
        XCTAssertTrue(anchor.selectedTab === tab1, "mergeAllWindows keeps anchor's active tab selected")
        XCTAssertTrue(tab2.unread, "merged background tab keeps its unread flag")
        XCTAssertTrue(tab2.muted, "merged background tab keeps its muted flag")
    }

    func testTearOffActiveTabPreservesNeighborUnreadAndRejectsWallTab() throws {
        let ws = manager.makeWorkspace(name: "ws")
        let tab1 = TabItem(root: .leaf(pane(1)), focused: pane(1), zoomed: nil)
        let tab2 = TabItem(root: .leaf(pane(2)), focused: pane(2), zoomed: nil)
        tab2.unread = true
        _ = makeSingleWindow(workspace: ws, tabs: [tab1, tab2], selectedIndex: 0)

        let torn = try XCTUnwrap(manager.tearOffTabToNewWindow(tab1))
        XCTAssertFalse(torn.isClosed)
        XCTAssertTrue(tab2.unread, "tearing off active tab must not clear neighbor's unread flag")

        tab2.wall = [WallOrigin(index: 0, tab: TabLayout(title: nil, root: .pane(pane(2)), focused: 2, zoomed: nil))]
        XCTAssertFalse(manager.canTearOffTab(tab2))
    }

    func testClosingSecondaryWindowCleansUpEmptyWorkspace() throws {
        let ws = manager.makeWorkspace(name: "main")
        let tab1 = TabItem(root: .leaf(pane(1)), focused: pane(1), zoomed: nil)
        let tab2 = TabItem(root: .leaf(pane(2)), focused: pane(2), zoomed: nil)
        let c1 = makeSingleWindow(workspace: ws, tabs: [tab1, tab2], selectedIndex: 0)
        let torn = try XCTUnwrap(manager.tearOffTabToNewWindow(tab2))
        let tornWsID = torn.workspaceID
        XCTAssertNotNil(manager.workspace(tornWsID))

        torn.closingWithoutConfirmation = true
        torn.window?.close()
        XCTAssertFalse(c1.isClosed)
        XCTAssertNil(manager.workspace(tornWsID), "closing a secondary window removes its emptied workspace")
    }

    func testUnmutingDoesNotResurrectSuppressedAlertsAndMutedUnreadExcludedFromDockBadge() {
        let ws = manager.makeWorkspace(name: "ws")
        let tab1 = TabItem(root: .leaf(pane(1)), focused: pane(1), zoomed: nil)
        let tab2 = TabItem(root: .leaf(pane(2)), focused: pane(2), zoomed: nil)
        _ = makeSingleWindow(workspace: ws, tabs: [tab1, tab2], selectedIndex: 0)

        manager.setMuted(tab2, true)
        manager.coreDidReceiveEvent("PaneInfo", payload: [
            "id": UInt64(2), "title": "claude", "alive": true,
            "agent": ["name": "Claude Code", "kind": "claude", "status": "Done"],
        ], host: localHost)
        XCTAssertNil(NSApp.dockTile.badgeLabel)

        // Unmuting later must not resurrect the alert that fired while muted.
        manager.setMuted(tab2, false)
        XCTAssertNil(NSApp.dockTile.badgeLabel)

        // Explicitly unread + muted tab shows dot in UI but does not increment Dock badge.
        manager.setMuted(tab2, true)
        manager.markTabUnread(tab2)
        XCTAssertTrue(tab2.unread)
        XCTAssertNil(NSApp.dockTile.badgeLabel)
    }

    func testExternalReconcileAndRemoteRewritePreserveMutedAndUnreadFlags() {
        let hidden = manager.makeWorkspace(name: "bg")
        hidden.hiddenTabs = [
            TabLayout(title: "t1", root: .pane(pane(50)), focused: 50, zoomed: nil, muted: true, unread: true),
        ]
        manager.panes[pane(50)] = PaneInfo(json: ["id": 50, "title": "t1"])

        let incoming = Layout(
            windows: [],
            workspaces: [
                WorkspaceLayout(
                    id: hidden.id,
                    name: "bg",
                    lastActive: 10,
                    tabs: [TabLayout(title: "t1", root: .pane(pane(50)), focused: 50, zoomed: nil)],
                    selectedTab: 0
                ),
            ]
        )
        manager.reconcileExternalLayout(incoming, revision: nil)
        XCTAssertEqual(hidden.hiddenTabs.first?.muted, true)
        XCTAssertEqual(hidden.hiddenTabs.first?.unread, true)

        let remoteTab = TabLayout(
            title: "remote",
            root: .pane(.local(9)),
            focused: 9,
            zoomed: nil,
            muted: true,
            unread: true
        )
        let rewritten = RemoteLayoutTransform.rewriteTab(remoteTab, onlyHost: localHost, to: "devbox", stripHandoff: false)
        XCTAssertEqual(rewritten?.muted, true)
        XCTAssertEqual(rewritten?.unread, true)
    }

    func testNativeMergeAllWindowsPreservesSelectedTabUnreadAcrossRunLoop() {
        manager.config.sidebarTabs = false
        let ws1 = manager.makeWorkspace(name: "w1")
        let ws2 = manager.makeWorkspace(name: "w2")
        let c1 = manager.makeController(root: .leaf(pane(1)), focused: pane(1), zoomed: nil, title: "one", frame: nil)
        c1.workspaceID = ws1.id
        let c2 = manager.makeController(root: .leaf(pane(2)), focused: pane(2), zoomed: nil, title: "two", frame: nil)
        c2.workspaceID = ws2.id

        c1.selectedTab.unread = true
        c2.selectedTab.unread = true

        manager.mergeAllWindows(into: c1)
        RunLoop.main.run(until: Date(timeIntervalSinceNow: 0.05))

        XCTAssertTrue(c1.window?.tabGroup?.selectedWindow === c1.window)
        XCTAssertTrue(c1.selectedTab.unread, "async tabSelectionObservation must not clear anchor unread after merge")
        XCTAssertTrue(c2.selectedTab.unread, "background merged native tab keeps unread")
    }

    func testNativeRestoreWindowReturnsSelectedTabWindowNotLastTab() throws {
        manager.config.sidebarTabs = false
        let ws = manager.makeWorkspace(name: "restore")
        let layout = WindowLayout(
            frame: [100, 100, 800, 600],
            tabs: [
                TabLayout(title: "first", root: .pane(pane(20)), focused: 20, zoomed: nil),
                TabLayout(title: "second", root: .pane(pane(21)), focused: 21, zoomed: nil),
            ],
            selectedTab: 0,
            fullscreen: false,
            workspace: ws.id
        )
        let restored = try XCTUnwrap(manager.restoreWindow(layout))
        let first = try XCTUnwrap(manager.regularControllers.first?.window)
        let last = try XCTUnwrap(manager.regularControllers.last?.window)
        XCTAssertTrue(restored === first, "restoreWindow must return selected tab window, not last tab")
        XCTAssertFalse(restored === last)
        XCTAssertTrue(restored.tabGroup?.selectedWindow === restored)
    }
}

private extension TabLayout {
    func withPane(_ id: UInt64) -> TabLayout {
        TabLayout(title: title, root: .pane(.local(id)), focused: id, zoomed: zoomed)
    }
}
