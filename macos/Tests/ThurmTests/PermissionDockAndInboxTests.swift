import AppKit
import Metal
import XCTest
@testable import Thurm

@MainActor
final class PermissionDockAndInboxTests: XCTestCase {
    private var savedPanes: [PaneKey: PaneInfo] = [:]
    private var savedConfig = AppConfig()
    private var savedIsConnected: (@MainActor (HostId) -> Bool)!
    private var savedSupportsPending: (@MainActor (HostId) -> Bool)!
    private var savedSupportsActions: (@MainActor (HostId) -> Bool)!
    private var savedSupportsInterrupt: (@MainActor (HostId) -> Bool)!
    private var savedFetchPending: (@MainActor (PaneKey, @escaping @MainActor @Sendable (Result<PermissionPrompt?, PermissionRequestError>) -> Void) -> Void)!
    private var savedAnswerRPC: (@MainActor (PaneKey, UInt64, PermissionAction, @escaping @MainActor @Sendable (Result<Void, PermissionRequestError>) -> Void) -> Void)!
    private var savedInterruptRPC: (@MainActor (PaneKey, @escaping @MainActor @Sendable (InterruptOutcome) -> Void) -> Void)!
    private var savedPaneInfoProvider: (@MainActor (PaneKey) -> PaneInfo?)!
    private var savedWithdrawNotif: (@MainActor (PaneKey) -> Void)!
    private var savedMarkInteraction: (@MainActor (PaneKey) -> Void)!
    private var savedRefreshAfterStale: (@MainActor (PaneKey) -> Void)!

    override func setUp() async throws {
        try await super.setUp()
        _ = NSApplication.shared
        savedPanes = SessionManager.shared.panes
        savedConfig = SessionManager.shared.config
        let store = PendingPermissionStore.shared
        savedIsConnected = store.isConnected
        savedSupportsPending = store.supportsPendingPrompt
        savedSupportsActions = store.supportsPermissionActions
        savedSupportsInterrupt = store.supportsAgentInterrupt
        savedFetchPending = store.fetchPendingPrompt
        savedAnswerRPC = store.answerPermissionRPC
        savedInterruptRPC = store.interruptAgentRPC
        savedPaneInfoProvider = store.paneInfoProvider
        savedWithdrawNotif = store.withdrawPermissionNotification
        savedMarkInteraction = store.markUserInteraction
        savedRefreshAfterStale = store.refreshPaneAfterStale
    }

    override func tearDown() async throws {
        let store = PendingPermissionStore.shared
        store.isConnected = savedIsConnected
        store.supportsPendingPrompt = savedSupportsPending
        store.supportsPermissionActions = savedSupportsActions
        store.supportsAgentInterrupt = savedSupportsInterrupt
        store.fetchPendingPrompt = savedFetchPending
        store.answerPermissionRPC = savedAnswerRPC
        store.interruptAgentRPC = savedInterruptRPC
        store.paneInfoProvider = savedPaneInfoProvider
        store.withdrawPermissionNotification = savedWithdrawNotif
        store.markUserInteraction = savedMarkInteraction
        store.refreshPaneAfterStale = savedRefreshAfterStale
        store.evictHost(localHost)
        store.evictHost("devbox")
        store.evictHost("prod")
        SessionManager.shared.panes = savedPanes
        SessionManager.shared.config = savedConfig
        try await super.tearDown()
    }

    private func requireMetal() throws {
        try XCTSkipIf(MTLCreateSystemDefaultDevice() == nil, "no Metal device")
        _ = try XCTUnwrap(MetalContext.shared, "Metal pipeline initialization failed")
    }

    private func makePaneInfo(
        host: HostId = localHost,
        id: UInt64,
        alive: Bool = true,
        agentKind: String? = "claude",
        agentName: String = "Claude",
        status: String = "NeedsInput",
        permission: UInt64? = nil,
        message: String? = nil,
        blockedKind: String? = nil,
        updatedAtMs: UInt64? = nil
    ) throws -> PaneInfo {
        var json: [String: Any] = [
            "id": id,
            "title": "Pane \(id)",
            "alive": alive,
            "cwd": "/tmp/project",
        ]
        if let agentKind {
            var agent: [String: Any] = [
                "kind": agentKind,
                "name": agentName,
                "status": status,
                "hooked": true,
            ]
            if let permission {
                agent["permission"] = permission
            }
            if let message {
                agent["message"] = message
            }
            json["agent"] = agent
        }
        if let blockedKind {
            json["programs"] = [[
                "id": "prog",
                "state": "blocked",
                "kind": blockedKind,
                "seen": false,
            ]]
        }
        if let updatedAtMs {
            let wrapped: [String: Any] = ["info": json, "updated_at_ms": updatedAtMs]
            return try XCTUnwrap(PaneInfo(json: wrapped, host: host))
        }
        return try XCTUnwrap(PaneInfo(json: json, host: host))
    }

    // MARK: 1. Sanitization & Verbatim Allow Safety

    func testSanitizeDenialReasonMatchesDaemonParity() {
        XCTAssertEqual(
            PermissionAction.sanitizeDenialReason("  line1\r\nline2\nline3\r  "),
            .success("line1 line2 line3")
        )

        XCTAssertEqual(PermissionAction.sanitizeDenialReason(""), .failure(.empty))
        XCTAssertEqual(PermissionAction.sanitizeDenialReason("  \r\n\t "), .failure(.controlCharacters))
        XCTAssertEqual(PermissionAction.sanitizeDenialReason("   \n  "), .failure(.empty))

        // C0 & C1 control characters rejected.
        for bad in ["bad\u{0000}null", "bad\u{0007}bell", "bad\u{001B}esc", "bad\u{007F}del", "bad\u{0085}nel", "bad\u{009F}apc"] {
            XCTAssertEqual(PermissionAction.sanitizeDenialReason(bad), .failure(.controlCharacters), "Failed for \(bad.debugDescription)")
        }

        // 4096 UTF-8 byte boundary (multi-byte).
        let exact4096 = String(repeating: "é", count: 2048) // 2 bytes each = 4096 bytes
        XCTAssertEqual(exact4096.utf8.count, 4096)
        XCTAssertEqual(PermissionAction.sanitizeDenialReason(exact4096), .success(exact4096))

        let over4097 = exact4096 + "a"
        XCTAssertEqual(over4097.utf8.count, 4097)
        XCTAssertEqual(PermissionAction.sanitizeDenialReason(over4097), .failure(.tooLong))
    }

