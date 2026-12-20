import AppKit
import XCTest
@testable import Thurm

@MainActor
final class AttentionUXTests: XCTestCase {
    override func setUp() async throws {
        try await super.setUp()
        _ = NSApplication.shared
    }

    private func makePaneInfo(
        host: HostId = localHost,
        id: UInt64,
        alive: Bool = true,
        agentKind: String? = "claude",
        agentName: String = "Claude Code",
        status: String = "NeedsInput",
        permission: UInt64? = nil,
        message: String? = nil,
        blockedKind: String? = nil,
        updatedAtMs: UInt64? = nil,
        statusSinceMs: UInt64? = nil
    ) throws -> PaneInfo {
        var json: [String: Any] = [
            "id": id,
            "cols": 80,
            "rows": 24,
            "alive": alive,
            "title": "pane-\(id)",
        ]
        if let blockedKind {
            json["blocked_kind"] = blockedKind
        }
        if let agentKind {
            var agent: [String: Any] = [
                "kind": agentKind,
                "name": agentName,
                "status": status,
                "turns": 1,
                "hooked": true,
            ]
            if let permission { agent["permission"] = NSNumber(value: permission) }
            if let message { agent["message"] = message }
            if let statusSinceMs { agent["status_since_ms"] = NSNumber(value: statusSinceMs) }
            json["agent"] = agent
        }
        if let updatedAtMs {
            return try XCTUnwrap(PaneInfo(json: ["info": json, "updated_at_ms": NSNumber(value: updatedAtMs)], host: host))
        }
        return try XCTUnwrap(PaneInfo(json: json, host: host))
    }

    private func makeCandidate(
        host: HostId = localHost,
        paneNumber: UInt64,
        kind: WaitingAgentKind,
        promptId: UInt64 = 1,
        statusSinceMs: UInt64? = 1_000,
        detail: String = "Needs input",
        waitingSince: Date,
        isBackground: Bool = true,
        agentName: String = "Claude Code",
        tabTitle: String? = "Tab"
    ) -> WaitingAgentCandidate {
        let key = PaneKey(host, paneNumber)
        let identity: WaitingPromptIdentity
        let prompt: PermissionPrompt?
        switch kind {
        case .permission:
            identity = WaitingPromptIdentity(pane: key, kind: .permission(promptId))
            prompt = PermissionPrompt(
                pane: key,
                id: promptId,
                title: agentName,
                body: detail,
                verbatimRequest: "rm -rf /tmp/test",
                receivedAt: waitingSince
            )
        case .question:
            identity = WaitingPromptIdentity(
                pane: key,
                kind: .question(updatedAtMs: statusSinceMs, detail: detail)
            )
            prompt = nil
        }
        return WaitingAgentCandidate(
            pane: key,
            kind: kind,
            promptIdentity: identity,
            waitingSince: waitingSince,
            isBackground: isBackground,
            prompt: prompt,
            hostLabel: key.isRemote ? host : nil,
            tabTitle: tabTitle,
            agentName: agentName,
            title: agentName,
            detail: detail
        )
    }

    // MARK: - Config Parsing & Clamping

    func testAppConfigParsesAndClampsAttentionUXSettings() {
        let cfg = AppConfig()
        XCTAssertTrue(cfg.bringToMiddle)
        XCTAssertEqual(cfg.bringToMiddlePauseMs, 800)
        XCTAssertTrue(cfg.parkedUrgencySort)

        cfg.apply([
            "config": [
                "agents": [
                    "bring_to_middle": false,
                    "bring_to_middle_pause_ms": NSNumber(value: 50),
                    "parked_urgency_sort": false,
                ],
            ],
        ])
        XCTAssertFalse(cfg.bringToMiddle)
        XCTAssertEqual(cfg.bringToMiddlePauseMs, 200)
        XCTAssertFalse(cfg.parkedUrgencySort)

        cfg.apply([
            "config": [
                "agents": [
                    "bring_to_middle_pause_ms": NSNumber(value: 99999),
                ],
            ],
        ])
        XCTAssertEqual(cfg.bringToMiddlePauseMs, 5000)

        cfg.apply([
            "config": [
                "agents": [
                    "bring_to_middle": true,
                    "bring_to_middle_pause_ms": NSNumber(value: 1400),
                    "parked_urgency_sort": true,
                ],
            ],
        ])
        XCTAssertTrue(cfg.bringToMiddle)
        XCTAssertEqual(cfg.bringToMiddlePauseMs, 1400)
        XCTAssertTrue(cfg.parkedUrgencySort)
    }

