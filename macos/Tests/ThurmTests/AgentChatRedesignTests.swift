import AppKit
import Foundation
import XCTest
@testable import Thurm

@MainActor
final class AgentChatRedesignTests: XCTestCase {
    private var savedHasCap: (@MainActor (HostId, String) -> Bool)!
    private var savedIsConn: (@MainActor (HostId) -> Bool)!
    private var savedConnEpoch: (@MainActor (HostId) -> Int)!
    private var savedReqAsync: (@MainActor (Any, HostId, TimeInterval, @escaping @MainActor @Sendable (Any?) -> Void) -> Void)!
    private var savedSendOneWay: (@MainActor (Any, HostId) -> Void)!
    private var savedQueueAgentForPane: (@MainActor (PaneKey) -> AgentState?)!
    private var savedQueueSubmitPrompt: (@MainActor (PaneKey, String, UInt64, @escaping @MainActor @Sendable (Result<Void, Error>) -> Void) -> Void)!
    private var savedPanes: [PaneKey: PaneInfo] = [:]

    private let testHost: HostId = "redesign-test-host"

    override func setUp() async throws {
        try await super.setUp()
        savedHasCap = AgentStreamStore.shared.hasCapability
        savedIsConn = AgentStreamStore.shared.isConnected
        savedConnEpoch = AgentStreamStore.shared.connectionEpoch
        savedReqAsync = AgentStreamStore.shared.requestAsync
        savedSendOneWay = AgentStreamStore.shared.sendOneWay
        savedQueueAgentForPane = AgentPromptQueue.shared.agentForPane
        savedQueueSubmitPrompt = AgentPromptQueue.shared.submitPrompt
        savedPanes = SessionManager.shared.panes
    }

    override func tearDown() async throws {
        AgentStreamStore.shared.hasCapability = savedHasCap
        AgentStreamStore.shared.isConnected = savedIsConn
        AgentStreamStore.shared.connectionEpoch = savedConnEpoch
        AgentStreamStore.shared.requestAsync = savedReqAsync
        AgentStreamStore.shared.sendOneWay = savedSendOneWay
        AgentPromptQueue.shared.agentForPane = savedQueueAgentForPane
        AgentPromptQueue.shared.submitPrompt = savedQueueSubmitPrompt
        SessionManager.shared.panes = savedPanes
        for id: UInt64 in [9401, 9402, 9403, 9404, 9405] {
            AgentStreamStore.shared.clearPane(PaneKey(testHost, id))
            AgentStreamStore.shared.clearPane(.local(id))
            AgentPromptQueue.shared.clearPane(PaneKey(testHost, id))
        }
        TodoStore.shared.clearHost(testHost)
        try await super.tearDown()
    }

    private func makePaneInfo(
        host: HostId? = nil,
        id: UInt64,
        agentKind: String? = "claude",
        status: String = "Working",
        sessionId: String? = "sess-1",
        permission: UInt64? = nil,
        cwd: String = "/tmp/repo",
        gitRoot: String? = "/tmp/repo"
    ) throws -> PaneInfo {
        var json: [String: Any] = [
            "id": id,
            "title": "Pane \(id)",
            "alive": true,
            "cwd": cwd,
        ]
        if let gitRoot {
            json["git"] = ["root": gitRoot, "branch": "main", "dirty": false]
        }
        if let agentKind {
            var agent: [String: Any] = [
                "kind": agentKind,
                "name": agentKind.capitalized,
                "status": status,
                "message": status,
            ]
            if let sessionId {
                agent["session_id"] = sessionId
            }
            if let permission {
                agent["permission"] = permission
            }
            json["agent"] = agent
        }
        return try XCTUnwrap(PaneInfo(json: json, host: host ?? testHost))
    }

    // MARK: - 1. Multi-Item Queue Tests

