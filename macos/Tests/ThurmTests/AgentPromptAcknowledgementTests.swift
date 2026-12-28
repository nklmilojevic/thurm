import XCTest
@testable import Thurm

extension AgentChatRedesignTests {
    private func busyPane() throws -> PaneInfo {
        try XCTUnwrap(PaneInfo(json: [
            "id": 9401, "title": "Queue", "alive": true, "cwd": "/tmp",
            "agent": ["name": "Codex", "kind": "codex", "status": "Working", "session_id": "one"]
        ], host: "redesign-test-host"))
    }

    func testChatFastCompletionBeforeAcknowledgementReleasesOneFollowUp() throws {
        let store = AgentStreamStore.shared
        var info = try busyPane()
        let pane = info.key
        store.isConnected = { _ in true }
        var sent: [String] = []
        var replies: [@MainActor @Sendable (Any?) -> Void] = []
        store.requestAsync = { request, _, _, reply in
            let payload = (request as? [String: Any])?["AgentPrompt"] as? [String: Any]
            sent.append(payload?["text"] as? String ?? "")
            replies.append(reply)
        }
        store.notePaneInfoUpdated(info)
        for text in ["First", "Next", "Last"] {
            XCTAssertTrue(store.queuePrompt(pane: pane, text: text, attachments: []))
        }
        info.agent?.status = .done
        info.agent?.turns = 1
        store.notePaneInfoUpdated(info)
        let first = try XCTUnwrap(replies.first)
        info.agent?.turns = 2
        store.notePaneInfoUpdated(info)
        store.notePaneInfoUpdated(info)
        XCTAssertEqual(sent, ["First"])
        first(["AgentPrompt": "Submitted"])
        XCTAssertEqual(sent, ["First", "Next"])
        let second = try XCTUnwrap(replies.dropFirst().first)
        info.agent?.status = .idle
        store.notePaneInfoUpdated(info)
        second(["AgentPrompt": "Submitted"])
        XCTAssertEqual(sent, ["First", "Next"])
        XCTAssertEqual(store.promptQueue(for: pane).first?.text, "Last")
        info.agent?.turns = 3
        store.notePaneInfoUpdated(info)
        XCTAssertEqual(sent, ["First", "Next", "Last"])
    }

    func testDeferredReadinessRechecksThePendingSendAndCurrentHead() throws {
        enum Scenario: CaseIterable {
            case manual, direct, editBeforeReply, editAfterReply, rejection, timeout, pause
            case permission, busyAgain, replaceSession, clearQueue, newHead, staleEpoch
        }
        let store = AgentStreamStore.shared
        store.isConnected = { _ in true }
        for scenario in Scenario.allCases {
            var info = try busyPane()
            let pane = info.key
            defer { store.clearPane(pane) }
            var epoch = 1
            store.connectionEpoch = { _ in epoch }
            var sent: [String] = []
            var reply: (@MainActor @Sendable (Any?) -> Void)?
            store.requestAsync = { request, _, _, completion in
                let payload = (request as? [String: Any])?["AgentPrompt"] as? [String: Any]
                sent.append(payload?["text"] as? String ?? "")
                reply = completion
            }
            info.agent?.status = .idle
            store.notePaneInfoUpdated(info)
            if scenario == .direct {
                store.sendPrompt(pane: pane, text: "First", attachments: []) { _ in }
            } else {
                XCTAssertTrue(store.queuePrompt(pane: pane, text: "First", attachments: []))
            }
            for text in ["Next", "Last"] {
                XCTAssertTrue(store.queuePrompt(pane: pane, text: text, attachments: []))
            }
            if scenario != .direct { store.sendQueuedPromptNow(pane: pane) }
            let ack = try XCTUnwrap(reply)
            if scenario == .editAfterReply || scenario == .editBeforeReply {
                store.setEditingQueuedPrompt(true, for: pane)
            }
            info.agent?.status = .working
            store.notePaneInfoUpdated(info)
            info.agent?.status = .done
            store.notePaneInfoUpdated(info)
            var response: Any? = ["AgentPrompt": "Submitted"]
            switch scenario {
            case .manual, .direct, .editAfterReply: break
            case .editBeforeReply: store.setEditingQueuedPrompt(false, for: pane)
            case .rejection: response = ["error": "rejected"]
            case .timeout: response = nil
            case .pause: store.pauseQueue(for: pane)
            case .permission:
                info.agent?.permission = 5
                store.notePaneInfoUpdated(info)
            case .busyAgain:
                info.agent?.status = .working
                store.notePaneInfoUpdated(info)
            case .replaceSession, .clearQueue:
                if scenario == .replaceSession {
                    info.agent?.sessionId = "two"
                    store.notePaneInfoUpdated(info)
                } else {
                    store.clearQueuedPrompts(for: pane)
                }
                XCTAssertTrue(store.queuePrompt(pane: pane, text: "Other", attachments: []))
                info.agent?.turns = 3
                store.notePaneInfoUpdated(info)
            case .newHead:
                let first = try XCTUnwrap(store.promptQueue(for: pane).first)
                store.removeQueuedPrompt(id: first.id, for: pane)
            case .staleEpoch: epoch += 1
            }
            XCTAssertEqual(sent, ["First"], "\(scenario)")
            ack(response)
            if scenario == .editAfterReply {
                XCTAssertEqual(sent, ["First"])
                store.setEditingQueuedPrompt(false, for: pane)
            }
            let shouldSend = [.manual, .direct, .editBeforeReply, .editAfterReply].contains(scenario)
            XCTAssertEqual(sent, shouldSend ? ["First", "Next"] : ["First"], "\(scenario)")
        }
    }

