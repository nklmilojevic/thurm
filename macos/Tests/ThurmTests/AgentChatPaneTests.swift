import AppKit
import Combine
import Metal
import UniformTypeIdentifiers
import XCTest
@testable import Thurm

@MainActor
final class AgentChatPaneTests: XCTestCase {
    private var savedHasCap: (@MainActor (HostId, String) -> Bool)!
    private var savedIsConn: (@MainActor (HostId) -> Bool)!
    private var savedReqAsync: (@MainActor (Any, HostId, TimeInterval, @escaping @MainActor @Sendable (Any?) -> Void) -> Void)!
    private var savedSendOneWay: (@MainActor (Any, HostId) -> Void)!
    private var savedReadMediaAll: (@MainActor @Sendable (HostId, UInt64, String) async throws -> (mime: String?, data: Data))!
    private var savedDeltaCoalesceInterval: TimeInterval = AgentStreamStore.defaultDeltaCoalesceInterval
    private var savedNowProvider: (@MainActor () -> CFTimeInterval)!
    private var savedEditorDispatcher: (@MainActor (PaneKey, String, String) -> Void)!
    private var savedCapChecker: (@MainActor (HostId) -> Bool)!
    private var savedPanes: [PaneKey: PaneInfo] = [:]
    private var savedConfig = AppConfig()
    private var savedFontSizeOverride: CGFloat?

    override func setUp() async throws {
        try await super.setUp()
        savedHasCap = AgentStreamStore.shared.hasCapability
        savedIsConn = AgentStreamStore.shared.isConnected
        savedReqAsync = AgentStreamStore.shared.requestAsync
        savedSendOneWay = AgentStreamStore.shared.sendOneWay
        savedReadMediaAll = AgentStreamStore.shared.readAgentMediaAll
        savedDeltaCoalesceInterval = AgentStreamStore.shared.deltaCoalesceInterval
        savedNowProvider = AgentStreamStore.shared.nowProvider
        savedEditorDispatcher = AgentMacFileMenuBuilder.editorInputDispatcher
        savedCapChecker = SessionManager.shared.agentStreamCapabilityChecker
        savedPanes = SessionManager.shared.panes
        savedConfig = SessionManager.shared.config
        savedFontSizeOverride = SessionManager.shared.fontSizeOverride
    }

    override func tearDown() async throws {
        SessionManager.shared.agentStreamCapabilityChecker = savedCapChecker
        SessionManager.shared.panes = savedPanes
        SessionManager.shared.config = savedConfig
        SessionManager.shared.fontSizeOverride = savedFontSizeOverride
        AgentStreamStore.shared.hasCapability = savedHasCap
        AgentStreamStore.shared.isConnected = savedIsConn
        AgentStreamStore.shared.requestAsync = savedReqAsync
        AgentStreamStore.shared.sendOneWay = savedSendOneWay
        AgentStreamStore.shared.readAgentMediaAll = savedReadMediaAll
        AgentStreamStore.shared.deltaCoalesceInterval = savedDeltaCoalesceInterval
        AgentStreamStore.shared.nowProvider = savedNowProvider
        AgentMacFileMenuBuilder.editorInputDispatcher = savedEditorDispatcher
        for key in [PaneKey.local(9001), .local(9002), .local(9003)] {
            AgentStreamStore.shared.clearPane(key)
        }
        try await super.tearDown()
    }

    private func requireMetal() throws {
        try XCTSkipIf(MTLCreateSystemDefaultDevice() == nil, "no Metal device")
        _ = try XCTUnwrap(MetalContext.shared, "Metal pipeline initialization failed")
    }

    private func makePaneInfo(
        id: UInt64,
        agentKind: String?,
        status: String = "Working",
        permission: UInt64? = nil,
        sessionId: String? = nil
    ) throws -> PaneInfo {
        var json: [String: Any] = [
            "id": id,
            "title": "Pane \(id)",
            "alive": true,
            "cwd": "/tmp",
        ]
        if let agentKind {
            var agent: [String: Any] = [
                "kind": agentKind,
                "name": agentKind.capitalized,
                "status": status,
                "message": "Working",
            ]
            if let permission {
                agent["permission"] = permission
            }
            if let sessionId {
                agent["session_id"] = sessionId
            }
            json["agent"] = agent
        }
        return try XCTUnwrap(PaneInfo(json: json))
    }

    // MARK: Chat handoff

    func testHandoffMenuUsesChatHostPaneAndModeForSheet() throws {
        let pane = PaneKey("chat-test", 9001)
        let sm = SessionManager.shared
        sm.panes[.local(pane.id)] = try makePaneInfo(id: pane.id, agentKind: "claude")
        var remote = try makePaneInfo(id: pane.id, agentKind: "codex")
        remote.host = pane.host
        remote.cwd = "/tmp/remote-project"
        sm.panes[pane] = remote
        sm.agentStreamCapabilityChecker = { $0 == pane.host }
        AgentStreamStore.shared.isConnected = { $0 == pane.host }
        let previous = Remotes.shared.presets[pane.host]
        defer { Remotes.shared.presets[pane.host] = previous }
        Remotes.shared.presets[pane.host] = [AgentPreset(name: "remote-agent", command: ["claude"])]

        let menu = AgentChatHandoffMenu(pane: pane)
        XCTAssertTrue(menu.isAvailable)
        for mode in [WireHandoffMode.continue, .review] {
            let model = try XCTUnwrap(menu.sheetModel(for: mode))
            XCTAssertEqual(model.repoPath, "/tmp/remote-project")
            let request = try XCTUnwrap(model.buildRequest())
            XCTAssertEqual(request.sourcePane, pane)
            XCTAssertEqual(request.mode, mode)
            XCTAssertEqual(request.targetPreset, "remote-agent")
        }
    }

    func testHandoffMenuTracksReconnectAndPaneChangesWithoutRemounting() throws {
        let pane = PaneKey("chat-test", 9001)
        let core = Core(disconnectTransport: .init(
            isDirectHost: { _ in false }, disconnect: { _ in },
            disconnectAndWait: { _, _ in }, cleanupHost: { _, _ in }
        ))
        let client = try XCTUnwrap(OpaquePointer(bitPattern: 1))
        core.installConnectedClientForTesting(client, host: pane.host)
        let store = AgentStreamStore.shared
        defer { store.clearPane(pane) }
        store.isConnected = { core.isConnected($0) }
        let sm = SessionManager.shared
        sm.agentStreamCapabilityChecker = { $0 == pane.host }
        var info = try makePaneInfo(id: pane.id, agentKind: "codex")
        info.host = pane.host
        sm.panes[pane] = info

        let menu = AgentChatHandoffMenu(pane: pane)
        var states: [Bool] = []
        let subscription = menu.availability(core: core).sink { states.append($0) }
        defer { subscription.cancel() }
        XCTAssertEqual(states, [true])
        core.disconnectAllAndWait()
        store.clearHost(pane.host)
        XCTAssertEqual(states, [true, false])
        core.installConnectedClientForTesting(client, host: pane.host)
        XCTAssertEqual(states, [true, false, true])

        var inactive = try makePaneInfo(id: pane.id, agentKind: nil)
        inactive.host = pane.host
        sm.panes[pane] = inactive
        store.notePaneInfoUpdated(inactive)
        XCTAssertEqual(states.last, false)
        sm.panes[pane] = info
        store.notePaneInfoUpdated(info)
        XCTAssertEqual(states, [true, false, true, false, true])
    }

    func testHandoffMenuTracksLocalResyncWithoutPaneEvents() throws {
        let pane = PaneKey.local(9001)
        let sm = SessionManager.shared
        sm.agentStreamCapabilityChecker = { _ in true }
        AgentStreamStore.shared.isConnected = { _ in true }
        sm.panes[pane] = try makePaneInfo(id: pane.id, agentKind: nil)
        var states: [Bool] = []
        let subscription = AgentChatHandoffMenu(pane: pane).availability().sink { states.append($0) }
        defer { subscription.cancel() }
        sm.panes = sm.panes.filter { $0.key.isRemote }
        sm.panes[pane] = try makePaneInfo(id: pane.id, agentKind: "codex")
        sm.panes = sm.panes.filter { $0.key.isRemote }
        XCTAssertEqual(states, [false, true, false])
    }

    func testHandoffMenuRechecksSourceBeforeOpeningSheet() throws {
        let pane = PaneKey.local(9001)
        let sm = SessionManager.shared
        sm.panes[pane] = try makePaneInfo(id: pane.id, agentKind: "claude")
        sm.agentStreamCapabilityChecker = { _ in true }
        AgentStreamStore.shared.isConnected = { _ in true }
        let menu = AgentChatHandoffMenu(pane: pane)
        XCTAssertTrue(menu.isAvailable)

        AgentStreamStore.shared.isConnected = { _ in false }
        XCTAssertFalse(menu.isAvailable)
        XCTAssertNil(menu.sheetModel(for: .review))
        AgentStreamStore.shared.isConnected = { _ in true }
        sm.agentStreamCapabilityChecker = { _ in false }
        XCTAssertNil(menu.sheetModel(for: .continue))
        sm.agentStreamCapabilityChecker = { _ in true }
        sm.panes[pane] = try makePaneInfo(id: pane.id, agentKind: nil)
        XCTAssertNil(menu.sheetModel(for: .review))
        sm.panes[pane] = nil
        XCTAssertNil(menu.sheetModel(for: .continue))
    }

    // MARK: 1. Config & Settings

    func testConfigDecodesAgentsDefaultViewAndDefaultsToTerminal() {
        let cfg = AppConfig()
        XCTAssertEqual(cfg.agentDefaultView, .terminal)

        cfg.apply(["config": ["agents": ["default_view": "chat"]]])
        XCTAssertEqual(cfg.agentDefaultView, .chat)

        cfg.apply(["config": ["agents": ["default_view": "terminal"]]])
        XCTAssertEqual(cfg.agentDefaultView, .terminal)

        cfg.apply(["config": ["agents": ["default_view": "unknown_future_mode"]]])
        XCTAssertEqual(cfg.agentDefaultView, .terminal)
    }

    func testSettingsCatalogExposesAgentsDefaultViewAsSegmentedControl() {
        XCTAssertTrue(SettingSegmentedCatalog.supportedKeys.contains("agents.default_view"))
        XCTAssertEqual(AgentDefaultView(rawValue: "terminal"), .terminal)
        XCTAssertEqual(AgentDefaultView(rawValue: "chat"), .chat)
    }

    // MARK: 2. MainMenu & Shortcut Parity