    func testMultiItemQueueEnforcesFIFOAndCapAt8() throws {
        let store = AgentStreamStore.shared
        let pane = PaneKey(testHost, 9401)
        var submitted: [String] = []

        store.isConnected = { _ in true }
        store.requestAsync = { obj, _, _, completion in
            if let dict = obj as? [String: Any],
               let payload = dict["AgentPrompt"] as? [String: Any],
               let text = payload["text"] as? String {
                submitted.append(text)
                completion(["AgentPrompt": "Submitted"])
                return
            }
            completion(nil)
        }

        store.notePaneInfoUpdated(try makePaneInfo(id: 9401, status: "Working"))

        for i in 1...AgentPanePromptQueue.maxItems {
            XCTAssertTrue(store.queuePrompt(pane: pane, text: "Follow-up \(i)", attachments: []))
        }
        XCTAssertEqual(store.promptQueue(for: pane).items.count, 8)
        XCTAssertTrue(store.promptQueue(for: pane).isFull)
        XCTAssertEqual(store.queuedPrompts[pane]?.text, "Follow-up 1", "Backwards-compatible queuedPrompts must expose queue.first")
        XCTAssertEqual(store.paneState(for: pane).queuedPrompt?.text, "Follow-up 1")

        // 9th entry is rejected.
        XCTAssertFalse(store.queuePrompt(pane: pane, text: "Follow-up 9", attachments: []))
        XCTAssertEqual(store.promptQueue(for: pane).items.count, 8)

        // ViewModel submission preserves draft and reports queue-full banner error when capped.
        let vm = AgentChatPaneViewModel(pane: pane, store: store)
        vm.composerDraft.draftText = "Overflow prompt"
        XCTAssertFalse(vm.submitDraftIfAllowed(store: store))
        XCTAssertEqual(vm.composerDraft.draftText, "Overflow prompt")
        XCTAssertNotNil(vm.composerDraft.composerBannerError)

        // FIFO drain one item per idle/done transition.
        store.notePaneInfoUpdated(try makePaneInfo(id: 9401, status: "Idle"))
        XCTAssertEqual(submitted, ["Follow-up 1"])
        XCTAssertEqual(store.promptQueue(for: pane).items.first?.text, "Follow-up 2")

        store.notePaneInfoUpdated(try makePaneInfo(id: 9401, status: "Done"))
        XCTAssertEqual(submitted, ["Follow-up 1", "Follow-up 2"])
        XCTAssertEqual(store.promptQueue(for: pane).items.count, 6)
    }

    func testMultiItemQueueInlineEditRemoveAndSendNowPromote() throws {
        let store = AgentStreamStore.shared
        let pane = PaneKey(testHost, 9402)
        var submitted: [String] = []

        store.isConnected = { _ in true }
        store.requestAsync = { obj, _, _, completion in
            if let dict = obj as? [String: Any],
               let payload = dict["AgentPrompt"] as? [String: Any],
               let text = payload["text"] as? String {
                submitted.append(text)
                completion(["AgentPrompt": "Submitted"])
                return
            }
            completion(nil)
        }

        store.notePaneInfoUpdated(try makePaneInfo(id: 9402, status: "Working"))
        XCTAssertTrue(store.queuePrompt(pane: pane, text: "First", attachments: []))
        XCTAssertTrue(store.queuePrompt(pane: pane, text: "Second", attachments: []))
        XCTAssertTrue(store.queuePrompt(pane: pane, text: "Third", attachments: []))

        let items = store.promptQueue(for: pane).items
        XCTAssertEqual(items.map(\.text), ["First", "Second", "Third"])

        // Inline edit preserves position and ID, and rejects blank edits.
        XCTAssertFalse(store.updateQueuedPrompt(id: items[1].id, text: "   \n  ", for: pane))
        XCTAssertTrue(store.updateQueuedPrompt(id: items[1].id, text: "Second (edited)", for: pane))
        XCTAssertEqual(store.promptQueue(for: pane).items.map(\.text), ["First", "Second (edited)", "Third"])
        XCTAssertEqual(store.promptQueue(for: pane).items[1].id, items[1].id)

        // Remove first item.
        store.removeQueuedPrompt(id: items[0].id, for: pane)
        XCTAssertEqual(store.promptQueue(for: pane).items.map(\.text), ["Second (edited)", "Third"])

        // Send Now promotes the chosen item ("Third") immediately while preserving remaining items.
        let thirdID = store.promptQueue(for: pane).items[1].id
        var sendResult: Result<AgentPromptSubmitOutcome, AgentStoreError>?
        store.sendQueuedPromptNow(pane: pane, id: thirdID) { sendResult = $0 }
        XCTAssertEqual(try sendResult?.get(), .submitted)
        XCTAssertEqual(submitted, ["Third"])
        XCTAssertEqual(store.promptQueue(for: pane).items.map(\.text), ["Second (edited)"])
    }

