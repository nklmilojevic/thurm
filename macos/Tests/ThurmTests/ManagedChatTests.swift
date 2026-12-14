import XCTest
import SwiftUI
@testable import Thurm

@MainActor
final class ManagedChatTests: XCTestCase {
    private func thread(_ id: String = "root", parent: String? = nil, status: String = "running", seq: UInt64 = 3) -> ManagedThread {
        ManagedThread(id: id, title: "Example", provider: "codex", status: status, cwd: "/tmp",
                      model: nil, parentId: parent, taskId: nil, seq: seq, pane: 7)
    }

    private func event(_ seq: UInt64, kind: String = "delta", turn: String = "one") -> ManagedEvent {
        ManagedEvent(seq: seq, sessionId: "s", turnId: turn, kind: kind, text: "🦀",
                     data: kind == "approval" ? .init(decisionId: "approval", choices: ["yes", "no"]) : nil)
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
        while chat.busy { await Task.yield() }
        XCTAssertTrue(chat.canRetry)
        XCTAssertEqual(payloads.count, 1)
        chat.retry()
        while chat.busy { await Task.yield() }
        XCTAssertEqual(payloads.count, 2)
        XCTAssertEqual(payloads.first, payloads.last)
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
            case "list": return #"{"threads":[],"providers":[],"persistent":false}"#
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
        let next = Task { await chat.poll() }
        for _ in 0..<100 where chat.history.cursor < 2 { try await Task.sleep(for: .milliseconds(5)) }
        next.cancel()
        await next.value
        XCTAssertEqual(chat.history.rows.first?.text, "hihi")
        XCTAssertEqual(cursors, [0, 1, 1])
        XCTAssertEqual(Set(subscriptions).count, 2)
        XCTAssertEqual(Set(subscriptions), Set(released))
    }

    func testTerminalHandoffReachesOriginalAndExcludesThinking() async {
        let snapshot = await CrossAgentHandoffCoordinator.history(pane: .local(7)) { before, _ in
            let items = before == nil
                ? (3...42).map { AgentItem(seq: UInt64($0), kind: .assistant(text: "recent")) }
                : [AgentItem(seq: 1, kind: .user(text: "original 🦀")), AgentItem(seq: 2, kind: .thinking(text: "hidden"))]
            return AgentStreamSnapshot(pane: 7, supported: true, sessionId: "s", items: items,
                                       hasMore: before == nil, totalItems: 42)
        }
        XCTAssertEqual(snapshot?.items.first?.kind, .user(text: "original 🦀"))
        XCTAssertEqual(snapshot?.items.count, 41)
        XCTAssertEqual(snapshot?.hasMore, false)
        let truncated = await CrossAgentHandoffCoordinator.history(pane: .local(7)) { _, _ in
            AgentStreamSnapshot(pane: 7, supported: true, items: [AgentItem(seq: 42, kind: .user(text: "late"))],
                                hasMore: false, totalItems: 42)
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
        while chat.busy { await Task.yield() }
        XCTAssertEqual(chat.thread?.id, "abc")
        XCTAssertEqual(requests.last?["pane"] as? Int, 77)
        XCTAssertEqual(requests.last?["options"] as? [String: Bool], ["plan": true])
        XCTAssertTrue(chat.draft.text.isEmpty)
        chat.control("respond", fields: ["turn_id": "turn", "decision_id": "decision", "answer": "yes"])
        while chat.busy { await Task.yield() }
        XCTAssertEqual(requests.last?["thread_id"] as? String, "abc")
        XCTAssertEqual(requests.last?["decision_id"] as? String, "decision")
        XCTAssertEqual(requests.last?["op"] as? String, "respond")
        XCTAssertNil(requests.last?["pane"])
    }

    func testNativePaneMountAndDraftAcrossTerminalToggle() {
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
                return #"{"preview_id":"p","content":"Only this task","cwd":"/tmp","omissions":["History"]}"#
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
        while chat.busy { await Task.yield() }
        let preview = try XCTUnwrap(chat.preview)
        XCTAssertEqual(preview.content, "Only this task")
        XCTAssertEqual(operations, ["preview"])
        chat.commit(preview)
        while chat.busy { await Task.yield() }
        XCTAssertEqual(chat.thread?.id, source.id)
        XCTAssertTrue(chat.canRetry)
        chat.retry()
        while chat.busy { await Task.yield() }
        XCTAssertEqual(operations, ["preview", "commit", "commit"])
        XCTAssertEqual(attempts.first, attempts.last)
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
}
