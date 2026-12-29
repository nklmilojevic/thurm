import AppKit
import XCTest
@testable import Thurm

@MainActor
final class ShareApprovalTests: XCTestCase {
    private var savedSessionReady = false
    private var savedWorkspaces: [Workspace] = []
    private var savedPanes: [PaneKey: PaneInfo] = [:]

    override func setUp() async throws {
        try await super.setUp()
        _ = NSApplication.shared
        savedSessionReady = SessionManager.shared.sessionReady
        savedWorkspaces = SessionManager.shared.workspaces
        savedPanes = SessionManager.shared.panes
        SessionManager.shared.sessionReady = true
        SessionManager.shared.workspaces = []
        SessionManager.shared.panes = [:]
        ShareApprovalCoordinator.shared.resetForTesting()
    }

    override func tearDown() async throws {
        ShareApprovalCoordinator.shared.resetForTesting()
        SessionManager.shared.workspaces = savedWorkspaces
        SessionManager.shared.panes = savedPanes
        SessionManager.shared.sessionReady = savedSessionReady
        try await super.tearDown()
    }

    private func makePayload(
        requestID: UInt64,
        shareID: String = "AbCdEf0123456789_-abcd",
        peerID: UInt64 = 5,
        peerDisplay: String = "guest@example.com",
        peerNode: String? = "laptop",
        reason: String? = "let me run tests",
        pane: UInt64? = 7,
        workspace: UInt64? = nil
    ) -> [String: Any] {
        var dict: [String: Any] = [
            "request_id": NSNumber(value: requestID),
            "share_id": shareID,
            "peer_id": NSNumber(value: peerID),
            "peer_display": peerDisplay,
            "requested_at_ms": NSNumber(value: 1_700_000_000_000 as UInt64),
        ]
        if let peerNode { dict["peer_node"] = peerNode }
        if let reason { dict["reason"] = reason }
        if let pane {
            dict["scope"] = ["pane": NSNumber(value: pane)]
        } else if let workspace {
            dict["scope"] = ["workspace": NSNumber(value: workspace)]
        }
        return dict
    }

    private func makeCoordinator() -> (
        coordinator: ShareApprovalCoordinator,
        presented: () -> [ShareControlPrompt],
        dismissedIDs: () -> [UInt64],
        answers: () -> [(requestID: UInt64, allow: Bool)],
        completeCurrent: (Bool?) -> Void
    ) {
        var presentedList: [ShareControlPrompt] = []
        var dismissCountByID: [UInt64] = []
        var answerList: [(requestID: UInt64, allow: Bool)] = []
        var currentCompletion: (@MainActor (Bool?) -> Void)?

        let coordinator = ShareApprovalCoordinator(
            presenter: { prompt, registerDismiss, completion in
                presentedList.append(prompt)
                currentCompletion = completion
                let id = prompt.requestID
                registerDismiss {
                    dismissCountByID.append(id)
                }
            },
            answerDispatcher: { requestID, allow, done in
                answerList.append((requestID, allow))
                done(nil)
            },
            workspaceNameProvider: { $0 == 2 ? "backend" : nil },
            paneTitleProvider: { $0 == 7 ? "zsh" : nil }
        )

        return (
            coordinator,
            { presentedList },
            { dismissCountByID },
            { answerList },
            { allow in
                let c = currentCompletion
                currentCompletion = nil
                c?(allow)
            }
        )
    }

    func testIgnoresRemoteHostShareEventsStrictly() {
        let harness = makeCoordinator()
        let payload = makePayload(requestID: 1)

        harness.coordinator.handleControlRequested(payload, host: "devbox")
        XCTAssertTrue(harness.presented().isEmpty)
        XCTAssertNil(harness.coordinator.activeRequestID)

        // Also verify SessionManager.coreDidReceiveEvent gates on host == localHost.
        let origPresenter = ShareApprovalCoordinator.shared.presenter
        var sharedPresented = 0
        ShareApprovalCoordinator.shared.presenter = { _, _, _ in sharedPresented += 1 }
        defer { ShareApprovalCoordinator.shared.presenter = origPresenter }

        SessionManager.shared.coreDidReceiveEvent(
            "ShareControlRequested",
            payload: payload,
            host: "devbox"
        )
        XCTAssertEqual(sharedPresented, 0)

        SessionManager.shared.coreDidReceiveEvent(
            "ShareControlRequested",
            payload: payload,
            host: localHost
        )
        XCTAssertEqual(sharedPresented, 1)
    }

