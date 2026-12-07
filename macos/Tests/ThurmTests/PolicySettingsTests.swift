import AppKit
import UserNotifications
import XCTest
@testable import Thurm

@MainActor
final class PolicySettingsTests: XCTestCase {
    private var savedWorkspaces: [Workspace] = []
    private var savedPanes: [PaneKey: PaneInfo] = [:]
    private var savedConfig = AppConfig()
    private var savedOnPostForTesting: ((PaneKey, String, String, String, UInt64?) -> Void)?
    private var savedOnPostEscalatedForTesting: ((PaneKey, String, String, String, UInt64?, Bool) -> Void)?

    override func setUp() async throws {
        try await super.setUp()
        _ = NSApplication.shared
        let manager = SessionManager.shared
        savedWorkspaces = manager.workspaces
        savedPanes = manager.panes
        savedConfig = manager.config
        savedOnPostForTesting = Notifications.shared.onPostForTesting
        savedOnPostEscalatedForTesting = Notifications.shared.onPostEscalatedForTesting
        manager.config = AppConfig()
        manager.config.notificationsEnabled = true
        manager.workspaces = []
        manager.panes = [:]
        Notifications.shared.onPostForTesting = nil
        Notifications.shared.onPostEscalatedForTesting = nil
        PendingPermissionStore.shared.evictHost(localHost)
        PolicyAuditFeedStore.shared.resetForTesting()
    }

    override func tearDown() async throws {
        let manager = SessionManager.shared
        Notifications.shared.onPostForTesting = savedOnPostForTesting
        Notifications.shared.onPostEscalatedForTesting = savedOnPostEscalatedForTesting
        PendingPermissionStore.shared.evictHost(localHost)
        PolicyAuditFeedStore.shared.resetForTesting()
        for c in manager.liveControllers {
            c.closingWithoutConfirmation = true
            c.window?.close()
        }
        manager.config = savedConfig
        manager.workspaces = savedWorkspaces
        manager.panes = savedPanes
        try await super.tearDown()
    }

    // MARK: - Notifications & Router Escalation

    func testEscalatedNotificationUsesTimeSensitiveAndPreservesOnPostForTesting() {
        let pane = PaneKey.local(42)

        let regular = Notifications.makeNotificationContent(
            pane: pane,
            title: "Claude",
            body: "Bash: ls",
            sound: "default",
            permission: 7,
            escalated: false,
            policyRule: nil
        )
        XCTAssertEqual(regular.content.interruptionLevel, .active)
        XCTAssertNil(regular.content.userInfo[Notifications.escalatedKey])
        XCTAssertNotNil(regular.content.sound)

        let escalated = Notifications.makeNotificationContent(
            pane: pane,
            title: "Claude",
            body: "Bash: rm -rf /tmp/x",
            sound: "default",
            permission: 8,
            escalated: true,
            policyRule: "escalate-destructive"
        )
        XCTAssertEqual(escalated.content.interruptionLevel, .timeSensitive)
        XCTAssertEqual(escalated.content.userInfo[Notifications.escalatedKey] as? Bool, true)
        XCTAssertEqual(escalated.content.userInfo[Notifications.policyRuleKey] as? String, "escalate-destructive")
        XCTAssertNotNil(escalated.content.sound)

        // Explicit "none" remains silent even when escalated; empty defaults to audible .default.
        let silentEscalated = Notifications.makeNotificationContent(
            pane: pane, title: "Claude", body: "Ask", sound: "none", permission: 9, escalated: true
        )
        XCTAssertNil(silentEscalated.content.sound)
        XCTAssertEqual(silentEscalated.content.interruptionLevel, .timeSensitive)

        let emptySoundEscalated = Notifications.makeNotificationContent(
            pane: pane, title: "Claude", body: "Ask", sound: "", permission: 10, escalated: true
        )
        XCTAssertNotNil(emptySoundEscalated.content.sound)

        // Both legacy 5-arg and additive 6-arg test hooks fire cleanly.
        var legacyCalls: [(PaneKey, String, UInt64?)] = []
        var escalatedCalls: [(PaneKey, UInt64?, Bool)] = []
        Notifications.shared.onPostForTesting = { key, title, _, _, perm in
            legacyCalls.append((key, title, perm))
        }
        Notifications.shared.onPostEscalatedForTesting = { key, _, _, _, perm, esc in
            escalatedCalls.append((key, perm, esc))
        }
        Notifications.shared.post(
            pane: pane,
            title: "Claude",
            body: "Bash: rm -rf /",
            sound: "default",
            permission: 11,
            escalated: true,
            policyRule: "escalate-rm"
        )
        XCTAssertEqual(legacyCalls.count, 1)
        XCTAssertEqual(legacyCalls[0].0, pane)
        XCTAssertEqual(legacyCalls[0].2, 11)
        XCTAssertEqual(escalatedCalls.count, 1)
        XCTAssertEqual(escalatedCalls[0].1, 11)
        XCTAssertTrue(escalatedCalls[0].2)
    }