    func testMultiItemQueuePauseResumeAndAutoPauseOnErrorAndInterrupt() throws {
        let store = AgentStreamStore.shared
        let pane = PaneKey(testHost, 9403)
        var submitted: [String] = []

        store.isConnected = { _ in true }
        store.hasCapability = { _, cap in cap == "agent-interrupt" }
        store.requestAsync = { obj, _, _, completion in
            if let dict = obj as? [String: Any],
               let payload = dict["AgentPrompt"] as? [String: Any],
               let text = payload["text"] as? String {
                submitted.append(text)
                completion(["AgentPrompt": "Submitted"])
                return
            }
            if let dict = obj as? [String: Any], dict["InterruptAgent"] != nil {
                completion(["Ok": NSNull()])
                return
            }
            completion(nil)
        }

        store.notePaneInfoUpdated(try makePaneInfo(id: 9403, status: "Working"))
        store.queuePrompt(pane: pane, text: "Step A", attachments: [])
        store.queuePrompt(pane: pane, text: "Step B", attachments: [])

        // Manual pause prevents auto-dispatch on Idle.
        store.pauseQueue(for: pane, reason: .user)
        XCTAssertTrue(store.promptQueue(for: pane).isPaused)
        store.notePaneInfoUpdated(try makePaneInfo(id: 9403, status: "Idle"))
        XCTAssertTrue(submitted.isEmpty)

        // Explicit resume immediately dispatches head when pane is already Idle.
        store.resumeQueue(for: pane)
        XCTAssertEqual(submitted, ["Step A"])
        XCTAssertFalse(store.promptQueue(for: pane).isPaused)
        XCTAssertEqual(store.promptQueue(for: pane).items.map(\.text), ["Step B"])

        // Turn failure (.error) auto-pauses remaining queued items.
        store.notePaneInfoUpdated(try makePaneInfo(id: 9403, status: "Error"))
        XCTAssertTrue(store.promptQueue(for: pane).isPaused)
        XCTAssertEqual(store.promptQueue(for: pane).pauseReason, .turnError)

        // Returning to Idle after .error must NOT auto-dispatch while paused.
        store.notePaneInfoUpdated(try makePaneInfo(id: 9403, status: "Idle"))
        XCTAssertEqual(submitted, ["Step A"])
        XCTAssertEqual(store.promptQueue(for: pane).items.count, 1)

        // Resume dispatches Step B, then queue a Step C and interrupt -> auto-pauses with .interrupted.
        store.queuePrompt(pane: pane, text: "Step C", attachments: [])
        store.notePaneInfoUpdated(try makePaneInfo(id: 9403, status: "Working"))
        store.resumeQueue(for: pane)
        XCTAssertFalse(store.promptQueue(for: pane).isPaused)
        store.interruptAgent(pane: pane)
        XCTAssertTrue(store.promptQueue(for: pane).isPaused)
        XCTAssertEqual(store.promptQueue(for: pane).pauseReason, .interrupted)
    }

    func testMultiItemQueuePausesOnDisconnectNeverAutoDispatchesAfterReconnectAndDropsUncertainInFlight() throws {
        let store = AgentStreamStore.shared
        let pane = PaneKey(testHost, 9404)
        var epoch = 1
        var connected = true
        var submitted: [String] = []
        var heldCompletion: (@MainActor @Sendable (Any?) -> Void)?

        store.isConnected = { _ in connected }
        store.connectionEpoch = { _ in epoch }
        store.requestAsync = { obj, _, _, completion in
            if let dict = obj as? [String: Any],
               let payload = dict["AgentPrompt"] as? [String: Any],
               let text = payload["text"] as? String {
                submitted.append(text)
                if text == "Uncertain in-flight" {
                    heldCompletion = completion
                } else {
                    completion(["AgentPrompt": "Submitted"])
                }
                return
            }
            completion(nil)
        }

        store.notePaneInfoUpdated(try makePaneInfo(id: 9404, status: "Working", sessionId: "sess-1"))
        store.queuePrompt(pane: pane, text: "Uncertain in-flight", attachments: [])
        store.queuePrompt(pane: pane, text: "Remaining follow-up", attachments: [])

        // Transition to Idle starts draining "Uncertain in-flight" (held open).
        store.notePaneInfoUpdated(try makePaneInfo(id: 9404, status: "Idle", sessionId: "sess-1"))
        XCTAssertEqual(submitted, ["Uncertain in-flight"])
        XCTAssertEqual(store.promptQueue(for: pane).items.map(\.text), ["Remaining follow-up"])

        // Host disconnects mid-flight.
        connected = false
        epoch += 1
        store.clearHost(testHost)

        // Late failure callback from pre-disconnect send must NOT re-insert the uncertain prompt.
        heldCompletion?(["error": "connection reset"])

        // Remaining item is preserved in paused state (.disconnected).
        XCTAssertTrue(store.promptQueue(for: pane).isPaused)
        XCTAssertEqual(store.promptQueue(for: pane).pauseReason, .disconnected)
        XCTAssertEqual(store.promptQueue(for: pane).items.map(\.text), ["Remaining follow-up"])

        // Reconnect and report Idle for the same session -> MUST NOT auto-dispatch!
        connected = true
        let reboundState = store.paneState(for: pane)
        XCTAssertTrue(reboundState.promptQueue.isPaused)
        store.notePaneInfoUpdated(try makePaneInfo(id: 9404, status: "Idle", sessionId: "sess-1"))
        XCTAssertEqual(submitted, ["Uncertain in-flight"], "Must never auto-dispatch after reconnect before explicit resume")
        XCTAssertEqual(store.promptQueue(for: pane).items.map(\.text), ["Remaining follow-up"])

        // Explicit resume dispatches the remaining follow-up cleanly.
        store.resumeQueue(for: pane)
        XCTAssertEqual(submitted, ["Uncertain in-flight", "Remaining follow-up"])
        XCTAssertTrue(store.promptQueue(for: pane).isEmpty)
    }