    // MARK: - Typing-Pause Gating

    func testTypingPauseHoldsNewCardAndResetsDeadline() {
        var state = BringToMiddleState()
        let config = BringToMiddleConfig(enabled: true, pauseMs: 800)
        let t0 = Date(timeIntervalSince1970: 1000)
        let card = makeCandidate(paneNumber: 1, kind: .permission, waitingSince: t0)

        state.recordUserTyping(at: t0)
        let delay1 = state.reconcile(candidates: [card], now: t0.addingTimeInterval(0.2), config: config)
        XCTAssertTrue(state.stack.isEmpty)
        XCTAssertEqual(state.pending.map(\.pane), [card.pane])
        XCTAssertEqual(try XCTUnwrap(delay1), 0.6, accuracy: 0.001)

        // Another keystroke at t0 + 0.5 resets the deadline to t0 + 1.3.
        state.recordUserTyping(at: t0.addingTimeInterval(0.5))
        let delay2 = state.nextFlushDelay(now: t0.addingTimeInterval(0.8), config: config)
        XCTAssertEqual(try XCTUnwrap(delay2), 0.5, accuracy: 0.001)
        XCTAssertFalse(state.flushPending(now: t0.addingTimeInterval(1.29), config: config))
        XCTAssertTrue(state.stack.isEmpty)

        // Once pause elapses at t0 + 1.3, pending card surfaces cleanly.
        XCTAssertTrue(state.flushPending(now: t0.addingTimeInterval(1.3), config: config))
        XCTAssertEqual(state.stack.map(\.pane), [card.pane])
        XCTAssertTrue(state.pending.isEmpty)
        XCTAssertNil(state.nextFlushDelay(now: t0.addingTimeInterval(1.3), config: config))
    }

    func testTypingDoesNotHideAlreadyVisibleCard() {
        var state = BringToMiddleState()
        let config = BringToMiddleConfig(enabled: true, pauseMs: 800)
        let t0 = Date(timeIntervalSince1970: 1000)
        let card1 = makeCandidate(paneNumber: 1, kind: .permission, waitingSince: t0)
        let card2 = makeCandidate(paneNumber: 2, kind: .question, waitingSince: t0.addingTimeInterval(1))

        state.reconcile(candidates: [card1], now: t0, config: config)
        XCTAssertEqual(state.stack.map(\.pane), [card1.pane])

        state.recordUserTyping(at: t0.addingTimeInterval(2))
        state.reconcile(candidates: [card1, card2], now: t0.addingTimeInterval(2.1), config: config)
        XCTAssertEqual(state.stack.map(\.pane), [card1.pane])
        XCTAssertEqual(state.pending.map(\.pane), [card2.pane])
    }

    // MARK: - Stacking Order & Peeking Card Promotion

    func testStackOrdersPermissionBeforeQuestionThenOldestWaiting() {
        var state = BringToMiddleState()
        let config = BringToMiddleConfig(enabled: true, pauseMs: 800)
        let base = Date(timeIntervalSince1970: 2000)

        let qOld = makeCandidate(paneNumber: 1, kind: .question, waitingSince: base)
        let pNew = makeCandidate(paneNumber: 2, kind: .permission, promptId: 2, waitingSince: base.addingTimeInterval(30))
        let pOld = makeCandidate(paneNumber: 3, kind: .permission, promptId: 1, waitingSince: base.addingTimeInterval(10))
        let qNew = makeCandidate(paneNumber: 4, kind: .question, waitingSince: base.addingTimeInterval(40))

        state.reconcile(candidates: [qNew, pNew, qOld, pOld], now: base.addingTimeInterval(50), config: config)
        XCTAssertEqual(state.stack.map(\.pane), [pOld.pane, pNew.pane, qOld.pane, qNew.pane])

        // Clicking a peeking card promotes it to front and keeps it pinned across refreshes.
        state.promote(pane: qNew.pane)
        XCTAssertEqual(state.frontCard?.pane, qNew.pane)
        state.reconcile(candidates: [qNew, pNew, qOld, pOld], now: base.addingTimeInterval(51), config: config)
        XCTAssertEqual(state.frontCard?.pane, qNew.pane)
        XCTAssertEqual(state.stack.map(\.pane), [qNew.pane, pOld.pane, pNew.pane, qOld.pane])
    }

