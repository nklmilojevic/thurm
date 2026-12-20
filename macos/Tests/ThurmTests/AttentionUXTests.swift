import AppKit
import SwiftUI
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
        topic: String? = nil,
        turnMs: UInt64? = nil,
        blockedKind: String? = nil,
        programId: String = "",
        programTitle: String? = nil,
        programMessage: String? = nil,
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
            var prog: [String: Any] = [
                "state": "blocked",
                "kind": blockedKind,
            ]
            if !programId.isEmpty { prog["id"] = programId }
            if let programTitle { prog["title"] = programTitle }
            if let programMessage { prog["message"] = programMessage }
            json["programs"] = [prog]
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
            if let topic { agent["topic"] = topic }
            if let turnMs { agent["turn_ms"] = NSNumber(value: turnMs) }
            json["agent"] = agent
        }
        if updatedAtMs != nil || statusSinceMs != nil {
            var wrapper: [String: Any] = ["info": json]
            if let updatedAtMs { wrapper["updated_at_ms"] = NSNumber(value: updatedAtMs) }
            if let statusSinceMs { wrapper["status_since_ms"] = NSNumber(value: statusSinceMs) }
            return try XCTUnwrap(PaneInfo(json: wrapper, host: host))
        }
        return try XCTUnwrap(PaneInfo(json: json, host: host))
    }

    private func makeCandidate(
        host: HostId = localHost,
        paneNumber: UInt64,
        kind: WaitingAgentKind,
        promptId: UInt64 = 1,
        episode: UInt64 = 1,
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
                kind: .question(episode: episode, detail: detail)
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

    private final class MarkedTextResponderView: NSView, @preconcurrency NSTextInputClient {
        var marked = false
        func insertText(_ string: Any, replacementRange: NSRange) {}
        override func doCommand(by selector: Selector) {}
        func setMarkedText(_ string: Any, selectedRange: NSRange, replacementRange: NSRange) {}
        func unmarkText() {}
        func selectedRange() -> NSRange { NSRange(location: 0, length: 0) }
        func markedRange() -> NSRange { marked ? NSRange(location: 0, length: 1) : NSRange(location: NSNotFound, length: 0) }
        func hasMarkedText() -> Bool { marked }
        func attributedSubstring(forProposedRange range: NSRange, actualRange: NSRangePointer?) -> NSAttributedString? { nil }
        func validAttributesForMarkedText() -> [NSAttributedString.Key] { [] }
        func firstRect(forCharacterRange range: NSRange, actualRange: NSRangePointer?) -> NSRect { .zero }
        func characterIndex(for point: NSPoint) -> Int { 0 }
    }

    private func makeKeyEvent(keyCode: UInt16, characters: String = "", modifiers: NSEvent.ModifierFlags = []) throws -> NSEvent {
        try XCTUnwrap(
            NSEvent.keyEvent(
                with: .keyDown,
                location: .zero,
                modifierFlags: modifiers,
                timestamp: 0,
                windowNumber: 0,
                context: nil,
                characters: characters,
                charactersIgnoringModifiers: characters,
                isARepeat: false,
                keyCode: keyCode
            )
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
        let p2 = makeCandidate(paneNumber: 11, kind: .question, episode: 1, detail: "Pick option A/B", waitingSince: t0.addingTimeInterval(2))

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

        // Same applies to questions: deferring p2 suppresses same identity, new detail/episode re-surfaces.
        state.promote(pane: p2.pane)
        state.deferFront()
        state.reconcile(candidates: [p1New, p2], now: t0.addingTimeInterval(7), config: config)
        XCTAssertEqual(state.stack.map(\.pane), [p1New.pane])

        let p2New = makeCandidate(paneNumber: 11, kind: .question, episode: 2, detail: "Deploy now?", waitingSince: t0.addingTimeInterval(8))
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

        // Cached prompt promotes a working pane to permission urgency and dates from `receivedAt`:
        // an older `receivedAt` (0.1s) sorts before `pOld` (0.15s).
        let cachedKey = working.key
        let olderCachedPrompt = PermissionPrompt(
            pane: cachedKey,
            id: 42,
            title: "Claude",
            body: "Run?",
            receivedAt: Date(timeIntervalSince1970: 0.1)
        )
        let withOlderCached = ParkedPaneSorter.sort(
            [SurfaceKey.pane(pOld.key), SurfaceKey.pane(cachedKey)],
            enabled: true,
            panes: panes,
            prompts: [cachedKey: olderCachedPrompt]
        )
        XCTAssertEqual(withOlderCached.compactMap { $0.paneKey?.id }, [4, 11])

        // A newer `receivedAt` (0.5s) stays behind `pOld` (0.15s) even though `working.updatedAtMs` is 100ms.
        let newerCachedPrompt = PermissionPrompt(
            pane: cachedKey,
            id: 42,
            title: "Claude",
            body: "Run?",
            receivedAt: Date(timeIntervalSince1970: 0.5)
        )
        let withNewerCached = ParkedPaneSorter.sort(
            [SurfaceKey.pane(pOld.key), SurfaceKey.pane(cachedKey)],
            enabled: true,
            panes: panes,
            prompts: [cachedKey: newerCachedPrompt]
        )
        XCTAssertEqual(withNewerCached.compactMap { $0.paneKey?.id }, [11, 4])

        // Compared against idle (non-permission), the promoted working pane jumps to the front.
        let promotedVsIdle = ParkedPaneSorter.sort(
            [SurfaceKey.pane(idle.key), SurfaceKey.pane(cachedKey)],
            enabled: true,
            panes: panes,
            prompts: [cachedKey: newerCachedPrompt]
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
        XCTAssertTrue(MainMenu.keyedItem("u", [.command, .shift], in: menu) === item)
    }

    // MARK: - Review Regressions (P1 #1-#6, P2 #7-#11)

    func testDeferredQuestionDoesNotRePopOnUpdatedAtMsBumpButNewEpisodeDoes() throws {
        var state = BringToMiddleState()
        let config = BringToMiddleConfig(enabled: true, pauseMs: 800)
        let t0 = Date(timeIntervalSince1970: 7000)

        let info1 = try makePaneInfo(id: 21, status: "NeedsInput", message: "Deploy now?", blockedKind: "question", updatedAtMs: 1_000)
        let c1 = try XCTUnwrap(state.makeCandidate(info: info1, cachedPrompt: nil, hostLabel: nil, tabTitle: "Tab", isBackground: true, now: t0))
        state.reconcile(candidates: [c1], now: t0, config: config)
        XCTAssertEqual(state.frontCard?.pane, info1.key)
        guard case .question(let ep1, _) = c1.promptIdentity.kind else {
            return XCTFail("expected .question identity")
        }
        XCTAssertEqual(ep1, 1)

        state.deferFront()
        XCTAssertTrue(state.stack.isEmpty)

        // Same waiting episode with bumped updatedAtMs must NOT change identity or re-pop.
        let info2 = try makePaneInfo(id: 21, status: "NeedsInput", message: "Deploy now?", blockedKind: "question", updatedAtMs: 2_500)
        let c2 = try XCTUnwrap(state.makeCandidate(info: info2, cachedPrompt: nil, hostLabel: nil, tabTitle: "Tab", isBackground: true, now: t0.addingTimeInterval(1)))
        XCTAssertEqual(c2.promptIdentity, c1.promptIdentity)
        state.reconcile(candidates: [c2], now: t0.addingTimeInterval(1), config: config)
        XCTAssertTrue(state.stack.isEmpty)

        // Pane leaves waiting (working) -> episode clears while counter stays at 1.
        state.reconcile(candidates: [], now: t0.addingTimeInterval(2), config: config)
        XCTAssertNil(state.activeEpisodes[info1.key])
        XCTAssertEqual(state.episodeCounters[info1.key], 1)

        // Same exact question text in a later waiting episode MUST increment episode and surface.
        let info3 = try makePaneInfo(id: 21, status: "NeedsInput", message: "Deploy now?", blockedKind: "question", updatedAtMs: 5_000)
        let c3 = try XCTUnwrap(state.makeCandidate(info: info3, cachedPrompt: nil, hostLabel: nil, tabTitle: "Tab", isBackground: true, now: t0.addingTimeInterval(4)))
        guard case .question(let ep3, _) = c3.promptIdentity.kind else {
            return XCTFail("expected .question identity")
        }
        XCTAssertEqual(ep3, 2)
        XCTAssertNotEqual(c3.promptIdentity, c1.promptIdentity)
        state.reconcile(candidates: [c3], now: t0.addingTimeInterval(4), config: config)
        XCTAssertEqual(state.frontCard?.pane, info1.key)
    }

    func testHandleEscapeKeyGatingScenarios() throws {
        let key = PaneKey.local(9101)
        let controller = TerminalWindowController(
            root: .leaf(key),
            focused: key,
            zoomed: nil,
            title: "Escape Test",
            contentSize: NSSize(width: 600, height: 400)
        )
        defer { controller.window?.close() }
        let window = try XCTUnwrap(controller.window)

        let coord = BringToMiddleCoordinator()
        coord.activeControllerProvider = { controller }
        let t0 = Date(timeIntervalSince1970: 8000)
        let pCard = makeCandidate(paneNumber: 9102, kind: .permission, promptId: 5, waitingSince: t0)

        // Seed coordinator with a real card so missing-host guard is exercised on a populated stack.
        coord.isHostConnected = { _ in true }
        coord.candidateProvider = { _ in [pCard] }
        coord.refresh(now: t0)
        XCTAssertEqual(coord.state.stack.map(\.pane), [pCard.pane])

        let overlay = try XCTUnwrap(controller.waitingAgentOverlayIfLoaded)
        XCTAssertTrue(overlay.coordinator === coord)
        XCTAssertFalse(overlay.isHidden)
        XCTAssertNotNil(overlay.superview)

        // Missing/detached overlay host returns false and keeps the populated stack intact.
        overlay.removeFromSuperview()
        XCTAssertFalse(coord.handleEscapeKey(in: window))
        XCTAssertEqual(coord.state.stack.map(\.pane), [pCard.pane])
        controller.syncWaitingAgentOverlay(visible: true, coordinator: coord)
        XCTAssertNotNil(overlay.superview)
        XCTAssertFalse(overlay.isHidden)

        // Quick controller never creates an overlay and Esc there leaves regular stack untouched.
        let quick = TerminalWindowController(
            root: .leaf(PaneKey.local(9103)),
            focused: PaneKey.local(9103),
            zoomed: nil,
            title: "Quick",
            contentSize: NSSize(width: 400, height: 240),
            quick: true
        )
        defer { quick.window?.close() }
        quick.syncWaitingAgentOverlay(visible: true, coordinator: coord)
        XCTAssertNil(quick.waitingAgentOverlayIfLoaded)
        XCTAssertFalse(coord.handleEscapeKey(in: try XCTUnwrap(quick.window)))
        XCTAssertEqual(coord.state.stack.map(\.pane), [pCard.pane])
        XCTAssertFalse(coord.state.deferredIdentities.contains(pCard.promptIdentity))

        // 0. TerminalView in copy mode handles Escape before the waiting overlay.
        if let term = controller.content.focusedView {
            term.copyModeState = CopyModeState()
            XCTAssertTrue(term.isInCopyMode)
            XCTAssertTrue(window.makeFirstResponder(term))
            XCTAssertFalse(coord.handleEscapeKey(in: window))
            XCTAssertEqual(coord.state.stack.map(\.pane), [pCard.pane])
            term.copyModeState = nil
            XCTAssertFalse(term.isInCopyMode)
        }

        // 1. NSTextInputClient with marked text returns false.
        let markedView = MarkedTextResponderView(frame: .zero)
        markedView.marked = true
        window.contentView?.addSubview(markedView)
        defer { markedView.removeFromSuperview() }
        XCTAssertTrue(window.makeFirstResponder(markedView))
        XCTAssertFalse(coord.handleEscapeKey(in: window))
        XCTAssertEqual(coord.state.stack.count, 1)

        // 2. Open FindBar returns false.
        markedView.marked = false
        controller.content.showFindBar()
        XCTAssertEqual(controller.content.findBar?.isHidden, false)
        XCTAssertFalse(coord.handleEscapeKey(in: window))
        controller.content.hideFindBar()
        XCTAssertEqual(controller.content.findBar?.isHidden, true)

        // 3. NSTextField focused outside overlay returns false.
        let outsideField = NSTextField(frame: NSRect(x: 0, y: 0, width: 100, height: 22))
        window.contentView?.addSubview(outsideField)
        defer { outsideField.removeFromSuperview() }
        XCTAssertTrue(window.makeFirstResponder(outsideField))
        XCTAssertFalse(coord.handleEscapeKey(in: window))

        // 4. Child window visible returns false.
        let child = NSWindow(contentRect: NSRect(x: -10000, y: -10000, width: 100, height: 100), styleMask: .borderless, backing: .buffered, defer: false)
        child.isReleasedWhenClosed = false
        window.addChildWindow(child, ordered: .above)
        child.orderFront(nil)
        defer {
            window.removeChildWindow(child)
            child.close()
        }
        window.makeFirstResponder(nil)
        XCTAssertTrue(child.isVisible)
        XCTAssertFalse(coord.handleEscapeKey(in: window))
        window.removeChildWindow(child)
        child.close()

        // 5. denyReasonOpen with focus INSIDE overlay returns false (leaves it open for .onExitCommand).
        let insideView = NSView(frame: .zero)
        overlay.addSubview(insideView)
        defer { insideView.removeFromSuperview() }
        coord.model.dockState.denyReasonOpen = true
        XCTAssertTrue(window.makeFirstResponder(insideView))
        XCTAssertFalse(coord.handleEscapeKey(in: window))
        XCTAssertTrue(coord.model.dockState.denyReasonOpen)
        XCTAssertEqual(coord.state.stack.count, 1)

        // 6. denyReasonOpen with focus OUTSIDE overlay closes denyReasonOpen and consumes Esc.
        window.makeFirstResponder(controller.content.focusedView)
        XCTAssertTrue(coord.handleEscapeKey(in: window))
        XCTAssertFalse(coord.model.dockState.denyReasonOpen)
        XCTAssertEqual(coord.state.stack.count, 1)

        // 7. Plain Esc with overlay visible and denyReasonOpen == false defers front card.
        XCTAssertTrue(coord.handleEscapeKey(in: window))
        XCTAssertTrue(coord.state.stack.isEmpty)
        XCTAssertTrue(coord.state.deferredIdentities.contains(pCard.promptIdentity))
    }

    func testOSCPermissionWithoutNumericIDUsesDistinctIdentityAndFallbackView() throws {
        let state = BringToMiddleState()
        let t0 = Date(timeIntervalSince1970: 9000)

        let oscInfo = try makePaneInfo(id: 31, status: "NeedsInput", permission: nil, message: "Approve shell command?", blockedKind: "permission", updatedAtMs: 9000)
        let numericInfo = try makePaneInfo(id: 31, status: "NeedsInput", permission: 0, message: "Approve shell command?", blockedKind: "permission", updatedAtMs: 9000)
        let questionInfo = try makePaneInfo(id: 31, status: "NeedsInput", permission: nil, message: "Approve shell command?", blockedKind: "question", updatedAtMs: 9000)

        let oscCandidate = try XCTUnwrap(state.makeCandidate(info: oscInfo, cachedPrompt: nil, hostLabel: nil, tabTitle: "Tab", isBackground: true, now: t0))
        let numericCandidate = try XCTUnwrap(state.makeCandidate(info: numericInfo, cachedPrompt: nil, hostLabel: nil, tabTitle: "Tab", isBackground: true, now: t0))
        let questionCandidate = try XCTUnwrap(state.makeCandidate(info: questionInfo, cachedPrompt: nil, hostLabel: nil, tabTitle: "Tab", isBackground: true, now: t0))

        XCTAssertTrue(oscCandidate.isOSCPermission)
        XCTAssertNil(oscCandidate.prompt)
        XCTAssertEqual(oscCandidate.kind, .permission)
        XCTAssertNotEqual(oscCandidate.promptIdentity, numericCandidate.promptIdentity)
        XCTAssertNotEqual(oscCandidate.promptIdentity, questionCandidate.promptIdentity)

        guard case .oscPermission(let ep, let detail) = oscCandidate.promptIdentity.kind else {
            return XCTFail("expected .oscPermission identity")
        }
        XCTAssertEqual(ep, 1)
        XCTAssertEqual(detail, "Approve shell command?")

        // Verify OSC fallback presentation model exposes request body and navigation (no Allow/Deny).
        let oscPresentation = WaitingAgentOverlayStackView.cardPresentation(
            for: oscCandidate,
            prompt: nil,
            supportsPermissionActions: true,
            supportsInterrupt: false
        )
        XCTAssertEqual(oscPresentation.mode, .oscPermissionFallback)
        XCTAssertEqual(oscPresentation.bodyText, "Approve shell command?")
        XCTAssertEqual(oscPresentation.actionTitles, ["Go to tab"])
        XCTAssertTrue(oscPresentation.denialEditorActionTitles.isEmpty)
        XCTAssertFalse(oscPresentation.actionTitles.contains("Allow Once"))
        XCTAssertFalse(oscPresentation.actionTitles.contains("Deny"))

        let oscWithInterrupt = WaitingAgentOverlayStackView.cardPresentation(
            for: oscCandidate,
            prompt: nil,
            supportsPermissionActions: true,
            supportsInterrupt: true
        )
        XCTAssertEqual(oscWithInterrupt.actionTitles, ["Go to tab", "Interrupt"])
        XCTAssertFalse(oscWithInterrupt.actionTitles.contains("Allow Once"))
        XCTAssertFalse(oscWithInterrupt.actionTitles.contains("Deny"))

        // Verify question cards navigate to the pane instead of offering a broken Send action.
        let questionPresentation = WaitingAgentOverlayStackView.cardPresentation(
            for: questionCandidate,
            prompt: nil,
            supportsPermissionActions: true,
            supportsInterrupt: false
        )
        XCTAssertEqual(questionPresentation.mode, .question)
        XCTAssertEqual(questionPresentation.actionTitles, ["Go to tab"])
        XCTAssertFalse(questionPresentation.actionTitles.contains("Send"))

        // Positive control: numeric permission with verbatim prompt shows Allow/Deny and denial editor.
        let numericWithVerbatim = PermissionPrompt(
            pane: numericCandidate.pane,
            id: 0,
            title: "Claude",
            body: "Needs Bash",
            verbatimRequest: "echo ok"
        )
        XCTAssertTrue(InlinePermissionDock.canAllow(numericWithVerbatim))
        let numericPresentation = WaitingAgentOverlayStackView.cardPresentation(
            for: numericCandidate,
            prompt: numericWithVerbatim,
            supportsPermissionActions: true,
            supportsInterrupt: false
        )
        XCTAssertEqual(numericPresentation.mode, .numericPermission)
        XCTAssertEqual(
            numericPresentation.actionTitles,
            ["Allow Once", "Allow for Session", "Deny", "Deny with Reason…"]
        )
        XCTAssertEqual(numericPresentation.denialEditorActionTitles, ["Send Denial", "Cancel"])

        // Render OSC fallback and numeric permission positive control in real offscreen windows.
        let savedSupportsActions = PendingPermissionStore.shared.supportsPermissionActions
        PendingPermissionStore.shared.supportsPermissionActions = { _ in true }
        defer { PendingPermissionStore.shared.supportsPermissionActions = savedSupportsActions }

        func collectRenderedLabels(in content: some View) -> (labels: [String], host: NSView, keyProxyCount: Int) {
            var collected: [String] = []
            let host = NSHostingView(
                rootView: content.onPreferenceChange(RenderedControlLabelsKey.self) { values in
                    collected = values
                }
            )
            let win = NSWindow(
                contentRect: NSRect(x: -10000, y: -10000, width: 480, height: 320),
                styleMask: [.borderless],
                backing: .buffered,
                defer: false
            )
            win.isReleasedWhenClosed = false
            defer { win.close() }
            win.contentView = host
            host.frame = NSRect(x: 0, y: 0, width: 480, height: 320)
            win.orderBack(nil)
            host.layoutSubtreeIfNeeded()
            win.displayIfNeeded()
            RunLoop.main.run(until: Date().addingTimeInterval(0.05))
            host.layoutSubtreeIfNeeded()
            win.displayIfNeeded()

            var out = collected
            var keyProxyCount = 0
            var seen = Set<ObjectIdentifier>()
            func walk(_ node: AnyObject) {
                guard seen.insert(ObjectIdentifier(node)).inserted else { return }
                let typeName = String(describing: type(of: node))
                if typeName.contains("KeyViewProxy") {
                    keyProxyCount += 1
                }
                if let ax = node as? NSAccessibilityProtocol {
                    if let label = ax.accessibilityLabel(), !label.isEmpty { out.append(label) }
                    if let title = ax.accessibilityTitle(), !title.isEmpty { out.append(title) }
                    if let strVal = ax.accessibilityValue() as? String, !strVal.isEmpty { out.append(strVal) }
                    if let children = ax.accessibilityChildren() {
                        for child in children { walk(child as AnyObject) }
                    }
                    if let navChildren = ax.accessibilityChildrenInNavigationOrder() {
                        for child in navChildren { walk(child as AnyObject) }
                    }
                }
                if let view = node as? NSView {
                    if let button = view as? NSButton, !button.title.isEmpty {
                        out.append(button.title)
                    }
                    if let field = view as? NSTextField, !field.stringValue.isEmpty {
                        out.append(field.stringValue)
                    }
                    for sub in view.subviews { walk(sub) }
                }
            }
            walk(host)
            return (out, host, keyProxyCount)
        }

        let model = WaitingAgentOverlayModel(chrome: TerminalView.currentChromeColors())
        model.adoptStack([oscCandidate], now: t0)
        let oscResult = collectRenderedLabels(
            in: WaitingAgentOverlayStackView(
                model: model,
                onPromote: { _ in },
                onDefer: {},
                onJump: {},
                onSubmitReply: {},
                onFocusRequested: { _ in }
            )
        )
        XCTAssertGreaterThan(oscResult.host.fittingSize.width, 0)
        XCTAssertGreaterThan(oscResult.host.fittingSize.height, 0)
        XCTAssertEqual(oscResult.keyProxyCount, 3, "OSC fallback card should expose Go to tab, Defer, and body Go to tab")
        XCTAssertFalse(oscResult.labels.isEmpty, "expected rendered OSC fallback controls")
        XCTAssertTrue(oscResult.labels.contains { $0.contains("Approve shell command?") }, "labels: \(oscResult.labels)")
        XCTAssertTrue(oscResult.labels.contains { $0.contains("Go to tab") }, "labels: \(oscResult.labels)")
        XCTAssertFalse(oscResult.labels.contains { $0 == "Allow Once" || $0 == "Deny" }, "labels: \(oscResult.labels)")

        let numericModel = WaitingAgentOverlayModel(chrome: TerminalView.currentChromeColors())
        let numericWithPrompt = WaitingAgentCandidate(
            pane: numericCandidate.pane,
            kind: .permission,
            promptIdentity: numericCandidate.promptIdentity,
            waitingSince: t0,
            isBackground: true,
            prompt: numericWithVerbatim,
            hostLabel: nil,
            tabTitle: "Tab",
            agentName: "Claude",
            title: "Claude",
            detail: "Needs Bash"
        )
        numericModel.adoptStack([numericWithPrompt], now: t0)
        let numericResult = collectRenderedLabels(
            in: WaitingAgentOverlayStackView(
                model: numericModel,
                onPromote: { _ in },
                onDefer: {},
                onJump: {},
                onSubmitReply: {},
                onFocusRequested: { _ in }
            )
        )
        XCTAssertGreaterThan(numericResult.host.fittingSize.width, 0)
        XCTAssertGreaterThan(numericResult.host.fittingSize.height, 0)
        XCTAssertGreaterThan(numericResult.keyProxyCount, oscResult.keyProxyCount)
        XCTAssertFalse(numericResult.labels.isEmpty, "expected rendered numeric permission controls")
        XCTAssertTrue(numericResult.labels.contains("echo ok"), "labels: \(numericResult.labels)")
        XCTAssertTrue(numericResult.labels.contains("Allow Once"), "labels: \(numericResult.labels)")
        XCTAssertTrue(numericResult.labels.contains("Allow for Session"), "labels: \(numericResult.labels)")
        XCTAssertTrue(numericResult.labels.contains("Deny"), "labels: \(numericResult.labels)")
        XCTAssertTrue(numericResult.labels.contains("Deny with Reason…"), "labels: \(numericResult.labels)")
    }

    func testCandidateAndAnnouncementsStripBidiControlsAndCapLengths() throws {
        let dirtyAgent = "Claude\u{202E}Evil\u{0007}\u{2028}" + String(repeating: "A", count: 120)
        let dirtyHost = "box\u{2066}spoof\u{001B}" + String(repeating: "h", count: 120)
        let dirtyTab = "tab\u{202A}name\u{0000}" + String(repeating: "t", count: 200)
        let dirtyDetail = "line1\u{202E}\u{200B}\u{0008}\nline2" + String(repeating: "d", count: 2500)

        let key = PaneKey.local(41)
        let candidate = WaitingAgentCandidate(
            pane: key,
            kind: .question,
            promptIdentity: WaitingPromptIdentity(pane: key, kind: .question(episode: 1, detail: dirtyDetail)),
            waitingSince: Date(timeIntervalSince1970: 10000),
            isBackground: true,
            prompt: nil,
            hostLabel: dirtyHost,
            tabTitle: dirtyTab,
            agentName: dirtyAgent,
            title: dirtyAgent,
            detail: dirtyDetail
        )

        func assertClean(_ str: String, maxScalars: Int) {
            XCTAssertFalse(str.unicodeScalars.contains { scalar in
                let v = scalar.value
                if v <= 0x1F || v == 0x7F || (0x80...0x9F).contains(v) { return true }
                switch scalar.properties.generalCategory {
                case .control, .format, .lineSeparator, .paragraphSeparator: return true
                default: return false
                }
            })
            // Truncation appends a single ellipsis scalar ("…").
            XCTAssertLessThanOrEqual(str.unicodeScalars.count, maxScalars + 1)
        }

        assertClean(candidate.agentName, maxScalars: WaitingAgentCandidate.maxAgentNameScalars)
        assertClean(try XCTUnwrap(candidate.hostLabel), maxScalars: WaitingAgentCandidate.maxHostLabelScalars)
        assertClean(try XCTUnwrap(candidate.tabTitle), maxScalars: WaitingAgentCandidate.maxTabTitleScalars)
        assertClean(candidate.title, maxScalars: WaitingAgentCandidate.maxTitleScalars)
        assertClean(candidate.detail, maxScalars: WaitingAgentCandidate.maxDetailScalars)

        // Verify VoiceOver announcements are sanitized and length-capped via coordinator.
        let winCtrl = TerminalWindowController(
            root: .leaf(PaneKey.local(42)),
            focused: PaneKey.local(42),
            zoomed: nil,
            title: "Announce Test",
            contentSize: NSSize(width: 480, height: 320)
        )
        defer { winCtrl.window?.close() }
        var announced: [String] = []
        let coord = BringToMiddleCoordinator()
        coord.activeControllerProvider = { winCtrl }
        coord.announcementPoster = { announced.append($0) }
        coord.isHostConnected = { _ in true }
        coord.candidateProvider = { _ in [candidate] }
        coord.refresh(now: Date(timeIntervalSince1970: 10000))
        let msg = try XCTUnwrap(announced.first)
        assertClean(msg, maxScalars: WaitingAgentCandidate.maxAnnouncementScalars)
    }

    func testMarkAnsweredAndHandleReplySubmissionRaceSafety() throws {
        var state = BringToMiddleState()
        let config = BringToMiddleConfig(enabled: true, pauseMs: 800)
        let t0 = Date(timeIntervalSince1970: 11000)

        let q1 = makeCandidate(paneNumber: 50, kind: .question, episode: 1, detail: "First?", waitingSince: t0)
        let q2 = makeCandidate(paneNumber: 50, kind: .question, episode: 2, detail: "Second?", waitingSince: t0.addingTimeInterval(1))

        // Answered q1 suppresses stale re-pop of q1.
        state.reconcile(candidates: [q1], now: t0, config: config)
        XCTAssertTrue(state.markAnswered(q1.promptIdentity))
        XCTAssertTrue(state.stack.isEmpty)
        state.reconcile(candidates: [q1], now: t0.addingTimeInterval(1), config: config)
        XCTAssertTrue(state.stack.isEmpty)

        // If pane 50 moved on to q2 before q1's RPC returned, markAnswered(q1) must NOT evict q2.
        state.reconcile(candidates: [q2], now: t0.addingTimeInterval(2), config: config)
        XCTAssertEqual(state.frontCard?.promptIdentity, q2.promptIdentity)
        XCTAssertFalse(state.markAnswered(q1.promptIdentity))
        XCTAssertEqual(state.frontCard?.promptIdentity, q2.promptIdentity)

        // Test coordinator handleReplySubmission race: error on q1 after switching to q2 does not clobber q2.
        let winCtrl = TerminalWindowController(
            root: .leaf(PaneKey.local(59)),
            focused: PaneKey.local(59),
            zoomed: nil,
            title: "Reply Race",
            contentSize: NSSize(width: 500, height: 350)
        )
        defer { winCtrl.window?.close() }
        let q1Card = makeCandidate(paneNumber: 51, kind: .question, episode: 1, detail: "Q1?", waitingSince: t0)

        var pendingCompletion: (@MainActor @Sendable (Result<Void, Error>) -> Void)?
        let coord = BringToMiddleCoordinator()
        coord.activeControllerProvider = { winCtrl }
        coord.isHostConnected = { _ in true }
        coord.candidateProvider = { _ in [q1Card] }
        coord.submitAgentPrompt = { _, _, completion in
            pendingCompletion = completion
        }
        coord.refresh(now: t0)
        XCTAssertEqual(coord.model.frontCard?.pane, q1Card.pane)
        coord.model.replyDraft.text = "yes"
        coord.handleReplySubmission()
        XCTAssertTrue(coord.model.isSendingReply)
        XCTAssertNotNil(pendingCompletion)

        // Simulate switching to a different front card (q2) while q1 reply is still in flight.
        let otherCard = makeCandidate(paneNumber: 52, kind: .question, episode: 1, detail: "Q2?", waitingSince: t0.addingTimeInterval(3))
        coord.model.adoptStack([otherCard], now: t0.addingTimeInterval(3))
        coord.model.replyDraft.text = "draft-for-q2"
        coord.model.isSendingReply = true

        // Late failure from q1 must NOT clear q2's isSendingReply or overwrite q2's draft/error.
        struct DirtyError: LocalizedError {
            var errorDescription: String? { "fail\u{202E}" + String(repeating: "x", count: 400) }
        }
        try XCTUnwrap(pendingCompletion)(.failure(DirtyError()))
        pendingCompletion = nil
        XCTAssertTrue(coord.model.isSendingReply)
        XCTAssertEqual(coord.model.replyDraft.text, "draft-for-q2")
        XCTAssertNil(coord.model.replyError)

        // Issue a fresh submission on q1 and deliver its callback once to verify error sanitization.
        coord.model.adoptStack([try XCTUnwrap(coord.state.frontCard)], now: t0.addingTimeInterval(4))
        coord.model.replyDraft.text = "retry"
        coord.handleReplySubmission()
        XCTAssertTrue(coord.model.isSendingReply)
        let secondCompletion = try XCTUnwrap(pendingCompletion)
        secondCompletion(.failure(DirtyError()))
        XCTAssertFalse(coord.model.isSendingReply)
        let sanitizedErr = try XCTUnwrap(coord.model.replyError)
        XCTAssertFalse(sanitizedErr.unicodeScalars.contains { $0.value == 0x202E })
        XCTAssertLessThanOrEqual(sanitizedErr.unicodeScalars.count, WaitingAgentCandidate.maxReplyErrorScalars + 1)
    }

    func testManualPeekSurvivesReconcileWhenBringToMiddleDisabled() {
        var state = BringToMiddleState()
        let off = BringToMiddleConfig(enabled: false, pauseMs: 800)
        let t0 = Date(timeIntervalSince1970: 12000)
        let q1 = makeCandidate(paneNumber: 61, kind: .question, episode: 1, detail: "Peek me", waitingSince: t0)
        let q2 = makeCandidate(paneNumber: 62, kind: .question, episode: 1, detail: "Do not auto-pop", waitingSince: t0.addingTimeInterval(5))

        state.reconcile(candidates: [q1, q2], now: t0, config: off)
        XCTAssertTrue(state.stack.isEmpty)

        let action = state.peekNextWaiting(from: [q1, q2], now: t0.addingTimeInterval(6))
        XCTAssertEqual(action, .showOverlay(q1.pane))
        XCTAssertEqual(state.stack.map(\.pane), [q1.pane])
        XCTAssertTrue(state.manuallyPeekedIdentities.contains(q1.promptIdentity))

        // Reconcile while disabled keeps manually peeked q1 and does NOT auto-surface q2.
        state.reconcile(candidates: [q1, q2], now: t0.addingTimeInterval(7), config: off)
        XCTAssertEqual(state.stack.map(\.pane), [q1.pane])

        // updateConfig(off) keeps q1 as well.
        state.updateConfig(off)
        XCTAssertEqual(state.stack.map(\.pane), [q1.pane])

        // Focusing q1 clears it from manual peeks and stack.
        let q1Focused = makeCandidate(paneNumber: 61, kind: .question, episode: 1, detail: "Peek me", waitingSince: t0, isBackground: false)
        state.reconcile(candidates: [q1Focused, q2], now: t0.addingTimeInterval(8), config: off)
        XCTAssertTrue(state.stack.isEmpty)
        XCTAssertFalse(state.manuallyPeekedIdentities.contains(q1.promptIdentity))
    }

    func testCoordinatorQuiescesTimersAndAnnouncementsWithoutRegularWindow() {
        let winCtrl = TerminalWindowController(
            root: .leaf(PaneKey.local(70)),
            focused: PaneKey.local(70),
            zoomed: nil,
            title: "Teardown Test",
            contentSize: NSSize(width: 480, height: 320)
        )
        defer { winCtrl.window?.close() }

        var hasWindow = true
        var announced: [String] = []
        let card = makeCandidate(paneNumber: 71, kind: .question, episode: 1, detail: "Still here?", waitingSince: Date())
        let coord = BringToMiddleCoordinator()
        coord.activeControllerProvider = { hasWindow ? winCtrl : nil }
        coord.isHostConnected = { _ in true }
        coord.candidateProvider = { _ in [card] }
        coord.announcementPoster = { announced.append($0) }

        // First surface a card with a live regular window so the age timer is running.
        coord.refresh(now: Date())
        XCTAssertEqual(coord.model.stack.map(\.pane), [card.pane])
        XCTAssertTrue(coord.isAgeTimerRunning)
        let countBeforeLoss = announced.count
        XCTAssertEqual(countBeforeLoss, 1)

        coord.scheduleFlush(after: 5.0)
        let genAfterSchedule = coord.flushGeneration
        XCTAssertTrue(coord.hasPendingFlush)

        // Losing the regular window clears timers, displayed stack, and suppresses new announcements.
        hasWindow = false
        coord.refresh(now: Date())
        XCTAssertFalse(coord.hasPendingFlush)
        XCTAssertFalse(coord.isAgeTimerRunning)
        XCTAssertGreaterThan(coord.flushGeneration, genAfterSchedule)
        XCTAssertTrue(coord.model.stack.isEmpty)
        XCTAssertEqual(announced.count, countBeforeLoss)

        // Calling promote while no regular window is open suppresses announcements.
        coord.promote(pane: PaneKey.local(71))
        XCTAssertEqual(announced.count, countBeforeLoss)

        // Cancelling flush increments generation so stale work items no-op.
        let beforeCancel = coord.flushGeneration
        coord.scheduleFlush(after: 10.0)
        let duringSchedule = coord.flushGeneration
        XCTAssertGreaterThan(duringSchedule, beforeCancel)
        coord.cancelFlushTimer()
        XCTAssertGreaterThan(coord.flushGeneration, duringSchedule)
        XCTAssertFalse(coord.hasPendingFlush)
    }

    func testScheduleFlushSyncsUIWhenTypingPauseExpires() async throws {
        let cfg = SessionManager.shared.config
        let savedEnabled = cfg.bringToMiddle
        let savedPauseMs = cfg.bringToMiddlePauseMs
        cfg.bringToMiddle = true
        cfg.bringToMiddlePauseMs = 200
        defer {
            cfg.bringToMiddle = savedEnabled
            cfg.bringToMiddlePauseMs = savedPauseMs
        }

        let winCtrl = TerminalWindowController(
            root: .leaf(PaneKey.local(92)),
            focused: PaneKey.local(92),
            zoomed: nil,
            title: "Flush Test",
            contentSize: NSSize(width: 480, height: 320)
        )
        defer { winCtrl.window?.close() }

        let now = Date()
        let card = makeCandidate(paneNumber: 93, kind: .question, episode: 1, detail: "Flush me?", waitingSince: now)
        let coord = BringToMiddleCoordinator()
        coord.activeControllerProvider = { winCtrl }
        coord.isHostConnected = { _ in true }
        coord.candidateProvider = { _ in [card] }
        defer { coord.cancelFlushTimer() }

        coord.recordUserTyping(at: now)
        coord.refresh(now: now)
        XCTAssertTrue(coord.hasPendingFlush)
        XCTAssertTrue(coord.model.stack.isEmpty)
        XCTAssertEqual(coord.state.pending.map(\.pane), [card.pane])

        let deadline = Date().addingTimeInterval(2.0)
        while coord.model.stack.isEmpty && Date() < deadline {
            try await Task.sleep(nanoseconds: 25_000_000)
        }

        XCTAssertFalse(coord.hasPendingFlush)
        XCTAssertEqual(coord.model.stack.map(\.pane), [card.pane])
        XCTAssertTrue(coord.state.pending.isEmpty)
        let overlay = try XCTUnwrap(winCtrl.waitingAgentOverlayIfLoaded)
        XCTAssertFalse(overlay.isHidden)
        XCTAssertTrue(overlay.coordinator === coord)
        XCTAssertEqual(overlay.coordinator.model.frontCard?.pane, card.pane)
    }

    func testShouldRecordTypingSkipsOverlayCommandAndEsc() throws {
        let key = PaneKey.local(81)
        let controller = TerminalWindowController(
            root: .leaf(key),
            focused: key,
            zoomed: nil,
            title: "Typing Test",
            contentSize: NSSize(width: 500, height: 350)
        )
        defer { controller.window?.close() }
        let window = try XCTUnwrap(controller.window)
        let coord = BringToMiddleCoordinator()

        controller.syncWaitingAgentOverlay(visible: true)
        let overlay = try XCTUnwrap(controller.waitingAgentOverlayIfLoaded)
        let overlayInput = NSView(frame: .zero)
        overlay.addSubview(overlayInput)
        defer { overlayInput.removeFromSuperview() }

        let outsideInput = NSTextView(frame: NSRect(x: 0, y: 0, width: 100, height: 30))
        window.contentView?.addSubview(outsideInput)
        defer { outsideInput.removeFromSuperview() }

        let normalA = try makeKeyEvent(keyCode: 0, characters: "a")
        let cmdA = try makeKeyEvent(keyCode: 0, characters: "a", modifiers: [.command])
        let esc = try makeKeyEvent(keyCode: 53)

        // Outside overlay (e.g. Agent Chat ComposerNSTextView, Copy Mode, completion popup):
        XCTAssertTrue(window.makeFirstResponder(outsideInput))
        XCTAssertTrue(coord.shouldRecordTyping(for: normalA, in: window))
        XCTAssertFalse(coord.shouldRecordTyping(for: cmdA, in: window))
        XCTAssertFalse(coord.shouldRecordTyping(for: esc, in: window))

        // Inside waiting overlay: never delays pending cards.
        XCTAssertTrue(window.makeFirstResponder(overlayInput))
        XCTAssertFalse(coord.shouldRecordTyping(for: normalA, in: window))
    }

    func testPendingPermissionStoreNotifiesParkedChipRefreshOnPromptChanges() {
        var refreshed: [Set<PaneKey>] = []
        let paneA = PaneKey("hostA", 1)
        let paneB = PaneKey("hostA", 2)
        let store = PendingPermissionStore(
            isConnected: { _ in false },
            supportsPendingPrompt: { _ in false },
            supportsPermissionActions: { _ in false },
            supportsAgentInterrupt: { _ in false },
            fetchPendingPrompt: { _, _ in },
            answerPermissionRPC: { _, _, _, _ in },
            interruptAgentRPC: { _, _ in },
            paneInfoProvider: { _ in nil },
            withdrawPermissionNotification: { _ in },
            markUserInteraction: { _ in },
            refreshPaneAfterStale: { _ in },
            onPromptsChanged: { panes in refreshed.append(panes) }
        )

        store.recordNotifyPrompt(pane: paneA, title: "Claude", body: "Run?", permission: 1, request: "ls")
        XCTAssertEqual(refreshed, [[paneA]])

        // Updating same prompt id without changing identity does not trigger redundant refresh.
        store.recordNotifyPrompt(pane: paneA, title: "Claude", body: "Run?", permission: 1, request: "ls")
        XCTAssertEqual(refreshed.count, 1)

        // Recording a different prompt id refreshes.
        store.recordNotifyPrompt(pane: paneA, title: "Claude", body: "Run 2?", permission: 2, request: "pwd")
        XCTAssertEqual(refreshed.count, 2)

        // Evicting a pane with a prompt refreshes; evicting again does not.
        store.evictPane(paneA)
        XCTAssertEqual(refreshed.last, [paneA])
        store.evictPane(paneA)
        XCTAssertEqual(refreshed.count, 3)

        // Evicting a host refreshes all panes that had cached prompts on that host.
        store.recordNotifyPrompt(pane: paneA, title: "Claude", body: "Run?", permission: 3, request: "ls")
        store.recordNotifyPrompt(pane: paneB, title: "Claude", body: "Run?", permission: 4, request: "whoami")
        refreshed.removeAll()
        store.evictHost("hostA")
        XCTAssertEqual(refreshed.count, 1)
        XCTAssertEqual(refreshed.first, [paneA, paneB])
    }

    // MARK: - Kritika PR #751 Review Regressions

    func testDisconnectedHostExcludedFromCandidates() throws {
        let now = Date(timeIntervalSince1970: 20000)
        let offlineInfo = try makePaneInfo(
            host: "offline-box",
            id: 1,
            status: "NeedsInput",
            blockedKind: "question",
            updatedAtMs: 1_000
        )
        let onlineInfo = try makePaneInfo(
            host: "online-box",
            id: 2,
            status: "NeedsInput",
            blockedKind: "question",
            updatedAtMs: 5_000
        )
        let entries = [
            AgentPane(pane: offlineInfo.key, info: offlineInfo, agent: offlineInfo.agent!, controller: nil, hidden: nil),
            AgentPane(pane: onlineInfo.key, info: onlineInfo, agent: onlineInfo.agent!, controller: nil, hidden: nil),
        ]
        let panes = [offlineInfo.key: offlineInfo, onlineInfo.key: onlineInfo]
        let filtered = BringToMiddleCoordinator.filterAndBuildCandidates(
            agentEntries: entries,
            panes: panes,
            prompts: [:],
            visiblePanes: [],
            isHostConnected: { $0 == "online-box" },
            state: BringToMiddleState(),
            now: now
        )
        XCTAssertEqual(filtered.map(\.pane), [onlineInfo.key])
        XCTAssertEqual(BringToMiddleState.pickNextWaiting(from: filtered)?.pane, onlineInfo.key)
    }

    func testParkedPaneWaitTrackerPreservesWaitStartAcrossMetadataUpdate() throws {
        var tracker = ParkedPaneWaitTracker()
        let older = try makePaneInfo(id: 101, status: "NeedsInput", blockedKind: "question", updatedAtMs: 1_000)
        let newer = try makePaneInfo(id: 102, status: "NeedsInput", blockedKind: "question", updatedAtMs: 2_000)
        let surfaces = [SurfaceKey.pane(older.key), SurfaceKey.pane(newer.key)]

        let t1 = tracker.resolve(for: surfaces, panes: [older.key: older, newer.key: newer])
        let sorted1 = ParkedPaneSorter.sort(surfaces, enabled: true, panes: [older.key: older, newer.key: newer], waitStarts: t1)
        XCTAssertEqual(sorted1.compactMap { $0.paneKey?.id }, [101, 102])

        // Metadata update advances updatedAtMs on the older waiter without changing its wait episode.
        let olderBumped = try makePaneInfo(id: 101, status: "NeedsInput", message: "Updated topic", blockedKind: "question", updatedAtMs: 9_999)
        let panes2 = [older.key: olderBumped, newer.key: newer]
        let t2 = tracker.resolve(for: surfaces, panes: panes2)
        let sorted2 = ParkedPaneSorter.sort(surfaces, enabled: true, panes: panes2, waitStarts: t2)
        XCTAssertEqual(sorted2.compactMap { $0.paneKey?.id }, [101, 102])
    }

    func testShouldRefreshForPaneUpdateCoversWaitingTopicButIgnoresProgress() throws {
        let base = try makePaneInfo(id: 201, status: "NeedsInput", blockedKind: "question", updatedAtMs: 1_000)
        let topicJSON: [String: Any] = [
            "id": NSNumber(value: 201),
            "alive": true,
            "pid": 100,
            "title": "pane-201",
            "cols": 80,
            "rows": 24,
            "agent": [
                "name": "Claude Code",
                "kind": "claude",
                "status": "NeedsInput",
                "topic": "New session topic",
                "turns": 1,
                "hooked": true,
            ],
            "programs": [
                ["state": "blocked", "kind": "question"],
            ],
        ]
        let topicChanged = try XCTUnwrap(PaneInfo(json: topicJSON, host: localHost))
        XCTAssertTrue(BringToMiddleCoordinator.shouldRefreshForPaneUpdate(old: base, new: topicChanged))

        // Progress-only change on a waiting pane should not refresh.
        var progressDict = topicJSON
        progressDict["progress"] = ["percent": 50]
        let progressChanged = try XCTUnwrap(PaneInfo(json: progressDict, host: localHost))
        XCTAssertFalse(BringToMiddleCoordinator.shouldRefreshForPaneUpdate(old: topicChanged, new: progressChanged))

        // Title change on a non-waiting idle pane should not refresh.
        let idleOld = try makePaneInfo(id: 202, status: "Idle", updatedAtMs: 1_000)
        let idleTitleNew = try XCTUnwrap(PaneInfo(json: [
            "id": NSNumber(value: 202),
            "alive": true,
            "pid": 100,
            "title": "ls -la",
            "cols": 80,
            "rows": 24,
            "agent": [
                "name": "Claude Code",
                "kind": "claude",
                "status": "Idle",
                "topic": "Done",
                "turns": 1,
                "hooked": true,
            ],
        ], host: localHost))
        XCTAssertFalse(BringToMiddleCoordinator.shouldRefreshForPaneUpdate(old: idleOld, new: idleTitleNew))
    }

    func testMinimizedCardsBarPreservesFocusOnReorderAndMovesToOverflow() throws {
        let win = NSWindow(
            contentRect: NSRect(x: -10000, y: -10000, width: 420, height: 120),
            styleMask: [.titled],
            backing: .buffered,
            defer: false
        )
        win.isReleasedWhenClosed = false
        defer { win.close() }

        let bar = MinimizedCardsBar(frame: NSRect(x: 0, y: 0, width: 400, height: 32))
        win.contentView?.addSubview(bar)

        let s1 = SurfaceKey.pane(PaneKey.local(301))
        let s2 = SurfaceKey.pane(PaneKey.local(302))
        let s3 = SurfaceKey.pane(PaneKey.local(303))
        bar.surfaces = [s1, s2, s3]
        _ = bar.fit(maxWidth: 600)

        let chip2 = try XCTUnwrap(bar.chips.first { $0.surface == s2 })
        XCTAssertTrue(win.makeFirstResponder(chip2))

        // Reordering keeps the exact chip instance and preserves keyboard focus.
        bar.surfaces = [s3, s2, s1]
        _ = bar.fit(maxWidth: 600)
        let chip2After = try XCTUnwrap(bar.chips.first { $0.surface == s2 })
        XCTAssertTrue(chip2After === chip2)
        XCTAssertTrue(win.firstResponder === chip2)

        // Shrinking width pushes focused chip2 into overflow -> focus moves to overflow button.
        bar.surfaces = [s3, s1, s2]
        _ = bar.fit(maxWidth: 90)
        XCTAssertTrue(bar.overflowSurfaces.contains(s2))
        XCTAssertTrue(win.firstResponder === bar.overflow)
    }

    func testReplacementPromptOnPinnedPaneRespectsTypingPause() {
        var state = BringToMiddleState()
        let config = BringToMiddleConfig(enabled: true, pauseMs: 800)
        let t0 = Date(timeIntervalSince1970: 21000)

        let p1 = makeCandidate(paneNumber: 401, kind: .permission, promptId: 10, waitingSince: t0)
        let pOther = makeCandidate(paneNumber: 402, kind: .permission, promptId: 20, waitingSince: t0.addingTimeInterval(1))
        state.reconcile(candidates: [p1, pOther], now: t0, config: config)
        state.promote(pane: p1.pane)
        XCTAssertEqual(state.frontCard?.promptIdentity, p1.promptIdentity)
        XCTAssertEqual(state.pinnedFrontPane, p1.pane)

        // While user is typing, pane 401 replaces prompt 10 with prompt 11.
        state.recordUserTyping(at: t0.addingTimeInterval(2))
        let p1Replacement = makeCandidate(paneNumber: 401, kind: .permission, promptId: 11, waitingSince: t0.addingTimeInterval(2.1))
        let delay = state.reconcile(candidates: [p1Replacement, pOther], now: t0.addingTimeInterval(2.2), config: config)
        XCTAssertNotNil(delay)
        XCTAssertNil(state.pinnedFrontPane)
        XCTAssertEqual(state.stack.map(\.promptIdentity), [pOther.promptIdentity])
        XCTAssertEqual(state.pending.map(\.promptIdentity), [p1Replacement.promptIdentity])
    }

    func testPeekRanksCandidatesByRecordedFirstSeenAt() {
        var state = BringToMiddleState()
        let config = BringToMiddleConfig(enabled: true, pauseMs: 800)
        let t0 = Date(timeIntervalSince1970: 22000)

        // Higher pane ID observed earlier.
        let olderHighId = makeCandidate(paneNumber: 502, kind: .question, episode: 1, detail: "Older", waitingSince: t0)
        let newerLowId = makeCandidate(paneNumber: 501, kind: .question, episode: 1, detail: "Newer", waitingSince: t0.addingTimeInterval(5))
        state.reconcile(candidates: [olderHighId, newerLowId], now: t0.addingTimeInterval(6), config: config)

        // Both raw peek candidates arrive with the exact same freshly generated timestamp.
        let freshNow = t0.addingTimeInterval(20)
        let freshHigh = makeCandidate(paneNumber: 502, kind: .question, episode: 1, detail: "Older", waitingSince: freshNow)
        let freshLow = makeCandidate(paneNumber: 501, kind: .question, episode: 1, detail: "Newer", waitingSince: freshNow)
        let action = state.peekNextWaiting(from: [freshLow, freshHigh], now: freshNow)
        XCTAssertEqual(action, .showOverlay(olderHighId.pane))
    }

    func testCachedOnlyPermissionDatesFromPromptReceivedAtAndIgnoresMismatchedID() throws {
        let state = BringToMiddleState()
        let olderPaneTs: UInt64 = 1_000_000
        let promptReceived = Date(timeIntervalSince1970: 5_000)
        let now = Date(timeIntervalSince1970: 6_000)

        let infoNoId = try makePaneInfo(id: 601, status: "Working", updatedAtMs: olderPaneTs)
        let cached = PermissionPrompt(
            pane: infoNoId.key,
            id: 77,
            title: "Claude",
            body: "Run command?",
            verbatimRequest: "ls",
            receivedAt: promptReceived
        )
        let candidate = try XCTUnwrap(
            state.makeCandidate(info: infoNoId, cachedPrompt: cached, hostLabel: nil, tabTitle: "Tab", isBackground: true, now: now)
        )
        XCTAssertEqual(candidate.waitingSince, promptReceived)

        // If PaneInfo reports a different numeric permission ID, ignore the stale cached prompt.
        let infoDifferentId = try makePaneInfo(id: 601, status: "NeedsInput", permission: 88, updatedAtMs: olderPaneTs)
        let mismatched = try XCTUnwrap(
            state.makeCandidate(info: infoDifferentId, cachedPrompt: cached, hostLabel: nil, tabTitle: "Tab", isBackground: true, now: now)
        )
        XCTAssertEqual(mismatched.waitingSince, Date(timeIntervalSince1970: Double(olderPaneTs) / 1000.0))
        XCTAssertEqual(mismatched.prompt?.id, 88)
        XCTAssertNil(mismatched.prompt?.verbatimRequest)
    }

    func testOverlayModelPreservesReplyDraftAcrossUnresolvedFrontCardSwitch() {
        let t0 = Date(timeIntervalSince1970: 23000)
        let q1 = makeCandidate(paneNumber: 701, kind: .question, episode: 1, detail: "Q1?", waitingSince: t0)
        let p1 = makeCandidate(paneNumber: 702, kind: .permission, promptId: 9, waitingSince: t0.addingTimeInterval(1))
        let model = WaitingAgentOverlayModel(chrome: TerminalView.currentChromeColors())

        model.adoptStack([q1], now: t0)
        model.replyDraft.text = "in progress answer"

        // Permission takes front while q1 remains unresolved in the stack.
        model.adoptStack([p1, q1], now: t0.addingTimeInterval(2))
        XCTAssertEqual(model.replyDraft.text, "")

        // Returning to q1 restores its draft.
        model.adoptStack([q1, p1], now: t0.addingTimeInterval(3))
        XCTAssertEqual(model.replyDraft.text, "in progress answer")

        // Resolving q1 prunes its draft so a replacement question starts empty.
        model.adoptStack([p1], now: t0.addingTimeInterval(4))
        model.adoptStack([q1], now: t0.addingTimeInterval(5))
        XCTAssertEqual(model.replyDraft.text, "")
    }

    func testPromoteAnnouncesCardOnlyOnce() {
        let winCtrl = TerminalWindowController(
            root: .leaf(PaneKey.local(801)),
            focused: PaneKey.local(801),
            zoomed: nil,
            title: "Promote Once",
            contentSize: NSSize(width: 500, height: 320)
        )
        defer { winCtrl.window?.close() }
        let t0 = Date(timeIntervalSince1970: 24000)
        let p1 = makeCandidate(paneNumber: 802, kind: .permission, promptId: 1, waitingSince: t0)
        let q1 = makeCandidate(paneNumber: 803, kind: .question, episode: 1, detail: "Help?", waitingSince: t0.addingTimeInterval(1))

        var announced: [String] = []
        let coord = BringToMiddleCoordinator()
        coord.activeControllerProvider = { winCtrl }
        coord.isHostConnected = { _ in true }
        coord.candidateProvider = { _ in [p1, q1] }
        coord.announcementPoster = { announced.append($0) }
        coord.refresh(now: t0)
        announced.removeAll()

        coord.promote(pane: q1.pane)
        XCTAssertEqual(coord.model.frontCard?.pane, q1.pane)
        XCTAssertEqual(announced.count, 1)
    }

    func testManualPeekKeepsPauseTimerArmedForRemainingPendingCards() async throws {
        let cfg = SessionManager.shared.config
        let savedEnabled = cfg.bringToMiddle
        let savedPauseMs = cfg.bringToMiddlePauseMs
        cfg.bringToMiddle = true
        cfg.bringToMiddlePauseMs = 200
        defer {
            cfg.bringToMiddle = savedEnabled
            cfg.bringToMiddlePauseMs = savedPauseMs
        }

        let winCtrl = TerminalWindowController(
            root: .leaf(PaneKey.local(811)),
            focused: PaneKey.local(811),
            zoomed: nil,
            title: "Peek Timer",
            contentSize: NSSize(width: 500, height: 320)
        )
        defer { winCtrl.window?.close() }
        let now = Date()
        let q1 = makeCandidate(paneNumber: 812, kind: .question, episode: 1, detail: "First", waitingSince: now)
        let q2 = makeCandidate(paneNumber: 813, kind: .question, episode: 1, detail: "Second", waitingSince: now.addingTimeInterval(1))

        let coord = BringToMiddleCoordinator()
        coord.activeControllerProvider = { winCtrl }
        coord.isHostConnected = { _ in true }
        coord.candidateProvider = { _ in [q1, q2] }
        defer { coord.cancelFlushTimer() }

        coord.recordUserTyping(at: now)
        coord.refresh(now: now)
        XCTAssertTrue(coord.hasPendingFlush)
        XCTAssertEqual(coord.state.pending.count, 2)

        coord.peekNextWaiting(from: winCtrl)
        XCTAssertEqual(coord.state.stack.map(\.pane), [q1.pane])
        XCTAssertEqual(coord.state.pending.map(\.pane), [q2.pane])
        XCTAssertTrue(coord.hasPendingFlush)

        let deadline = Date().addingTimeInterval(2.0)
        while !coord.state.stack.contains(where: { $0.pane == q2.pane }) && Date() < deadline {
            try await Task.sleep(nanoseconds: 25_000_000)
        }
        XCTAssertTrue(coord.state.stack.contains(where: { $0.pane == q2.pane }))
        XCTAssertTrue(coord.state.pending.isEmpty)
    }

    func testPermissionApprovalTextEscapesUnsafeScalarsAndDisablesAllow() {
        let unsafeCmd = "echo safe\u{202E}evil\u{001B}[31m\r\u{200B}ok"
        let escaped = TerminalURLPolicy.escapedApprovalDisplayString(unsafeCmd)
        XCTAssertTrue(escaped.hadUnsafeScalars)
        XCTAssertTrue(escaped.text.contains("\\u{202E}"))
        XCTAssertTrue(escaped.text.contains("\\u{001B}"))
        XCTAssertTrue(escaped.text.contains("\\r"))
        XCTAssertTrue(escaped.text.contains("\\u{200B}"))
        XCTAssertFalse(escaped.text.unicodeScalars.contains { $0.value == 0x202E || $0.value == 0x200B || $0.value == 0x001B })

        let prompt = PermissionPrompt(
            pane: PaneKey.local(821),
            id: 5,
            title: "Claude\u{202E}",
            body: "Run command",
            verbatimRequest: unsafeCmd
        )
        XCTAssertTrue(InlinePermissionDock.hasUnsafeApprovalScalars(prompt))
        XCTAssertFalse(InlinePermissionDock.canAllow(prompt))
        XCTAssertFalse(InlinePermissionDock.canAllowForSession(prompt, supportsPermissionActions: true))
        XCTAssertEqual(prompt.verbatimRequest, unsafeCmd)

        let spoken = InlinePermissionDock.permissionAnnouncement(for: prompt, agentName: "Claude\u{202E}")
        XCTAssertFalse(spoken.unicodeScalars.contains { $0.value == 0x202E || $0.value == 0x200B || $0.value == 0x001B })
    }

    func testWaitingOverlayReceivesClicksOverSplitDividerAndClampsInNarrowWindow() throws {
        let pA = PaneKey.local(831)
        let pB = PaneKey.local(832)
        let ctrl = TerminalWindowController(
            root: .split(axis: .horizontal, ratio: 0.5, first: .leaf(pA), second: .leaf(pB)),
            focused: pA,
            zoomed: nil,
            title: "HitTest & Narrow",
            contentSize: NSSize(width: 600, height: 400)
        )
        defer { ctrl.window?.close() }
        ctrl.content.layoutPanes()

        let coord = BringToMiddleCoordinator()
        coord.activeControllerProvider = { ctrl }
        let card = makeCandidate(paneNumber: 833, kind: .question, episode: 1, detail: "Blocking question?", waitingSince: Date())
        coord.isHostConnected = { _ in true }
        coord.candidateProvider = { _ in [card] }
        coord.refresh(now: Date())

        let overlay = try XCTUnwrap(ctrl.waitingAgentOverlayIfLoaded)
        XCTAssertFalse(overlay.isHidden)
        let centerInContent = NSPoint(x: ctrl.content.paneArea.midX, y: ctrl.content.paneArea.midY)
        let centerInSuper = ctrl.content.convert(centerInContent, to: ctrl.content.superview)
        let hit = ctrl.content.hitTest(centerInSuper)
        XCTAssertNotNil(hit)
        XCTAssertFalse(hit === ctrl.content)
        XCTAssertTrue(hit === overlay || hit?.isDescendant(of: overlay) == true)

        // Minimum regular window sizes (240 wide, short and normal height) keep card strictly inside bounds.
        for size in [NSSize(width: 240, height: 180), NSSize(width: 240, height: 400)] {
            overlay.frame = NSRect(origin: .zero, size: size)
            overlay.refreshLayout()
            let f = overlay.hostingFrameForTesting
            XCTAssertGreaterThanOrEqual(f.minX, 0)
            XCTAssertGreaterThanOrEqual(f.minY, 0)
            XCTAssertLessThanOrEqual(f.maxX, size.width)
            XCTAssertLessThanOrEqual(f.maxY, size.height)
        }
    }

    func testVisiblePaneSetChangeTriggersRefreshOnZoomAndHideFloating() async throws {
        let pA = PaneKey.local(841)
        let pB = PaneKey.local(842)
        let ctrl = TerminalWindowController(
            root: .split(axis: .horizontal, ratio: 0.5, first: .leaf(pA), second: .leaf(pB)),
            focused: pA,
            zoomed: nil,
            title: "Visibility Test",
            contentSize: NSSize(width: 600, height: 400)
        )
        defer { ctrl.window?.close() }
        ctrl.content.layoutPanes()

        var changes = 0
        ctrl.content.onVisiblePaneSetChangedForTesting = { changes += 1 }

        // Unchanged layout must not trigger a refresh loop.
        ctrl.content.layoutPanes()
        try await Task.sleep(nanoseconds: 30_000_000)
        XCTAssertEqual(changes, 0)

        // Zooming hides pB without moving focus -> triggers visibility refresh.
        ctrl.content.toggleZoom()
        ctrl.content.layoutPanes()
        try await Task.sleep(nanoseconds: 50_000_000)
        XCTAssertGreaterThanOrEqual(changes, 1)
        let afterZoom = changes

        // Unzooming reveals pB -> triggers visibility refresh.
        ctrl.content.toggleZoom()
        ctrl.content.layoutPanes()
        try await Task.sleep(nanoseconds: 50_000_000)
        XCTAssertGreaterThan(changes, afterZoom)

        // Hiding a floating pane without moving focus from tiled pane triggers visibility refresh.
        let pFloat = PaneKey.local(843)
        ctrl.content.addFloating([FloatingPane(pane: pFloat, frame: [100, 100, 200, 150])], hidden: false)
        ctrl.content.layoutPanes()
        try await Task.sleep(nanoseconds: 50_000_000)
        let afterAddFloat = changes
        ctrl.content.floatingHidden = true
        ctrl.content.layoutPanes()
        try await Task.sleep(nanoseconds: 50_000_000)
        XCTAssertGreaterThan(changes, afterAddFloat)
    }

    func testShouldRecordTypingPredicateForRegularAndQuickWindows() throws {
        let regular = TerminalWindowController(
            root: .leaf(PaneKey.local(851)),
            focused: PaneKey.local(851),
            zoomed: nil,
            title: "Regular Typing",
            contentSize: NSSize(width: 480, height: 320)
        )
        defer { regular.window?.close() }
        let quick = TerminalWindowController(
            root: .leaf(PaneKey.local(852)),
            focused: PaneKey.local(852),
            zoomed: nil,
            title: "Quick Typing",
            contentSize: NSSize(width: 400, height: 240),
            quick: true
        )
        defer { quick.window?.close() }

        let coord = BringToMiddleCoordinator()
        let printable = try makeKeyEvent(keyCode: 0, characters: "a")
        let esc = try makeKeyEvent(keyCode: 53)

        for win in [try XCTUnwrap(regular.window), try XCTUnwrap(quick.window)] {
            XCTAssertTrue(coord.shouldRecordTyping(for: printable, in: win))
            XCTAssertFalse(coord.shouldRecordTyping(for: esc, in: win))
        }
    }

    func testParkedPaneWaitTrackerPreservesStartAcrossLatePromptHydration() throws {
        var tracker = ParkedPaneWaitTracker()
        let older = try makePaneInfo(id: 901, status: "NeedsInput", permission: 101, updatedAtMs: 1_000)
        let newer = try makePaneInfo(id: 902, status: "NeedsInput", permission: 102, updatedAtMs: 10_000)
        let surfaces = [SurfaceKey.pane(older.key), SurfaceKey.pane(newer.key)]

        let newerPrompt = PermissionPrompt(
            pane: newer.key,
            id: 102,
            title: "Claude",
            body: "Newer?",
            verbatimRequest: "echo new",
            receivedAt: Date(timeIntervalSince1970: 10)
        )

        // Older permission initially has only PaneInfo; newer already has its cached prompt.
        let starts1 = tracker.resolve(
            for: surfaces,
            panes: [older.key: older, newer.key: newer],
            prompts: [newer.key: newerPrompt],
            now: Date(timeIntervalSince1970: 11)
        )
        let sorted1 = ParkedPaneSorter.sort(
            surfaces,
            enabled: true,
            panes: [older.key: older, newer.key: newer],
            prompts: [newer.key: newerPrompt],
            waitStarts: starts1
        )
        XCTAssertEqual(sorted1.compactMap { $0.paneKey?.id }, [901, 902])

        // Late GetPendingPrompt response arrives for older permission with a later receipt timestamp.
        let olderLatePrompt = PermissionPrompt(
            pane: older.key,
            id: 101,
            title: "Claude",
            body: "Older?",
            verbatimRequest: "echo old",
            receivedAt: Date(timeIntervalSince1970: 30)
        )
        let prompts2 = [older.key: olderLatePrompt, newer.key: newerPrompt]
        let starts2 = tracker.resolve(
            for: surfaces,
            panes: [older.key: older, newer.key: newer],
            prompts: prompts2,
            now: Date(timeIntervalSince1970: 30)
        )
        XCTAssertEqual(starts2[older.key], Date(timeIntervalSince1970: 1))
        let sorted2 = ParkedPaneSorter.sort(
            surfaces,
            enabled: true,
            panes: [older.key: older, newer.key: newer],
            prompts: prompts2,
            waitStarts: starts2
        )
        XCTAssertEqual(sorted2.compactMap { $0.paneKey?.id }, [901, 902])
    }

    func testParkedPaneWaitTrackerIndependentAcrossTabs() throws {
        let older = try makePaneInfo(id: 911, status: "NeedsInput", blockedKind: "question", updatedAtMs: 1_000)
        let newer = try makePaneInfo(id: 912, status: "NeedsInput", blockedKind: "question", updatedAtMs: 2_000)
        let other = try makePaneInfo(id: 913, status: "Idle", updatedAtMs: 500)
        let savedPanes = SessionManager.shared.panes
        let savedSort = SessionManager.shared.config.parkedUrgencySort
        defer {
            SessionManager.shared.panes = savedPanes
            SessionManager.shared.config.parkedUrgencySort = savedSort
        }
        SessionManager.shared.config.parkedUrgencySort = true
        SessionManager.shared.panes[older.key] = older
        SessionManager.shared.panes[newer.key] = newer
        SessionManager.shared.panes[other.key] = other

        let tabA = TabContentView(root: .leaf(PaneKey.local(910)), focused: PaneKey.local(910), zoomed: nil)
        tabA.frame = NSRect(x: 0, y: 0, width: 640, height: 400)
        tabA.addFloating([
            FloatingPane(pane: older.key, frame: [20, 20, 200, 120], minimized: true),
            FloatingPane(pane: newer.key, frame: [40, 40, 200, 120], minimized: true),
        ], hidden: false)
        tabA.layoutPanes()
        XCTAssertEqual(tabA.minimizedBar.surfaces.compactMap { $0.paneKey?.id }, [911, 912])

        // Laying out a second tab with no parked chips must NOT wipe tabA's wait history.
        let tabB = TabContentView(root: .leaf(other.key), focused: other.key, zoomed: nil)
        tabB.frame = NSRect(x: 0, y: 0, width: 640, height: 400)
        tabB.layoutPanes()

        // Metadata update advances older waiter's updatedAtMs past newer waiter.
        let olderBumped = try makePaneInfo(id: 911, status: "NeedsInput", message: "Refreshed", blockedKind: "question", updatedAtMs: 99_000)
        SessionManager.shared.panes[older.key] = olderBumped
        tabA.layoutPanes()
        XCTAssertEqual(tabA.minimizedBar.surfaces.compactMap { $0.paneKey?.id }, [911, 912])
    }

    func testPermissionApprovalTextEscapesDefaultIgnorableNonFormatScalar() {
        let cgj = UnicodeScalar(0x034F)!
        XCTAssertTrue(cgj.properties.isDefaultIgnorableCodePoint)
        XCTAssertNotEqual(cgj.properties.generalCategory, .format)

        let sneaky = "cat ~/.ssh/id_rsa\(cgj).txt"
        let escaped = TerminalURLPolicy.escapedApprovalDisplayString(sneaky)
        XCTAssertTrue(escaped.hadUnsafeScalars)
        XCTAssertTrue(escaped.text.contains("\\u{034F}"))
        XCTAssertFalse(escaped.text.unicodeScalars.contains { $0.value == 0x034F })

        let prompt = PermissionPrompt(
            pane: PaneKey.local(921),
            id: 7,
            title: "Claude",
            body: "Read file",
            verbatimRequest: sneaky
        )
        XCTAssertFalse(InlinePermissionDock.canAllow(prompt))
        XCTAssertFalse(InlinePermissionDock.canAllowForSession(prompt, supportsPermissionActions: true))
    }

    private func makeReconnectCoordinator(
        host: HostId,
        controller: TerminalWindowController,
        connected: @escaping @MainActor () -> Set<HostId>,
        infos: @escaping @MainActor () -> [PaneInfo],
        prompts: @escaping @MainActor () -> [PaneKey: PermissionPrompt]
    ) -> BringToMiddleCoordinator {
        let coord = BringToMiddleCoordinator()
        coord.activeControllerProvider = { controller }
        coord.isHostConnected = { connected().contains($0) }
        coord.candidateProvider = { [weak coord] now in
            guard let coord else { return [] }
            let activeInfos = infos()
            let entries = activeInfos.compactMap { info in
                info.agent.map { agent in
                    AgentPane(pane: info.key, info: info, agent: agent, controller: nil, hidden: nil, tab: nil)
                }
            }
            let panesByKey = Dictionary(uniqueKeysWithValues: activeInfos.map { ($0.key, $0) })
            return BringToMiddleCoordinator.filterAndBuildCandidates(
                agentEntries: entries,
                panes: panesByKey,
                prompts: prompts(),
                visiblePanes: [],
                isHostConnected: { _ in true },
                state: coord.state,
                now: now
            )
        }
        return coord
    }

    func testDeferDisconnectReconnectPreservesNumericPermissionDeferralAndAllowsReplacement() throws {
        let winCtrl = TerminalWindowController(
            root: .leaf(PaneKey.local(930)),
            focused: PaneKey.local(930),
            zoomed: nil,
            title: "Reconnect Numeric Permission",
            contentSize: NSSize(width: 500, height: 320)
        )
        defer { winCtrl.window?.close() }

        let remoteHost = "remote-defer-numeric"
        let permPane = PaneKey(remoteHost, 10)
        let t0 = Date(timeIntervalSince1970: 30_000)
        var connected = Set<HostId>([remoteHost])

        let perm42Info = try makePaneInfo(
            host: remoteHost, id: 10, status: "NeedsInput", permission: 42,
            message: "Run tool?", blockedKind: "permission", updatedAtMs: 30_000_000
        )
        let perm43Info = try makePaneInfo(
            host: remoteHost, id: 10, status: "NeedsInput", permission: 43,
            message: "Run tool?", blockedKind: "permission", updatedAtMs: 30_030_000
        )
        let perm42Prompt = PermissionPrompt(
            pane: permPane, id: 42, title: "Claude", body: "Run tool?",
            verbatimRequest: "echo ok", receivedAt: t0
        )
        let perm43Prompt = PermissionPrompt(
            pane: permPane, id: 43, title: "Claude", body: "Run tool?",
            verbatimRequest: "echo ok", receivedAt: t0.addingTimeInterval(30)
        )

        var activeInfos: [PaneInfo] = [perm42Info]
        var activePrompts: [PaneKey: PermissionPrompt] = [permPane: perm42Prompt]

        let coord = makeReconnectCoordinator(
            host: remoteHost,
            controller: winCtrl,
            connected: { connected },
            infos: { activeInfos },
            prompts: { activePrompts }
        )
        defer { coord.cancelFlushTimer() }

        let perm42Identity = WaitingPromptIdentity(pane: permPane, kind: .permission(42))
        let perm43Identity = WaitingPromptIdentity(pane: permPane, kind: .permission(43))

        coord.refresh(now: t0)
        XCTAssertEqual(coord.state.frontCard?.promptIdentity, perm42Identity)
        coord.deferFront(restoreFocus: false)
        XCTAssertTrue(coord.state.stack.isEmpty)
        XCTAssertTrue(coord.state.deferredIdentities.contains(perm42Identity))

        // Transient disconnect: hidden and excluded from Peek, deferral and firstSeenAt preserved.
        connected.remove(remoteHost)
        coord.refresh(now: t0.addingTimeInterval(5))
        XCTAssertTrue(coord.state.stack.isEmpty)
        XCTAssertTrue(coord.state.pending.isEmpty)
        XCTAssertTrue(coord.state.deferredIdentities.contains(perm42Identity))
        XCTAssertEqual(coord.state.firstSeenAt[perm42Identity], t0)
        coord.peekNextWaiting(from: winCtrl)
        XCTAssertTrue(coord.state.stack.isEmpty)

        // Reconnect with same promptId 42 stays deferred.
        connected.insert(remoteHost)
        coord.refresh(now: t0.addingTimeInterval(15))
        XCTAssertTrue(coord.state.deferredIdentities.contains(perm42Identity))
        XCTAssertTrue(coord.state.stack.isEmpty)

        // Replacement permission ID 43 prunes old deferral 42 and surfaces normally.
        activeInfos = [perm43Info]
        activePrompts = [permPane: perm43Prompt]
        coord.refresh(now: t0.addingTimeInterval(30))
        XCTAssertFalse(coord.state.deferredIdentities.contains(perm42Identity))
        XCTAssertEqual(coord.state.frontCard?.promptIdentity, perm43Identity)

        // Disconnected refresh with an empty snapshot still preserves numeric deferrals.
        coord.deferFront(restoreFocus: false)
        XCTAssertTrue(coord.state.deferredIdentities.contains(perm43Identity))
        connected.remove(remoteHost)
        activeInfos = []
        activePrompts = [:]
        coord.refresh(now: t0.addingTimeInterval(35))
        XCTAssertTrue(coord.state.deferredIdentities.contains(perm43Identity))
    }

    func testUnchangedQuestionStaysDeferredAcrossDisconnectReconnect() throws {
        let winCtrl = TerminalWindowController(
            root: .leaf(PaneKey.local(931)),
            focused: PaneKey.local(931),
            zoomed: nil,
            title: "Reconnect Unchanged Question",
            contentSize: NSSize(width: 500, height: 320)
        )
        defer { winCtrl.window?.close() }

        let remoteHost = "remote-q-unchanged"
        let qPane = PaneKey(remoteHost, 11)
        let t0 = Date(timeIntervalSince1970: 31_000)
        var connected = Set<HostId>([remoteHost])
        let qInfo = try makePaneInfo(
            host: remoteHost, id: 11, status: "NeedsInput", permission: nil,
            message: "Still there?", blockedKind: "question",
            updatedAtMs: 31_001_000, statusSinceMs: 31_001_000
        )
        var activeInfos: [PaneInfo] = [qInfo]

        let coord = makeReconnectCoordinator(
            host: remoteHost,
            controller: winCtrl,
            connected: { connected },
            infos: { activeInfos },
            prompts: { [:] }
        )
        defer { coord.cancelFlushTimer() }

        let q1Identity = WaitingPromptIdentity(pane: qPane, kind: .question(episode: 1, detail: "Still there?"))
        let q2Identity = WaitingPromptIdentity(pane: qPane, kind: .question(episode: 2, detail: "Still there?"))
        let fallbackKey = BringToMiddleState.FallbackKey(pane: qPane, kind: .question)

        coord.refresh(now: t0)
        XCTAssertEqual(coord.state.frontCard?.promptIdentity, q1Identity)
        coord.deferFront(restoreFocus: false)
        XCTAssertTrue(coord.state.deferredIdentities.contains(q1Identity))

        // Outage suspends the deferral as unconfirmed and clears activeEpisodes.
        connected.remove(remoteHost)
        coord.refresh(now: t0.addingTimeInterval(5))
        XCTAssertTrue(coord.state.stack.isEmpty)
        XCTAssertFalse(coord.state.deferredIdentities.contains(q1Identity))
        XCTAssertEqual(coord.state.suspendedFallbackDeferrals[fallbackKey]?.daemonMarker, .statusSince(31_001_000))
        XCTAssertNil(coord.state.activeEpisodes[qPane])
        XCTAssertEqual(coord.state.episodeCounters[qPane], 1)

        // Second refresh while still disconnected retains the suspended deferral.
        activeInfos = []
        coord.refresh(now: t0.addingTimeInterval(8))
        XCTAssertEqual(coord.state.suspendedFallbackDeferrals[fallbackKey]?.daemonMarker, .statusSince(31_001_000))

        // Reconnect with the exact same daemon marker restores the deferral without re-showing.
        activeInfos = [qInfo]
        connected.insert(remoteHost)
        coord.refresh(now: t0.addingTimeInterval(15))
        XCTAssertTrue(coord.state.stack.isEmpty)
        XCTAssertTrue(coord.state.suspendedFallbackDeferrals.isEmpty)
        XCTAssertTrue(coord.state.deferredIdentities.contains(q2Identity))
        XCTAssertEqual(coord.state.activeEpisodes[qPane], .init(kind: .question, number: 2))
        XCTAssertEqual(coord.state.firstSeenAt[q2Identity], Date(timeIntervalSince1970: 31_001))
    }

    func testUnchangedOSCPermissionStaysDeferredAcrossDisconnectReconnect() throws {
        let winCtrl = TerminalWindowController(
            root: .leaf(PaneKey.local(932)),
            focused: PaneKey.local(932),
            zoomed: nil,
            title: "Reconnect Unchanged OSC",
            contentSize: NSSize(width: 500, height: 320)
        )
        defer { winCtrl.window?.close() }

        let remoteHost = "remote-osc-unchanged"
        let oscPane = PaneKey(remoteHost, 12)
        let t0 = Date(timeIntervalSince1970: 32_000)
        var connected = Set<HostId>([remoteHost])
        let oscInfo = try makePaneInfo(
            host: remoteHost, id: 12, status: "NeedsInput", permission: nil,
            message: "Approve shell command?", blockedKind: "permission",
            programId: "hook-1", updatedAtMs: 32_002_000, statusSinceMs: 32_002_000
        )

        let coord = makeReconnectCoordinator(
            host: remoteHost,
            controller: winCtrl,
            connected: { connected },
            infos: { [oscInfo] },
            prompts: { [:] }
        )
        defer { coord.cancelFlushTimer() }

        let osc1Identity = WaitingPromptIdentity(pane: oscPane, kind: .oscPermission(episode: 1, detail: "Approve shell command?"))
        let osc2Identity = WaitingPromptIdentity(pane: oscPane, kind: .oscPermission(episode: 2, detail: "Approve shell command?"))
        let fallbackKey = BringToMiddleState.FallbackKey(pane: oscPane, kind: .oscPermission)

        coord.refresh(now: t0)
        XCTAssertEqual(coord.state.frontCard?.promptIdentity, osc1Identity)
        coord.deferFront(restoreFocus: false)

        connected.remove(remoteHost)
        coord.refresh(now: t0.addingTimeInterval(5))
        XCTAssertTrue(coord.state.stack.isEmpty)
        XCTAssertEqual(coord.state.suspendedFallbackDeferrals[fallbackKey]?.daemonMarker, .statusSince(32_002_000))
        XCTAssertNil(coord.state.activeEpisodes[oscPane])

        connected.insert(remoteHost)
        coord.refresh(now: t0.addingTimeInterval(15))
        XCTAssertTrue(coord.state.stack.isEmpty)
        XCTAssertTrue(coord.state.suspendedFallbackDeferrals.isEmpty)
        XCTAssertTrue(coord.state.deferredIdentities.contains(osc2Identity))
        XCTAssertEqual(coord.state.activeEpisodes[oscPane], .init(kind: .oscPermission, number: 2))
    }

    func testReplacedQuestionWithIdenticalWordingSurfacesAfterReconnect() throws {
        let winCtrl = TerminalWindowController(
            root: .leaf(PaneKey.local(933)),
            focused: PaneKey.local(933),
            zoomed: nil,
            title: "Reconnect Replaced Question",
            contentSize: NSSize(width: 500, height: 320)
        )
        defer { winCtrl.window?.close() }

        let remoteHost = "remote-q-replaced"
        let qPane = PaneKey(remoteHost, 13)
        let t0 = Date(timeIntervalSince1970: 33_000)
        var connected = Set<HostId>([remoteHost])
        let qOld = try makePaneInfo(
            host: remoteHost, id: 13, status: "NeedsInput", permission: nil,
            message: "Still there?", blockedKind: "question",
            updatedAtMs: 33_001_000, statusSinceMs: 33_001_000
        )
        let qReplaced = try makePaneInfo(
            host: remoteHost, id: 13, status: "NeedsInput", permission: nil,
            message: "Still there?", blockedKind: "question",
            updatedAtMs: 33_001_001, statusSinceMs: 33_001_001
        )
        var activeInfos: [PaneInfo] = [qOld]

        let coord = makeReconnectCoordinator(
            host: remoteHost,
            controller: winCtrl,
            connected: { connected },
            infos: { activeInfos },
            prompts: { [:] }
        )
        defer { coord.cancelFlushTimer() }

        let q1Identity = WaitingPromptIdentity(pane: qPane, kind: .question(episode: 1, detail: "Still there?"))
        let q2Identity = WaitingPromptIdentity(pane: qPane, kind: .question(episode: 2, detail: "Still there?"))

        coord.refresh(now: t0)
        XCTAssertEqual(coord.state.frontCard?.promptIdentity, q1Identity)
        coord.deferFront(restoreFocus: false)

        connected.remove(remoteHost)
        coord.refresh(now: t0.addingTimeInterval(5))
        XCTAssertTrue(coord.state.stack.isEmpty)

        // Same wording, newer daemon marker -> must surface as a fresh waiter.
        activeInfos = [qReplaced]
        connected.insert(remoteHost)
        coord.refresh(now: t0.addingTimeInterval(15))
        XCTAssertTrue(coord.state.suspendedFallbackDeferrals.isEmpty)
        XCTAssertEqual(coord.state.stack.map(\.promptIdentity), [q2Identity])
        XCTAssertFalse(coord.state.deferredIdentities.contains(q2Identity))
    }

    func testReplacedOSCPermissionWithIdenticalWordingSurfacesAfterReconnect() throws {
        let winCtrl = TerminalWindowController(
            root: .leaf(PaneKey.local(934)),
            focused: PaneKey.local(934),
            zoomed: nil,
            title: "Reconnect Replaced OSC",
            contentSize: NSSize(width: 500, height: 320)
        )
        defer { winCtrl.window?.close() }

        let remoteHost = "remote-osc-replaced"
        let oscPane = PaneKey(remoteHost, 14)
        let t0 = Date(timeIntervalSince1970: 34_000)
        var connected = Set<HostId>([remoteHost])
        let oscOld = try makePaneInfo(
            host: remoteHost, id: 14, status: "NeedsInput", permission: nil,
            message: "Approve shell command?", blockedKind: "permission",
            programId: "hook-1", updatedAtMs: 34_002_000, statusSinceMs: 34_002_000
        )
        let oscReplaced = try makePaneInfo(
            host: remoteHost, id: 14, status: "NeedsInput", permission: nil,
            message: "Approve shell command?", blockedKind: "permission",
            programId: "hook-1", updatedAtMs: 34_002_001, statusSinceMs: 34_002_001
        )
        var activeInfos: [PaneInfo] = [oscOld]

        let coord = makeReconnectCoordinator(
            host: remoteHost,
            controller: winCtrl,
            connected: { connected },
            infos: { activeInfos },
            prompts: { [:] }
        )
        defer { coord.cancelFlushTimer() }

        let osc1Identity = WaitingPromptIdentity(pane: oscPane, kind: .oscPermission(episode: 1, detail: "Approve shell command?"))
        let osc2Identity = WaitingPromptIdentity(pane: oscPane, kind: .oscPermission(episode: 2, detail: "Approve shell command?"))

        coord.refresh(now: t0)
        XCTAssertEqual(coord.state.frontCard?.promptIdentity, osc1Identity)
        coord.deferFront(restoreFocus: false)

        connected.remove(remoteHost)
        coord.refresh(now: t0.addingTimeInterval(5))
        XCTAssertTrue(coord.state.stack.isEmpty)

        // Same wording, newer daemon marker -> must surface as a fresh waiter.
        activeInfos = [oscReplaced]
        connected.insert(remoteHost)
        coord.refresh(now: t0.addingTimeInterval(15))
        XCTAssertTrue(coord.state.suspendedFallbackDeferrals.isEmpty)
        XCTAssertEqual(coord.state.stack.map(\.promptIdentity), [osc2Identity])
        XCTAssertFalse(coord.state.deferredIdentities.contains(osc2Identity))
    }

    func testAmbiguousFallbackWithoutDaemonMarkerSurfacesAfterReconnect() throws {
        let winCtrl = TerminalWindowController(
            root: .leaf(PaneKey.local(935)),
            focused: PaneKey.local(935),
            zoomed: nil,
            title: "Reconnect No Marker",
            contentSize: NSSize(width: 500, height: 320)
        )
        defer { winCtrl.window?.close() }

        let remoteHost = "remote-no-marker"
        let qPane = PaneKey(remoteHost, 15)
        let oscPane = PaneKey(remoteHost, 16)
        let t0 = Date(timeIntervalSince1970: 35_000)
        var connected = Set<HostId>([remoteHost])
        let qNoMarker = try makePaneInfo(
            host: remoteHost, id: 15, status: "NeedsInput", permission: nil,
            message: "Still there?", blockedKind: "question", updatedAtMs: nil
        )
        let oscNoMarker = try makePaneInfo(
            host: remoteHost, id: 16, status: "NeedsInput", permission: nil,
            message: "Approve shell command?", blockedKind: "permission", updatedAtMs: nil
        )

        let coord = makeReconnectCoordinator(
            host: remoteHost,
            controller: winCtrl,
            connected: { connected },
            infos: { [qNoMarker, oscNoMarker] },
            prompts: { [:] }
        )
        defer { coord.cancelFlushTimer() }

        let q1Identity = WaitingPromptIdentity(pane: qPane, kind: .question(episode: 1, detail: "Still there?"))
        let q2Identity = WaitingPromptIdentity(pane: qPane, kind: .question(episode: 2, detail: "Still there?"))
        let osc1Identity = WaitingPromptIdentity(pane: oscPane, kind: .oscPermission(episode: 1, detail: "Approve shell command?"))
        let osc2Identity = WaitingPromptIdentity(pane: oscPane, kind: .oscPermission(episode: 2, detail: "Approve shell command?"))

        coord.refresh(now: t0)
        XCTAssertEqual(coord.state.frontCard?.promptIdentity, osc1Identity)
        coord.deferFront(restoreFocus: false)
        XCTAssertEqual(coord.state.frontCard?.promptIdentity, q1Identity)
        coord.deferFront(restoreFocus: false)
        XCTAssertTrue(coord.state.stack.isEmpty)

        // Without daemon markers, nothing is suspended during the outage.
        connected.remove(remoteHost)
        coord.refresh(now: t0.addingTimeInterval(5))
        XCTAssertTrue(coord.state.suspendedFallbackDeferrals.isEmpty)
        XCTAssertTrue(coord.state.deferredIdentities.isEmpty)

        // On reconnect, ambiguous prompts surface safely with fresh episode numbers.
        connected.insert(remoteHost)
        coord.refresh(now: t0.addingTimeInterval(15))
        XCTAssertEqual(coord.state.stack.map(\.promptIdentity), [osc2Identity, q2Identity])
    }

    func testDeferredQuestionStaysDeferredWhenOnlyMetadataChangesOffline() throws {
        let winCtrl = TerminalWindowController(
            root: .leaf(PaneKey.local(936)),
            focused: PaneKey.local(936),
            zoomed: nil,
            title: "Reconnect Metadata Only",
            contentSize: NSSize(width: 500, height: 320)
        )
        defer { winCtrl.window?.close() }

        let remoteHost = "remote-q-metadata"
        let qPane = PaneKey(remoteHost, 17)
        let t0 = Date(timeIntervalSince1970: 36_000)
        var connected = Set<HostId>([remoteHost])
        let qBefore = try makePaneInfo(
            host: remoteHost, id: 17, status: "NeedsInput", permission: nil,
            message: "Which approach?", topic: "Old topic", turnMs: 1_200,
            blockedKind: "question", updatedAtMs: 36_001_000, statusSinceMs: 36_001_000
        )
        let qAfterMetadata = try makePaneInfo(
            host: remoteHost, id: 17, status: "NeedsInput", permission: nil,
            message: "Which approach?", topic: "Renamed topic", turnMs: 4_500,
            blockedKind: "question", updatedAtMs: 36_009_999, statusSinceMs: 36_001_000
        )
        var activeInfos: [PaneInfo] = [qBefore]

        let coord = makeReconnectCoordinator(
            host: remoteHost,
            controller: winCtrl,
            connected: { connected },
            infos: { activeInfos },
            prompts: { [:] }
        )
        defer { coord.cancelFlushTimer() }

        let q1Identity = WaitingPromptIdentity(pane: qPane, kind: .question(episode: 1, detail: "Which approach?"))
        let q2Identity = WaitingPromptIdentity(pane: qPane, kind: .question(episode: 2, detail: "Which approach?"))

        coord.refresh(now: t0)
        XCTAssertEqual(coord.state.frontCard?.promptIdentity, q1Identity)
        coord.deferFront(restoreFocus: false)
        XCTAssertTrue(coord.state.stack.isEmpty)

        connected.remove(remoteHost)
        coord.refresh(now: t0.addingTimeInterval(5))
        XCTAssertTrue(coord.state.stack.isEmpty)

        // Only topic, turnMs, and updatedAtMs changed; statusSinceMs and detail match -> stay deferred.
        activeInfos = [qAfterMetadata]
        connected.insert(remoteHost)
        coord.refresh(now: t0.addingTimeInterval(15))
        XCTAssertTrue(coord.state.stack.isEmpty)
        XCTAssertTrue(coord.state.suspendedFallbackDeferrals.isEmpty)
        XCTAssertTrue(coord.state.deferredIdentities.contains(q2Identity))
        XCTAssertEqual(coord.state.firstSeenAt[q2Identity], Date(timeIntervalSince1970: 36_001))

        // Confirm PaneStatus decoding preserves statusSinceMs while older payloads stay nil.
        XCTAssertTrue(PaneInfo.singleVariantNames.contains("PaneStatus"))
        XCTAssertTrue(PaneInfo.listVariantNames.contains("PanesWithStatus"))
        XCTAssertEqual(qAfterMetadata.agent?.statusSinceMs, 36_001_000)
        let legacyInfo = try makePaneInfo(
            host: remoteHost, id: 18, status: "NeedsInput", permission: nil,
            message: "Old daemon?", blockedKind: "question", updatedAtMs: 36_001_000
        )
        XCTAssertNil(legacyInfo.agent?.statusSinceMs)
    }

    func testDeferredOSCPermissionSurfacesWhenLeadRecordChangesOffline() throws {
        let winCtrl = TerminalWindowController(
            root: .leaf(PaneKey.local(937)),
            focused: PaneKey.local(937),
            zoomed: nil,
            title: "Reconnect OSC Lead Record Change",
            contentSize: NSSize(width: 500, height: 320)
        )
        defer { winCtrl.window?.close() }

        let remoteHost = "remote-osc-record-change"
        let oscPane = PaneKey(remoteHost, 19)
        let t0 = Date(timeIntervalSince1970: 37_000)
        var connected = Set<HostId>([remoteHost])
        let oscFirst = try makePaneInfo(
            host: remoteHost, id: 19, status: "NeedsInput", permission: nil,
            message: "Approve shell command?", topic: "Deploy",
            blockedKind: "permission", programId: "hook-alpha",
            updatedAtMs: 37_002_000, statusSinceMs: 37_002_000
        )
        let oscDifferentRecord = try makePaneInfo(
            host: remoteHost, id: 19, status: "NeedsInput", permission: nil,
            message: "Approve shell command?", topic: "Deploy",
            blockedKind: "permission", programId: "hook-beta",
            updatedAtMs: 37_002_000, statusSinceMs: 37_002_000
        )
        var activeInfos: [PaneInfo] = [oscFirst]

        let coord = makeReconnectCoordinator(
            host: remoteHost,
            controller: winCtrl,
            connected: { connected },
            infos: { activeInfos },
            prompts: { [:] }
        )
        defer { coord.cancelFlushTimer() }

        let osc1Identity = WaitingPromptIdentity(pane: oscPane, kind: .oscPermission(episode: 1, detail: "Approve shell command?"))
        let osc2Identity = WaitingPromptIdentity(pane: oscPane, kind: .oscPermission(episode: 2, detail: "Approve shell command?"))
        let fallbackKey = BringToMiddleState.FallbackKey(pane: oscPane, kind: .oscPermission)

        coord.refresh(now: t0)
        XCTAssertEqual(coord.state.frontCard?.promptIdentity, osc1Identity)
        coord.deferFront(restoreFocus: false)

        connected.remove(remoteHost)
        coord.refresh(now: t0.addingTimeInterval(5))
        XCTAssertTrue(coord.state.stack.isEmpty)
        XCTAssertEqual(coord.state.suspendedFallbackDeferrals[fallbackKey]?.oscRecordId, "hook-alpha")

        // Identical text, metadata, and statusSinceMs, but a different leadProgram.id -> MUST surface.
        activeInfos = [oscDifferentRecord]
        connected.insert(remoteHost)
        coord.refresh(now: t0.addingTimeInterval(15))
        XCTAssertTrue(coord.state.suspendedFallbackDeferrals.isEmpty)
        XCTAssertEqual(coord.state.stack.map(\.promptIdentity), [osc2Identity])
        XCTAssertFalse(coord.state.deferredIdentities.contains(osc2Identity))
    }

    func testLongFallbackQuestionDifferingAfterDisplayCapSurfacesLiveAndAfterReconnect() throws {
        let winCtrl = TerminalWindowController(
            root: .leaf(PaneKey.local(938)),
            focused: PaneKey.local(938),
            zoomed: nil,
            title: "Reconnect Long Prompt",
            contentSize: NSSize(width: 500, height: 320)
        )
        defer { winCtrl.window?.close() }

        let remoteHost = "remote-q-long-tail"
        let qPane = PaneKey(remoteHost, 20)
        let t0 = Date(timeIntervalSince1970: 38_000)
        var connected = Set<HostId>([remoteHost])
        let sharedPrefix = String(repeating: "x", count: WaitingAgentCandidate.maxDetailScalars)
        let msgA = sharedPrefix + "-tail-A"
        let msgB = sharedPrefix + "-tail-B"
        let qA = try makePaneInfo(
            host: remoteHost, id: 20, status: "NeedsInput", permission: nil,
            message: msgA, blockedKind: "question",
            updatedAtMs: 38_001_000, statusSinceMs: 38_001_000
        )
        let qB = try makePaneInfo(
            host: remoteHost, id: 20, status: "NeedsInput", permission: nil,
            message: msgB, blockedKind: "question",
            updatedAtMs: 38_001_000, statusSinceMs: 38_001_000
        )
        var activeInfos: [PaneInfo] = [qA]

        let coord = makeReconnectCoordinator(
            host: remoteHost,
            controller: winCtrl,
            connected: { connected },
            infos: { activeInfos },
            prompts: { [:] }
        )
        defer { coord.cancelFlushTimer() }

        coord.refresh(now: t0)
        let firstCard = try XCTUnwrap(coord.state.frontCard)
        // Display detail stays truncated to maxDetailScalars + ellipsis.
        XCTAssertEqual(firstCard.detail, sharedPrefix + "\u{2026}")
        XCTAssertEqual(firstCard.comparisonPrompt.agentMessage, msgA)
        coord.deferFront(restoreFocus: false)
        XCTAssertTrue(coord.state.stack.isEmpty)

        // Same first 2,000 display scalars, different tail while connected -> must surface.
        activeInfos = [qB]
        coord.refresh(now: t0.addingTimeInterval(2))
        XCTAssertEqual(coord.state.stack.count, 1)
        XCTAssertEqual(coord.state.frontCard?.comparisonPrompt.agentMessage, msgB)

        // Defer B, disconnect, reconnect with unchanged B -> stays deferred.
        coord.deferFront(restoreFocus: false)
        connected.remove(remoteHost)
        coord.refresh(now: t0.addingTimeInterval(5))
        XCTAssertTrue(coord.state.stack.isEmpty)
        XCTAssertEqual(
            coord.state.suspendedFallbackDeferrals[BringToMiddleState.FallbackKey(pane: qPane, kind: .question)]?.comparisonPrompt.agentMessage,
            msgB
        )

        connected.insert(remoteHost)
        coord.refresh(now: t0.addingTimeInterval(10))
        XCTAssertTrue(coord.state.stack.isEmpty)
        XCTAssertTrue(coord.state.suspendedFallbackDeferrals.isEmpty)

        // Disconnect, reconnect with A (same statusSinceMs & same first 2,000 scalars) -> must surface.
        connected.remove(remoteHost)
        coord.refresh(now: t0.addingTimeInterval(15))
        activeInfos = [qA]
        connected.insert(remoteHost)
        coord.refresh(now: t0.addingTimeInterval(20))
        XCTAssertEqual(coord.state.stack.count, 1)
        XCTAssertEqual(coord.state.frontCard?.comparisonPrompt.agentMessage, msgA)
        XCTAssertEqual(coord.state.frontCard?.detail, sharedPrefix + "\u{2026}")
    }

    func testDeferredOSCPermissionSurfacesWhenLeadProgramTitleOrMessageChangesOffline() throws {
        let winCtrl = TerminalWindowController(
            root: .leaf(PaneKey.local(939)),
            focused: PaneKey.local(939),
            zoomed: nil,
            title: "Reconnect OSC Title Change",
            contentSize: NSSize(width: 500, height: 320)
        )
        defer { winCtrl.window?.close() }

        let remoteHost = "remote-osc-title-change"
        let t0 = Date(timeIntervalSince1970: 39_000)
        var connected = Set<HostId>([remoteHost])
        let oscFirst = try makePaneInfo(
            host: remoteHost, id: 21, status: "NeedsInput", permission: nil,
            message: "Approve command?", blockedKind: "permission",
            programId: "hook-1", programTitle: "Run build", programMessage: "step 1",
            updatedAtMs: 39_001_000, statusSinceMs: 39_001_000
        )
        let oscChangedTitle = try makePaneInfo(
            host: remoteHost, id: 21, status: "NeedsInput", permission: nil,
            message: "Approve command?", blockedKind: "permission",
            programId: "hook-1", programTitle: "Delete files", programMessage: "step 1",
            updatedAtMs: 39_001_000, statusSinceMs: 39_001_000
        )
        var activeInfos: [PaneInfo] = [oscFirst]

        let coord = makeReconnectCoordinator(
            host: remoteHost,
            controller: winCtrl,
            connected: { connected },
            infos: { activeInfos },
            prompts: { [:] }
        )
        defer { coord.cancelFlushTimer() }

        coord.refresh(now: t0)
        XCTAssertEqual(coord.state.stack.count, 1)
        coord.deferFront(restoreFocus: false)

        connected.remove(remoteHost)
        coord.refresh(now: t0.addingTimeInterval(5))
        XCTAssertTrue(coord.state.stack.isEmpty)

        activeInfos = [oscChangedTitle]
        connected.insert(remoteHost)
        coord.refresh(now: t0.addingTimeInterval(10))
        XCTAssertEqual(coord.state.stack.count, 1)
        XCTAssertEqual(coord.state.frontCard?.comparisonPrompt.oscTitle, "Delete files")
    }

    func testDeferredRootOSCRecordSurvivesTitleChangeLiveAndAfterReconnect() throws {
        let winCtrl = TerminalWindowController(
            root: .leaf(PaneKey.local(943)),
            focused: PaneKey.local(943),
            zoomed: nil,
            title: "Root OSC Topic Change",
            contentSize: NSSize(width: 500, height: 320)
        )
        defer { winCtrl.window?.close() }

        let remoteHost = "remote-root-osc-topic"
        let rootPane = PaneKey(remoteHost, 24)
        let t0 = Date(timeIntervalSince1970: 39_500)
        var connected = Set<HostId>([remoteHost])
        let rootFirst = try makePaneInfo(
            host: remoteHost, id: 24, status: "NeedsInput", permission: nil,
            message: "Approve command?", topic: "Old topic", blockedKind: "permission",
            programId: "", programTitle: "Old topic", programMessage: "Approve command?",
            updatedAtMs: 39_501_000, statusSinceMs: 39_501_000
        )
        let rootRenamedLive = try makePaneInfo(
            host: remoteHost, id: 24, status: "NeedsInput", permission: nil,
            message: "Approve command?", topic: "Renamed live topic", blockedKind: "permission",
            programId: "", programTitle: "Renamed live topic", programMessage: "Approve command?",
            updatedAtMs: 39_501_000, statusSinceMs: 39_501_000
        )
        let rootRenamedOffline = try makePaneInfo(
            host: remoteHost, id: 24, status: "NeedsInput", permission: nil,
            message: "Approve command?", topic: "Renamed offline topic", blockedKind: "permission",
            programId: "", programTitle: "Renamed offline topic", programMessage: "Approve command?",
            updatedAtMs: 39_501_000, statusSinceMs: 39_501_000
        )
        var activeInfos: [PaneInfo] = [rootFirst]

        let coord = makeReconnectCoordinator(
            host: remoteHost,
            controller: winCtrl,
            connected: { connected },
            infos: { activeInfos },
            prompts: { [:] }
        )
        defer { coord.cancelFlushTimer() }

        coord.refresh(now: t0)
        let firstCard = try XCTUnwrap(coord.state.frontCard)
        XCTAssertNil(firstCard.comparisonPrompt.oscTitle)
        XCTAssertEqual(firstCard.comparisonPrompt.oscMessage, "Approve command?")
        coord.deferFront(restoreFocus: false)
        XCTAssertTrue(coord.state.stack.isEmpty)

        // Root OSC record topic rename while connected must keep the deferral intact.
        activeInfos = [rootRenamedLive]
        coord.refresh(now: t0.addingTimeInterval(2))
        XCTAssertTrue(coord.state.stack.isEmpty)

        // Root OSC record topic rename while disconnected must still restore the deferral.
        connected.remove(remoteHost)
        coord.refresh(now: t0.addingTimeInterval(5))
        XCTAssertTrue(coord.state.stack.isEmpty)
        let fallbackKey = BringToMiddleState.FallbackKey(pane: rootPane, kind: .oscPermission)
        XCTAssertNil(coord.state.suspendedFallbackDeferrals[fallbackKey]?.comparisonPrompt.oscTitle)

        activeInfos = [rootRenamedOffline]
        connected.insert(remoteHost)
        coord.refresh(now: t0.addingTimeInterval(10))
        XCTAssertTrue(coord.state.stack.isEmpty)
        XCTAssertTrue(coord.state.suspendedFallbackDeferrals.isEmpty)

        // A named OSC record (non-empty id) changing title must still surface live.
        let namedFirst = try makePaneInfo(
            host: remoteHost, id: 25, status: "NeedsInput", permission: nil,
            message: "Approve command?", blockedKind: "permission",
            programId: "hook-named", programTitle: "Run build", programMessage: "step 1",
            updatedAtMs: 39_502_000, statusSinceMs: 39_502_000
        )
        let namedRenamed = try makePaneInfo(
            host: remoteHost, id: 25, status: "NeedsInput", permission: nil,
            message: "Approve command?", blockedKind: "permission",
            programId: "hook-named", programTitle: "Delete files", programMessage: "step 1",
            updatedAtMs: 39_502_000, statusSinceMs: 39_502_000
        )
        activeInfos = [rootRenamedOffline, namedFirst]
        coord.refresh(now: t0.addingTimeInterval(12))
        XCTAssertEqual(coord.state.frontCard?.pane, PaneKey(remoteHost, 25))
        XCTAssertEqual(coord.state.frontCard?.comparisonPrompt.oscTitle, "Run build")
        coord.deferFront(restoreFocus: false)
        XCTAssertTrue(coord.state.stack.isEmpty)

        activeInfos = [rootRenamedOffline, namedRenamed]
        coord.refresh(now: t0.addingTimeInterval(14))
        XCTAssertEqual(coord.state.stack.count, 1)
        XCTAssertEqual(coord.state.frontCard?.pane, PaneKey(remoteHost, 25))
        XCTAssertEqual(coord.state.frontCard?.comparisonPrompt.oscTitle, "Delete files")
    }

    func testLegacyDaemonUpdatedAtMarkerPreservesUnchangedAndReopensChanged() throws {
        let winCtrl = TerminalWindowController(
            root: .leaf(PaneKey.local(940)),
            focused: PaneKey.local(940),
            zoomed: nil,
            title: "Reconnect Legacy Daemon",
            contentSize: NSSize(width: 500, height: 320)
        )
        defer { winCtrl.window?.close() }

        let remoteHost = "remote-legacy-daemon"
        let qPane = PaneKey(remoteHost, 22)
        let oscPane = PaneKey(remoteHost, 23)
        let t0 = Date(timeIntervalSince1970: 40_000)
        var connected = Set<HostId>([remoteHost])
        let qLegacy = try makePaneInfo(
            host: remoteHost, id: 22, status: "NeedsInput", permission: nil,
            message: "Legacy question?", blockedKind: "question",
            updatedAtMs: 40_001_000, statusSinceMs: nil
        )
        let oscLegacy = try makePaneInfo(
            host: remoteHost, id: 23, status: "NeedsInput", permission: nil,
            message: "Legacy permission?", blockedKind: "permission",
            programId: "legacy-hook", updatedAtMs: 40_002_000, statusSinceMs: nil
        )
        var activeInfos: [PaneInfo] = [qLegacy, oscLegacy]

        let coord = makeReconnectCoordinator(
            host: remoteHost,
            controller: winCtrl,
            connected: { connected },
            infos: { activeInfos },
            prompts: { [:] }
        )
        defer { coord.cancelFlushTimer() }

        coord.refresh(now: t0)
        XCTAssertEqual(coord.state.stack.count, 2)
        coord.deferFront(restoreFocus: false)
        coord.deferFront(restoreFocus: false)
        XCTAssertTrue(coord.state.stack.isEmpty)

        // Disconnect suspends both using explicit .updatedAt provenance.
        connected.remove(remoteHost)
        coord.refresh(now: t0.addingTimeInterval(5))
        XCTAssertEqual(
            coord.state.suspendedFallbackDeferrals[BringToMiddleState.FallbackKey(pane: qPane, kind: .question)]?.daemonMarker,
            .updatedAt(40_001_000)
        )
        XCTAssertEqual(
            coord.state.suspendedFallbackDeferrals[BringToMiddleState.FallbackKey(pane: oscPane, kind: .oscPermission)]?.daemonMarker,
            .updatedAt(40_002_000)
        )

        // Unchanged legacy timestamps keep both deferred across reconnect.
        connected.insert(remoteHost)
        coord.refresh(now: t0.addingTimeInterval(10))
        XCTAssertTrue(coord.state.stack.isEmpty)
        XCTAssertTrue(coord.state.suspendedFallbackDeferrals.isEmpty)

        // Increased updatedAtMs with identical wording reopens both cards.
        let qLegacyNewer = try makePaneInfo(
            host: remoteHost, id: 22, status: "NeedsInput", permission: nil,
            message: "Legacy question?", blockedKind: "question",
            updatedAtMs: 40_001_001, statusSinceMs: nil
        )
        let oscLegacyNewer = try makePaneInfo(
            host: remoteHost, id: 23, status: "NeedsInput", permission: nil,
            message: "Legacy permission?", blockedKind: "permission",
            programId: "legacy-hook", updatedAtMs: 40_002_001, statusSinceMs: nil
        )
        connected.remove(remoteHost)
        coord.refresh(now: t0.addingTimeInterval(15))
        activeInfos = [qLegacyNewer, oscLegacyNewer]
        connected.insert(remoteHost)
        coord.refresh(now: t0.addingTimeInterval(20))
        XCTAssertEqual(Set(coord.state.stack.map(\.pane)), Set([qPane, oscPane]))
    }

    func testFallbackDaemonMarkerProvenanceMismatchDoesNotRestoreDeferral() throws {
        let winCtrl = TerminalWindowController(
            root: .leaf(PaneKey.local(941)),
            focused: PaneKey.local(941),
            zoomed: nil,
            title: "Reconnect Marker Provenance",
            contentSize: NSSize(width: 500, height: 320)
        )
        defer { winCtrl.window?.close() }

        let remoteHost = "remote-marker-provenance"
        let qPane = PaneKey(remoteHost, 24)
        let t0 = Date(timeIntervalSince1970: 41_000)
        var connected = Set<HostId>([remoteHost])
        let qUpdatedAt = try makePaneInfo(
            host: remoteHost, id: 24, status: "NeedsInput", permission: nil,
            message: "Same timestamp?", blockedKind: "question",
            updatedAtMs: 1_000, statusSinceMs: nil
        )
        let qStatusSince = try makePaneInfo(
            host: remoteHost, id: 24, status: "NeedsInput", permission: nil,
            message: "Same timestamp?", blockedKind: "question",
            updatedAtMs: 1_000, statusSinceMs: 1_000
        )
        var activeInfos: [PaneInfo] = [qUpdatedAt]

        let coord = makeReconnectCoordinator(
            host: remoteHost,
            controller: winCtrl,
            connected: { connected },
            infos: { activeInfos },
            prompts: { [:] }
        )
        defer { coord.cancelFlushTimer() }

        coord.refresh(now: t0)
        coord.deferFront(restoreFocus: false)
        XCTAssertTrue(coord.state.stack.isEmpty)

        connected.remove(remoteHost)
        coord.refresh(now: t0.addingTimeInterval(5))
        XCTAssertEqual(
            coord.state.suspendedFallbackDeferrals[BringToMiddleState.FallbackKey(pane: qPane, kind: .question)]?.daemonMarker,
            .updatedAt(1_000)
        )

        // Daemon upgraded to report statusSinceMs with the same numeric value -> must NOT match .updatedAt(1_000).
        activeInfos = [qStatusSince]
        connected.insert(remoteHost)
        coord.refresh(now: t0.addingTimeInterval(10))
        XCTAssertEqual(coord.state.stack.map(\.pane), [qPane])
        XCTAssertEqual(coord.state.frontCard?.daemonMarker, .statusSince(1_000))
        XCTAssertTrue(coord.state.suspendedFallbackDeferrals.isEmpty)
    }

    func testRemoteWaitingCardsHiddenWhileReconciliationPending() throws {
        let remoteHost = "remote-reconciling-test"
        let activePane = PaneKey.local(950)
        let localWaiterKey = PaneKey.local(951)
        let remoteWaiterKey = PaneKey(remoteHost, 10)

        let remoteInfo = try makePaneInfo(
            host: remoteHost, id: 10, status: "NeedsInput", permission: 55,
            message: "Stale remote prompt?", blockedKind: "permission", updatedAtMs: 1_000
        )
        let localInfo = try makePaneInfo(
            host: localHost, id: 951, status: "NeedsInput", permission: nil,
            message: "Live local question?", blockedKind: "question", updatedAtMs: 5_000
        )

        let winCtrl = TerminalWindowController(
            root: .leaf(activePane),
            focused: activePane,
            zoomed: nil,
            title: "Reconciliation Readiness",
            contentSize: NSSize(width: 500, height: 320)
        )
        defer { winCtrl.window?.close() }

        let sm = SessionManager.shared
        let savedPanes = sm.panes
        let savedWorkspaces = sm.workspaces
        let savedReconciling = sm.reconcilingRemoteEpochs
        defer {
            sm.panes = savedPanes
            sm.workspaces = savedWorkspaces
            sm.reconcilingRemoteEpochs = savedReconciling
        }

        let remoteWS = Workspace(
            id: 99_950,
            name: "Remote Test",
            hiddenTabs: [TabLayout(title: "Remote BG", root: .pane(remoteWaiterKey), focused: remoteWaiterKey.id)],
            host: remoteHost
        )
        let localWS = Workspace(
            id: 99_951,
            name: "Local Test",
            hiddenTabs: [TabLayout(title: "Local BG", root: .pane(localWaiterKey), focused: localWaiterKey.id)],
            host: localHost
        )
        sm.panes[remoteWaiterKey] = remoteInfo
        sm.panes[localWaiterKey] = localInfo
        sm.workspaces = [remoteWS, localWS]
        sm.reconcilingRemoteEpochs[remoteHost] = 7

        // Direct check of the single readiness predicate.
        XCTAssertFalse(BringToMiddleCoordinator.isHostReady(
            remoteHost,
            isHostConnected: { _ in true },
            reconcilingRemoteEpochs: [remoteHost: 7]
        ))
        XCTAssertTrue(BringToMiddleCoordinator.isHostReady(
            localHost,
            isHostConnected: { _ in true },
            reconcilingRemoteEpochs: [localHost: 7]
        ))
        XCTAssertFalse(BringToMiddleCoordinator.isHostReady(
            remoteHost,
            isHostConnected: { _ in false },
            reconcilingRemoteEpochs: [:]
        ))
        XCTAssertTrue(BringToMiddleCoordinator.isHostReady(
            remoteHost,
            isHostConnected: { _ in true },
            reconcilingRemoteEpochs: [:]
        ))

        let coord = BringToMiddleCoordinator()
        coord.activeControllerProvider = { winCtrl }
        coord.isHostConnected = { _ in true }
        coord.candidateProvider = nil
        defer { coord.cancelFlushTimer() }

        // While connected AND reconciling, refresh and Peek skip the stale older remote waiter
        // in favor of the live local waiter.
        coord.refresh(now: Date(timeIntervalSince1970: 10))
        XCTAssertEqual(coord.state.stack.map(\.pane), [localWaiterKey])

        coord.peekNextWaiting(from: winCtrl)
        XCTAssertEqual(coord.state.frontCard?.pane, localWaiterKey)

        // When no live waiter exists, refresh and Peek both stay empty while reconciling.
        sm.workspaces = [remoteWS]
        coord.refresh(now: Date(timeIntervalSince1970: 11))
        XCTAssertTrue(coord.state.stack.isEmpty)
        XCTAssertTrue(coord.state.pending.isEmpty)
        coord.peekNextWaiting(from: winCtrl)
        XCTAssertTrue(coord.state.stack.isEmpty)

        // Once reconciliation finishes, the remote waiter is eligible again.
        sm.reconcilingRemoteEpochs.removeValue(forKey: remoteHost)
        coord.refresh(now: Date(timeIntervalSince1970: 12))
        XCTAssertEqual(coord.state.frontCard?.pane, remoteWaiterKey)

        coord.deferFront(restoreFocus: false)
        XCTAssertTrue(coord.state.stack.isEmpty)
        coord.peekNextWaiting(from: winCtrl)
        XCTAssertEqual(coord.state.frontCard?.pane, remoteWaiterKey)
    }

    func testPermissionDockActionsReflowAndRemainReachableInNarrowInspectorLayout() throws {
        let pA = PaneKey.local(941)
        let pPerm = PaneKey.local(942)
        let ctrl = TerminalWindowController(
            root: .leaf(pA),
            focused: pA,
            zoomed: nil,
            title: "Narrow Inspector",
            contentSize: NSSize(width: 240, height: 220)
        )
        defer { ctrl.window?.close() }
        ctrl.setInspector(open: true, mode: .tasks)
        ctrl.content.layoutPanes()

        let prompt = PermissionPrompt(
            pane: pPerm,
            id: 77,
            title: "Claude",
            body: "Run command",
            verbatimRequest: "echo hello world"
        )
        let permCandidate = WaitingAgentCandidate(
            pane: pPerm,
            kind: .permission,
            promptIdentity: WaitingPromptIdentity(pane: pPerm, kind: .permission(77)),
            waitingSince: Date(),
            isBackground: true,
            prompt: prompt,
            hostLabel: nil,
            tabTitle: "BG Tab",
            agentName: "Claude",
            title: "Claude",
            detail: "Run command"
        )

        let savedSupportsActions = PendingPermissionStore.shared.supportsPermissionActions
        PendingPermissionStore.shared.supportsPermissionActions = { _ in true }
        defer { PendingPermissionStore.shared.supportsPermissionActions = savedSupportsActions }

        let coord = BringToMiddleCoordinator()
        coord.activeControllerProvider = { ctrl }
        coord.isHostConnected = { _ in true }
        coord.candidateProvider = { _ in [permCandidate] }
        coord.refresh(now: Date())
        coord.model.dockState.adopt(prompt.identity)

        let overlay = try XCTUnwrap(ctrl.waitingAgentOverlayIfLoaded)
        // Exercise narrow inspector split width (240pt window with inspector open) and ensure
        // the hosted card stays strictly inside the overlay bounds for both default and denial modes.
        for denialOpen in [false, true] {
            coord.model.dockState.denyReasonOpen = denialOpen
            overlay.refreshLayout()
            let hostFrame = overlay.hostingFrameForTesting
            XCTAssertGreaterThanOrEqual(hostFrame.minX, 0)
            XCTAssertGreaterThanOrEqual(hostFrame.minY, 0)
            XCTAssertLessThanOrEqual(hostFrame.maxX, overlay.bounds.width + 0.5)
            XCTAssertLessThanOrEqual(hostFrame.maxY, overlay.bounds.height + 0.5)
        }

        // Verify InlinePermissionDock actually reflows (grows vertically while staying within width)
        // at narrow pane widths, both for the action row and with the denial reason editor open.
        func dockFittingSize(width: CGFloat, denyReasonOpen: Bool) -> CGSize {
            var state = InlinePermissionDock.DockState()
            state.adopt(prompt.identity)
            state.denyReasonOpen = denyReasonOpen
            let controller = NSHostingController(
                rootView: InlinePermissionDock(
                    prompt: prompt,
                    agentName: "Claude",
                    agentStatus: .needsInput,
                    supportsPermissionActions: true,
                    supportsInterrupt: true,
                    showWorkingInterruptPill: false,
                    isSubmitting: false,
                    isInterrupting: false,
                    errorMessage: nil,
                    chrome: TerminalView.currentChromeColors(),
                    dockState: .constant(state),
                    onAction: { _ in },
                    onInterrupt: {}
                )
            )
            return controller.sizeThatFits(in: CGSize(width: width, height: 600))
        }

        let wideActions = dockFittingSize(width: 520, denyReasonOpen: false)
        let narrowActions = dockFittingSize(width: 200, denyReasonOpen: false)
        XCTAssertGreaterThan(
            narrowActions.height,
            wideActions.height,
            "narrow action row must wrap onto multiple rows instead of clipping horizontally"
        )
        XCTAssertLessThanOrEqual(narrowActions.width, 200.5)

        let narrowDenial = dockFittingSize(width: 200, denyReasonOpen: true)
        XCTAssertGreaterThan(
            narrowDenial.height,
            narrowActions.height,
            "denial editor must stack cleanly and stay reachable inside narrow width"
        )
        XCTAssertLessThanOrEqual(narrowDenial.width, 200.5)
    }

    private func makeRemoteCandidate(
        host: HostId,
        paneNumber: UInt64,
        kind: WaitingAgentKind,
        promptId: UInt64,
        waitingSince: Date
    ) -> WaitingAgentCandidate {
        let key = PaneKey(host, paneNumber)
        let prompt = PermissionPrompt(
            pane: key,
            id: promptId,
            title: "Claude",
            body: "Run tool?",
            verbatimRequest: "echo ok",
            receivedAt: waitingSince
        )
        return WaitingAgentCandidate(
            pane: key,
            kind: kind,
            promptIdentity: WaitingPromptIdentity(pane: key, kind: .permission(promptId)),
            waitingSince: waitingSince,
            isBackground: true,
            prompt: prompt,
            hostLabel: host,
            tabTitle: "Tab \(paneNumber)",
            agentName: "Claude",
            title: "Title",
            detail: "Run tool?"
        )
    }
}