    func testSessionEventRouterForwardsEscalatedAndPreservesVerbatimRequest() {
        let pane = PaneKey.local(55)
        var captured: [(PaneKey, UInt64?, Bool)] = []
        Notifications.shared.onPostEscalatedForTesting = { key, _, _, _, perm, esc in
            captured.append((key, perm, esc))
        }

        // Unfocused pane ensures SessionNotificationPolicy.shouldPostNotification passes.
        SessionManager.shared.coreDidReceiveEvent(
            "Notify",
            payload: [
                "pane": UInt64(55),
                "title": "Claude Code",
                "body": "Run dangerous command",
                "permission": UInt64(901),
                "sound": "default",
                "request": "Bash: rm -rf /tmp/foo",
                "escalated": true,
                "policy_rule": "escalate-rm",
            ],
            host: localHost
        )

        XCTAssertEqual(captured.count, 1)
        XCTAssertEqual(captured[0].0, pane)
        XCTAssertEqual(captured[0].1, 901)
        XCTAssertTrue(captured[0].2)

        // THURM-116 verbatimRequest preservation remains intact.
        let stored = PendingPermissionStore.shared.prompts[pane]
        XCTAssertEqual(stored?.id, 901)
        XCTAssertEqual(stored?.verbatimRequest, "Bash: rm -rf /tmp/foo")

        // Legacy NotifyPrompt without `escalated` defaults to false.
        SessionManager.shared.coreDidReceiveEvent(
            "Notify",
            payload: [
                "pane": UInt64(55),
                "title": "Claude Code",
                "body": "Read file",
                "permission": UInt64(902),
                "sound": "default",
                "request": "Read: README.md",
            ],
            host: localHost
        )
        XCTAssertEqual(captured.count, 2)
        XCTAssertFalse(captured[1].2)
        XCTAssertEqual(PendingPermissionStore.shared.prompts[pane]?.verbatimRequest, "Read: README.md")
    }

    func testSessionEventRouterRoutesLocalPolicyAuditAddedOnly() {
        let feed = PolicyAuditFeedStore.shared
        let initialCount = feed.entries.count
        let uniqueId = UInt64(9_000_001)

        // Remote host PolicyAuditAdded must be ignored.
        SessionManager.shared.coreDidReceiveEvent(
            "PolicyAuditAdded",
            payload: [
                "id": uniqueId,
                "timestamp_ms": UInt64(1_700_000_000_000),
                "pane": UInt64(3),
                "agent": "claude",
                "decision": "deny",
                "escalated": false,
            ],
            host: "remote-box"
        )
        XCTAssertEqual(feed.entries.count, initialCount)

        SessionManager.shared.coreDidReceiveEvent(
            "PolicyAuditAdded",
            payload: [
                "id": uniqueId,
                "timestamp_ms": UInt64(1_700_000_000_000),
                "pane": UInt64(3),
                "agent": "claude",
                "tool": "Bash",
                "verbatim_request": "Bash: rm -rf /",
                "decision": "escalate",
                "rule_name": "escalate-rm",
                "escalated": true,
            ],
            host: localHost
        )
        XCTAssertTrue(feed.entries.contains { $0.id == uniqueId && $0.decision == .escalate && $0.escalated })
    }

    // MARK: - Policy Snapshot, Validation & Floor Enforcement

