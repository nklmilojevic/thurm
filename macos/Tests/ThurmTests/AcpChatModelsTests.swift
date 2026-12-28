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
            "pending_permission_title": "Run shell command",
            "pending_permission_request": "rm -rf build/",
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
        XCTAssertEqual(state?.pendingPermissionTitle, "Run shell command")
        XCTAssertEqual(state?.pendingPermissionRequest, "rm -rf build/")
        XCTAssertEqual(state?.permissionOptions.count, 2)
        XCTAssertEqual(state?.subagents.first?.name, "Helper")
        XCTAssertTrue(state?.canRewind ?? false)
        XCTAssertEqual(state?.latestRewindableMessageId(), "msg-2")
        XCTAssertEqual(state?.promptGate.lane(delivery: .interrupt), .steer)

        // Minimal payload tolerates missing optional keys and normalizes empty strings to nil.
        let minimal = AcpSessionState(json: [
            "pane": 7,
            "agent": "copilot",
            "pending_permission_title": "",
            "pending_permission_request": "",
        ])
        XCTAssertNotNil(minimal)
        XCTAssertNil(minimal?.pendingPermissionTitle)
        XCTAssertNil(minimal?.pendingPermissionRequest)
        XCTAssertFalse(minimal?.canRewind ?? true)
        XCTAssertNil(minimal?.latestRewindableMessageId())
        XCTAssertTrue(minimal?.permissionOptions.isEmpty ?? false)
    }

    func testCanRewindRequiresBothForkAndMessageCutAndTargets() {
        let targets: [UInt64: String] = [1: "msg-1"]
        XCTAssertFalse(AcpSessionState(
            pane: 1, agent: "claude", supportsFork: true, supportsMessageCut: false, rewindMessageIdsBySeq: targets
        ).canRewind)
        XCTAssertFalse(AcpSessionState(
            pane: 1, agent: "claude", supportsFork: false, supportsMessageCut: true, rewindMessageIdsBySeq: targets
        ).canRewind)
        XCTAssertFalse(AcpSessionState(
            pane: 1, agent: "claude", supportsFork: true, supportsMessageCut: true
        ).canRewind)
        XCTAssertTrue(AcpSessionState(
            pane: 1, agent: "claude", supportsFork: true, supportsMessageCut: true, rewindMessageIdsBySeq: targets
        ).canRewind)
        XCTAssertTrue(AcpSessionState(
            pane: 1, agent: "claude", supportsFork: true, supportsMessageCut: true, rewindableMessageIds: ["msg-1"]
        ).canRewind)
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
            "supports_message_cut": true,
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
    func testAcpRewindTimeoutExceedsDefaultMainThreadTimeout() {
        XCTAssertGreaterThan(AgentStreamStore.acpSessionMutationTimeout, Core.mainThreadTimeout)
    }

    func testShouldWithdrawAcpPermissionProtectsNewerPermission() {
        XCTAssertTrue(AgentStreamStore.shouldWithdrawAcpPermission(
            answeredPromptId: 10,
            pendingPromptId: 10,
            acpPendingPermissionId: 10,
            paneInfoPermissionId: 10
        ))
        XCTAssertTrue(AgentStreamStore.shouldWithdrawAcpPermission(
            answeredPromptId: 10,
            pendingPromptId: nil,
            acpPendingPermissionId: 10,
            paneInfoPermissionId: nil
        ))
        XCTAssertFalse(AgentStreamStore.shouldWithdrawAcpPermission(
            answeredPromptId: 10,
            pendingPromptId: 11,
            acpPendingPermissionId: 10,
            paneInfoPermissionId: 10
        ))
        XCTAssertFalse(AgentStreamStore.shouldWithdrawAcpPermission(
            answeredPromptId: 10,
            pendingPromptId: nil,
            acpPendingPermissionId: 11,
            paneInfoPermissionId: nil
        ))
        XCTAssertFalse(AgentStreamStore.shouldWithdrawAcpPermission(
            answeredPromptId: 10,
            pendingPromptId: nil,
            acpPendingPermissionId: nil,
            paneInfoPermissionId: 11
        ))
        XCTAssertFalse(AgentStreamStore.shouldWithdrawAcpPermission(
            answeredPromptId: 10,
            pendingPromptId: nil,
            acpPendingPermissionId: nil,
            paneInfoPermissionId: nil
        ))
    }

    func testOptionalAcpTurnIdentity() {
        let state = AcpSessionState(pane: 1, agent: "pi")
        XCTAssertNil(state.turnId)
        XCTAssertNil(AcpSessionState(pane: 1, agent: "pi", turnId: "").turnId)
        var payload: [String: Any] = ["pane": 1, "agent": "pi"]
        for value: Any? in [nil, "", 42, NSNull()] {
            payload["turn_id"] = value
            XCTAssertNil(AcpSessionState(json: payload)?.turnId)
        }
        payload["turn_id"] = "opaque-7"
        XCTAssertEqual(AcpSessionState(json: payload)?.turnId, "opaque-7")
    }

    func testWorkspaceDeliveryAcrossProviders() {
        for agent in ["agy", "claude", "codex", "pi"] {
            for working in [true, false] {
                for active in [true, false] {
                    for steers in [true, false] {
                        let acp = AcpSessionState(
                            pane: 1, agent: agent, sessionId: "session",
                            supportsSteering: steers, turnActive: active
                        )
                        let lane = AgentChatWorkspacePolicy.primaryDelivery(isWorking: working, acp: acp)
                        XCTAssertEqual(lane, active ? .queue : .prompt)
                        XCTAssertEqual(AgentChatWorkspacePolicy.secondaryDelivery(acp: acp),
                                       active ? (steers ? .steer : .interrupt) : nil)
                        let copy = AgentChatAcpPolicy.composerSendCopy(
                            isAgentAvailable: true, isLaunching: false, isWorking: working,
                            acpState: acp, agentName: agent
                        )
                        XCTAssertEqual(copy.title, active ? "Queue next" : "Send")
                    }
                }
                XCTAssertEqual(AgentChatWorkspacePolicy.primaryDelivery(isWorking: working, acp: nil),
                               working ? .queue : .prompt)
            }
            for blocked in [
                AcpSessionState(pane: 1, agent: agent),
                AcpSessionState(pane: 1, agent: agent, turnActive: true),
                AcpSessionState(pane: 1, agent: agent, sessionId: "s", turnActive: true, stopping: true)
            ] {
                XCTAssertEqual(AgentChatWorkspacePolicy.primaryDelivery(isWorking: false, acp: blocked), .queue)
                XCTAssertNil(AgentChatWorkspacePolicy.secondaryDelivery(acp: blocked))
            }
        }
    }

    func testAcpComposerCopyAndRewindAndPermissionPolicies() {
        let steering = AcpSessionState(pane: 1, agent: "claude", supportsSteering: true, turnActive: true)
        let steerCopy = AgentChatAcpPolicy.composerSendCopy(
            isAgentAvailable: true,
            isLaunching: false,
            isWorking: true,
            acpState: steering,
            agentName: "Claude"
        )
        XCTAssertEqual(steerCopy.title, "Queue next")

        let interrupting = AcpSessionState(pane: 1, agent: "claude", supportsSteering: false, turnActive: true)
        let interruptCopy = AgentChatAcpPolicy.composerSendCopy(
            isAgentAvailable: true,
            isLaunching: false,
            isWorking: true,
            acpState: interrupting,
            agentName: "Claude"
        )
        XCTAssertEqual(interruptCopy.title, "Queue next")

        let nonAcpWorking = AgentChatAcpPolicy.composerSendCopy(
            isAgentAvailable: true,
            isLaunching: false,
            isWorking: true,
            acpState: nil,
            agentName: "Claude"
        )
        XCTAssertEqual(nonAcpWorking.title, "Queue next")

        let rewindable = AcpSessionState(
            pane: 1, agent: "claude", supportsFork: true, supportsMessageCut: true, rewindMessageIdsBySeq: [1: "m1"]
        )
        XCTAssertTrue(AgentChatAcpPolicy.canOfferRewindAndEdit(isRemote: false, acpState: rewindable))
        XCTAssertFalse(AgentChatAcpPolicy.canOfferRewindAndEdit(isRemote: true, acpState: rewindable))

        // Typing into draft while rewind is in flight must not be overwritten even if generation didn't bump.
        XCTAssertFalse(AgentChatAcpPolicy.shouldApplyRewoundDraft(
            expectedGeneration: 3,
            currentGeneration: 3,
            originalText: "",
            currentText: "newer draft",
            originalAttachmentIDs: [],
            currentAttachmentIDs: []
        ))
        XCTAssertTrue(AgentChatAcpPolicy.shouldApplyRewoundDraft(
            expectedGeneration: 3,
            currentGeneration: 3,
            originalText: "old",
            currentText: "old",
            originalAttachmentIDs: [],
            currentAttachmentIDs: []
        ))
        XCTAssertFalse(AgentChatAcpPolicy.shouldApplyRewoundDraft(
            expectedGeneration: 3,
            currentGeneration: 4,
            originalText: "old",
            currentText: "   ",
            originalAttachmentIDs: [],
            currentAttachmentIDs: []
        ))

        XCTAssertEqual(
            AgentChatAcpPolicy.resolvedPermissionRequest(promptRequest: "   ", acpRequest: "ls -la"),
            "ls -la"
        )
        XCTAssertNil(
            AgentChatAcpPolicy.resolvedPermissionRequest(promptRequest: nil, acpRequest: "\n\t")
        )

        let allowOnce = AcpPermissionOption(optionId: "a1", name: "Allow", kind: .allowOnce)
        let allowAlways = AcpPermissionOption(optionId: "a2", name: "Always", kind: .allowAlways)
        let rejectOnce = AcpPermissionOption(optionId: "r1", name: "Deny", kind: .rejectOnce)
        let other = AcpPermissionOption(optionId: "o1", name: "Other", kind: .other("custom"))
        XCTAssertFalse(AgentChatAcpPolicy.isPermissionOptionEnabled(allowOnce, hasRequestDetails: false))
        XCTAssertFalse(AgentChatAcpPolicy.isPermissionOptionEnabled(allowAlways, hasRequestDetails: false))
        XCTAssertFalse(AgentChatAcpPolicy.isPermissionOptionEnabled(other, hasRequestDetails: false))
        XCTAssertTrue(AgentChatAcpPolicy.isPermissionOptionEnabled(rejectOnce, hasRequestDetails: false))
        XCTAssertTrue(AgentChatAcpPolicy.isPermissionOptionEnabled(allowOnce, hasRequestDetails: true))
    }

    @MainActor
    func testLateAcpReplayCannotReplaceLiveControls() throws {
        let store = AgentStreamStore.shared
        let host = "acp-replay-\(UUID().uuidString)"
        let pane = PaneKey(host, 77)
        defer { store.clearHost(host) }
        let live = store.paneState(for: pane)
        func notice(_ id: String, closed: Bool = false) {
            store.recordAcpState(host: host, payload: [
                "pane": 77, "agent": "claude", "session_id": id,
                "turn_active": true, "turn_id": "turn-\(id)", "closed": closed,
            ])
        }
        func info(_ id: String) throws {
            store.notePaneInfoUpdated(try XCTUnwrap(PaneInfo(json: [
                "id": 77, "title": "Claude", "alive": true,
                "agent": ["kind": "claude", "name": "Claude", "status": "Working", "session_id": id],
            ], host: host)))
        }
        try info("old")
        notice("old")
        notice("new")
        notice("old")
        XCTAssertEqual(live.acpState?.turnId, "turn-new")
        try info("new")
        notice("old", closed: true)
        XCTAssertEqual(store.acpState(for: pane)?.sessionId, "new")
        XCTAssertTrue(live.acpState?.turnActive == true)

        // A real resume is authoritative even if this ID was previously retired.
        try info("old")
        notice("old")
        notice("new")
        XCTAssertEqual(live.acpState?.turnId, "turn-old")
        store.clearHost(host)
        notice("new")
        XCTAssertEqual(store.acpState(for: pane)?.sessionId, "new")
    }

    func testOnlyMatchingCloseAndPaneConfirmResumeAcrossGap() {
        var history = AcpNoticeHistory()
        let first = AcpSessionState(pane: 7, agent: "claude", sessionId: "first")
        let second = AcpSessionState(pane: 7, agent: "claude", sessionId: "second")
        XCTAssertTrue(history.accept(first))
        XCTAssertTrue(history.accept(second))
        XCTAssertFalse(history.accept(AcpSessionState(pane: 7, agent: "claude", sessionId: "first", closed: true)))
        history.confirmPaneChange(from: nil, to: "first")
        XCTAssertFalse(history.accept(first))
        XCTAssertTrue(history.accept(AcpSessionState(pane: 7, agent: "claude", sessionId: "second", closed: true)))
        history.confirmChange(from: nil, to: "first")
        XCTAssertFalse(history.accept(first))
        XCTAssertFalse(history.accept(second))
        history.confirmPaneChange(from: nil, to: "second")
        XCTAssertTrue(history.accept(second))
        history.confirmPaneChange(from: nil, to: "first")
        XCTAssertFalse(history.accept(first))
        // A direct same-session handoff also publishes PaneInfo before reopening.
        XCTAssertTrue(history.accept(AcpSessionState(pane: 7, agent: "claude", sessionId: "second", closed: true)))
        history.confirmPaneChange(from: "second", to: "second")
        XCTAssertTrue(history.accept(second))
    }

    func testAcpRefreshWaitsForMetadataWhenStreamCaughtUpFirst() throws {
        var history = AcpNoticeHistory()
        let a = AcpSessionState(pane: 7, agent: "pi", sessionId: "a")
        let b = AcpSessionState(pane: 7, agent: "pi", sessionId: "b")
        XCTAssertTrue(history.accept(a))
        XCTAssertTrue(history.accept(b))
        XCTAssertTrue(history.accept(AcpSessionState(pane: 7, agent: "pi", sessionId: "b", closed: true)))
        XCTAssertFalse(history.accept(a))
        history.confirmChange(from: "b", to: "a")
        XCTAssertNil(history.confirmPaneChange(from: "b", to: nil))
        let request = try XCTUnwrap(history.confirmPaneChange(from: nil, to: "a"))
        XCTAssertNil(history.confirmPaneChange(from: "a", to: "a"))
        let snapshot = AcpSessionState(pane: 7, agent: "pi", sessionId: "a", turnId: "live")
        XCTAssertEqual(history.recoveredState(
            for: request, pane: 7, agent: "pi", permission: nil, response: snapshot, error: nil
        ), snapshot)
        XCTAssertNil(history.recoveredState(
            for: request, pane: 7, agent: "pi", permission: nil, response: a, error: nil
        ))
    }

    func testLegacyAcpResumeRequiresPostCloseNoticeAndMatchingPermission() throws {
        let unsupported = #"unknown method "acp.state""#
        func read(_ error: String?, permission: UInt64?, postClose: Bool = true) throws -> AcpSessionState? {
            var history = AcpNoticeHistory()
            let a = AcpSessionState(pane: 7, agent: "pi", sessionId: "a", pendingPermissionId: 8)
            XCTAssertTrue(history.accept(a))
            XCTAssertTrue(history.accept(AcpSessionState(pane: 7, agent: "pi", sessionId: "b")))
            XCTAssertFalse(history.accept(a))
            XCTAssertTrue(history.accept(AcpSessionState(pane: 7, agent: "pi", sessionId: "b", closed: true)))
            if postClose { XCTAssertFalse(history.accept(a)) }
            let request = try XCTUnwrap(history.confirmPaneChange(from: nil, to: "a"))
            return history.recoveredState(
                for: request, pane: 7, agent: "pi", permission: permission, response: nil, error: error
            )
        }
        XCTAssertEqual(try read(unsupported, permission: 8)?.sessionId, "a")
        let remote = "acp.state is for this machine's own clients, not over the tailnet or WireGuard"
        XCTAssertEqual(try read(remote, permission: 8)?.sessionId, "a")
        XCTAssertNil(try read(remote, permission: 8, postClose: false))
        XCTAssertNil(try read(remote, permission: 9))
        XCTAssertNil(try read(remote + " unauthorized", permission: 8))
        XCTAssertNil(try read(unsupported, permission: 8, postClose: false))
        XCTAssertNil(try read(unsupported, permission: 9))
        XCTAssertNil(try read("acp.state is not permitted for this client", permission: 8))
        XCTAssertNil(try read(nil, permission: 8))
    }

    @MainActor
    func testEarlyResumeRefreshNeedsMatchingConnectionAndNoNewerNotice() throws {
        let store = AgentStreamStore.shared
        let host = "acp-early-\(UUID().uuidString)"
        let pane = PaneKey(host, 77)
        let oldRequest = store.requestAsync
        let oldConnection = store.isConnected
        let oldEpoch = store.connectionEpoch
        defer {
            store.clearHost(host)
            store.requestAsync = oldRequest
            store.isConnected = oldConnection
            store.connectionEpoch = oldEpoch
        }
        var epoch = 1
        store.isConnected = { $0 == host }
        store.connectionEpoch = { _ in epoch }
        var reads: [@MainActor @Sendable (Any?) -> Void] = []
        store.requestAsync = { request, target, _, reply in
            XCTAssertEqual(target, host)
            let ext = (request as? [String: Any])?["Ext"] as? [String: Any]
            XCTAssertEqual(ext?["method"] as? String, "acp.state")
            let data = Data((ext?["params"] as? String ?? "").utf8)
            let params = (try? JSONSerialization.jsonObject(with: data)) as? [String: Any]
            XCTAssertEqual(params?["pane"] as? Int, 77)
            XCTAssertEqual(params?["session_id"] as? String, "a")
            reads.append(reply)
        }
        func info(_ id: String?) throws {
            var payload: [String: Any] = ["id": 77, "title": "Claude", "alive": true]
            if let id {
                payload["agent"] = ["kind": "claude", "name": "Claude", "status": "Idle", "session_id": id]
            }
            store.notePaneInfoUpdated(try XCTUnwrap(PaneInfo(json: payload, host: host)))
        }
        func notice(_ id: String, closed: Bool = false, turn: String = "early") {
            store.recordAcpState(host: host, payload: [
                "pane": 77, "agent": "claude", "session_id": id, "closed": closed, "turn_id": turn,
            ])
        }
        func resume(_ from: String) throws {
            try info(from)
            notice(from)
            // High priority notices can overtake both pane updates.
            notice(from, closed: true)
            notice("a")
            XCTAssertNil(store.acpState(for: pane))
            try info(nil)
            try info("a")
            try info("a")
        }
        let reply = ["Text": #"{"pane":77,"agent":"claude","session_id":"a","turn_id":"fresh"}"#]
        try info("a")
        notice("a")
        try resume("b")
        XCTAssertEqual(reads.count, 1)
        try XCTUnwrap(reads.first)(reply)
        XCTAssertEqual(store.acpState(for: pane)?.turnId, "fresh")

        try resume("c")
        notice("a", turn: "newer")
        try XCTUnwrap(reads.last)(reply)
        XCTAssertEqual(store.acpState(for: pane)?.turnId, "newer")

        try resume("d")
        let stale = try XCTUnwrap(reads.last)
        try resume("e")
        stale(reply)
        XCTAssertNil(store.acpState(for: pane))
        epoch += 1
        try XCTUnwrap(reads.last)(reply)
        XCTAssertNil(store.acpState(for: pane))
        XCTAssertEqual(reads.count, 4)

        let oldSchedule = store.scheduleAcpRefresh
        defer { store.scheduleAcpRefresh = oldSchedule }
        var delays: [TimeInterval] = []
        var retries: [@MainActor @Sendable () -> Void] = []
        store.scheduleAcpRefresh = { delay, action in
            delays.append(delay)
            retries.append(action)
        }
        let timeout = ["error": "thurmd did not answer in time"]
        try resume("timeout")
        let first = try XCTUnwrap(reads.last)
        first(timeout)
        XCTAssertEqual(reads.count, 5)
        XCTAssertEqual(delays, [0.25])
        try XCTUnwrap(retries.popLast())()
        XCTAssertEqual(reads.count, 6)
        first(reply)
        XCTAssertNil(store.acpState(for: pane))
        try XCTUnwrap(reads.last)(reply)
        XCTAssertEqual(store.acpState(for: pane)?.turnId, "fresh")

        try resume("bounded")
        try XCTUnwrap(reads.last)(nil)
        try XCTUnwrap(retries.popLast())()
        try XCTUnwrap(reads.last)(timeout)
        try XCTUnwrap(retries.popLast())()
        try XCTUnwrap(reads.last)(timeout)
        try info("a")
        XCTAssertTrue(retries.isEmpty)
        XCTAssertEqual(delays, [0.25, 0.25, 1])
        XCTAssertEqual(reads.count, 9)

        try resume("denied")
        try XCTUnwrap(reads.last)(["error": "acp.state is not permitted for this client"])
        XCTAssertTrue(retries.isEmpty)
        XCTAssertNil(store.acpState(for: pane))

        try resume("newer-notice")
        try XCTUnwrap(reads.last)(timeout)
        notice("a", turn: "recent")
        try XCTUnwrap(retries.popLast())()
        XCTAssertEqual(reads.count, 11)
        XCTAssertEqual(store.acpState(for: pane)?.turnId, "recent")

        try resume("reconnected")
        try XCTUnwrap(reads.last)(timeout)
        epoch += 1
        try XCTUnwrap(retries.popLast())()
        XCTAssertEqual(reads.count, 12)
        XCTAssertNil(store.acpState(for: pane))
    }

    @MainActor
    func testAcpResumeAfterAgentlessPaneWithoutTranscript() throws {
        let store = AgentStreamStore.shared
        let host = "acp-resume-\(UUID().uuidString)"
        let pane = PaneKey(host, 77)
        defer { store.clearHost(host) }
        func info(_ id: String?) throws {
            var payload: [String: Any] = ["id": 77, "title": "Claude", "alive": true]
            if let id {
                payload["agent"] = ["kind": "claude", "name": "Claude", "status": "Idle", "session_id": id]
            }
            store.notePaneInfoUpdated(try XCTUnwrap(PaneInfo(json: payload, host: host)))
        }
        func notice(_ id: String, closed: Bool = false) {
            store.recordAcpState(host: host, payload: [
                "pane": 77, "agent": "claude", "session_id": id, "closed": closed,
            ])
        }
        try info("first")
        notice("first")
        try info("second")
        notice("second")
        // The daemon clears the agent before publishing the matching close.
        try info(nil)
        notice("second", closed: true)
        notice("first")
        notice("second")
        XCTAssertNil(store.acpState(for: pane))
        try info("first")
        notice("first")
        notice("second", closed: true)
        XCTAssertEqual(store.acpState(for: pane)?.sessionId, "first")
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

    @MainActor
    func testPaneAgentStreamMergesAcpDiffToolCallAndResultAcrossSnapshotAndDeltas() {
        let announce = AgentItem(
            seq: 1,
            kind: .toolCall(callId: "tc-1", name: "edit", summary: "Edit main.rs", detail: nil, isDiff: false)
        )
        let diff = AgentItem(
            seq: 2,
            kind: .toolCall(callId: "tc-1", name: "edit", summary: "Edit main.rs", detail: "--- a\n+++ a\n-old\n+new", isDiff: true)
        )
        let result = AgentItem(
            seq: 3,
            kind: .toolResult(callId: "tc-1", name: "edit", output: "ok", isError: false, truncated: false)
        )

        // Snapshot path
        let snapStream = PaneAgentStream()
        _ = snapStream.applySnapshot(
            AgentStreamSnapshot(
                pane: 1,
                supported: true,
                agentKind: "claude",
                sessionId: "s-1",
                items: [announce, diff, result],
                hasMore: false,
                totalItems: 3
            ),
            prepend: false
        )
        let snapTools = snapStream.timeline.compactMap { entry -> AgentToolRun? in
            if case .tool(let run) = entry { return run }
            return nil
        }
        XCTAssertEqual(snapTools.count, 1)
        XCTAssertTrue(snapTools[0].completed)
        XCTAssertTrue(snapTools[0].isDiff)
        XCTAssertEqual(snapTools[0].detail, "--- a\n+++ a\n-old\n+new")
        XCTAssertEqual(snapTools[0].output, "ok")

        let snapActivity = snapStream.displayItems.compactMap { item -> [AgentToolRun]? in
            if case .activity(let group) = item {
                return group.steps.compactMap { step -> AgentToolRun? in
                    if case .tool(let run) = step { return run }
                    return nil
                }
            }
            return nil
        }.flatMap { $0 }
        XCTAssertEqual(snapActivity.count, 1)
        XCTAssertTrue(snapActivity[0].completed)
        XCTAssertTrue(snapActivity[0].isDiff)

        // Delta path
        let deltaStream = PaneAgentStream()
        deltaStream.applyDelta(AgentStreamDelta(
            pane: 1, supported: true, agentKind: "claude", sessionId: "s-1", reset: true, items: [announce], hasMore: false, totalItems: 1
        ))
        deltaStream.applyDelta(AgentStreamDelta(
            pane: 1, supported: true, agentKind: "claude", sessionId: "s-1", reset: false, items: [diff], hasMore: false, totalItems: 2
        ))
        deltaStream.applyDelta(AgentStreamDelta(
            pane: 1, supported: true, agentKind: "claude", sessionId: "s-1", reset: false, items: [result], hasMore: false, totalItems: 3
        ))
        let deltaTools = deltaStream.displayItems.compactMap { item -> [AgentToolRun]? in
            if case .activity(let group) = item {
                return group.steps.compactMap { step -> AgentToolRun? in
                    if case .tool(let run) = step { return run }
                    return nil
                }
            }
            return nil
        }.flatMap { $0 }
        XCTAssertEqual(deltaTools.count, 1)
        XCTAssertTrue(deltaTools[0].completed)
        XCTAssertTrue(deltaTools[0].isDiff)
        XCTAssertEqual(deltaTools[0].detail, "--- a\n+++ a\n-old\n+new")
        XCTAssertEqual(deltaTools[0].output, "ok")
    }

    @MainActor
    func testFailedAcpSendPreservesTextAndAttachmentsAfterSubsequentSend() {
        let draft = ComposerDraftState()
        let att = AgentPendingAttachment(
            id: UUID(),
            filename: "pic.png",
            mimeType: "image/png",
            localURL: URL(fileURLWithPath: "/tmp/pic.png"),
            byteCount: 12
        )
        draft.draftText = "first"
        draft.attachments = [att]
        draft.clearDraft()
        let firstGen = draft.generation
        let firstClearGen = draft.clearGeneration

        // Second submission advances generation before the first fails, without bumping clearGeneration.
        draft.draftText = "second"
        draft.clearDraft()
        XCTAssertNotEqual(draft.generation, firstGen)
        XCTAssertEqual(draft.clearGeneration, firstClearGen)

        draft.restoreOrRecoverFailedAcpSend(
            text: "first",
            attachments: [att],
            errorMessage: "queue full",
            expectedGeneration: firstGen,
            expectedClearGeneration: firstClearGen
        )
        XCTAssertEqual(draft.composerBannerError, "queue full")
        XCTAssertEqual(draft.unconfirmedPromptRecoveries.count, 1)
        XCTAssertEqual(draft.unconfirmedPromptRecoveries[0].prompt, "first")
        XCTAssertEqual(draft.unconfirmedPromptRecoveries[0].attachments, [att])

        draft.loadUnconfirmedPromptRecovery(id: draft.unconfirmedPromptRecoveries[0].id)
        XCTAssertEqual(draft.draftText, "first")
        XCTAssertEqual(draft.attachments, [att])
    }

    @MainActor
    func testFailedAcpSendSkippedAfterFullIdentityClear() {
        let draft = ComposerDraftState()
        let att = AgentPendingAttachment(
            id: UUID(),
            filename: "secret.txt",
            mimeType: "text/plain",
            localURL: URL(fileURLWithPath: "/tmp/secret.txt"),
            byteCount: 8
        )
        draft.draftText = "old session prompt"
        draft.attachments = [att]
        draft.clearDraft()
        let firstGen = draft.generation
        let firstClearGen = draft.clearGeneration

        // Pane switched to a replacement session: full clear bumps clearGeneration.
        draft.clear()
        XCTAssertNotEqual(draft.clearGeneration, firstClearGen)

        draft.restoreOrRecoverFailedAcpSend(
            text: "old session prompt",
            attachments: [att],
            errorMessage: "failed",
            expectedGeneration: firstGen,
            expectedClearGeneration: firstClearGen
        )
        XCTAssertEqual(draft.draftText, "")
        XCTAssertTrue(draft.attachments.isEmpty)
        XCTAssertNil(draft.composerBannerError)
        XCTAssertTrue(draft.unconfirmedPromptRecoveries.isEmpty)
    }

    @MainActor
    func testAcpPaneOpensInChatIndependentlyOfDefaultViewAndAllowlist() {
        let store = AgentStreamStore.shared
        let manager = SessionManager.shared
        let host = "acp-open-test-\(UUID().uuidString)"
        let copilotPane = PaneKey(host, 101)
        let customPane = PaneKey(host, 102)
        let prevChecker = manager.agentStreamCapabilityChecker
        manager.agentStreamCapabilityChecker = { $0 == host }
        defer {
            manager.agentStreamCapabilityChecker = prevChecker
            manager.panes.removeValue(forKey: copilotPane)
            manager.panes.removeValue(forKey: customPane)
            store.clearHost(host)
        }

        XCTAssertTrue(TabContentView.shouldAutoActivateChat(
            hasAcpSession: true,
            defaultView: .terminal,
            supportsChat: true,
            explicitTerminal: false,
            alreadyChat: false
        ))
        XCTAssertFalse(TabContentView.shouldAutoActivateChat(
            hasAcpSession: true,
            defaultView: .terminal,
            supportsChat: true,
            explicitTerminal: true,
            alreadyChat: false
        ))
        XCTAssertFalse(TabContentView.shouldAutoActivateChat(
            hasAcpSession: false,
            defaultView: .terminal,
            supportsChat: true,
            explicitTerminal: false,
            alreadyChat: false
        ))

        store.recordAcpState(host: host, payload: [
            "pane": 101,
            "agent": "copilot",
            "session_id": "s-cop",
        ])
        store.recordAcpState(host: host, payload: [
            "pane": 102,
            "agent": "my-custom-acp",
            "session_id": "s-cust",
        ])
        XCTAssertTrue(manager.canOpenChat(for: copilotPane))
        XCTAssertTrue(manager.supportsAgentChat(for: copilotPane))
        XCTAssertTrue(manager.canOpenChat(for: customPane))
        XCTAssertTrue(manager.supportsAgentChat(for: customPane))
    }

    @MainActor
    func testRewindRecoverySurvivesBranchIdentityUpdateAndClearsOnReplacement() throws {
        let store = AgentStreamStore.shared
        let host = "acp-rewind-identity-\(UUID().uuidString)"
        let pane = PaneKey(host, 201)
        defer { store.clearPane(pane) }

        func makeInfo(kind: String, sessionId: String) -> PaneInfo {
            PaneInfo(
                json: [
                    "id": 201,
                    "title": "Claude",
                    "alive": true,
                    "agent": [
                        "name": "Claude",
                        "kind": kind,
                        "status": "Idle",
                        "session_id": sessionId,
                    ],
                ],
                host: host
            )!
        }

        // Seed initial ACP session and draft.
        store.recordAcpState(host: host, payload: [
            "pane": 201,
            "agent": "claude",
            "session_id": "s-1",
            "supports_fork": true,
            "supports_message_cut": true,
        ])
        let draft = store.terminalComposerDraft(for: pane)
        store.notePaneInfoUpdated(makeInfo(kind: "claude", sessionId: "s-1"))
        draft.draftText = "edited draft"

        // Case 1: Rewind RPC finishes before the forked branch PaneInfo arrives.
        let token1 = try XCTUnwrap(store.beginPendingRewind(for: pane))
        store.finishPendingRewind(for: pane, token: token1, branchSessionId: "s-1-forked", succeeded: true)
        draft.appendUnconfirmedPromptRecovery(
            prompt: "previous prompt",
            reason: "Rewound session while your draft changed.",
            allowLoadIntoDraft: true
        )
        store.notePaneInfoUpdated(makeInfo(kind: "claude", sessionId: "s-1-forked"))
        XCTAssertEqual(draft.draftText, "edited draft")
        XCTAssertEqual(draft.unconfirmedPromptRecoveries.count, 1)
        XCTAssertEqual(draft.unconfirmedPromptRecoveries[0].prompt, "previous prompt")

        // Case 2: Forked branch PaneInfo arrives while rewind RPC is still in flight.
        let token2 = try XCTUnwrap(store.beginPendingRewind(for: pane))
        store.notePaneInfoUpdated(makeInfo(kind: "claude", sessionId: "s-1-forked-2"))
        store.finishPendingRewind(for: pane, token: token2, branchSessionId: "s-1-forked-2", succeeded: true)
        XCTAssertEqual(draft.draftText, "edited draft")
        XCTAssertEqual(draft.unconfirmedPromptRecoveries.count, 1)

        // Case 3: A genuinely different replacement session clears both draft and recovery.
        store.recordAcpState(host: host, payload: [
            "pane": 201,
            "agent": "claude",
            "closed": true,
        ])
        store.notePaneInfoUpdated(makeInfo(kind: "claude", sessionId: "s-2-replacement"))
        XCTAssertEqual(draft.draftText, "")
        XCTAssertTrue(draft.unconfirmedPromptRecoveries.isEmpty)

        // Case 4: Failed rewind after a tentative session change clears draft and recovery.
        draft.draftText = "stale draft"
        draft.appendUnconfirmedPromptRecovery(
            prompt: "stale recovery",
            reason: "test",
            allowLoadIntoDraft: true
        )
        let token4 = try XCTUnwrap(store.beginPendingRewind(for: pane))
        store.notePaneInfoUpdated(makeInfo(kind: "claude", sessionId: "s-unexpected"))
        store.finishPendingRewind(for: pane, token: token4, branchSessionId: nil, succeeded: false)
        XCTAssertEqual(draft.draftText, "")
        XCTAssertTrue(draft.unconfirmedPromptRecoveries.isEmpty)
    }

    @MainActor
    func testSecondConcurrentRewindRejectedWithoutClearingFirstPendingRecord() throws {
        let store = AgentStreamStore.shared
        let host = "acp-rewind-concurrent-\(UUID().uuidString)"
        let pane = PaneKey(host, 202)
        defer { store.clearPane(pane) }

        func makeInfo(kind: String, sessionId: String) -> PaneInfo {
            PaneInfo(
                json: [
                    "id": 202,
                    "title": "Claude",
                    "alive": true,
                    "agent": [
                        "name": "Claude",
                        "kind": kind,
                        "status": "Idle",
                        "session_id": sessionId,
                    ],
                ],
                host: host
            )!
        }

        store.recordAcpState(host: host, payload: [
            "pane": 202,
            "agent": "claude",
            "session_id": "s-1",
            "supports_fork": true,
            "supports_message_cut": true,
        ])
        let draft = store.terminalComposerDraft(for: pane)
        store.notePaneInfoUpdated(makeInfo(kind: "claude", sessionId: "s-1"))
        draft.draftText = "edited draft"
        draft.appendUnconfirmedPromptRecovery(
            prompt: "previous prompt",
            reason: "Rewound session while your draft changed.",
            allowLoadIntoDraft: true
        )

        let firstToken = try XCTUnwrap(store.beginPendingRewind(for: pane))
        XCTAssertTrue(store.hasPendingRewindInFlight(for: pane))
        XCTAssertNil(store.beginPendingRewind(for: pane))

        var secondError: String?
        store.rewindAcpSession(pane: pane, messageId: "m-2") { err in
            secondError = err
        }
        XCTAssertNotNil(secondError)
        XCTAssertTrue(store.hasPendingRewindInFlight(for: pane))

        // A mismatched token cannot modify or clear the first rewind's pending record.
        store.finishPendingRewind(
            for: pane,
            token: firstToken &+ 1,
            branchSessionId: nil,
            succeeded: false
        )
        XCTAssertTrue(store.hasPendingRewindInFlight(for: pane))

        // First rewind's branch PaneInfo preserves both the edited draft and rewind recovery.
        store.notePaneInfoUpdated(makeInfo(kind: "claude", sessionId: "s-1-forked"))
        XCTAssertEqual(draft.draftText, "edited draft")
        XCTAssertEqual(draft.unconfirmedPromptRecoveries.count, 1)
        XCTAssertEqual(draft.unconfirmedPromptRecoveries[0].prompt, "previous prompt")

        store.finishPendingRewind(
            for: pane,
            token: firstToken,
            branchSessionId: "s-1-forked",
            succeeded: true
        )
        XCTAssertFalse(store.hasPendingRewindInFlight(for: pane))
        XCTAssertEqual(draft.draftText, "edited draft")
        XCTAssertEqual(draft.unconfirmedPromptRecoveries.count, 1)
    }
}