    func testVerbatimRequestGuardEnforcesAllowSafety() {
        let pane = PaneKey.local(1)
        let missing = PermissionPrompt(pane: pane, id: 10, title: "Claude", body: "Needs Bash", verbatimRequest: nil)
        let blank = PermissionPrompt(pane: pane, id: 10, title: "Claude", body: "Needs Bash", verbatimRequest: "   \n\t ")
        let valid = PermissionPrompt(pane: pane, id: 10, title: "Claude", body: "Needs Bash", verbatimRequest: "Bash: rm -rf build")

        XCTAssertFalse(missing.hasVerbatimRequest)
        XCTAssertNil(missing.trimmedVerbatimRequest)
        XCTAssertFalse(InlinePermissionDock.canAllow(missing))
        XCTAssertFalse(InlinePermissionDock.canAllowForSession(missing, supportsPermissionActions: true))

        XCTAssertFalse(blank.hasVerbatimRequest)
        XCTAssertFalse(InlinePermissionDock.canAllow(blank))

        XCTAssertTrue(valid.hasVerbatimRequest)
        XCTAssertEqual(valid.trimmedVerbatimRequest, "Bash: rm -rf build")
        XCTAssertTrue(InlinePermissionDock.canAllow(valid))
        XCTAssertTrue(InlinePermissionDock.canAllowForSession(valid, supportsPermissionActions: true))
        XCTAssertFalse(InlinePermissionDock.canAllowForSession(valid, supportsPermissionActions: false))
    }

    func testCoreErrorClassifiers() {
        XCTAssertEqual(Core.classifyInterruptReply("Ok"), .interrupted)
        XCTAssertEqual(Core.classifyInterruptReply(["error": "pane input belongs to an attached terminal"]), .attachedTerminal)
        XCTAssertEqual(Core.classifyInterruptReply(["error": "no working agent in pane"]), .noWorkingAgent)
        XCTAssertEqual(Core.classifyInterruptReply(["error": "no such pane: 42"]), .paneExited)
        XCTAssertEqual(Core.classifyInterruptReply(["error": "pane is no longer running"]), .paneExited)
        XCTAssertEqual(Core.classifyInterruptReply(["error": "unknown request"]), .unsupported)
        XCTAssertEqual(Core.classifyInterruptReply(nil), .unreachable)

        XCTAssertEqual(PermissionRequestError.fromDaemonError("that permission prompt is no longer showing"), .stalePrompt)
        XCTAssertEqual(PermissionRequestError.fromDaemonError("no such pane: 7"), .stalePrompt)
        XCTAssertEqual(PermissionRequestError.fromDaemonError("pane input belongs to an attached terminal"), .attachedTerminal)
        XCTAssertEqual(PermissionRequestError.fromDaemonError("this permission prompt does not offer session approval"), .sessionApprovalUnsupported)
        XCTAssertEqual(PermissionRequestError.fromDaemonError("this permission prompt does not accept a denial reason"), .denialReasonUnsupported)
    }

    // MARK: 2. PendingPermissionStore Event Lifecycle, PaneRead & Hydration

    func testNotifyEventPreservesVerbatimRequestAndPaneReadDoesNotWithdrawPrompt() throws {
        let store = PendingPermissionStore.shared
        store.isConnected = { _ in true }
        store.supportsPendingPrompt = { _ in true }
        store.supportsPermissionActions = { _ in true }

        let pLocal = PaneKey.local(7)
        let pRemote = PaneKey("devbox", 7)
        SessionManager.shared.panes[pLocal] = try makePaneInfo(host: localHost, id: 7, permission: 101)
        SessionManager.shared.panes[pRemote] = try makePaneInfo(host: "devbox", id: 7, permission: 202)

        SessionManager.shared.coreDidReceiveEvent("Notify", payload: [
            "pane": 7,
            "title": "Claude",
            "body": "wants to run Bash",
            "permission": 101,
            "sound": "Glass",
            "request": "Bash: git status",
        ], host: localHost)

        SessionManager.shared.coreDidReceiveEvent("Notify", payload: [
            "pane": 7,
            "title": "Codex",
            "body": "wants to edit file",
            "permission": 202,
            "sound": NSNull(),
            "request": "Write: src/main.rs",
        ], host: "devbox")

        XCTAssertEqual(store.prompts[pLocal]?.verbatimRequest, "Bash: git status")
        XCTAssertEqual(store.prompts[pRemote]?.verbatimRequest, "Write: src/main.rs")

        // Subsequent Notify for same (pane, id) without `request` must preserve cached verbatim request.
        store.recordNotifyPrompt(pane: pLocal, title: "Claude", body: "summary", permission: 101, request: nil)
        XCTAssertEqual(store.prompts[pLocal]?.verbatimRequest, "Bash: git status")

        // CRITICAL: PaneRead MUST NOT withdraw active permission prompts!
        SessionManager.shared.coreDidReceiveEvent("PaneRead", payload: ["pane": 7], host: localHost)
        XCTAssertEqual(store.prompts[pLocal]?.id, 101)
        XCTAssertEqual(store.prompts[pRemote]?.id, 202)

        // PaneExited on local clears local:7 ONLY, leaving devbox:7 intact.
        SessionManager.shared.coreDidReceiveEvent("PaneExited", payload: ["pane": 7, "code": 0], host: localHost)
        XCTAssertNil(store.prompts[pLocal])
        XCTAssertEqual(store.prompts[pRemote]?.id, 202)

        // PaneClosed on devbox clears devbox:7.
        SessionManager.shared.coreDidReceiveEvent("PaneClosed", payload: ["pane": 7], host: "devbox")
        XCTAssertNil(store.prompts[pRemote])
    }