    func testMultiItemQueueClearsOnConfirmedSessionOrAgentChangeAndPaneClose() throws {
        let store = AgentStreamStore.shared
        let pane = PaneKey(testHost, 9405)
        store.isConnected = { _ in true }

        store.notePaneInfoUpdated(try makePaneInfo(id: 9405, agentKind: "claude", status: "Working", sessionId: "sess-A"))
        store.queuePrompt(pane: pane, text: "Stay on A", attachments: [])
        XCTAssertEqual(store.promptQueue(for: pane).items.count, 1)

        // Transient nil agent does not wipe queue.
        store.notePaneInfoUpdated(try makePaneInfo(id: 9405, agentKind: nil))
        XCTAssertEqual(store.promptQueue(for: pane).items.count, 1)

        // Confirmed different session ID clears queue.
        store.notePaneInfoUpdated(try makePaneInfo(id: 9405, agentKind: "claude", status: "Working", sessionId: "sess-B"))
        XCTAssertTrue(store.promptQueue(for: pane).isEmpty)

        // Confirmed different agent kind also clears queue.
        store.queuePrompt(pane: pane, text: "For Claude B", attachments: [])
        XCTAssertEqual(store.promptQueue(for: pane).items.count, 1)
        store.notePaneInfoUpdated(try makePaneInfo(id: 9405, agentKind: "codex", status: "Working", sessionId: nil))
        XCTAssertTrue(store.promptQueue(for: pane).isEmpty)

        // Pane close clears queue completely.
        store.queuePrompt(pane: pane, text: "For Codex", attachments: [])
        XCTAssertEqual(store.promptQueue(for: pane).items.count, 1)
        store.clearPane(pane)
        XCTAssertTrue(store.promptQueue(for: pane).isEmpty)
    }

    func testDiffAgentPromptQueueAutoPausesOnErrorAndDisconnect() throws {
        let queue = AgentPromptQueue.shared
        let pane = PaneKey(testHost, 9405)
        var status: AgentStatus = .working
        var sent: [String] = []

        queue.agentForPane = { _ in
            AgentState(name: "Claude", kind: "claude", status: status)
        }
        queue.submitPrompt = { _, text, _, completion in
            sent.append(text)
            completion(.success(()))
        }

        queue.enqueueOrSend(pane: pane, locationLabel: "a.swift:L1", promptText: "Review 1", singleLineFallback: "Review 1")
        XCTAssertEqual(queue.state(for: pane).queued.count, 1)

        // .error auto-pauses and does NOT drain.
        status = .error
        queue.handlePaneInfoUpdated(try makePaneInfo(id: 9405, status: "Error"))
        XCTAssertTrue(queue.state(for: pane).isPaused)
        XCTAssertTrue(sent.isEmpty)

        // Idle after .error stays paused until resume.
        status = .idle
        queue.handlePaneInfoUpdated(try makePaneInfo(id: 9405, status: "Idle"))
        XCTAssertTrue(sent.isEmpty)

        queue.resumeQueue(for: pane)
        XCTAssertEqual(sent, ["Review 1"])

        // Queue another and disconnect -> stays paused across reconnect until resumed.
        status = .working
        queue.enqueueOrSend(pane: pane, locationLabel: "b.swift:L2", promptText: "Review 2", singleLineFallback: "Review 2")
        queue.handleDisconnect(host: testHost)
        XCTAssertTrue(queue.state(for: pane).isPaused)

        status = .idle
        queue.handlePaneInfoUpdated(try makePaneInfo(id: 9405, status: "Idle"))
        XCTAssertEqual(sent, ["Review 1"])
        queue.resumeQueue(for: pane)
        XCTAssertEqual(sent, ["Review 1", "Review 2"])
    }

    // MARK: - 2. Inline Agent Launcher Tests

