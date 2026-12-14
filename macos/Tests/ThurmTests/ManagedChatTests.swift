import XCTest
import SwiftUI
@testable import Thurm

@MainActor
final class ManagedChatTests: XCTestCase {
    private func assertReceiptLookups(_ attempts: [String]) throws {
        let original = try XCTUnwrap(JSON.decode(try XCTUnwrap(attempts.first)) as? [String: Any])
        XCTAssertNil(original["receipt_only"])
        XCTAssertNotNil(original["operation_id"])
        XCTAssertNotNil(original["issued_at_ms"])
        XCTAssertGreaterThan(attempts.count, 1)
        for payload in attempts.dropFirst() {
            var lookup = try XCTUnwrap(JSON.decode(payload) as? [String: Any])
            let flag = try XCTUnwrap(lookup.removeValue(forKey: "receipt_only") as? NSNumber)
            XCTAssertEqual(CFGetTypeID(flag), CFBooleanGetTypeID())
            XCTAssertTrue(flag.boolValue)
            XCTAssertEqual(lookup as NSDictionary, original as NSDictionary)
        }
    }

    private func waitForMutation(_ chat: ManagedChat) async throws {
        let deadline = ContinuousClock.now + .seconds(2)
        while chat.busy {
            guard ContinuousClock.now < deadline else { throw ManagedFailure("Mutation did not complete") }
            try await Task.sleep(for: .milliseconds(2))
        }
    }

    private func thread(_ id: String = "root", parent: String? = nil, status: String = "running", seq: UInt64 = 3) -> ManagedThread {
        ManagedThread(id: id, title: "Example", provider: "codex", status: status, cwd: "/tmp",
                      model: nil, parentId: parent, taskId: nil, turnId: "one", resumable: nil, seq: seq, pane: 7)
    }

    private func event(_ seq: UInt64, kind: String = "delta", turn: String = "one") -> ManagedEvent {
        ManagedEvent(seq: seq, sessionId: "s", turnId: turn, kind: kind, text: "🦀",
                     data: kind == "approval" ? .init(decisionId: "approval", choices: ["yes", "no"]) : nil)
    }