    func testPaneInfoHydrationSingleFlightAndHostEpochRaceGuard() throws {
        var panes: [PaneKey: PaneInfo] = [:]
        var fetchedCompletions: [(PaneKey, @MainActor @Sendable (Result<PermissionPrompt?, PermissionRequestError>) -> Void)] = []

        let store = PendingPermissionStore(
            isConnected: { _ in true },
            supportsPendingPrompt: { _ in true },
            supportsPermissionActions: { _ in true },
            supportsAgentInterrupt: { _ in true },
            fetchPendingPrompt: { pane, completion in
                fetchedCompletions.append((pane, completion))
            },
            answerPermissionRPC: { _, _, _, _ in },
            interruptAgentRPC: { _, _ in },
            paneInfoProvider: { panes[$0] },
            withdrawPermissionNotification: { _ in },
            markUserInteraction: { _ in },
            refreshPaneAfterStale: { _ in }
        )

        let key = PaneKey("devbox", 12)
        let info = try makePaneInfo(host: "devbox", id: 12, permission: 55)
        panes[key] = info

        // Two consecutive PaneInfo ticks before fetch completes -> single GetPendingPrompt RPC.
        store.syncPaneInfo(info)
        store.syncPaneInfo(info)
        XCTAssertEqual(fetchedCompletions.count, 1)

        // Host disconnects before callback arrives -> epoch increments; stale callback must be ignored!
        let oldCompletion = fetchedCompletions[0].1
        store.evictHost("devbox")
        XCTAssertEqual(store.epoch(for: "devbox"), 1)
        oldCompletion(.success(PermissionPrompt(pane: key, id: 55, title: "Claude", body: "", verbatimRequest: "Bash: stale")))
        XCTAssertNil(store.prompts[key])

        // Reconnect: syncFromPanes hydrates again in new epoch.
        store.syncFromPanes([info], hostFilter: "devbox")
        XCTAssertEqual(fetchedCompletions.count, 2)
        fetchedCompletions[1].1(.success(PermissionPrompt(pane: key, id: 55, title: "Claude", body: "", verbatimRequest: "Bash: fresh")))
        XCTAssertEqual(store.prompts[key]?.verbatimRequest, "Bash: fresh")

        // Further PaneInfo with same id and cached verbatim request does NOT re-fetch.
        store.syncPaneInfo(info)
        XCTAssertEqual(fetchedCompletions.count, 2)

        // Clearing permission on PaneInfo withdraws prompt.
        let cleared = try makePaneInfo(host: "devbox", id: 12, status: "Working", permission: nil)
        panes[key] = cleared
        store.syncPaneInfo(cleared)
        XCTAssertNil(store.prompts[key])
    }

    private func failureError(_ result: Result<Void, PermissionRequestError>?) -> PermissionRequestError? {
        if case .failure(let err) = result { return err }
        return nil
    }

    func testNoSilentDowngradeAndAllowSafetyAndStalePromptWithdrawal() throws {
        var panes: [PaneKey: PaneInfo] = [:]
        var sentAnswers: [(PaneKey, UInt64, PermissionAction)] = []
        var answerReply: Result<Void, PermissionRequestError> = .success(())
        var staleRefreshes = 0
        var withdrawnNotifs = 0
        var supportsActions = false

        let store = PendingPermissionStore(
            isConnected: { _ in true },
            supportsPendingPrompt: { _ in true },
            supportsPermissionActions: { _ in supportsActions },
            supportsAgentInterrupt: { _ in true },
            fetchPendingPrompt: { _, _ in },
            answerPermissionRPC: { pane, promptId, action, completion in
                sentAnswers.append((pane, promptId, action))
                completion(answerReply)
            },
            interruptAgentRPC: { _, _ in },
            paneInfoProvider: { panes[$0] },
            withdrawPermissionNotification: { _ in withdrawnNotifs += 1 },
            markUserInteraction: { _ in },
            refreshPaneAfterStale: { _ in staleRefreshes += 1 }
        )

        let pane = PaneKey.local(3)
        panes[pane] = try makePaneInfo(id: 3, permission: 99)
        store.recordNotifyPrompt(pane: pane, title: "Claude", body: "Needs approval", permission: 99, request: nil)

        // AllowOnce refused without verbatim request.
        var outcome: Result<Void, PermissionRequestError>?
        store.answerPermission(pane: pane, promptId: 99, action: .allowOnce) { outcome = $0 }
        XCTAssertTrue(sentAnswers.isEmpty)
        if case .failure = outcome {} else { XCTFail("Expected failure without verbatim request") }

        // Populate verbatim request; legacy daemon (!supportsActions) must refuse AllowForSession & DenyWithReason.
        store.recordNotifyPrompt(pane: pane, title: "Claude", body: "Needs approval", permission: 99, request: "Bash: ls")
        store.answerPermission(pane: pane, promptId: 99, action: .allowForSession) { outcome = $0 }
        XCTAssertEqual(failureError(outcome), .unsupported)
        XCTAssertTrue(sentAnswers.isEmpty)

        store.answerPermission(pane: pane, promptId: 99, action: .denyWithReason("use rg")) { outcome = $0 }
        XCTAssertEqual(failureError(outcome), .unsupported)
        XCTAssertTrue(sentAnswers.isEmpty)

        // Enable modern capability; attachedTerminal keeps prompt visible with error.
        supportsActions = true
        answerReply = .failure(.attachedTerminal)
        store.answerPermission(pane: pane, promptId: 99, action: .allowForSession) { outcome = $0 }
        XCTAssertEqual(sentAnswers.count, 1)
        XCTAssertEqual(failureError(outcome), .attachedTerminal)
        XCTAssertNotNil(store.prompts[pane])
        XCTAssertNotNil(store.lastErrors[pane])

        // Stale prompt clears prompt, withdraws OS notification, and triggers pane refresh.
        answerReply = .failure(.stalePrompt)
        store.answerPermission(pane: pane, promptId: 99, action: .deny) { outcome = $0 }
        XCTAssertEqual(failureError(outcome), .stalePrompt)
        XCTAssertNil(store.prompts[pane])
        XCTAssertEqual(withdrawnNotifs, 1)
        XCTAssertEqual(staleRefreshes, 1)
    }

    // MARK: 3. DockState & Non-Resizing TerminalView Overlay