    func testListAgentLaunchOptionsDecodingAndModeAllowlistFiltering() throws {
        let wire: [String: Any] = [
            "AgentLaunchOptions": [
                [
                    "kind": "claude",
                    "name": "Claude Code",
                    "preset": "claude",
                    "available": true,
                    "default_model": "sonnet",
                    "models": ["sonnet", "opus", "--evil-flag", "bad model"],
                    "modes": ["standard", "plan"],
                ],
                [
                    "kind": "codex",
                    "name": "Codex",
                    "preset": "codex",
                    "available": false,
                    "default_model": "gpt-5.4",
                    "models": ["gpt-5.4"],
                    "modes": ["standard", "full_access"],
                ],
            ],
        ]

        let options = try XCTUnwrap(AgentLaunchOption.decodeList(from: wire))
        XCTAssertEqual(options.count, 2)
        XCTAssertEqual(options[0].preset, "claude")
        XCTAssertTrue(options[0].available)
        XCTAssertEqual(options[0].selectableModels, ["sonnet", "opus"], "Unsafe model names must be filtered out")
        XCTAssertEqual(options[0].allowedModes, [.standard, .plan])
        XCTAssertFalse(options[0].allowedModes.contains(.fullAccess), "full_access must NEVER appear unless advertised")

        XCTAssertEqual(options[1].preset, "codex")
        XCTAssertFalse(options[1].available)
        XCTAssertEqual(options[1].allowedModes, [.standard, .fullAccess])

        // Attempting to encode full_access for an option that only allows standard+plan clamps safely.
        let req = AgentLaunchRequest(
            preset: "claude",
            cwd: nil,
            inheritCwdFrom: 42,
            cols: 120,
            rows: 36,
            cellWidth: 8,
            cellHeight: 16,
            model: "sonnet",
            mode: .fullAccess,
            initialPrompt: "Inspect\r\nthe diff",
            idempotencyKey: "key-123"
        )
        let encoded = req.encodeLaunchAgentPanePayload(allowedModes: options[0].allowedModes)
        let body = try XCTUnwrap(encoded["LaunchAgentPane"] as? [String: Any])
        XCTAssertEqual(body["preset"] as? String, "claude")
        XCTAssertEqual(body["mode"] as? String, "standard", "Disallowed full_access must clamp to allowed mode")
        XCTAssertEqual(body["model"] as? String, "sonnet")
        XCTAssertEqual((body["inherit_cwd_from"] as? NSNumber)?.uint64Value, 42)
        XCTAssertEqual(body["initial_prompt"] as? String, "Inspect\nthe diff")
        XCTAssertEqual(body["idempotency_key"] as? String, "key-123")
        let size = try XCTUnwrap(body["size"] as? [String: Any])
        XCTAssertEqual(size["cols"] as? Int, 120)
        XCTAssertEqual(size["rows"] as? Int, 36)
        XCTAssertEqual(size["cell_width"] as? Int, 8)
        XCTAssertEqual(size["cell_height"] as? Int, 16)
    }

    func testLauncherRemembersPresetPerHostAndClampsModeOnSwitch() throws {
        let suiteName = "thurm.test.launcher.\(UUID().uuidString)"
        let defaults = try XCTUnwrap(UserDefaults(suiteName: suiteName))
        defer { defaults.removePersistentDomain(forName: suiteName) }

        let prefs = AgentLauncherPreferences(defaults: defaults)
        prefs.setLastPreset("codex", for: "host-a")
        prefs.setLastPreset("pi", for: "host-b")

        let options = [
            AgentLaunchOption(kind: "claude", name: "Claude", preset: "claude", available: true, defaultModel: "sonnet", models: ["sonnet", "opus"], modes: [.standard, .plan]),
            AgentLaunchOption(kind: "codex", name: "Codex", preset: "codex", available: true, defaultModel: "gpt-5.4", models: ["gpt-5.4"], modes: [.standard, .fullAccess]),
            AgentLaunchOption(kind: "pi", name: "Pi", preset: "pi", available: false, defaultModel: nil, models: [], modes: [.standard]),
        ]

        let stateA = AgentLauncherState()
        stateA.applyOptions(options, host: "host-a", preferences: prefs)
        XCTAssertEqual(stateA.selectedPreset, "codex")
        XCTAssertEqual(stateA.selectedModel, "gpt-5.4")

        // Select fullAccess on Codex, then switch to Claude (which does NOT advertise fullAccess) -> clamps back to standard.
        stateA.selectMode(.fullAccess)
        XCTAssertEqual(stateA.selectedMode, .fullAccess)
        stateA.selectPreset("claude", host: "host-a", preferences: prefs)
        XCTAssertEqual(stateA.selectedMode, .standard)
        XCTAssertEqual(stateA.selectedModel, "sonnet")
        XCTAssertEqual(prefs.lastPreset(for: "host-a"), "claude")

        // On host-b, remembered "pi" is unavailable, so state picks first available ("claude").
        let stateB = AgentLauncherState()
        stateB.applyOptions(options, host: "host-b", preferences: prefs)
        XCTAssertEqual(stateB.selectedPreset, "claude")
    }