    // MARK: - Esc Deferral

    func testDeferralSuppressesSamePromptUntilNewPromptIdentityArrives() {
        var state = BringToMiddleState()
        let config = BringToMiddleConfig(enabled: true, pauseMs: 800)
        let t0 = Date(timeIntervalSince1970: 3000)
        let p1 = makeCandidate(paneNumber: 10, kind: .permission, promptId: 1, waitingSince: t0)
        let p2 = makeCandidate(paneNumber: 11, kind: .question, statusSinceMs: 100, detail: "Pick option A/B", waitingSince: t0.addingTimeInterval(2))

        state.reconcile(candidates: [p1, p2], now: t0.addingTimeInterval(3), config: config)
        XCTAssertEqual(state.frontCard?.pane, p1.pane)

        let deferred = state.deferFront()
        XCTAssertEqual(deferred?.pane, p1.pane)
        XCTAssertEqual(state.frontCard?.pane, p2.pane)

        // Same permission id stays suppressed.
        state.reconcile(candidates: [p1, p2], now: t0.addingTimeInterval(4), config: config)
        XCTAssertEqual(state.stack.map(\.pane), [p2.pane])

        // New permission id on the same pane pops back up.
        let p1New = makeCandidate(paneNumber: 10, kind: .permission, promptId: 2, waitingSince: t0.addingTimeInterval(5))
        state.reconcile(candidates: [p1New, p2], now: t0.addingTimeInterval(6), config: config)
        XCTAssertEqual(state.frontCard?.pane, p1New.pane)

        // Same applies to questions: deferring p2 suppresses same identity, new detail/timestamp re-surfaces.
        state.promote(pane: p2.pane)
        state.deferFront()
        state.reconcile(candidates: [p1New, p2], now: t0.addingTimeInterval(7), config: config)
        XCTAssertEqual(state.stack.map(\.pane), [p1New.pane])

        let p2New = makeCandidate(paneNumber: 11, kind: .question, statusSinceMs: 200, detail: "Deploy now?", waitingSince: t0.addingTimeInterval(8))
        state.reconcile(candidates: [p1New, p2New], now: t0.addingTimeInterval(9), config: config)
        XCTAssertEqual(state.stack.map(\.pane), [p1New.pane, p2New.pane])
    }

    // MARK: - Auto-Dismiss & Setting Toggle Off

    func testAutoDismissOnResolutionOrForegroundFocus() {
        var state = BringToMiddleState()
        let config = BringToMiddleConfig(enabled: true, pauseMs: 800)
        let t0 = Date(timeIntervalSince1970: 4000)
        let p1 = makeCandidate(paneNumber: 1, kind: .permission, promptId: 1, waitingSince: t0)
        let p2 = makeCandidate(paneNumber: 2, kind: .question, waitingSince: t0.addingTimeInterval(1))

        state.reconcile(candidates: [p1, p2], now: t0.addingTimeInterval(2), config: config)
        state.promote(pane: p2.pane)
        XCTAssertEqual(state.frontCard?.pane, p2.pane)

        // User switches directly to p2 (now foreground): removed and pin cleared so p1 becomes front.
        let p2Foreground = makeCandidate(paneNumber: 2, kind: .question, waitingSince: t0.addingTimeInterval(1), isBackground: false)
        state.reconcile(candidates: [p1, p2Foreground], now: t0.addingTimeInterval(3), config: config)
        XCTAssertEqual(state.stack.map(\.pane), [p1.pane])
        XCTAssertNil(state.pinnedFrontPane)

        // p1 resolves (absent from candidates).
        state.reconcile(candidates: [], now: t0.addingTimeInterval(4), config: config)
        XCTAssertTrue(state.stack.isEmpty)
        XCTAssertTrue(state.pending.isEmpty)
    }