    func testDockStateAutoExpandsAndResetsOnPromptIdentityChange() {
        var state = InlinePermissionDock.DockState()
        let id1 = PromptIdentity(pane: .local(1), id: 10)
        let id2 = PromptIdentity(pane: .local(1), id: 11)
        let idRemote = PromptIdentity(pane: PaneKey("devbox", 1), id: 10)

        state.adopt(id1)
        state.isCollapsed = true
        state.denyReasonOpen = true
        state.denyReasonDraft = "draft"
        state.validationError = "err"

        // Same identity preserves user state.
        state.adopt(id1)
        XCTAssertTrue(state.isCollapsed)
        XCTAssertTrue(state.denyReasonOpen)
        XCTAssertEqual(state.denyReasonDraft, "draft")

        // New prompt ID auto-expands and clears draft/error.
        state.adopt(id2)
        XCTAssertFalse(state.isCollapsed)
        XCTAssertFalse(state.denyReasonOpen)
        XCTAssertEqual(state.denyReasonDraft, "")
        XCTAssertNil(state.validationError)

        // Same numeric ID on different host is a distinct PromptIdentity.
        state.isCollapsed = true
        state.adopt(idRemote)
        XCTAssertFalse(state.isCollapsed)
    }

    func testTerminalOverlayDoesNotResizeTerminalViewAndStacksCleanlyWithoutStealingHiddenFocus() throws {
        try requireMetal()
        let p1 = PaneKey.local(801)
        let store = PendingPermissionStore.shared
        store.isConnected = { _ in true }
        store.supportsPendingPrompt = { _ in true }
        store.supportsPermissionActions = { _ in true }
        store.supportsAgentInterrupt = { _ in true }

        let info = try makePaneInfo(id: 801, status: "NeedsInput", permission: 44)
        SessionManager.shared.panes[p1] = info
        store.recordNotifyPrompt(pane: p1, title: "Claude", body: "Needs Bash", permission: 44, request: "Bash: pwd")

        let tab = TabItem(root: .leaf(p1), focused: p1, zoomed: nil)
        let wc = TerminalWindowController(tabs: [tab], selectedIndex: 0, contentSize: NSSize(width: 900, height: 600))
        defer { wc.keySequenceController.teardown(); tab.content.detachAll(); wc.close() }

        let content = tab.content
        content.layoutPanes()
        let tv = try XCTUnwrap(content.views[p1])
        let initialBounds = tv.bounds
        let initialFrame = tv.frame

        tv.updatePermissionDockOverlay()
        let dock = try XCTUnwrap(tv.permissionDockOverlay)
        XCTAssertFalse(dock.isHidden)
        XCTAssertGreaterThan(dock.frame.height, 40)
        // TerminalView.bounds & frame MUST NEVER shrink (no SIGWINCH!).
        XCTAssertEqual(tv.bounds, initialBounds)
        XCTAssertEqual(tv.frame, initialFrame)

        // Pointer & scroll events inside dock must be absorbed and never reach TerminalView.
        let clickPoint = NSPoint(x: dock.frame.midX, y: dock.frame.midY)
        let windowClickPoint = tv.convert(clickPoint, to: nil)
        XCTAssertTrue(tv.hitTest(clickPoint)?.isDescendant(of: dock) == true)
        if let mouseEv = NSEvent.mouseEvent(
            with: .leftMouseDown,
            location: windowClickPoint,
            modifierFlags: [],
            timestamp: 0,
            windowNumber: wc.window?.windowNumber ?? 0,
            context: nil,
            eventNumber: 0,
            clickCount: 1,
            pressure: 1
        ) {
            dock.mouseDown(with: mouseEv)
            XCTAssertNil(tv.pressedButton)
        }

        // Copy mode pill & toast must stack above the permission dock without overlapping it.
        tv.copyModeState = CopyModeState(
            active: true,
            selectionKind: nil,
            pending: .g,
            count: nil,
            searchQuery: "err",
            searchForward: true,
            matchCount: 2,
            focusedMatchIndex: 0,
            cursorRow: 0,
            cursorCol: 0,
            totalRows: 24,
            viewportTopRow: 0,
            viewportRows: 24,
            cols: 80
        )
        tv.updateCopyModeOverlay()
        tv.showToast("Copied")
        tv.layoutOverlays()

        let pill = try XCTUnwrap(tv.copyModePill)
        let toast = try XCTUnwrap(tv.toastView)
        XCTAssertLessThanOrEqual(pill.frame.maxY, dock.frame.minY)
        XCTAssertLessThanOrEqual(toast.frame.maxY, pill.frame.minY)

        // When Chat mode hides TerminalView, dock overlay hides and focus restoration never targets hidden TerminalView.
        SessionManager.shared.agentStreamCapabilityChecker = { _ in true }
        content.setChatActive(true, for: p1, userInitiated: true)
        XCTAssertTrue(tv.isHidden)
        XCTAssertTrue(dock.isHidden)

        tv.restoreFocusAfterPermissionDockInput()
        XCTAssertFalse(wc.window?.firstResponder === tv, "Hidden TerminalView must never become firstResponder")
    }

    // MARK: 4. Attention Inbox Aggregation, Capture Polling & Single-Key Triage

    func testAttentionInboxAggregationAndPermissionFirstPrecedence() throws {
        let dead = PaneKey.local(1)
        let workingPlain = PaneKey.local(2)
        let failed = PaneKey.local(3)
        let question = PaneKey.local(4)
        let workingWithPerm = PaneKey("devbox", 5)
        let idle = PaneKey.local(6)
        let done = PaneKey.local(7)

        let panes: [PaneKey: PaneInfo] = [
            dead: try makePaneInfo(id: 1, alive: false, status: "NeedsInput", permission: 99),
            workingPlain: try makePaneInfo(id: 2, alive: true, status: "Working", permission: nil),
            failed: try makePaneInfo(id: 3, alive: true, status: "Error", permission: nil, message: "Exit 1"),
            question: try makePaneInfo(id: 4, alive: true, status: "NeedsInput", permission: nil, blockedKind: "question"),
            // Permission-first precedence: even while status == "Working", permission != nil puts it first!
            workingWithPerm: try makePaneInfo(host: "devbox", id: 5, alive: true, agentKind: "codex", agentName: "Codex", status: "Working", permission: 500),
            idle: try makePaneInfo(id: 6, alive: true, status: "Idle", permission: nil),
            done: try makePaneInfo(id: 7, alive: true, status: "Done", permission: nil),
        ]

        let prompts: [PaneKey: PermissionPrompt] = [
            workingWithPerm: PermissionPrompt(pane: workingWithPerm, id: 500, title: "Codex", body: "Needs Bash", verbatimRequest: "Bash: cargo test"),
        ]

        let built = AgentAttentionInboxBuilder.buildItems(
            panes: panes,
            orderedKeys: [dead, workingPlain, failed, question, workingWithPerm, idle, done],
            prompts: prompts,
            workspaceNames: [workingWithPerm: "infra"]
        )

        XCTAssertEqual(built.primary.map(\.pane), [workingWithPerm, question, failed])
        XCTAssertEqual(built.working.map(\.pane), [workingPlain])
        XCTAssertEqual(built.primary.first?.hostLabel, "devbox")
        XCTAssertEqual(built.primary.first?.workspaceName, "infra")
        if case .permission(let p) = built.primary.first?.kind {
            XCTAssertEqual(p?.verbatimRequest, "Bash: cargo test")
        } else {
            XCTFail("Expected .permission classification")
        }
    }