    func testSnapshotDecodesFloorAndSettingGroupsSplitPolicy() throws {
        let json = """
        {
          "default": "escalate",
          "audit_enabled": true,
          "audit_max_entries": 500,
          "source": "overlay",
          "locked_default": "escalate",
          "file_deny_rules": [
            {
              "name": "block-sudo",
              "action": "deny",
              "agents": [],
              "tools": ["Bash"],
              "command_glob": "sudo *",
              "command_regex": null,
              "path_glob": null,
              "workspace": null,
              "repo": null,
              "within_repo": null,
              "allow_outside_repo": false,
              "allow_shell_operators": false,
              "allow_destructive": false
            }
          ],
          "rules": [
            {
              "name": "allow-tests",
              "action": "allow",
              "agents": ["claude"],
              "tools": ["Bash"],
              "command_glob": "cargo test*",
              "command_regex": null,
              "path_glob": null,
              "workspace": "dev",
              "repo": null,
              "within_repo": true,
              "allow_outside_repo": false,
              "allow_shell_operators": false,
              "allow_destructive": false
            }
          ]
        }
        """
        let snap = try XCTUnwrap(AgentPolicySnapshot(jsonString: json))
        XCTAssertEqual(snap.defaultAction, .escalate)
        XCTAssertEqual(snap.auditMaxEntries, 500)
        XCTAssertEqual(snap.lockedDefault, .escalate)
        XCTAssertFalse(snap.isDefaultAllowed(.ask))
        XCTAssertTrue(snap.isDefaultAllowed(.escalate))
        XCTAssertTrue(snap.isDefaultAllowed(.deny))
        XCTAssertEqual(snap.allowedDefaults, [.escalate, .deny])
        XCTAssertEqual(snap.fileDenyRules.count, 1)
        XCTAssertEqual(snap.fileDenyRules[0].name, "block-sudo")
        XCTAssertEqual(snap.rules.count, 1)
        XCTAssertEqual(snap.rules[0].name, "allow-tests")

        // SettingGroups splits agents.policy.* into "Permission Policy".
        let items = [
            SettingItem(json: ["key": "agents.detect", "section": "agents", "label": "Detect", "kind": "bool",
                               "value": true, "default": true, "source": "default", "doc": ""])!,
            SettingItem(json: ["key": "agents.policy.default", "section": "agents", "label": "Policy default", "kind": "enum",
                               "value": "ask", "default": "ask", "source": "default", "doc": "", "options": ["ask", "escalate", "deny"]])!,
            SettingItem(json: ["key": "agents.policy.rules", "section": "agents", "label": "Rules", "kind": "table",
                               "value": [], "default": [], "source": "default", "doc": ""])!,
        ]
        let groups = SettingGroups.split(items)
        XCTAssertEqual(groups.map(\.heading), [nil, "Permission Policy"])
        XCTAssertEqual(groups[0].items.map(\.key), ["agents.detect"])
        XCTAssertEqual(groups[1].items.map(\.key), ["agents.policy.default", "agents.policy.rules"])
    }