    func testPendingQuestionOutsideTrimmedHistoryAllowsChoiceOrText() throws {
        let page = try ManagedRequest.decode(#"""
        {"thread":{"id":"root","title":"Example","pane":7,"provider":"codex","status":"waiting","turn_id":"one","cwd":"/tmp","seq":9},
         "events":[{"seq":9,"session_id":"s","turn_id":"one","kind":"status","text":"waiting"}],
         "pending":{"seq":2,"session_id":"s","turn_id":"one","kind":"question","text":"Choose",
                    "data":{"decision_id":"d","choices":["a","b"],"free_text":true}},
         "more":false,"reset":true}
        """#, as: ManagedPage.self)
        var history = ManagedHistory()
        try history.apply(page)
        let question = try XCTUnwrap(history.pending(for: page.thread))
        XCTAssertEqual(question.data?.choices, ["a", "b"])
        XCTAssertTrue(question.allowsFreeText)
        XCTAssertFalse(event(1, kind: "approval").allowsFreeText)
        XCTAssertEqual(history.rows.map(\.seq), [9])
        try history.apply(.init(thread: page.thread, events: [], more: false, reset: false))
        XCTAssertNil(history.pending(for: page.thread))
    }

    func testHostRemovalRebindsLiveAndCachedModels() {
        let pane = PaneKey("removed-test", 7)
        defer { AgentStreamStore.shared.clearPane(pane) }
        let live = AgentChatPaneViewModel(pane: pane)
        let cached = AgentChatPaneViewModel(pane: pane)
        let previous = live.managed
        previous.draft.text = "old"
        AgentStreamStore.shared.discardManagedChats(for: pane.host)
        XCTAssertFalse(previous.visible)
        XCTAssertFalse(previous === live.managed)
        XCTAssertTrue(live.managed === cached.managed)
        XCTAssertTrue(live.managed.visible)
        XCTAssertEqual(live.managed.draft, ManagedDraft())
    }

    func testRecoverMultipleDeletedDraftsWithoutOverwritingLibrary() async throws {
        let chat = ManagedChat(pane: .local(7)) { _ in "{}" }
        let library = ManagedDraft(text: "new", image: "original")
        chat.draft = library
        for id in ["first", "second"] {
            chat.select(thread(id, status: "completed"))
            chat.draft = ManagedDraft(text: id, image: id)
            chat.control("delete")
            try await waitForMutation(chat)
        }
        XCTAssertEqual(chat.draft, library)
        XCTAssertEqual(chat.recoveredDrafts.count, 2)
        for entry in chat.recoveredDrafts {
            chat.recover(entry.id)
            XCTAssertEqual(chat.draft, entry.draft)
        }
        XCTAssertEqual(chat.draft.image, "second")
        XCTAssertEqual(chat.recoveredDrafts.map(\.draft), [library, ManagedDraft(text: "first", image: "first")])
    }

    func testFullRecoveryListPreservesOldestDraft() async throws {
        let chat = ManagedChat(pane: .local(7)) { _ in "{}" }
        chat.draft.text = "new"
        for index in 0..<32 {
            chat.select(thread(String(index), status: "completed"))
            chat.draft.text = String(index)
            chat.control("delete")
            try await waitForMutation(chat)
        }
        chat.select(thread())
        XCTAssertNil(chat.thread)
        XCTAssertNotNil(chat.failure)
        XCTAssertEqual(chat.recoveredDrafts.first?.draft.text, "0")
        chat.draft = ManagedDraft()
        chat.recover(try XCTUnwrap(chat.recoveredDrafts.first?.id))
        chat.select(thread())
        XCTAssertEqual(chat.thread?.id, "root")
    }

    func testOfflineReceiptLookupAndManualCheckKeepMutationGuard() async throws {
        var attempts: [String] = []
        let chat = ManagedChat(pane: .local(7)) { request in
            attempts.append(request.payload)
            if attempts.count == 1 { throw DeliveryUnknown() }
            throw ManagedFailure("offline")
        }
        chat.select(thread())
        chat.control("delete")
        try await waitForMutation(chat)
        chat.discardError()
        XCTAssertTrue(chat.canRetry)
        chat.retry()
        try await waitForMutation(chat)
        XCTAssertTrue(chat.canRetry)
        chat.control("delete")
        XCTAssertFalse(chat.busy)
        chat.retry()
        try await waitForMutation(chat)
        try assertReceiptLookups(attempts)
        chat.checkOutcomeManually()
        XCTAssertFalse(chat.canRetry)
        XCTAssertTrue(chat.needsOutcomeCheck)
        chat.control("delete")
        XCTAssertFalse(chat.busy)
        XCTAssertEqual(attempts.count, 3)
    }

    func testHistoryWireRequiresVersionedGeneration() throws {
        let snapshot: [String: Any] = ["pane": 7, "supported": true, "items": []]
        typealias Page = CrossAgentHandoffCoordinator.HistoryPage
        let versioned: [String: Any] = ["AgentHistory": ["generation": UInt64.max, "snapshot": snapshot]]
        let page = try XCTUnwrap(Page(json: versioned, versioned: true))
        XCTAssertEqual(page.generation, UInt64.max)
        XCTAssertEqual(page.snapshot.pane, 7)
        XCTAssertNil(Page(json: ["AgentHistory": ["snapshot": snapshot]], versioned: true))
        XCTAssertNil(Page(json: ["AgentStream": snapshot], versioned: true))
        let legacy = try XCTUnwrap(Page(json: ["AgentStream": snapshot], versioned: false))
        XCTAssertNil(legacy.generation)
    }

    func testHistoryRejectsResetGenerationAndUsesOneLegacySnapshot() async {
        for versioned in [false, true] {
            var calls = 0
            let snapshot = await CrossAgentHandoffCoordinator.history(pane: .local(7)) { before, _ in
                calls += 1
                let item = AgentItem(seq: before == nil ? 2 : 1, kind: .user(text: "message"))
                return .init(generation: versioned ? UInt64(calls) : nil,
                             snapshot: .init(pane: 7, supported: true, sessionId: "s", items: [item],
                                             hasMore: before == nil, totalItems: 2))
            }
            XCTAssertEqual(calls, versioned ? 2 : 1)
            XCTAssertEqual(snapshot?.items.map(\.seq), [2])
            XCTAssertEqual(snapshot?.hasMore, true)
        }
    }

    func testDuplicatesGapsResetsAndDecisionDismissal() throws {
        var history = ManagedHistory()
        let waiting = thread(status: "waiting")
        try history.apply(ManagedPage(thread: waiting, events: [event(1), event(2)], more: true, reset: false))
        try history.apply(ManagedPage(thread: waiting, events: [event(2), event(3, kind: "approval")], more: false, reset: false))
        XCTAssertEqual(history.rows.first?.text, "🦀🦀")
        XCTAssertEqual(history.rows.first?.end, 2)
        XCTAssertEqual(history.pending(for: waiting)?.data?.choices, ["yes", "no"])
        XCTAssertNil(history.pending(for: thread()))
        XCTAssertThrowsError(try history.apply(ManagedPage(thread: waiting, events: [event(5)], more: false, reset: false)))
        XCTAssertEqual(history.cursor, 0)
        try history.apply(ManagedPage(thread: thread(seq: 8), events: [event(7), event(8, turn: "two")], more: false, reset: true))
        XCTAssertTrue(history.trimmed)
        XCTAssertEqual(history.rows.count, 2)
        XCTAssertEqual(history.cursor, 8)
    }

    func testWireAndCapabilityFiltering() throws {
        let request = ManagedRequest("preview", ManagedTransfer(source: thread(), mode: "fork", seq: 2)
            .fields(provider: "codex", model: "", instruction: "go", isolation: "shared"))
        let json = try XCTUnwrap(request.envelope["ManagedChat"]?["payload"])
        let body = try XCTUnwrap(JSON.decode(json) as? [String: Any])
        XCTAssertNotNil(UUID(uuidString: body["operation_id"] as? String ?? ""))
        XCTAssertNotNil(body["issued_at_ms"])
        XCTAssertEqual(body["seq"] as? Int, 2)
        XCTAssertNil(body["model"])
        let draft = ManagedDraft(text: "go", plan: true, effort: "high", image: "img")
        let provider = ManagedProvider(id: "other", name: "Other", models: [], capabilities: ["future", "plan"], available: true)
        XCTAssertEqual(draft.options(for: provider).keys.sorted(), ["plan"])
        XCTAssertThrowsError(try ManagedRequest.unwrap(["error": "denied"])) { XCTAssertTrue($0 is ManagedFailure) }
        XCTAssertThrowsError(try ManagedRequest.unwrap(["error": "thurmd did not answer in time"])) {
            XCTAssertTrue($0 is DeliveryUnknown)
        }
        XCTAssertEqual(try ManagedRequest.unwrap(["ManagedChat": ["payload": "{}"]]), "{}")
    }

    func testDraftsAndQueueStayInTheirOwnConversation() {
        let chat = ManagedChat(pane: .local(7))
        chat.select(thread())
        chat.draft.text = "first"
        chat.send()
        chat.select(thread("other"))
        XCTAssertEqual(chat.thread?.id, "root")
        XCTAssertEqual(chat.queued?.text, "first")
        chat.restoreQueued()
        chat.select(thread("other"))
        XCTAssertTrue(chat.draft.text.isEmpty)
        chat.draft.text = "second"
        chat.select(thread())
        XCTAssertEqual(chat.draft.text, "first")
    }

    func testTreeSkipsRepeatedChildrenAndCycles() {
        let child = thread("child", parent: "root")
        let rows = ManagedTaskTree.descendants(root: "root", threads: [
            child, child, thread("root", parent: "child"), thread("grandchild", parent: "child"), thread("other")
        ])
        XCTAssertEqual(rows.map { $0.thread.id }, ["child", "grandchild"])
        XCTAssertEqual(rows.map(\.depth), [0, 1])
    }

    func testLostReplyNeedsExplicitRetryWithOriginalID() async throws {
        var payloads: [String] = []
        let chat = ManagedChat(pane: .local(7)) { request in
            payloads.append(request.payload)
            if payloads.count == 1 { throw DeliveryUnknown() }
            return "{}"
        }
        chat.select(thread())
        chat.control("interrupt")
        try await waitForMutation(chat)
        XCTAssertTrue(chat.canRetry)
        XCTAssertEqual(payloads.count, 1)
        chat.retry()
        try await waitForMutation(chat)
        XCTAssertEqual(payloads.count, 2)
        try assertReceiptLookups(payloads)
        XCTAssertFalse(chat.canRetry)
    }

    func testReconnectResumesAtAppliedCursorAndUnsubscribes() async throws {
        let threadJSON = #"{"id":"root","title":"Example","pane":7,"provider":"codex","status":"running","cwd":"/tmp","seq":2}"#
        var cursors: [Int] = []
        var subscriptions: [String] = []
        var released: [String] = []
        let chat = ManagedChat(pane: .local(7)) { request in
            let body = try XCTUnwrap(JSON.decode(request.payload) as? [String: Any])
            switch body["op"] as? String {
            case "list": return #"{"threads":[\#(threadJSON)],"providers":[],"persistent":false}"#
            case "tasks": return #"{"tasks":[]}"#
            case "page":
                subscriptions.append(try XCTUnwrap(body["subscription_id"] as? String))
                cursors.append(try XCTUnwrap(body["after"] as? Int))
                if cursors.count == 2 { throw DeliveryUnknown() }
                let event: [String: Any] = ["seq": cursors.count == 1 ? 1 : 2, "turn_id": "a",
                                            "session_id": "s", "kind": "delta", "text": "hi"]
                return JSON.encode(["thread": JSON.decode(threadJSON)!, "events": [event],
                                    "more": cursors.count == 1, "reset": false])
            case "unsubscribe":
                released.append(try XCTUnwrap(body["subscription_id"] as? String))
                return "{}"
            default: XCTFail("Unexpected request"); return "{}"
            }
        }
        chat.select(thread())
        let first = Task { await chat.poll() }
        for _ in 0..<100 where chat.offline == nil { try await Task.sleep(for: .milliseconds(5)) }
        first.cancel()
        await first.value
        XCTAssertEqual(chat.history.cursor, 1)
        let firstID = try XCTUnwrap(subscriptions.first)
        XCTAssertEqual(subscriptions, [firstID, firstID])
        XCTAssertEqual(released, [firstID])
        let next = Task { await chat.poll() }
        for _ in 0..<100 where chat.history.cursor < 2 { try await Task.sleep(for: .milliseconds(5)) }
        next.cancel()
        await next.value
        XCTAssertEqual(chat.history.rows.first?.text, "hihi")
        XCTAssertEqual(cursors, [0, 1, 1])
        let nextID = try XCTUnwrap(subscriptions.last)
        XCTAssertNotEqual(firstID, nextID)
        XCTAssertEqual(subscriptions, [firstID, firstID, nextID])
        XCTAssertEqual(released, [firstID, nextID])
        chat.select(thread())
        XCTAssertEqual(chat.history.cursor, 2)
    }

    func testTerminalHandoffReachesOriginalAndExcludesThinking() async {
        let snapshot = await CrossAgentHandoffCoordinator.history(pane: .local(7)) { before, _ in
            if let before { XCTAssertEqual(before, 3) }
            let items = before == nil
                ? (3...42).map { AgentItem(seq: UInt64($0), kind: .assistant(text: "recent")) }
                : [AgentItem(seq: 1, kind: .user(text: "original 🦀")), AgentItem(seq: 2, kind: .thinking(text: "hidden"))]
            return .init(generation: 9, snapshot: AgentStreamSnapshot(pane: 7, supported: true, sessionId: "s", items: items,
                                       hasMore: before == nil, totalItems: 42))
        }
        XCTAssertEqual(snapshot?.items.first?.kind, .user(text: "original 🦀"))
        XCTAssertEqual(snapshot?.items.count, 41)
        XCTAssertEqual(snapshot?.hasMore, false)
        let truncated = await CrossAgentHandoffCoordinator.history(pane: .local(7)) { _, _ in
            .init(generation: nil, snapshot: AgentStreamSnapshot(pane: 7, supported: true, items: [AgentItem(seq: 42, kind: .user(text: "late"))],
                                hasMore: false, totalItems: 42))
        }
        XCTAssertEqual(truncated?.hasMore, true)
    }

    func testStartAndRespondUseManagedWireWithOriginatingPane() async throws {
        var requests: [[String: Any]] = []
        let pane = PaneKey.local(77)
        let chat = ManagedChat(pane: pane) { request in
            let body = try XCTUnwrap(JSON.decode(request.payload) as? [String: Any])
            requests.append(body)
            switch body["op"] as? String {
            case "list":
                return #"{"threads":[],"providers":[{"id":"codex","name":"Codex","models":[],"capabilities":["plan","approval","future"],"available":true}],"persistent":true}"#
            case "start":
                XCTAssertEqual(body["text"] as? String, "test")
                return #"{"thread":{"id":"abc","title":"Test","pane":77,"provider":"codex","status":"running","cwd":"/tmp","seq":1}}"#
            case "respond": return "{}"
            default: XCTFail("Unexpected operation"); return "{}"
            }
        }
        let loader = Task { await chat.poll() }
        for _ in 0..<100 where chat.catalog == nil { try await Task.sleep(for: .milliseconds(5)) }
        loader.cancel()
        await loader.value
        chat.draft = ManagedDraft(text: "test", plan: true)
        chat.send()
        try await waitForMutation(chat)
        XCTAssertEqual(chat.thread?.id, "abc")
        XCTAssertEqual(requests.last?["pane"] as? Int, 77)
        XCTAssertEqual(requests.last?["options"] as? [String: Bool], ["plan": true])
        XCTAssertTrue(chat.draft.text.isEmpty)
        chat.control("respond", fields: ["turn_id": "turn", "decision_id": "decision", "answer": "yes"])
        try await waitForMutation(chat)
        XCTAssertEqual(requests.last?["thread_id"] as? String, "abc")
        XCTAssertEqual(requests.last?["turn_id"] as? String, "turn")
        XCTAssertEqual(requests.last?["answer"] as? String, "yes")
        XCTAssertEqual(requests.last?["decision_id"] as? String, "decision")
        XCTAssertEqual(requests.last?["op"] as? String, "respond")
        XCTAssertNil(requests.last?["pane"])
    }

    func testNativePaneMountAndDraftAcrossReopening() {
        let pane = PaneKey.local(802012)
        defer { AgentStreamStore.shared.clearPane(pane) }
        let model = AgentChatPaneViewModel(pane: pane)
        model.managed.select(thread())
        model.managed.draft.text = "Unsent"
        model.managed.visible = false
        let host = NSHostingView(rootView: ManagedChatView(chat: model.managed, viewModel: model, terminal: {}))
        host.frame = NSRect(x: 0, y: 0, width: 380, height: 500)
        host.layoutSubtreeIfNeeded()
        XCTAssertGreaterThan(host.fittingSize.height, 0)
        let reopened = AgentChatPaneViewModel(pane: pane)
        XCTAssertEqual(reopened.managed.draft.text, "Unsent")
        XCTAssertEqual(reopened.managed.thread?.id, "root")
    }

    func testPreviewIsSeparateFromCommitAndCommitRetryKeepsIdentity() async throws {
        var operations: [String] = []
        var attempts: [String] = []
        let chat = ManagedChat(pane: .local(7)) { request in
            let body = try XCTUnwrap(JSON.decode(request.payload) as? [String: Any])
            let op = try XCTUnwrap(body["op"] as? String)
            operations.append(op)
            if op == "preview" {
                XCTAssertEqual(body["mode"] as? String, "delegate")
                XCTAssertEqual(body["seq"] as? Int, 3)
                return #"{"preview_id":"p","content":"Only this task","cwd":"/tmp","omissions":["History"],"provider":"codex","model":"new","isolation":"shared"}"#
            }
            XCTAssertEqual(body["preview_id"] as? String, "p")
            attempts.append(request.payload)
            if attempts.count == 1 { throw DeliveryUnknown() }
            return #"{"thread":{"id":"child","title":"Task","pane":7,"provider":"codex","status":"running","cwd":"/tmp","seq":1,"parent_id":"root","task_id":"a"}}"#
        }
        let source = thread()
        chat.select(source)
        let transfer = ManagedTransfer(source: source, mode: "delegate", seq: source.seq)
        chat.prepare(transfer.fields(provider: "codex", model: "", instruction: "Only this task", isolation: "shared"))
        try await waitForMutation(chat)
        let preview = try XCTUnwrap(chat.preview)
        XCTAssertEqual(preview.content, "Only this task")
        XCTAssertEqual(preview.model, "new")
        XCTAssertEqual(preview.isolation, "shared")
        XCTAssertEqual(operations, ["preview"])
        chat.commit(preview)
        try await waitForMutation(chat)
        XCTAssertEqual(chat.thread?.id, source.id)
        XCTAssertTrue(chat.canRetry)
        chat.retry()
        try await waitForMutation(chat)
        XCTAssertEqual(operations, ["preview", "commit", "commit"])
        try assertReceiptLookups(attempts)
        XCTAssertEqual(chat.thread?.taskId, "a")
        XCTAssertNil(chat.preview)
    }

    func testHiddenViewRestoresQueuedDraftWithoutSending() {
        let chat = ManagedChat(pane: .local(7)) { _ in XCTFail("Unexpected send"); return "{}" }
        chat.select(thread())
        chat.draft.text = "Follow up"
        chat.send()
        chat.visible = false
        XCTAssertEqual(chat.draft.text, "Follow up")
        XCTAssertNil(chat.queued)
    }

    func testQueuedSubmitRequiresSameCompletedResumableTurn() async throws {
        for (turn, resumable, shouldSend) in [("one", true, true), ("two", true, false), ("one", false, false)] {
            let summary = #"{"id":"root","title":"Example","pane":7,"provider":"codex","status":"completed","cwd":"/tmp","seq":2,"turn_id":"\#(turn)","resumable":\#(resumable)}"#
            var submitted: [[String: Any]] = []
            let chat = ManagedChat(pane: .local(7)) { request in
                let body = try XCTUnwrap(JSON.decode(request.payload) as? [String: Any])
                switch body["op"] as? String {
                case "list":
                    return #"{"threads":[\#(summary)],"providers":[{"id":"codex","name":"Codex","models":[],"capabilities":["resume_session"],"available":true}],"persistent":true}"#
                case "tasks": return #"{"tasks":[]}"#
                case "page":
                    if body["after"] as? Int == 0 {
                        return #"{"thread":\#(summary),"events":[{"seq":1,"session_id":"s","turn_id":"one","kind":"delta","text":"ok"}],"more":true,"reset":false}"#
                    }
                    return #"{"thread":\#(summary),"events":[{"seq":2,"session_id":"s","turn_id":"\#(turn)","kind":"status","text":"completed"}],"more":false,"reset":false}"#
                case "submit": submitted.append(body)
                case "unsubscribe": break
                default: XCTFail("Unexpected request")
                }
                return "{}"
            }
            chat.select(thread())
            chat.draft.text = "Next"
            chat.send()
            let poll = Task { await chat.poll() }
            for _ in 0..<100 where chat.queued != nil || chat.busy { try await Task.sleep(for: .milliseconds(5)) }
            poll.cancel()
            await poll.value
            XCTAssertEqual(chat.needsHandoff, !resumable)
            XCTAssertEqual(submitted.count, shouldSend ? 1 : 0)
            XCTAssertEqual(chat.draft.text, shouldSend ? "" : "Next")
            if shouldSend {
                XCTAssertEqual(submitted.first?["after_turn_id"] as? String, "one")
                XCTAssertNil(submitted.first?["expected_turn_id"])
                chat.draft.text = "Manual"
                chat.send()
                try await waitForMutation(chat)
                XCTAssertEqual(submitted.last?["expected_turn_id"] as? String, "one")
                XCTAssertNil(submitted.last?["after_turn_id"])
            }
        }
    }

    func testDeletedThreadReturnsToLibraryWithQueuedDraft() async {
        let chat = ManagedChat(pane: .local(7)) { request in
            XCTAssertEqual((JSON.decode(request.payload) as? [String: Any])?["op"] as? String, "list")
            return #"{"threads":[],"providers":[],"persistent":false}"#
        }
        chat.select(thread())
        chat.draft.text = "Keep"
        chat.send()
        let poll = Task { await chat.poll() }
        for _ in 0..<100 where chat.thread != nil { try? await Task.sleep(for: .milliseconds(5)) }
        poll.cancel()
        await poll.value
        XCTAssertNil(chat.thread)
        XCTAssertNil(chat.offline)
        XCTAssertNotNil(chat.failure)
        XCTAssertNil(chat.queued)
        XCTAssertEqual(chat.draft.text, "Keep")
    }

    func testRejectionsAndMalformedMessagesDoNotOfferRetries() async throws {
        for response in [["error": "provider timed out"], ["error": "same operation ID"],
                         ["Error": "connection to thurmd lost"], ["unexpected": "reply"]] {
            let chat = ManagedChat(pane: .local(7)) { _ in try ManagedRequest.unwrap(response) }
            chat.select(thread())
            chat.control("interrupt")
            try await waitForMutation(chat)
            XCTAssertNotNil(chat.failure)
            XCTAssertFalse(chat.canRetry)
        }
        XCTAssertThrowsError(try ManagedRequest.decode("garbage", as: ManagedThread.self)) {
            XCTAssertTrue($0 is ManagedFailure)
        }
    }

    func testPendingApprovalDuringUnmatchedSearchAndAnswerLimits() async throws {
        let summary = #"{"id":"root","title":"Example","pane":7,"provider":"codex","status":"waiting","turn_id":"one","cwd":"/tmp","seq":1}"#
        let chat = ManagedChat(pane: .local(7)) { request in
            switch (JSON.decode(request.payload) as? [String: Any])?["op"] as? String {
            case "list": return #"{"threads":[\#(summary)],"providers":[{"id":"codex","name":"Codex","models":[],"capabilities":["approval"],"available":true}],"persistent":true}"#
            case "tasks": return #"{"tasks":[]}"#
            case "page": return #"{"thread":\#(summary),"events":[{"seq":1,"session_id":"s","turn_id":"one","kind":"approval","text":"Allow?","data":{"decision_id":"d","choices":["yes","no"]}}],"more":false,"reset":false}"#
            default: return "{}"
            }
        }
        chat.select(thread())
        let poll = Task { await chat.poll() }
        for _ in 0..<100 where chat.decision == nil { try await Task.sleep(for: .milliseconds(5)) }
        poll.cancel()
        await poll.value
        chat.visible = false
        let model = AgentChatPaneViewModel(pane: chat.pane)
        model.isFindVisible = true
        model.findQuery = "unrelated"
        let host = NSHostingView(rootView: ManagedChatView(chat: chat, viewModel: model, terminal: {}))
        host.frame = NSRect(x: 0, y: 0, width: 480, height: 600)
        host.layoutSubtreeIfNeeded()
        XCTAssertEqual(chat.decision?.data?.decisionId, "d")
        XCTAssertFalse(ManagedChat.validAnswer(" \n"))
        XCTAssertTrue(ManagedChat.validAnswer(String(repeating: "🦀", count: 1024)))
        XCTAssertFalse(ManagedChat.validAnswer(String(repeating: "🦀", count: 1025)))
    }

    func testControlsAndTaskResultUseObservedTarget() async throws {
        var requests: [[String: Any]] = []
        let chat = ManagedChat(pane: .local(7)) { request in
            let body = try XCTUnwrap(JSON.decode(request.payload) as? [String: Any])
            requests.append(body)
            switch body["op"] as? String {
            case "list": return #"{"threads":[],"providers":[{"id":"codex","name":"Codex","models":[],"capabilities":["steer"],"available":true}],"persistent":true}"#
            case "result": return #"{"thread_id":"child","status":"failed","text":"partial","truncated":true,"error":"lost connection"}"#
            default: return "{}"
            }
        }
        let loader = Task { await chat.poll() }
        for _ in 0..<100 where chat.catalog == nil { try await Task.sleep(for: .milliseconds(5)) }
        loader.cancel()
        await loader.value
        chat.select(thread())
        chat.draft.text = "Change"
        chat.send(steer: true, observedTurn: "old")
        chat.control("interrupt", fields: ["turn_id": "old"])
        chat.control("cancel", fields: ["task_id": "t"])
        XCTAssertFalse(chat.busy)
        chat.send(steer: true, observedTurn: "one")
        try await waitForMutation(chat)
        chat.control("interrupt")
        try await waitForMutation(chat)
        chat.control("cancel", fields: ["task_id": "t", "turn_id": "child-turn"])
        try await waitForMutation(chat)
        XCTAssertEqual(requests.compactMap { $0["turn_id"] as? String }, ["one", "one", "child-turn"])
        XCTAssertNil(requests.last?["thread_id"])
        let task = try ManagedRequest.decode(#"{"id":"child","title":"Task","pane":7,"provider":"codex","status":"failed","cwd":"/tmp","seq":1,"task_id":"t"}"#, as: ManagedThread.self)
        chat.showResult(task)
        try await waitForMutation(chat)
        XCTAssertEqual(chat.result, "Task · failed\nlost connection\nEarlier output unavailable.\npartial")
    }

    func testLostDecisionReplyReplaysReceiptAfterApprovalClears() async throws {
        let summary = #"{"id":"root","title":"Example","pane":7,"provider":"codex","status":"running","turn_id":"two","cwd":"/tmp","seq":0}"#
        var attempts: [String] = []
        let chat = ManagedChat(pane: .local(7)) { request in
            switch (JSON.decode(request.payload) as? [String: Any])?["op"] as? String {
            case "list": return #"{"threads":[\#(summary)],"providers":[],"persistent":true}"#
            case "tasks": return #"{"tasks":[]}"#
            case "page": return #"{"thread":\#(summary),"events":[],"more":false,"reset":false}"#
            case "respond":
                attempts.append(request.payload)
                if attempts.count == 1 { throw DeliveryUnknown() }
            default: break
            }
            return "{}"
        }
        chat.select(thread(status: "waiting"))
        chat.control("respond", fields: ["turn_id": "one", "decision_id": "d", "answer": "yes"])
        try await waitForMutation(chat)
        let poll = Task { await chat.poll() }
        for _ in 0..<100 where chat.thread?.turnId != "two" { try await Task.sleep(for: .milliseconds(5)) }
        poll.cancel()
        await poll.value
        XCTAssertEqual(chat.thread?.turnId, "two")
        XCTAssertTrue(chat.canRetry)
        chat.retry()
        try await waitForMutation(chat)
        XCTAssertEqual(attempts.count, 2)
        try assertReceiptLookups(attempts)
        XCTAssertFalse(chat.canRetry)
    }

    func testReceiptOnlyRetrySurvivesAnotherLostReplyAndBlocksParentSelection() async throws {
        var attempts: [String] = []
        let chat = ManagedChat(pane: .local(7)) { request in
            attempts.append(request.payload)
            if attempts.count == 1 { throw DeliveryUnknown() }
            if attempts.count == 2 { throw ManagedFailure("offline") }
            return "{}"
        }
        chat.select(thread("child", parent: "root"))
        chat.control("cancel", fields: ["task_id": "t", "turn_id": "one"])
        for _ in 0..<2 {
            try await waitForMutation(chat)
            chat.select(thread())
            XCTAssertEqual(chat.thread?.id, "child")
            XCTAssertTrue(chat.canRetry)
            chat.retry()
        }
        try await waitForMutation(chat)
        XCTAssertEqual(attempts.count, 3)
        try assertReceiptLookups(attempts)
        XCTAssertFalse(chat.canRetry)
    }

    func testMissingReceiptPreservesDraftUntilCheckedAndExplicitlyResent() async throws {
        var attempts: [String] = []
        let chat = ManagedChat(pane: .local(7)) { request in
            let body = try XCTUnwrap(JSON.decode(request.payload) as? [String: Any])
            if body["op"] as? String == "list" {
                XCTAssertNil(body["receipt_only"])
                return #"{"threads":[],"providers":[{"id":"codex","name":"Codex","models":[],"capabilities":["images"],"available":true}],"persistent":false}"#
            }
            attempts.append(request.payload)
            if attempts.count == 1 { throw DeliveryUnknown() }
            if attempts.count == 2 {
                return try ManagedRequest.unwrap(["error": "No receipt available. Check the provider and project before starting a new operation."])
            }
            return #"{"thread":{"id":"new","title":"Example","pane":7,"provider":"codex","status":"running","cwd":"/tmp","seq":1}}"#
        }
        let loader = Task { await chat.poll() }
        for _ in 0..<100 where chat.catalog == nil { try await Task.sleep(for: .milliseconds(5)) }
        loader.cancel()
        await loader.value
        let draft = ManagedDraft(text: "Keep this", image: "data:image/png;base64,YQ==", filename: "a.png")
        chat.draft = draft
        chat.send()
        try await waitForMutation(chat)
        chat.retry()
        try await waitForMutation(chat)
        try assertReceiptLookups(attempts)
        XCTAssertFalse(chat.canRetry)
        XCTAssertTrue(chat.needsOutcomeCheck)
        XCTAssertEqual(chat.draft, draft)
        chat.discardError()
        chat.send()
        XCTAssertFalse(chat.busy)
        chat.confirmOutcomeChecked()
        XCTAssertFalse(chat.busy)
        XCTAssertEqual(attempts.count, 2)
        chat.send()
        try await waitForMutation(chat)
        XCTAssertEqual(attempts.count, 3)
        let first = try XCTUnwrap(JSON.decode(try XCTUnwrap(attempts.first)) as? [String: Any])
        let last = try XCTUnwrap(JSON.decode(try XCTUnwrap(attempts.last)) as? [String: Any])
        XCTAssertNil(last["receipt_only"])
        XCTAssertNotEqual(first["operation_id"] as? String, last["operation_id"] as? String)
        XCTAssertEqual(chat.thread?.id, "new")
    }

    func testStopDisarmsBeforeRejectionAndDeletePreservesAttachment() async throws {
        let chat = ManagedChat(pane: .local(7)) { request in
            if (JSON.decode(request.payload) as? [String: Any])?["op"] as? String == "interrupt" {
                throw ManagedFailure("no running turn")
            }
            return "{}"
        }
        chat.select(thread())
        let draft = ManagedDraft(text: "unsent", image: "data", filename: "a.png")
        chat.draft = draft
        chat.send()
        chat.control("interrupt")
        XCTAssertNil(chat.queued)
        try await waitForMutation(chat)
        XCTAssertEqual(chat.draft, draft)
        chat.select(thread(status: "completed"))
        chat.control("delete")
        try await waitForMutation(chat)
        XCTAssertNil(chat.thread)
        XCTAssertEqual(chat.draft, draft)
    }

    func testImportLocksQueueAndDoesNotFollowSelection() {
        let chat = ManagedChat(pane: .local(7))
        chat.select(thread())
        chat.draft.text = "attach"
        let token = chat.beginImageImport()
        chat.send()
        XCTAssertNil(chat.queued)
        chat.select(thread("other"))
        chat.finishImageImport(token, data: "image", name: "a.png")
        XCTAssertNil(chat.draft.image)
        chat.select(thread())
        XCTAssertEqual(chat.draft.text, "attach")
    }

    func testRefreshPreservesHistoricalFork() {
        for mode in ManagedTransfer.modes {
            let transfer = ManagedTransfer(source: thread(), mode: mode, seq: 3)
            XCTAssertEqual(transfer.refreshed(from: thread(seq: 9)).seq, mode == "fork" ? 3 : 9)
            XCTAssertEqual(transfer.refreshed(from: thread("elsewhere", seq: 9)).seq, 3)
        }
    }

    func testDisconnectKeepsManagedStateUntilPaneCloses() {
        let store = AgentStreamStore.shared
        let pane = PaneKey("test-managed-host", 7)
        defer { store.clearPane(pane) }
        let model = AgentChatPaneViewModel(pane: pane)
        model.managed.draft.text = "Unsent"
        store.clearHost(pane.host)
        XCTAssertTrue(AgentChatPaneViewModel(pane: pane).managed === model.managed)
        store.clearPane(pane)
        XCTAssertTrue(AgentChatPaneViewModel(pane: pane).managed.draft.text.isEmpty)
    }

    func testManagedFindNavigatesSequenceIDs() {
        let pane = PaneKey.local(802013)
        defer { AgentStreamStore.shared.clearPane(pane) }
        let model = AgentChatPaneViewModel(pane: pane)
        model.setFindMatches(["1", "9"])
        model.stepFind(forward: true)
        XCTAssertEqual(model.scrollToItemRequest?.id, "9")
        model.stepFind(forward: false)
        XCTAssertEqual(model.scrollToItemRequest?.id, "1")
    }

    func testHistorySkipsUnrepresentableTimeout() async {
        var time = 0.0
        let history = await CrossAgentHandoffCoordinator.history(pane: .local(7), uptime: {
            defer { time = 2.9995 }
            return time
        }) { _, _ in
            XCTFail("A zero-millisecond timeout would wait indefinitely")
            return nil
        }
        XCTAssertNil(history)
    }

    func testStaleMentionCannotReplaceAnotherToken() {
        var draft = ManagedDraft(text: "See @old")
        draft.text = "See @new"
        draft.completeMention("old", path: "wrong")
        XCTAssertEqual(draft.text, "See @new")
        draft.completeMention("new", path: "new.swift")
        XCTAssertEqual(draft.text, "See @new.swift ")
    }
}