    func testLauncherFallbackToLegacyPresetsCreatePaneAndPromptDispatch() async throws {
        let suiteName = "thurm.test.launcher.fallback.\(UUID().uuidString)"
        let defaults = try XCTUnwrap(UserDefaults(suiteName: suiteName))
        defer { defaults.removePersistentDomain(forName: suiteName) }

        var requests: [String] = []
        var openedInChat: [(PaneKey, PaneKey)] = []
        var dispatchedPrompts: [(PaneKey, String)] = []

        let transport = AgentLauncherService.Transport(
            hasCapability: { _, _ in false }, // Older daemon without "agent-launcher"
            isConnected: { _ in true },
            requestAsync: { object, _, _, completion in
                if let str = object as? String {
                    requests.append(str)
                    if str == "ListAgentPresets" {
                        completion(["AgentPresets": [
                            ["name": "claude", "command": ["claude"]],
                            ["name": "codex", "command": ["codex"]],
                        ]])
                        return
                    }
                } else if let dict = object as? [String: Any], let key = dict.keys.first {
                    requests.append(key)
                    if key == "CreatePaneIdempotent" {
                        completion(["PaneCreated": ["pane": NSNumber(value: UInt64(77))]])
                        return
                    }
                }
                completion(nil)
            },
            cachedPresets: { _ in [] },
            paneInfo: { pane in
                try? self.makePaneInfo(host: pane.host, id: pane.id, agentKind: nil, cwd: "/tmp/repo")
            },
            gridMetrics: { _ in (110, 34, 8, 16) },
            prepareWorktree: { _, _, _ in
                XCTFail("Current directory launch must not prepare a worktree")
                throw AgentLauncherError.invalidResponse
            },
            cleanupWorktreeTask: { _ in },
            setTaskPane: { _, _ in },
            openLaunchedPaneInChat: { src, dst in
                openedInChat.append((src, dst))
            },
            dispatchFallbackPrompt: { pane, prompt in
                dispatchedPrompts.append((pane, prompt))
            }
        )

        let service = AgentLauncherService(transport: transport, preferences: AgentLauncherPreferences(defaults: defaults))
        let options = await service.fetchOptions(for: testHost)
        XCTAssertEqual(requests, ["ListAgentPresets"])
        XCTAssertEqual(options.map(\.preset), ["claude", "codex"])
        XCTAssertEqual(options[0].allowedModes, [.standard])

        let sourcePane = PaneKey(testHost, 12)
        let created = try await service.launch(
            sourcePane: sourcePane,
            option: options[0],
            model: nil,
            mode: .standard,
            workspace: .currentDirectory,
            initialPrompt: "Explain this repository"
        )

        XCTAssertEqual(created, PaneKey(testHost, 77))
        XCTAssertEqual(requests, ["ListAgentPresets", "CreatePaneIdempotent"])
        XCTAssertEqual(openedInChat.count, 1)
        XCTAssertEqual(openedInChat[0].1, PaneKey(testHost, 77))
        XCTAssertEqual(dispatchedPrompts.count, 1)
        XCTAssertEqual(dispatchedPrompts[0].0, PaneKey(testHost, 77))
        XCTAssertEqual(dispatchedPrompts[0].1, "Explain this repository")
    }