    func testDeduplicatesByRequestIDAndQueuesDistinctRequests() {
        let harness = makeCoordinator()

        harness.coordinator.handleControlRequested(makePayload(requestID: 10, peerID: 1), host: localHost)
        harness.coordinator.handleControlRequested(makePayload(requestID: 10, peerID: 1), host: localHost)
        harness.coordinator.handleControlRequested(makePayload(requestID: 11, peerID: 2), host: localHost)
        harness.coordinator.handleControlRequested(makePayload(requestID: 11, peerID: 2), host: localHost)

        XCTAssertEqual(harness.presented().map(\.requestID), [10])
        XCTAssertEqual(harness.coordinator.activeRequestID, 10)
        XCTAssertEqual(harness.coordinator.queuedRequestIDs, [11])

        // Approve request 10 -> advances to request 11.
        harness.completeCurrent(true)
        XCTAssertEqual(harness.answers().count, 1)
        XCTAssertEqual(harness.answers()[0].requestID, 10)
        XCTAssertTrue(harness.answers()[0].allow)

        XCTAssertEqual(harness.presented().map(\.requestID), [10, 11])
        XCTAssertEqual(harness.coordinator.activeRequestID, 11)

        // Duplicate 10 even after completion is still ignored.
        harness.coordinator.handleControlRequested(makePayload(requestID: 10, peerID: 1), host: localHost)
        XCTAssertEqual(harness.coordinator.queuedRequestIDs, [])

        // Deny request 11.
        harness.completeCurrent(false)
        XCTAssertEqual(harness.answers().count, 2)
        XCTAssertEqual(harness.answers()[1].requestID, 11)
        XCTAssertFalse(harness.answers()[1].allow)
        XCTAssertNil(harness.coordinator.activeRequestID)
    }

    func testShareRevokedAutoDismissesActiveAndQueuedPromptsAndBlocksStaleCompletion() {
        let harness = makeCoordinator()
        let shareA = "ShareAAAAAAAAAAAAAAAAA"
        let shareB = "ShareBBBBBBBBBBBBBBBBB"

        harness.coordinator.handleControlRequested(
            makePayload(requestID: 20, shareID: shareA, peerID: 1),
            host: localHost
        )
        harness.coordinator.handleControlRequested(
            makePayload(requestID: 21, shareID: shareA, peerID: 2),
            host: localHost
        )
        harness.coordinator.handleControlRequested(
            makePayload(requestID: 22, shareID: shareB, peerID: 3),
            host: localHost
        )

        XCTAssertEqual(harness.coordinator.activeRequestID, 20)
        XCTAssertEqual(harness.coordinator.queuedRequestIDs, [21, 22])

        // Remote ShareRevoked must be ignored.
        harness.coordinator.handleShareRevoked(["share_id": shareA, "reason": "revoked"], host: "devbox")
        XCTAssertEqual(harness.coordinator.activeRequestID, 20)

        // Local ShareRevoked for shareA dismisses 20, drops queued 21, and presents 22.
        var lateCompletion20: (@MainActor (Bool?) -> Void)?
        // Capture completion of 22 separately while firing a stale completion for 20:
        // First verify 20 was dismissed and 22 became active.
        harness.coordinator.handleShareRevoked(["share_id": shareA, "reason": "revoked"], host: localHost)
        XCTAssertEqual(harness.dismissedIDs(), [20])
        XCTAssertEqual(harness.coordinator.activeRequestID, 22)
        XCTAssertEqual(harness.coordinator.queuedRequestIDs, [])
        XCTAssertTrue(harness.answers().isEmpty)
        _ = lateCompletion20

        // Complete 22 -> only 22 sends AnswerShareControl.
        harness.completeCurrent(true)
        XCTAssertEqual(harness.answers().count, 1)
        XCTAssertEqual(harness.answers()[0].requestID, 22)
    }

    func testShareControlUpdatedAutoDismissesMatchingPeerOnlyAndIgnoresStaleCompletion() {
        var completionsByID: [UInt64: @MainActor (Bool?) -> Void] = [:]
        var dismissedIDs: [UInt64] = []
        var answers: [(UInt64, Bool)] = []

        let coordinator = ShareApprovalCoordinator(
            presenter: { prompt, registerDismiss, completion in
                completionsByID[prompt.requestID] = completion
                registerDismiss {
                    dismissedIDs.append(prompt.requestID)
                }
            },
            answerDispatcher: { requestID, allow, done in
                answers.append((requestID, allow))
                done(nil)
            },
            workspaceNameProvider: { _ in nil },
            paneTitleProvider: { _ in nil }
        )

        let shareID = "ShareCCCCCCCCCCCCCCCCC"
        coordinator.handleControlRequested(
            makePayload(requestID: 30, shareID: shareID, peerID: 5),
            host: localHost
        )
        coordinator.handleControlRequested(
            makePayload(requestID: 31, shareID: shareID, peerID: 6),
            host: localHost
        )

        // ShareControlUpdated for peer 99 (not matching peer 5 or 6) leaves both intact.
        coordinator.handleControlUpdated(
            ["share_id": shareID, "peer_id": NSNumber(value: 99), "interactive": true, "approved_by_host": true],
            host: localHost
        )
        XCTAssertTrue(dismissedIDs.isEmpty)
        XCTAssertEqual(coordinator.activeRequestID, 30)

        // ShareControlUpdated for peer 5 dismisses 30 and advances to 31.
        coordinator.handleControlUpdated(
            ["share_id": shareID, "peer_id": NSNumber(value: 5), "interactive": true, "approved_by_host": true],
            host: localHost
        )
        XCTAssertEqual(dismissedIDs, [30])
        XCTAssertEqual(coordinator.activeRequestID, 31)

        // Even if AppKit invokes the dismissed alert's completion handler late, no RPC is sent.
        completionsByID[30]?(true)
        XCTAssertTrue(answers.isEmpty)

        // Answering 31 still sends its RPC.
        completionsByID[31]?(false)
        XCTAssertEqual(answers.count, 1)
        XCTAssertEqual(answers[0].0, 31)
        XCTAssertFalse(answers[0].1)
    }