    func testEditingCannotRedirectACompletedTurnAfterAcknowledgement() throws {
        enum Change: CaseIterable { case move, moveBack, moveBackBeforeReply, remove, reconnect, save, pause }
        let store = AgentStreamStore.shared
        store.isConnected = { _ in true }
        for change in Change.allCases {
            var info = try busyPane()
            let pane = info.key
            defer { store.clearPane(pane) }
            var epoch = 1
            store.connectionEpoch = { _ in epoch }
            var sent: [String] = []
            var reply: (@MainActor @Sendable (Any?) -> Void)?
            store.requestAsync = { request, _, _, completion in
                let payload = (request as? [String: Any])?["AgentPrompt"] as? [String: Any]
                sent.append(payload?["text"] as? String ?? "")
                reply = completion
            }
            store.notePaneInfoUpdated(info)
            store.sendPrompt(pane: pane, text: "First", attachments: []) { _ in }
            let ack = try XCTUnwrap(reply)
            for text in ["A", "B", "C"] {
                XCTAssertTrue(store.queuePrompt(pane: pane, text: text, attachments: []))
            }
            info.agent?.status = .done
            store.notePaneInfoUpdated(info)
            store.setEditingQueuedPrompt(true, for: pane)
            let items = store.promptQueue(for: pane).items
            let head = try XCTUnwrap(items.first)
            if change != .moveBackBeforeReply { ack(["AgentPrompt": "Submitted"]) }
            XCTAssertEqual(sent, ["First"])
            switch change {
            case .move, .moveBack, .moveBackBeforeReply:
                let last = try XCTUnwrap(items.last)
                store.moveQueuedPrompt(id: last.id, direction: .up, for: pane)
                store.moveQueuedPrompt(id: last.id, direction: .up, for: pane)
                XCTAssertEqual(store.promptQueue(for: pane).items.map(\.text), ["C", "A", "B"])
                if change != .move {
                    store.moveQueuedPrompt(id: last.id, direction: .down, for: pane)
                    XCTAssertEqual(store.promptQueue(for: pane).first?.id, head.id)
                    if change == .moveBackBeforeReply { ack(["AgentPrompt": "Submitted"]) }
                }
            case .remove:
                store.removeQueuedPrompt(id: head.id, for: pane)
            case .reconnect:
                epoch += 1
                store.notePaneInfoUpdated(info)
            case .save:
                XCTAssertTrue(store.updateQueuedPrompt(id: head.id, text: "Revised A", for: pane))
            case .pause:
                store.pauseQueue(for: pane)
            }
            store.setEditingQueuedPrompt(false, for: pane)
            XCTAssertEqual(sent, change == .save ? ["First", "Revised A"] : ["First"], "\(change)")
            if change == .move {
                // A new completion can dispatch from the reordered queue exactly once.
                info.agent?.turns = 2
                store.notePaneInfoUpdated(info)
                store.notePaneInfoUpdated(info)
                XCTAssertEqual(sent, ["First", "C"])
            }
        }
    }