    func testDisablingBringToMiddleClearsOverlayWithoutLosingDeferredIdentities() {
        var state = BringToMiddleState()
        let on = BringToMiddleConfig(enabled: true, pauseMs: 800)
        let off = BringToMiddleConfig(enabled: false, pauseMs: 800)
        let t0 = Date(timeIntervalSince1970: 5000)
        let p1 = makeCandidate(paneNumber: 1, kind: .permission, promptId: 1, waitingSince: t0)
        let p2 = makeCandidate(paneNumber: 2, kind: .permission, promptId: 2, waitingSince: t0.addingTimeInterval(1))

        state.reconcile(candidates: [p1, p2], now: t0.addingTimeInterval(2), config: on)
        state.deferFront() // defer p1
        XCTAssertEqual(state.stack.map(\.pane), [p2.pane])

        state.updateConfig(off)
        XCTAssertTrue(state.stack.isEmpty)
        XCTAssertTrue(state.pending.isEmpty)
        XCTAssertTrue(state.deferredIdentities.contains(p1.promptIdentity))

        state.reconcile(candidates: [p1, p2], now: t0.addingTimeInterval(3), config: off)
        XCTAssertTrue(state.stack.isEmpty)

        // Re-enabling shows p2, still keeping deferred p1 suppressed.
        state.reconcile(candidates: [p1, p2], now: t0.addingTimeInterval(4), config: on)
        XCTAssertEqual(state.stack.map(\.pane), [p2.pane])
    }

    // MARK: - Urgency-Sorted Parked Panes

    func testParkedPaneSorterOrdersAllSixUrgencyTiersAndTieBreaks() throws {
        let idle = try makePaneInfo(id: 1, agentKind: "claude", status: "Idle", updatedAtMs: 100)
        let nonAgent = try makePaneInfo(id: 2, agentKind: nil)
        let dead = try makePaneInfo(id: 3, alive: false, agentKind: "claude", status: "NeedsInput", permission: 9)
        let working = try makePaneInfo(id: 4, agentKind: "claude", status: "Working", updatedAtMs: 100)
        let done = try makePaneInfo(id: 5, agentKind: "claude", status: "Done", updatedAtMs: 100)
        let failed = try makePaneInfo(id: 6, agentKind: "claude", status: "Error", updatedAtMs: 100)
        let qNew = try makePaneInfo(id: 7, agentKind: "claude", status: "NeedsInput", blockedKind: "question", updatedAtMs: 500)
        let qOld = try makePaneInfo(id: 8, agentKind: "claude", status: "NeedsInput", blockedKind: "question", updatedAtMs: 100)
        let pNoTs = try makePaneInfo(id: 9, agentKind: "claude", status: "NeedsInput", permission: 1)
        let pNew = try makePaneInfo(id: 10, agentKind: "claude", status: "NeedsInput", permission: 2, updatedAtMs: 300)
        let pOld = try makePaneInfo(id: 11, agentKind: "claude", status: "NeedsInput", permission: 3, updatedAtMs: 150)

        let allInfos = [idle, nonAgent, dead, working, done, failed, qNew, qOld, pNoTs, pNew, pOld]
        let panes = Dictionary(uniqueKeysWithValues: allInfos.map { ($0.key, $0) })
        let inputOrder = allInfos.map { SurfaceKey.pane($0.key) }

        // Disabled keeps original insertion order.
        XCTAssertEqual(
            ParkedPaneSorter.sort(inputOrder, enabled: false, panes: panes),
            inputOrder
        )

        let sorted = ParkedPaneSorter.sort(inputOrder, enabled: true, panes: panes)
        XCTAssertEqual(
            sorted.compactMap { $0.paneKey?.id },
            [11, 10, 9, 8, 7, 6, 5, 4, 1, 2, 3]
        )

        // Cached prompt promotes a working pane (updatedAtMs 100) to permission urgency,
        // so it sorts before a newer permission pane (updatedAtMs 150).
        let cachedKey = working.key
        let cachedPrompt = PermissionPrompt(pane: cachedKey, id: 42, title: "Claude", body: "Run?")
        let withCached = ParkedPaneSorter.sort(
            [SurfaceKey.pane(pOld.key), SurfaceKey.pane(cachedKey)],
            enabled: true,
            panes: panes,
            prompts: [cachedKey: cachedPrompt]
        )
        XCTAssertEqual(withCached.compactMap { $0.paneKey?.id }, [4, 11])

        // Compared against idle (non-permission), the promoted working pane jumps to the front.
        let promotedVsIdle = ParkedPaneSorter.sort(
            [SurfaceKey.pane(idle.key), SurfaceKey.pane(cachedKey)],
            enabled: true,
            panes: panes,
            prompts: [cachedKey: cachedPrompt]
        )
        XCTAssertEqual(promotedVsIdle.compactMap { $0.paneKey?.id }, [4, 1])
    }

