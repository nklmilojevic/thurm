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
        let library = ManagedDraft(text: "new", images: [.init(name: "", data: "original")])
        chat.draft = library
        for id in ["first", "second"] {
            chat.select(thread(id, status: "completed"))
            chat.draft = ManagedDraft(text: id, images: [.init(name: "", data: id)])
            chat.control("delete")
            try await waitForMutation(chat)
        }
        XCTAssertEqual(chat.draft, library)
        XCTAssertEqual(chat.recoveredDrafts.count, 2)
        for entry in chat.recoveredDrafts {
            chat.recover(entry.id)
            XCTAssertEqual(chat.draft, entry.draft)
        }
        XCTAssertEqual(chat.draft.images.first?.data, "second")
        XCTAssertEqual(chat.recoveredDrafts.map(\.draft), [library, ManagedDraft(text: "first", images: [.init(name: "", data: "first")])])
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
        let draft = ManagedDraft(text: "go", plan: true, effort: "high", images: [.init(name: "", data: "img")])
        let provider = ManagedProvider(id: "other", name: "Other", models: [], capabilities: ["future", "plan"], available: true)
        XCTAssertEqual(draft.options(for: provider).keys.sorted(), ["plan"])
        XCTAssertThrowsError(try ManagedRequest.unwrap(["error": "denied"])) { XCTAssertTrue($0 is ManagedFailure) }
        XCTAssertThrowsError(try ManagedRequest.unwrap(["error": "thurmd did not answer in time"])) {
            XCTAssertTrue($0 is DeliveryUnknown)
        }
        XCTAssertEqual(try ManagedRequest.unwrap(["ManagedChat": ["payload": "{}"]]), "{}")
    }

    func testEntryRespectsSourceDraftNewChatAndAmbiguity() {
        var archived = thread("old")
        archived.archived = true
        var list = ManagedCatalog(threads: [thread(), archived], providers: [], persistent: true)
        XCTAssertNil(list.entryThread(pane: 7, allowSource: true))
        list.features = ["terminal"]
        XCTAssertNil(list.entryThread(pane: 8, allowSource: true))
        XCTAssertEqual(list.entryThread(pane: 7, allowSource: true)?.id, "root")
        let ambiguous = ManagedCatalog(threads: [thread(), thread("second")], providers: [],
                                       persistent: true, features: ["terminal"])
        XCTAssertNil(ambiguous.entryThread(pane: 7, allowSource: true))

        let chat = ManagedChat(pane: .local(7))
        XCTAssertFalse(chat.enterChat(hasAgent: true))
        XCTAssertFalse(chat.resolveEntry(list, hasAgent: true))
        XCTAssertTrue(chat.enterChat(hasAgent: false))
        XCTAssertTrue(chat.resolveEntry(list, hasAgent: false))
        XCTAssertEqual(chat.thread?.id, "root")
        XCTAssertTrue(chat.enterChat(hasAgent: true))
        chat.newChat()
        XCTAssertTrue(chat.enterChat(hasAgent: false))
        XCTAssertFalse(chat.resolveEntry(list, hasAgent: false))
        XCTAssertNil(chat.thread)
        XCTAssertTrue(chat.enterChat(hasAgent: true))

        let drafting = ManagedChat(pane: .local(7))
        drafting.draft.text = "New conversation"
        XCTAssertTrue(drafting.enterChat(hasAgent: true))
        XCTAssertFalse(drafting.resolveEntry(list, hasAgent: false))
        XCTAssertNil(drafting.thread)
        XCTAssertEqual(drafting.draft.text, "New conversation")
    }

    func testMappedEntryOverridesPreviousChoiceOnceAndKeepsDraftsSeparate() async {
        let chat = ManagedChat(pane: PaneKey("test", 99)) { _ in
            #"{"features":["terminal"],"terminal_panes":{"99":"root"},"providers":[],"persistent":true,"threads":[{"id":"root","title":"Test","pane":7,"provider":"codex","status":"running","cwd":"/tmp","seq":1}]}"#
        }
        chat.select(thread("previous"))
        chat.draft.text = "Previous"
        chat.chooseSource(managed: false)
        XCTAssertFalse(chat.enterChat(hasAgent: true))
        let opened = await chat.checkTerminalMapping()
        XCTAssertTrue(opened)
        XCTAssertEqual(chat.thread?.id, "root")
        XCTAssertTrue(chat.draft.text.isEmpty)
        chat.newChat()
        let reopened = await chat.checkTerminalMapping()
        XCTAssertFalse(reopened)
        XCTAssertNil(chat.thread)
        chat.select(thread("previous"))
        XCTAssertEqual(chat.draft.text, "Previous")
    }

    func testTerminalUsesOneReadOnSameHostAndRejectsLateReplies() async throws {
        var requests = 0
        var pending: CheckedContinuation<String, Error>?
        let chat = ManagedChat(pane: PaneKey("test", 7)) { request in
            let body = try XCTUnwrap(JSON.decode(request.payload) as? [String: String])
            if body["op"] == "list" {
                return #"{"features":["terminal"],"providers":[],"persistent":true,"threads":[]}"#
            }
            XCTAssertEqual(body, ["op": "terminal", "thread_id": "root"])
            requests += 1
            return try await withCheckedThrowingContinuation { pending = $0 }
        }
        var revealed: [PaneKey] = []
        chat.select(thread())
        await chat.openTerminal { revealed.append($0) }
        XCTAssertEqual(requests, 0)
        chat.newChat()
        let loader = Task { await chat.poll() }
        for _ in 0..<100 where chat.catalog == nil { try await Task.sleep(for: .milliseconds(5)) }
        loader.cancel()
        await loader.value
        for attempt in 1...3 {
            chat.select(thread())
            let opening = Task { await chat.openTerminal { revealed.append($0) } }
            for _ in 0..<100 where pending == nil { try await Task.sleep(for: .milliseconds(5)) }
            let reply = try XCTUnwrap(pending)
            pending = nil
            XCTAssertTrue(chat.openingTerminal)
            await chat.openTerminal { _ in XCTFail("Duplicate click") }
            XCTAssertEqual(requests, attempt)
            if attempt == 1 {
                chat.newChat()
                chat.select(thread())
            }
            if attempt == 2 { reply.resume(throwing: DeliveryUnknown()) }
            else { reply.resume(returning: #"{"pane":99}"#) }
            await opening.value
            XCTAssertFalse(chat.openingTerminal)
            XCTAssertFalse(chat.canRetry)
            if attempt < 3 { XCTAssertTrue(revealed.isEmpty) }
        }
        XCTAssertEqual(revealed, [PaneKey("test", 99)])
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

    func testNewChatRemembersOnlyExplicitAvailableProviderForHost() async throws {
        let suite = UUID().uuidString
        let defaults = try XCTUnwrap(UserDefaults(suiteName: suite))
        defer { defaults.removePersistentDomain(forName: suite) }
        func load(_ pane: PaneKey, agy: Bool = true) async throws -> ManagedChat {
            var available = agy
            let chat = ManagedChat(pane: pane, defaults: defaults) { _ in
                defer { available = true }
                return """
                {"threads":[],"providers":[
                    {"id":"codex","name":"Codex","models":[],"capabilities":[],"available":true},
                    {"id":"agy","name":"Antigravity","models":[],"capabilities":[],"available":\(available)}
                ],"persistent":true}
                """
            }
            let loader = Task { await chat.poll() }
            for _ in 0..<100 where chat.catalog == nil { try await Task.sleep(for: .milliseconds(5)) }
            loader.cancel()
            await loader.value
            XCTAssertNotNil(chat.catalog)
            return chat
        }
        let first = try await load(.local(1))
        XCTAssertEqual(first.providerId, "codex")
        first.chooseProvider("agy")
        let second = try await load(.local(2))
        XCTAssertEqual(second.providerId, "agy")
        let remote = try await load(PaneKey("other", 1))
        XCTAssertEqual(remote.providerId, "codex")
        let offline = try await load(.local(3), agy: false)
        XCTAssertEqual(offline.providerId, "codex")
        offline.chooseProvider("agy")
        XCTAssertEqual(offline.providerId, "codex")
        let reopened = Task { await offline.poll() }
        for _ in 0..<100 where offline.providerId != "agy" { try await Task.sleep(for: .milliseconds(5)) }
        reopened.cancel()
        await reopened.value
        XCTAssertEqual(offline.providerId, "agy")
        let restored = try await load(.local(4))
        XCTAssertEqual(restored.providerId, "agy")
        first.draft.text = "Unsent"
        first.select(thread())
        second.chooseProvider("codex")
        restored.restoreProvider()
        XCTAssertEqual(restored.providerId, "codex")
        first.newChat()
        first.restoreProvider()
        XCTAssertEqual(first.providerId, "agy")
        XCTAssertEqual(first.draft.text, "Unsent")
        first.draft.text = ""
        first.newChat()
        XCTAssertEqual(first.providerId, "codex")
    }

    private func loadAccessChat(_ pane: PaneKey, defaults: UserDefaults, features: @autoclosure @escaping () -> [String],
                                availability: String = #""available":true"#,
                                transport: @escaping ManagedChat.Transport) async throws -> ManagedChat {
        let chat = ManagedChat(pane: pane, defaults: defaults) { request in
            let body = try XCTUnwrap(JSON.decode(request.payload) as? [String: Any])
            if body["op"] as? String != "list" { return try await transport(request) }
            return """
            {"threads":[],"features":\(JSON.encode(features())),"providers":[
                {"id":"codex","name":"Codex","models":[],"capabilities":["resume_session","images"],\(availability)},
                {"id":"other","name":"Other","models":[],"capabilities":[],"available":true}
            ],"persistent":true}
            """
        }
        let loader = Task { await chat.poll() }
        for _ in 0..<100 where chat.catalog == nil { try await Task.sleep(for: .milliseconds(5)) }
        loader.cancel()
        await loader.value
        XCTAssertNotNil(chat.catalog)
        return chat
    }

    private func refreshAccess(_ chat: ManagedChat, features: [String]) async throws {
        let loader = Task { await chat.poll() }
        defer { loader.cancel() }
        for _ in 0..<100 where chat.catalog?.features != features { try await Task.sleep(for: .milliseconds(5)) }
        XCTAssertEqual(chat.catalog?.features, features)
    }

    func testFullOnlyProviderAllowsSelectionButBlocksStandardStart() async throws {
        let suite = UUID().uuidString
        let defaults = try XCTUnwrap(UserDefaults(suiteName: suite))
        defer { defaults.removePersistentDomain(forName: suite) }
        var starts: [ManagedRequest] = []
        let chat = try await loadAccessChat(.local(7), defaults: defaults, features: ["codex_access", "codex_full_access"],
                                            availability: #""available":false,"full_access_available":true"#) { request in
            starts.append(request)
            throw ManagedFailure("Rejected")
        }
        XCTAssertEqual(chat.providerId, "codex")
        chat.chooseProvider("other")
        chat.chooseProvider("codex")
        XCTAssertEqual(chat.providerId, "codex")
        chat.draft.text = "first"
        chat.chooseFullAccess(false)
        chat.send()
        try await waitForMutation(chat)
        XCTAssertTrue(starts.isEmpty)
        chat.chooseFullAccess(true)
        XCTAssertTrue(chat.canAttachImages)
        chat.send()
        try await waitForMutation(chat)
        XCTAssertEqual(starts.map(\.requestsFullAccess), [true])
    }

    func testCatalogOptInDoesNotElevateExistingDrafts() async throws {
        let suite = UUID().uuidString
        let defaults = try XCTUnwrap(UserDefaults(suiteName: suite))
        defer { defaults.removePersistentDomain(forName: suite) }
        for imageOnly in [false, true] {
            var features = ["codex_access"]
            var starts: [ManagedRequest] = []
            let chat = try await loadAccessChat(.local(7), defaults: defaults, features: features) { request in
                starts.append(request)
                throw ManagedFailure("Rejected")
            }
            if imageOnly { chat.draft.images = [.init(name: "test", data: "image")] }
            else { chat.draft.text = "draft" }
            features.append("codex_full_access")
            try await refreshAccess(chat, features: features)
            chat.draft.text += " message"
            XCTAssertFalse(chat.codexFullAccess)
            chat.send()
            try await waitForMutation(chat)
            chat.chooseFullAccess(true)
            chat.send()
            try await waitForMutation(chat)
            XCTAssertEqual(starts.map(\.requestsFullAccess), [false, true])
        }
    }

    func testCodexAccessRequiresBothFeaturesAndRemembersStandardPerHost() async throws {
        let suite = UUID().uuidString
        let defaults = try XCTUnwrap(UserDefaults(suiteName: suite))
        defer { defaults.removePersistentDomain(forName: suite) }
        let allowed = ["codex_access", "codex_full_access"]
        var starts: [[String: Any]] = []
        let record: ManagedChat.Transport = { request in
            starts.append(try XCTUnwrap(JSON.decode(request.payload) as? [String: Any]))
            throw ManagedFailure("Rejected")
        }
        for features in [[], ["codex_access"], ["codex_full_access"], allowed] {
            let chat = try await loadAccessChat(.local(1), defaults: defaults, features: features, transport: record)
            XCTAssertEqual(chat.showsAccessPicker, features.contains("codex_access"))
            XCTAssertEqual(chat.codexFullAccess, features == allowed)
            chat.draft.text = "draft"
            chat.chooseFullAccess(false)
            chat.send()
            try await waitForMutation(chat)
            XCTAssertEqual(starts.last?["op"] as? String, "start")
            XCTAssertNil(starts.last?["codex_full_access"])
            XCTAssertEqual(chat.draft.text, "draft")
        }
        let restored = try await loadAccessChat(.local(2), defaults: defaults, features: allowed, transport: record)
        XCTAssertFalse(restored.codexFullAccess)
        let remote = try await loadAccessChat(PaneKey("remote", 1), defaults: defaults, features: allowed, transport: record)
        XCTAssertTrue(remote.codexFullAccess)
        remote.chooseProvider("other")
        XCTAssertFalse(remote.showsAccessPicker)
        remote.draft.text = "hello"
        remote.send()
        try await waitForMutation(remote)
        XCTAssertEqual(starts.last?["provider"] as? String, "other")
        XCTAssertNil(starts.last?["codex_full_access"])
    }

    func testFullAccessStartPreservesReceiptAndUsesImmutableThreadPermission() async throws {
        let suite = UUID().uuidString
        let defaults = try XCTUnwrap(UserDefaults(suiteName: suite))
        defer { defaults.removePersistentDomain(forName: suite) }
        var attempts: [String] = []
        var features = ["codex_access", "codex_full_access"]
        let chat = try await loadAccessChat(.local(7), defaults: defaults, features: features) { request in
            attempts.append(request.payload)
            if attempts.count == 1 { return try ManagedRequest.unwrap(nil) }
            if !request.isReceiptLookup { return "{}" }
            return #"{"thread":{"id":"root","title":"Test","provider":"codex","status":"completed","cwd":"/tmp","seq":1,"pane":7,"turn_id":"one","codex_full_access":true}}"#
        }
        chat.draft.text = "first"
        chat.send()
        try await waitForMutation(chat)
        chat.chooseFullAccess(false)
        XCTAssertTrue(chat.codexFullAccess)
        features = ["codex_access"]
        try await refreshAccess(chat, features: features)
        XCTAssertFalse(chat.allowsFullAccess)
        chat.retry()
        try await waitForMutation(chat)
        try assertReceiptLookups(attempts)
        let start = try XCTUnwrap(JSON.decode(attempts[0]) as? [String: Any])
        XCTAssertEqual(start["codex_full_access"] as? Bool, true)
        XCTAssertNil((start["options"] as? [String: Any])?["codex_full_access"])
        let full = try XCTUnwrap(chat.thread)
        XCTAssertFalse(chat.showsAccessPicker)
        chat.chooseFullAccess(false)
        XCTAssertTrue(chat.codexFullAccess)
        chat.draft.text = "next"
        chat.send()
        try await waitForMutation(chat)
        let submit = try XCTUnwrap(JSON.decode(try XCTUnwrap(attempts.last)) as? [String: Any])
        XCTAssertEqual(submit["op"] as? String, "submit")
        XCTAssertNil(submit["codex_full_access"])
        chat.select(thread("legacy"))
        XCTAssertFalse(chat.codexFullAccess)
        chat.newChat()
        chat.chooseFullAccess(false)
        chat.select(full)
        XCTAssertTrue(chat.codexFullAccess)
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
        let draft = ManagedDraft(text: "Keep this", images: [.init(name: "a.png", data: "data:image/png;base64,YQ==")])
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
        let draft = ManagedDraft(text: "unsent", images: [.init(name: "a.png", data: "data")])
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
        chat.finishImageImport(token, images: [.init(name: "a.png", data: "image")])
        XCTAssertNil(chat.draft.images.first?.data)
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

extension ManagedChatTests {
    private func parityChat(
        provider: String = "codex",
        queue: @escaping () -> String = { #"[{"id":"a","text":"first"}]"# },
        _ handle: @escaping (ManagedRequest, [String: Any]) throws -> String
    ) async throws -> ManagedChat {
        let chat = ManagedChat(pane: .local(7)) { request in
            let body = try XCTUnwrap(JSON.decode(request.payload) as? [String: Any])
            let root = #"{"id":"root","title":"Example","pane":7,"provider":"\#(provider)","model":"m","status":"running","turn_id":"one","cwd":"/tmp","seq":0,"pin":true,"archived":false,"queue_count":1}"#
            switch body["op"] as? String {
            case "list":
                return #"{"threads":[\#(root)],"providers":[{"id":"\#(provider)","name":"Provider","models":[],"capabilities":["plan","images","handoff","effort","resume_session"],"available":true},{"id":"other","name":"Other","models":[],"capabilities":[],"available":true}],"persistent":true,"features":["queue","catalog","changes","library"]}"#
            case "tasks": return #"{"tasks":[]}"#
            case "page":
                return #"{"thread":\#(root),"queue_revision":5,"queue_paused":true,"queue":\#(queue()),"events":[],"more":false,"reset":false}"#
            case "unsubscribe": return "{}"
            default: return try handle(request, body)
            }
        }
        chat.select(thread(seq: 0))
        let loader = Task { await chat.poll() }
        for _ in 0..<100 where chat.serverQueue == nil { try await Task.sleep(for: .milliseconds(5)) }
        loader.cancel()
        await loader.value
        XCTAssertNotNil(chat.serverQueue)
        return chat
    }

    func testQueueEditSurvivesHostRemovingEntry() async throws {
        for remaining in ["[]", #"[{"id":"b","text":"second"}]"#] {
            var entries = #"[{"id":"a","text":"first"}]"#
            let chat = try await parityChat(queue: { entries }) { _, _ in
                XCTFail("Stale edits must not be sent")
                return "{}"
            }
            let snapshot = try XCTUnwrap(chat.serverQueue)
            chat.queueEdit = .init(snapshot: snapshot, id: "a", text: "unsaved")
            entries = remaining
            let loader = Task { await chat.poll() }
            for _ in 0..<100 where chat.serverQueue == snapshot { try await Task.sleep(for: .milliseconds(5)) }
            loader.cancel()
            await loader.value
            let updated = try XCTUnwrap(chat.serverQueue)
            XCTAssertEqual(updated.entries.count, remaining == "[]" ? 0 : 1)
            XCTAssertNotEqual(updated, snapshot)
            chat.updateQueue(snapshot, .edit("a", "unsaved"))
            XCTAssertFalse(chat.busy)
            XCTAssertEqual(chat.queueEdit?.text, "unsaved")
        }
    }

    func testQueueEditClearsOnlyAfterConfirmedSave() async throws {
        var attempts = 0
        let chat = try await parityChat { _, body in
            XCTAssertEqual(body["action"] as? String, "edit")
            attempts += 1
            if attempts == 1 { throw DeliveryUnknown() }
            return #"{"thread":{"id":"root","title":"Example","pane":7,"provider":"codex","status":"running","cwd":"/tmp","seq":0}}"#
        }
        let snapshot = try XCTUnwrap(chat.serverQueue)
        chat.queueEdit = .init(snapshot: snapshot, id: "a", text: "replacement")
        chat.updateQueue(snapshot, .edit("a", "replacement"))
        try await waitForMutation(chat)
        XCTAssertEqual(chat.queueEdit?.text, "replacement")
        chat.retry()
        try await waitForMutation(chat)
        XCTAssertNil(chat.queueEdit)
    }

    func testClaudeEffortFallbackRespectsDiscoveredModel() async throws {
        var models = "[]"
        let chat = try await parityChat(provider: "claude") { _, _ in
            return #"{"models":\#(models),"permission":"Read only","skills":[],"commands":[]}"#
        }
        chat.draft.effort = "high"
        await chat.refreshDiscovery(chat.currentScope)
        XCTAssertEqual(chat.efforts, ["low", "medium", "high"])
        XCTAssertEqual(chat.draft.effort, "high")
        models = #"[{"id":"m","efforts":[]}]"#
        await chat.refreshDiscovery(chat.currentScope)
        XCTAssertTrue(chat.efforts.isEmpty)
        XCTAssertTrue(chat.draft.effort.isEmpty)
    }

    func testHostQueueUsesRevisionAndReceiptWithoutLocalDispatch() async throws {
        var attempts: [String] = []
        let chat = try await parityChat { request, body in
            attempts.append(request.payload)
            XCTAssertEqual(body["op"] as? String, "queue")
            XCTAssertEqual(body["action"] as? String, "add")
            XCTAssertEqual(body["queue_revision"] as? Int, 5)
            XCTAssertEqual(body["expected_turn_id"] as? String, "one")
            XCTAssertNil(body["options"])
            if attempts.count == 1 { throw DeliveryUnknown() }
            if attempts.count == 2 { throw ManagedFailure("managed chat busy or unavailable") }
            return #"{"thread":{"id":"root","title":"Example","pane":7,"provider":"codex","status":"running","cwd":"/tmp","seq":0}}"#
        }
        let snapshot = try XCTUnwrap(chat.serverQueue)
        XCTAssertTrue(snapshot.paused)
        XCTAssertEqual(snapshot.entries.first?.text, "first")
        chat.draft = ManagedDraft(text: "second", plan: true)
        chat.send()
        XCTAssertTrue(attempts.isEmpty)
        chat.draft.plan = false
        chat.send()
        try await waitForMutation(chat)
        XCTAssertNil(chat.queued)
        XCTAssertEqual(chat.draft.text, "second")
        chat.retry()
        try await waitForMutation(chat)
        XCTAssertTrue(chat.canRetry)
        chat.send()
        XCTAssertFalse(chat.busy)
        XCTAssertEqual(chat.draft.text, "second")
        chat.retry()
        try await waitForMutation(chat)
        try assertReceiptLookups(attempts)
        XCTAssertTrue(chat.draft.text.isEmpty)
        chat.updateQueue(snapshot, .remove("a"))
        XCTAssertFalse(chat.busy)
        chat.select(nil)
        XCTAssertNil(chat.thread)
        for action in [ManagedQueue.Action.edit("a", "replacement"), .remove("a"), .pause, .resume] {
            let body = try XCTUnwrap(JSON.decode(snapshot.request(action).payload) as? [String: Any])
            XCTAssertEqual(body["queue_revision"] as? Int, 5)
            XCTAssertEqual(body["thread_id"] as? String, "root")
            XCTAssertNotNil(body["operation_id"])
            if case .resume = action { XCTAssertEqual(body["expected_turn_id"] as? String, "one") }
            if case .edit = action { XCTAssertEqual(body["text"] as? String, "replacement") }
        }
    }

    func testScopedCatalogAndSupportedEfforts() async throws {
        var lookups = 0
        let chat = try await parityChat { request, body in
            XCTAssertFalse(request.isMutation)
            XCTAssertEqual(body["op"] as? String, "catalog")
            lookups += 1
            if lookups == 1 {
                XCTAssertEqual(body["thread_id"] as? String, "root")
                XCTAssertNil(body["pane"])
            } else {
                XCTAssertNil(body["thread_id"])
                XCTAssertEqual(body["pane"] as? Int, 7)
            }
            return #"{"models":[{"id":"m","efforts":["max"]},{"id":"other","efforts":[]}],"permission":"Read only","skills":[{"name":"build","description":"Compile"}],"commands":[]}"#
        }
        await chat.refreshDiscovery(chat.currentScope)
        XCTAssertEqual(chat.efforts, ["max"])
        XCTAssertEqual(chat.metadata?.permission, "Read only")
        XCTAssertEqual(chat.metadata?.suggestions("use $bu").first?.name, "$build")
        XCTAssertEqual(chat.metadata?.suggestions("/").count, 0)
        chat.select(nil)
        XCTAssertNil(chat.metadata)
        await chat.refreshDiscovery(chat.currentScope)
        chat.model = "m"
        chat.draft.effort = "max"
        chat.model = "other"
        XCTAssertTrue(chat.efforts.isEmpty)
        XCTAssertTrue(chat.draft.effort.isEmpty)
        chat.providerId = "other"
        XCTAssertNil(chat.metadata)
        XCTAssertTrue(chat.model.isEmpty)
        XCTAssertEqual(lookups, 2)
    }

    func testMacShortcutsRequireSelectionAndNeverSend() async throws {
        let chat = try await parityChat { _, _ in XCTFail("Unexpected transport"); return "{}" }
        chat.draft.text = "/unknown"
        XCTAssertTrue(chat.shortcuts.isEmpty)
        XCTAssertNil(chat.activate(.review))
        XCTAssertEqual(chat.draft.text, "/unknown")
        chat.draft.text = "/pl"
        XCTAssertEqual(chat.shortcuts, [.plan])
        XCTAssertNil(chat.activate(.plan))
        XCTAssertTrue(chat.draft.plan)
        XCTAssertTrue(chat.draft.text.isEmpty)
        for action in [ManagedShortcut.review, .delegate, .fork] {
            chat.draft.text = "/" + action.rawValue
            let transfer = try XCTUnwrap(chat.activate(action))
            XCTAssertEqual(transfer.mode, action.rawValue)
            XCTAssertEqual(transfer.source.id, "root")
            XCTAssertNil(chat.preview)
            XCTAssertFalse(chat.busy)
        }
        chat.select(nil)
        chat.providerId = "other"
        chat.draft.text = "/"
        XCTAssertEqual(chat.shortcuts, [.model])
        XCTAssertNil(chat.activate(.model))
        XCTAssertTrue(chat.draft.text.isEmpty)
    }

    func testImagesRetainOrderAndRejectUnsupportedOrOversizedMessages() async throws {
        let chat = try await parityChat { _, body in
            let options = try XCTUnwrap(body["options"] as? [String: Any])
            XCTAssertEqual(options["images"] as? [String], ["2", "3", "4"])
            return #"{"thread":{"id":"new","title":"Example","pane":7,"provider":"codex","status":"running","cwd":"/tmp","seq":0}}"#
        }
        chat.select(nil)
        chat.draft.text = "look"
        chat.finishTextImport(chat.beginImageImport(), text: "file contents")
        XCTAssertEqual(chat.draft.text, "look\nfile contents")
        for index in 1...5 {
            chat.finishImageImport(chat.beginImageImport(), images: [.init(name: "\(index).png", data: String(index))])
        }
        XCTAssertEqual(chat.draft.images.count, 4)
        chat.draft.images.removeFirst()
        chat.select(thread())
        chat.select(nil)
        XCTAssertEqual(chat.draft.images.map(\.name), ["2.png", "3.png", "4.png"])
        chat.providerId = "other"
        chat.send()
        XCTAssertFalse(chat.busy)
        chat.providerId = "codex"
        chat.finishImageImport(chat.beginImageImport(), images: [.init(name: "big.png", data: String(repeating: "x", count: 4 * 1024 * 1024))])
        XCTAssertEqual(chat.draft.images.count, 3)
        chat.send()
        try await waitForMutation(chat)
        XCTAssertEqual(chat.thread?.id, "new")
    }

    func testExplicitSelectionAndTrackedReviewWire() async throws {
        let chat = try await parityChat { request, body in
            XCTAssertFalse(request.isMutation)
            XCTAssertEqual(body["op"] as? String, "changes")
            XCTAssertEqual(body["thread_id"] as? String, "root")
            return #"{"revision":"r","files":[{"path":"a","patch":"one"},{"path":"b","patch":"two"}],"truncated":true}"#
        }
        var selection = ManagedSelection()
        XCTAssertTrue(selection.fields(mode: "review").isEmpty)
        selection.explicit = true
        selection.replace(try await chat.changes(for: "root"))
        selection.files.insert(1)
        let transfer = ManagedTransfer(source: thread(), mode: "review", seq: 3)
        let fields = transfer.fields(provider: "codex", model: "", instruction: "review", isolation: "worktree", selection: selection)
        XCTAssertEqual(fields["selected_seqs"] as? [UInt64], [])
        XCTAssertEqual(fields["change_paths"] as? [String], ["b"])
        XCTAssertEqual(fields["change_revision"] as? String, "r")
        selection.messages.insert(2)
        XCTAssertTrue(selection.fields(mode: "delegate").isEmpty)
        selection.replace(nil)
        XCTAssertEqual(selection.fields(mode: "fork")["selected_seqs"] as? [UInt64], [2])
        XCTAssertNil(selection.fields(mode: "fork")["change_paths"])
    }

    func testLibraryMutationsAreExplicitAndReceipted() async throws {
        var keys = ["pin", "archived", "unread"]
        let chat = try await parityChat { request, body in
            XCTAssertTrue(request.isMutation)
            XCTAssertEqual(body["op"] as? String, "organize")
            XCTAssertEqual(body[keys.removeFirst()] as? Bool, false)
            return #"{"thread":{"id":"root","title":"Example","pane":7,"provider":"codex","status":"completed","cwd":"/tmp","seq":0,"unread":false,"pin":false,"archived":false}}"#
        }
        XCTAssertEqual(chat.thread?.pin, true)
        for key in [ManagedChat.Organization.pin, .archived, .unread] {
            chat.organize(try XCTUnwrap(chat.thread), key, false)
            try await waitForMutation(chat)
        }
        XCTAssertTrue(keys.isEmpty)
        XCTAssertEqual(chat.thread?.unread, false)
    }

    func testPatchHunkCannotRenameFile() {
        var patch = event(1, kind: "diff")
        let first = "diff --git a/a b/a\n--- a/a\n+++ b/a\n@@ -1 +1 @@\n--- a/b\n+++ b/b"
        let second = "diff --git a/b b/b\n--- a/b\n+++ b/b\n@@ -0,0 +1 @@\n+new"
        patch.text = first + "\n" + second
        XCTAssertEqual(ManagedActivity([patch]).files, [Data("a".utf8): first, Data("b".utf8): second])
    }

    func testPatchesWithoutTextHeadersRemainDistinct() {
        var patch = event(1, kind: "diff")
        let sections = ["diff --git a/c b/c\nold mode 100644\nnew mode 100755",
                        "diff --git a/d b/d\nold mode 100755\nnew mode 100644",
                        "diff --git a/e b/f\nsimilarity index 100%\nrename from e\nrename to f",
                        "diff --git a/one b/file b/one b/file\nnew file mode 100644",
                        "diff --git a/a\tone b/a\tone\n+++ b/a\tone\n@@\n+one",
                        "diff --git a/a\ttwo b/a\ttwo\n+++ b/a\ttwo\n@@\n+two",
                        "diff --git unknown1", "diff --git unknown2"]
        patch.text = sections.joined(separator: "\n")
        let files = ManagedActivity([patch]).files
        XCTAssertEqual(Set(files.values), Set(sections))
        for (index, name) in ["c", "d", "f", "one b/file", "a\tone", "a\ttwo"].enumerated() {
            XCTAssertEqual(files[Data(name.utf8)], sections[index])
        }
    }

    func testActivityLatestPatchesPlanAndUsage() throws {
        var events = (1...10).map { event(UInt64($0), kind: "tool") }
        events[2].text = "command failed"
        var changes = event(11, kind: "diff")
        changes.text = #"[{"path":"/tmp/a","diff":"old"},{"path":"b","diff":"other"}]"#
        var patch = event(12, kind: "diff")
        patch.text = "diff --git a/a b/a\n--- a/a\n+++ b/a\n+new"
        events += [changes, patch, event(13, kind: "plan"), event(14, kind: "plan")]
        let rows = ManagedRow.timeline(events, searching: false)
        XCTAssertEqual(rows.map(\.id), [1, 14])
        let work = ManagedActivity(rows[0].activity)
        XCTAssertTrue(work.failed)
        XCTAssertEqual(work.tools.count, 10)
        XCTAssertEqual(work.files, [Data("a".utf8): patch.text, Data("b".utf8): "other"])
        changes.text = #"[{"path":"é","diff":"first"},{"path":"e\u0301","diff":"second"}]"#
        let files = ManagedActivity([changes]).files
        XCTAssertEqual(files[Data("é".utf8)], "first")
        XCTAssertEqual(files[Data("e\u{301}".utf8)], "second")
        XCTAssertEqual(ManagedRow.timeline(events, searching: true).count, events.count)
        XCTAssertEqual(ManagedActivity.plan(#"[{"step":"Build","status":"inProgress"}]"#)?.first?.step, "Build")
        XCTAssertEqual(ManagedActivity.usage(#"{"totalTokens":34,"inputTokens":12}"#), "Tokens · Total 34 · Input 12")
        XCTAssertEqual(ManagedActivity.usage("unknown"), "unknown")
    }

    func testSelectionKeepsStreamItemBoundaries() throws {
        var history = ManagedHistory()
        let events = try ManagedRequest.decode(#"""
        [{"seq":1,"session_id":"s","turn_id":"t","kind":"delta","text":"a","data":{"item_id":"a"}},
         {"seq":2,"session_id":"s","turn_id":"t","kind":"delta","text":"b","data":{"item_id":"a"}},
         {"seq":3,"session_id":"s","turn_id":"t","kind":"delta","text":"c","data":{"item_id":"b"}}]
        """#, as: [ManagedEvent].self)
        try history.apply(ManagedPage(thread: thread(), events: Array(events.prefix(2)), more: true, reset: false))
        try history.apply(ManagedPage(thread: thread(), events: Array(events.suffix(1)), more: false, reset: false))
        XCTAssertEqual(history.rows.map(\.text), ["ab", "c"])
        XCTAssertEqual(history.rows.map(\.seq), [1, 3])
    }
}

extension ManagedChatTests {
    func testNarrowHostedQueueAndMacShortcutsPreserveDraft() async throws {
        let chat = try await parityChat { _, _ in XCTFail("Unexpected request"); return "{}" }
        chat.visible = false
        chat.draft.text = "/"
        let model = AgentChatPaneViewModel(pane: chat.pane)
        let host = NSHostingView(rootView: ManagedChatView(chat: chat, viewModel: model, terminal: {}))
        host.frame = NSRect(x: 0, y: 0, width: 380, height: 540)
        host.layoutSubtreeIfNeeded()
        XCTAssertEqual(host.frame.width, 380)
        XCTAssertGreaterThan(host.fittingSize.height, 0)
        XCTAssertEqual(chat.serverQueue?.entries.count, 1)
        XCTAssertEqual(chat.draft.text, "/")
        XCTAssertEqual(chat.shortcuts, [.plan, .review, .fork, .delegate])
    }
}

extension ManagedChatTests {
    func testDeletedInactiveThreadRecoversImagesWhileAnotherThreadIsOpen() async throws {
        let chat = ManagedChat(pane: .local(7)) { request in
            switch (JSON.decode(request.payload) as? [String: Any])?["op"] as? String {
            case "list": return #"{"threads":[{"id":"b","title":"B","pane":7,"provider":"codex","status":"completed","cwd":"/tmp","seq":0}],"providers":[],"persistent":true}"#
            case "tasks": return #"{"tasks":[]}"#
            case "page": return #"{"thread":{"id":"b","title":"B","pane":7,"provider":"codex","status":"completed","cwd":"/tmp","seq":0},"events":[],"more":false,"reset":false}"#
            default: return "{}"
            }
        }
        chat.select(thread("a"))
        let saved = ManagedDraft(text: "keep", images: [.init(name: "a.png", data: "data")])
        chat.draft = saved
        chat.select(thread("b"))
        chat.draft.text = "other"
        let loader = Task { await chat.poll() }
        for _ in 0..<100 where chat.catalog == nil { try await Task.sleep(for: .milliseconds(5)) }
        loader.cancel()
        await loader.value
        XCTAssertEqual(chat.thread?.id, "b")
        XCTAssertEqual(chat.draft.text, "other")
        XCTAssertEqual(chat.recoveredDrafts.map(\.draft), [saved])
        chat.select(nil)
        chat.recover(try XCTUnwrap(chat.recoveredDrafts.first?.id))
        XCTAssertEqual(chat.draft, saved)
    }

    func testContinueClearsOnlyConfirmedMatchingDraftAndBlocksUnsupportedPlan() async throws {
        for edited in [false, true] {
            var commits = 0
            let chat = try await parityChat { request, body in
                XCTAssertEqual(body["op"] as? String, "commit")
                commits += 1
                if commits == 1 { throw DeliveryUnknown() }
                XCTAssertTrue(request.isReceiptLookup)
                return #"{"thread":{"id":"root","title":"Example","pane":7,"provider":"other","status":"completed","turn_id":"two","cwd":"/tmp","seq":1}}"#
            }
            let source = ManagedDraft(text: "continue", plan: true)
            chat.draft = source
            let preview = try ManagedRequest.decode(#"{"preview_id":"p","content":"continue","cwd":"/tmp","omissions":[]}"#, as: ManagedPreview.self)
            chat.commit(preview, continuing: source)
            try await waitForMutation(chat)
            XCTAssertEqual(chat.draft, source)
            if edited { chat.draft.text = "another instruction" }
            chat.retry()
            try await waitForMutation(chat)
            XCTAssertEqual(chat.thread?.provider, "other")
            if edited {
                XCTAssertEqual(chat.draft.text, "another instruction")
                XCTAssertTrue(chat.unsupportedPlan)
                chat.send()
                XCTAssertFalse(chat.busy)
                XCTAssertTrue(chat.failure?.contains("plan mode") == true)
                chat.select(nil)
                chat.select(try ManagedRequest.decode(#"{"id":"root","title":"Example","pane":7,"provider":"other","status":"completed","turn_id":"two","cwd":"/tmp","seq":1}"#, as: ManagedThread.self))
                XCTAssertTrue(chat.unsupportedPlan)
            } else {
                XCTAssertEqual(chat.draft, ManagedDraft())
            }
        }
    }

    func testMissingObservedTurnCannotSubmitAndHostQueueDoesNotAcceptImages() async throws {
        let chat = try await parityChat { _, _ in XCTFail("Unexpected send"); return "{}" }
        XCTAssertFalse(chat.canAttachImages)
        let missing = try ManagedRequest.decode(#"{"id":"root","title":"Example","pane":7,"provider":"codex","status":"completed","cwd":"/tmp","seq":1}"#, as: ManagedThread.self)
        chat.select(missing)
        chat.draft.text = "send"
        chat.send()
        XCTAssertFalse(chat.busy)
        XCTAssertTrue(chat.failure?.contains("last turn") == true)
        XCTAssertFalse(chat.canAttachImages)
        chat.select(thread(status: "completed"))
        XCTAssertTrue(chat.canAttachImages)
    }

    func testMemoryOnlyImagesAndCompletedTruncatedResult() async throws {
        let chat = ManagedChat(pane: .local(7)) { request in
            switch (JSON.decode(request.payload) as? [String: Any])?["op"] as? String {
            case "list": return #"{"threads":[],"providers":[{"id":"codex","name":"Codex","models":[],"capabilities":["images"],"available":true}],"persistent":false}"#
            case "result": return #"{"thread_id":"child","status":"completed","text":"last part","truncated":true}"#
            default: XCTFail("Unexpected request"); return "{}"
            }
        }
        let loader = Task { await chat.poll() }
        for _ in 0..<100 where chat.catalog == nil { try await Task.sleep(for: .milliseconds(5)) }
        loader.cancel()
        await loader.value
        XCTAssertTrue(chat.canAttachImages)
        chat.select(thread(status: "completed"))
        XCTAssertFalse(chat.canAttachImages)
        let child = try ManagedRequest.decode(#"{"id":"child","title":"Task","pane":7,"provider":"codex","status":"completed","cwd":"/tmp","seq":1,"task_id":"task"}"#, as: ManagedThread.self)
        chat.showResult(child)
        try await waitForMutation(chat)
        XCTAssertEqual(chat.result, "Task · completed\nEarlier output unavailable.\nlast part")
    }
}