    func testLauncherModernNewWorktreePreparesWorktreeSendsLaunchAgentPaneAndCleansUpOnFailure() async throws {
        let suiteName = "thurm.test.launcher.wt.\(UUID().uuidString)"
        let defaults = try XCTUnwrap(UserDefaults(suiteName: suiteName))
        defer { defaults.removePersistentDomain(forName: suiteName) }

        var capturedLaunchBody: [String: Any]?
        var boundTaskPanes: [(String, UInt64?)] = []
        var cleanedUpTasks: [String] = []
        var shouldFailPaneCreate = false

        let sampleTask = TaskRecord(
            id: "task-wt-1",
            host: testHost,
            repo: "/tmp/repo",
            repoId: "repo-1",
            slug: "chat-1",
            branch: "thurm/chat-1",
            worktree: "/tmp/repo-wt/chat-1",
            base: "main",
            wip: false,
            backend: .gitWorktree,
            preset: "claude",
            prompt: nil,
            pane: nil,
            compareGroup: nil,
            handoffId: nil,
            created: 1,
            status: .active,
            pendingCleanup: false
        )

        let transport = AgentLauncherService.Transport(
            hasCapability: { _, cap in cap == "agent-launcher" },
            isConnected: { _ in true },
            requestAsync: { object, _, _, completion in
                if let dict = object as? [String: Any],
                   let body = dict["LaunchAgentPane"] as? [String: Any] {
                    capturedLaunchBody = body
                    if shouldFailPaneCreate {
                        completion(["error": "spawn failed"])
                    } else {
                        completion(["PaneCreated": ["pane": NSNumber(value: UInt64(88))]])
                    }
                    return
                }
                completion(nil)
            },
            cachedPresets: { _ in [] },
            paneInfo: { pane in
                try? self.makePaneInfo(host: pane.host, id: pane.id, agentKind: nil, cwd: "/tmp/repo", gitRoot: "/tmp/repo")
            },
            gridMetrics: { _ in (120, 36, 8, 16) },
            prepareWorktree: { _, _, _ in sampleTask },
            cleanupWorktreeTask: { id in cleanedUpTasks.append(id) },
            setTaskPane: { taskId, paneId in boundTaskPanes.append((taskId, paneId)) },
            openLaunchedPaneInChat: { _, _ in },
            dispatchFallbackPrompt: { _, _ in
                XCTFail("Modern LaunchAgentPane must not call fallback prompt dispatcher")
            }
        )

        let service = AgentLauncherService(transport: transport, preferences: AgentLauncherPreferences(defaults: defaults))
        let opt = AgentLaunchOption(kind: "claude", name: "Claude", preset: "claude", available: true, defaultModel: "sonnet", models: ["sonnet", "opus"], modes: [.standard, .plan])

        let created = try await service.launch(
            sourcePane: PaneKey(testHost, 10),
            option: opt,
            model: "opus",
            mode: .plan,
            workspace: .newWorktree,
            initialPrompt: "Build feature"
        )
        XCTAssertEqual(created, PaneKey(testHost, 88))
        XCTAssertEqual(capturedLaunchBody?["cwd"] as? String, "/tmp/repo-wt/chat-1")
        XCTAssertNil(capturedLaunchBody?["inherit_cwd_from"], "Worktree launch must use explicit cwd, not inherit_cwd_from")
        XCTAssertEqual(capturedLaunchBody?["model"] as? String, "opus")
        XCTAssertEqual(capturedLaunchBody?["mode"] as? String, "plan")
        XCTAssertEqual(boundTaskPanes.count, 1)
        XCTAssertEqual(boundTaskPanes[0].0, "task-wt-1")
        XCTAssertEqual(boundTaskPanes[0].1, 88)

        // Failure cleans up the prepared worktree task.
        shouldFailPaneCreate = true
        do {
            _ = try await service.launch(
                sourcePane: PaneKey(testHost, 10),
                option: opt,
                model: "opus",
                mode: .plan,
                workspace: .newWorktree,
                initialPrompt: "Will fail"
            )
            XCTFail("Expected launch to throw on daemon error")
        } catch let err as AgentLauncherError {
            XCTAssertEqual(err, .daemon("spawn failed"))
        }
        XCTAssertEqual(cleanedUpTasks, ["task-wt-1"])
    }

    // MARK: - 3. Inline Plan Card, Edit & Resend, and Draft Generation Guard Tests

    func testInlinePlanCardResolvesFromTodoStoreAndHighlightsActiveStep() throws {
        let pane = PaneKey(testHost, 9401)
        let list = TodoList(
            list: .pane(pane.id),
            groups: [
                TodoGroup(
                    title: "Ship Redesign",
                    progress: nil,
                    items: [
                        TodoItem(id: 1, text: "Upgrade prompt queue", status: .done),
                        TodoItem(id: 2, text: "Build inline launcher", status: .active),
                        TodoItem(id: 3, text: "Add unit tests", status: .pending),
                    ]
                ),
            ],
            nextID: 4,
            rev: 2,
            updatedAtMs: 1000
        )
        TodoStore.shared.applyUpdatedList(list, host: testHost)

        let stored = TodoStore.shared.list(host: testHost, key: .pane(pane.id))
        let model = try XCTUnwrap(AgentPlanCardModel.resolve(todoList: stored, streamItems: []))
        XCTAssertEqual(model.source, .todoStore)
        XCTAssertEqual(model.title, "Ship Redesign")
        XCTAssertEqual(model.completedCount, 1)
        XCTAssertEqual(model.totalCount, 3)
        XCTAssertEqual(model.activeStep?.text, "Build inline launcher")
        XCTAssertEqual(model.activeStep?.todoItemID, 2)
        XCTAssertFalse(model.isAllDone)
        XCTAssertEqual(model.summaryLabel, "1/3 done · In progress")
        XCTAssertEqual(model.progressFraction, 0.5, accuracy: 0.001)
    }