    func testAttentionInboxSingleFlightCaptureAndSingleKeyTriage() throws {
        var panes: [PaneKey: PaneInfo] = [:]
        var sentAnswers: [(PaneKey, UInt64, PermissionAction)] = []
        var sentInterrupts: [PaneKey] = []
        var captureRequests: [(PaneKey, Int, @MainActor @Sendable (String?) -> Void)] = []
        var supportsActions = true
        var supportsInterrupt = true
        var jumpedTo: PaneKey?
        var restoredFocusCount = 0

        let store = PendingPermissionStore(
            isConnected: { _ in true },
            supportsPendingPrompt: { _ in true },
            supportsPermissionActions: { _ in supportsActions },
            supportsAgentInterrupt: { _ in supportsInterrupt },
            fetchPendingPrompt: { _, _ in },
            answerPermissionRPC: { pane, promptId, action, completion in
                sentAnswers.append((pane, promptId, action))
                completion(.success(()))
            },
            interruptAgentRPC: { pane, completion in
                sentInterrupts.append(pane)
                completion(.interrupted)
            },
            paneInfoProvider: { panes[$0] },
            withdrawPermissionNotification: { _ in },
            markUserInteraction: { _ in },
            refreshPaneAfterStale: { _ in }
        )

        let pUnverified = PaneKey.local(10)
        let pVerified = PaneKey("devbox", 11)
        let pWorking = PaneKey.local(12)

        panes[pUnverified] = try makePaneInfo(id: 10, status: "NeedsInput", permission: 100)
        panes[pVerified] = try makePaneInfo(host: "devbox", id: 11, status: "NeedsInput", permission: 200)
        panes[pWorking] = try makePaneInfo(id: 12, status: "Working", permission: nil)

        store.recordNotifyPrompt(pane: pUnverified, title: "Claude", body: "summary", permission: 100, request: nil)
        store.recordNotifyPrompt(pane: pVerified, title: "Codex", body: "summary", permission: 200, request: "Bash: git diff")

        let model = AgentAttentionInboxModel(
            permissionStore: store,
            isConnected: { _ in true },
            paneInfoProvider: { panes[$0] },
            captureTail: { pane, lines, completion in
                captureRequests.append((pane, lines, completion))
            }
        )
        model.onJumpToPane = { jumpedTo = $0 }
        model.onDismissAndRestoreFocus = { restoredFocusCount += 1 }

        func rebuild() {
            let built = AgentAttentionInboxBuilder.buildItems(
                panes: panes,
                orderedKeys: [pUnverified, pVerified, pWorking],
                prompts: store.prompts
            )
            model.reconcileItems(primary: built.primary, working: built.working)
        }

        rebuild()
        XCTAssertEqual(model.selectedPane, pUnverified)

        // Single-flight capture polling: second poll while first is in flight is skipped.
        model.pollSelectedCaptureIfNeeded()
        model.pollSelectedCaptureIfNeeded()
        XCTAssertEqual(captureRequests.count, 1)
        XCTAssertEqual(captureRequests[0].1, 40)
        captureRequests[0].2("tail output")
        XCTAssertEqual(model.capturePreviews[pUnverified], "tail output")

        // Unverified prompt blocks 'y' and 'a', but allows 'n'.
        XCTAssertTrue(model.handleKey(.character("y")))
        XCTAssertTrue(model.handleKey(.character("a")))
        XCTAssertTrue(sentAnswers.isEmpty)

        // Move down to pVerified via 'j', then back via 'k', then down via downArrow.
        XCTAssertTrue(model.handleKey(.character("j")))
        XCTAssertEqual(model.selectedPane, pVerified)

        // Enter Deny with Reason mode via 'r': single-key triage must suspend so 'y'/'a'/'q' go to text field!
        XCTAssertTrue(model.handleKey(.character("r")))
        XCTAssertTrue(model.isEditingDenialReason)
        XCTAssertFalse(model.handleKey(.character("y")))
        XCTAssertFalse(model.handleKey(.character("q")))
        XCTAssertEqual(restoredFocusCount, 0)

        // Empty submit fails validation without exiting reason mode.
        model.denyReasonDraft = "   "
        XCTAssertTrue(model.handleKey(.returnKey))
        XCTAssertNotNil(model.validationError)
        XCTAssertTrue(model.isEditingDenialReason)

        // Esc exits reason mode WITHOUT dismissing Inbox.
        XCTAssertTrue(model.handleKey(.escape))
        XCTAssertFalse(model.isEditingDenialReason)
        XCTAssertEqual(restoredFocusCount, 0)

        // Selection preserved across background list update.
        rebuild()
        XCTAssertEqual(model.selectedPane, pVerified)

        // 'a' (Allow for Session) succeeds with verbatim request + CAP_PERMISSION_ACTIONS.
        XCTAssertTrue(model.handleKey(.character("a")))
        XCTAssertEqual(sentAnswers.count, 1)
        XCTAssertEqual(sentAnswers[0].0, pVerified)
        XCTAssertEqual(sentAnswers[0].2, .allowForSession)

        // Legacy daemon (!supportsActions) must NOT allow 'a' or 'r'.
        supportsActions = false
        store.recordNotifyPrompt(pane: pVerified, title: "Codex", body: "summary", permission: 201, request: "Bash: ls")
        panes[pVerified] = try makePaneInfo(host: "devbox", id: 11, status: "NeedsInput", permission: 201)
        rebuild()
        XCTAssertTrue(model.handleKey(.character("a")))
        XCTAssertTrue(model.handleKey(.character("r")))
        XCTAssertFalse(model.isEditingDenialReason)
        XCTAssertEqual(sentAnswers.count, 1)

        // 'y' works on legacy daemon when verbatim request is present.
        XCTAssertTrue(model.handleKey(.character("y")))
        XCTAssertEqual(sentAnswers.count, 2)
        XCTAssertEqual(sentAnswers[1].2, .allowOnce)

        // Navigate to working item and press 'x' to interrupt (refused when !supportsInterrupt, succeeds when true).
        model.selectPane(pWorking)
        supportsInterrupt = false
        XCTAssertTrue(model.handleKey(.character("x")))
        XCTAssertTrue(sentInterrupts.isEmpty)

        supportsInterrupt = true
        XCTAssertTrue(model.handleKey(.character("x")))
        XCTAssertEqual(sentInterrupts, [pWorking])

        // Return jumps to pane; 'q' dismisses & restores focus.
        XCTAssertTrue(model.handleKey(.returnKey))
        XCTAssertEqual(jumpedTo, pWorking)
        XCTAssertTrue(model.handleKey(.character("q")))
        XCTAssertEqual(restoredFocusCount, 1)
    }