    func testMainMenuIncludesTogglePaneChatShortcut() throws {
        let menu = MainMenu.build()
        let viewItem = try XCTUnwrap(menu.items.first(where: { $0.title == "View" }))
        let viewMenu = try XCTUnwrap(viewItem.submenu)

        let todoId = MainMenu.actionIdentifier("toggle_todo_inspector")
        let chatId = MainMenu.actionIdentifier("toggle_pane_chat")
        guard let todoIdx = viewMenu.items.firstIndex(where: { $0.identifier == todoId }) else {
            return XCTFail("missing toggle_todo_inspector")
        }

        let chatItem = viewMenu.items[todoIdx + 1]
        XCTAssertEqual(chatItem.title, "Show Agent Chat")
        XCTAssertEqual(chatItem.identifier, chatId)
        XCTAssertEqual(chatItem.action, #selector(TerminalWindowController.togglePaneChat(_:)))
        XCTAssertEqual(chatItem.keyEquivalent, "m")
        let expectedMask: NSEvent.ModifierFlags = [.command, .shift]
        XCTAssertEqual(chatItem.keyEquivalentModifierMask, expectedMask)
    }

    // MARK: 3. PaneHeader Toggle Visibility & State

    func testPaneHeaderChatToggleShowsForShellAndSupportedAgentsWithCapability() throws {
        try requireMetal()
        let p1 = PaneKey.local(9001)
        let p2 = PaneKey.local(9002)

        SessionManager.shared.agentStreamCapabilityChecker = { _ in true }
        SessionManager.shared.panes[p1] = try makePaneInfo(id: 9001, agentKind: nil)
        SessionManager.shared.panes[p2] = try makePaneInfo(id: 9002, agentKind: "claude")

        let tab = TabItem(
            root: .split(axis: .horizontal, ratio: 0.5, first: .leaf(p1), second: .leaf(p2)),
            focused: p1,
            zoomed: nil
        )
        let wc = TerminalWindowController(tabs: [tab], selectedIndex: 0, contentSize: NSSize(width: 1000, height: 600))
        let content = tab.content
        content.layoutPanes()
        defer { wc.keySequenceController.teardown(); content.detachAll(); wc.close() }

        let header1 = try XCTUnwrap(content.headerForTesting(p1))
        let header2 = try XCTUnwrap(content.headerForTesting(p2))

        XCTAssertTrue(header1.isChatToggleVisibleForTesting, "Connected plain shell pane with CAP_AGENT_STREAM must show Chat toggle")
        XCTAssertTrue(header2.isChatToggleVisibleForTesting, "Claude + CAP_AGENT_STREAM must show Chat toggle")
        XCTAssertEqual(header2.chatToggleToolTipForTesting, "Show Agent Chat (⇧⌘M)")

        for kind in ["claude", "codex", "pi", "agy", "opencode"] {
            SessionManager.shared.panes[p1] = try makePaneInfo(id: 9001, agentKind: kind)
            header1.update(focused: true)
            XCTAssertTrue(header1.isChatToggleVisibleForTesting, "\(kind) must be recognized")
        }

        SessionManager.shared.panes[p1] = try makePaneInfo(id: 9001, agentKind: "unknown-agent")
        header1.update(focused: true)
        XCTAssertFalse(header1.isChatToggleVisibleForTesting, "Unrecognized agent must hide toggle")

        SessionManager.shared.agentStreamCapabilityChecker = { _ in false }
        header2.update(focused: true)
        XCTAssertFalse(header2.isChatToggleVisibleForTesting, "Missing CAP_AGENT_STREAM must hide toggle")
    }

    // MARK: 4. In-Place TabContentView Swap, Display Link & PTY Bounds

    func testInPlaceSwapPreservesTerminalViewAndFrameAndPausesDisplayLink() throws {
        try requireMetal()
        let p1 = PaneKey.local(9001)
        let p2 = PaneKey.local(9002)

        SessionManager.shared.agentStreamCapabilityChecker = { _ in true }
        AgentStreamStore.shared.hasCapability = { _, cap in cap == "agent-stream" }
        AgentStreamStore.shared.isConnected = { _ in false }
        SessionManager.shared.panes[p1] = try makePaneInfo(id: 9001, agentKind: "claude")
        SessionManager.shared.panes[p2] = try makePaneInfo(id: 9002, agentKind: nil)

        let cfg = AppConfig()
        cfg.paneHeaders = .always
        cfg.sidebarTabs = true
        SessionManager.shared.config = cfg

        let tab = TabItem(
            root: .split(axis: .horizontal, ratio: 0.5, first: .leaf(p1), second: .leaf(p2)),
            focused: p1,
            zoomed: nil
        )
        let wc = TerminalWindowController(tabs: [tab], selectedIndex: 0, contentSize: NSSize(width: 1000, height: 600))
        let content = tab.content
        content.layoutPanes()
        defer { wc.keySequenceController.teardown(); content.detachAll(); wc.close() }

        let tv1 = try XCTUnwrap(content.views[p1])
        let originalFrame = tv1.frame
        XCTAssertFalse(tv1.isHidden)
        XCTAssertFalse(content.isChatActive(p1))

        // Toggle via header button click.
        let header1 = try XCTUnwrap(content.headerForTesting(p1))
        header1.clickChatToggleForTesting()

        XCTAssertTrue(content.isChatActive(p1))
        XCTAssertTrue(tv1.isHidden, "TerminalView must hide while Chat is active")
        XCTAssertTrue(tv1.isFrameLinkPausedForTesting, "Hidden TerminalView display link must pause")
        XCTAssertFalse(tv1.isSubscribedForTesting, "Hidden TerminalView must drop terminal frame subscription")
        XCTAssertIdentical(content.views[p1], tv1, "TerminalView must remain mounted for instant swap back")
        XCTAssertEqual(tv1.frame, originalFrame, "Terminal frame/PTY bounds must remain untouched")

        let chatCtrl = try XCTUnwrap(content.chatController(for: p1))
        XCTAssertFalse(chatCtrl.view.isHidden)
        XCTAssertEqual(chatCtrl.view.frame, originalFrame, "Chat host view must occupy exact terminal frame")
        XCTAssertEqual(header1.chatToggleToolTipForTesting, "Show Terminal (⇧⌘M)")

        // Swap back to Terminal: controller is preserved and hidden rather than torn down.
        header1.clickChatToggleForTesting()
        XCTAssertFalse(content.isChatActive(p1))
        XCTAssertFalse(tv1.isHidden)
        XCTAssertIdentical(content.chatController(for: p1), chatCtrl)
        XCTAssertTrue(chatCtrl.view.isHidden)
        XCTAssertEqual(tv1.frame, originalFrame)
    }

    func testAutoSwapRespectsExplicitTerminalOptOutAndResetsWhenAgentExits() throws {
        try requireMetal()
        let p1 = PaneKey.local(9001)

        SessionManager.shared.agentStreamCapabilityChecker = { _ in true }
        AgentStreamStore.shared.hasCapability = { _, cap in cap == "agent-stream" }
        AgentStreamStore.shared.isConnected = { _ in false }

        let cfg = AppConfig()
        cfg.agentDefaultView = .chat
        cfg.paneHeaders = .always
        SessionManager.shared.config = cfg

        let content = TabContentView(root: .leaf(p1), focused: p1, zoomed: nil)
        content.frame = CGRect(x: 0, y: 0, width: 900, height: 600)
        content.layoutPanes()
        defer { content.detachAll() }

        let agentInfo = try makePaneInfo(id: 9001, agentKind: "codex")
        SessionManager.shared.panes[p1] = agentInfo
        content.syncAgentChatMode(for: p1, info: agentInfo)
        XCTAssertTrue(content.isChatActive(p1), "agentDefaultView == .chat must auto-open Chat on supported agent")

        // User opts back into Terminal explicitly.
        content.togglePaneChat(p1)
        XCTAssertFalse(content.isChatActive(p1))
        XCTAssertTrue(content.explicitTerminalPanes.contains(p1))

        // Further agent info updates must not force user back into Chat.
        content.syncAgentChatMode(for: p1, info: agentInfo)
        XCTAssertFalse(content.isChatActive(p1))

        // Exiting agent back to shell clears explicit opt-out.
        let shellInfo = try makePaneInfo(id: 9001, agentKind: nil)
        SessionManager.shared.panes[p1] = shellInfo
        content.syncAgentChatMode(for: p1, info: shellInfo)
        XCTAssertFalse(content.explicitTerminalPanes.contains(p1))

        // Next agent launch should auto-open Chat again.
        SessionManager.shared.panes[p1] = agentInfo
        content.syncAgentChatMode(for: p1, info: agentInfo)
        XCTAssertTrue(content.isChatActive(p1))

        // And when that agent exits back to shell while in Chat mode, it swaps back to Terminal.
        SessionManager.shared.panes[p1] = shellInfo
        content.syncAgentChatMode(for: p1, info: shellInfo)
        XCTAssertFalse(content.isChatActive(p1))
    }

    func testTerminalDraftSurvivesViewToggleAndClearsOnSessionOrAgentChange() throws {
        let pane = PaneKey.local(9001)
        let manager = SessionManager.shared
        let store = AgentStreamStore.shared
        defer { store.clearPane(pane) }

        manager.agentStreamCapabilityChecker = { _ in true }
        let initial = try makePaneInfo(id: pane.id, agentKind: "agy", sessionId: "session-1")
        manager.panes[pane] = initial

        let first = AgentChatPaneViewModel(pane: pane)
        let attachment = AgentPendingAttachment(
            filename: "shot.png",
            mimeType: "image/png",
            localURL: nil,
            imageData: Data([0x89, 0x50, 0x4E, 0x47]),
            pixelWidth: 1,
            pixelHeight: 1,
            byteCount: 4
        )
        first.composerDraft.draftText = "Unsent draft"
        first.composerDraft.attachments = [attachment]
        first.composerDraft.composerBannerError = "Transient error"

        // Recreating the chat view model (as SplitView does when toggling Chat -> Terminal -> Chat)
        // preserves the unsent draft text and attachments for the same live agent session.
        let reopened = AgentChatPaneViewModel(pane: pane)
        XCTAssertTrue(reopened.composerDraft === first.composerDraft)
        XCTAssertEqual(reopened.composerDraft.draftText, "Unsent draft")
        XCTAssertEqual(reopened.composerDraft.attachments, [attachment])

        // Transient nil session_id on the same agent does not wipe the draft.
        let transientNilSession = try makePaneInfo(id: pane.id, agentKind: "agy", sessionId: nil)
        manager.panes[pane] = transientNilSession
        store.notePaneInfoUpdated(transientNilSession)
        XCTAssertEqual(reopened.composerDraft.draftText, "Unsent draft")
        XCTAssertEqual(reopened.composerDraft.attachments, [attachment])

        // Direct session_id replacement (e.g. /new in the same pane) clears text, attachments, and error.
        let newSession = try makePaneInfo(id: pane.id, agentKind: "agy", sessionId: "session-2")
        manager.panes[pane] = newSession
        store.notePaneInfoUpdated(newSession)
        XCTAssertTrue(reopened.composerDraft.draftText.isEmpty)
        XCTAssertTrue(reopened.composerDraft.attachments.isEmpty)
        XCTAssertNil(reopened.composerDraft.composerBannerError)

        // Switching agent kind also clears any new draft.
        reopened.composerDraft.draftText = "Second draft"
        let switchedKind = try makePaneInfo(id: pane.id, agentKind: "claude", sessionId: "session-3")
        manager.panes[pane] = switchedKind
        store.notePaneInfoUpdated(switchedKind)
        XCTAssertTrue(reopened.composerDraft.draftText.isEmpty)

        // Pane teardown removes the stored draft entry so a future pane starts fresh.
        reopened.composerDraft.draftText = "Before close"
        store.clearPane(pane)
        let afterClose = AgentChatPaneViewModel(pane: pane)
        XCTAssertFalse(afterClose.composerDraft === reopened.composerDraft)
        XCTAssertTrue(afterClose.composerDraft.draftText.isEmpty)
    }

    func testMountedDraftRemainsTrackedAcrossHostDisconnectAndClearsOnReconnectSessionChange() throws {
        let host: HostId = "devbox"
        let pane = PaneKey(host, 42)
        let manager = SessionManager.shared
        let store = AgentStreamStore.shared
        defer {
            store.discardTerminalDrafts(for: host)
            manager.panes.removeValue(forKey: pane)
        }

        func makeRemotePane(agentKind: String?, sessionId: String?) throws -> PaneInfo {
            var json: [String: Any] = [
                "id": pane.id,
                "title": "Remote \(pane.id)",
                "alive": true,
                "cwd": "/srv/repo",
            ]
            if let agentKind {
                var agent: [String: Any] = [
                    "kind": agentKind,
                    "name": agentKind.capitalized,
                    "status": "Idle",
                    "message": "Ready",
                ]
                if let sessionId { agent["session_id"] = sessionId }
                json["agent"] = agent
            }
            return try XCTUnwrap(PaneInfo(json: json, host: host))
        }

        let initial = try makeRemotePane(agentKind: "claude", sessionId: "remote-s1")
        manager.panes[pane] = initial
        let mounted = AgentChatPaneViewModel(pane: pane)
        let att = AgentPendingAttachment(filename: "screen.png", mimeType: "image/png", byteCount: 32)
        mounted.composerDraft.draftText = "Draft before disconnect"
        mounted.composerDraft.attachments = [att]
        let initialGeneration = mounted.composerDraft.generation

        // Transient host disconnect (clearHost) must keep tracking the mounted draft.
        store.clearHost(host)
        XCTAssertTrue(store.terminalComposerDraft(for: pane) === mounted.composerDraft)
        XCTAssertEqual(mounted.composerDraft.draftText, "Draft before disconnect")
        XCTAssertEqual(mounted.composerDraft.generation, initialGeneration)

        // Same-session reconnect preserves draft text, attachments, and generation.
        store.notePaneInfoUpdated(initial)
        XCTAssertEqual(mounted.composerDraft.draftText, "Draft before disconnect")
        XCTAssertEqual(mounted.composerDraft.attachments, [att])
        XCTAssertEqual(mounted.composerDraft.generation, initialGeneration)

        // Disconnect again, then reconnect into a different session on the same pane ID:
        // the still-mounted draft must clear and bump its generation.
        store.clearHost(host)
        let reconnectedNewSession = try makeRemotePane(agentKind: "claude", sessionId: "remote-s2")
        manager.panes[pane] = reconnectedNewSession
        store.notePaneInfoUpdated(reconnectedNewSession)
        XCTAssertTrue(mounted.composerDraft.draftText.isEmpty)
        XCTAssertTrue(mounted.composerDraft.attachments.isEmpty)
        XCTAssertNil(mounted.composerDraft.composerBannerError)
        XCTAssertGreaterThan(mounted.composerDraft.generation, initialGeneration)

        // Permanent host removal while the composer is still mounted clears the draft and bumps
        // its generation, while keeping it tracked so re-adding the same remote name still
        // invalidates future session changes on that mounted composer.
        mounted.composerDraft.draftText = "Removed host draft"
        let beforeRemoveGen = mounted.composerDraft.generation
        store.discardTerminalDrafts(for: host)
        XCTAssertTrue(mounted.composerDraft.draftText.isEmpty)
        XCTAssertGreaterThan(mounted.composerDraft.generation, beforeRemoveGen)
        XCTAssertTrue(store.terminalComposerDraft(for: pane) === mounted.composerDraft)

        // Re-add the same host name with the same PaneKey: seed new session, type a draft, then
        // switch sessions and verify the still-mounted composer clears again.
        let readdedSession1 = try makeRemotePane(agentKind: "claude", sessionId: "readded-s1")
        manager.panes[pane] = readdedSession1
        store.notePaneInfoUpdated(readdedSession1)
        mounted.composerDraft.draftText = "Draft after re-add"
        mounted.composerDraft.attachments = [att]
        let afterReaddGen = mounted.composerDraft.generation

        let readdedSession2 = try makeRemotePane(agentKind: "claude", sessionId: "readded-s2")
        manager.panes[pane] = readdedSession2
        store.notePaneInfoUpdated(readdedSession2)
        XCTAssertTrue(mounted.composerDraft.draftText.isEmpty)
        XCTAssertTrue(mounted.composerDraft.attachments.isEmpty)
        XCTAssertGreaterThan(mounted.composerDraft.generation, afterReaddGen)

        // Once the mounted composer is actually torn down, permanent host removal removes the entry.
        store.unregisterMountedDraftOwner(mounted, for: pane)
        store.discardTerminalDrafts(for: host)
        XCTAssertFalse(store.terminalComposerDraft(for: pane) === mounted.composerDraft)
    }

    func testLocalReconnectReconcilesDraftIdentityBeforeResubscribing() throws {
        let pane = PaneKey.local(9003)
        let manager = SessionManager.shared
        let store = AgentStreamStore.shared
        defer {
            store.clearPane(pane)
            manager.panes.removeValue(forKey: pane)
        }

        let initial = try makePaneInfo(id: pane.id, agentKind: "claude", sessionId: "local-s1")
        manager.panes[pane] = initial
        let mounted = AgentChatPaneViewModel(pane: pane)
        let att = AgentPendingAttachment(filename: "local.png", mimeType: "image/png", byteCount: 16)
        mounted.composerDraft.draftText = "Local draft before daemon restart"
        mounted.composerDraft.attachments = [att]
        let beforeGen = mounted.composerDraft.generation

        // Simulate local daemon disconnect followed by resync with a new session on the same pane ID.
        store.clearHost(localHost)
        let replaced = try makePaneInfo(id: pane.id, agentKind: "claude", sessionId: "local-s2")
        manager.panes[pane] = replaced
        manager.reconcileLocalPaneInfosAfterResync([replaced])

        XCTAssertTrue(mounted.composerDraft.draftText.isEmpty)
        XCTAssertTrue(mounted.composerDraft.attachments.isEmpty)
        XCTAssertGreaterThan(mounted.composerDraft.generation, beforeGen)
    }

    func testLocalReconnectDoesNotActivateOrAcknowledgeUnreadCachedTerminalTab() throws {
        try requireMetal()
        let cachedPane = PaneKey.local(9004)
        let exitedChatPane = PaneKey.local(9005)
        let manager = SessionManager.shared
        let store = AgentStreamStore.shared

        let savedWorkspaces = manager.workspaces
        let cfg = AppConfig()
        cfg.agentDefaultView = .chat
        manager.config = cfg
        manager.agentStreamCapabilityChecker = { _ in true }
        store.hasCapability = { _, cap in cap == "agent-stream" }
        store.isConnected = { _ in true }

        var subscribedPanes: [PaneKey] = []
        store.requestAsync = { obj, host, _, reply in
            if let dict = obj as? [String: Any],
               let payload = (dict["SubscribeAgent"] ?? dict["SubscribeAgentV2"]) as? [String: Any],
               let id = payload["pane"] as? UInt64 {
                subscribedPanes.append(PaneKey(host, id))
            }
            reply(nil)
        }
        store.sendOneWay = { _, _ in }

        let cachedTab = TabItem(root: .leaf(cachedPane), focused: cachedPane, zoomed: nil)
        cachedTab.unread = true
        let exitedChatTab = TabItem(root: .leaf(exitedChatPane), focused: exitedChatPane, zoomed: nil)
        let ws = Workspace(id: 99_904, name: "Cached Background")
        manager.workspaces.append(ws)
        defer {
            ws.invalidateCachedTabs()
            manager.workspaces = savedWorkspaces
            store.clearPane(cachedPane)
            store.clearPane(exitedChatPane)
            manager.panes.removeValue(forKey: cachedPane)
            manager.panes.removeValue(forKey: exitedChatPane)
        }

        // Seed one cached tab in Terminal mode with an unread agent, and another already in Chat
        // mode whose agent has since exited back to a shell.
        let unreadAgent = try makePaneInfo(id: cachedPane.id, agentKind: "claude", status: "NeedsInput", sessionId: "bg-s1")
        let priorAgent = try makePaneInfo(id: exitedChatPane.id, agentKind: "codex", sessionId: "bg-s2")
        manager.panes[cachedPane] = unreadAgent
        manager.panes[exitedChatPane] = priorAgent
        exitedChatTab.content.setChatActive(true, for: exitedChatPane, userInitiated: true)
        subscribedPanes.removeAll()
        ws.parkTabs([cachedTab, exitedChatTab], selected: 0)

        XCTAssertFalse(cachedTab.content.isChatActive(cachedPane))
        XCTAssertTrue(exitedChatTab.content.isChatActive(exitedChatPane))

        // Reconcile after local reconnect: the cached Terminal-mode pane must stay in Terminal
        // mode without subscribing or clearing unread, while the dead Chat view still closes.
        let shellNow = try makePaneInfo(id: exitedChatPane.id, agentKind: nil)
        manager.panes[exitedChatPane] = shellNow
        manager.reconcileLocalPaneInfosAfterResync([unreadAgent, shellNow])

        XCTAssertFalse(cachedTab.content.isChatActive(cachedPane))
        XCTAssertTrue(cachedTab.unread)
        XCTAssertFalse(subscribedPanes.contains(cachedPane))
        XCTAssertFalse(exitedChatTab.content.isChatActive(exitedChatPane))
    }

    func testLocalReconnectSubscribesNewlyActivatedVisiblePaneOnceAndSkipsZoomHiddenPane() throws {
        try requireMetal()
        let zoomedPane = PaneKey.local(9006)
        let hiddenSplitPane = PaneKey.local(9007)
        let manager = SessionManager.shared
        let store = AgentStreamStore.shared

        let cfg = AppConfig()
        cfg.agentDefaultView = .chat
        manager.config = cfg
        manager.agentStreamCapabilityChecker = { _ in true }
        store.hasCapability = { _, cap in cap == "agent-stream" }
        store.isConnected = { _ in true }

        var subscribedPanes: [PaneKey] = []
        store.requestAsync = { obj, host, _, reply in
            if let dict = obj as? [String: Any],
               let payload = (dict["SubscribeAgent"] ?? dict["SubscribeAgentV2"]) as? [String: Any],
               let id = payload["pane"] as? UInt64 {
                subscribedPanes.append(PaneKey(host, id))
            }
            reply(nil)
        }
        store.sendOneWay = { _, _ in }

        let tab = TabItem(
            root: .split(axis: .horizontal, ratio: 0.5, first: .leaf(zoomedPane), second: .leaf(hiddenSplitPane)),
            focused: zoomedPane,
            zoomed: zoomedPane
        )
        let wc = manager.makeController(tabs: [tab], selectedIndex: 0, frame: nil)
        wc.window?.orderFront(nil)
        defer {
            wc.closingWithoutConfirmation = true
            wc.keySequenceController.teardown()
            tab.content.detachAll()
            wc.close()
            store.clearPane(zoomedPane)
            store.clearPane(hiddenSplitPane)
            manager.panes.removeValue(forKey: zoomedPane)
            manager.panes.removeValue(forKey: hiddenSplitPane)
        }

        XCTAssertEqual(wc.window?.isVisible, true)
        XCTAssertTrue(tab.content.visiblePaneIds.contains(zoomedPane))
        XCTAssertFalse(tab.content.visiblePaneIds.contains(hiddenSplitPane))

        // Both panes start in Terminal mode before reconnect; fresh ListPanes reports supported
        // agents on both, with zoomedPane visible and hiddenSplitPane occluded behind the zoom.
        let visibleAgent = try makePaneInfo(id: zoomedPane.id, agentKind: "claude", sessionId: "vis-1")
        let hiddenAgent = try makePaneInfo(id: hiddenSplitPane.id, agentKind: "codex", status: "NeedsInput", sessionId: "hid-1")
        subscribedPanes.removeAll()

        XCTAssertTrue(manager.applyLocalResyncPanes([visibleAgent, hiddenAgent], resubscribeTerminalViews: false))

        // Visible pane auto-activates into Chat and subscribes exactly once (not twice).
        XCTAssertTrue(tab.content.isChatActive(zoomedPane))
        XCTAssertEqual(subscribedPanes.filter { $0 == zoomedPane }.count, 1)

        // Pane hidden behind the zoomed split stays in Terminal mode and receives zero subscribe calls.
        XCTAssertFalse(tab.content.isChatActive(hiddenSplitPane))
        XCTAssertEqual(subscribedPanes.filter { $0 == hiddenSplitPane }.count, 0)

        // Unzooming reveals hiddenSplitPane: deferred Chat mode activates and subscribes exactly
        // once without needing another PaneInfo update.
        tab.content.toggleZoom()
        XCTAssertTrue(tab.content.isChatActive(hiddenSplitPane))
        XCTAssertEqual(subscribedPanes.filter { $0 == hiddenSplitPane }.count, 1)
        XCTAssertEqual(subscribedPanes.filter { $0 == zoomedPane }.count, 1)
    }

    func testImplicitUnzoomOnCloseAndSplitReconcilesDeferredAgentChatMode() throws {
        try requireMetal()
        let zoomedPane = PaneKey.local(9010)
        let hiddenAgentPane = PaneKey.local(9011)
        let splitNewPane = PaneKey.local(9012)
        let manager = SessionManager.shared
        let store = AgentStreamStore.shared

        let cfg = AppConfig()
        cfg.agentDefaultView = .chat
        manager.config = cfg
        manager.agentStreamCapabilityChecker = { _ in true }
        store.hasCapability = { _, cap in cap == "agent-stream" }
        store.isConnected = { _ in true }

        var subscribedPanes: [PaneKey] = []
        store.requestAsync = { obj, host, _, reply in
            if let dict = obj as? [String: Any],
               let payload = (dict["SubscribeAgent"] ?? dict["SubscribeAgentV2"]) as? [String: Any],
               let id = payload["pane"] as? UInt64 {
                subscribedPanes.append(PaneKey(host, id))
            }
            reply(nil)
        }
        store.sendOneWay = { _, _ in }

        let closeTab = TabItem(
            root: .split(axis: .horizontal, ratio: 0.5, first: .leaf(zoomedPane), second: .leaf(hiddenAgentPane)),
            focused: zoomedPane,
            zoomed: zoomedPane
        )
        let wc = manager.makeController(tabs: [closeTab], selectedIndex: 0, frame: nil)
        wc.window?.orderFront(nil)
        defer {
            wc.closingWithoutConfirmation = true
            wc.keySequenceController.teardown()
            closeTab.content.detachAll()
            wc.close()
            for key in [zoomedPane, hiddenAgentPane, splitNewPane] {
                store.clearPane(key)
                manager.panes.removeValue(forKey: key)
            }
        }

        let visibleShell = try makePaneInfo(id: zoomedPane.id, agentKind: nil)
        let hiddenAgent = try makePaneInfo(id: hiddenAgentPane.id, agentKind: "codex", status: "NeedsInput", sessionId: "implicit-1")
        subscribedPanes.removeAll()

        // Reconnect while zoomedPane hides hiddenAgentPane: hiddenAgentPane stays deferred.
        XCTAssertTrue(manager.applyLocalResyncPanes([visibleShell, hiddenAgent], resubscribeTerminalViews: false))
        XCTAssertFalse(closeTab.content.isChatActive(hiddenAgentPane))
        XCTAssertEqual(subscribedPanes.filter { $0 == hiddenAgentPane }.count, 0)

        // Implicit unzoom via splitting the zoomed pane reveals hiddenAgentPane and activates Chat.
        closeTab.content.split(target: zoomedPane, newPane: splitNewPane, direction: .right)
        XCTAssertNil(closeTab.content.zoomedSurface)
        XCTAssertTrue(closeTab.content.isChatActive(hiddenAgentPane))
        XCTAssertEqual(subscribedPanes.filter { $0 == hiddenAgentPane }.count, 1)

        // Reset hiddenAgentPane to Terminal mode, zoom zoomedPane again, reconnect while hidden,
        // and reveal hiddenAgentPane by closing the zoomed sibling (implicit unzoom in removeSurface).
        closeTab.content.setChatActive(false, for: hiddenAgentPane, userInitiated: false)
        closeTab.content.zoom(zoomedPane, true)
        XCTAssertFalse(closeTab.content.visiblePaneIds.contains(hiddenAgentPane))
        subscribedPanes.removeAll()

        let splitShell = try makePaneInfo(id: splitNewPane.id, agentKind: nil)
        let refreshedAgent = try makePaneInfo(id: hiddenAgentPane.id, agentKind: "codex", status: "NeedsInput", sessionId: "implicit-2")
        XCTAssertTrue(manager.applyLocalResyncPanes([visibleShell, splitShell, refreshedAgent], resubscribeTerminalViews: false))
        XCTAssertFalse(closeTab.content.isChatActive(hiddenAgentPane))
        XCTAssertEqual(subscribedPanes.filter { $0 == hiddenAgentPane }.count, 0)

        closeTab.content.remove(pane: zoomedPane)
        XCTAssertNil(closeTab.content.zoomedSurface)
        XCTAssertTrue(closeTab.content.visiblePaneIds.contains(hiddenAgentPane))
        XCTAssertTrue(closeTab.content.isChatActive(hiddenAgentPane))
        XCTAssertEqual(subscribedPanes.filter { $0 == hiddenAgentPane }.count, 1)
    }

    func testStaleQuickLookMediaFetchIsDiscardedAfterSessionReset() async throws {
        let pane = PaneKey.local(9013)
        let manager = SessionManager.shared
        let store = AgentStreamStore.shared
        defer {
            store.cleanupQLTempFiles(for: pane)
            store.clearPane(pane)
            manager.panes.removeValue(forKey: pane)
        }

        let s1 = try makePaneInfo(id: pane.id, agentKind: "claude", sessionId: "ql-s1")
        manager.panes[pane] = s1
        store.notePaneInfoUpdated(s1)

        let controller = AgentChatPaneController(
            pane: pane,
            composerDraft: store.terminalComposerDraft(for: pane),
            onSwitchToTerminal: {},
            onFocusPane: {}
        )
        defer { controller.teardown() }

        let media = AgentMediaRef.inline(
            id: "ql-img-1",
            mime: "image/png",
            width: 4,
            height: 4,
            byteLen: 16,
            alt: "diagram.png"
        )
        let validPNG = Data([0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A])

        actor FetchGate {
            private var startedContinuation: CheckedContinuation<Void, Never>?
            private var releaseContinuation: CheckedContinuation<Void, Never>?
            private var started = false
            private var released = false

            func waitForRelease() async {
                started = true
                startedContinuation?.resume()
                startedContinuation = nil
                if !released {
                    await withCheckedContinuation { cont in
                        releaseContinuation = cont
                    }
                }
            }

            func waitUntilStarted() async {
                if started { return }
                await withCheckedContinuation { cont in
                    startedContinuation = cont
                }
            }

            func release() {
                released = true
                releaseContinuation?.resume()
                releaseContinuation = nil
            }
        }

        let successGate = FetchGate()
        let errorGate = FetchGate()
        var presented: [(URL, Bool)] = []

        let staleSuccessTask = controller.presentQuickLook(
            for: media,
            loadOriginalData: {
                await successGate.waitForRelease()
                return AgentMediaLoader.LoadedMedia(data: validPNG, mimeType: "image/png", diskURL: nil)
            },
            presentURL: { url, isTemp in
                presented.append((url, isTemp))
            }
        )
        let staleErrorTask = controller.presentQuickLook(
            for: media,
            loadOriginalData: {
                await errorGate.waitForRelease()
                throw URLError(.cannotLoadFromNetwork)
            },
            presentURL: { url, isTemp in
                presented.append((url, isTemp))
            }
        )

        await successGate.waitUntilStarted()
        await errorGate.waitUntilStarted()

        // Advance to a new agent session while both fetches are in flight.
        let s2 = try makePaneInfo(id: pane.id, agentKind: "claude", sessionId: "ql-s2")
        manager.panes[pane] = s2
        store.notePaneInfoUpdated(s2)

        await successGate.release()
        await errorGate.release()
        await staleSuccessTask?.value
        await staleErrorTask?.value

        // Neither the stale success nor the stale error from session 1 may present Quick Look or
        // surface an error banner in session 2.
        XCTAssertTrue(presented.isEmpty)
        XCTAssertNil(controller.viewModel.composerDraft.composerBannerError)

        // A current-generation fetch in session 2 still materializes and presents normally.
        let freshTask = controller.presentQuickLook(
            for: media,
            loadOriginalData: {
                AgentMediaLoader.LoadedMedia(data: validPNG, mimeType: "image/png", diskURL: nil)
            },
            presentURL: { url, isTemp in
                presented.append((url, isTemp))
            }
        )
        await freshTask?.value

        XCTAssertEqual(presented.count, 1)
        XCTAssertEqual(presented.first?.1, true)
        if let tempURL = presented.first?.0 {
            XCTAssertTrue(FileManager.default.fileExists(atPath: tempURL.path))
            store.cleanupQLTempFiles(for: pane)
            XCTAssertFalse(FileManager.default.fileExists(atPath: tempURL.path))
        }
    }

    func testSnapshotBeforePruningVanishedTabAvoidsDoubleSubscribingPromotedTab() throws {
        try requireMetal()
        let vanishedPane = PaneKey.local(9008)
        let promotedPane = PaneKey.local(9009)
        let manager = SessionManager.shared
        let store = AgentStreamStore.shared

        let cfg = AppConfig()
        cfg.agentDefaultView = .chat
        cfg.sidebarTabs = true
        manager.config = cfg
        manager.agentStreamCapabilityChecker = { _ in true }
        store.hasCapability = { _, cap in cap == "agent-stream" }
        store.isConnected = { _ in true }

        var subscribedPanes: [PaneKey] = []
        store.requestAsync = { obj, host, _, reply in
            if let dict = obj as? [String: Any],
               let payload = (dict["SubscribeAgent"] ?? dict["SubscribeAgentV2"]) as? [String: Any],
               let id = payload["pane"] as? UInt64 {
                subscribedPanes.append(PaneKey(host, id))
            }
            reply(nil)
        }
        store.sendOneWay = { _, _ in }

        let vanishedTab = TabItem(root: .leaf(vanishedPane), focused: vanishedPane, zoomed: nil)
        let siblingTab = TabItem(root: .leaf(promotedPane), focused: promotedPane, zoomed: nil)
        let wc = manager.makeController(tabs: [vanishedTab, siblingTab], selectedIndex: 0, frame: nil)
        wc.window?.orderFront(nil)
        defer {
            wc.closingWithoutConfirmation = true
            wc.keySequenceController.teardown()
            vanishedTab.content.detachAll()
            siblingTab.content.detachAll()
            wc.close()
            store.clearPane(vanishedPane)
            store.clearPane(promotedPane)
            manager.panes.removeValue(forKey: vanishedPane)
            manager.panes.removeValue(forKey: promotedPane)
        }

        let siblingAgent = try makePaneInfo(id: promotedPane.id, agentKind: "claude", sessionId: "sib-1")
        subscribedPanes.removeAll()

        // Exercise the production local-resync sequence directly (snapshot -> prune vanished tabs
        // -> reconcile -> resubscribe surviving chats) so moving the snapshot below removal breaks
        // this test immediately.
        XCTAssertTrue(manager.applyLocalResyncPanes([siblingAgent], resubscribeTerminalViews: false))

        XCTAssertTrue(siblingTab.content.isChatActive(promotedPane))
        XCTAssertEqual(subscribedPanes.filter { $0 == promotedPane }.count, 1)
    }

    func testStaleComposerCallbacksAreRejectedAfterSessionReset() async throws {
        @MainActor final class DeferredOpenPresenter: FilePanelPresenting {
            var pendingCompletion: (@MainActor ([URL]?) -> Void)?
            func presentOpen(
                options: FilePanelService.OpenOptions,
                mode: FilePanelService.PresentationMode,
                completion: @escaping @MainActor ([URL]?) -> Void
            ) {
                pendingCompletion = completion
            }
            func presentSave(
                options: FilePanelService.SaveOptions,
                mode: FilePanelService.PresentationMode,
                completion: @escaping @MainActor (URL?) -> Void
            ) {
                completion(nil)
            }
        }

        final class LockedCounter: @unchecked Sendable {
            private let lock = NSLock()
            private var value = 0
            func increment() {
                lock.lock()
                value += 1
                lock.unlock()
            }
            var count: Int {
                lock.lock()
                defer { lock.unlock() }
                return value
            }
        }

        let pane = PaneKey.local(9002)
        let manager = SessionManager.shared
        let store = AgentStreamStore.shared
        defer {
            store.clearPane(pane)
            manager.panes.removeValue(forKey: pane)
        }

        manager.panes[pane] = try makePaneInfo(id: pane.id, agentKind: "codex", sessionId: "s1")
        let vm = AgentChatPaneViewModel(pane: pane)
        let draft = vm.composerDraft
        let startGen = draft.generation

        // Recreating the view model on the same session preserves generation and draft.
        draft.draftText = "Keep across toggle"
        let toggled = AgentChatPaneViewModel(pane: pane)
        XCTAssertTrue(toggled.composerDraft === draft)
        XCTAssertEqual(toggled.composerDraft.generation, startGen)
        XCTAssertEqual(toggled.composerDraft.draftText, "Keep across toggle")

        let presenter = DeferredOpenPresenter()
        let fileService = FilePanelService(presenter: presenter, keyWindowProvider: { nil })
        var reportedErrors: [String] = []
        let pickerLoadCount = LockedCounter()
        var stalePickerFinished = false
        var stalePickerTasks: [Task<Void, Never>] = []
        ComposerDraftState.presentImageFilePicker(
            for: draft,
            using: fileService,
            fileLoader: { url in
                pickerLoadCount.increment()
                return AgentChatAttachmentBuilder.loadFileAttachment(at: url)
            },
            onError: { reportedErrors.append($0) },
            onFinished: { tasks in
                stalePickerFinished = true
                stalePickerTasks = tasks
            }
        )
        XCTAssertNotNil(presenter.pendingCompletion)

        // Build a valid PNG fixture + invalid inputs so both .success and .failure branches execute.
        let tmpDir = FileManager.default.temporaryDirectory
            .appendingPathComponent("thurm-stale-attach-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: tmpDir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: tmpDir) }
        let cs = CGColorSpaceCreateDeviceRGB()
        let ctx = try XCTUnwrap(CGContext(
            data: nil,
            width: 4,
            height: 4,
            bitsPerComponent: 8,
            bytesPerRow: 16,
            space: cs,
            bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue
        ))
        let cgImage = try XCTUnwrap(ctx.makeImage())
        let rep = NSBitmapImageRep(cgImage: cgImage)
        let validPNG = try XCTUnwrap(rep.representation(using: .png, properties: [:]))
        let validURL = tmpDir.appendingPathComponent("valid.png")
        try validPNG.write(to: validURL)
        let missingURL = tmpDir.appendingPathComponent("missing.png")

        // Gate every detached loader so all callbacks are guaranteed in-flight across the session reset.
        let releaseGate = DispatchSemaphore(value: 0)
        let attachTasks = ComposerDraftState.attach(
            dataList: [validPNG, Data([0x00, 0x01, 0x02])],
            urls: [validURL, missingURL],
            to: draft,
            fileLoader: { url in
                releaseGate.wait()
                return AgentChatAttachmentBuilder.loadFileAttachment(at: url)
            },
            memoryLoader: { data, name in
                releaseGate.wait()
                return AgentChatAttachmentBuilder.loadMemoryAttachment(data: data, filename: name)
            },
            onError: { reportedErrors.append($0) }
        )
        XCTAssertEqual(attachTasks.count, 4)

        // Also kick off drag-and-drop providers (file URL + PNG image) before the session reset.
        let fileProvider = NSItemProvider()
        fileProvider.registerDataRepresentation(forTypeIdentifier: UTType.fileURL.identifier, visibility: .all) { completion in
            DispatchQueue.global().async {
                releaseGate.wait()
                completion(validURL.dataRepresentation, nil)
            }
            return nil
        }
        let imageProvider = NSItemProvider()
        imageProvider.registerDataRepresentation(forTypeIdentifier: UTType.png.identifier, visibility: .all) { completion in
            DispatchQueue.global().async {
                releaseGate.wait()
                completion(validPNG, nil)
            }
            return nil
        }
        var dropFinishedCount = 0
        var dropContinuation: CheckedContinuation<Void, Never>?
        let dropAccepted = ComposerDraftState.handleDropProviders(
            [fileProvider, imageProvider],
            for: draft,
            onError: { reportedErrors.append($0) },
            onProviderFinished: {
                dropFinishedCount += 1
                if dropFinishedCount == 2 {
                    dropContinuation?.resume()
                    dropContinuation = nil
                }
            }
        )
        XCTAssertTrue(dropAccepted)

        // Trigger a session reset before any async callback finishes.
        let nextSession = try makePaneInfo(id: pane.id, agentKind: "codex", sessionId: "s2")
        manager.panes[pane] = nextSession
        store.notePaneInfoUpdated(nextSession)
        XCTAssertGreaterThan(draft.generation, startGen)
        XCTAssertTrue(draft.draftText.isEmpty)

        // Complete the deferred file picker after the reset and verify it never starts decoding.
        presenter.pendingCompletion?([validURL])
        XCTAssertTrue(stalePickerFinished)
        XCTAssertTrue(stalePickerTasks.isEmpty)
        XCTAssertEqual(pickerLoadCount.count, 0)

        // Release all 6 blocked background loaders (4 attach + 2 drop) and deterministically await every completion.
        for _ in 0..<6 { releaseGate.signal() }
        for task in attachTasks { await task.value }
        if dropFinishedCount < 2 {
            await withCheckedContinuation { (cont: CheckedContinuation<Void, Never>) in
                if dropFinishedCount >= 2 {
                    cont.resume()
                } else {
                    dropContinuation = cont
                }
            }
        }
        XCTAssertEqual(dropFinishedCount, 2)

        // Attempt stale failed-send restoration from the previous generation.
        let staleAtt = AgentPendingAttachment(filename: "old.png", mimeType: "image/png", byteCount: 16)
        draft.restoreFailedSend(
            text: "Old session message",
            attachments: [staleAtt],
            errorMessage: "Old session failure",
            expectedGeneration: startGen
        )

        XCTAssertTrue(draft.draftText.isEmpty)
        XCTAssertTrue(draft.attachments.isEmpty)
        XCTAssertNil(draft.composerBannerError)
        XCTAssertTrue(reportedErrors.isEmpty)

        // Current-generation file picker selection DOES invoke the loader and attach the image.
        var currentPickerTasks: [Task<Void, Never>] = []
        ComposerDraftState.presentImageFilePicker(
            for: draft,
            using: fileService,
            fileLoader: { url in
                pickerLoadCount.increment()
                return AgentChatAttachmentBuilder.loadFileAttachment(at: url)
            },
            onError: { reportedErrors.append($0) },
            onFinished: { currentPickerTasks = $0 }
        )
        presenter.pendingCompletion?([validURL])
        XCTAssertEqual(currentPickerTasks.count, 1)
        for task in currentPickerTasks { await task.value }
        XCTAssertEqual(pickerLoadCount.count, 1)
        XCTAssertEqual(draft.attachments.count, 1)
        draft.attachments.removeAll()

        // Current-generation failed-send restoration still works normally.
        let currentGen = draft.generation
        draft.restoreFailedSend(
            text: "Current session message",
            attachments: [staleAtt],
            errorMessage: "Current error",
            expectedGeneration: currentGen
        )
        XCTAssertEqual(draft.draftText, "Current session message")
        XCTAssertEqual(draft.attachments, [staleAtt])
        XCTAssertEqual(draft.composerBannerError, "Current error")
    }

    func testHiddenHeadersModeShowsFloatingTerminalEscapePill() throws {
        try requireMetal()
        let p1 = PaneKey.local(9001)
        let p2 = PaneKey.local(9002)

        SessionManager.shared.agentStreamCapabilityChecker = { _ in true }
        AgentStreamStore.shared.hasCapability = { _, cap in cap == "agent-stream" }
        AgentStreamStore.shared.isConnected = { _ in false }
        SessionManager.shared.panes[p1] = try makePaneInfo(id: 9001, agentKind: "claude")
        SessionManager.shared.panes[p2] = try makePaneInfo(id: 9002, agentKind: nil)

        let cfg = AppConfig()
        cfg.paneHeaders = .hidden
        SessionManager.shared.config = cfg

        let tab = TabItem(
            root: .split(axis: .horizontal, ratio: 0.5, first: .leaf(p1), second: .leaf(p2)),
            focused: p1,
            zoomed: nil
        )
        let wc = TerminalWindowController(tabs: [tab], selectedIndex: 0, contentSize: NSSize(width: 1000, height: 600))
        let content = tab.content
        content.layoutPanes()
        defer { wc.keySequenceController.teardown(); content.detachAll(); wc.close() }

        content.setChatActive(true, for: p1, userInitiated: true)
        let ctrl = try XCTUnwrap(content.chatController(for: p1))
        XCTAssertTrue(ctrl.viewModel.showsFloatingTerminalPill, "Hidden headers must expose floating Terminal escape pill")

        ctrl.onSwitchToTerminal()
        XCTAssertFalse(content.isChatActive(p1))
    }

    func testRemovingChatPaneTearsDownController() throws {
        try requireMetal()
        let p1 = PaneKey.local(9001)
        let p2 = PaneKey.local(9002)

        SessionManager.shared.agentStreamCapabilityChecker = { _ in true }
        AgentStreamStore.shared.hasCapability = { _, cap in cap == "agent-stream" }
        AgentStreamStore.shared.isConnected = { _ in false }
        SessionManager.shared.panes[p1] = try makePaneInfo(id: 9001, agentKind: "claude")

        let tab = TabItem(
            root: .split(axis: .horizontal, ratio: 0.5, first: .leaf(p1), second: .leaf(p2)),
            focused: p1,
            zoomed: nil
        )
        let wc = TerminalWindowController(tabs: [tab], selectedIndex: 0, contentSize: NSSize(width: 1000, height: 600))
        let content = tab.content
        content.layoutPanes()
        defer { wc.keySequenceController.teardown(); content.detachAll(); wc.close() }

        content.setChatActive(true, for: p1, userInitiated: true)
        XCTAssertNotNil(content.chatController(for: p1))

        content.remove(pane: p1)
        XCTAssertFalse(content.isChatActive(p1))
        XCTAssertNil(content.chatController(for: p1))
    }

    // MARK: 5. WindowController Find Routing & Menu Validation

    func testWindowControllerRoutesFindAndValidatesTogglePaneChat() throws {
        try requireMetal()
        let p1 = PaneKey.local(9001)

        SessionManager.shared.agentStreamCapabilityChecker = { _ in true }
        AgentStreamStore.shared.hasCapability = { _, cap in cap == "agent-stream" }
        AgentStreamStore.shared.isConnected = { _ in false }
        SessionManager.shared.panes[p1] = try makePaneInfo(id: 9001, agentKind: "claude")

        let stream = AgentStreamStore.shared.stream(for: p1)
        stream.applySnapshot(
            AgentStreamSnapshot(
                pane: p1.id,
                supported: true,
                agentKind: "claude",
                sessionId: "sess-1",
                items: [
                    AgentItem(seq: 1, timestampMs: 1000, kind: .user(text: "Inspect allocator needle")),
                    AgentItem(seq: 2, timestampMs: 1001, kind: .assistant(text: "Found needle in slab.rs.")),
                    AgentItem(seq: 3, timestampMs: 1002, kind: .toolResult(callId: "c1", name: "grep", output: "another needle in pool.rs", isError: false, truncated: false)),
                ],
                hasMore: false,
                totalItems: 3
            ),
            prepend: false
        )

        let tab = TabItem(root: .leaf(p1), focused: p1, zoomed: nil)
        let wc = TerminalWindowController(tabs: [tab], selectedIndex: 0, contentSize: NSSize(width: 960, height: 640))
        defer { wc.keySequenceController.teardown(); tab.content.detachAll(); wc.close() }

        let chatMenuItem = NSMenuItem(
            title: "Show Agent Chat",
            action: #selector(TerminalWindowController.togglePaneChat(_:)),
            keyEquivalent: "m"
        )
        XCTAssertTrue(wc.validateMenuItem(chatMenuItem))
        XCTAssertEqual(chatMenuItem.title, "Show Agent Chat")

        wc.togglePaneChat(nil)
        XCTAssertTrue(tab.content.isChatActive(p1))
        XCTAssertTrue(wc.validateMenuItem(chatMenuItem))
        XCTAssertEqual(chatMenuItem.title, "Show Terminal")

        let copyModeItem = NSMenuItem(
            title: "Enter Copy Mode",
            action: #selector(TerminalWindowController.enterCopyMode(_:)),
            keyEquivalent: ""
        )
        XCTAssertFalse(wc.validateMenuItem(copyModeItem), "Copy mode is disabled while Chat view is active")

        wc.showFind(nil)
        let chatCtrl = try XCTUnwrap(tab.content.chatController(for: p1))
        XCTAssertTrue(chatCtrl.viewModel.isFindVisible, "⌘F in Chat mode must open in-chat Find bar")
        XCTAssertNil(tab.content.findBar?.window, "Terminal FindBar should not open while Chat mode is active")

        let matches = AgentChatSearchMatcher.matchingItemIDs(query: "needle", in: stream.displayItems)
        XCTAssertGreaterThanOrEqual(matches.count, 2)
        chatCtrl.viewModel.findQuery = "needle"
        chatCtrl.viewModel.updateFindMatches(in: stream.displayItems)
        XCTAssertEqual(chatCtrl.viewModel.findMatches, matches)
        XCTAssertEqual(chatCtrl.viewModel.activeFindMatchIndex, 0)
        wc.findNext(nil)
        XCTAssertEqual(chatCtrl.viewModel.activeFindMatchIndex, 1)
        wc.findPrevious(nil)
        XCTAssertEqual(chatCtrl.viewModel.activeFindMatchIndex, 0)
    }

    // MARK: 6. Composer Key Policy, Paste Collapse, Smart Paths & Store

    func testComposerKeyPolicyEnterShiftEnterIMEAndAutocomplete() {
        // Plain Enter sends when IME & autocomplete are inactive.
        XCTAssertEqual(
            AgentChatComposerKeyPolicy.action(
                keyCode: 0x24,
                modifiers: [],
                hasMarkedText: false,
                isAutocompleteOpen: false
            ),
            .send
        )
        // Numpad Enter also sends.
        XCTAssertEqual(
            AgentChatComposerKeyPolicy.action(
                keyCode: 0x4C,
                modifiers: [],
                hasMarkedText: false,
                isAutocompleteOpen: false
            ),
            .send
        )
        // Shift+Enter inserts newline.
        XCTAssertEqual(
            AgentChatComposerKeyPolicy.action(
                keyCode: 0x24,
                modifiers: [.shift],
                hasMarkedText: false,
                isAutocompleteOpen: false
            ),
            .insertNewline
        )
        // Option+Enter passes to AppKit instead of sending.
        XCTAssertEqual(
            AgentChatComposerKeyPolicy.action(
                keyCode: 0x24,
                modifiers: [.option],
                hasMarkedText: false,
                isAutocompleteOpen: false
            ),
            .passToAppKit
        )
        // Active IME marked text (`hasMarkedText == true`) MUST NOT send!
        XCTAssertEqual(
            AgentChatComposerKeyPolicy.action(
                keyCode: 0x24,
                modifiers: [],
                hasMarkedText: true,
                isAutocompleteOpen: false
            ),
            .passToAppKit
        )
        // Open autocomplete popover intercepts Enter/Tab/Arrows/Escape.
        XCTAssertEqual(
            AgentChatComposerKeyPolicy.action(
                keyCode: 0x24,
                modifiers: [],
                hasMarkedText: false,
                isAutocompleteOpen: true
            ),
            .acceptAutocomplete
        )
        XCTAssertEqual(
            AgentChatComposerKeyPolicy.action(
                keyCode: 0x30,
                modifiers: [],
                hasMarkedText: false,
                isAutocompleteOpen: true
            ),
            .acceptAutocomplete
        )
        XCTAssertEqual(
            AgentChatComposerKeyPolicy.action(
                keyCode: 0x7E,
                modifiers: [],
                hasMarkedText: false,
                isAutocompleteOpen: true
            ),
            .moveAutocompleteUp
        )
        XCTAssertEqual(
            AgentChatComposerKeyPolicy.action(
                keyCode: 0x7D,
                modifiers: [],
                hasMarkedText: false,
                isAutocompleteOpen: true
            ),
            .moveAutocompleteDown
        )
        XCTAssertEqual(
            AgentChatComposerKeyPolicy.action(
                keyCode: 0x35,
                modifiers: [],
                hasMarkedText: false,
                isAutocompleteOpen: true
            ),
            .dismissAutocomplete
        )
    }

    func testLongUserPasteAutoCollapsesAboveThresholds() {
        let shortText = "line1\nline2\nline3"
        XCTAssertFalse(AgentUserPasteCollapsePolicy.shouldCollapse(shortText))
        XCTAssertEqual(AgentUserPasteCollapsePolicy.lineCount(shortText), 3)

        let nineLines = (1...9).map { "row \($0)" }.joined(separator: "\n")
        XCTAssertTrue(AgentUserPasteCollapsePolicy.shouldCollapse(nineLines))
        XCTAssertEqual(AgentUserPasteCollapsePolicy.lineCount(nineLines), 9)

        let longLine = String(repeating: "a", count: 601)
        XCTAssertTrue(AgentUserPasteCollapsePolicy.shouldCollapse(longLine))
    }

    func testSmartFileScannerFindsPathsWithLineAndColumnAndSkipsURLs() {
        let sample = "Check macos/Sources/Thurm/PaneHeader.swift:42:5 and https://example.com/a/b.swift:12 plus crates/thurm-ffi/src/lib.rs."
        let matches = AgentSmartFileScanner.matches(in: sample)
        XCTAssertEqual(matches.map(\.path), [
            "macos/Sources/Thurm/PaneHeader.swift",
            "crates/thurm-ffi/src/lib.rs",
        ])
        XCTAssertEqual(matches.first?.line, 42)
        XCTAssertEqual(matches.first?.column, 5)
    }

    func testAgentStreamStoreComposesAttachmentPromptAndQueuesSafely() {
        let composed = AgentStreamStore.composePromptText(
            text: "Inspect this screenshot",
            attachmentPaths: ["/tmp/dir with spaces/shot.png", "/tmp/clean.png"]
        )
        XCTAssertTrue(composed.contains("/tmp/dir\\ with\\ spaces/shot.png"))
        XCTAssertTrue(composed.contains("/tmp/clean.png"))
        XCTAssertTrue(composed.hasSuffix("\n\nInspect this screenshot"))

        let pane = PaneKey.local(9003)
        AgentStreamStore.shared.queuePrompt(pane: pane, text: "Next task", attachments: [])
        XCTAssertEqual(AgentStreamStore.shared.queuedPrompts[pane]?.text, "Next task")

        let taken = AgentStreamStore.shared.takeQueuedPromptForEditing(for: pane)
        XCTAssertEqual(taken?.text, "Next task")
        XCTAssertNil(AgentStreamStore.shared.queuedPrompts[pane])
    }

    // MARK: 7. Gate 2 Regression Tests (B1 Subscribe/Unsubscribe, B2 Media Matching, B3 Shell Escape Guard)

    func testInPlaceSwapTriggersSubscribeAndUnsubscribeAndMarksInteraction() throws {
        try requireMetal()
        let p1 = PaneKey.local(9001)
        let p2 = PaneKey.local(9002)

        var requestsSent: [String] = []
        var oneWaySent: [String] = []

        SessionManager.shared.agentStreamCapabilityChecker = { _ in true }
        AgentStreamStore.shared.hasCapability = { _, cap in
            cap == "agent-stream" || cap == "agent-media"
        }
        AgentStreamStore.shared.isConnected = { _ in true }
        AgentStreamStore.shared.requestAsync = { obj, _, _, completion in
            if let dict = obj as? [String: Any], let key = dict.keys.first {
                requestsSent.append(key)
            }
            completion(nil)
        }
        AgentStreamStore.shared.sendOneWay = { obj, _ in
            if let dict = obj as? [String: Any], let key = dict.keys.first {
                oneWaySent.append(key)
            }
        }
        SessionManager.shared.panes[p1] = try makePaneInfo(id: 9001, agentKind: "claude")
        SessionManager.shared.panes[p2] = try makePaneInfo(id: 9002, agentKind: nil)

        let tab = TabItem(
            root: .split(axis: .horizontal, ratio: 0.5, first: .leaf(p1), second: .leaf(p2)),
            focused: p1,
            zoomed: nil
        )
        let wc = TerminalWindowController(tabs: [tab], selectedIndex: 0, contentSize: NSSize(width: 960, height: 640))
        defer { wc.keySequenceController.teardown(); tab.content.detachAll(); wc.close() }

        tab.content.setChatActive(true, for: p1, userInitiated: true)
        XCTAssertTrue(requestsSent.contains("SubscribeAgentV2"), "Entering Chat must subscribe to agent stream")

        tab.content.setChatActive(false, for: p1, userInitiated: true)
        XCTAssertTrue(oneWaySent.contains("UnsubscribeAgent"), "Exiting Chat must unsubscribe from agent stream")
    }

    func testMarkdownImageMatchesV2WireAttachmentsAndExtraAttachments() async throws {
        let hexID1 = String(repeating: "a", count: 64)
        let hexID2 = String(repeating: "b", count: 64)
        let wirePath = AgentMediaRef.path(
            id: hexID1,
            path: "/tmp/repo/out/chart.png",
            cwd: "/tmp/repo",
            mime: "image/png",
            alt: "chart"
        )
        let wireInline = AgentMediaRef.inline(
            id: hexID2,
            mime: "image/png",
            width: 32,
            height: 32,
            byteLen: 128,
            alt: "extra"
        )

        let matched = AgentMediaRef.matchingAttachment(
            forMarkdownSource: "./out/chart.png",
            in: [wirePath, wireInline]
        )
        XCTAssertEqual(matched, wirePath)
        XCTAssertEqual(matched?.mediaID, hexID1)

        let extras = AgentMediaRef.unmatchedAttachments(
            notReferencedIn: ["./out/chart.png"],
            from: [wirePath, wireInline]
        )
        XCTAssertEqual(extras, [wireInline])

        // Synthesized V1 fallback IDs ("md-<sha256>") must NOT be passed to ReadAgentMedia RPC.
        let p1 = PaneKey.local(9001)
        var mediaRPCCalls: [String] = []
        AgentStreamStore.shared.hasCapability = { _, cap in
            cap == "agent-stream" || cap == "agent-media"
        }
        AgentStreamStore.shared.readAgentMediaAll = { _, _, id in
            mediaRPCCalls.append(id)
            throw AgentMediaError.fetchFailed("should not reach RPC for synthesized id")
        }

        let syntheticRef = AgentMediaRef.path(
            id: "md-\(AgentMediaRef.deterministicDigest("/nonexistent/chart.png"))",
            path: "/nonexistent/chart.png",
            cwd: "/tmp",
            mime: "image/png",
            alt: nil
        )
        let fetcher = AgentStreamStore.shared.mediaFetcher(for: p1)
        _ = try? await fetcher(p1.id, syntheticRef)
        XCTAssertTrue(mediaRPCCalls.isEmpty, "Non-hex fallback IDs must skip ReadAgentMedia RPC")
    }

    func testOpenInEditorSplitAndComposePromptRejectControlAndFormatScalars() {
        var dispatched: [(PaneKey, String, String)] = []
        AgentMacFileMenuBuilder.editorInputDispatcher = { pane, esc, cmd in
            dispatched.append((pane, esc, cmd))
        }
        let targetPane = PaneKey.local(9001)

        AgentMacFileMenuBuilder.openInEditorSplit(editorPane: targetPane, path: "src/main.rs", line: nil)
        AgentMacFileMenuBuilder.openInEditorSplit(editorPane: targetPane, path: "src/my file.rs", line: 42)
        XCTAssertEqual(dispatched.count, 2)
        XCTAssertEqual(dispatched[0].2, ":e src/main.rs\r")
        XCTAssertEqual(dispatched[1].2, ":e +42 src/my\\ file.rs\r")

        // Unsafe scalars MUST be rejected completely (never pasted raw).
        AgentMacFileMenuBuilder.openInEditorSplit(editorPane: targetPane, path: "src/a.rs\n:!rm -rf /", line: nil)
        AgentMacFileMenuBuilder.openInEditorSplit(editorPane: targetPane, path: "src/a\u{0600}.rs", line: 10)
        AgentMacFileMenuBuilder.openInEditorSplit(editorPane: targetPane, path: "src/a\u{2028}.rs", line: nil)
        XCTAssertEqual(dispatched.count, 2, "Control and format scalars must never pass through openInEditorSplit")

        let composed = AgentStreamStore.composePromptText(
            text: "Review clean path only",
            attachmentPaths: ["/tmp/evil\ncommand.png", "/tmp/bidi\u{0600}.png", "/tmp/good.png"]
        )
        XCTAssertFalse(composed.contains("evil"))
        XCTAssertFalse(composed.contains("bidi"))
        XCTAssertTrue(composed.contains("/tmp/good.png"))
    }

    // MARK: 8. Kritika PR #621 Regression Tests

    func testQueuedPromptOnlyDrainsOnIdleOrDoneWithoutPermission() throws {
        let p1 = PaneKey.local(9001)
        var submittedTexts: [String] = []

        AgentStreamStore.shared.isConnected = { _ in true }
        AgentStreamStore.shared.requestAsync = { obj, _, _, completion in
            if let dict = obj as? [String: Any],
               let payload = dict["AgentPrompt"] as? [String: Any],
               let text = payload["text"] as? String {
                submittedTexts.append(text)
                completion(["AgentPrompt": "Submitted"])
                return
            }
            completion(nil)
        }

        AgentStreamStore.shared.queuePrompt(pane: p1, text: "Queued follow-up", attachments: [])
        XCTAssertEqual(AgentStreamStore.shared.queuedPrompts[p1]?.text, "Queued follow-up")

        // Must NOT drain while waiting for input, pending permission, working, or exited to shell.
        AgentStreamStore.shared.notePaneInfoUpdated(try makePaneInfo(id: 9001, agentKind: "claude", status: "Working"))
        AgentStreamStore.shared.notePaneInfoUpdated(try makePaneInfo(id: 9001, agentKind: "claude", status: "NeedsInput"))
        AgentStreamStore.shared.notePaneInfoUpdated(try makePaneInfo(id: 9001, agentKind: "claude", status: "Idle", permission: 77))
        AgentStreamStore.shared.notePaneInfoUpdated(try makePaneInfo(id: 9001, agentKind: nil))
        XCTAssertTrue(submittedTexts.isEmpty)
        XCTAssertNotNil(AgentStreamStore.shared.queuedPrompts[p1])

        // Drains cleanly once Idle with permission == nil.
        AgentStreamStore.shared.notePaneInfoUpdated(try makePaneInfo(id: 9001, agentKind: "claude", status: "Idle", permission: nil))
        XCTAssertEqual(submittedTexts, ["Queued follow-up"])
        XCTAssertNil(AgentStreamStore.shared.queuedPrompts[p1])

        // Also drains cleanly on Done with permission == nil.
        AgentStreamStore.shared.queuePrompt(pane: p1, text: "Second queued", attachments: [])
        AgentStreamStore.shared.notePaneInfoUpdated(try makePaneInfo(id: 9001, agentKind: "claude", status: "Done", permission: nil))
        XCTAssertEqual(submittedTexts, ["Queued follow-up", "Second queued"])
        XCTAssertNil(AgentStreamStore.shared.queuedPrompts[p1])
    }

    func testFailedSendRestoresDraftTextAndAttachmentsWithoutDroppingNewDraft() {
        let failedShot = AgentPendingAttachment(filename: "failed.png", mimeType: "image/png", byteCount: 64)
        let newShot = AgentPendingAttachment(filename: "new.png", mimeType: "image/png", byteCount: 32)

        // Empty current draft: restores failed text and attachments verbatim.
        var draft1 = ""
        var att1: [AgentPendingAttachment] = []
        AgentChatDraftRestorePolicy.restore(
            failedText: "First message",
            failedAttachments: [failedShot],
            intoDraft: &draft1,
            attachments: &att1
        )
        XCTAssertEqual(draft1, "First message")
        XCTAssertEqual(att1, [failedShot])

        // User already started typing/attaching a second prompt while first was failing:
        // failed prompt + attachments are preserved ahead of the new content.
        var draft2 = "Already typing next prompt"
        var att2: [AgentPendingAttachment] = [newShot]
        AgentChatDraftRestorePolicy.restore(
            failedText: "First message",
            failedAttachments: [failedShot],
            intoDraft: &draft2,
            attachments: &att2
        )
        XCTAssertEqual(draft2, "First message\n\nAlready typing next prompt")
        XCTAssertEqual(att2, [failedShot, newShot])
    }

    func testAttachmentLoaderValidatesNoFollowSizeAndRasterMagicBytesAfterReading() throws {
        let dir = FileManager.default.temporaryDirectory
            .appendingPathComponent("thurm-attach-test-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }

        // 1. Valid PNG loads cleanly.
        let cs = CGColorSpaceCreateDeviceRGB()
        let ctx = try XCTUnwrap(CGContext(
            data: nil,
            width: 8,
            height: 8,
            bitsPerComponent: 8,
            bytesPerRow: 32,
            space: cs,
            bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue
        ))
        let cg = try XCTUnwrap(ctx.makeImage())
        let rep = NSBitmapImageRep(cgImage: cg)
        let pngData = try XCTUnwrap(rep.representation(using: .png, properties: [:]))
        let validURL = dir.appendingPathComponent("valid.png")
        try pngData.write(to: validURL)

        switch AgentChatAttachmentBuilder.loadFileAttachment(at: validURL) {
        case .success(let item):
            XCTAssertEqual(item.filename, "valid.png")
            XCTAssertEqual(item.mimeType, "image/png")
            XCTAssertEqual(item.byteCount, UInt64(pngData.count))
        case .failure(let err):
            XCTFail("Expected valid PNG attachment, got \(err)")
        }

        // 2. Symlink to valid PNG MUST fail closed via O_NOFOLLOW.
        let symlinkURL = dir.appendingPathComponent("link.png")
        try FileManager.default.createSymbolicLink(at: symlinkURL, withDestinationURL: validURL)
        XCTAssertEqual(AgentChatAttachmentBuilder.loadFileAttachment(at: symlinkURL), .failure(.unreadable("link.png")))

        // 3. Empty file MUST fail closed after reading.
        let emptyURL = dir.appendingPathComponent("empty.png")
        try Data().write(to: emptyURL)
        XCTAssertEqual(AgentChatAttachmentBuilder.loadFileAttachment(at: emptyURL), .failure(.emptyOrTooLarge("empty.png")))

        // 4. Oversized (> 24 MiB) file MUST fail closed via fstat / readRegularFileNoFollow.
        let hugeURL = dir.appendingPathComponent("huge.png")
        FileManager.default.createFile(atPath: hugeURL.path, contents: nil)
        let fh = try FileHandle(forWritingTo: hugeURL)
        try fh.truncate(atOffset: AgentMediaPolicy.maxBytes + 1)
        try fh.close()
        XCTAssertEqual(AgentChatAttachmentBuilder.loadFileAttachment(at: hugeURL), .failure(.unreadable("huge.png")))

        // 5. Spoofed non-raster payload with .png extension MUST fail closed after magic-byte check.
        let spoofURL = dir.appendingPathComponent("spoof.png")
        try Data("<svg><script>alert(1)</script></svg>".utf8).write(to: spoofURL)
        XCTAssertEqual(AgentChatAttachmentBuilder.loadFileAttachment(at: spoofURL), .failure(.invalidRasterImage("spoof.png")))

        // 6. Memory paste rejects spoofed/empty payloads cleanly.
        XCTAssertEqual(
            AgentChatAttachmentBuilder.loadMemoryAttachment(data: Data("not-png".utf8), filename: "paste.png"),
            .failure(.invalidRasterImage("paste.png"))
        )
    }

    // MARK: 9. AgentPrompt Timeout, Newline Normalization & Chat Typography

    func testMakeAgentPromptPayloadUsesValidTimeoutAndNormalizesNewlines() throws {
        XCTAssertEqual(AgentStreamStore.defaultPromptTimeoutMs, 10_000)
        XCTAssertTrue((1...86_400_000).contains(AgentStreamStore.defaultPromptTimeoutMs))

        let payload = AgentStreamStore.makeAgentPromptPayload(
            pane: 42,
            text: "first\r\nsecond\rthird"
        )
        let inner = try XCTUnwrap(payload["AgentPrompt"] as? [String: Any])
        XCTAssertEqual((inner["pane"] as? NSNumber)?.uint64Value, 42)
        XCTAssertEqual(inner["text"] as? String, "first\nsecond\nthird")
        XCTAssertEqual(inner["wait"] as? Bool, false)
        let timeoutMs = try XCTUnwrap((inner["timeout_ms"] as? NSNumber)?.uint64Value)
        XCTAssertEqual(timeoutMs, 10_000)
        XCTAssertTrue((1...86_400_000).contains(timeoutMs))
    }

    func testSendPromptSendsValidTimeoutAndNormalizedText() throws {
        let p1 = PaneKey.local(9001)
        var capturedPayload: [String: Any]?

        AgentStreamStore.shared.isConnected = { _ in true }
        AgentStreamStore.shared.requestAsync = { obj, _, _, completion in
            if let dict = obj as? [String: Any],
               let payload = dict["AgentPrompt"] as? [String: Any] {
                capturedPayload = payload
                completion(["AgentPrompt": "Submitted"])
                return
            }
            completion(nil)
        }

        let exp = expectation(description: "sendPrompt completion")
        var observedOutcome: AgentPromptSubmitOutcome?
        AgentStreamStore.shared.sendPrompt(
            pane: p1,
            text: "  line1\r\nline2\rline3  ",
            attachments: []
        ) { result in
            if case .success(let outcome) = result {
                observedOutcome = outcome
            }
            exp.fulfill()
        }
        wait(for: [exp], timeout: 2.0)

        XCTAssertEqual(observedOutcome, .submitted)
        let inner = try XCTUnwrap(capturedPayload)
        XCTAssertEqual((inner["pane"] as? NSNumber)?.uint64Value, 9001)
        XCTAssertEqual(inner["text"] as? String, "line1\nline2\nline3")
        XCTAssertEqual(inner["wait"] as? Bool, false)
        let timeoutMs = try XCTUnwrap((inner["timeout_ms"] as? NSNumber)?.uint64Value)
        XCTAssertEqual(timeoutMs, 10_000)
        XCTAssertTrue((1...86_400_000).contains(timeoutMs))
    }

    func testAgentChatTypographyClampsBaseSizeAndScalesProportionally() throws {
        let tooSmall = AgentChatTypography(baseSize: 4)
        XCTAssertEqual(tooSmall.baseSize, 10)
        XCTAssertEqual(tooSmall.scale, 10.0 / 13.0, accuracy: 0.0001)

        let baseline = AgentChatTypography(baseSize: 13)
        XCTAssertEqual(baseline.baseSize, 13)
        XCTAssertEqual(baseline.scale, 1.0, accuracy: 0.0001)
        XCTAssertEqual(baseline.body, 13.5)
        XCTAssertEqual(baseline.heading1, 17)
        XCTAssertEqual(baseline.codeBlock, 12)
        XCTAssertEqual(baseline.composer, 13.5)

        let doubled = AgentChatTypography(baseSize: 26)
        XCTAssertEqual(doubled.baseSize, 26)
        XCTAssertEqual(doubled.scale, 2.0, accuracy: 0.0001)
        XCTAssertEqual(doubled.body, 27)
        XCTAssertEqual(doubled.heading1, 34)
        XCTAssertEqual(doubled.codeBlock, 24)
        XCTAssertEqual(doubled.composer, 27)

        let tooLarge = AgentChatTypography(baseSize: 99)
        XCTAssertEqual(tooLarge.baseSize, 28)

        let invalid = AgentChatTypography(baseSize: .nan)
        XCTAssertEqual(invalid.baseSize, 13)

        let cfg = AppConfig()
        let blocks = MarkdownBlock.split("Hello `code`")
        let attrDefault = SelectableProseTextView.buildAttributedString(blocks: blocks, chrome: cfg.chrome, typography: baseline)
        let attrLarge = SelectableProseTextView.buildAttributedString(blocks: blocks, chrome: cfg.chrome, typography: doubled)
        let fDefault = try XCTUnwrap(attrDefault.attribute(.font, at: 0, effectiveRange: nil) as? NSFont)
        let fLarge = try XCTUnwrap(attrLarge.attribute(.font, at: 0, effectiveRange: nil) as? NSFont)
        XCTAssertEqual(fDefault.pointSize, 13.5)
        XCTAssertEqual(fLarge.pointSize, 27)
    }

    func testChatHostViewMagnifyScalesFontSizeIdenticallyToTerminalView() throws {
        let p1 = PaneKey.local(9001)
        let cfg = AppConfig()
        cfg.fontSize = 14
        cfg.pinchToZoom = false
        SessionManager.shared.config = cfg
        SessionManager.shared.fontSizeOverride = nil

        let controller = AgentChatPaneController(
            pane: p1,
            onSwitchToTerminal: {},
            onFocusPane: {}
        )
        let hostView = try XCTUnwrap(controller.view as? AgentChatHostView)
        XCTAssertIdentical(hostView.controller, controller)

        // Disabled pinchToZoom must ignore magnification.
        hostView.handleMagnify(phase: .began, magnification: 0.30)
        XCTAssertEqual(SessionManager.shared.effectiveFontSize, 14)

        // Enable pinchToZoom and verify sub-threshold accumulation + step parity with TerminalView.
        cfg.pinchToZoom = true
        SessionManager.shared.config = cfg
        let revBefore = AgentStreamStore.shared.themeRevision

        hostView.handleMagnify(phase: .began, magnification: 0.08)
        XCTAssertEqual(SessionManager.shared.effectiveFontSize, 14)
        hostView.handleMagnify(phase: .changed, magnification: 0.06) // total 0.14 >= 0.12 -> +1 step
        XCTAssertEqual(SessionManager.shared.effectiveFontSize, 15)
        XCTAssertGreaterThan(AgentStreamStore.shared.themeRevision, revBefore)

        // Remaining 0.02 + 0.24 = 0.26 -> +2 steps -> 17pt.
        hostView.handleMagnify(phase: .changed, magnification: 0.24)
        XCTAssertEqual(SessionManager.shared.effectiveFontSize, 17)
        XCTAssertEqual(
            AgentChatTypography(baseSize: SessionManager.shared.effectiveFontSize).baseSize,
            17
        )

        // Ending resets accumulator so leftover delta does not leak into next gesture.
        hostView.handleMagnify(phase: .ended, magnification: 0.0)
        XCTAssertEqual(hostView.pinchZoom.accumulated, 0)

        // Pinching out decreases font size.
        hostView.handleMagnify(phase: .began, magnification: -0.25) // -2 steps -> 15pt
        XCTAssertEqual(SessionManager.shared.effectiveFontSize, 15)
    }

    // MARK: 10. Phase 1 & 2 — State Preservation, Shell Panes, Cmd+J Drawer & Streaming Coalescing

    func testTogglePaneChatPreservesControllerStateAcrossSwitchesAndTearsDownOnlyOnClose() throws {
        try requireMetal()
        let p1 = PaneKey.local(9001)
        let p2 = PaneKey.local(9002)

        func snapshotPayload(items: [(UInt64, String)], hasMore: Bool, totalItems: UInt64, sessionId: String = "sess-1") -> [String: Any] {
            [
                "AgentStreamV2": [
                    "pane": p1.id,
                    "supported": true,
                    "agent_kind": "claude",
                    "session_id": sessionId,
                    "has_more": hasMore,
                    "total_items": totalItems,
                    "items": items.map { seq, text in
                        [
                            "seq": seq,
                            "timestamp_ms": 1000 + seq,
                            "kind": ["Assistant": ["text": text]],
                        ] as [String: Any]
                    },
                ]
            ]
        }

        var subscribes = 0
        var unsubscribes = 0
        SessionManager.shared.agentStreamCapabilityChecker = { _ in true }
        AgentStreamStore.shared.hasCapability = { _, cap in
            cap == "agent-stream" || cap == "agent-media"
        }
        AgentStreamStore.shared.isConnected = { _ in true }
        AgentStreamStore.shared.requestAsync = { obj, _, _, completion in
            if let dict = obj as? [String: Any], dict["SubscribeAgentV2"] != nil {
                subscribes += 1
                if subscribes == 1 {
                    completion(snapshotPayload(
                        items: [(101, "tail-101"), (102, "tail-102"), (103, "tail-103")],
                        hasMore: true,
                        totalItems: 103
                    ))
                } else {
                    completion(snapshotPayload(
                        items: [(101, "tail-101"), (102, "tail-102"), (103, "tail-103"), (104, "tail-104")],
                        hasMore: true,
                        totalItems: 104
                    ))
                }
                return
            }
            if let dict = obj as? [String: Any], dict["AgentStreamPageV2"] != nil {
                completion(snapshotPayload(
                    items: [(50, "older-50"), (51, "older-51")],
                    hasMore: false,
                    totalItems: 103
                ))
                return
            }
            completion(nil)
        }
        AgentStreamStore.shared.sendOneWay = { obj, _ in
            if let dict = obj as? [String: Any], dict["UnsubscribeAgent"] != nil {
                unsubscribes += 1
            }
        }
        SessionManager.shared.panes[p1] = try makePaneInfo(id: 9001, agentKind: "claude")
        SessionManager.shared.panes[p2] = try makePaneInfo(id: 9002, agentKind: nil)

        let tab = TabItem(
            root: .split(axis: .horizontal, ratio: 0.5, first: .leaf(p1), second: .leaf(p2)),
            focused: p1,
            zoomed: nil
        )
        let wc = TerminalWindowController(tabs: [tab], selectedIndex: 0, contentSize: NSSize(width: 1000, height: 600))
        let content = tab.content
        content.layoutPanes()
        defer { wc.keySequenceController.teardown(); content.detachAll(); wc.close() }

        // First ⇧⌘M: enters Chat, creates controller, subscribes to recent tail.
        content.togglePaneChat(p1)
        let ctrl = try XCTUnwrap(content.chatController(for: p1))
        XCTAssertTrue(content.isChatActive(p1))
        XCTAssertFalse(ctrl.view.isHidden)
        XCTAssertEqual(subscribes, 1)
        XCTAssertEqual(unsubscribes, 0)
        XCTAssertEqual(ctrl.viewModel.stream.items.map(\.seq), [101, 102, 103])
        XCTAssertTrue(ctrl.viewModel.stream.hasMore)

        // Load earlier history page before switching back to Terminal.
        AgentStreamStore.shared.loadOlder(p1)
        XCTAssertEqual(ctrl.viewModel.stream.items.map(\.seq), [50, 51, 101, 102, 103])
        XCTAssertFalse(ctrl.viewModel.stream.hasMore)

        // Mutate unsent composer draft and find bar state.
        ctrl.viewModel.composerDraft.draftText = "unsent follow-up draft"
        ctrl.showFind()
        ctrl.viewModel.findQuery = "allocator"

        // Second ⇧⌘M: returns to Terminal, preserves controller, hides view, unsubscribes.
        content.togglePaneChat(p1)
        XCTAssertFalse(content.isChatActive(p1))
        XCTAssertIdentical(content.chatController(for: p1), ctrl)
        XCTAssertTrue(ctrl.view.isHidden)
        XCTAssertEqual(unsubscribes, 1)

        // Third ⇧⌘M: returns to Chat, unhides exact same controller, resubscribes, preserves loaded history + state.
        content.togglePaneChat(p1)
        XCTAssertTrue(content.isChatActive(p1))
        XCTAssertIdentical(content.chatController(for: p1), ctrl)
        XCTAssertFalse(ctrl.view.isHidden)
        XCTAssertEqual(subscribes, 2)
        XCTAssertEqual(ctrl.viewModel.stream.items.map(\.seq), [50, 51, 101, 102, 103, 104])
        XCTAssertEqual(ctrl.viewModel.stream.items[2].kind, .assistant(text: "tail-101"))
        XCTAssertEqual(ctrl.viewModel.stream.items.last?.kind, .assistant(text: "tail-104"))
        XCTAssertFalse(ctrl.viewModel.stream.hasMore, "Resuming same transcript must retain earlier page pagination state")
        XCTAssertEqual(ctrl.viewModel.composerDraft.draftText, "unsent follow-up draft")
        XCTAssertTrue(ctrl.viewModel.isFindVisible)
        XCTAssertEqual(ctrl.viewModel.findQuery, "allocator")

        // Closing the pane tears down the controller and removes its view.
        content.remove(pane: p1)
        XCTAssertNil(content.chatController(for: p1))
        XCTAssertNil(ctrl.view.superview)
        XCTAssertEqual(unsubscribes, 2)
    }

    func testResumeSnapshotReplacesHistoryOnTranscriptReset() {
        let stream = PaneAgentStream()
        stream.applySnapshot(
            AgentStreamSnapshot(
                pane: 9001,
                supported: true,
                agentKind: "claude",
                sessionId: "sess-1",
                items: [
                    AgentItem(seq: 10, kind: .assistant(text: "old-10")),
                    AgentItem(seq: 11, kind: .assistant(text: "old-11")),
                ],
                hasMore: false,
                totalItems: 11
            ),
            prepend: false
        )

        // Transcript reset to lower totalItems (or different session) must replace rather than merge.
        stream.applySnapshot(
            AgentStreamSnapshot(
                pane: 9001,
                supported: true,
                agentKind: "claude",
                sessionId: "sess-1",
                items: [
                    AgentItem(seq: 1, kind: .assistant(text: "fresh-1")),
                    AgentItem(seq: 2, kind: .assistant(text: "fresh-2")),
                ],
                hasMore: false,
                totalItems: 2
            ),
            prepend: false,
            preserveHistory: true
        )
        XCTAssertEqual(stream.items.map(\.seq), [1, 2])
        XCTAssertEqual(stream.items.first?.kind, .assistant(text: "fresh-1"))
    }

    func testPreservedChatControllerRebindsLiveStreamAfterClearHostAndReconnect() throws {
        try requireMetal()
        let p1 = PaneKey.local(9001)
        var snapshotCount = 0

        SessionManager.shared.agentStreamCapabilityChecker = { _ in true }
        AgentStreamStore.shared.hasCapability = { _, cap in
            cap == "agent-stream" || cap == "agent-media"
        }
        AgentStreamStore.shared.isConnected = { _ in true }
        AgentStreamStore.shared.requestAsync = { obj, _, _, completion in
            if let dict = obj as? [String: Any], dict["SubscribeAgentV2"] != nil {
                snapshotCount += 1
                let label = snapshotCount == 1 ? "before-disconnect" : "after-reconnect"
                completion([
                    "AgentStreamV2": [
                        "pane": p1.id,
                        "supported": true,
                        "agent_kind": "claude",
                        "session_id": "sess-\(snapshotCount)",
                        "has_more": false,
                        "total_items": 1,
                        "items": [[
                            "seq": 1,
                            "timestamp_ms": 1001,
                            "kind": ["Assistant": ["text": label]],
                        ]],
                    ]
                ])
                return
            }
            completion(nil)
        }
        SessionManager.shared.panes[p1] = try makePaneInfo(id: 9001, agentKind: "claude")

        let content = TabContentView(root: .leaf(p1), focused: p1, zoomed: nil)
        content.frame = CGRect(x: 0, y: 0, width: 900, height: 600)
        content.layoutPanes()
        defer { content.detachAll() }

        // Open Chat -> receives initial stream + preserves draft.
        content.togglePaneChat(p1)
        let ctrl = try XCTUnwrap(content.chatController(for: p1))
        let originalStream = ctrl.viewModel.stream
        XCTAssertEqual(originalStream.items.first?.kind, .assistant(text: "before-disconnect"))
        ctrl.viewModel.composerDraft.draftText = "keep across reconnect"

        // Switch to Terminal -> simulate host disconnect (`clearHost`).
        content.togglePaneChat(p1)
        AgentStreamStore.shared.clearHost(p1.host)
        XCTAssertNil(AgentStreamStore.shared.existingStream(for: p1))

        // Reopen Chat -> preserved controller must rebind to the new live stream and receive updates.
        content.togglePaneChat(p1)
        XCTAssertIdentical(content.chatController(for: p1), ctrl)
        let reboundStream = AgentStreamStore.shared.stream(for: p1)
        XCTAssertFalse(reboundStream === originalStream)
        XCTAssertIdentical(ctrl.viewModel.stream, reboundStream)
        XCTAssertEqual(ctrl.viewModel.stream.items.first?.kind, .assistant(text: "after-reconnect"))
        XCTAssertEqual(ctrl.viewModel.composerDraft.draftText, "keep across reconnect")
    }

    func testPlainShellPaneCanEnterChatAndSurvivesSyncAgentChatMode() throws {
        try requireMetal()
        let p1 = PaneKey.local(9001)

        SessionManager.shared.agentStreamCapabilityChecker = { _ in true }
        AgentStreamStore.shared.hasCapability = { _, cap in cap == "agent-stream" }
        AgentStreamStore.shared.isConnected = { _ in false }
        let shellInfo = try makePaneInfo(id: 9001, agentKind: nil)
        SessionManager.shared.panes[p1] = shellInfo

        let content = TabContentView(root: .leaf(p1), focused: p1, zoomed: nil)
        content.frame = CGRect(x: 0, y: 0, width: 900, height: 600)
        content.layoutPanes()
        defer { content.detachAll() }

        XCTAssertTrue(content.canShowChat(p1))
        content.togglePaneChat(p1)
        XCTAssertTrue(content.isChatActive(p1))
        XCTAssertTrue(content.explicitChatPanes.contains(p1))
        XCTAssertFalse(AgentStreamStore.shared.paneState(for: p1).hasAgent)

        // Daemon pane info updates for the plain shell must NOT kick the user out of Chat.
        content.syncAgentChatMode(for: p1, info: shellInfo)
        XCTAssertTrue(content.isChatActive(p1))
        XCTAssertNotNil(content.chatController(for: p1))

        // Explicit toggle returns to Terminal cleanly.
        content.togglePaneChat(p1)
        XCTAssertFalse(content.isChatActive(p1))
        XCTAssertFalse(content.explicitChatPanes.contains(p1))
    }

    func testShellOnlyChatPaneDisablesSubmissionAndPreservesDraftWithoutMaterializingAttachments() throws {
        try requireMetal()
        let p1 = PaneKey.local(9001)

        var requestsSent = 0
        var tempWrites = 0
        SessionManager.shared.agentStreamCapabilityChecker = { _ in true }
        AgentStreamStore.shared.hasCapability = { _, cap in cap == "agent-stream" }
        AgentStreamStore.shared.isConnected = { _ in true }
        AgentStreamStore.shared.requestAsync = { obj, _, _, completion in
            if let dict = obj as? [String: Any], dict["AgentPrompt"] != nil {
                requestsSent += 1
            }
            completion(nil)
        }
        let savedWriteTemp = AgentStreamStore.shared.writeTempFileAsync
        defer { AgentStreamStore.shared.writeTempFileAsync = savedWriteTemp }
        AgentStreamStore.shared.writeTempFileAsync = { _, _, _, completion in
            tempWrites += 1
            completion((path: nil, error: "should not be called"))
        }

        let shellInfo = try makePaneInfo(id: 9001, agentKind: nil)
        SessionManager.shared.panes[p1] = shellInfo

        let content = TabContentView(root: .leaf(p1), focused: p1, zoomed: nil)
        content.frame = CGRect(x: 0, y: 0, width: 900, height: 600)
        content.layoutPanes()
        defer { content.detachAll() }

        content.togglePaneChat(p1)
        let ctrl = try XCTUnwrap(content.chatController(for: p1))
        let attachment = AgentPendingAttachment(
            filename: "shot.png",
            mimeType: "image/png",
            imageData: Data([0x89, 0x50, 0x4E, 0x47]),
            byteCount: 4
        )
        ctrl.viewModel.composerDraft.draftText = "keep this draft"
        ctrl.viewModel.composerDraft.attachments = [attachment]

        XCTAssertFalse(ctrl.viewModel.submitDraftIfAllowed(store: AgentStreamStore.shared))
        XCTAssertEqual(requestsSent, 0)
        XCTAssertEqual(tempWrites, 0)
        XCTAssertNil(AgentStreamStore.shared.queuedPrompts[p1])
        XCTAssertEqual(ctrl.viewModel.composerDraft.draftText, "keep this draft")
        XCTAssertEqual(ctrl.viewModel.composerDraft.attachments, [attachment])
    }

    func testMainMenuIncludesCmdJTerminalDrawerShortcutAndWindowValidation() throws {
        try requireMetal()
        let menu = MainMenu.build()
        defer { MainMenu.applyKeys([:], commands: [], in: menu) }
        let drawerItem = try XCTUnwrap(MainMenu.keyedItem("j", [.command], in: menu))
        XCTAssertEqual(drawerItem.title, "Show Terminal Drawer")
        XCTAssertEqual(drawerItem.identifier, MainMenu.actionIdentifier("toggle_chat_terminal_drawer"))
        XCTAssertEqual(drawerItem.action, #selector(TerminalWindowController.toggleChatTerminalDrawer(_:)))
        XCTAssertTrue(
            MainMenu.defaultBindings(in: menu).contains(where: { $0.action == "toggle_chat_terminal_drawer" && $0.spec == "cmd+j" }),
            "Terminal drawer action must appear in Keyboard Shortcuts defaultBindings"
        )

        // Verify rebinding the named action moves its shortcut cleanly.
        let warnings = MainMenu.applyKeys(["cmd+shift+j": "toggle_chat_terminal_drawer"], commands: [], in: menu)
        XCTAssertEqual(warnings, [])
        XCTAssertEqual(
            MainMenu.keyedItem("j", [.command, .shift], in: menu)?.identifier,
            MainMenu.actionIdentifier("toggle_chat_terminal_drawer")
        )
        MainMenu.applyKeys([:], commands: [], in: menu)

        let p1 = PaneKey.local(9001)
        SessionManager.shared.agentStreamCapabilityChecker = { _ in true }
        AgentStreamStore.shared.hasCapability = { _, cap in cap == "agent-stream" }
        AgentStreamStore.shared.isConnected = { _ in false }
        SessionManager.shared.panes[p1] = try makePaneInfo(id: 9001, agentKind: "claude")

        let tab = TabItem(root: .leaf(p1), focused: p1, zoomed: nil)
        let wc = TerminalWindowController(tabs: [tab], selectedIndex: 0, contentSize: NSSize(width: 960, height: 640))
        defer { wc.keySequenceController.teardown(); tab.content.detachAll(); wc.close() }

        // Disabled while in Terminal mode.
        XCTAssertFalse(wc.validateMenuItem(drawerItem))
        XCTAssertEqual(drawerItem.title, "Show Terminal Drawer")

        // Enabled in Chat mode and tracks open/closed title.
        wc.togglePaneChat(nil)
        XCTAssertTrue(wc.validateMenuItem(drawerItem))
        XCTAssertEqual(drawerItem.title, "Show Terminal Drawer")

        wc.toggleChatTerminalDrawer(nil)
        XCTAssertTrue(tab.content.isChatDrawerOpen(p1))
        XCTAssertTrue(wc.validateMenuItem(drawerItem))
        XCTAssertEqual(drawerItem.title, "Hide Terminal Drawer")

        wc.toggleChatTerminalDrawer(nil)
        XCTAssertFalse(tab.content.isChatDrawerOpen(p1))
        XCTAssertTrue(wc.validateMenuItem(drawerItem))
        XCTAssertEqual(drawerItem.title, "Show Terminal Drawer")
    }

    func testChatTerminalDrawerGeometryDefault65_35AndClamping() {
        let body = CGRect(x: 10, y: 31, width: 800, height: 601)
        let split = ChatTerminalDrawerGeometry.frames(in: body, chatRatio: ChatTerminalDrawerGeometry.defaultChatRatio)
        XCTAssertEqual(split.chat.minY, body.minY)
        XCTAssertEqual(split.chat.height, 390)
        XCTAssertEqual(split.divider.minY, split.chat.maxY)
        XCTAssertEqual(split.divider.height, ChatTerminalDrawerGeometry.dividerThickness)
        XCTAssertEqual(split.terminal.minY, split.divider.maxY)
        XCTAssertEqual(split.terminal.height, 210)
        XCTAssertEqual(split.chat.height + split.divider.height + split.terminal.height, body.height)

        XCTAssertEqual(ChatTerminalDrawerGeometry.clampedRatio(0.01), ChatTerminalDrawerGeometry.minChatRatio)
        XCTAssertEqual(ChatTerminalDrawerGeometry.clampedRatio(0.99), ChatTerminalDrawerGeometry.maxChatRatio)
        XCTAssertEqual(ChatTerminalDrawerGeometry.clampedRatio(.nan), ChatTerminalDrawerGeometry.defaultChatRatio)
        XCTAssertEqual(ChatTerminalDrawerGeometry.clampedRatio(.infinity), ChatTerminalDrawerGeometry.defaultChatRatio)

        XCTAssertEqual(
            ChatTerminalDrawerGeometry.ratio(forPointerY: body.minY - 50, in: body),
            ChatTerminalDrawerGeometry.minChatRatio
        )
        XCTAssertEqual(
            ChatTerminalDrawerGeometry.ratio(forPointerY: body.maxY + 50, in: body),
            ChatTerminalDrawerGeometry.maxChatRatio
        )
        XCTAssertEqual(
            ChatTerminalDrawerGeometry.ratio(forPointerY: body.midY, in: body),
            0.5,
            accuracy: 0.002
        )
    }

    func testCmdJBottomTerminalDrawerSplitsVerticallyClampsDragAndRestoresTerminalOnExit() throws {
        try requireMetal()
        let p1 = PaneKey.local(9001)
        let p2 = PaneKey.local(9002)

        SessionManager.shared.agentStreamCapabilityChecker = { _ in true }
        AgentStreamStore.shared.hasCapability = { _, cap in cap == "agent-stream" }
        AgentStreamStore.shared.isConnected = { _ in false }
        SessionManager.shared.panes[p1] = try makePaneInfo(id: 9001, agentKind: "claude")
        SessionManager.shared.panes[p2] = try makePaneInfo(id: 9002, agentKind: nil)

        let savedFontSettings = FontShaper.settings
        FontShaper.settings = { (SessionManager.shared.config, 14) }
        FontShaper.invalidateAll()
        defer {
            FontShaper.settings = savedFontSettings
            FontShaper.invalidateAll()
        }

        let cfg = AppConfig()
        cfg.paneHeaders = .always
        SessionManager.shared.config = cfg

        let tab = TabItem(
            root: .split(axis: .horizontal, ratio: 0.5, first: .leaf(p1), second: .leaf(p2)),
            focused: p1,
            zoomed: nil
        )
        let wc = TerminalWindowController(tabs: [tab], selectedIndex: 0, contentSize: NSSize(width: 1000, height: 640))
        let win = try XCTUnwrap(wc.window)
        win.orderFront(nil)
        win.layoutIfNeeded()
        let content = tab.content
        content.focus(p1)
        content.layoutPanes()
        defer { wc.keySequenceController.teardown(); content.detachAll(); wc.close() }

        let tv1 = try XCTUnwrap(content.views[p1])
        let fullBodyFrame = tv1.frame
        XCTAssertGreaterThan(fullBodyFrame.height, 200)

        // Pressing ⌘J outside Chat is a no-op.
        wc.toggleChatTerminalDrawer(nil)
        XCTAssertFalse(content.isChatDrawerOpen(p1))
        XCTAssertEqual(tv1.frame, fullBodyFrame)

        // Enter Chat: Chat takes 100%, Terminal hidden.
        content.togglePaneChat(p1)
        let chatCtrl = try XCTUnwrap(content.chatController(for: p1))
        XCTAssertEqual(chatCtrl.view.frame, fullBodyFrame)
        XCTAssertTrue(tv1.isHidden)

        // Open bottom Metal Terminal drawer via ⌘J: applies drawer frame BEFORE subscribing so PTY
        // receives only the drawer grid size (never a premature full-height resize first).
        tv1.assumeVisibleForTesting = true
        defer { tv1.assumeVisibleForTesting = false }
        var resizeCalls: [(cols: Int, rows: Int)] = []
        tv1.resizeSenderForTesting = { _, cols, rows in
            resizeCalls.append((cols, rows))
        }
        defer { tv1.resizeSenderForTesting = nil }

        wc.toggleChatTerminalDrawer(nil)
        XCTAssertTrue(content.isChatDrawerOpen(p1))
        XCTAssertFalse(tv1.isHidden)
        XCTAssertFalse(chatCtrl.view.isHidden)
        let expectedDefault = ChatTerminalDrawerGeometry.frames(
            in: fullBodyFrame,
            chatRatio: ChatTerminalDrawerGeometry.defaultChatRatio
        )
        XCTAssertEqual(chatCtrl.view.frame, expectedDefault.chat)
        XCTAssertEqual(tv1.frame, expectedDefault.terminal)
        XCTAssertEqual(resizeCalls.count, 1, "Opening drawer must report only the drawer grid size once")
        XCTAssertEqual(resizeCalls.first?.rows, tv1.rows)
        XCTAssertEqual(resizeCalls.first?.cols, tv1.cols)
        let divider = try XCTUnwrap(content.chatDrawerDividerForTesting(p1))
        XCTAssertFalse(divider.isHidden)
        XCTAssertEqual(divider.frame.midY, expectedDefault.divider.midY, accuracy: 0.5)

        // Clamping extreme ratios keeps both surfaces bounded cleanly.
        content.setChatDrawerRatio(0.05, for: p1)
        XCTAssertEqual(content.chatDrawerRatio(for: p1), ChatTerminalDrawerGeometry.minChatRatio)
        let expectedMin = ChatTerminalDrawerGeometry.frames(
            in: fullBodyFrame,
            chatRatio: ChatTerminalDrawerGeometry.minChatRatio
        )
        XCTAssertEqual(chatCtrl.view.frame, expectedMin.chat)
        XCTAssertEqual(tv1.frame, expectedMin.terminal)

        content.setChatDrawerRatio(0.95, for: p1)
        XCTAssertEqual(content.chatDrawerRatio(for: p1), ChatTerminalDrawerGeometry.maxChatRatio)
        content.setChatDrawerRatio(0.50, for: p1)
        XCTAssertEqual(content.chatDrawerRatio(for: p1), 0.50)

        // Exiting Chat via ⇧⌘M restores full-height Terminal and hides divider.
        content.togglePaneChat(p1)
        XCTAssertFalse(content.isChatActive(p1))
        XCTAssertFalse(content.isChatDrawerOpen(p1))
        XCTAssertFalse(tv1.isHidden)
        XCTAssertTrue(divider.isHidden)
        XCTAssertEqual(tv1.frame, fullBodyFrame)

        // Re-entering Chat preserves drawer ratio/state.
        content.togglePaneChat(p1)
        XCTAssertTrue(content.isChatDrawerOpen(p1))
        XCTAssertEqual(content.chatDrawerRatio(for: p1), 0.50)

        // Off-center click on divider without motion must NOT move the divider or resize PTY.
        let body = try XCTUnwrap(content.paneBodyFrame(for: p1))
        let dividerMidInContent = NSPoint(x: divider.frame.midX, y: divider.frame.midY)
        let dividerMidInSuperview = content.convert(dividerMidInContent, to: content.superview)
        XCTAssertIdentical(content.hitTest(dividerMidInSuperview), divider, "Divider midpoint must hit-test to divider")

        let offCenterPoint = content.convert(NSPoint(x: divider.frame.midX, y: divider.frame.midY + 3), to: nil)
        let offCenterDown = try XCTUnwrap(NSEvent.mouseEvent(
            with: .leftMouseDown,
            location: offCenterPoint,
            modifierFlags: [],
            timestamp: 0,
            windowNumber: win.windowNumber,
            context: nil,
            eventNumber: 1,
            clickCount: 1,
            pressure: 1
        ))
        let ratioBeforeClick = content.chatDrawerRatio(for: p1)
        let frameBeforeClick = tv1.frame
        let resizesBeforeClick = resizeCalls.count
        divider.mouseDown(with: offCenterDown)
        XCTAssertTrue(content.isInteractivelyResizing)
        XCTAssertEqual(content.chatDrawerRatio(for: p1), ratioBeforeClick)
        XCTAssertEqual(tv1.frame, frameBeforeClick)
        XCTAssertEqual(resizeCalls.count, resizesBeforeClick)
        let offCenterUp = try XCTUnwrap(NSEvent.mouseEvent(
            with: .leftMouseUp,
            location: offCenterPoint,
            modifierFlags: [],
            timestamp: 0.01,
            windowNumber: win.windowNumber,
            context: nil,
            eventNumber: 2,
            clickCount: 1,
            pressure: 0
        ))
        divider.mouseUp(with: offCenterUp)
        XCTAssertFalse(content.isInteractivelyResizing)

        // Interactive divider drag from midpoint: clamps past both limits and updates Terminal grid rows.
        let rowsBeforeDrag = tv1.rows
        let colsBeforeDrag = tv1.cols
        let dividerMidInWindow = content.convert(dividerMidInContent, to: nil)
        let downEvent = try XCTUnwrap(NSEvent.mouseEvent(
            with: .leftMouseDown,
            location: dividerMidInWindow,
            modifierFlags: [],
            timestamp: 0.02,
            windowNumber: win.windowNumber,
            context: nil,
            eventNumber: 3,
            clickCount: 1,
            pressure: 1
        ))
        divider.mouseDown(with: downEvent)
        XCTAssertTrue(content.isInteractivelyResizing)

        let aboveTop = content.convert(NSPoint(x: body.midX, y: body.minY - 50), to: nil)
        let dragTopEvent = try XCTUnwrap(NSEvent.mouseEvent(
            with: .leftMouseDragged,
            location: aboveTop,
            modifierFlags: [],
            timestamp: 0.03,
            windowNumber: win.windowNumber,
            context: nil,
            eventNumber: 4,
            clickCount: 1,
            pressure: 1
        ))
        divider.mouseDragged(with: dragTopEvent)
        XCTAssertEqual(content.chatDrawerRatio(for: p1), ChatTerminalDrawerGeometry.minChatRatio)

        let belowBottom = content.convert(NSPoint(x: body.midX, y: body.maxY + 50), to: nil)
        let dragBottomEvent = try XCTUnwrap(NSEvent.mouseEvent(
            with: .leftMouseDragged,
            location: belowBottom,
            modifierFlags: [],
            timestamp: 0.04,
            windowNumber: win.windowNumber,
            context: nil,
            eventNumber: 5,
            clickCount: 1,
            pressure: 1
        ))
        divider.mouseDragged(with: dragBottomEvent)
        XCTAssertEqual(content.chatDrawerRatio(for: p1), ChatTerminalDrawerGeometry.maxChatRatio)

        let growDrawerTarget = content.convert(NSPoint(x: body.midX, y: body.minY + body.height * 0.25), to: nil)
        let dragGrowEvent = try XCTUnwrap(NSEvent.mouseEvent(
            with: .leftMouseDragged,
            location: growDrawerTarget,
            modifierFlags: [],
            timestamp: 0.05,
            windowNumber: win.windowNumber,
            context: nil,
            eventNumber: 6,
            clickCount: 1,
            pressure: 1
        ))
        divider.mouseDragged(with: dragGrowEvent)
        XCTAssertEqual(content.chatDrawerRatio(for: p1), 0.25, accuracy: 0.02)

        let upEvent = try XCTUnwrap(NSEvent.mouseEvent(
            with: .leftMouseUp,
            location: growDrawerTarget,
            modifierFlags: [],
            timestamp: 0.06,
            windowNumber: win.windowNumber,
            context: nil,
            eventNumber: 7,
            clickCount: 1,
            pressure: 0
        ))
        divider.mouseUp(with: upEvent)
        XCTAssertFalse(content.isInteractivelyResizing)
        XCTAssertGreaterThan(tv1.rows, rowsBeforeDrag, "Growing the drawer must increase terminal grid rows")
        XCTAssertEqual(tv1.cols, colsBeforeDrag, "Vertical drawer resize must preserve terminal grid columns")

        // Real click on TerminalView moves focus from Chat -> Terminal; real window-dispatched click
        // on a hosted control inside Chat hands focus back to Chat without swallowing the click.
        win.makeFirstResponder(chatCtrl.preferredFirstResponder)
        XCTAssertTrue(win.firstResponder === chatCtrl.preferredFirstResponder)

        let terminalClickLoc = content.convert(NSPoint(x: tv1.frame.midX, y: tv1.frame.midY), to: nil)
        let terminalClick = try XCTUnwrap(NSEvent.mouseEvent(
            with: .leftMouseDown,
            location: terminalClickLoc,
            modifierFlags: [],
            timestamp: 0.07,
            windowNumber: win.windowNumber,
            context: nil,
            eventNumber: 8,
            clickCount: 1,
            pressure: 1
        ))
        tv1.mouseDown(with: terminalClick)
        XCTAssertTrue(win.firstResponder === tv1, "Clicking inside drawer TerminalView must transfer first responder")

        final class ConsumingChatControl: NSView {
            var mouseDownCount = 0
            override func acceptsFirstMouse(for event: NSEvent?) -> Bool { true }
            override func mouseDown(with event: NSEvent) {
                mouseDownCount += 1
            }
        }
        let chatHost = try XCTUnwrap(chatCtrl.view as? AgentChatHostView)
        let transcriptControl = ConsumingChatControl(frame: NSRect(x: 20, y: 20, width: 120, height: 32))
        chatHost.addSubview(transcriptControl)
        defer { transcriptControl.removeFromSuperview() }
        win.layoutIfNeeded()

        let controlCenterInWindow = transcriptControl.convert(
            NSPoint(x: transcriptControl.bounds.midX, y: transcriptControl.bounds.midY),
            to: nil
        )
        XCTAssertIdentical(
            win.contentView?.superview?.hitTest(controlCenterInWindow),
            transcriptControl,
            "Synthetic click must hit the consuming Chat transcript control"
        )
        let chatControlClick = try XCTUnwrap(NSEvent.mouseEvent(
            with: .leftMouseDown,
            location: controlCenterInWindow,
            modifierFlags: [],
            timestamp: 0.08,
            windowNumber: win.windowNumber,
            context: nil,
            eventNumber: 9,
            clickCount: 1,
            pressure: 1
        ))
        win.sendEvent(chatControlClick)
        XCTAssertEqual(transcriptControl.mouseDownCount, 1, "Pre-dispatch focus handoff must preserve original click delivery")
        XCTAssertTrue(
            win.firstResponder === chatCtrl.preferredFirstResponder,
            "Window-dispatched click on a consuming Chat control must hand focus back from Terminal drawer"
        )

        wc.toggleChatTerminalDrawer(nil)
        XCTAssertFalse(content.isChatDrawerOpen(p1))
        XCTAssertTrue(tv1.isHidden)
        XCTAssertTrue(divider.isHidden)
        XCTAssertEqual(chatCtrl.view.frame, fullBodyFrame)
    }

    func testDrawerTerminalFindBarRoutesFindNextAndFindPreviousWhileKeepingCopyModeGated() throws {
        try requireMetal()
        let p1 = PaneKey.local(9001)

        SessionManager.shared.agentStreamCapabilityChecker = { _ in true }
        AgentStreamStore.shared.hasCapability = { _, cap in cap == "agent-stream" }
        AgentStreamStore.shared.isConnected = { _ in false }
        SessionManager.shared.panes[p1] = try makePaneInfo(id: 9001, agentKind: "claude")

        let tab = TabItem(root: .leaf(p1), focused: p1, zoomed: nil)
        let wc = TerminalWindowController(tabs: [tab], selectedIndex: 0, contentSize: NSSize(width: 960, height: 640))
        let content = tab.content
        content.layoutPanes()
        defer { wc.keySequenceController.teardown(); content.detachAll(); wc.close() }

        let win = try XCTUnwrap(wc.window)
        let tv1 = try XCTUnwrap(content.views[p1])

        // Enter Chat, open ⌘J drawer, and focus TerminalView.
        wc.togglePaneChat(nil)
        wc.toggleChatTerminalDrawer(nil)
        let chatCtrl = try XCTUnwrap(content.chatController(for: p1))
        win.makeFirstResponder(tv1)
        XCTAssertTrue(win.firstResponder === tv1)

        // ⌘F opens Terminal FindBar and moves first responder to its search field editor.
        wc.showFind(nil)
        let bar = try XCTUnwrap(content.findBar)
        XCTAssertFalse(bar.isHidden)
        XCTAssertFalse(chatCtrl.viewModel.isFindVisible)
        XCTAssertTrue(content.isTerminalFindBarFocused(for: p1))

        var directions: [String] = []
        bar.searchDirectionObserverForTesting = { directions.append($0) }
        bar.searchFieldForTesting.stringValue = "needle"

        // ⌘G and ⇧⌘G must continue routing to Terminal FindBar while its search field has focus.
        wc.findNext(nil)
        wc.findPrevious(nil)
        XCTAssertEqual(directions, ["Forward", "Backward"])
        XCTAssertFalse(chatCtrl.viewModel.isFindVisible)

        // Copy mode remains disabled while the FindBar search field (not TerminalView) has focus.
        let copyItem = NSMenuItem(
            title: "Enter Copy Mode",
            action: #selector(TerminalWindowController.enterCopyMode(_:)),
            keyEquivalent: ""
        )
        XCTAssertFalse(wc.validateMenuItem(copyItem))
    }

    func testInferredToolLivenessClearsWhenAgentReportsSettledOrBlockedStatusWithoutResult() throws {
        let p1 = PaneKey.local(9001)
        let store = AgentStreamStore.shared
        let stream = store.stream(for: p1)
        let paneState = store.paneState(for: p1)
        var fakeNow: CFTimeInterval = 200.0
        store.nowProvider = { fakeNow }
        store.deltaCoalesceInterval = 0.04

        // Pane starts Idle; tool call arrives over AgentStreamV2 before PaneInfo flips to Working.
        let idleInfo = try makePaneInfo(id: 9001, agentKind: "claude", status: "Idle")
        SessionManager.shared.panes[p1] = idleInfo
        store.notePaneInfoUpdated(idleInfo)

        let toolStart: [String: Any] = [
            "pane": p1.id,
            "supported": true,
            "agent_kind": "claude",
            "session_id": "sess-live",
            "reset": false,
            "has_more": false,
            "total_items": 7,
            "items": [[
                "seq": 7,
                "timestamp_ms": 2007,
                "kind": ["ToolCall": [
                    "call_id": "call-unmatched",
                    "name": "Bash",
                    "summary": "cargo test",
                    "is_diff": false,
                ]],
            ]],
        ]
        store.applyEvent(name: "AgentStreamV2", payload: toolStart, host: p1.host)
        let beforeSettled = AgentLiveToolState.resolve(
            agentStatus: paneState.agentStatus,
            activeToolRun: stream.activeToolRun,
            suppressedThroughToolSeq: paneState.suppressedThroughToolSeq
        )
        XCTAssertTrue(beforeSettled.isLiveWorking, "New tool start must surface live before PaneInfo reports Working")
        XCTAssertEqual(beforeSettled.activeToolLabel, "Running cargo test")

        // Agent settles to Done without emitting a ToolResult -> inferred liveness must clear.
        let doneInfo = try makePaneInfo(id: 9001, agentKind: "claude", status: "Done")
        SessionManager.shared.panes[p1] = doneInfo
        store.notePaneInfoUpdated(doneInfo)

        let afterDone = AgentLiveToolState.resolve(
            agentStatus: paneState.agentStatus,
            activeToolRun: stream.activeToolRun,
            suppressedThroughToolSeq: paneState.suppressedThroughToolSeq
        )
        XCTAssertFalse(afterDone.isLiveWorking)
        XCTAssertNil(afterDone.activeToolLabel)

        // Same for Error and NeedsInput on a subsequent tool call without result.
        fakeNow += 0.1
        let secondToolStart: [String: Any] = [
            "pane": p1.id,
            "supported": true,
            "agent_kind": "claude",
            "session_id": "sess-live",
            "reset": false,
            "has_more": false,
            "total_items": 8,
            "items": [[
                "seq": 8,
                "timestamp_ms": 2008,
                "kind": ["ToolCall": [
                    "call_id": "call-err",
                    "name": "Read",
                    "summary": "src/main.rs",
                    "is_diff": false,
                ]],
            ]],
        ]
        store.applyEvent(name: "AgentStreamV2", payload: secondToolStart, host: p1.host)
        XCTAssertTrue(
            AgentLiveToolState.resolve(
                agentStatus: paneState.agentStatus,
                activeToolRun: stream.activeToolRun,
                suppressedThroughToolSeq: paneState.suppressedThroughToolSeq
            ).isLiveWorking
        )

        let errorInfo = try makePaneInfo(id: 9001, agentKind: "claude", status: "Error")
        SessionManager.shared.panes[p1] = errorInfo
        store.notePaneInfoUpdated(errorInfo)
        XCTAssertFalse(
            AgentLiveToolState.resolve(
                agentStatus: paneState.agentStatus,
                activeToolRun: stream.activeToolRun,
                suppressedThroughToolSeq: paneState.suppressedThroughToolSeq
            ).isLiveWorking
        )
    }

    func testAgentStreamV2BurstCoalescingMergesRapidEventsAndSurfacesToolStartImmediately() {
        let p1 = PaneKey.local(9001)
        let store = AgentStreamStore.shared
        let stream = store.stream(for: p1)
        var fakeNow: CFTimeInterval = 100.0
        store.nowProvider = { fakeNow }
        store.deltaCoalesceInterval = 0.04

        let firstFlushExp = expectation(description: "coalesced frame flush")
        var revisionChanges = 0
        let cancellable = stream.$liveUpdateRevision.dropFirst().sink { _ in
            revisionChanges += 1
            if revisionChanges == 1 {
                firstFlushExp.fulfill()
            }
        }
        defer { cancellable.cancel() }

        func assistantPayload(seq: UInt64, text: String) -> [String: Any] {
            [
                "pane": p1.id,
                "supported": true,
                "agent_kind": "claude",
                "session_id": "sess-burst",
                "reset": false,
                "has_more": false,
                "total_items": seq,
                "items": [[
                    "seq": seq,
                    "timestamp_ms": 1000 + seq,
                    "kind": ["Assistant": ["text": text]],
                ]],
            ]
        }

        // 1. Six rapid AgentStreamV2 events in one burst coalesce into one pending batch.
        for seq in UInt64(1)...6 {
            store.applyEvent(name: "AgentStreamV2", payload: assistantPayload(seq: seq, text: "chunk-\(seq)"), host: p1.host)
        }
        XCTAssertTrue(store.hasPendingDeltas(for: p1), "Rapid burst must coalesce instead of applying every packet synchronously")
        XCTAssertEqual(revisionChanges, 0)
        XCTAssertTrue(stream.items.isEmpty)

        // Waiting directly on the first stream revision confirms all 6 items arrive in one flush.
        wait(for: [firstFlushExp], timeout: 1.0)

        XCTAssertFalse(store.hasPendingDeltas(for: p1))
        XCTAssertEqual(revisionChanges, 1, "All 6 rapid deltas must coalesce into one live update")
        XCTAssertEqual(stream.items.count, 6)

        // 2. Advance past one frame and emit a tool start: must surface immediately before tool completion.
        fakeNow += 0.10
        let toolStartPayload: [String: Any] = [
            "pane": p1.id,
            "supported": true,
            "agent_kind": "claude",
            "session_id": "sess-burst",
            "reset": false,
            "has_more": false,
            "total_items": 7,
            "items": [[
                "seq": 7,
                "timestamp_ms": 1007,
                "kind": ["ToolCall": [
                    "call_id": "call-1",
                    "name": "Bash",
                    "summary": "cargo test",
                    "is_diff": false,
                ]],
            ]],
        ]
        store.applyEvent(name: "AgentStreamV2", payload: toolStartPayload, host: p1.host)
        XCTAssertFalse(store.hasPendingDeltas(for: p1), "Leading-edge tool start must surface immediately")
        XCTAssertEqual(revisionChanges, 2)
        XCTAssertEqual(stream.activeToolLabel, "Bash · cargo test")
        XCTAssertEqual(stream.activeToolLabel(gitRoot: nil, cwd: nil), "Running cargo test")

        // 3. Tool result arriving within the same frame coalesces cleanly and clears activeToolLabel on flush.
        let toolResultPayload: [String: Any] = [
            "pane": p1.id,
            "supported": true,
            "agent_kind": "claude",
            "session_id": "sess-burst",
            "reset": false,
            "has_more": false,
            "total_items": 8,
            "items": [[
                "seq": 8,
                "timestamp_ms": 1008,
                "kind": ["ToolResult": [
                    "call_id": "call-1",
                    "name": "Bash",
                    "output": "ok",
                    "is_error": false,
                    "truncated": false,
                ]],
            ]],
        ]
        store.applyEvent(name: "AgentStreamV2", payload: toolResultPayload, host: p1.host)
        XCTAssertTrue(store.hasPendingDeltas(for: p1))
        store.flushPendingDeltas(for: p1)
        XCTAssertNil(stream.activeToolLabel)
        XCTAssertEqual(stream.items.count, 8)
    }

    func testQueuedBurstWithTranscriptResetDiscardsPreResetItemsAndPreservesResetHasMore() {
        let p1 = PaneKey.local(9001)
        let store = AgentStreamStore.shared
        let stream = store.stream(for: p1)
        store.nowProvider = { 300.0 }
        store.deltaCoalesceInterval = 0.2

        var revisionChanges = 0
        let cancellable = stream.$liveUpdateRevision.dropFirst().sink { _ in
            revisionChanges += 1
        }
        defer { cancellable.cancel() }

        // 1. Old-session append queued first.
        let oldAppend: [String: Any] = [
            "pane": p1.id,
            "supported": true,
            "agent_kind": "claude",
            "session_id": "sess-old",
            "reset": false,
            "has_more": false,
            "total_items": 5,
            "items": [[
                "seq": 5,
                "timestamp_ms": 1005,
                "kind": ["Assistant": ["text": "stale-old-turn"]],
            ]],
        ]
        // 2. Reset to a new session with earlier history available (`has_more: true`).
        let resetToNew: [String: Any] = [
            "pane": p1.id,
            "supported": true,
            "agent_kind": "claude",
            "session_id": "sess-new",
            "reset": true,
            "has_more": true,
            "total_items": 1,
            "items": [[
                "seq": 1,
                "timestamp_ms": 2001,
                "kind": ["Assistant": ["text": "fresh-reset-1"]],
            ]],
        ]
        // 3. New-session append (`has_more: false` as non-reset deltas always carry false).
        let newAppend: [String: Any] = [
            "pane": p1.id,
            "supported": true,
            "agent_kind": "claude",
            "session_id": "sess-new",
            "reset": false,
            "has_more": false,
            "total_items": 2,
            "items": [[
                "seq": 2,
                "timestamp_ms": 2002,
                "kind": ["Assistant": ["text": "fresh-append-2"]],
            ]],
        ]

        store.applyEvent(name: "AgentStreamV2", payload: oldAppend, host: p1.host)
        store.applyEvent(name: "AgentStreamV2", payload: resetToNew, host: p1.host)
        store.applyEvent(name: "AgentStreamV2", payload: newAppend, host: p1.host)
        XCTAssertTrue(store.hasPendingDeltas(for: p1))
        XCTAssertEqual(revisionChanges, 0)

        store.flushPendingDeltas(for: p1)
        XCTAssertEqual(revisionChanges, 1)
        XCTAssertEqual(stream.sessionId, "sess-new")
        XCTAssertTrue(stream.hasMore, "Merging a non-reset append onto a pending reset must keep the reset's hasMore flag")
        XCTAssertEqual(stream.items.map(\.seq), [1, 2])
        XCTAssertEqual(stream.items.map(\.kind), [
            .assistant(text: "fresh-reset-1"),
            .assistant(text: "fresh-append-2"),
        ])
    }

    func testScrollPinPolicyPreservesPinWhenAtBottomAndNeverJumpsWhenScrolledUp() {
        var policy = AgentChatScrollPinPolicy()
        XCTAssertTrue(policy.isPinnedToBottom)
        XCTAssertTrue(policy.shouldScrollToBottomOnAppear())
        XCTAssertTrue(policy.shouldAutoScrollOnStreamUpdate(isPrepend: false))
        XCTAssertFalse(policy.shouldAutoScrollOnStreamUpdate(isPrepend: true), "Loading older turns must never jump to bottom")

        // User scrolls up: rapid streaming updates and re-appear must NOT reset scroll position.
        policy.bottomAnchorDisappeared()
        XCTAssertFalse(policy.isPinnedToBottom)
        XCTAssertFalse(policy.shouldAutoScrollOnStreamUpdate(isPrepend: false))
        XCTAssertFalse(policy.shouldScrollToBottomOnAppear())

        // User taps Latest or scrolls back to bottom: pin resumes cleanly.
        policy.userRequestedScrollToBottom()
        XCTAssertTrue(policy.isPinnedToBottom)
        XCTAssertTrue(policy.shouldAutoScrollOnStreamUpdate(isPrepend: false))

        // Jumping to a search match unpins so streaming does not yank user away from match.
        policy.userScrolledToSearchMatch()
        XCTAssertFalse(policy.isPinnedToBottom)
        XCTAssertFalse(policy.shouldAutoScrollOnStreamUpdate(isPrepend: false))

        policy.bottomAnchorAppeared()
        XCTAssertTrue(policy.isPinnedToBottom)
    }

    func testOlderPagePrependDoesNotIncrementLiveUpdateRevisionWhileLiveDeltaDoes() {
        let stream = PaneAgentStream()
        stream.applySnapshot(
            AgentStreamSnapshot(
                pane: 9001,
                supported: true,
                agentKind: "claude",
                sessionId: "sess-page",
                items: [
                    AgentItem(seq: 10, kind: .user(text: "recent-user")),
                    AgentItem(seq: 11, kind: .assistant(text: "recent-reply")),
                ],
                hasMore: true,
                totalItems: 11
            ),
            prepend: false
        )
        let revAfterInitial = stream.liveUpdateRevision

        // Prepending older history must insert the earlier turns without bumping liveUpdateRevision.
        stream.applySnapshot(
            AgentStreamSnapshot(
                pane: 9001,
                supported: true,
                agentKind: "claude",
                sessionId: "sess-page",
                items: [
                    AgentItem(seq: 1, kind: .user(text: "older-user")),
                    AgentItem(seq: 2, kind: .assistant(text: "older-reply")),
                ],
                hasMore: false,
                totalItems: 11
            ),
            prepend: true
        )
        XCTAssertEqual(stream.items.map(\.seq), [1, 2, 10, 11])
        XCTAssertEqual(stream.liveUpdateRevision, revAfterInitial)

        // A subsequent live delta must increment liveUpdateRevision.
        stream.applyDelta(
            AgentStreamDelta(
                pane: 9001,
                supported: true,
                agentKind: "claude",
                sessionId: "sess-page",
                reset: false,
                items: [AgentItem(seq: 12, kind: .assistant(text: "live-chunk"))],
                hasMore: false,
                totalItems: 12
            )
        )
        XCTAssertEqual(stream.items.map(\.seq), [1, 2, 10, 11, 12])
        XCTAssertEqual(stream.liveUpdateRevision, revAfterInitial + 1)
    }

    func testResumeSnapshotReplacesCacheWhenSharedSequenceContentDisagreesOnRewrittenTranscript() throws {
        // Part A: Same sessionId & agentKind, equal-or-larger rewritten transcript overlapping cache
        // with different content at a shared sequence must discard the obsolete prefix.
        let stream = PaneAgentStream()
        stream.applySnapshot(
            AgentStreamSnapshot(
                pane: 9001,
                supported: true,
                agentKind: "claude",
                sessionId: "sess-rewrite",
                items: (UInt64(1)...5).map { AgentItem(seq: $0, kind: .assistant(text: "orig-\($0)")) },
                hasMore: false,
                totalItems: 5
            ),
            prepend: false
        )

        let rewrittenTail = AgentStreamSnapshot(
            pane: 9001,
            supported: true,
            agentKind: "claude",
            sessionId: "sess-rewrite",
            items: (UInt64(4)...10).map { AgentItem(seq: $0, kind: .assistant(text: "rewritten-\($0)")) },
            hasMore: true,
            totalItems: 10
        )
        let outcome = stream.applySnapshot(rewrittenTail, prepend: false, preserveHistory: true)
        XCTAssertEqual(outcome, .applied(didReset: true))
        XCTAssertEqual(stream.items.map(\.seq), Array(UInt64(4)...10))
        XCTAssertEqual(stream.items.first?.kind, .assistant(text: "rewritten-4"))
        XCTAssertTrue(stream.hasMore, "Reset to rewritten tail must not preserve obsolete prefix hasMore=false")

        // Part B: Non-overlapping rewritten transcript verified via backward bridge page must also
        // reject continuity and replace the cache with the rewritten tail.
        let p1 = PaneKey.local(9001)
        let store = AgentStreamStore.shared
        store.clearPane(p1)
        store.hasCapability = { _, cap in cap == "agent-stream" || cap == "agent-media" }
        store.isConnected = { _ in true }

        func makePayload(items: [(UInt64, String)], hasMore: Bool, totalItems: UInt64) -> [String: Any] {
            [
                "AgentStreamV2": [
                    "pane": p1.id,
                    "supported": true,
                    "agent_kind": "claude",
                    "session_id": "sess-rewrite-gap",
                    "has_more": hasMore,
                    "total_items": totalItems,
                    "items": items.map { seq, text in
                        [
                            "seq": seq,
                            "timestamp_ms": 1000 + seq,
                            "kind": ["Assistant": ["text": text]],
                        ] as [String: Any]
                    },
                ]
            ]
        }

        var subscribeCount = 0
        var pageRequests: [UInt64] = []
        store.requestAsync = { obj, _, _, completion in
            if let dict = obj as? [String: Any], dict["SubscribeAgentV2"] != nil {
                subscribeCount += 1
                if subscribeCount == 1 {
                    completion(makePayload(
                        items: (UInt64(1)...50).map { ($0, "orig-\($0)") },
                        hasMore: false,
                        totalItems: 50
                    ))
                } else {
                    completion(makePayload(
                        items: (UInt64(101)...300).map { ($0, "rewritten-\($0)") },
                        hasMore: true,
                        totalItems: 300
                    ))
                }
                return
            }
            if let dict = obj as? [String: Any],
               let body = dict["AgentStreamPageV2"] as? [String: Any],
               let before = jsonUInt64(body["before_seq"]) {
                pageRequests.append(before)
                completion(makePayload(
                    items: (UInt64(1)...100).map { ($0, "rewritten-\($0)") },
                    hasMore: false,
                    totalItems: 300
                ))
                return
            }
            completion(nil)
        }

        store.subscribe(p1, preserveHistory: false)
        let liveStream = store.stream(for: p1)
        XCTAssertEqual(liveStream.items.map(\.seq), Array(UInt64(1)...50))

        store.unsubscribe(p1)
        store.subscribe(p1, preserveHistory: true)
        XCTAssertEqual(pageRequests, [101], "Non-overlapping tail must request a verification page before keeping cached prefix")
        XCTAssertEqual(liveStream.items.map(\.seq), Array(UInt64(101)...300))
        XCTAssertEqual(liveStream.items.first?.kind, .assistant(text: "rewritten-101"))
        XCTAssertTrue(liveStream.hasMore)
    }

    func testResumeSnapshotBridgesGapOver200NewItemsAndRetainsLoadedHistory() throws {
        try requireMetal()
        let p1 = PaneKey.local(9001)

        func makePayload(items: [(UInt64, String)], hasMore: Bool, totalItems: UInt64) -> [String: Any] {
            [
                "AgentStreamV2": [
                    "pane": p1.id,
                    "supported": true,
                    "agent_kind": "claude",
                    "session_id": "sess-gap-250",
                    "has_more": hasMore,
                    "total_items": totalItems,
                    "items": items.map { seq, text in
                        [
                            "seq": seq,
                            "timestamp_ms": 1000 + seq,
                            "kind": ["Assistant": ["text": text]],
                        ] as [String: Any]
                    },
                ]
            ]
        }

        var subscribes = 0
        var pageBeforeSeqs: [UInt64] = []
        SessionManager.shared.agentStreamCapabilityChecker = { _ in true }
        AgentStreamStore.shared.hasCapability = { _, cap in
            cap == "agent-stream" || cap == "agent-media"
        }
        AgentStreamStore.shared.isConnected = { _ in true }
        AgentStreamStore.shared.requestAsync = { obj, _, _, completion in
            if let dict = obj as? [String: Any], dict["SubscribeAgentV2"] != nil {
                subscribes += 1
                if subscribes == 1 {
                    completion(makePayload(
                        items: (UInt64(1)...50).map { ($0, "turn-\($0)") },
                        hasMore: false,
                        totalItems: 50
                    ))
                } else {
                    // 250 new items arrived while in Terminal (51...300); tail returns 101...300.
                    completion(makePayload(
                        items: (UInt64(101)...300).map { ($0, "turn-\($0)") },
                        hasMore: true,
                        totalItems: 300
                    ))
                }
                return
            }
            if let dict = obj as? [String: Any],
               let body = dict["AgentStreamPageV2"] as? [String: Any],
               let before = jsonUInt64(body["before_seq"]) {
                pageBeforeSeqs.append(before)
                if before == 101 {
                    // First bridge page leaves a remaining gap (61...100), forcing a second page.
                    completion(makePayload(
                        items: (UInt64(61)...100).map { ($0, "turn-\($0)") },
                        hasMore: true,
                        totalItems: 300
                    ))
                } else if before == 61 {
                    // Second bridge page overlaps cached prefix at 41...50 with matching content.
                    completion(makePayload(
                        items: (UInt64(41)...60).map { ($0, "turn-\($0)") },
                        hasMore: true,
                        totalItems: 300
                    ))
                } else if before == 41 {
                    // Final page verifies the rest of the cached prefix back to seq 1.
                    completion(makePayload(
                        items: (UInt64(1)...40).map { ($0, "turn-\($0)") },
                        hasMore: false,
                        totalItems: 300
                    ))
                } else {
                    completion(nil)
                }
                return
            }
            completion(nil)
        }
        SessionManager.shared.panes[p1] = try makePaneInfo(id: 9001, agentKind: "claude")

        let content = TabContentView(root: .leaf(p1), focused: p1, zoomed: nil)
        content.frame = CGRect(x: 0, y: 0, width: 900, height: 600)
        content.layoutPanes()
        defer { content.detachAll() }

        // Enter Chat -> loads initial [1...50].
        content.togglePaneChat(p1)
        let ctrl = try XCTUnwrap(content.chatController(for: p1))
        XCTAssertEqual(ctrl.viewModel.stream.items.map(\.seq), Array(UInt64(1)...50))
        XCTAssertFalse(ctrl.viewModel.stream.hasMore)

        // Switch to Terminal and back to Chat after >200 new items.
        content.togglePaneChat(p1)
        content.togglePaneChat(p1)

        XCTAssertEqual(subscribes, 2)
        XCTAssertEqual(pageBeforeSeqs, [101, 61, 41], "Backfill must verify and fetch contiguously back to the cached earliest seq")
        XCTAssertEqual(ctrl.viewModel.stream.items.map(\.seq), Array(UInt64(1)...300))
        XCTAssertFalse(ctrl.viewModel.stream.hasMore, "Merging back into cached prefix starting at seq 1 must preserve hasMore=false")
    }

    func testNonWorkingPaneInfoFlushesQueuedToolStartBeforeSuppressingLiveness() throws {
        let p1 = PaneKey.local(9001)
        let store = AgentStreamStore.shared
        let stream = store.stream(for: p1)
        let paneState = store.paneState(for: p1)
        var fakeNow: CFTimeInterval = 500.0
        store.nowProvider = { fakeNow }
        store.deltaCoalesceInterval = 0.05

        let workingInfo = try makePaneInfo(id: 9001, agentKind: "claude", status: "Working")
        SessionManager.shared.panes[p1] = workingInfo
        store.notePaneInfoUpdated(workingInfo)

        // Prime lastDeltaFlushTime so the next ToolCall within deltaCoalesceInterval queues on the frame timer.
        let initialAssistant: [String: Any] = [
            "pane": p1.id,
            "supported": true,
            "agent_kind": "claude",
            "session_id": "sess-queued-tool",
            "reset": false,
            "has_more": false,
            "total_items": 9,
            "items": [[
                "seq": 9,
                "timestamp_ms": 5009,
                "kind": ["Assistant": ["text": "starting command"]],
            ]],
        ]
        store.applyEvent(name: "AgentStreamV2", payload: initialAssistant, host: p1.host)
        store.flushPendingDeltas(for: p1)
        XCTAssertEqual(stream.items.count, 1)

        // Queue a ToolCall behind the coalescing frame timer.
        fakeNow += 0.005
        let queuedToolStart: [String: Any] = [
            "pane": p1.id,
            "supported": true,
            "agent_kind": "claude",
            "session_id": "sess-queued-tool",
            "reset": false,
            "has_more": false,
            "total_items": 10,
            "items": [[
                "seq": 10,
                "timestamp_ms": 5010,
                "kind": ["ToolCall": [
                    "call_id": "call-queued",
                    "name": "Bash",
                    "summary": "cargo check",
                    "is_diff": false,
                ]],
            ]],
        ]
        store.applyEvent(name: "AgentStreamV2", payload: queuedToolStart, host: p1.host)
        XCTAssertTrue(store.hasPendingDeltas(for: p1), "ToolCall within coalesce window must sit in pendingDeltas behind timer")
        XCTAssertNil(stream.activeToolRun)

        // Done arrives BEFORE the frame timer fires -> must flush pending batch and suppress seq 10.
        let doneInfo = try makePaneInfo(id: 9001, agentKind: "claude", status: "Done")
        SessionManager.shared.panes[p1] = doneInfo
        store.notePaneInfoUpdated(doneInfo)

        XCTAssertFalse(store.hasPendingDeltas(for: p1), "Non-working pane update must flush queued deltas before suppressing")
        XCTAssertEqual(paneState.suppressedThroughToolSeq, 10)
        let resolvedNow = AgentLiveToolState.resolve(
            agentStatus: paneState.agentStatus,
            activeToolRun: stream.activeToolRun,
            suppressedThroughToolSeq: paneState.suppressedThroughToolSeq
        )
        XCTAssertFalse(resolvedNow.isLiveWorking)
        XCTAssertNil(resolvedNow.activeToolLabel)

        // Let the original 0.05s frame timer window elapse: must remain settled (not live).
        RunLoop.main.run(until: Date().addingTimeInterval(0.08))
        let resolvedAfterTimer = AgentLiveToolState.resolve(
            agentStatus: paneState.agentStatus,
            activeToolRun: stream.activeToolRun,
            suppressedThroughToolSeq: paneState.suppressedThroughToolSeq
        )
        XCTAssertFalse(resolvedAfterTimer.isLiveWorking)
        XCTAssertNil(resolvedAfterTimer.activeToolLabel)

        // A subsequent newer ToolCall must remain eligible for immediate display.
        fakeNow += 0.2
        let laterToolStart: [String: Any] = [
            "pane": p1.id,
            "supported": true,
            "agent_kind": "claude",
            "session_id": "sess-queued-tool",
            "reset": false,
            "has_more": false,
            "total_items": 11,
            "items": [[
                "seq": 11,
                "timestamp_ms": 5011,
                "kind": ["ToolCall": [
                    "call_id": "call-next",
                    "name": "Bash",
                    "summary": "swift test",
                    "is_diff": false,
                ]],
            ]],
        ]
        store.applyEvent(name: "AgentStreamV2", payload: laterToolStart, host: p1.host)
        XCTAssertFalse(store.hasPendingDeltas(for: p1))
        let resolvedLater = AgentLiveToolState.resolve(
            agentStatus: paneState.agentStatus,
            activeToolRun: stream.activeToolRun,
            suppressedThroughToolSeq: paneState.suppressedThroughToolSeq
        )
        XCTAssertTrue(resolvedLater.isLiveWorking)
        XCTAssertEqual(resolvedLater.activeToolLabel, "Running swift test")
    }

    func testSubscribeAfterClearHostRebindsLivePaneStateWhileChatRemainsMounted() throws {
        try requireMetal()
        let p1 = PaneKey.local(9001)
        let store = AgentStreamStore.shared

        SessionManager.shared.agentStreamCapabilityChecker = { _ in true }
        store.hasCapability = { _, cap in cap == "agent-stream" || cap == "agent-media" }
        store.isConnected = { _ in true }
        store.requestAsync = { obj, _, _, completion in
            if let dict = obj as? [String: Any], dict["SubscribeAgentV2"] != nil {
                completion([
                    "AgentStreamV2": [
                        "pane": p1.id,
                        "supported": true,
                        "agent_kind": "claude",
                        "session_id": "sess-rebind",
                        "has_more": false,
                        "total_items": 1,
                        "items": [[
                            "seq": 1,
                            "timestamp_ms": 1001,
                            "kind": ["Assistant": ["text": "reconnected"]],
                        ]],
                    ]
                ])
                return
            }
            completion(nil)
        }
        SessionManager.shared.panes[p1] = try makePaneInfo(id: 9001, agentKind: nil)

        let content = TabContentView(root: .leaf(p1), focused: p1, zoomed: nil)
        content.frame = CGRect(x: 0, y: 0, width: 900, height: 600)
        content.layoutPanes()
        defer { content.detachAll() }

        // Open Chat while pane is a plain shell (no agent yet).
        content.togglePaneChat(p1)
        let ctrl = try XCTUnwrap(content.chatController(for: p1))
        let oldPaneState = ctrl.viewModel.paneState
        XCTAssertFalse(oldPaneState.hasAgent)

        // Disconnect clears host state while Chat stays mounted (no toggle off/on).
        store.clearHost(p1.host)

        // Reconnect updates pane metadata and calls subscribe directly.
        let idleAgentInfo = try makePaneInfo(id: 9001, agentKind: "claude", status: "Idle")
        SessionManager.shared.panes[p1] = idleAgentInfo
        store.subscribe(p1)

        let reboundPaneState = store.paneState(for: p1)
        XCTAssertFalse(reboundPaneState === oldPaneState)
        XCTAssertIdentical(ctrl.viewModel.paneState, reboundPaneState, "subscribe must rebind evicted AgentPaneLiveState to still-mounted Chat controller")
        XCTAssertTrue(ctrl.viewModel.paneState.hasAgent)
        XCTAssertEqual(ctrl.viewModel.paneState.agentStatus, .idle)

        // Subsequent PaneInfo updates must reach the mounted controller live.
        let workingInfo = try makePaneInfo(id: 9001, agentKind: "claude", status: "Working")
        SessionManager.shared.panes[p1] = workingInfo
        store.notePaneInfoUpdated(workingInfo)
        XCTAssertEqual(ctrl.viewModel.paneState.agentStatus, .working)
    }

    func testClosingDrawerClearsTerminalSearchForOwnerPaneEvenWhenAnotherPaneIsFocused() throws {
        try requireMetal()
        let p1 = PaneKey.local(9001)
        let p2 = PaneKey.local(9002)

        SessionManager.shared.agentStreamCapabilityChecker = { _ in true }
        AgentStreamStore.shared.hasCapability = { _, cap in cap == "agent-stream" }
        AgentStreamStore.shared.isConnected = { _ in false }
        SessionManager.shared.panes[p1] = try makePaneInfo(id: 9001, agentKind: "claude")
        SessionManager.shared.panes[p2] = try makePaneInfo(id: 9002, agentKind: nil)

        let tab = TabItem(
            root: .split(axis: .horizontal, ratio: 0.5, first: .leaf(p1), second: .leaf(p2)),
            focused: p1,
            zoomed: nil
        )
        let wc = TerminalWindowController(tabs: [tab], selectedIndex: 0, contentSize: NSSize(width: 1000, height: 640))
        let win = try XCTUnwrap(wc.window)
        win.orderFront(nil)
        win.layoutIfNeeded()
        let content = tab.content
        content.focus(p1)
        content.layoutPanes()
        defer { wc.keySequenceController.teardown(); content.detachAll(); wc.close() }

        let tv1 = try XCTUnwrap(content.views[p1])
        let tv2 = try XCTUnwrap(content.views[p2])

        // Enter Chat on p1, open ⌘J drawer, focus drawer terminal, and start a search.
        wc.togglePaneChat(nil)
        wc.toggleChatTerminalDrawer(nil)
        let chatCtrl = try XCTUnwrap(content.chatController(for: p1))
        win.makeFirstResponder(tv1)
        wc.showFind(nil)

        let bar = try XCTUnwrap(content.findBar)
        var clearedPanes: [PaneKey] = []
        bar.searchDirectionObserverForTesting = { _ in }
        bar.clearSearchSenderForTesting = { clearedPanes.append($0) }
        bar.searchFieldForTesting.stringValue = "needle"
        bar.findPrevious(nil)
        bar.handleSearchOutcome(found: false)
        XCTAssertEqual(bar.lastQueryForTesting, "needle")
        XCTAssertEqual(bar.statusTextForTesting, "No matches")
        XCTAssertEqual(content.findBarOwnerPane, p1)
        XCTAssertFalse(bar.isHidden)

        // Move focus to p2, then close p1's drawer: clear request must target p1 (owner), not p2.
        content.focus(p2)
        XCTAssertEqual(content.focusedPane, p2)
        XCTAssertTrue(win.firstResponder === tv2)

        content.setChatDrawerOpen(false, for: p1)
        XCTAssertEqual(clearedPanes, [p1], "Closing p1's drawer must clear daemon search on p1 even while p2 is focused")
        XCTAssertEqual(bar.lastQueryForTesting, "")
        XCTAssertEqual(bar.statusTextForTesting, "")
        XCTAssertTrue(bar.isHidden)
        XCTAssertNil(content.findBarOwnerPane)
        XCTAssertEqual(content.focusedPane, p2)
        XCTAssertTrue(win.firstResponder === tv2, "Closing another pane's drawer must not steal focus from p2")

        // Reopening p1's drawer leaves the cleared search hidden and clean.
        content.setChatDrawerOpen(true, for: p1)
        XCTAssertTrue(bar.isHidden)
        XCTAssertEqual(bar.lastQueryForTesting, "")

        // Also verify closing via ⌘J while p1's FindBar is focused clears search and restores Chat focus.
        content.focus(p1)
        win.makeFirstResponder(tv1)
        wc.showFind(nil)
        bar.searchFieldForTesting.stringValue = "second"
        bar.findNext(nil)
        XCTAssertTrue(content.isTerminalFindBarFocused(for: p1))
        wc.toggleChatTerminalDrawer(nil)
        XCTAssertEqual(clearedPanes, [p1, p1])
        XCTAssertTrue(bar.isHidden)
        XCTAssertEqual(bar.lastQueryForTesting, "")
        XCTAssertTrue(win.firstResponder === chatCtrl.preferredFirstResponder)
    }

    func testRewrittenPrefixIsNotRetainedEvenWhenResumedTailItemsMatch() {
        let p1 = PaneKey.local(9001)
        let store = AgentStreamStore.shared
        store.clearPane(p1)
        store.hasCapability = { _, cap in cap == "agent-stream" || cap == "agent-media" }
        store.isConnected = { _ in true }

        func makePayload(items: [(UInt64, String)], hasMore: Bool, totalItems: UInt64) -> [String: Any] {
            [
                "AgentStreamV2": [
                    "pane": p1.id,
                    "supported": true,
                    "agent_kind": "claude",
                    "session_id": "sess-rewrite-prefix",
                    "has_more": hasMore,
                    "total_items": totalItems,
                    "items": items.map { seq, text in
                        [
                            "seq": seq,
                            "timestamp_ms": 1000 + seq,
                            "kind": ["Assistant": ["text": text]],
                        ] as [String: Any]
                    },
                ]
            ]
        }

        var subscribes = 0
        var pageRequests: [UInt64] = []
        store.requestAsync = { obj, _, _, completion in
            if let dict = obj as? [String: Any], dict["SubscribeAgentV2"] != nil {
                subscribes += 1
                if subscribes == 1 {
                    // Initial tail [51...250]
                    completion(makePayload(
                        items: (UInt64(51)...250).map { ($0, "shared-\($0)") },
                        hasMore: true,
                        totalItems: 250
                    ))
                } else {
                    // Resumed tail has IDENTICAL items at [51...250], while [1...50] was rewritten.
                    completion(makePayload(
                        items: (UInt64(51)...250).map { ($0, "shared-\($0)") },
                        hasMore: true,
                        totalItems: 250
                    ))
                }
                return
            }
            if let dict = obj as? [String: Any],
               let body = dict["AgentStreamPageV2"] as? [String: Any],
               let before = jsonUInt64(body["before_seq"]) {
                pageRequests.append(before)
                if subscribes == 1 {
                    completion(makePayload(
                        items: (UInt64(1)...50).map { ($0, "orig-\($0)") },
                        hasMore: false,
                        totalItems: 250
                    ))
                } else {
                    completion(makePayload(
                        items: (UInt64(1)...50).map { ($0, "rewritten-\($0)") },
                        hasMore: false,
                        totalItems: 250
                    ))
                }
                return
            }
            completion(nil)
        }

        store.subscribe(p1, preserveHistory: false)
        store.loadOlder(p1)
        let stream = store.stream(for: p1)
        XCTAssertEqual(stream.items.map(\.seq), Array(UInt64(1)...250))
        XCTAssertEqual(stream.items.first?.kind, .assistant(text: "orig-1"))
        XCTAssertFalse(stream.hasMore)

        // Switch away and resume: matching tail items must NOT cause obsolete orig-1...orig-50 to survive.
        store.unsubscribe(p1)
        store.subscribe(p1, preserveHistory: true)
        XCTAssertEqual(pageRequests, [51, 51])
        XCTAssertEqual(stream.items.map(\.seq), Array(UInt64(51)...250))
        XCTAssertEqual(stream.items.first?.kind, .assistant(text: "shared-51"))
        XCTAssertTrue(stream.hasMore)
    }

    func testResumedSnapshotDoesNotShowCompletedSessionAsWorkingWhenDoneArrivedBeforeSnapshot() throws {
        let p1 = PaneKey.local(9001)
        let store = AgentStreamStore.shared
        store.clearPane(p1)
        var fakeNow: CFTimeInterval = 700.0
        store.nowProvider = { fakeNow }
        store.deltaCoalesceInterval = 0.04
        store.hasCapability = { _, cap in cap == "agent-stream" || cap == "agent-media" }
        store.isConnected = { _ in true }

        func assistantItem(_ seq: UInt64, _ text: String) -> [String: Any] {
            [
                "seq": seq,
                "timestamp_ms": 1000 + seq,
                "kind": ["Assistant": ["text": text]],
            ]
        }
        func toolCallItem(_ seq: UInt64, callId: String, summary: String) -> [String: Any] {
            [
                "seq": seq,
                "timestamp_ms": 1000 + seq,
                "kind": ["ToolCall": [
                    "call_id": callId,
                    "name": "Bash",
                    "summary": summary,
                    "is_diff": false,
                ]],
            ]
        }
        func wrapSnapshot(items: [[String: Any]], hasMore: Bool, totalItems: UInt64) -> [String: Any] {
            [
                "AgentStreamV2": [
                    "pane": p1.id,
                    "supported": true,
                    "agent_kind": "claude",
                    "session_id": "sess-settled-resume",
                    "has_more": hasMore,
                    "total_items": totalItems,
                    "items": items,
                ]
            ]
        }

        var subscribes = 0
        store.requestAsync = { obj, _, _, completion in
            if let dict = obj as? [String: Any], dict["SubscribeAgentV2"] != nil {
                subscribes += 1
                if subscribes == 1 {
                    completion(wrapSnapshot(
                        items: (UInt64(1)...20).map { assistantItem($0, "turn-\($0)") },
                        hasMore: false,
                        totalItems: 20
                    ))
                } else {
                    // Resumed tail ends in an unmatched ToolCall at seq 250 (started while in Terminal).
                    var items = (UInt64(51)...249).map { assistantItem($0, "turn-\($0)") }
                    items.append(toolCallItem(250, callId: "call-orphaned", summary: "cargo build"))
                    completion(wrapSnapshot(items: items, hasMore: true, totalItems: 250))
                }
                return
            }
            if let dict = obj as? [String: Any], dict["AgentStreamPageV2"] != nil {
                completion(wrapSnapshot(
                    items: (UInt64(1)...50).map { assistantItem($0, "turn-\($0)") },
                    hasMore: false,
                    totalItems: 250
                ))
                return
            }
            completion(nil)
        }

        let workingInfo = try makePaneInfo(id: 9001, agentKind: "claude", status: "Working")
        SessionManager.shared.panes[p1] = workingInfo
        store.subscribe(p1, preserveHistory: false)
        let stream = store.stream(for: p1)
        let paneState = store.paneState(for: p1)
        XCTAssertEqual(stream.items.count, 20)

        // Switch to Terminal; agent finishes (Done) without emitting a ToolResult for seq 250.
        store.unsubscribe(p1)
        let doneInfo = try makePaneInfo(id: 9001, agentKind: "claude", status: "Done")
        SessionManager.shared.panes[p1] = doneInfo
        store.notePaneInfoUpdated(doneInfo)
        XCTAssertEqual(paneState.suppressedThroughToolSeq, 0, "seq 250 was not yet loaded when Done arrived")

        // Resume Chat: snapshot + backfill load unmatched ToolCall(seq: 250) on an already-Done pane.
        store.subscribe(p1, preserveHistory: true)
        XCTAssertEqual(stream.items.count, 250)
        XCTAssertEqual(paneState.suppressedThroughToolSeq, 250)
        let resolvedAfterResume = AgentLiveToolState.resolve(
            agentStatus: paneState.agentStatus,
            activeToolRun: stream.activeToolRun,
            suppressedThroughToolSeq: paneState.suppressedThroughToolSeq
        )
        XCTAssertFalse(resolvedAfterResume.isLiveWorking, "Completed session must not show Working after history resumes")
        XCTAssertNil(resolvedAfterResume.activeToolLabel)

        // A genuinely newer live ToolCall(seq: 251) must still surface immediately.
        fakeNow += 0.2
        store.applyEvent(
            name: "AgentStreamV2",
            payload: [
                "pane": p1.id,
                "supported": true,
                "agent_kind": "claude",
                "session_id": "sess-settled-resume",
                "reset": false,
                "has_more": false,
                "total_items": 251,
                "items": [toolCallItem(251, callId: "call-fresh", summary: "swift test")],
            ],
            host: p1.host
        )
        let resolvedAfterNewTool = AgentLiveToolState.resolve(
            agentStatus: paneState.agentStatus,
            activeToolRun: stream.activeToolRun,
            suppressedThroughToolSeq: paneState.suppressedThroughToolSeq
        )
        XCTAssertTrue(resolvedAfterNewTool.isLiveWorking)
        XCTAssertEqual(resolvedAfterNewTool.activeToolLabel, "Running swift test")
    }

    func testResumeSnapshotBridges1400NewItemsGapAndRetainsFetchedPagesWhenExceedingCeiling() {
        let p1 = PaneKey.local(9001)
        let store = AgentStreamStore.shared
        store.clearPane(p1)
        store.hasCapability = { _, cap in cap == "agent-stream" || cap == "agent-media" }
        store.isConnected = { _ in true }

        func makePayload(range: ClosedRange<UInt64>, hasMore: Bool, totalItems: UInt64, sessionId: String) -> [String: Any] {
            [
                "AgentStreamV2": [
                    "pane": p1.id,
                    "supported": true,
                    "agent_kind": "claude",
                    "session_id": sessionId,
                    "has_more": hasMore,
                    "total_items": totalItems,
                    "items": range.map { seq in
                        [
                            "seq": seq,
                            "timestamp_ms": 1000 + seq,
                            "kind": ["Assistant": ["text": "item-\(seq)"]],
                        ] as [String: Any]
                    },
                ]
            ]
        }

        // Part A: Exactly 1,400 new items arrive while in Terminal (51...1450) -> requires 9 pages of 150.
        var subscribes = 0
        var pageCount = 0
        store.requestAsync = { obj, _, _, completion in
            if let dict = obj as? [String: Any], dict["SubscribeAgentV2"] != nil {
                subscribes += 1
                if subscribes == 1 {
                    completion(makePayload(range: 1...50, hasMore: false, totalItems: 50, sessionId: "sess-1400"))
                } else {
                    completion(makePayload(range: 1251...1450, hasMore: true, totalItems: 1450, sessionId: "sess-1400"))
                }
                return
            }
            if let dict = obj as? [String: Any],
               let body = dict["AgentStreamPageV2"] as? [String: Any],
               let before = jsonUInt64(body["before_seq"]),
               let limit = jsonUInt64(body["limit"]) {
                pageCount += 1
                let end = before - 1
                let start = end >= limit ? (end - limit + 1) : 1
                completion(makePayload(
                    range: start...end,
                    hasMore: start > 1,
                    totalItems: 1450,
                    sessionId: "sess-1400"
                ))
                return
            }
            completion(nil)
        }

        store.subscribe(p1, preserveHistory: false)
        let stream = store.stream(for: p1)
        XCTAssertEqual(stream.items.count, 50)
        XCTAssertFalse(stream.hasMore)

        store.unsubscribe(p1)
        store.subscribe(p1, preserveHistory: true)
        XCTAssertEqual(pageCount, 9, "1,400-item gap must page past the old 8-page limit to reconnect with cached history")
        XCTAssertEqual(stream.items.count, 1450)
        XCTAssertEqual(stream.items.first?.seq, 1)
        XCTAssertEqual(stream.items.last?.seq, 1450)
        XCTAssertFalse(stream.hasMore)

        // Part B: 4,600 new items arrive (exceeds 4,500 history ceiling) -> retains contiguous fetched
        // pages up to the 4,500-item ceiling instead of reverting to just the 200-item tail.
        store.clearPane(p1)
        subscribes = 0
        pageCount = 0
        let totalLarge: UInt64 = 4650
        store.requestAsync = { obj, _, _, completion in
            if let dict = obj as? [String: Any], dict["SubscribeAgentV2"] != nil {
                subscribes += 1
                if subscribes == 1 {
                    completion(makePayload(range: 1...50, hasMore: false, totalItems: 50, sessionId: "sess-4600"))
                } else {
                    completion(makePayload(range: (totalLarge - 199)...totalLarge, hasMore: true, totalItems: totalLarge, sessionId: "sess-4600"))
                }
                return
            }
            if let dict = obj as? [String: Any],
               let body = dict["AgentStreamPageV2"] as? [String: Any],
               let before = jsonUInt64(body["before_seq"]),
               let limit = jsonUInt64(body["limit"]) {
                pageCount += 1
                let end = before - 1
                let start = end >= limit ? (end - limit + 1) : 1
                completion(makePayload(
                    range: start...end,
                    hasMore: start > 1,
                    totalItems: totalLarge,
                    sessionId: "sess-4600"
                ))
                return
            }
            completion(nil)
        }

        store.subscribe(p1, preserveHistory: false)
        let largeStream = store.stream(for: p1)
        store.unsubscribe(p1)
        store.subscribe(p1, preserveHistory: true)

        XCTAssertEqual(largeStream.items.count, largeStream.maxItems * 3)
        XCTAssertEqual(largeStream.items.first?.seq, totalLarge - UInt64(largeStream.maxItems * 3) + 1)
        XCTAssertEqual(largeStream.items.last?.seq, totalLarge)
        XCTAssertTrue(largeStream.hasMore)
    }

    func testLiveToolStartSurfacesImmediatelyWhileResumeHistoryBackfillPageIsPending() throws {
        let p1 = PaneKey.local(9001)
        let store = AgentStreamStore.shared
        store.clearPane(p1)
        var fakeNow: CFTimeInterval = 900.0
        store.nowProvider = { fakeNow }
        store.deltaCoalesceInterval = 0.04
        store.hasCapability = { _, cap in cap == "agent-stream" || cap == "agent-media" }
        store.isConnected = { _ in true }

        func makePayload(range: ClosedRange<UInt64>, hasMore: Bool, totalItems: UInt64) -> [String: Any] {
            [
                "AgentStreamV2": [
                    "pane": p1.id,
                    "supported": true,
                    "agent_kind": "claude",
                    "session_id": "sess-live-during-backfill",
                    "has_more": hasMore,
                    "total_items": totalItems,
                    "items": range.map { seq in
                        [
                            "seq": seq,
                            "timestamp_ms": 1000 + seq,
                            "kind": ["Assistant": ["text": "turn-\(seq)"]],
                        ] as [String: Any]
                    },
                ]
            ]
        }

        var subscribes = 0
        var heldPageCompletion: (@MainActor @Sendable (Any?) -> Void)?
        store.requestAsync = { obj, _, _, completion in
            if let dict = obj as? [String: Any], dict["SubscribeAgentV2"] != nil {
                subscribes += 1
                if subscribes == 1 {
                    completion(makePayload(range: 1...50, hasMore: false, totalItems: 50))
                } else {
                    completion(makePayload(range: 101...300, hasMore: true, totalItems: 300))
                }
                return
            }
            if let dict = obj as? [String: Any], dict["AgentStreamPageV2"] != nil {
                // Hold the backfill page open to simulate an in-flight network/daemon request.
                heldPageCompletion = completion
                return
            }
            completion(nil)
        }

        let idleInfo = try makePaneInfo(id: 9001, agentKind: "claude", status: "Idle")
        SessionManager.shared.panes[p1] = idleInfo
        store.subscribe(p1, preserveHistory: false)
        let stream = store.stream(for: p1)
        let paneState = store.paneState(for: p1)
        XCTAssertEqual(stream.items.map(\.seq), Array(UInt64(1)...50))

        // Resume with a gap while holding the backfill page response.
        store.unsubscribe(p1)
        store.subscribe(p1, preserveHistory: true)
        XCTAssertNotNil(heldPageCompletion, "Backfill page request must be in flight")
        XCTAssertEqual(stream.items.map(\.seq), Array(UInt64(101)...300), "Fresh tail must be visible immediately while older pages are fetched")

        // Deliver a live ToolCall while the page request is still unanswered.
        fakeNow += 0.2
        store.applyEvent(
            name: "AgentStreamV2",
            payload: [
                "pane": p1.id,
                "supported": true,
                "agent_kind": "claude",
                "session_id": "sess-live-during-backfill",
                "reset": false,
                "has_more": false,
                "total_items": 301,
                "items": [[
                    "seq": 301,
                    "timestamp_ms": 1301,
                    "kind": ["ToolCall": [
                        "call_id": "call-live-during-page",
                        "name": "Bash",
                        "summary": "cargo test",
                        "is_diff": false,
                    ]],
                ]],
            ],
            host: p1.host
        )
        XCTAssertFalse(store.hasPendingDeltas(for: p1), "Live tool start must flush immediately while backfill page is pending")
        XCTAssertEqual(stream.items.last?.seq, 301)
        XCTAssertEqual(stream.activeToolRun?.seq, 301)
        let liveBeforePageCompletes = AgentLiveToolState.resolve(
            agentStatus: paneState.agentStatus,
            activeToolRun: stream.activeToolRun,
            suppressedThroughToolSeq: paneState.suppressedThroughToolSeq
        )
        XCTAssertTrue(liveBeforePageCompletes.isLiveWorking)
        XCTAssertEqual(liveBeforePageCompletes.activeToolLabel, "Running cargo test")

        // Release the held page: verified older items prepend without clobbering the live tool start.
        let revBeforePrepend = stream.liveUpdateRevision
        heldPageCompletion?(makePayload(range: 1...100, hasMore: false, totalItems: 300))
        XCTAssertEqual(stream.items.map(\.seq), Array(UInt64(1)...301))
        XCTAssertFalse(stream.hasMore)
        XCTAssertEqual(stream.liveUpdateRevision, revBeforePrepend, "Prepending verified older pages must not bump liveUpdateRevision")
        XCTAssertEqual(stream.activeToolRun?.seq, 301)
        let liveAfterPageCompletes = AgentLiveToolState.resolve(
            agentStatus: paneState.agentStatus,
            activeToolRun: stream.activeToolRun,
            suppressedThroughToolSeq: paneState.suppressedThroughToolSeq
        )
        XCTAssertTrue(liveAfterPageCompletes.isLiveWorking)
        XCTAssertEqual(liveAfterPageCompletes.activeToolLabel, "Running cargo test")
    }

    func testTransferringFindBarToAnotherPaneClearsDrawerSearchBeforeSwitchingOwner() throws {
        try requireMetal()
        let p1 = PaneKey.local(9001)
        let p2 = PaneKey.local(9002)

        SessionManager.shared.agentStreamCapabilityChecker = { _ in true }
        AgentStreamStore.shared.hasCapability = { _, cap in cap == "agent-stream" }
        AgentStreamStore.shared.isConnected = { _ in false }
        SessionManager.shared.panes[p1] = try makePaneInfo(id: 9001, agentKind: "claude")
        SessionManager.shared.panes[p2] = try makePaneInfo(id: 9002, agentKind: nil)

        let tab = TabItem(
            root: .split(axis: .horizontal, ratio: 0.5, first: .leaf(p1), second: .leaf(p2)),
            focused: p1,
            zoomed: nil
        )
        let wc = TerminalWindowController(tabs: [tab], selectedIndex: 0, contentSize: NSSize(width: 1000, height: 640))
        let win = try XCTUnwrap(wc.window)
        win.orderFront(nil)
        win.layoutIfNeeded()
        let content = tab.content
        content.focus(p1)
        content.layoutPanes()
        defer { wc.keySequenceController.teardown(); content.detachAll(); wc.close() }

        let tv1 = try XCTUnwrap(content.views[p1])

        // Start a search inside p1's Chat terminal drawer.
        wc.togglePaneChat(nil)
        wc.toggleChatTerminalDrawer(nil)
        win.makeFirstResponder(tv1)
        wc.showFind(nil)

        let bar = try XCTUnwrap(content.findBar)
        var clearedPanes: [PaneKey] = []
        bar.searchDirectionObserverForTesting = { _ in }
        bar.clearSearchSenderForTesting = { clearedPanes.append($0) }
        bar.searchFieldForTesting.stringValue = "drawer-needle"
        bar.findPrevious(nil)
        bar.handleSearchOutcome(found: false)
        XCTAssertEqual(content.findBarOwnerPane, p1)
        XCTAssertEqual(bar.lastQueryForTesting, "drawer-needle")
        XCTAssertEqual(bar.statusTextForTesting, "No matches")

        // Focus p2 and invoke ⌘F to transfer FindBar ownership to p2 -> must clear p1's search first.
        content.focus(p2)
        wc.showFind(nil)
        XCTAssertEqual(clearedPanes, [p1], "Transferring FindBar to p2 must clear p1's drawer search first")
        XCTAssertEqual(content.findBarOwnerPane, p2)
        XCTAssertFalse(bar.isHidden)
        XCTAssertEqual(bar.lastQueryForTesting, "")
        XCTAssertEqual(bar.statusTextForTesting, "")

        // Closing p1's drawer afterward must leave p2's active FindBar intact.
        content.setChatDrawerOpen(false, for: p1)
        XCTAssertEqual(clearedPanes, [p1])
        XCTAssertFalse(bar.isHidden)
        XCTAssertEqual(content.findBarOwnerPane, p2)
    }

    func testVerifiedContinuityIgnoresChangedCwdOnSameAbsoluteMediaPathButDetectsPathAndInlineChanges() {
        let absPathA = AgentMediaRef.path(
            id: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            path: "/tmp/screens/shot.png",
            cwd: "/workspace/old-cwd",
            mime: "image/png",
            alt: "screen"
        )
        let absPathB = AgentMediaRef.path(
            id: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            path: "/tmp/screens/shot.png",
            cwd: "/workspace/new-cwd",
            mime: "image/png",
            alt: "screen"
        )
        let absPathDifferent = AgentMediaRef.path(
            id: "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc",
            path: "/tmp/screens/other.png",
            cwd: "/workspace/new-cwd",
            mime: "image/png",
            alt: "screen"
        )
        let relPathA = AgentMediaRef.path(
            id: "1111111111111111111111111111111111111111111111111111111111111111",
            path: "shot.png",
            cwd: "/workspace/a",
            mime: "image/png",
            alt: "screen"
        )
        let relPathB = AgentMediaRef.path(
            id: "2222222222222222222222222222222222222222222222222222222222222222",
            path: "shot.png",
            cwd: "/workspace/b",
            mime: "image/png",
            alt: "screen"
        )
        let inlineA = AgentMediaRef.inline(
            id: "3333333333333333333333333333333333333333333333333333333333333333",
            mime: "image/png",
            width: 10,
            height: 10,
            byteLen: 42,
            alt: nil
        )
        let inlineB = AgentMediaRef.inline(
            id: "4444444444444444444444444444444444444444444444444444444444444444",
            mime: "image/png",
            width: 10,
            height: 10,
            byteLen: 42,
            alt: nil
        )

        let itemA = AgentItem(seq: 10, timestampMs: 1010, kind: .assistant(text: "see image"), attachments: [absPathA])
        let itemB = AgentItem(seq: 10, timestampMs: 1010, kind: .assistant(text: "see image"), attachments: [absPathB])
        let itemDiffPath = AgentItem(seq: 10, timestampMs: 1010, kind: .assistant(text: "see image"), attachments: [absPathDifferent])
        let itemRelA = AgentItem(seq: 10, timestampMs: 1010, kind: .assistant(text: "see image"), attachments: [relPathA])
        let itemRelB = AgentItem(seq: 10, timestampMs: 1010, kind: .assistant(text: "see image"), attachments: [relPathB])
        let itemInlineA = AgentItem(seq: 10, timestampMs: 1010, kind: .assistant(text: "see image"), attachments: [inlineA])
        let itemInlineB = AgentItem(seq: 10, timestampMs: 1010, kind: .assistant(text: "see image"), attachments: [inlineB])

        XCTAssertEqual(PaneAgentStream.verifiedContinuity(cached: [itemA], incoming: [itemB]), true)
        XCTAssertEqual(PaneAgentStream.verifiedContinuity(cached: [itemA], incoming: [itemDiffPath]), false)
        XCTAssertEqual(PaneAgentStream.verifiedContinuity(cached: [itemRelA], incoming: [itemRelB]), false)
        XCTAssertEqual(PaneAgentStream.verifiedContinuity(cached: [itemInlineA], incoming: [itemInlineB]), false)

        // End-to-end backfill check: reparsed page with changed cwd + derived media ID on the same
        // absolute image path must still verify and retain the older prefix.
        let p1 = PaneKey.local(9001)
        let store = AgentStreamStore.shared
        store.clearPane(p1)
        store.hasCapability = { _, cap in cap == "agent-stream" || cap == "agent-media" }
        store.isConnected = { _ in true }

        func makePayload(range: ClosedRange<UInt64>, cwd: String, mediaID: String, hasMore: Bool, totalItems: UInt64) -> [String: Any] {
            [
                "AgentStreamV2": [
                    "pane": p1.id,
                    "supported": true,
                    "agent_kind": "claude",
                    "session_id": "sess-cwd-media",
                    "has_more": hasMore,
                    "total_items": totalItems,
                    "items": range.map { seq -> [String: Any] in
                        var dict: [String: Any] = [
                            "seq": seq,
                            "timestamp_ms": 1000 + seq,
                            "kind": ["Assistant": ["text": "turn-\(seq)"]],
                        ]
                        if seq == 10 {
                            dict["attachments"] = [[
                                "Path": [
                                    "id": mediaID,
                                    "path": "/tmp/screens/shot.png",
                                    "cwd": cwd,
                                    "mime": "image/png",
                                    "alt": "screen",
                                ]
                            ]]
                        }
                        return dict
                    },
                ]
            ]
        }

        var subscribes = 0
        store.requestAsync = { obj, _, _, completion in
            if let dict = obj as? [String: Any], dict["SubscribeAgentV2"] != nil {
                subscribes += 1
                if subscribes == 1 {
                    completion(makePayload(
                        range: 1...50,
                        cwd: "/workspace/old-cwd",
                        mediaID: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                        hasMore: false,
                        totalItems: 50
                    ))
                } else {
                    completion(makePayload(
                        range: 101...300,
                        cwd: "/workspace/new-cwd",
                        mediaID: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                        hasMore: true,
                        totalItems: 300
                    ))
                }
                return
            }
            if let dict = obj as? [String: Any], dict["AgentStreamPageV2"] != nil {
                completion(makePayload(
                    range: 1...100,
                    cwd: "/workspace/new-cwd",
                    mediaID: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                    hasMore: false,
                    totalItems: 300
                ))
                return
            }
            completion(nil)
        }

        store.subscribe(p1, preserveHistory: false)
        let stream = store.stream(for: p1)
        XCTAssertEqual(stream.items.count, 50)

        store.unsubscribe(p1)
        store.subscribe(p1, preserveHistory: true)
        XCTAssertEqual(stream.items.map(\.seq), Array(UInt64(1)...300))
        XCTAssertFalse(stream.hasMore)
    }

    func testInterruptedHistoryBackfillResumesOnNextChatSwitchWithSameTailAndClearsOnCompletionOrReset() {
        let p1 = PaneKey.local(9001)
        let store = AgentStreamStore.shared
        store.clearPane(p1)
        store.hasCapability = { _, cap in cap == "agent-stream" || cap == "agent-media" }
        store.isConnected = { _ in true }

        func makePayload(range: ClosedRange<UInt64>, hasMore: Bool, totalItems: UInt64, prefix: String = "turn") -> [String: Any] {
            [
                "AgentStreamV2": [
                    "pane": p1.id,
                    "supported": true,
                    "agent_kind": "claude",
                    "session_id": "sess-interrupted",
                    "has_more": hasMore,
                    "total_items": totalItems,
                    "items": range.map { seq in
                        [
                            "seq": seq,
                            "timestamp_ms": 1000 + seq,
                            "kind": ["Assistant": ["text": "\(prefix)-\(seq)"]],
                        ] as [String: Any]
                    },
                ]
            ]
        }

        var subscribes = 0
        var heldPages: [@MainActor @Sendable (Any?) -> Void] = []
        store.requestAsync = { obj, _, _, completion in
            if let dict = obj as? [String: Any], dict["SubscribeAgentV2"] != nil {
                subscribes += 1
                if subscribes == 1 {
                    completion(makePayload(range: 1...50, hasMore: false, totalItems: 50))
                } else {
                    // Both resume switches return the exact same tail [101...300].
                    completion(makePayload(range: 101...300, hasMore: true, totalItems: 300))
                }
                return
            }
            if let dict = obj as? [String: Any], dict["AgentStreamPageV2"] != nil {
                heldPages.append(completion)
                return
            }
            completion(nil)
        }

        // Initial load: [1...50].
        store.subscribe(p1, preserveHistory: false)
        let stream = store.stream(for: p1)
        XCTAssertEqual(stream.items.map(\.seq), Array(UInt64(1)...50))

        // Switch to Terminal and back: tail [101...300] replaces displayed items and starts page #1.
        store.unsubscribe(p1)
        store.subscribe(p1, preserveHistory: true)
        XCTAssertEqual(heldPages.count, 1)
        XCTAssertEqual(stream.items.map(\.seq), Array(UInt64(101)...300))

        // Interrupt by switching back to Terminal while page #1 is still in flight, then return to Chat
        // with the exact same tail [101...300]. Must restart backfill (page #2).
        store.unsubscribe(p1)
        store.subscribe(p1, preserveHistory: true)
        XCTAssertEqual(heldPages.count, 2, "Next preserved Chat switch must resume interrupted backfill even with identical tail")

        // Stale page #1 completing late (even with mismatched text) must be ignored by generation guard.
        heldPages[0](makePayload(range: 1...100, hasMore: false, totalItems: 300, prefix: "stale"))
        XCTAssertEqual(stream.items.map(\.seq), Array(UInt64(101)...300))

        // Active page #2 completes: full history [1...300] is restored and saved context clears.
        heldPages[1](makePayload(range: 1...100, hasMore: false, totalItems: 300))
        XCTAssertEqual(stream.items.map(\.seq), Array(UInt64(1)...300))
        XCTAssertFalse(stream.hasMore)

        // Verify a live transcript reset clears any interrupted backfill context so it does not fire later.
        store.unsubscribe(p1)
        heldPages.removeAll()
        var resetSubscribes = 0
        store.requestAsync = { obj, _, _, completion in
            if let dict = obj as? [String: Any], dict["SubscribeAgentV2"] != nil {
                resetSubscribes += 1
                if resetSubscribes == 1 {
                    completion(makePayload(range: 401...600, hasMore: true, totalItems: 600))
                } else {
                    completion([
                        "AgentStreamV2": [
                            "pane": p1.id,
                            "supported": true,
                            "agent_kind": "claude",
                            "session_id": "sess-after-reset",
                            "has_more": true,
                            "total_items": 205,
                            "items": (UInt64(6)...205).map { seq in
                                [
                                    "seq": seq,
                                    "timestamp_ms": 2000 + seq,
                                    "kind": ["Assistant": ["text": "new-\(seq)"]],
                                ] as [String: Any]
                            },
                        ]
                    ])
                }
                return
            }
            if let dict = obj as? [String: Any], dict["AgentStreamPageV2"] != nil {
                heldPages.append(completion)
                return
            }
            completion(nil)
        }
        store.subscribe(p1, preserveHistory: true)
        XCTAssertEqual(heldPages.count, 1)

        // Live reset arrives while page is held -> clears saved backfill context.
        store.deltaCoalesceInterval = 0
        store.applyEvent(
            name: "AgentStreamV2",
            payload: [
                "pane": p1.id,
                "supported": true,
                "agent_kind": "claude",
                "session_id": "sess-after-reset",
                "reset": true,
                "has_more": true,
                "total_items": 205,
                "items": (UInt64(6)...205).map { seq in
                    [
                        "seq": seq,
                        "timestamp_ms": 2000 + seq,
                        "kind": ["Assistant": ["text": "new-\(seq)"]],
                    ] as [String: Any]
                },
            ],
            host: p1.host
        )
        store.unsubscribe(p1)
        store.subscribe(p1, preserveHistory: true)
        XCTAssertEqual(heldPages.count, 1, "Transcript reset must discard prior saved backfill context")
    }

    func testLiveUpdatesExceedingMaxItemsDuringHeldBackfillKeepTranscriptContiguous() {
        let p1 = PaneKey.local(9001)
        let store = AgentStreamStore.shared
        store.clearPane(p1)
        store.deltaCoalesceInterval = 0
        store.hasCapability = { _, cap in cap == "agent-stream" || cap == "agent-media" }
        store.isConnected = { _ in true }

        func makeItems(_ range: ClosedRange<UInt64>) -> [[String: Any]] {
            range.map { seq in
                [
                    "seq": seq,
                    "timestamp_ms": 1000 + seq,
                    "kind": ["Assistant": ["text": "turn-\(seq)"]],
                ] as [String: Any]
            }
        }
        func makeSnapshot(range: ClosedRange<UInt64>, hasMore: Bool, totalItems: UInt64, sessionId: String) -> [String: Any] {
            [
                "AgentStreamV2": [
                    "pane": p1.id,
                    "supported": true,
                    "agent_kind": "claude",
                    "session_id": sessionId,
                    "has_more": hasMore,
                    "total_items": totalItems,
                    "items": makeItems(range),
                ]
            ]
        }

        // Part A: 1,301 live appends cross maxItems (1,500) while the backfill page is held.
        // Backfill ceiling protection retains seq 101 so the merged transcript is contiguous 1...1601.
        var subscribes = 0
        var heldPage: (@MainActor @Sendable (Any?) -> Void)?
        store.requestAsync = { obj, _, _, completion in
            if let dict = obj as? [String: Any], dict["SubscribeAgentV2"] != nil {
                subscribes += 1
                if subscribes == 1 {
                    completion(makeSnapshot(range: 1...50, hasMore: false, totalItems: 50, sessionId: "sess-live-trim"))
                } else {
                    completion(makeSnapshot(range: 101...300, hasMore: true, totalItems: 300, sessionId: "sess-live-trim"))
                }
                return
            }
            if let dict = obj as? [String: Any], dict["AgentStreamPageV2"] != nil {
                heldPage = completion
                return
            }
            completion(nil)
        }

        store.subscribe(p1, preserveHistory: false)
        let stream = store.stream(for: p1)
        store.unsubscribe(p1)
        store.subscribe(p1, preserveHistory: true)
        XCTAssertNotNil(heldPage)
        XCTAssertEqual(stream.items.first?.seq, 101)
        XCTAssertEqual(stream.items.last?.seq, 300)

        // Append 1,301 live items (301...1601), crossing maxItems = 1,500.
        store.applyEvent(
            name: "AgentStreamV2",
            payload: [
                "pane": p1.id,
                "supported": true,
                "agent_kind": "claude",
                "session_id": "sess-live-trim",
                "reset": false,
                "has_more": false,
                "total_items": 1601,
                "items": makeItems(301...1601),
            ],
            host: p1.host
        )
        XCTAssertEqual(stream.items.first?.seq, 101, "Live appends within history ceiling during backfill must not prune the join seq")
        XCTAssertEqual(stream.items.last?.seq, 1601)

        heldPage?(makeSnapshot(range: 1...100, hasMore: false, totalItems: 300, sessionId: "sess-live-trim"))
        XCTAssertEqual(stream.items.map(\.seq), Array(UInt64(1)...1601), "Merged transcript must remain strictly contiguous with zero gaps")
        XCTAssertFalse(stream.hasMore)

        // Part B: Extreme live burst exceeding even maxItems * 3 (4,500) prunes past seq 101.
        // Backfill must NOT merge a disjoint prefix or clear hasMore.
        store.clearPane(p1)
        subscribes = 0
        heldPage = nil
        store.requestAsync = { obj, _, _, completion in
            if let dict = obj as? [String: Any], dict["SubscribeAgentV2"] != nil {
                subscribes += 1
                if subscribes == 1 {
                    completion(makeSnapshot(range: 1...50, hasMore: false, totalItems: 50, sessionId: "sess-live-extreme"))
                } else {
                    completion(makeSnapshot(range: 101...300, hasMore: true, totalItems: 300, sessionId: "sess-live-extreme"))
                }
                return
            }
            if let dict = obj as? [String: Any], dict["AgentStreamPageV2"] != nil {
                heldPage = completion
                return
            }
            completion(nil)
        }

        store.subscribe(p1, preserveHistory: false)
        let extremeStream = store.stream(for: p1)
        store.unsubscribe(p1)
        store.subscribe(p1, preserveHistory: true)
        XCTAssertNotNil(heldPage)

        // 4,400 live items (301...4700) push total to 4,600 > 4,500 ceiling -> trims head to [201...4700].
        store.applyEvent(
            name: "AgentStreamV2",
            payload: [
                "pane": p1.id,
                "supported": true,
                "agent_kind": "claude",
                "session_id": "sess-live-extreme",
                "reset": false,
                "has_more": false,
                "total_items": 4700,
                "items": makeItems(301...4700),
            ],
            host: p1.host
        )
        XCTAssertEqual(extremeStream.items.first?.seq, 201)
        XCTAssertEqual(extremeStream.items.last?.seq, 4700)
        XCTAssertTrue(extremeStream.hasMore)

        heldPage?(makeSnapshot(range: 1...100, hasMore: false, totalItems: 300, sessionId: "sess-live-extreme"))
        XCTAssertEqual(extremeStream.items.map(\.seq), Array(UInt64(201)...4700), "Disjoint backfill page must not create a hole")
        XCTAssertTrue(extremeStream.hasMore, "Pagination must stay available when a disjoint backfill page is skipped")
    }

    func testQueuedResetWhileUnsubscribedDoesNotInvalidateSubsequentPreservedSubscription() {
        let p1 = PaneKey.local(9001)
        let store = AgentStreamStore.shared
        store.clearPane(p1)
        store.nowProvider = { 1200.0 }
        store.deltaCoalesceInterval = 0.05
        store.hasCapability = { _, cap in cap == "agent-stream" || cap == "agent-media" }
        store.isConnected = { _ in true }

        func makeItems(_ range: ClosedRange<UInt64>, prefix: String) -> [[String: Any]] {
            range.map { seq in
                [
                    "seq": seq,
                    "timestamp_ms": 2000 + seq,
                    "kind": ["Assistant": ["text": "\(prefix)-\(seq)"]],
                ] as [String: Any]
            }
        }
        func makeSnapshot(range: ClosedRange<UInt64>, prefix: String, sessionId: String, hasMore: Bool) -> [String: Any] {
            [
                "AgentStreamV2": [
                    "pane": p1.id,
                    "supported": true,
                    "agent_kind": "claude",
                    "session_id": sessionId,
                    "has_more": hasMore,
                    "total_items": range.upperBound,
                    "items": makeItems(range, prefix: prefix),
                ]
            ]
        }

        var subscribes = 0
        var heldSubscribeCompletion: (@MainActor @Sendable (Any?) -> Void)?
        store.requestAsync = { obj, _, _, completion in
            if let dict = obj as? [String: Any], dict["SubscribeAgentV2"] != nil {
                subscribes += 1
                if subscribes == 1 {
                    completion(makeSnapshot(range: 1...20, prefix: "old", sessionId: "sess-old", hasMore: false))
                } else {
                    // Hold the new subscription reply until after the frame-coalesce window elapses.
                    heldSubscribeCompletion = completion
                }
                return
            }
            completion(nil)
        }

        // 1. Load initial transcript, then switch to Terminal (unsubscribed, stream retained).
        store.subscribe(p1, preserveHistory: false)
        let stream = store.stream(for: p1)
        XCTAssertEqual(stream.items.map(\.seq), Array(UInt64(1)...20))
        store.unsubscribe(p1)

        // 2. While unsubscribed, a reset delta with a shorter tail [1...2] arrives and queues behind
        // the frame timer because the pane's stream is still retained.
        store.applyEvent(
            name: "AgentStreamV2",
            payload: [
                "pane": p1.id,
                "supported": true,
                "agent_kind": "claude",
                "session_id": "sess-new",
                "reset": true,
                "has_more": false,
                "total_items": 2,
                "items": makeItems(1...2, prefix: "new"),
            ],
            host: p1.host
        )
        XCTAssertTrue(store.hasPendingDeltas(for: p1), "Reset delta should be queued behind the frame timer")

        // 3. Reopen Chat before the timer fires: subscribe must drain the pending reset before
        // allocating its generation so the pending timer cannot invalidate the new subscription.
        store.subscribe(p1, preserveHistory: true)
        XCTAssertFalse(store.hasPendingDeltas(for: p1), "subscribe must drain queued deltas before allocating its generation")
        XCTAssertNotNil(heldSubscribeCompletion)
        XCTAssertEqual(stream.sessionId, "sess-new")
        XCTAssertEqual(stream.items.map(\.seq), [1, 2])

        // 4. Let the original 0.05s frame timer window pass, then deliver the held SubscribeAgentV2
        // snapshot containing newer turns [1...5]. It must apply cleanly (not be rejected as stale).
        RunLoop.main.run(until: Date().addingTimeInterval(0.08))
        heldSubscribeCompletion?(makeSnapshot(range: 1...5, prefix: "new", sessionId: "sess-new", hasMore: false))
        XCTAssertEqual(stream.sessionId, "sess-new")
        XCTAssertEqual(stream.items.map(\.seq), [1, 2, 3, 4, 5])
        XCTAssertEqual(stream.items.last?.kind, .assistant(text: "new-5"))
    }
}