    func testInlinePlanCardFallsBackToParsedTranscriptPlanToolItems() throws {
        let jsonPlan = """
        {"todos":[
          {"content":"Inspect existing files","status":"completed"},
          {"content":"Implement plan card","status":"in_progress"},
          {"content":"Verify tests","status":"pending"}
        ]}
        """
        let items = [
            AgentItem(seq: 1, kind: .toolCall(callId: "c1", name: "TodoWrite", summary: "Update plan", detail: jsonPlan, isDiff: false)),
        ]
        let model = try XCTUnwrap(AgentPlanCardModel.resolve(todoList: nil, streamItems: items))
        XCTAssertEqual(model.source, .transcriptPlan)
        XCTAssertEqual(model.completedCount, 1)
        XCTAssertEqual(model.totalCount, 3)
        XCTAssertEqual(model.activeStep?.text, "Implement plan card")

        // Also supports Markdown checklists when tool detail is plain markdown.
        let mdPlan = """
        - [x] Done step
        - [~] Active step
        - [ ] Next step
        """
        let mdItems = [
            AgentItem(seq: 2, kind: .toolCall(callId: "c2", name: "update_plan", summary: mdPlan, detail: nil, isDiff: false)),
        ]
        let mdModel = try XCTUnwrap(AgentPlanCardModel.resolve(todoList: nil, streamItems: mdItems))
        XCTAssertEqual(mdModel.completedCount, 1)
        XCTAssertEqual(mdModel.activeStep?.text, "Active step")
        XCTAssertEqual(mdModel.steps.last?.status, .pending)
    }

    func testEditAndResendPrefillsComposerBumpsGenerationAndFocusesComposer() {
        let pane = PaneKey(testHost, 9401)
        let vm = AgentChatPaneViewModel(pane: pane, store: .shared)
        vm.composerDraft.composerBannerError = "Old error"
        let genBefore = vm.composerDraft.generation
        let focusBefore = vm.composerFocusToken

        vm.beginEditAndResend(text: "Please rerun with --release")

        XCTAssertEqual(vm.composerDraft.draftText, "Please rerun with --release")
        XCTAssertTrue(vm.composerDraft.attachments.isEmpty)
        XCTAssertNil(vm.composerDraft.composerBannerError)
        XCTAssertEqual(vm.composerDraft.generation, genBefore + 1)
        XCTAssertEqual(vm.composerFocusToken, focusBefore + 1)
    }

    func testComposerDraftGenerationGuardDropsStaleAsyncAttachmentLoads() async throws {
        let draft = ComposerDraftState()
        // Tiny valid 1x1 PNG bytes.
        let pngBase64 = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg=="
        let pngData = try XCTUnwrap(Data(base64Encoded: pngBase64))

        // Start async attach, then immediately clear draft (simulating send/reset).
        ComposerDraftState.attach(dataList: [pngData], urls: [], to: draft) { _ in }
        draft.clearDraft()

        // Allow detached decode task to complete.
        try await Task.sleep(for: .milliseconds(80))
        XCTAssertTrue(draft.attachments.isEmpty, "Late async attachment decode must not bleed across draft.generation")

        // Positive control: when generation stays unchanged, attachment lands cleanly.
        ComposerDraftState.attach(dataList: [pngData], urls: [], to: draft) { _ in }
        try await Task.sleep(for: .milliseconds(80))
        XCTAssertEqual(draft.attachments.count, 1)
    }

    func testTurnSummaryIncludesOptionalTokenSummary() {
        let items: [AgentChatDisplayItem] = [
            .user(seq: 1, text: "Fix bug", timestampMs: 1_000),
            .activity(AgentChatActivityGroup(firstSeq: 2, steps: [
                .tool(AgentToolRun(seq: 2, callId: "t1", name: "Edit", summary: "/tmp/repo/src/main.rs", detail: nil, isDiff: true, output: "ok", isError: false, truncated: false, completed: true, timestampMs: 1_100)),
            ])),
            .other(seq: 3, label: "Tokens", text: "1.2k in / 340 out"),
            .assistant(seq: 4, text: "Done.", timestampMs: 4_000),
        ]
        let summaries = AgentChatDisplayItem.turnSummaries(in: items, gitRoot: "/tmp/repo", cwd: "/tmp/repo")
        let summary = summaries["a-4"]
        XCTAssertEqual(summary?.stepCount, 1)
        XCTAssertEqual(summary?.editedFiles, ["src/main.rs"])
        XCTAssertEqual(summary?.tokenSummary, "1.2k in / 340 out")
        XCTAssertTrue(summary?.formattedLabel.contains("1.2k in / 340 out") == true)
    }
}