    func testReviewDeferredReadinessCannotCrossSessionsOrReplaceTheWaitingItem() throws {
        enum Scenario: CaseIterable {
            case replacement, removedHead, permission, failedSend, disconnected
        }
        let queue = AgentPromptQueue.shared
        for scenario in Scenario.allCases {
            var info = try busyPane()
            let pane = info.key
            defer { queue.clearPane(pane) }
            var connected = true
            queue.isConnected = { _ in connected }
            queue.agentForPane = { _ in info.agent }
            var sent: [String] = []
            var reply: (@MainActor @Sendable (Result<Void, Error>) -> Void)?
            queue.submitPrompt = { _, text, _, completion in
                sent.append(text)
                reply = completion
            }
            for text in ["First", "Next", "Last"] {
                queue.enqueueOrSend(pane: pane, locationLabel: "File", promptText: text, singleLineFallback: text)
            }
            info.agent?.status = .done
            info.agent?.turns = 1
            queue.handlePaneInfoUpdated(info)
            let ack = try XCTUnwrap(reply)
            info.agent?.turns = 2
            queue.handlePaneInfoUpdated(info)
            switch scenario {
            case .replacement:
                info.agent?.sessionId = "two"
                queue.handlePaneInfoUpdated(info)
            case .removedHead:
                let head = try XCTUnwrap(queue.queues[pane]?.queued.first)
                queue.removeQueuedItem(id: head.id, for: pane)
            case .permission:
                info.agent?.permission = 5
                queue.handlePaneInfoUpdated(info)
            case .failedSend: break
            case .disconnected: connected = false
            }
            ack(scenario == .failedSend ? .failure(AgentStoreError(message: "rejected")) : .success(()))
            XCTAssertEqual(sent, ["First"], "\(scenario)")
        }
    }

    func testReviewFastCompletionBeforeAcknowledgementReleasesOneFollowUp() throws {
        let queue = AgentPromptQueue.shared
        var info = try busyPane()
        let pane = info.key
        queue.isConnected = { _ in true }
        queue.agentForPane = { _ in info.agent }
        var sent: [String] = []
        var replies: [@MainActor @Sendable (Result<Void, Error>) -> Void] = []
        queue.submitPrompt = { _, text, _, reply in
            sent.append(text)
            replies.append(reply)
        }
        for text in ["First", "Next", "Last"] {
            queue.enqueueOrSend(pane: pane, locationLabel: "File", promptText: text, singleLineFallback: text)
        }
        info.agent?.status = .done
        info.agent?.turns = 1
        queue.handlePaneInfoUpdated(info)
        let first = try XCTUnwrap(replies.first)
        info.agent?.status = .working
        queue.handlePaneInfoUpdated(info)
        info.agent?.status = .done
        info.agent?.turns = 2
        queue.handlePaneInfoUpdated(info)
        queue.handlePaneInfoUpdated(info)
        XCTAssertEqual(sent, ["First"])
        first(.success(()))
        XCTAssertEqual(sent, ["First", "Next"])
        let second = try XCTUnwrap(replies.dropFirst().first)
        info.agent?.turns = 3
        queue.handlePaneInfoUpdated(info)
        queue.pauseQueue(for: pane)
        second(.success(()))
        XCTAssertEqual(sent, ["First", "Next"])
        XCTAssertEqual(queue.queues[pane]?.queued.first?.promptText, "Last")
    }
}
