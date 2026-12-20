import XCTest
@testable import Thurm

final class AcpChatModelsTests: XCTestCase {
    func testPermissionOptionParsingAndKinds() {
        let allowOnce = AcpPermissionOption(json: [
            "option_id": "allow_once",
            "name": "Allow once",
            "kind": "allow_once",
        ])
        XCTAssertEqual(allowOnce?.optionId, "allow_once")
        XCTAssertEqual(allowOnce?.kind, .allowOnce)
        XCTAssertTrue(allowOnce?.kind.isAllow ?? false)
        XCTAssertFalse(allowOnce?.kind.isReject ?? true)

        let rejectAlways = AcpPermissionOption(json: [
            "option_id": "reject_always",
            "name": "Reject always",
            "kind": "reject_always",
        ])
        XCTAssertEqual(rejectAlways?.kind, .rejectAlways)
        XCTAssertTrue(rejectAlways?.kind.isReject ?? false)

        let custom = AcpPermissionOption(json: [
            "option_id": "ask_later",
            "kind": "custom_kind",
        ])
        XCTAssertEqual(custom?.name, "ask_later")
        XCTAssertEqual(custom?.kind, .other("custom_kind"))

        XCTAssertNil(AcpPermissionOption(json: ["name": "Missing id"]))
    }

    func testPromptGateRouting() {
        let noSession = AcpPromptGate(session: false, turn: false, stopping: false, steering: false, steers: true)
        XCTAssertEqual(noSession.lane(delivery: .interrupt), .queue)
        XCTAssertFalse(noSession.drains)

        let idle = AcpPromptGate(session: true, turn: false, stopping: false, steering: false, steers: true)
        XCTAssertEqual(idle.lane(delivery: .interrupt), .prompt)
        XCTAssertEqual(idle.lane(delivery: .followUp), .prompt)
        XCTAssertTrue(idle.drains)

        let workingSteer = AcpPromptGate(session: true, turn: true, stopping: false, steering: false, steers: true)
        XCTAssertEqual(workingSteer.lane(delivery: .interrupt), .steer)
        XCTAssertEqual(workingSteer.lane(delivery: .followUp), .queue)
        XCTAssertFalse(workingSteer.drains)

        let workingNoSteer = AcpPromptGate(session: true, turn: true, stopping: false, steering: false, steers: false)
        XCTAssertEqual(workingNoSteer.lane(delivery: .interrupt), .interrupt)

        let stopping = AcpPromptGate(session: true, turn: true, stopping: true, steering: false, steers: true)
        XCTAssertEqual(stopping.lane(delivery: .interrupt), .queue)

        let steeringInFlight = AcpPromptGate(session: true, turn: true, stopping: false, steering: true, steers: true)
        XCTAssertEqual(steeringInFlight.lane(delivery: .interrupt), .queue)
        XCTAssertFalse(steeringInFlight.drains)
    }

    func testSessionStateDecodingAndRewindCapability() {
        let json: [String: Any] = [
            "pane": 42,
            "agent": "claude",
            "session_id": "sess-1",
            "supports_steering": true,
            "supports_fork": true,
            "supports_message_cut": true,
            "turn_active": true,
            "stopping": false,
            "queue_count": 2,
            "pending_permission_id": 9,
            "permission_options": [
                ["option_id": "allow_once", "name": "Allow once", "kind": "allow_once"],
                ["option_id": "reject_once", "name": "Reject once", "kind": "reject_once"],
            ],
            "subagents": [
                ["id": "sub-1", "name": "Helper", "task": "Review", "state": "running"],
            ],
            "rewindable_message_ids": ["msg-1", "msg-2"],
        ]

        let state = AcpSessionState(json: json)
        XCTAssertNotNil(state)
        XCTAssertEqual(state?.pane, 42)
        XCTAssertEqual(state?.agent, "claude")
        XCTAssertEqual(state?.sessionId, "sess-1")
        XCTAssertEqual(state?.queueCount, 2)
        XCTAssertEqual(state?.pendingPermissionId, 9)
        XCTAssertEqual(state?.permissionOptions.count, 2)
        XCTAssertEqual(state?.subagents.first?.name, "Helper")
        XCTAssertTrue(state?.canRewind ?? false)
        XCTAssertEqual(state?.latestRewindableMessageId(), "msg-2")
        XCTAssertEqual(state?.promptGate.lane(delivery: .interrupt), .steer)

        // Minimal payload tolerates missing optional keys.
        let minimal = AcpSessionState(json: ["pane": 7, "agent": "copilot"])
        XCTAssertNotNil(minimal)
        XCTAssertFalse(minimal?.canRewind ?? true)
        XCTAssertNil(minimal?.latestRewindableMessageId())
        XCTAssertTrue(minimal?.permissionOptions.isEmpty ?? false)
    }

    func testSessionStateRejectsBooleansAndClampsNegativesAndMapsRewindTargets() {
        XCTAssertNil(AcpSessionState(json: ["pane": true, "agent": "claude"]))
        XCTAssertNil(AcpSessionState(json: ["pane": false, "agent": "claude"]))
        XCTAssertNil(AcpSessionState(json: ["pane": Double.nan, "agent": "claude"]))

        let neg = AcpSessionState(json: [
            "pane": -5,
            "agent": "claude",
            "pending_permission_id": true,
            "supports_fork": true,
            "rewind_targets": [
                ["seq": 4, "message_id": "msg-turn-1"],
                ["seq": true, "message_id": "bad"],
                ["seq": -2, "message_id": "clamped"],
            ],
        ])
        XCTAssertNotNil(neg)
        XCTAssertEqual(neg?.pane, 0)
        XCTAssertNil(neg?.pendingPermissionId)
        XCTAssertTrue(neg?.canRewind ?? false)
        XCTAssertEqual(neg?.rewindMessageId(forUserSeq: 4), "msg-turn-1")
        XCTAssertNil(neg?.rewindMessageId(forUserSeq: 99))
    }

    @MainActor
    func testAgentStreamStoreUpdatesClearsAndDisconnectsAcpState() {
        let store = AgentStreamStore.shared
        let host = "acp-test-host-\(UUID().uuidString)"
        let pane = PaneKey(host, 77)
        defer { store.clearHost(host) }
        let live = store.paneState(for: pane)
        XCTAssertNil(live.acpState)

        store.recordAcpState(host: host, payload: [
            "pane": 77,
            "agent": "claude",
            "session_id": "s1",
            "turn_active": true,
            "supports_steering": true,
        ])
        XCTAssertEqual(store.acpState(for: pane)?.sessionId, "s1")
        XCTAssertEqual(live.acpState?.turnActive, true)

        // closed: true clears cached and observed state.
        store.recordAcpState(host: host, payload: [
            "pane": 77,
            "agent": "claude",
            "closed": true,
        ])
        XCTAssertNil(store.acpState(for: pane))
        XCTAssertNil(live.acpState)

        // Re-record and verify disconnect clears it too.
        store.recordAcpState(host: host, payload: [
            "pane": 77,
            "agent": "claude",
            "session_id": "s2",
        ])
        XCTAssertEqual(live.acpState?.sessionId, "s2")
        store.clearHost(host)
        XCTAssertNil(store.acpState(for: pane))
        XCTAssertNil(live.acpState)
    }
}
