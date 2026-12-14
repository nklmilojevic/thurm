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
    private var savedWriteTempFile: (@MainActor (HostId, String, Data, @escaping @MainActor @Sendable ((path: String?, error: String?)) -> Void) -> Void)!
    private var savedQueueAgentForPane: (@MainActor (PaneKey) -> AgentState?)!
    private var savedQueueSubmitPrompt: (@MainActor (PaneKey, String, UInt64, @escaping @MainActor @Sendable (Result<Void, Error>) -> Void) -> Void)!
    private var savedQueueIsConnected: (@MainActor (HostId) -> Bool)!
    private var savedPanes: [PaneKey: PaneInfo] = [:]

    private let testHost: HostId = "redesign-test-host"

    override func setUp() async throws {
        try await super.setUp()
        savedHasCap = AgentStreamStore.shared.hasCapability
        savedIsConn = AgentStreamStore.shared.isConnected
        savedConnEpoch = AgentStreamStore.shared.connectionEpoch
        savedReqAsync = AgentStreamStore.shared.requestAsync
        savedSendOneWay = AgentStreamStore.shared.sendOneWay
        savedWriteTempFile = AgentStreamStore.shared.writeTempFileAsync
        savedQueueAgentForPane = AgentPromptQueue.shared.agentForPane
        savedQueueSubmitPrompt = AgentPromptQueue.shared.submitPrompt
        savedQueueIsConnected = AgentPromptQueue.shared.isConnected
        savedPanes = SessionManager.shared.panes
    }

    override func tearDown() async throws {
        AgentStreamStore.shared.hasCapability = savedHasCap
        AgentStreamStore.shared.isConnected = savedIsConn
        AgentStreamStore.shared.connectionEpoch = savedConnEpoch
        AgentStreamStore.shared.requestAsync = savedReqAsync
        AgentStreamStore.shared.sendOneWay = savedSendOneWay
        AgentStreamStore.shared.writeTempFileAsync = savedWriteTempFile
        AgentPromptQueue.shared.agentForPane = savedQueueAgentForPane
        AgentPromptQueue.shared.submitPrompt = savedQueueSubmitPrompt
        AgentPromptQueue.shared.isConnected = savedQueueIsConnected
        SessionManager.shared.panes = savedPanes
        for id: UInt64 in [9401, 9402, 9403, 9404, 9405, 9406, 9407, 9408] {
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

    private func sampleTaskRecord(worktree: String = "/tmp/repo-wt/chat-1") -> TaskRecord {
        TaskRecord(
            id: "task-wt-1",
            host: testHost,
            repo: "/tmp/repo",
            repoId: "repo-1",
            slug: "chat-1",
            branch: "thurm/chat-1",
            worktree: worktree,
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

        XCTAssertFalse(store.queuePrompt(pane: pane, text: "Follow-up 9", attachments: []))
        XCTAssertEqual(store.promptQueue(for: pane).items.count, 8)

        let vm = AgentChatPaneViewModel(pane: pane, store: store)
        vm.composerDraft.draftText = "Overflow prompt"
        XCTAssertFalse(vm.submitDraftIfAllowed(store: store))
        XCTAssertEqual(vm.composerDraft.draftText, "Overflow prompt")
        XCTAssertNotNil(vm.composerDraft.composerBannerError)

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

        XCTAssertFalse(store.updateQueuedPrompt(id: items[1].id, text: "   \n  ", for: pane))
        XCTAssertTrue(store.updateQueuedPrompt(id: items[1].id, text: "Second (edited)", for: pane))
        XCTAssertEqual(store.promptQueue(for: pane).items.map(\.text), ["First", "Second (edited)", "Third"])
        XCTAssertEqual(store.promptQueue(for: pane).items[1].id, items[1].id)

        store.removeQueuedPrompt(id: items[0].id, for: pane)
        XCTAssertEqual(store.promptQueue(for: pane).items.map(\.text), ["Second (edited)", "Third"])

        // Pause before reporting daemon-valid Idle state so auto-drain does not fire, then test Send Now.
        store.pauseQueue(for: pane, reason: .user)
        store.notePaneInfoUpdated(try makePaneInfo(id: 9402, status: "Idle"))
        XCTAssertTrue(submitted.isEmpty)

        let thirdID = store.promptQueue(for: pane).items[1].id
        var sendResult: Result<AgentPromptSubmitOutcome, AgentStoreError>?
        store.sendQueuedPromptNow(pane: pane, id: thirdID) { sendResult = $0 }
        XCTAssertEqual(try sendResult?.get(), .submitted)
        XCTAssertEqual(submitted, ["Third"])
        XCTAssertEqual(store.promptQueue(for: pane).items.map(\.text), ["Second (edited)"])
    }

    func testSendNowDefinitiveBusyRejectionRestoresOriginalFIFOOrder() throws {
        let store = AgentStreamStore.shared
        let pane = PaneKey(testHost, 9406)

        store.isConnected = { _ in true }
        store.requestAsync = { _, _, _, completion in
            completion(["error": "the agent is working"])
        }

        // Pane appears Idle locally (paused so no auto-drain), then daemon races with a definite busy rejection.
        store.notePaneInfoUpdated(try makePaneInfo(id: 9406, status: "Working"))
        store.queuePrompt(pane: pane, text: "First item", attachments: [])
        store.queuePrompt(pane: pane, text: "Second item", attachments: [])
        store.queuePrompt(pane: pane, text: "Third item", attachments: [])
        store.pauseQueue(for: pane, reason: .user)
        store.notePaneInfoUpdated(try makePaneInfo(id: 9406, status: "Idle"))

        let secondID = store.promptQueue(for: pane).items[1].id
        var sendResult: Result<AgentPromptSubmitOutcome, AgentStoreError>?
        store.sendQueuedPromptNow(pane: pane, id: secondID) { sendResult = $0 }

        if case .failure(let err) = sendResult {
            XCTAssertEqual(err.disposition, .definiteRejection)
        } else {
            XCTFail("Expected busy rejection")
        }
        XCTAssertEqual(
            store.promptQueue(for: pane).items.map(\.text),
            ["First item", "Second item", "Third item"],
            "Definitive Send Now rejection must restore the item in its original FIFO position"
        )
        XCTAssertTrue(store.promptQueue(for: pane).isPaused)
    }

    func testSendNowRejectedMiddleItemRestoresAheadOfNewerDraftsWhenNeighborsRemoved() throws {
        let store = AgentStreamStore.shared
        let pane = PaneKey(testHost, 9406)

        @MainActor final class HoldState {
            var heldCompletion: (@MainActor @Sendable (Any?) -> Void)?
        }
        let state = HoldState()

        store.isConnected = { _ in true }
        store.requestAsync = { _, _, _, completion in
            state.heldCompletion = completion
        }

        store.notePaneInfoUpdated(try makePaneInfo(id: 9406, status: "Working"))
        store.queuePrompt(pane: pane, text: "A", attachments: [])
        store.queuePrompt(pane: pane, text: "B", attachments: [])
        store.queuePrompt(pane: pane, text: "C", attachments: [])
        store.pauseQueue(for: pane, reason: .user)
        store.notePaneInfoUpdated(try makePaneInfo(id: 9406, status: "Idle"))

        let items = store.promptQueue(for: pane).items
        store.sendQueuedPromptNow(pane: pane, id: items[1].id)
        XCTAssertNotNil(state.heldCompletion)

        // While B is in-flight, user removes both neighbors A and C, then appends a newer draft D.
        store.removeQueuedPrompt(id: items[0].id, for: pane)
        store.removeQueuedPrompt(id: items[2].id, for: pane)
        store.queuePrompt(pane: pane, text: "D", attachments: [])
        XCTAssertEqual(store.promptQueue(for: pane).items.map(\.text), ["D"])

        // B is definitively rejected -> must restore at index 0 ahead of newer draft D.
        state.heldCompletion?(["error": "the agent is working"])
        XCTAssertEqual(
            store.promptQueue(for: pane).items.map(\.text),
            ["B", "D"],
            "Rejected follow-up with no surviving neighbors must restore ahead of drafts queued later"
        )
    }

    func testQueueSuspendsAutoDispatchDuringInlineEditWithoutClobberingPauseReason() throws {
        let store = AgentStreamStore.shared
        let pane = PaneKey(testHost, 9406)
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

        store.notePaneInfoUpdated(try makePaneInfo(id: 9406, status: "Working"))
        store.queuePrompt(pane: pane, text: "Original text", attachments: [])
        let itemID = try XCTUnwrap(store.promptQueue(for: pane).items.first?.id)

        // Start inline editing, then agent becomes Idle before Save.
        store.setEditingQueuedPrompt(true, for: pane)
        store.notePaneInfoUpdated(try makePaneInfo(id: 9406, status: "Idle"))
        XCTAssertTrue(submitted.isEmpty, "Queue must not auto-send while an item is being edited")
        XCTAssertEqual(store.promptQueue(for: pane).items.count, 1)

        // Save edited text and release edit hold -> dispatches edited text!
        XCTAssertTrue(store.updateQueuedPrompt(id: itemID, text: "Updated text", for: pane))
        store.setEditingQueuedPrompt(false, for: pane)
        XCTAssertEqual(submitted, ["Updated text"])
    }

    func testPauseDuringInFlightSendDoesNotDiscardDefinitivelyRejectedPrompt() throws {
        let store = AgentStreamStore.shared
        let pane = PaneKey(testHost, 9407)
        var heldCompletion: (@MainActor @Sendable (Any?) -> Void)?

        store.isConnected = { _ in true }
        store.requestAsync = { _, _, _, completion in
            heldCompletion = completion
        }

        store.notePaneInfoUpdated(try makePaneInfo(id: 9407, status: "Working"))
        store.queuePrompt(pane: pane, text: "Head prompt", attachments: [])
        store.queuePrompt(pane: pane, text: "Second prompt", attachments: [])

        // Idle starts draining "Head prompt" (held in flight).
        store.notePaneInfoUpdated(try makePaneInfo(id: 9407, status: "Idle"))
        XCTAssertEqual(store.promptQueue(for: pane).items.map(\.text), ["Second prompt"])

        // User pauses while Head prompt is still in flight.
        store.pauseQueue(for: pane, reason: .user)
        XCTAssertEqual(store.promptQueue(for: pane).pauseReason, .user)

        // Daemon definitively rejects the held send -> Head prompt is restored and .user pause reason preserved.
        heldCompletion?(["error": "the agent is working"])
        XCTAssertEqual(store.promptQueue(for: pane).items.map(\.text), ["Head prompt", "Second prompt"])
        XCTAssertTrue(store.promptQueue(for: pane).isPaused)
        XCTAssertEqual(store.promptQueue(for: pane).pauseReason, .user)
    }

    func testInFlightSlotReservationPreventsDroppingRejectedHeadOnFullQueue() throws {
        let store = AgentStreamStore.shared
        let pane = PaneKey(testHost, 9407)
        var heldCompletion: (@MainActor @Sendable (Any?) -> Void)?

        store.isConnected = { _ in true }
        store.requestAsync = { _, _, _, completion in
            heldCompletion = completion
        }

        store.notePaneInfoUpdated(try makePaneInfo(id: 9407, status: "Working"))
        for i in 1...AgentPanePromptQueue.maxItems {
            XCTAssertTrue(store.queuePrompt(pane: pane, text: "Item \(i)", attachments: []))
        }

        // Idle starts draining Item 1 (7 waiting + 1 reserved = 8).
        store.notePaneInfoUpdated(try makePaneInfo(id: 9407, status: "Idle"))
        XCTAssertEqual(store.promptQueue(for: pane).items.count, 7)
        XCTAssertEqual(store.promptQueue(for: pane).reservedInFlightCount, 1)
        XCTAssertTrue(store.promptQueue(for: pane).isFull)

        // Enqueuing a 9th item while Item 1 is in flight must be rejected.
        XCTAssertFalse(store.queuePrompt(pane: pane, text: "Item 9", attachments: []))

        // Definitive rejection restores Item 1 back to index 0 without dropping it.
        heldCompletion?(["error": "the agent is working"])
        XCTAssertEqual(store.promptQueue(for: pane).items.count, 8)
        XCTAssertEqual(store.promptQueue(for: pane).items.first?.text, "Item 1")
        XCTAssertEqual(store.promptQueue(for: pane).reservedInFlightCount, 0)
    }

    func testSessionSwitchDuringAttachmentMaterializationCancelsInFlightLastQueuedItem() async throws {
        let store = AgentStreamStore.shared
        let pane = PaneKey(testHost, 9408)
        var requestCount = 0
        var heldUploadCompletion: (@MainActor @Sendable ((path: String?, error: String?)) -> Void)?

        store.isConnected = { _ in true }
        store.writeTempFileAsync = { _, _, _, completion in
            heldUploadCompletion = completion
        }
        store.requestAsync = { _, _, _, completion in
            requestCount += 1
            completion(["AgentPrompt": "Submitted"])
        }

        let pngBase64 = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg=="
        let pngData = try XCTUnwrap(Data(base64Encoded: pngBase64))
        let att = AgentPendingAttachment(filename: "shot.png", mimeType: "image/png", imageData: pngData, byteCount: UInt64(pngData.count))

        store.notePaneInfoUpdated(try makePaneInfo(id: 9408, agentKind: "claude", status: "Working", sessionId: "sess-old"))
        XCTAssertTrue(store.queuePrompt(pane: pane, text: "For old session", attachments: [att]))

        // Idle pops the last queued item and starts remote attachment upload.
        store.notePaneInfoUpdated(try makePaneInfo(id: 9408, agentKind: "claude", status: "Idle", sessionId: "sess-old"))

        // Wait briefly for detached task to reach writeTempFileAsync on MainActor.
        for _ in 0..<40 where heldUploadCompletion == nil {
            try await Task.sleep(for: .milliseconds(5))
        }
        XCTAssertNotNil(heldUploadCompletion)

        // Confirmed session switch happens while attachment upload is still in flight!
        store.notePaneInfoUpdated(try makePaneInfo(id: 9408, agentKind: "claude", status: "Idle", sessionId: "sess-new"))

        // Upload finishes -> preflight validity check aborts BEFORE hitting daemon requestAsync!
        heldUploadCompletion?((path: "/tmp/remote-shot.png", error: nil))
        XCTAssertEqual(requestCount, 0, "Prompt bound to old session must never be transmitted to new session")
        XCTAssertTrue(store.promptQueue(for: pane).isEmpty)
    }

    func testSameEpochLostAcknowledgementDoesNotReinsertUncertainPromptIntoFIFO() throws {
        let store = AgentStreamStore.shared
        let pane = PaneKey(testHost, 9406)

        @MainActor final class TimeoutCaseState {
            var submitted: [String] = []
            var nextReply: Any? = nil
        }
        let state = TimeoutCaseState()

        store.isConnected = { _ in true }
        store.connectionEpoch = { _ in 5 }
        store.requestAsync = { obj, _, _, completion in
            if let dict = obj as? [String: Any],
               let payload = dict["AgentPrompt"] as? [String: Any],
               let text = payload["text"] as? String {
                state.submitted.append(text)
                completion(state.nextReply)
                return
            }
            completion(nil)
        }

        let ambiguousReplies: [(String, Any?)] = [
            ("nil timeout", nil),
            ("daemon timeout", ["error": "thurmd did not answer in time"]),
            ("direct host timeout", ["error": "the host did not answer in time"]),
            ("connection lost", ["error": "connection to thurmd lost"]),
            ("unreadable answer", ["error": "the daemon's answer could not be read"]),
        ]

        for (label, reply) in ambiguousReplies {
            store.clearPane(pane)
            state.submitted.removeAll()
            state.nextReply = reply

            store.notePaneInfoUpdated(try makePaneInfo(id: 9406, status: "Working"))
            store.queuePrompt(pane: pane, text: "First timed-out prompt", attachments: [])
            store.queuePrompt(pane: pane, text: "Second untouched prompt", attachments: [])

            store.notePaneInfoUpdated(try makePaneInfo(id: 9406, status: "Idle"))
            XCTAssertEqual(state.submitted, ["First timed-out prompt"], "Expected single submit for \(label)")
            XCTAssertEqual(
                store.promptQueue(for: pane).items.map(\.text),
                ["Second untouched prompt"],
                "Uncertain prompt (\(label)) must NOT be re-inserted into the resumable FIFO"
            )
            XCTAssertTrue(store.promptQueue(for: pane).isPaused, "Queue must pause after \(label)")
            XCTAssertNotNil(store.promptQueue(for: pane).unconfirmedDeliveryMessage, "Notice must be shown for \(label)")
        }
    }

    func testSendNowRequiresFreshEpochPaneMetadataAndReconcilesIdentityBeforeDequeuing() throws {
        let store = AgentStreamStore.shared
        let pane = PaneKey(testHost, 9404)

        @MainActor final class ReconnectState {
            var epoch = 1
            var connected = true
            var submitted: [String] = []
        }
        let state = ReconnectState()

        store.isConnected = { _ in state.connected }
        store.connectionEpoch = { _ in state.epoch }
        store.requestAsync = { obj, _, _, completion in
            if let dict = obj as? [String: Any],
               let payload = dict["AgentPrompt"] as? [String: Any],
               let text = payload["text"] as? String {
                state.submitted.append(text)
                completion(["AgentPrompt": "Submitted"])
                return
            }
            completion(nil)
        }

        store.notePaneInfoUpdated(try makePaneInfo(id: 9404, status: "Working", sessionId: "sess-1"))
        store.queuePrompt(pane: pane, text: "Retained follow-up", attachments: [])

        // Disconnect and reconnect BEFORE fresh PaneInfo arrives.
        state.connected = false
        state.epoch += 1
        store.clearHost(testHost)
        state.connected = true

        XCTAssertFalse(store.canSendQueuedPromptNow(for: pane), "Send Now must be disabled until fresh current-epoch PaneInfo arrives")
        var preRefreshResult: Result<AgentPromptSubmitOutcome, AgentStoreError>?
        store.sendQueuedPromptNow(pane: pane) { preRefreshResult = $0 }
        if case .failure = preRefreshResult {} else { XCTFail("Send Now before fresh PaneInfo must fail") }
        XCTAssertTrue(state.submitted.isEmpty)
        XCTAssertEqual(store.promptQueue(for: pane).items.map(\.text), ["Retained follow-up"])

        // Fresh PaneInfo reports Working -> Send Now remains blocked without mutating queue.
        store.notePaneInfoUpdated(try makePaneInfo(id: 9404, status: "Working", sessionId: "sess-1"))
        XCTAssertFalse(store.canSendQueuedPromptNow(for: pane))
        var busyResult: Result<AgentPromptSubmitOutcome, AgentStoreError>?
        store.sendQueuedPromptNow(pane: pane) { busyResult = $0 }
        if case .failure = busyResult {} else { XCTFail("Send Now while Working must fail without dequeuing") }
        XCTAssertEqual(store.promptQueue(for: pane).items.map(\.text), ["Retained follow-up"])

        // Fresh PaneInfo reports Idle on the SAME session -> Send Now becomes eligible and succeeds.
        store.notePaneInfoUpdated(try makePaneInfo(id: 9404, status: "Idle", sessionId: "sess-1"))
        XCTAssertTrue(store.canSendQueuedPromptNow(for: pane))
        var okResult: Result<AgentPromptSubmitOutcome, AgentStoreError>?
        store.sendQueuedPromptNow(pane: pane) { okResult = $0 }
        XCTAssertEqual(try okResult?.get(), .submitted)
        XCTAssertEqual(state.submitted, ["Retained follow-up"])
    }

    func testInlineEditGuardSurvivesDisconnectAndBlocksResumeUntilEditEnds() throws {
        let store = AgentStreamStore.shared
        let pane = PaneKey(testHost, 9406)

        @MainActor final class EditReconnectState {
            var epoch = 1
            var connected = true
            var submitted: [String] = []
        }
        let state = EditReconnectState()

        store.isConnected = { _ in state.connected }
        store.connectionEpoch = { _ in state.epoch }
        store.requestAsync = { obj, _, _, completion in
            if let dict = obj as? [String: Any],
               let payload = dict["AgentPrompt"] as? [String: Any],
               let text = payload["text"] as? String {
                state.submitted.append(text)
                completion(["AgentPrompt": "Submitted"])
                return
            }
            completion(nil)
        }

        store.notePaneInfoUpdated(try makePaneInfo(id: 9406, status: "Working", sessionId: "sess-1"))
        store.queuePrompt(pane: pane, text: "Original text", attachments: [])
        let itemID = try XCTUnwrap(store.promptQueue(for: pane).items.first?.id)

        // Begin inline editing, then disconnect.
        store.setEditingQueuedPrompt(true, for: pane)
        state.connected = false
        state.epoch += 1
        store.clearHost(testHost)
        XCTAssertTrue(store.promptQueue(for: pane).isPaused)

        // Reconnect, feed fresh Idle metadata, and click Resume while editor is still open.
        state.connected = true
        store.notePaneInfoUpdated(try makePaneInfo(id: 9406, status: "Idle", sessionId: "sess-1"))
        store.resumeQueue(for: pane)
        XCTAssertTrue(state.submitted.isEmpty, "Resume must not dispatch old text while inline editor is still open")
        XCTAssertFalse(store.canSendQueuedPromptNow(for: pane))

        // Save new text and close editor -> new saved text is dispatched!
        XCTAssertTrue(store.updateQueuedPrompt(id: itemID, text: "Edited after reconnect", for: pane))
        store.setEditingQueuedPrompt(false, for: pane)
        XCTAssertEqual(state.submitted, ["Edited after reconnect"])
    }

    func testDisconnectDuringAttachmentPreparationRestoresQueuedPromptPausedWithoutSubmitting() async throws {
        let store = AgentStreamStore.shared
        let remoteHost = HostId("remote-box")
        let pane = PaneKey(remoteHost, 9408)
        defer { store.clearPane(pane) }

        @MainActor final class PrepState {
            var epoch = 1
            var connected = true
            var submittedPrompts: [String] = []
            var heldUploadCompletion: (@MainActor @Sendable ((path: String?, error: String?)) -> Void)?
            var uploadStartedCont: CheckedContinuation<Void, Never>?
        }
        let state = PrepState()

        store.isConnected = { _ in state.connected }
        store.connectionEpoch = { _ in state.epoch }
        store.writeTempFileAsync = { _, _, _, completion in
            state.heldUploadCompletion = completion
            state.uploadStartedCont?.resume()
            state.uploadStartedCont = nil
        }
        store.requestAsync = { obj, _, _, completion in
            if let dict = obj as? [String: Any],
               let payload = dict["AgentPrompt"] as? [String: Any],
               let text = payload["text"] as? String {
                state.submittedPrompts.append(text)
                completion(["AgentPrompt": "Submitted"])
                return
            }
            completion(nil)
        }

        let pngBase64 = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg=="
        let pngData = try XCTUnwrap(Data(base64Encoded: pngBase64))
        let attachment = AgentPendingAttachment(filename: "shot.png", mimeType: "image/png", imageData: pngData, byteCount: UInt64(pngData.count))

        store.notePaneInfoUpdated(try makePaneInfo(host: remoteHost, id: 9408, status: "Working", sessionId: "sess-r1"))
        store.queuePrompt(pane: pane, text: "With screenshot", attachments: [attachment])
        store.queuePrompt(pane: pane, text: "Follow-up two", attachments: [])

        // Idle begins draining head -> wait deterministically for remote attachment upload to start before AgentPrompt is issued.
        let idleInfo = try makePaneInfo(host: remoteHost, id: 9408, status: "Idle", sessionId: "sess-r1")
        await withCheckedContinuation { cont in
            state.uploadStartedCont = cont
            store.notePaneInfoUpdated(idleInfo)
        }
        XCTAssertNotNil(state.heldUploadCompletion)
        XCTAssertTrue(state.submittedPrompts.isEmpty)

        // Disconnect via Core while attachment preparation is still in-flight.
        state.connected = false
        state.epoch += 1
        Core.shared.disconnect(remoteHost)

        // Item known not to have been submitted must be restored to FIFO and paused.
        XCTAssertEqual(store.promptQueue(for: pane).items.map(\.text), ["With screenshot", "Follow-up two"])
        XCTAssertTrue(store.promptQueue(for: pane).isPaused)
        XCTAssertEqual(store.promptQueue(for: pane).pauseReason, .disconnected)

        // Late upload completion must NOT issue AgentPrompt or duplicate the item.
        state.heldUploadCompletion?((path: "/tmp/remote/shot.png", error: nil))
        XCTAssertTrue(state.submittedPrompts.isEmpty)
        XCTAssertEqual(store.promptQueue(for: pane).items.map(\.text), ["With screenshot", "Follow-up two"])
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

        store.pauseQueue(for: pane, reason: .user)
        XCTAssertTrue(store.promptQueue(for: pane).isPaused)
        store.notePaneInfoUpdated(try makePaneInfo(id: 9403, status: "Idle"))
        XCTAssertTrue(submitted.isEmpty)

        store.resumeQueue(for: pane)
        XCTAssertEqual(submitted, ["Step A"])
        XCTAssertFalse(store.promptQueue(for: pane).isPaused)
        XCTAssertEqual(store.promptQueue(for: pane).items.map(\.text), ["Step B"])

        store.notePaneInfoUpdated(try makePaneInfo(id: 9403, status: "Error"))
        XCTAssertTrue(store.promptQueue(for: pane).isPaused)
        XCTAssertEqual(store.promptQueue(for: pane).pauseReason, .turnError)

        store.notePaneInfoUpdated(try makePaneInfo(id: 9403, status: "Idle"))
        XCTAssertEqual(submitted, ["Step A"])
        XCTAssertEqual(store.promptQueue(for: pane).items.count, 1)

        store.queuePrompt(pane: pane, text: "Step C", attachments: [])
        store.notePaneInfoUpdated(try makePaneInfo(id: 9403, status: "Working"))
        store.resumeQueue(for: pane)
        XCTAssertFalse(store.promptQueue(for: pane).isPaused)
        store.interruptAgent(pane: pane)
        XCTAssertTrue(store.promptQueue(for: pane).isPaused)
        XCTAssertEqual(store.promptQueue(for: pane).pauseReason, .interrupted)
    }

    func testMultiItemQueuePausesOnDisconnectRequiresFreshEpochForResumeAndRejectsOfflineSendNow() throws {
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

        let workingInfo = try makePaneInfo(id: 9404, status: "Working", sessionId: "sess-1")
        SessionManager.shared.panes[pane] = try makePaneInfo(id: 9404, status: "Idle", sessionId: "sess-1")
        store.notePaneInfoUpdated(workingInfo)
        store.queuePrompt(pane: pane, text: "Uncertain in-flight", attachments: [])
        store.queuePrompt(pane: pane, text: "Remaining follow-up", attachments: [])

        store.notePaneInfoUpdated(try makePaneInfo(id: 9404, status: "Idle", sessionId: "sess-1"))
        XCTAssertEqual(submitted, ["Uncertain in-flight"])
        XCTAssertEqual(store.promptQueue(for: pane).items.map(\.text), ["Remaining follow-up"])

        // Disconnect via Core.shared.disconnect (also covers supervisor-driven remote disconnects).
        connected = false
        epoch += 1
        Core.shared.disconnect(testHost)

        // Late callback from pre-disconnect send must NOT re-insert uncertain prompt.
        heldCompletion?(["error": "connection reset"])

        XCTAssertTrue(store.promptQueue(for: pane).isPaused)
        XCTAssertEqual(store.promptQueue(for: pane).pauseReason, .disconnected)
        XCTAssertEqual(store.promptQueue(for: pane).items.map(\.text), ["Remaining follow-up"])

        // Offline Resume and offline Send Now must leave queue paused and items completely intact.
        XCTAssertFalse(store.canResumeQueue(for: pane))
        store.resumeQueue(for: pane)
        XCTAssertTrue(store.promptQueue(for: pane).isPaused)
        XCTAssertEqual(store.promptQueue(for: pane).pauseReason, .disconnected)
        XCTAssertEqual(store.promptQueue(for: pane).items.map(\.text), ["Remaining follow-up"])

        var offlineSendResult: Result<AgentPromptSubmitOutcome, AgentStoreError>?
        store.sendQueuedPromptNow(pane: pane) { offlineSendResult = $0 }
        if case .failure = offlineSendResult {} else { XCTFail("Offline Send Now must fail") }
        XCTAssertEqual(store.promptQueue(for: pane).items.map(\.text), ["Remaining follow-up"])

        // Reconnect BEFORE fresh PaneInfo arrives -> resumeQueue still waits for fresh metadata!
        connected = true
        XCTAssertFalse(store.canResumeQueue(for: pane))
        store.resumeQueue(for: pane)
        XCTAssertTrue(store.promptQueue(for: pane).isPaused)
        XCTAssertEqual(submitted, ["Uncertain in-flight"])

        // Fresh PaneInfo arrives on the new connection epoch -> stays paused until explicit Resume!
        let reboundState = store.paneState(for: pane)
        XCTAssertTrue(reboundState.promptQueue.isPaused)
        store.notePaneInfoUpdated(try makePaneInfo(id: 9404, status: "Idle", sessionId: "sess-1"))
        XCTAssertEqual(submitted, ["Uncertain in-flight"], "Must never auto-dispatch after reconnect before explicit resume")
        XCTAssertTrue(store.canResumeQueue(for: pane))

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

        store.notePaneInfoUpdated(try makePaneInfo(id: 9405, agentKind: nil))
        XCTAssertEqual(store.promptQueue(for: pane).items.count, 1)

        store.notePaneInfoUpdated(try makePaneInfo(id: 9405, agentKind: "claude", status: "Working", sessionId: "sess-B"))
        XCTAssertTrue(store.promptQueue(for: pane).isEmpty)

        store.queuePrompt(pane: pane, text: "For Claude B", attachments: [])
        XCTAssertEqual(store.promptQueue(for: pane).items.count, 1)
        store.notePaneInfoUpdated(try makePaneInfo(id: 9405, agentKind: "codex", status: "Working", sessionId: nil))
        XCTAssertTrue(store.promptQueue(for: pane).isEmpty)

        store.queuePrompt(pane: pane, text: "For Codex", attachments: [])
        XCTAssertEqual(store.promptQueue(for: pane).items.count, 1)
        store.clearPane(pane)
        XCTAssertTrue(store.promptQueue(for: pane).isEmpty)
    }

    func testDiffAgentPromptQueueResumeFromErrorSendNowClearsPauseInterruptAndOfflineGuards() throws {
        let queue = AgentPromptQueue.shared
        let pane = PaneKey(testHost, 9405)
        var status: AgentStatus = .working
        var connected = true
        var sent: [String] = []

        queue.isConnected = { _ in connected }
        queue.agentForPane = { _ in
            AgentState(name: "Claude", kind: "claude", status: status)
        }
        queue.submitPrompt = { _, text, _, completion in
            sent.append(text)
            completion(.success(()))
        }

        queue.enqueueOrSend(pane: pane, locationLabel: "a.swift:L1", promptText: "Review 1", singleLineFallback: "Review 1")
        XCTAssertEqual(queue.state(for: pane).queued.count, 1)

        // 1. .error auto-pauses, and clicking Resume while still in .error dispatches!
        status = .error
        queue.handlePaneInfoUpdated(try makePaneInfo(id: 9405, status: "Error"))
        XCTAssertTrue(queue.state(for: pane).isPaused)
        XCTAssertTrue(sent.isEmpty)

        queue.resumeQueue(for: pane)
        XCTAssertEqual(sent, ["Review 1"], "Explicit Resume must dispatch even while status is still .error")
        XCTAssertFalse(queue.state(for: pane).isPaused)

        // 2. Pausing a 1-item queue and draining it with Send Now clears stale isPaused.
        status = .working
        queue.enqueueOrSend(pane: pane, locationLabel: "b.swift:L2", promptText: "Review 2", singleLineFallback: "Review 2")
        queue.pauseQueue(for: pane)
        XCTAssertTrue(queue.state(for: pane).isPaused)
        queue.sendNextNow(for: pane)
        XCTAssertEqual(sent, ["Review 1", "Review 2"])
        XCTAssertFalse(queue.state(for: pane).isPaused, "Draining queue via Send Now must clear isPaused")

        // A newly queued review now drains cleanly on working -> idle.
        queue.enqueueOrSend(pane: pane, locationLabel: "c.swift:L3", promptText: "Review 3", singleLineFallback: "Review 3")
        queue.handlePaneInfoUpdated(try makePaneInfo(id: 9405, status: "Working"))
        status = .idle
        queue.handlePaneInfoUpdated(try makePaneInfo(id: 9405, status: "Idle"))
        XCTAssertEqual(sent, ["Review 1", "Review 2", "Review 3"])

        // 3. Chat Stop (interruptAgent) pauses Diff review queue so working -> idle without error does NOT drain.
        status = .working
        AgentStreamStore.shared.isConnected = { _ in true }
        AgentStreamStore.shared.hasCapability = { _, cap in cap == "agent-interrupt" }
        AgentStreamStore.shared.requestAsync = { _, _, _, completion in completion(["Ok": NSNull()]) }
        queue.enqueueOrSend(pane: pane, locationLabel: "d.swift:L4", promptText: "Review 4", singleLineFallback: "Review 4")
        queue.handlePaneInfoUpdated(try makePaneInfo(id: 9405, status: "Working"))
        AgentStreamStore.shared.interruptAgent(pane: pane)
        XCTAssertTrue(queue.state(for: pane).isPaused)

        status = .idle
        queue.handlePaneInfoUpdated(try makePaneInfo(id: 9405, status: "Idle"))
        XCTAssertEqual(sent, ["Review 1", "Review 2", "Review 3"], "Working->Idle after Chat Stop must not drain Diff queue")

        // 4. Offline Resume leaves pause flag and FIFO completely untouched.
        connected = false
        queue.handleDisconnect(host: testHost)
        queue.resumeQueue(for: pane)
        XCTAssertTrue(queue.state(for: pane).isPaused)
        XCTAssertEqual(queue.state(for: pane).queued.map(\.promptText), ["Review 4"])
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
        XCTAssertEqual(options[0].selectableModels, ["sonnet", "opus"])
        XCTAssertEqual(options[0].allowedModes, [.standard, .plan])
        XCTAssertFalse(options[0].allowedModes.contains(.fullAccess))
        XCTAssertEqual(options[1].allowedModes, [.standard, .fullAccess])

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
        XCTAssertEqual(body["mode"] as? String, "standard")
        XCTAssertEqual(body["model"] as? String, "sonnet")
        XCTAssertEqual((body["inherit_cwd_from"] as? NSNumber)?.uint64Value, 42)
        XCTAssertEqual(body["initial_prompt"] as? String, "Inspect\nthe diff")
        XCTAssertEqual(body["idempotency_key"] as? String, "key-123")
    }

    func testLauncherRequiresFreshFullAccessSelectionAfterSwitchingAgents() throws {
        let suiteName = "thurm.test.launcher.\(UUID().uuidString)"
        let defaults = try XCTUnwrap(UserDefaults(suiteName: suiteName))
        defer { defaults.removePersistentDomain(forName: suiteName) }

        let prefs = AgentLauncherPreferences(defaults: defaults)
        let options = [
            AgentLaunchOption(kind: "claude", name: "Claude", preset: "claude", available: true, defaultModel: "sonnet", models: ["sonnet"], modes: [.standard, .fullAccess]),
            AgentLaunchOption(kind: "codex", name: "Codex", preset: "codex", available: true, defaultModel: "gpt-5.4", models: ["gpt-5.4"], modes: [.standard, .fullAccess]),
        ]

        let state = AgentLauncherState()
        state.applyOptions(options, host: "host-a", preferences: prefs)
        XCTAssertEqual(state.selectedPreset, "claude")

        state.selectMode(.fullAccess)
        XCTAssertEqual(state.selectedMode, .fullAccess)

        // Switching to Codex (which ALSO advertises Full Access) MUST reset mode back to Standard!
        state.selectPreset("codex", host: "host-a", preferences: prefs)
        XCTAssertEqual(state.selectedPreset, "codex")
        XCTAssertEqual(state.selectedMode, .standard, "Full Access must never carry over across agent switches")

        // Refreshing options where current preset disappears and falls back to another also resets to Standard.
        state.selectMode(.fullAccess)
        state.applyOptions([options[0]], host: "host-a", preferences: prefs)
        XCTAssertEqual(state.selectedPreset, "claude")
        XCTAssertEqual(state.selectedMode, .standard)
    }

    func testLauncherFallbackUsesExactFFISchemaPreservesWhitespacePresetAndHandlesPromptFailureInDestination() async throws {
        let suiteName = "thurm.test.launcher.fallback.\(UUID().uuidString)"
        let defaults = try XCTUnwrap(UserDefaults(suiteName: suiteName))
        defer { defaults.removePersistentDomain(forName: suiteName) }

        @MainActor final class FallbackState {
            var capturedCreatePayload: [String: Any]?
            var openedInChat: [(PaneKey, PaneKey)] = []
            var destinationOutcomes: [(PaneKey, String, AgentInitialPromptOutcome)] = []
            var nextPromptOutcome: AgentInitialPromptOutcome = .delivered
        }
        let state = FallbackState()

        let transport = AgentLauncherService.Transport(
            hasCapability: { _, _ in false },
            isConnected: { _ in true },
            connectionEpoch: { _ in 1 },
            requestAsync: { object, _, _, completion in
                if let str = object as? String, str == "ListAgentPresets" {
                    completion(["AgentPresets": [
                        ["name": " claude-custom ", "command": ["claude"]],
                    ]])
                    return
                }
                if let dict = object as? [String: Any],
                   let create = dict["CreatePaneIdempotent"] as? [String: Any] {
                    state.capturedCreatePayload = create
                    completion(["PaneCreated": ["pane": NSNumber(value: UInt64(77))]])
                    return
                }
                completion(nil)
            },
            cachedPresets: { _ in [] },
            paneInfo: { pane in
                try? self.makePaneInfo(host: pane.host, id: pane.id, agentKind: nil, cwd: "/tmp/repo")
            },
            gridMetrics: { _ in (110, 34, 8, 16) },
            prepareWorktree: { _, _, _, _ in
                XCTFail("Current directory launch must not prepare a worktree")
                throw AgentLauncherError.invalidResponse
            },
            cleanupWorktreeTask: { _ in },
            setTaskPane: { _, _ in },
            openLaunchedPaneInChat: { src, dst in state.openedInChat.append((src, dst)) },
            surfacePromptOutcomeInDestination: { pane, prompt, outcome in
                state.destinationOutcomes.append((pane, prompt, outcome))
                return true
            },
            dispatchInitialPrompt: { _, _, _ in
                state.nextPromptOutcome
            }
        )

        let prefs = AgentLauncherPreferences(defaults: defaults)
        let service = AgentLauncherService(transport: transport, preferences: prefs)
        let options = await service.fetchOptions(for: testHost)
        XCTAssertEqual(options.count, 1)
        XCTAssertEqual(options[0].preset, " claude-custom ", "Exact wire preset name must be preserved verbatim")
        XCTAssertEqual(options[0].name, "claude-custom")

        // Verify FFI CreatePaneIdempotent schema: idempotency_key + pane.{size, agent_preset, env, hold, inherit_cwd_from}.
        let outcome = try await service.launch(
            sourcePane: PaneKey(testHost, 12),
            option: options[0],
            model: nil,
            mode: .standard,
            workspace: .currentDirectory,
            initialPrompt: "Explain this repository",
            idempotencyKey: "idem-1"
        )
        XCTAssertEqual(outcome.pane, PaneKey(testHost, 77))
        XCTAssertTrue(outcome.promptDelivered)
        XCTAssertEqual(prefs.lastPreset(for: testHost), " claude-custom ")
        XCTAssertEqual(state.capturedCreatePayload?["idempotency_key"] as? String, "idem-1")
        let innerPane = try XCTUnwrap(state.capturedCreatePayload?["pane"] as? [String: Any])
        XCTAssertEqual(innerPane["agent_preset"] as? String, " claude-custom ")
        XCTAssertEqual(innerPane["hold"] as? Bool, false)
        XCTAssertNotNil(innerPane["env"] as? [Any])
        XCTAssertEqual((innerPane["inherit_cwd_from"] as? NSNumber)?.uint64Value, 12)

        // When initial prompt dispatch fails after pane creation, surface error in destination pane!
        state.nextPromptOutcome = .definiteRejection("agent not ready")
        let partial = try await service.launch(
            sourcePane: PaneKey(testHost, 12),
            option: options[0],
            model: nil,
            mode: .standard,
            workspace: .currentDirectory,
            initialPrompt: "Retryable first prompt"
        )
        XCTAssertEqual(partial.pane, PaneKey(testHost, 77))
        XCTAssertFalse(partial.promptDelivered)
        XCTAssertTrue(partial.preservedInDestination)
        XCTAssertEqual(state.destinationOutcomes.count, 1)
        XCTAssertEqual(state.destinationOutcomes[0].0, PaneKey(testHost, 77))
        XCTAssertEqual(state.destinationOutcomes[0].1, "Retryable first prompt")
        XCTAssertEqual(state.destinationOutcomes[0].2, .definiteRejection("agent not ready"))
    }

    func testLauncherWorktreePreservesTrailingSpacePathSkipsCleanupOnAmbiguousReplyAndRejectsSupersededEpoch() async throws {
        let suiteName = "thurm.test.launcher.wt.\(UUID().uuidString)"
        let defaults = try XCTUnwrap(UserDefaults(suiteName: suiteName))
        defer { defaults.removePersistentDomain(forName: suiteName) }

        @MainActor final class WorktreeState {
            var capturedRepoPaths: [String] = []
            var capturedNoSetupFlags: [Bool] = []
            var cleanedUpTasks: [String] = []
            var openedTabs = 0
            var dispatchedPrompts = 0
            var epoch = 1
            var replyMode: String = "ok"
            var supersedeDuringSetTaskPane = false
            var cwdForPane: String = "/tmp/my-repo /subdir"
            var gitRootForPane: String? = "/tmp/my-repo"
        }
        let state = WorktreeState()

        let transport = AgentLauncherService.Transport(
            hasCapability: { _, cap in cap == "agent-launcher" },
            isConnected: { _ in true },
            connectionEpoch: { _ in state.epoch },
            requestAsync: { _, _, _, completion in
                switch state.replyMode {
                case "ok":
                    completion(["PaneCreated": ["pane": NSNumber(value: UInt64(88))]])
                case "explicitError":
                    completion(["error": "spawn failed"])
                case "ambiguousTimeout":
                    completion(nil)
                case "liveDaemonTimeout":
                    completion(["error": "thurmd did not answer in time"])
                case "liveDirectHostTimeout":
                    completion(["error": "the host did not answer in time"])
                case "liveConnectionLost":
                    completion(["error": "connection to thurmd lost"])
                case "liveUnreadable":
                    completion(["error": "the daemon's answer could not be read"])
                case "superseded":
                    state.epoch += 1
                    completion(["PaneCreated": ["pane": NSNumber(value: UInt64(99))]])
                default:
                    completion(nil)
                }
            },
            cachedPresets: { _ in [] },
            paneInfo: { pane in
                try? self.makePaneInfo(host: pane.host, id: pane.id, agentKind: nil, cwd: state.cwdForPane, gitRoot: state.gitRootForPane)
            },
            gridMetrics: { _ in (120, 36, 8, 16) },
            prepareWorktree: { _, repoPath, _, noSetup in
                state.capturedRepoPaths.append(repoPath)
                state.capturedNoSetupFlags.append(noSetup)
                return self.sampleTaskRecord()
            },
            cleanupWorktreeTask: { id in state.cleanedUpTasks.append(id) },
            setTaskPane: { _, _ in
                if state.supersedeDuringSetTaskPane {
                    state.epoch += 1
                }
            },
            openLaunchedPaneInChat: { _, _ in state.openedTabs += 1 },
            surfacePromptOutcomeInDestination: { _, _, _ in true },
            dispatchInitialPrompt: { _, _, _ in
                state.dispatchedPrompts += 1
                return .delivered
            }
        )

        let service = AgentLauncherService(transport: transport, preferences: AgentLauncherPreferences(defaults: defaults))
        let opt = AgentLaunchOption(kind: "claude", name: "Claude", preset: "claude", available: true, defaultModel: "sonnet", models: ["sonnet"], modes: [.standard, .plan])

        // 1a. Local host resolves worktree from exact unmodified PaneInfo.cwd (not trimmed git.root) and forwards noSetup.
        let localOutcome = try await service.launch(
            sourcePane: PaneKey(localHost, 10),
            option: opt,
            model: "sonnet",
            mode: .plan,
            workspace: .newWorktree,
            initialPrompt: "Build feature",
            skipProjectHooks: true
        )
        XCTAssertEqual(localOutcome.pane, PaneKey(localHost, 88))
        XCTAssertEqual(state.capturedRepoPaths, ["/tmp/my-repo /subdir"])
        XCTAssertEqual(state.capturedNoSetupFlags, [true])

        // 1b. Remote SSH host on an updated daemon ("exact-git-root") preserves exact spaced root even when unspaced sibling exists.
        state.capturedRepoPaths.removeAll()
        state.cwdForPane = "/Users/dev/my-repo /remote-only-subdir"
        state.gitRootForPane = "/Users/dev/my-repo "
        let exactRemoteRoot = try AgentLauncherService.resolveWorktreeSourceDirectory(
            host: testHost,
            info: try makePaneInfo(host: testHost, id: 10, agentKind: nil, cwd: "/Users/dev/my-repo /remote-only-subdir", gitRoot: "/Users/dev/my-repo "),
            hasExactGitRoot: true
        )
        XCTAssertEqual(exactRemoteRoot, "/Users/dev/my-repo ")

        // 1c. Remote SSH host on a legacy daemon whose git.root trimmed the trailing space rejects the unverified root
        // so an unspaced sibling checkout on the Mac is never silently snapshotted.
        XCTAssertThrowsError(try AgentLauncherService.resolveWorktreeSourceDirectory(
            host: testHost,
            info: try makePaneInfo(host: testHost, id: 10, agentKind: nil, cwd: "/Users/dev/my-repo /remote-only-subdir", gitRoot: "/Users/dev/my-repo"),
            hasExactGitRoot: false
        )) { err in
            XCTAssertEqual(err as? AgentLauncherError, .unverifiedRemoteRepositoryRoot)
        }
        // Symlinked/unmatched cwd on a legacy daemon also requires explicit local checkout selection.
        XCTAssertThrowsError(try AgentLauncherService.resolveWorktreeSourceDirectory(
            host: testHost,
            info: try makePaneInfo(host: testHost, id: 10, agentKind: nil, cwd: "/symlink/subdir", gitRoot: "/Users/dev/my-repo"),
            hasExactGitRoot: false
        )) { err in
            XCTAssertEqual(err as? AgentLauncherError, .unverifiedRemoteRepositoryRoot)
        }

        // 1d. Remote SSH host with verified matching prefix (no trimmed whitespace) passes git.root, not remote-only subdir.
        state.cwdForPane = "/Users/dev/my-repo/remote-only-subdir"
        state.gitRootForPane = "/Users/dev/my-repo"
        let remoteOutcome = try await service.launch(
            sourcePane: PaneKey(testHost, 10),
            option: opt,
            model: "sonnet",
            mode: .standard,
            workspace: .newWorktree,
            initialPrompt: "Remote task"
        )
        XCTAssertEqual(remoteOutcome.pane, PaneKey(testHost, 88))
        XCTAssertEqual(
            state.capturedRepoPaths,
            ["/Users/dev/my-repo"],
            "Remote SSH worktree launch must pass git.root, not a remote-only subdirectory cwd"
        )

        // 2. Ambiguous RPC timeouts & transport failures (including live FFI envelopes) NEVER delete prepared worktree.
        for mode in ["ambiguousTimeout", "liveDaemonTimeout", "liveDirectHostTimeout", "liveConnectionLost", "liveUnreadable"] {
            state.replyMode = mode
            do {
                _ = try await service.launch(
                    sourcePane: PaneKey(testHost, 10),
                    option: opt,
                    model: nil,
                    mode: .standard,
                    workspace: .newWorktree,
                    initialPrompt: nil
                )
                XCTFail("Expected ambiguousCreateOutcome for \(mode)")
            } catch let err as AgentLauncherError {
                if case .ambiguousCreateOutcome = err {} else { XCTFail("Unexpected error for \(mode): \(err)") }
            }
            XCTAssertTrue(state.cleanedUpTasks.isEmpty, "Ambiguous create reply (\(mode)) must never delete prepared worktree")
        }

        // 3. Explicit daemon rejection cleans up the prepared worktree.
        state.replyMode = "explicitError"
        do {
            _ = try await service.launch(
                sourcePane: PaneKey(testHost, 10),
                option: opt,
                model: nil,
                mode: .standard,
                workspace: .newWorktree,
                initialPrompt: nil
            )
            XCTFail("Expected daemon rejection")
        } catch let err as AgentLauncherError {
            XCTAssertEqual(err, .daemon("spawn failed"))
        }
        XCTAssertEqual(state.cleanedUpTasks, ["task-wt-1"])

        // 4. Superseded connection epoch rejects PaneCreated and never opens a tab.
        let tabsBefore = state.openedTabs
        state.replyMode = "superseded"
        do {
            _ = try await service.launch(
                sourcePane: PaneKey(testHost, 10),
                option: opt,
                model: nil,
                mode: .standard,
                workspace: .currentDirectory,
                initialPrompt: nil
            )
            XCTFail("Expected connectionSuperseded")
        } catch let err as AgentLauncherError {
            XCTAssertEqual(err, .connectionSuperseded(testHost))
        }
        XCTAssertEqual(state.openedTabs, tabsBefore)

        // 4b. Epoch changing while awaiting setTaskPane aborts before opening tab or sending prompt.
        let promptsBefore = state.dispatchedPrompts
        state.replyMode = "ok"
        state.supersedeDuringSetTaskPane = true
        do {
            _ = try await service.launch(
                sourcePane: PaneKey(testHost, 10),
                option: opt,
                model: nil,
                mode: .standard,
                workspace: .newWorktree,
                initialPrompt: "Never send across epoch"
            )
            XCTFail("Expected connectionSuperseded after setTaskPane")
        } catch let err as AgentLauncherError {
            XCTAssertEqual(err, .connectionSuperseded(testHost))
        }
        state.supersedeDuringSetTaskPane = false
        XCTAssertEqual(state.openedTabs, tabsBefore)
        XCTAssertEqual(state.dispatchedPrompts, promptsBefore)

        // 5. Non-repository shell directory (gitRoot == nil) rejects .newWorktree.
        state.gitRootForPane = nil
        state.replyMode = "ok"
        do {
            _ = try await service.launch(
                sourcePane: PaneKey(testHost, 10),
                option: opt,
                model: nil,
                mode: .standard,
                workspace: .newWorktree,
                initialPrompt: nil
            )
            XCTFail("Expected missingRepositoryPath for non-git directory")
        } catch let err as AgentLauncherError {
            XCTAssertEqual(err, .missingRepositoryPath)
        }
    }

    func testDelayedLaunchPreservesTextTypedWhileLaunchingAndRestoresOnFailure() async throws {
        let suiteName = "thurm.test.launcher.draft.\(UUID().uuidString)"
        let defaults = try XCTUnwrap(UserDefaults(suiteName: suiteName))
        defer { defaults.removePersistentDomain(forName: suiteName) }

        let pane = PaneKey(testHost, 9401)
        let vm = AgentChatPaneViewModel(pane: pane, store: .shared)
        let opt = AgentLaunchOption(kind: "claude", name: "Claude", preset: "claude", available: true, modes: [.standard])
        vm.launcherState.applyOptions([opt], host: testHost, preferences: AgentLauncherPreferences(defaults: defaults))

        @MainActor final class DelayedLaunchState {
            var releaseLaunch: (@MainActor () -> Void)?
            var shouldFail = false
        }
        let state = DelayedLaunchState()

        let transport = AgentLauncherService.Transport(
            hasCapability: { _, _ in true },
            isConnected: { _ in true },
            connectionEpoch: { _ in 1 },
            requestAsync: { _, _, _, completion in
                state.releaseLaunch = {
                    if state.shouldFail {
                        completion(["error": "daemon busy"])
                    } else {
                        completion(["PaneCreated": ["pane": NSNumber(value: UInt64(55))]])
                    }
                }
            },
            cachedPresets: { _ in [] },
            paneInfo: { _ in nil },
            gridMetrics: { _ in (120, 36, 8, 16) },
            prepareWorktree: { _, _, _, _ in self.sampleTaskRecord() },
            cleanupWorktreeTask: { _ in },
            setTaskPane: { _, _ in },
            openLaunchedPaneInChat: { _, _ in },
            surfacePromptOutcomeInDestination: { _, _, _ in true },
            dispatchInitialPrompt: { _, _, _ in .delivered }
        )
        let service = AgentLauncherService(transport: transport, preferences: AgentLauncherPreferences(defaults: defaults))

        // 1. On success, text typed while launching is preserved untouched.
        vm.composerDraft.draftText = "First prompt"
        let launchTask = try XCTUnwrap(vm.launchAgentFromDraft(service: service))
        XCTAssertEqual(vm.composerDraft.draftText, "", "Submitted snapshot should be consumed before awaiting")
        vm.composerDraft.draftText = "Typed while launching"

        for _ in 0..<40 where state.releaseLaunch == nil {
            try await Task.sleep(for: .milliseconds(5))
        }
        state.releaseLaunch?()
        await launchTask.value
        XCTAssertEqual(vm.composerDraft.draftText, "Typed while launching", "Successful launch must not clear text typed mid-launch")

        // 2. On failure, original prompt is restored ahead of newer text without overwriting it.
        state.releaseLaunch = nil
        state.shouldFail = true
        vm.composerDraft.draftText = "Failing prompt"
        let failTask = try XCTUnwrap(vm.launchAgentFromDraft(service: service))
        vm.composerDraft.draftText = "Newer note"

        for _ in 0..<40 where state.releaseLaunch == nil {
            try await Task.sleep(for: .milliseconds(5))
        }
        state.releaseLaunch?()
        await failTask.value
        XCTAssertEqual(vm.composerDraft.draftText, "Failing prompt\n\nNewer note")
    }

    func testFlowChipWrapMeasuresWidestRowWhenLastRowIsNarrower() {
        let sizes = [
            CGSize(width: 110, height: 28),
            CGSize(width: 110, height: 28),
            CGSize(width: 50, height: 28),
        ]
        // Max width 260 fits row 1 = 110 + 6 + 110 = 226, row 2 = 50.
        let measured = FlowChipWrap.measureSize(itemSizes: sizes, maxWidth: 260, spacing: 6)
        XCTAssertEqual(measured.width, 226, accuracy: 0.5)
        XCTAssertEqual(measured.height, 28 + 6 + 28, accuracy: 0.5)
    }

    // MARK: - 3. Inline Plan Card, Quick Commands, Skill Autocomplete, Contrast & Draft Guards

    func testInlinePlanCardResolvesMultiGroupTodoStorePreservesGroupHeadingsAndAccessibilityStatus() throws {
        let pane = PaneKey(testHost, 9401)
        let list = TodoList(
            list: .pane(pane.id),
            groups: [
                TodoGroup(
                    title: "Backend",
                    progress: nil,
                    items: [TodoItem(id: 1, text: "Verify schema", status: .done)]
                ),
                TodoGroup(
                    title: "Frontend",
                    progress: nil,
                    items: [
                        TodoItem(id: 2, text: "Verify schema", status: .active),
                        TodoItem(id: 3, text: "Ship PR", status: .pending),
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
        XCTAssertEqual(model.title, "Plan")
        XCTAssertEqual(model.groups.count, 2)
        XCTAssertEqual(model.groups.map(\.title), ["Backend", "Frontend"])
        XCTAssertEqual(model.completedCount, 1)
        XCTAssertEqual(model.totalCount, 3)
        XCTAssertEqual(model.activeStep?.text, "Verify schema")
        XCTAssertEqual(model.steps[0].accessibilityStatusLabel, "Completed")
        XCTAssertEqual(model.steps[1].accessibilityStatusLabel, "In progress")
        XCTAssertEqual(model.steps[2].accessibilityStatusLabel, "Pending")
    }

    func testInlinePlanCardHidesPreviousPlanAfterEmptyPlanUpdate() throws {
        let oldPlan = """
        {"plan":[
          {"content":"Old step","status":"in_progress"}
        ]}
        """
        let emptyClear = #"{"plan":[]}"#
        let items = [
            AgentItem(seq: 1, kind: .toolCall(callId: "c1", name: "update_plan", summary: "Set plan", detail: oldPlan, isDiff: false)),
            AgentItem(seq: 2, kind: .toolCall(callId: "c2", name: "update_plan", summary: "Clear plan", detail: emptyClear, isDiff: false)),
        ]
        XCTAssertNil(
            AgentPlanCardModel.resolve(todoList: nil, streamItems: items),
            "An explicit empty plan array must clear any previous transcript plan"
        )
        XCTAssertEqual(AgentPlanCardModel.parseSteps(from: "[]"), [])
        XCTAssertNil(AgentPlanCardModel.parseSteps(from: "unparseable text"))
    }

    func testQuickCommandPolicyProtectsUnsentDraftAndAttachments() {
        let draft = ComposerDraftState()
        draft.draftText = "Unsent important prompt"
        draft.attachments = [AgentPendingAttachment(filename: "shot.png", mimeType: "image/png", byteCount: 32)]

        // Cancelling confirmation leaves text and attachments untouched.
        XCTAssertFalse(AgentChatQuickCommandPolicy.apply(command: "/model", to: draft, confirmReplace: { false }))
        XCTAssertEqual(draft.draftText, "Unsent important prompt")
        XCTAssertEqual(draft.attachments.count, 1)

        // Accepting confirmation replaces cleanly.
        XCTAssertTrue(AgentChatQuickCommandPolicy.apply(command: "/model", to: draft, confirmReplace: { true }))
        XCTAssertEqual(draft.draftText, "/model ")
        XCTAssertTrue(draft.attachments.isEmpty)

        // Empty draft skips confirmation entirely.
        draft.clearDraft()
        var prompted = false
        XCTAssertTrue(AgentChatQuickCommandPolicy.apply(command: "/plan", to: draft, confirmReplace: {
            prompted = true
            return false
        }))
        XCTAssertFalse(prompted)
        XCTAssertEqual(draft.draftText, "/plan ")
    }

    func testSkillAutocompleteReplacesWholeTokenMidWordAndLeavesTrailingProseIntact() throws {
        let text = "Please run $review, then check logs"
        // Caret right after "$re" (UTF-16 index 14).
        let match = try XCTUnwrap(AgentSkillAutocompleteMatcher.match(in: text, cursorUTF16: 14))
        XCTAssertEqual(match.query, "re")
        let replaced = (text as NSString).replacingCharacters(in: match.replaceRange, with: "$refactor ")
        XCTAssertEqual(replaced, "Please run $refactor , then check logs")
    }

    func testSendButtonForegroundMaintainsReadableContrastOnWhiteAccent() {
        let palette = Array(repeating: UInt32(0xFFFFFF), count: 16)
        let colors = ChromeColors(
            background: 0x111111,
            foreground: 0xEEEEEE,
            cursor: 0xFFFFFF,
            palette: palette,
            isDark: true,
            p3: false
        )
        let whiteAccent = ChromeRGBA(0xFFFFFF)
        let normalFg = AgentChatComposerStyle.sendButtonForegroundRGBA(
            accent: whiteAccent,
            chromeColors: colors,
            increasedContrast: false
        )
        let highContrastFg = AgentChatComposerStyle.sendButtonForegroundRGBA(
            accent: whiteAccent,
            chromeColors: colors,
            increasedContrast: true
        )
        XCTAssertGreaterThanOrEqual(ChromeColors.contrastRatio(normalFg, over: whiteAccent), 4.5)
        XCTAssertGreaterThanOrEqual(ChromeColors.contrastRatio(highContrastFg, over: whiteAccent), 7.0)
    }

    func testEditAndResendPrefillsComposerBumpsGenerationAndFocusesComposer() {
        let pane = PaneKey(testHost, 9401)
        let vm = AgentChatPaneViewModel(pane: pane, store: .shared)
        vm.composerDraft.composerBannerError = "Old error"
        let genBefore = vm.composerDraft.generation
        let focusBefore = vm.composerFocusToken

        vm.beginEditAndResend(text: "/tmp/shot.png\n\nPlease rerun with --release")

        XCTAssertEqual(vm.composerDraft.draftText, "/tmp/shot.png\n\nPlease rerun with --release")
        XCTAssertTrue(vm.composerDraft.attachments.isEmpty)
        XCTAssertNil(vm.composerDraft.composerBannerError)
        XCTAssertEqual(vm.composerDraft.generation, genBefore + 1)
        XCTAssertEqual(vm.composerFocusToken, focusBefore + 1)
    }

    func testComposerDraftGenerationGuardDropsStaleAsyncAttachmentLoadsDeterministically() async throws {
        let draft = ComposerDraftState()
        let pngBase64 = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg=="
        let pngData = try XCTUnwrap(Data(base64Encoded: pngBase64))

        // 1. Start async attach, then clear draft immediately; await tasks deterministically.
        let staleTasks = ComposerDraftState.attach(dataList: [pngData], urls: [], to: draft) { _ in }
        draft.clearDraft()
        for task in staleTasks { await task.value }
        XCTAssertTrue(draft.attachments.isEmpty, "Late async attachment decode must not bleed across draft.generation")

        // 2. Explicit drop-captured generation that became stale before callback runs is also dropped.
        let dropGen = draft.generation
        draft.replaceDraft(text: "Next draft")
        let dropTasks = ComposerDraftState.attach(
            dataList: [pngData],
            urls: [],
            to: draft,
            expectedGeneration: dropGen
        ) { _ in }
        for task in dropTasks { await task.value }
        XCTAssertTrue(draft.attachments.isEmpty)

        // 3. Positive control: matching generation lands cleanly.
        let okTasks = ComposerDraftState.attach(dataList: [pngData], urls: [], to: draft) { _ in }
        for task in okTasks { await task.value }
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

    func testLaunchRejectsDraftWithAttachmentsAndInvalidWorktreeWithoutConsumingDraft() async throws {
        let suiteName = "thurm.test.launcher.elig.\(UUID().uuidString)"
        let defaults = try XCTUnwrap(UserDefaults(suiteName: suiteName))
        defer { defaults.removePersistentDomain(forName: suiteName) }

        let pane = PaneKey(testHost, 9401)
        let store = AgentStreamStore.shared
        // Agent exits leaving plain shell pane outside any Git repo.
        store.notePaneInfoUpdated(try makePaneInfo(id: 9401, agentKind: nil, cwd: "/tmp/plain-dir", gitRoot: nil))

        let vm = AgentChatPaneViewModel(pane: pane, store: store)
        let opt = AgentLaunchOption(kind: "claude", name: "Claude", preset: "claude", available: true, modes: [.standard])
        vm.launcherState.applyOptions([opt], host: testHost, preferences: AgentLauncherPreferences(defaults: defaults))

        @MainActor final class SpyState {
            var requestCount = 0
        }
        let spy = SpyState()
        let transport = AgentLauncherService.Transport(
            hasCapability: { _, _ in true },
            isConnected: { _ in true },
            connectionEpoch: { _ in 1 },
            requestAsync: { _, _, _, completion in
                spy.requestCount += 1
                completion(["PaneCreated": ["pane": NSNumber(value: UInt64(66))]])
            },
            cachedPresets: { _ in [] },
            paneInfo: { _ in try? self.makePaneInfo(id: 9401, agentKind: nil, cwd: "/tmp/plain-dir", gitRoot: nil) },
            gridMetrics: { _ in (120, 36, 8, 16) },
            prepareWorktree: { _, _, _, _ in self.sampleTaskRecord() },
            cleanupWorktreeTask: { _ in },
            setTaskPane: { _, _ in },
            openLaunchedPaneInChat: { _, _ in },
            surfacePromptOutcomeInDestination: { _, _, _ in true },
            dispatchInitialPrompt: { _, _, _ in .delivered }
        )
        let service = AgentLauncherService(transport: transport, preferences: AgentLauncherPreferences(defaults: defaults))

        // 1. Draft with attached image blocks Start/Return and preserves text + attachments intact.
        let pngBase64 = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg=="
        let pngData = try XCTUnwrap(Data(base64Encoded: pngBase64))
        let att = AgentPendingAttachment(filename: "diagram.png", mimeType: "image/png", imageData: pngData, byteCount: UInt64(pngData.count))
        vm.composerDraft.draftText = "Look at this screenshot"
        vm.composerDraft.attachments = [att]

        XCTAssertFalse(AgentChatLauncherEligibility.canStart(
            isLaunching: false,
            selectedOptionAvailable: true,
            hasAttachments: true,
            workspaceMode: .currentDirectory,
            canUseWorktree: true
        ))
        XCTAssertNil(vm.launchAgentFromDraft(service: service))
        XCTAssertEqual(spy.requestCount, 0)
        XCTAssertEqual(vm.composerDraft.draftText, "Look at this screenshot")
        XCTAssertEqual(vm.composerDraft.attachments.count, 1)
        XCTAssertNotNil(vm.composerDraft.composerBannerError)

        // 2. Explicit .newWorktree selection outside a Git repo is NOT silently reset and blocks Start/Return.
        vm.composerDraft.attachments = []
        vm.launcherState.workspaceMode = .newWorktree
        XCTAssertFalse(AgentChatLauncherEligibility.canStart(
            isLaunching: false,
            selectedOptionAvailable: true,
            hasAttachments: false,
            workspaceMode: .newWorktree,
            canUseWorktree: false
        ))
        XCTAssertNil(vm.launchAgentFromDraft(service: service))
        XCTAssertEqual(spy.requestCount, 0)
        XCTAssertEqual(vm.launcherState.workspaceMode, .newWorktree, "Must not silently fall back to Current directory")
        XCTAssertEqual(vm.composerDraft.draftText, "Look at this screenshot")
        XCTAssertEqual(vm.launcherState.errorMessage, AgentLauncherError.missingRepositoryPath.localizedDescription)
    }

    func testInitialPromptDispatchChecksEpochBeforeRetryAndSeparatesUnconfirmedDeliveryFromRejection() async throws {
        let pane = PaneKey(testHost, 9499)

        // 1. Transient startup error followed by connection epoch change before retry aborts without sending on new epoch.
        @MainActor final class RetryEpochState {
            var epoch = 1
            var attempts = 0
        }
        let retryState = RetryEpochState()
        let supersededOutcome = await AgentLauncherService.dispatchInitialPromptBoundToEpoch(
            pane: pane,
            prompt: "Run checks",
            launchEpoch: 1,
            timeout: 2.0,
            pollInterval: 0.02,
            isConnected: { _ in true },
            connectionEpoch: { _ in retryState.epoch },
            requestAsync: { _, _, _, completion in
                retryState.attempts += 1
                if retryState.attempts == 1 {
                    retryState.epoch = 2
                    completion(["error": "pane is not ready"])
                } else {
                    XCTFail("Must not send retry on superseded connection epoch")
                    completion(["AgentPrompt": "Submitted"])
                }
            }
        )
        XCTAssertEqual(retryState.attempts, 1)
        if case .connectionSuperseded = supersededOutcome {} else {
            XCTFail("Expected connectionSuperseded, got \(supersededOutcome)")
        }

        // 2. Live FFI timeout envelopes return .unconfirmedDelivery immediately without retrying.
        for timeoutMessage in ["thurmd did not answer in time", "the host did not answer in time"] {
            @MainActor final class TimeoutCounter { var attempts = 0 }
            let counter = TimeoutCounter()
            let outcome = await AgentLauncherService.dispatchInitialPromptBoundToEpoch(
                pane: pane,
                prompt: "Deploy changes",
                launchEpoch: 1,
                timeout: 2.0,
                pollInterval: 0.02,
                isConnected: { _ in true },
                connectionEpoch: { _ in 1 },
                requestAsync: { _, _, _, completion in
                    counter.attempts += 1
                    completion(["error": timeoutMessage])
                }
            )
            XCTAssertEqual(counter.attempts, 1, "Unconfirmed timeout must not retry and double-send")
            XCTAssertEqual(outcome, .unconfirmedDelivery(timeoutMessage))
        }

        // 3. Explicit non-transient daemon rejection returns .definiteRejection.
        let rejectedOutcome = await AgentLauncherService.dispatchInitialPromptBoundToEpoch(
            pane: pane,
            prompt: "Ask question",
            launchEpoch: 1,
            timeout: 2.0,
            pollInterval: 0.02,
            isConnected: { _ in true },
            connectionEpoch: { _ in 1 },
            requestAsync: { _, _, _, completion in
                completion(["error": "agent needs input before accepting prompt"])
            }
        )
        XCTAssertEqual(rejectedOutcome, .definiteRejection("agent needs input before accepting prompt"))
    }

    func testSourcePreservesFailedOrUnconfirmedPromptWhenDestinationTabCannotPreserveIt() async throws {
        let suiteName = "thurm.test.launcher.fallback.src.\(UUID().uuidString)"
        let defaults = try XCTUnwrap(UserDefaults(suiteName: suiteName))
        defer { defaults.removePersistentDomain(forName: suiteName) }

        let pane = PaneKey(testHost, 9401)
        let vm = AgentChatPaneViewModel(pane: pane, store: .shared)
        let opt = AgentLaunchOption(kind: "claude", name: "Claude", preset: "claude", available: true, modes: [.standard])
        vm.launcherState.applyOptions([opt], host: testHost, preferences: AgentLauncherPreferences(defaults: defaults))

        @MainActor final class MissingDestState {
            var nextOutcome: AgentInitialPromptOutcome = .definiteRejection("agent exited")
        }
        let state = MissingDestState()

        let transport = AgentLauncherService.Transport(
            hasCapability: { _, _ in true },
            isConnected: { _ in true },
            connectionEpoch: { _ in 1 },
            requestAsync: { _, _, _, completion in
                completion(["PaneCreated": ["pane": NSNumber(value: UInt64(88))]])
            },
            cachedPresets: { _ in [] },
            paneInfo: { _ in nil },
            gridMetrics: { _ in (120, 36, 8, 16) },
            prepareWorktree: { _, _, _, _ in self.sampleTaskRecord() },
            cleanupWorktreeTask: { _ in },
            setTaskPane: { _, _ in },
            openLaunchedPaneInChat: { _, _ in },
            surfacePromptOutcomeInDestination: { _, _, _ in false },
            dispatchInitialPrompt: { _, _, _ in state.nextOutcome }
        )
        let service = AgentLauncherService(transport: transport, preferences: AgentLauncherPreferences(defaults: defaults))

        // 1. Definite rejection when destination is gone -> restores draft in source with banner error.
        vm.composerDraft.draftText = "First prompt for parked/closed tab"
        let task1 = try XCTUnwrap(vm.launchAgentFromDraft(service: service))
        await task1.value
        XCTAssertEqual(vm.composerDraft.draftText, "First prompt for parked/closed tab")
        XCTAssertNotNil(vm.composerDraft.composerBannerError)
        XCTAssertTrue(vm.composerDraft.unconfirmedPromptRecoveries.isEmpty)

        // 2. Two consecutive unconfirmed deliveries when destination tabs are gone -> BOTH remain recoverable!
        state.nextOutcome = .unconfirmedDelivery("thurmd did not answer in time")
        vm.composerDraft.composerBannerError = nil
        vm.composerDraft.draftText = "First timed-out launch prompt"
        let task2 = try XCTUnwrap(vm.launchAgentFromDraft(service: service))
        await task2.value
        XCTAssertEqual(vm.composerDraft.draftText, "", "Unconfirmed delivery must not prefill a send-ready draft")

        state.nextOutcome = .unconfirmedDelivery("the host did not answer in time")
        vm.composerDraft.draftText = "Second timed-out launch prompt"
        let task3 = try XCTUnwrap(vm.launchAgentFromDraft(service: service))
        await task3.value
        XCTAssertEqual(vm.composerDraft.draftText, "")

        XCTAssertEqual(vm.composerDraft.unconfirmedPromptRecoveries.count, 2)
        XCTAssertEqual(vm.composerDraft.unconfirmedPromptRecoveries[0].prompt, "First timed-out launch prompt")
        XCTAssertEqual(vm.composerDraft.unconfirmedPromptRecoveries[0].reason, "thurmd did not answer in time")
        XCTAssertEqual(vm.composerDraft.unconfirmedPromptRecoveries[1].prompt, "Second timed-out launch prompt")
        XCTAssertEqual(vm.composerDraft.unconfirmedPromptRecoveries[1].reason, "the host did not answer in time")

        // Loading the first recovery entry removes only that entry, preserving the second.
        let firstID = vm.composerDraft.unconfirmedPromptRecoveries[0].id
        let secondID = vm.composerDraft.unconfirmedPromptRecoveries[1].id
        vm.composerDraft.loadUnconfirmedPromptRecovery(id: firstID)
        XCTAssertEqual(vm.composerDraft.draftText, "First timed-out launch prompt")
        XCTAssertEqual(vm.composerDraft.unconfirmedPromptRecoveries.map(\.id), [secondID])

        // Dismissing the second entry leaves loaded draft text untouched.
        vm.composerDraft.removeUnconfirmedPromptRecovery(id: secondID)
        XCTAssertTrue(vm.composerDraft.unconfirmedPromptRecoveries.isEmpty)
        XCTAssertEqual(vm.composerDraft.draftText, "First timed-out launch prompt")
    }
}
