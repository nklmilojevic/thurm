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
            json["programs"] = [
                [
                    "state": "blocked",
                    "kind": blockedKind,
                ],
            ]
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

        // Non-overlay window (overlay not loaded/visible) returns false.
        var fresh = BringToMiddleState()
        fresh.reconcile(candidates: [pCard], now: t0, config: BringToMiddleConfig(enabled: true, pauseMs: 800))
        XCTAssertFalse(coord.handleEscapeKey(in: window))

        // Populate coordinator stack & attach overlay.
        coord.model.adoptStack([pCard], now: t0)
        controller.syncWaitingAgentOverlay(visible: true)
        let overlay = try XCTUnwrap(controller.waitingAgentOverlayIfLoaded)
        XCTAssertFalse(overlay.isHidden)
        XCTAssertNotNil(overlay.superview)

        // Use a real coordinator state with a card via peekNextWaiting on a helper or reconcile-via-state.
        let paneInfo = try makePaneInfo(id: 9102, status: "NeedsInput", permission: 5, updatedAtMs: 8000)
        SessionManager.shared.panes[paneInfo.key] = paneInfo
        defer { SessionManager.shared.panes.removeValue(forKey: paneInfo.key) }

        // Put card directly into coord.state via refresh? Wait — use a real background tab or test via key checks.
        // Without modifying SessionManager tabs, verify overlay-attached empty-stack returns false:
        XCTAssertFalse(coord.handleEscapeKey(in: window))

        // Verify quick controller returns false:
        let quick = TerminalWindowController(
            root: .leaf(PaneKey.local(9103)),
            focused: PaneKey.local(9103),
            zoomed: nil,
            title: "Quick",
            contentSize: NSSize(width: 400, height: 240),
            quick: true
        )
        defer { quick.window?.close() }
        XCTAssertFalse(coord.handleEscapeKey(in: try XCTUnwrap(quick.window)))

        // Populate coord.state.stack via candidateProvider (no global SessionManager mutation).
        coord.candidateProvider = { _ in [pCard] }
        coord.refresh(now: t0)
        XCTAssertEqual(coord.state.stack.map(\.pane), [pCard.pane])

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

        // Render fallback view model cleanly via NSHostingView.
        let model = WaitingAgentOverlayModel(chrome: TerminalView.currentChromeColors())
        model.adoptStack([oscCandidate], now: t0)
        let host = NSHostingView(
            rootView: WaitingAgentOverlayStackView(
                model: model,
                onPromote: { _ in },
                onDefer: {},
                onJump: {},
                onSubmitReply: {},
                onFocusRequested: { _ in }
            )
        )
        host.frame = NSRect(x: 0, y: 0, width: 480, height: 300)
        host.layoutSubtreeIfNeeded()
        XCTAssertGreaterThan(host.fittingSize.width, 0)
        XCTAssertGreaterThan(host.fittingSize.height, 0)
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
        pendingCompletion?(.failure(DirtyError()))
        XCTAssertTrue(coord.model.isSendingReply)
        XCTAssertEqual(coord.model.replyDraft.text, "draft-for-q2")
        XCTAssertNil(coord.model.replyError)

        // Error on matching card IS sanitized and length-capped.
        coord.model.adoptStack([try XCTUnwrap(coord.state.frontCard)], now: t0.addingTimeInterval(4))
        coord.model.isSendingReply = true
        pendingCompletion?(.failure(DirtyError()))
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
        var announced: [String] = []
        let coord = BringToMiddleCoordinator()
        coord.activeControllerProvider = { nil }
        coord.announcementPoster = { announced.append($0) }

        coord.scheduleFlush(after: 5.0)
        let genAfterSchedule = coord.flushGeneration
        XCTAssertTrue(coord.hasPendingFlush)

        coord.refresh(now: Date())
        XCTAssertFalse(coord.hasPendingFlush)
        XCTAssertFalse(coord.isAgeTimerRunning)
        XCTAssertGreaterThan(coord.flushGeneration, genAfterSchedule)
        XCTAssertTrue(coord.model.stack.isEmpty)
        XCTAssertTrue(announced.isEmpty)

        // Calling promote while no regular window is open suppresses announcements.
        coord.promote(pane: PaneKey.local(71))
        XCTAssertTrue(announced.isEmpty)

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
        XCTAssertEqual(winCtrl.waitingAgentOverlayIfLoaded?.isHidden, false)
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
}