    func testPolicyValidationRejectsInvalidAndFloorRelaxingConfigs() {
        // Missing selectors
        XCTAssertNotNil(AgentPolicyValidation.validateRule(AgentPolicyRule(name: "empty", action: .allow), index: 0))

        // Contradictory within_repo + allow_outside_repo
        XCTAssertNotNil(AgentPolicyValidation.validateRule(
            AgentPolicyRule(name: "bad-scope", action: .allow, tools: ["Edit"], withinRepo: true, allowOutsideRepo: true),
            index: 0
        ))

        // Control chars in name
        XCTAssertNotNil(AgentPolicyValidation.validateRule(
            AgentPolicyRule(name: "bad\nname", action: .deny, tools: ["Bash"]),
            index: 0
        ))

        // Overlong name (> 128 bytes)
        XCTAssertNotNil(AgentPolicyValidation.validateRule(
            AgentPolicyRule(name: String(repeating: "a", count: 129), action: .deny, tools: ["Bash"]),
            index: 0
        ))

        // Rust `regex` named capture group `(?P<name>...)` passes Swift preflight (not rejected by ICU).
        XCTAssertNil(AgentPolicyValidation.validateRule(
            AgentPolicyRule(name: "rust-named-group", action: .allow, commandRegex: #"(?P<cmd>cargo test)"#),
            index: 0
        ))

        // Empty, overlong (> 512 bytes), or NUL-containing regex fails Swift preflight.
        XCTAssertNotNil(AgentPolicyValidation.validateRule(
            AgentPolicyRule(name: "empty-regex", action: .allow, commandRegex: ""),
            index: 0
        ))
        XCTAssertNotNil(AgentPolicyValidation.validateRule(
            AgentPolicyRule(name: "long-regex", action: .allow, commandRegex: String(repeating: "a", count: 513)),
            index: 0
        ))
        XCTAssertNotNil(AgentPolicyValidation.validateRule(
            AgentPolicyRule(name: "nul-regex", action: .allow, commandRegex: "abc\0def"),
            index: 0
        ))

        // Unbalanced glob braces & excessive nesting
        XCTAssertNotNil(AgentPolicyValidation.validateRule(
            AgentPolicyRule(name: "bad-glob", action: .allow, commandGlob: "cargo {test"),
            index: 0
        ))
        XCTAssertNotNil(AgentPolicyValidation.validateRule(
            AgentPolicyRule(name: "deep-glob", action: .allow, commandGlob: "{{{{{{{{{a}}}}}}}}}"),
            index: 0
        ))

        // Valid rule passes
        let validRule = AgentPolicyRule(
            name: "allow-cargo",
            action: .allow,
            agents: ["claude"],
            tools: ["Bash"],
            commandGlob: "cargo {test,check}*"
        )
        XCTAssertNil(AgentPolicyValidation.validateRule(validRule, index: 0))

        // Floor enforcement & retention bounds & rule count cap
        XCTAssertNotNil(AgentPolicyValidation.validateSave(
            defaultAction: .ask,
            auditEnabled: true,
            auditMaxEntries: 1000,
            rules: [],
            lockedDefault: .escalate,
            fileDenyRuleCount: 0
        ))
        XCTAssertNotNil(AgentPolicyValidation.validateSave(
            defaultAction: .escalate,
            auditEnabled: true,
            auditMaxEntries: 5,
            rules: [],
            lockedDefault: .escalate,
            fileDenyRuleCount: 0
        ))
        XCTAssertNotNil(AgentPolicyValidation.validateSave(
            defaultAction: .deny,
            auditEnabled: true,
            auditMaxEntries: 10_001,
            rules: [],
            lockedDefault: nil,
            fileDenyRuleCount: 0
        ))
        XCTAssertNotNil(AgentPolicyValidation.validateSave(
            defaultAction: .ask,
            auditEnabled: true,
            auditMaxEntries: 1000,
            rules: Array(repeating: validRule, count: 255),
            lockedDefault: nil,
            fileDenyRuleCount: 2
        ))
        XCTAssertNil(AgentPolicyValidation.validateSave(
            defaultAction: .escalate,
            auditEnabled: true,
            auditMaxEntries: 1000,
            rules: [validRule],
            lockedDefault: .escalate,
            fileDenyRuleCount: 1
        ))
    }

    func testViewModelPreventsInvalidSavesAndSupportsReordering() {
        var savedPayloads: [AgentPolicySavePayload] = []
        let initial = AgentPolicySnapshot(
            defaultAction: .escalate,
            auditEnabled: true,
            auditMaxEntries: 500,
            source: "overlay",
            lockedDefault: .escalate,
            fileDenyRules: [AgentPolicyRule(name: "floor-deny", action: .deny, tools: ["Bash"], commandGlob: "rm -rf /*")],
            rules: [
                AgentPolicyRule(name: "r1", action: .allow, tools: ["Read"], pathGlob: "src/**"),
                AgentPolicyRule(name: "r2", action: .ask, tools: ["Bash"], commandGlob: "git push*"),
            ]
        )
        let vm = PolicySettingsViewModel(
            loadPolicyAsync: { completion in completion(initial) },
            savePolicyAsync: { payload, completion in
                savedPayloads.append(payload)
                completion(nil)
            }
        )
        vm.reload()
        XCTAssertEqual(vm.editableRules.map(\.name), ["r1", "r2"])

        // Floor violation must be blocked client-side before hitting savePolicyAsync.
        var floorErr: String?
        vm.setDefaultAction(.ask) { floorErr = $0 }
        XCTAssertNotNil(floorErr)
        XCTAssertEqual(vm.defaultAction, .escalate)
        XCTAssertTrue(savedPayloads.isEmpty)

        // Invalid rule must be blocked client-side.
        var ruleErr: String?
        vm.addRule(AgentPolicyRule(name: "bad", action: .allow)) { ruleErr = $0 }
        XCTAssertNotNil(ruleErr)
        XCTAssertTrue(savedPayloads.isEmpty)

        // Moving rule up saves new order cleanly.
        var moveErr: String?
        vm.moveRule(from: 1, to: 0) { moveErr = $0 }
        XCTAssertNil(moveErr)
        XCTAssertEqual(savedPayloads.count, 1)
        XCTAssertEqual(savedPayloads[0].rules.map(\.name), ["r2", "r1"])
    }

    func testFFIPolicyFunctionsRejectInvalidPayloads() throws {
        // Read returns valid JSON decodable by AgentPolicySnapshot (even if no config file exists, defaults apply).
        let raw = try XCTUnwrap(Core.readAgentPolicyJSONRaw())
        XCTAssertNotNil(AgentPolicySnapshot(jsonString: raw))

        // Invalid JSON, global default = "allow", and invalid Rust regex / lookaround are rejected by FFI.
        XCTAssertNotNil(Core.saveAgentPolicyJSONRaw("not json"))
        XCTAssertNotNil(Core.saveAgentPolicyJSONRaw(#"{"default":"allow","audit_enabled":true,"audit_max_entries":1000,"rules":[]}"#))
        XCTAssertNotNil(Core.saveAgentPolicyJSONRaw(#"{"default":"ask","audit_enabled":true,"audit_max_entries":0,"rules":[]}"#))
        XCTAssertNotNil(Core.saveAgentPolicyJSONRaw(#"{"default":"ask","audit_enabled":true,"audit_max_entries":1000,"rules":[{"name":"bad","action":"allow","command_regex":"(unclosed"}]}"#))
        let lookaroundErr = Core.saveAgentPolicyJSONRaw(#"{"default":"ask","audit_enabled":true,"audit_max_entries":1000,"rules":[{"name":"lookaround","action":"allow","command_regex":"foo(?=bar)"}]}"#)
        XCTAssertNotNil(lookaroundErr)
    }

    // MARK: - Audit Decoding, Sanitization & Feed Store

    func testAuditSanitizationAndReplyClassification() throws {
        let dirty = "Bash:\u{001B}[31mrm\t-rf\n/tmp\u{007F}\u{009B}x"
        let clean = PolicyAuditTextSanitizer.sanitize(dirty)
        XCTAssertFalse(clean.unicodeScalars.contains { $0.value <= 0x1F || $0.value == 0x7F || ($0.value >= 0x80 && $0.value <= 0x9F) })
        XCTAssertEqual(clean, "Bash:[31mrm -rf /tmpx")

        let reply: Any = [
            "PolicyAudit": [
                [
                    "id": UInt64(12),
                    "timestamp_ms": UInt64(1_700_000_000_500),
                    "pane": UInt64(7),
                    "agent": "claude",
                    "workspace": "main",
                    "repo_root": "/tmp/repo",
                    "tool": "Bash",
                    "verbatim_request": "Bash: git status",
                    "decision": "allow",
                    "rule_name": "allow-git-ro",
                    "safety_override": NSNull(),
                    "escalated": false,
                ] as [String: Any],
            ],
        ]
        let entries = try Core.classifyPolicyAuditReply(reply).get()
        XCTAssertEqual(entries.count, 1)
        XCTAssertEqual(entries[0].id, 12)
        XCTAssertEqual(entries[0].decision, .allow)
        XCTAssertEqual(entries[0].ruleName, "allow-git-ro")
        XCTAssertFalse(entries[0].escalated)

        switch Core.classifyPolicyAuditReply(["error": "not allowed over the tailnet"]) {
        case .failure(let err):
            XCTAssertTrue(err.message.contains("tailnet"))
        case .success:
            XCTFail("Expected error")
        }

        switch Core.classifyClearPolicyAuditReply("Ok") {
        case .success: break
        case .failure(let err): XCTFail("Unexpected error: \(err.message)")
        }
    }

    func testAuditFeedStoreRefreshLiveEventsFilteringAndClear() {
        var fetchedEntries: [PolicyAuditEntry] = [
            PolicyAuditEntry(id: 1, timestampMs: 1000, pane: 1, agent: "claude", tool: "Read", verbatimRequest: "Read: a.rs", decision: .allow, ruleName: "r1", escalated: false),
            PolicyAuditEntry(id: 2, timestampMs: 2000, pane: 2, agent: "codex", tool: "Bash", verbatimRequest: "Bash: rm -rf /", decision: .escalate, ruleName: "r2", escalated: true),
        ]
        var clearedCount = 0
        let feed = PolicyAuditFeedStore(
            isConnected: { true },
            supportsAgentPolicy: { true },
            fetchAuditRPC: { _, _, completion in completion(.success(fetchedEntries)) },
            clearAuditRPC: { completion in
                clearedCount += 1
                fetchedEntries = []
                completion(.success(()))
            }
        )

        feed.refresh()
        XCTAssertEqual(feed.entries.map(\.id), [2, 1])

        // Live event prepends & deduplicates.
        feed.recordLiveEvent([
            "id": UInt64(3),
            "timestamp_ms": UInt64(3000),
            "pane": UInt64(4),
            "agent": "opencode",
            "tool": "Bash",
            "verbatim_request": "Bash: cargo test",
            "decision": "allow",
            "escalated": false,
        ])
        XCTAssertEqual(feed.entries.map(\.id), [3, 2, 1])

        // Duplicate id updates rather than duplicating.
        feed.recordLiveEvent([
            "id": UInt64(3),
            "timestamp_ms": UInt64(3000),
            "pane": UInt64(4),
            "agent": "opencode",
            "tool": "Bash",
            "verbatim_request": "Bash: cargo test",
            "decision": "deny",
            "escalated": false,
        ])
        XCTAssertEqual(feed.entries.count, 3)
        XCTAssertEqual(feed.entries.first { $0.id == 3 }?.decision, .deny)

        feed.decisionFilter = .escalate
        XCTAssertEqual(feed.filteredEntries.map(\.id), [2])

        feed.decisionFilter = nil
        feed.searchText = "codex"
        XCTAssertEqual(feed.filteredEntries.map(\.id), [2])

        feed.searchText = ""
        feed.clearLog()
        XCTAssertEqual(clearedCount, 1)
        XCTAssertTrue(feed.entries.isEmpty)
    }

    func testAuditFeedStoreConcurrentRefreshAndClearNeverStrandsFlags() {
        var pendingRefresh: (@MainActor @Sendable (Result<[PolicyAuditEntry], PolicyAuditError>) -> Void)?
        var pendingClear: (@MainActor @Sendable (Result<Void, PolicyAuditError>) -> Void)?

        let feed = PolicyAuditFeedStore(
            isConnected: { true },
            supportsAgentPolicy: { true },
            fetchAuditRPC: { _, _, completion in pendingRefresh = completion },
            clearAuditRPC: { completion in pendingClear = completion }
        )

        // Scenario A: refresh starts, then clearLog starts before refresh finishes.
        feed.refresh()
        XCTAssertTrue(feed.isLoading)
        XCTAssertFalse(feed.isClearing)

        feed.clearLog()
        XCTAssertFalse(feed.isLoading, "clearLog must clear isLoading when invalidating pre-clear refresh")
        XCTAssertTrue(feed.isClearing)

        let staleEntry = PolicyAuditEntry(id: 99, timestampMs: 1000, pane: 1, agent: "claude", decision: .allow)
        pendingRefresh?(.success([staleEntry]))
        XCTAssertTrue(feed.entries.isEmpty, "stale pre-clear refresh must not resurrect entries")
        XCTAssertFalse(feed.isLoading)
        XCTAssertTrue(feed.isClearing)

        pendingClear?(.success(()))
        XCTAssertFalse(feed.isLoading)
        XCTAssertFalse(feed.isClearing)
        XCTAssertTrue(feed.entries.isEmpty)

        // Scenario B: clearLog starts, then refresh starts while clear is in flight; neither flag strands.
        pendingRefresh = nil
        pendingClear = nil

        feed.clearLog()
        XCTAssertTrue(feed.isClearing)
        feed.refresh()
        XCTAssertTrue(feed.isClearing)
        XCTAssertTrue(feed.isLoading)

        let freshEntry = PolicyAuditEntry(id: 100, timestampMs: 2000, pane: 2, agent: "codex", decision: .escalate, escalated: true)
        pendingRefresh?(.success([freshEntry]))
        XCTAssertFalse(feed.isLoading)
        XCTAssertTrue(feed.isClearing)

        pendingClear?(.success(()))
        XCTAssertFalse(feed.isLoading)
        XCTAssertFalse(feed.isClearing)
    }
}