    func testMainMenuIncludesAgentAttentionInboxWithoutShortcutCollisions() throws {
        _ = NSApplication.shared
        let main = MainMenu.build()
        MainMenu.applyKeys([:], commands: [], in: main)

        let item = try XCTUnwrap(MainMenu.item(forAction: "agent_attention_inbox", in: main))
        XCTAssertEqual(item.title, "Agent Attention Inbox…")
        XCTAssertEqual(item.keyEquivalent, "i")
        let expectedMods: NSEvent.ModifierFlags = [.command, .shift]
        XCTAssertEqual(item.keyEquivalentModifierMask, expectedMods)
        XCTAssertEqual(item.action, #selector(AppDelegate.showAgentAttentionInbox(_:)))

        // Confirm Cmd+Opt+I stays bound to secure_keyboard_entry and Cmd+Shift+I maps to agent_attention_inbox.
        XCTAssertEqual(
            MainMenu.keyedItem("i", [.command, .shift], in: main)?.identifier,
            MainMenu.actionIdentifier("agent_attention_inbox")
        )
        XCTAssertEqual(
            MainMenu.keyedItem("i", [.command, .option], in: main)?.identifier,
            MainMenu.actionIdentifier("secure_keyboard_entry")
        )
    }

    func testWindowDidResignKeyClosesInboxWithoutStealingFocusToSourceController() throws {
        try requireMetal()
        let p1 = PaneKey.local(802)
        SessionManager.shared.panes[p1] = try makePaneInfo(id: 802, status: "NeedsInput", permission: 55)

        let tab = TabItem(root: .leaf(p1), focused: p1, zoomed: nil)
        let wc = TerminalWindowController(tabs: [tab], selectedIndex: 0, contentSize: NSSize(width: 800, height: 500))
        defer { wc.keySequenceController.teardown(); tab.content.detachAll(); wc.close() }

        let tv = try XCTUnwrap(tab.content.views[p1])
        let sourceWindow = try XCTUnwrap(wc.window)
        let otherWindow = NSWindow(
            contentRect: NSRect(x: 100, y: 100, width: 400, height: 300),
            styleMask: [.titled],
            backing: .buffered,
            defer: false
        )
        otherWindow.isReleasedWhenClosed = false
        defer { otherWindow.close() }

        let inbox = AgentAttentionInboxController()
        defer { inbox.closeWithoutRestoringFocus() }

        inbox.show(from: wc)
        let panel = try XCTUnwrap(inbox.inboxPanelForTesting)
        XCTAssertTrue(inbox.isVisible)
        XCTAssertTrue(inbox.sourceController === wc)

        // Simulate user clicking another window / switching apps: source window loses focus.
        sourceWindow.makeFirstResponder(nil)
        otherWindow.orderFront(nil)
        inbox.windowDidResignKey(Notification(name: NSWindow.didResignKeyNotification, object: panel))

        XCTAssertFalse(inbox.isVisible)
        XCTAssertNil(inbox.sourceController)
        XCTAssertFalse(sourceWindow.firstResponder === tv, "windowDidResignKey must not restore/steal focus back to sourceController")

        // Explicit closeAndRestoreFocus() (e.g. Esc / q / Cmd+Shift+I) MUST still restore focus.
        inbox.show(from: wc)
        XCTAssertTrue(inbox.isVisible)
        sourceWindow.makeFirstResponder(nil)
        inbox.closeAndRestoreFocus()
        XCTAssertFalse(inbox.isVisible)
        XCTAssertTrue(sourceWindow.firstResponder === tv)
    }

    func testInboxPanelDefersReturnDuringIMECompositionAndDockRestoresFocusWhenClearedExternally() throws {
        try requireMetal()
        let p1 = PaneKey.local(803)
        let store = PendingPermissionStore.shared
        store.isConnected = { _ in true }
        store.supportsPendingPrompt = { _ in true }
        store.supportsPermissionActions = { _ in true }
        store.supportsAgentInterrupt = { _ in true }

        let info = try makePaneInfo(id: 803, status: "NeedsInput", permission: 77)
        SessionManager.shared.panes[p1] = info
        store.recordNotifyPrompt(pane: p1, title: "Claude", body: "Needs Bash", permission: 77, request: "Bash: pwd")

        // 1. IME marked-text composition in InboxPanel must not be intercepted on Return.
        let inbox = AgentAttentionInboxController()
        defer { inbox.closeWithoutRestoringFocus() }
        inbox.show(from: nil)
        let built = AgentAttentionInboxBuilder.buildItems(
            panes: [p1: info],
            orderedKeys: [p1],
            prompts: store.prompts
        )
        inbox.model.reconcileItems(primary: built.primary, working: built.working)
        inbox.model.enterDenialReasonMode()
        XCTAssertTrue(inbox.model.isEditingDenialReason)

        let panel = try XCTUnwrap(inbox.inboxPanelForTesting)
        let imeView = NSTextView(frame: NSRect(x: 0, y: 0, width: 200, height: 30))
        panel.contentView = imeView
        panel.makeFirstResponder(imeView)
        imeView.setMarkedText("あ", selectedRange: NSRange(location: 1, length: 0), replacementRange: NSRange(location: NSNotFound, length: 0))
        XCTAssertTrue(imeView.hasMarkedText())

        let returnEvent = try XCTUnwrap(NSEvent.keyEvent(
            with: .keyDown,
            location: .zero,
            modifierFlags: [],
            timestamp: 0,
            windowNumber: panel.windowNumber,
            context: nil,
            characters: "\r",
            charactersIgnoringModifiers: "\r",
            isARepeat: false,
            keyCode: 36
        ))
        XCTAssertFalse(panel.performKeyEquivalent(with: returnEvent))
        XCTAssertTrue(inbox.model.isEditingDenialReason)

        // 2. External clearing of prompt while dock child holds first responder restores focus to TerminalView.
        let tab = TabItem(root: .leaf(p1), focused: p1, zoomed: nil)
        let wc = TerminalWindowController(tabs: [tab], selectedIndex: 0, contentSize: NSSize(width: 800, height: 500))
        defer { wc.keySequenceController.teardown(); tab.content.detachAll(); wc.close() }
        tab.content.layoutPanes()
        let tv = try XCTUnwrap(tab.content.views[p1])
        tv.updatePermissionDockOverlay()
        let dock = try XCTUnwrap(tv.permissionDockOverlay)
        let dockEditor = NSTextView(frame: NSRect(x: 0, y: 0, width: 100, height: 24))
        dock.addSubview(dockEditor)
        wc.window?.makeFirstResponder(dockEditor)
        XCTAssertTrue(wc.window?.firstResponder === dockEditor)

        store.evictPane(p1)
        SessionManager.shared.panes[p1] = try makePaneInfo(id: 803, status: "Idle", permission: nil)
        tv.updatePermissionDockOverlay()
        XCTAssertTrue(dock.isHidden)
        XCTAssertEqual(dock.model.info?.agent?.status, .idle)
        XCTAssertTrue(wc.window?.firstResponder === tv)
    }

    func testReconcileItemsExitsDenialReasonModeOnPromptChangeOrTransitionOutOfPermission() throws {
        var panes: [PaneKey: PaneInfo] = [:]
        var sentInterrupts: [PaneKey] = []
        var dismissCount = 0

        let store = PendingPermissionStore(
            isConnected: { _ in true },
            supportsPendingPrompt: { _ in true },
            supportsPermissionActions: { _ in true },
            supportsAgentInterrupt: { _ in true },
            fetchPendingPrompt: { _, _ in },
            answerPermissionRPC: { _, _, _, completion in completion(.success(())) },
            interruptAgentRPC: { pane, completion in
                sentInterrupts.append(pane)
                completion(.interrupted)
            },
            paneInfoProvider: { panes[$0] },
            withdrawPermissionNotification: { _ in },
            markUserInteraction: { _ in },
            refreshPaneAfterStale: { _ in }
        )

        let p1 = PaneKey.local(804)
        panes[p1] = try makePaneInfo(id: 804, status: "NeedsInput", permission: 100)
        store.recordNotifyPrompt(pane: p1, title: "Claude", body: "summary", permission: 100, request: nil)

        let model = AgentAttentionInboxModel(
            permissionStore: store,
            isConnected: { _ in true },
            paneInfoProvider: { panes[$0] },
            captureTail: { _, _, completion in completion(nil) }
        )
        model.onDismissAndRestoreFocus = { dismissCount += 1 }

        func rebuild() {
            let built = AgentAttentionInboxBuilder.buildItems(
                panes: panes,
                orderedKeys: [p1],
                prompts: store.prompts
            )
            model.reconcileItems(primary: built.primary, working: built.working)
        }

        rebuild()
        XCTAssertTrue(model.handleKey(.character("r")))
        XCTAssertTrue(model.isEditingDenialReason)
        model.denyReasonDraft = "old draft"

        // Same prompt ID hydrating verbatim request MUST preserve denial reason editing state.
        store.recordNotifyPrompt(pane: p1, title: "Claude", body: "summary", permission: 100, request: "Bash: ls")
        rebuild()
        XCTAssertTrue(model.isEditingDenialReason)
        XCTAssertEqual(model.denyReasonDraft, "old draft")

        // New prompt ID on the same pane MUST exit denial reason mode and clear stale draft.
        panes[p1] = try makePaneInfo(id: 804, status: "NeedsInput", permission: 101)
        store.recordNotifyPrompt(pane: p1, title: "Claude", body: "next", permission: 101, request: "Bash: pwd")
        rebuild()
        XCTAssertFalse(model.isEditingDenialReason)
        XCTAssertEqual(model.denyReasonDraft, "")

        // Re-enter reason mode on prompt 101, then transition same pane to Working -> must exit and allow 'x'.
        XCTAssertTrue(model.handleKey(.character("r")))
        XCTAssertTrue(model.isEditingDenialReason)
        model.denyReasonDraft = "stale"

        panes[p1] = try makePaneInfo(id: 804, status: "Working", permission: nil)
        store.syncPaneInfo(panes[p1]!)
        rebuild()
        XCTAssertFalse(model.isEditingDenialReason)
        XCTAssertEqual(model.denyReasonDraft, "")
        XCTAssertTrue(model.handleKey(.character("x")))
        XCTAssertEqual(sentInterrupts, [p1])
        XCTAssertTrue(model.handleKey(.character("q")))
        XCTAssertEqual(dismissCount, 1)
    }

    func testInboxPanelRoutesTriageShortcutsWhenNonEditableTextSelectionViewIsFirstResponder() throws {
        var panes: [PaneKey: PaneInfo] = [:]
        var sentAnswers: [(PaneKey, UInt64, PermissionAction)] = []

        let store = PendingPermissionStore(
            isConnected: { _ in true },
            supportsPendingPrompt: { _ in true },
            supportsPermissionActions: { _ in true },
            supportsAgentInterrupt: { _ in true },
            fetchPendingPrompt: { _, _ in },
            answerPermissionRPC: { pane, promptId, action, completion in
                sentAnswers.append((pane, promptId, action))
                completion(.success(()))
            },
            interruptAgentRPC: { _, _ in },
            paneInfoProvider: { panes[$0] },
            withdrawPermissionNotification: { _ in },
            markUserInteraction: { _ in },
            refreshPaneAfterStale: { _ in }
        )

        let p1 = PaneKey.local(805)
        let p2 = PaneKey.local(806)
        panes[p1] = try makePaneInfo(id: 805, status: "NeedsInput", permission: 100)
        panes[p2] = try makePaneInfo(id: 806, status: "NeedsInput", permission: 200)
        store.recordNotifyPrompt(pane: p1, title: "Claude", body: "Needs Bash", permission: 100, request: "Bash: pwd")
        store.recordNotifyPrompt(pane: p2, title: "Codex", body: "Needs Bash", permission: 200, request: "Bash: ls")

        let inbox = AgentAttentionInboxController(
            model: AgentAttentionInboxModel(
                permissionStore: store,
                isConnected: { _ in true },
                paneInfoProvider: { panes[$0] },
                captureTail: { _, _, completion in completion(nil) }
            )
        )
        defer { inbox.closeWithoutRestoringFocus() }
        inbox.show(from: nil)

        let built = AgentAttentionInboxBuilder.buildItems(
            panes: panes,
            orderedKeys: [p1, p2],
            prompts: store.prompts
        )
        inbox.model.reconcileItems(primary: built.primary, working: built.working)
        XCTAssertEqual(inbox.model.selectedPane, p1)

        // Simulate SwiftUI `.textSelection(.enabled)` making a non-editable NSTextView firstResponder.
        let panel = try XCTUnwrap(inbox.inboxPanelForTesting)
        let textSelectionView = NSTextView(frame: NSRect(x: 0, y: 0, width: 200, height: 40))
        textSelectionView.isEditable = false
        textSelectionView.isSelectable = true
        textSelectionView.string = "Bash: pwd"
        panel.contentView = textSelectionView
        panel.makeFirstResponder(textSelectionView)
        XCTAssertTrue(panel.firstResponder === textSelectionView)

        let jEvent = try XCTUnwrap(NSEvent.keyEvent(
            with: .keyDown,
            location: .zero,
            modifierFlags: [],
            timestamp: 0,
            windowNumber: panel.windowNumber,
            context: nil,
            characters: "j",
            charactersIgnoringModifiers: "j",
            isARepeat: false,
            keyCode: 38
        ))
        panel.sendEvent(jEvent)
        XCTAssertEqual(inbox.model.selectedPane, p2)

        let yEvent = try XCTUnwrap(NSEvent.keyEvent(
            with: .keyDown,
            location: .zero,
            modifierFlags: [],
            timestamp: 0,
            windowNumber: panel.windowNumber,
            context: nil,
            characters: "y",
            charactersIgnoringModifiers: "y",
            isARepeat: false,
            keyCode: 16
        ))
        panel.sendEvent(yEvent)
        XCTAssertEqual(sentAnswers.count, 1)
        XCTAssertEqual(sentAnswers[0].0, p2)
        XCTAssertEqual(sentAnswers[0].1, 200)
        XCTAssertEqual(sentAnswers[0].2, .allowOnce)

        // Cmd+C must still bypass triage and reach the selection responder without submitting anything.
        let cmdCEvent = try XCTUnwrap(NSEvent.keyEvent(
            with: .keyDown,
            location: .zero,
            modifierFlags: [.command],
            timestamp: 0,
            windowNumber: panel.windowNumber,
            context: nil,
            characters: "c",
            charactersIgnoringModifiers: "c",
            isARepeat: false,
            keyCode: 8
        ))
        panel.sendEvent(cmdCEvent)
        XCTAssertEqual(sentAnswers.count, 1)
    }

    func testEffectivePromptConsistentWithInboxWhenNotifyArrivesBeforePaneInfo() throws {
        var panes: [PaneKey: PaneInfo] = [:]
        var sentAnswers: [(PaneKey, UInt64, PermissionAction)] = []

        let store = PendingPermissionStore(
            isConnected: { _ in true },
            supportsPendingPrompt: { _ in true },
            supportsPermissionActions: { _ in true },
            supportsAgentInterrupt: { _ in true },
            fetchPendingPrompt: { _, _ in },
            answerPermissionRPC: { pane, promptId, action, completion in
                sentAnswers.append((pane, promptId, action))
                completion(.success(()))
            },
            interruptAgentRPC: { _, _ in },
            paneInfoProvider: { panes[$0] },
            withdrawPermissionNotification: { _ in },
            markUserInteraction: { _ in },
            refreshPaneAfterStale: { _ in }
        )

        let p1 = PaneKey.local(807)
        let infoBeforePerm = try makePaneInfo(id: 807, alive: true, status: "NeedsInput", permission: nil)
        panes[p1] = infoBeforePerm
        store.recordNotifyPrompt(pane: p1, title: "Claude", body: "Needs Bash", permission: 88, request: "Bash: echo hi")

        // Both InboxBuilder and PendingPermissionStore.effectivePrompt must expose the cached verbatim prompt.
        let built = AgentAttentionInboxBuilder.buildItems(panes: panes, orderedKeys: [p1], prompts: store.prompts)
        guard case .permission(let inboxPrompt) = built.primary.first?.kind else {
            XCTFail("Expected .permission classification")
            return
        }
        let storePrompt = store.effectivePrompt(for: p1, info: infoBeforePerm)
        XCTAssertEqual(inboxPrompt?.id, 88)
        XCTAssertEqual(storePrompt?.id, 88)
        XCTAssertEqual(storePrompt?.verbatimRequest, "Bash: echo hi")

        var answerResult: Result<Void, PermissionRequestError>?
        store.answerPermission(pane: p1, promptId: 88, action: .allowOnce) { answerResult = $0 }
        if case .success = answerResult {} else {
            XCTFail("Expected AllowOnce to succeed when NotifyPrompt arrived before PaneInfo, got \(String(describing: answerResult))")
        }
        XCTAssertEqual(sentAnswers.count, 1)

        // Dead pane (!alive) must still suppress cached prompt.
        store.recordNotifyPrompt(pane: p1, title: "Claude", body: "Needs Bash", permission: 89, request: "Bash: pwd")
        let deadInfo = try makePaneInfo(id: 807, alive: false, status: "NeedsInput", permission: nil)
        XCTAssertNil(store.effectivePrompt(for: p1, info: deadInfo))
    }
}