    // MARK: - Peek Next Waiting Agent (⇧⌘U)

    func testPeekNextWaitingIncludesDeferredAndHandlesForegroundAndEmpty() {
        var state = BringToMiddleState()
        let config = BringToMiddleConfig(enabled: true, pauseMs: 800)
        let base = Date(timeIntervalSince1970: 6000)

        // Empty state is a safe no-op.
        XCTAssertEqual(state.peekNextWaiting(from: [], now: base), .none)

        // Deferred longest-waiting question is still picked over newer permission.
        let qOldest = makeCandidate(host: "devbox", paneNumber: 1, kind: .question, waitingSince: base, isBackground: true)
        let pNewer = makeCandidate(host: localHost, paneNumber: 2, kind: .permission, promptId: 2, waitingSince: base.addingTimeInterval(20), isBackground: true)

        state.reconcile(candidates: [qOldest, pNewer], now: base.addingTimeInterval(21), config: config)
        state.promote(pane: qOldest.pane)
        state.deferFront()
        XCTAssertEqual(state.stack.map(\.pane), [pNewer.pane])

        // Even mid-typing, peeking bypasses pause and deferral and promotes qOldest to front.
        state.recordUserTyping(at: base.addingTimeInterval(22))
        let action = state.peekNextWaiting(from: [qOldest, pNewer], now: base.addingTimeInterval(22.1))
        XCTAssertEqual(action, .showOverlay(qOldest.pane))
        XCTAssertEqual(state.frontCard?.pane, qOldest.pane)
        XCTAssertFalse(state.deferredIdentities.contains(qOldest.promptIdentity))

        // Foreground longest-waiting agent focuses directly instead of showing an overlay.
        let fgOldest = makeCandidate(host: localHost, paneNumber: 3, kind: .question, waitingSince: base.addingTimeInterval(-10), isBackground: false)
        let fgAction = state.peekNextWaiting(from: [fgOldest, qOldest, pNewer], now: base.addingTimeInterval(23))
        XCTAssertEqual(fgAction, .focusDirectly(fgOldest.pane))
    }

    func testMainMenuBindsPeekNextWaitingAgentToCmdShiftUWithoutCollision() throws {
        let menu = MainMenu.build()
        let item = try XCTUnwrap(MainMenu.item(forAction: "peek_next_waiting_agent", in: menu))
        XCTAssertEqual(item.title, "Peek Next Waiting Agent")
        XCTAssertEqual(item.keyEquivalent, "u")
        XCTAssertEqual(
            item.keyEquivalentModifierMask.intersection([.command, .shift, .option, .control]),
            [.command, .shift]
        )
        XCTAssertEqual(item.action, #selector(AppDelegate.peekNextWaitingAgent(_:)))
    }
}