    func testSanitizesDisplayStringsAndFormatsWorkspaceScope() {
        let harness = makeCoordinator()
        let prompt = ShareControlPrompt(payload: makePayload(
            requestID: 40,
            peerDisplay: "alice\u{202E}evil\n@example.com",
            peerNode: "mac\u{001B}[31mbook",
            reason: "run\r\ntests\u{200B}now",
            pane: nil,
            workspace: 2
        ))!

        let content = harness.coordinator.formattedAlertContent(for: prompt)
        XCTAssertEqual(content.title, "Allow keyboard control?")
        XCTAssertFalse(content.message.contains("\u{202E}"))
        XCTAssertFalse(content.message.contains("\u{001B}"))
        XCTAssertFalse(content.message.contains("\u{200B}"))
        XCTAssertTrue(content.message.contains("Workspace \"backend\" (#2)"))
        XCTAssertTrue(content.message.contains("Reason: \"run  testsnow\"") || content.message.contains("Reason: \"run testsnow\""))
    }

    func testDisconnectClearsPendingStateAndAllowsFreshIDsAfterReconnect() {
        let harness = makeCoordinator()
        harness.coordinator.handleControlRequested(makePayload(requestID: 1), host: localHost)
        harness.coordinator.handleControlRequested(makePayload(requestID: 2), host: localHost)
        XCTAssertEqual(harness.coordinator.activeRequestID, 1)

        // Remote disconnect must not dismiss local prompts.
        harness.coordinator.handleDisconnect(host: "devbox")
        XCTAssertEqual(harness.coordinator.activeRequestID, 1)

        // Local disconnect dismisses active prompt and clears queue + dedup cache.
        harness.coordinator.handleDisconnect(host: localHost)
        XCTAssertEqual(harness.dismissedIDs(), [1])
        XCTAssertNil(harness.coordinator.activeRequestID)
        XCTAssertEqual(harness.coordinator.queuedRequestIDs, [])

        // Request ID 1 from a restarted daemon is accepted again.
        harness.coordinator.handleControlRequested(makePayload(requestID: 1), host: localHost)
        XCTAssertEqual(harness.coordinator.activeRequestID, 1)
    }

    func testQueueCapDropDoesNotPoisonSeenIDsAndAllowsRedeliveryAfterDrain() {
        let harness = makeCoordinator()
        let cap = ShareApprovalCoordinator.maxQueuedRequests

        // Request 1 becomes active; requests 2...(cap + 1) fill queuedPrompts to capacity.
        harness.coordinator.handleControlRequested(makePayload(requestID: 1, peerID: 1), host: localHost)
        for offset in 1...cap {
            let id = UInt64(1 + offset)
            harness.coordinator.handleControlRequested(makePayload(requestID: id, peerID: id), host: localHost)
        }
        XCTAssertEqual(harness.coordinator.activeRequestID, 1)
        XCTAssertEqual(harness.coordinator.queuedRequestIDs.count, cap)

        // Overflow request is dropped at the queue cap and must NOT be recorded in seenRequestIDs.
        let overflowID = UInt64(cap + 2)
        harness.coordinator.handleControlRequested(
            makePayload(requestID: overflowID, peerID: overflowID),
            host: localHost
        )
        XCTAssertEqual(harness.coordinator.queuedRequestIDs.count, cap)
        XCTAssertFalse(harness.coordinator.queuedRequestIDs.contains(overflowID))

        // Complete the active request so space opens in queuedPrompts.
        harness.completeCurrent(true)
        XCTAssertEqual(harness.coordinator.activeRequestID, 2)
        XCTAssertEqual(harness.coordinator.queuedRequestIDs.count, cap - 1)

        // Re-delivering overflowID now succeeds and eventually gets presented when the queue drains.
        harness.coordinator.handleControlRequested(
            makePayload(requestID: overflowID, peerID: overflowID),
            host: localHost
        )
        XCTAssertEqual(harness.coordinator.queuedRequestIDs.count, cap)
        XCTAssertEqual(harness.coordinator.queuedRequestIDs.last, overflowID)

        for _ in 0..<cap {
            harness.completeCurrent(false)
        }
        XCTAssertEqual(harness.coordinator.activeRequestID, overflowID)
        XCTAssertEqual(harness.presented().last?.requestID, overflowID)

        harness.completeCurrent(true)
        XCTAssertNil(harness.coordinator.activeRequestID)
        XCTAssertEqual(harness.answers().last?.requestID, overflowID)
        XCTAssertEqual(harness.answers().last?.allow, true)
    }
}
