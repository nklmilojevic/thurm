import AppKit
import Combine
import CoreGraphics
import ImageIO
import Observation
import os
import SwiftUI
import UniformTypeIdentifiers
import XCTest
@testable import Thurm

@MainActor
final class AuditMacOSAgentChatPerfTests: XCTestCase {
    private var savedHasCap: (@MainActor (HostId, String) -> Bool)!
    private var savedIsConn: (@MainActor (HostId) -> Bool)!
    private var savedReqAsync: (@MainActor (Any, HostId, TimeInterval, @escaping @MainActor @Sendable (Any?) -> Void) -> Void)!
    private var savedSendOneWay: (@MainActor (Any, HostId) -> Void)!
    private var savedPanes: [PaneKey: PaneInfo] = [:]
    private var savedAnnouncementPoster: (@MainActor (String) -> Void)!

    override func setUp() async throws {
        try await super.setUp()
        _ = NSApplication.shared
        savedHasCap = AgentStreamStore.shared.hasCapability
        savedIsConn = AgentStreamStore.shared.isConnected
        savedReqAsync = AgentStreamStore.shared.requestAsync
        savedSendOneWay = AgentStreamStore.shared.sendOneWay
        savedPanes = SessionManager.shared.panes
        savedAnnouncementPoster = InlinePermissionDock.announcementPoster
    }

    override func tearDown() async throws {
        InlinePermissionDock.announcementPoster = savedAnnouncementPoster
        AgentStreamStore.shared.hasCapability = savedHasCap
        AgentStreamStore.shared.isConnected = savedIsConn
        AgentStreamStore.shared.requestAsync = savedReqAsync
        AgentStreamStore.shared.sendOneWay = savedSendOneWay
        SessionManager.shared.panes = savedPanes
        AgentStreamStore.shared.clearHost("audit-host-a")
        AgentStreamStore.shared.clearHost("audit-host-b")
        AgentStreamStore.shared.clearPane(.local(9801))
        AgentStreamStore.shared.clearPane(.local(9802))
        try await super.tearDown()
    }

    private func makePaneInfo(
        host: HostId = localHost,
        id: UInt64,
        status: String = "Working",
        permission: UInt64? = nil,
        message: String = "Working",
        cwd: String = "/tmp/project",
        gitRoot: String? = "/tmp/project"
    ) throws -> PaneInfo {
        var json: [String: Any] = [
            "id": id,
            "title": "Pane \(id)",
            "alive": true,
            "cwd": cwd,
        ]
        if let gitRoot {
            json["git"] = ["root": gitRoot, "branch": "main"]
        }
        var agent: [String: Any] = [
            "kind": "claude",
            "name": "Claude",
            "status": status,
            "message": message,
        ]
        if let permission {
            agent["permission"] = permission
        }
        json["agent"] = agent
        return try XCTUnwrap(PaneInfo(json: json, host: host))
    }

    private func makeTinyPNGData(width: Int = 4, height: Int = 4) throws -> Data {
        let colorSpace = CGColorSpaceCreateDeviceRGB()
        guard let ctx = CGContext(
            data: nil,
            width: width,
            height: height,
            bitsPerComponent: 8,
            bytesPerRow: width * 4,
            space: colorSpace,
            bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue
        ) else {
            throw NSError(domain: "AuditTests", code: 1)
        }
        ctx.setFillColor(CGColor(red: 0.2, green: 0.6, blue: 0.9, alpha: 1.0))
        ctx.fill(CGRect(x: 0, y: 0, width: width, height: height))
        let cg = try XCTUnwrap(ctx.makeImage())
        let data = NSMutableData()
        let dest = try XCTUnwrap(CGImageDestinationCreateWithData(data, UTType.png.identifier as CFString, 1, nil))
        CGImageDestinationAddImage(dest, cg, nil)
        XCTAssertTrue(CGImageDestinationFinalize(dest))
        return data as Data
    }

    // MARK: 1. P0 — ComposerDraftState & ViewModel Isolation

    func testComposerDraftMutationsDoNotInvalidatePaneViewModel() {
        let vm = AgentChatPaneViewModel(pane: .local(9801))
        var invalidations = 0
        let cancellable = vm.objectWillChange.sink { _ in
            invalidations += 1
        }
        defer { cancellable.cancel() }

        for i in 0..<25 {
            vm.composerDraft.draftText.append("a")
            if i == 5 {
                vm.composerDraft.composerBannerError = "Temporary warning"
            }
            if i == 10 {
                vm.composerDraft.attachments.append(
                    AgentPendingAttachment(filename: "shot.png", mimeType: "image/png", byteCount: 128)
                )
            }
        }
        vm.composerDraft.composerBannerError = nil
        vm.composerDraft.attachments.removeAll()

        XCTAssertEqual(invalidations, 0, "Typing or editing composer draft must not invalidate AgentChatPaneViewModel")

        // Positive control: mutating a non-draft viewModel property still publishes.
        vm.findQuery = "hello"
        XCTAssertGreaterThan(invalidations, 0)
    }

    func testLightboxGalleryIsIdentifiableForSheetItemBinding() {
        let ref = AgentMediaRef.path(id: "m1", path: "/tmp/a.png", cwd: nil, mime: "image/png", alt: "a")
        let g1 = AgentLightboxGallery(items: [ref], index: 0)
        let g2 = AgentLightboxGallery(items: [ref], index: 0)
        XCTAssertNotEqual(g1.id, g2.id)
        XCTAssertEqual(g1.items, [ref])
        XCTAssertEqual(g1.index, 0)

        let vm = AgentChatPaneViewModel(pane: .local(9801))
        vm.lightboxGallery = g1
        XCTAssertEqual(vm.lightboxGallery, g1)
        vm.lightboxGallery = nil
        XCTAssertNil(vm.lightboxGallery)
    }

    // MARK: 2. P0 — Scoped Per-Pane Observation

    func testPerPaneLiveStateIsolatesBackgroundPaneUpdates() throws {
        let paneA = PaneKey.local(9801)
        let paneB = PaneKey.local(9802)
        let stateA = AgentStreamStore.shared.paneState(for: paneA)
        _ = AgentStreamStore.shared.paneState(for: paneB)

        let paneAChanged = OSAllocatedUnfairLock(initialState: false)
        withObservationTracking {
            _ = stateA.isWorking
            _ = stateA.gitRoot
            _ = stateA.cwd
            _ = stateA.queuedPrompt
            _ = stateA.isSending
        } onChange: {
            paneAChanged.withLock { $0 = true }
        }

        let infoB = try makePaneInfo(id: 9802, status: "Working", message: "Running cargo test")
        AgentStreamStore.shared.notePaneInfoUpdated(infoB)
        AgentStreamStore.shared.queuePrompt(pane: paneB, text: "Next for B", attachments: [])
        XCTAssertFalse(paneAChanged.withLock { $0 }, "Background updates to pane B must not invalidate pane A")

        // Positive control: changing pane A's own working state triggers pane A's observer.
        let infoA = try makePaneInfo(id: 9801, status: "Working")
        AgentStreamStore.shared.notePaneInfoUpdated(infoA)
        XCTAssertTrue(paneAChanged.withLock { $0 })
        XCTAssertTrue(stateA.isWorking)

        // Equality guard: updating pane A with unchanged isWorking/gitRoot/cwd does not re-trigger them.
        let structuralChanged = OSAllocatedUnfairLock(initialState: false)
        withObservationTracking {
            _ = stateA.isWorking
            _ = stateA.gitRoot
            _ = stateA.cwd
        } onChange: {
            structuralChanged.withLock { $0 = true }
        }
        let infoASame = try makePaneInfo(id: 9801, status: "Working", message: "Different status message")
        AgentStreamStore.shared.notePaneInfoUpdated(infoASame)
        XCTAssertFalse(structuralChanged.withLock { $0 })
    }

    func testAgentPanePermissionStateIsolatesOtherPanes() async throws {
        let permStore = PendingPermissionStore(
            isConnected: { _ in true },
            supportsPendingPrompt: { _ in true },
            supportsPermissionActions: { _ in true },
            supportsAgentInterrupt: { _ in true },
            fetchPendingPrompt: { _, completion in completion(.success(nil)) },
            answerPermissionRPC: { _, _, _, completion in completion(.success(())) },
            interruptAgentRPC: { _, completion in completion(.interrupted) },
            paneInfoProvider: { _ in nil },
            withdrawPermissionNotification: { _ in },
            markUserInteraction: { _ in },
            refreshPaneAfterStale: { _ in }
        )
        let paneA = PaneKey.local(9801)
        let paneB = PaneKey.local(9802)
        let observerA = AgentPanePermissionState(pane: paneA, permissionStore: permStore)

        let paneAChanged = OSAllocatedUnfairLock(initialState: false)
        withObservationTracking {
            _ = observerA.prompt
            _ = observerA.errorMessage
        } onChange: {
            paneAChanged.withLock { $0 = true }
        }

        permStore.recordNotifyPrompt(
            pane: paneB,
            title: "Bash",
            body: "Run ls",
            permission: 42,
            request: "ls -la"
        )
        try await Task.sleep(for: .milliseconds(30))
        XCTAssertFalse(paneAChanged.withLock { $0 }, "Permission prompt on pane B must not invalidate pane A's observer")
        XCTAssertNil(observerA.prompt)

        // Positive control: prompt arriving for pane A updates observerA.
        permStore.recordNotifyPrompt(
            pane: paneA,
            title: "Bash",
            body: "Run swift test",
            permission: 77,
            request: "swift test"
        )
        try await Task.sleep(for: .milliseconds(30))
        XCTAssertTrue(paneAChanged.withLock { $0 })
        XCTAssertEqual(observerA.prompt?.id, 77)
    }

    // MARK: 3. P0 — Turn Summary, Markdown, Prose & Code Block Caches

    func testTurnSummaryCacheSkipsRecomputationWhenDisplayItemsUnchanged() throws {
        let stream = PaneAgentStream()
        let snap = try XCTUnwrap(AgentStreamSnapshot(json: [
            "AgentStream": [
                "pane": 1,
                "supported": true,
                "has_more": false,
                "total_items": 3,
                "items": [
                    ["seq": 1, "ts_ms": 1_000, "kind": ["User": ["text": "Fix bug"]]],
                    [
                        "seq": 2,
                        "ts_ms": 2_000,
                        "kind": ["ToolCall": ["call_id": "c1", "name": "Edit", "summary": "/repo/src/main.swift"]],
                    ],
                    [
                        "seq": 3,
                        "ts_ms": 5_000,
                        "kind": ["Assistant": ["text": "Fixed it."]],
                    ],
                ],
            ],
        ]))
        stream.applySnapshot(snap, prepend: false)

        let cache = AgentTurnSummaryCache()
        let first = cache.summaries(for: stream.displayItems, gitRoot: "/repo", cwd: "/repo")
        XCTAssertEqual(cache.recomputeCount, 1)
        XCTAssertEqual(
            first,
            AgentChatDisplayItem.turnSummaries(in: stream.displayItems, gitRoot: "/repo", cwd: "/repo")
        )

        for _ in 0..<10 {
            let repeated = cache.summaries(for: stream.displayItems, gitRoot: "/repo", cwd: "/repo")
            XCTAssertEqual(repeated, first)
        }
        XCTAssertEqual(cache.recomputeCount, 1, "Unchanged displayItems/gitRoot/cwd must reuse cached summaries")

        _ = cache.summaries(for: stream.displayItems, gitRoot: "/other", cwd: "/other")
        XCTAssertEqual(cache.recomputeCount, 2, "Changing gitRoot/cwd must invalidate summary cache")

        let delta = try XCTUnwrap(AgentStreamDelta(json: [
            "pane": 1,
            "supported": true,
            "has_more": false,
            "total_items": 4,
            "reset": false,
            "items": [
                ["seq": 4, "ts_ms": 6_000, "kind": ["Assistant": ["text": "Done."]]],
            ],
        ]))
        stream.applyDelta(delta)
        _ = cache.summaries(for: stream.displayItems, gitRoot: "/other", cwd: "/other")
        XCTAssertEqual(cache.recomputeCount, 3, "Appending display items must invalidate summary cache")
    }

    func testAssistantMarkdownCacheParsesAndBoundsEntries() {
        let cache = AgentAssistantMarkdownCache(maxEntries: 3)
        let markdown = """
        Here is a summary:

        ```swift
        let x = 42
        ```

        ![Diagram](diagram.png)

        ---
        """
        let parsed1 = cache.parsedTurn(for: markdown)
        let parsed2 = cache.parsedTurn(for: markdown)
        XCTAssertEqual(parsed1, parsed2)
        XCTAssertEqual(parsed1.imageSources, ["diagram.png"])
        XCTAssertEqual(cache.entryCount, 1)

        // Eviction respects maxEntries bound.
        _ = cache.parsedTurn(for: "Turn 2")
        _ = cache.parsedTurn(for: "Turn 3")
        _ = cache.parsedTurn(for: "Turn 4")
        XCTAssertLessThanOrEqual(cache.entryCount, 3)
    }

    func testSelectableProseCoordinatorCachesByBlocksChromeAndTypography() {
        let baseTheme = AppConfig().theme
        let darkPalette = ChromePalette(theme: baseTheme)
        var lightTheme = baseTheme
        lightTheme.background = 0xFFFFFF
        lightTheme.foreground = 0x111111
        let lightPalette = ChromePalette(theme: lightTheme)

        let blocks = MarkdownBlock.split("Hello `world` and **bold** text.")
        let typo13 = AgentChatTypography(baseSize: 13)
        let typo16 = AgentChatTypography(baseSize: 16)

        let tv = SelectableProseTextView.ProseNSTextView()
        let coord = SelectableProseTextView.Coordinator(
            pane: .local(9801),
            onQuickLookPath: { _ in },
            onOpenFileDiff: nil
        )

        XCTAssertTrue(coord.applyIfNeeded(to: tv, blocks: blocks, chrome: darkPalette, typography: typo13))
        XCTAssertEqual(coord.rebuildCount, 1)

        // Identical inputs must skip rebuilding NSAttributedString.
        XCTAssertFalse(coord.applyIfNeeded(to: tv, blocks: blocks, chrome: darkPalette, typography: typo13))
        XCTAssertEqual(coord.rebuildCount, 1)

        // Typography change invalidates cache.
        XCTAssertTrue(coord.applyIfNeeded(to: tv, blocks: blocks, chrome: darkPalette, typography: typo16))
        XCTAssertEqual(coord.rebuildCount, 2)

        // Theme/chrome change invalidates cache.
        XCTAssertTrue(coord.applyIfNeeded(to: tv, blocks: blocks, chrome: lightPalette, typography: typo16))
        XCTAssertEqual(coord.rebuildCount, 3)

        // Blocks change invalidates cache.
        let blocks2 = MarkdownBlock.split("Updated message.")
        XCTAssertTrue(coord.applyIfNeeded(to: tv, blocks: blocks2, chrome: lightPalette, typography: typo16))
        XCTAssertEqual(coord.rebuildCount, 4)

        // Repeated identical call skips rebuild again.
        XCTAssertFalse(coord.applyIfNeeded(to: tv, blocks: blocks2, chrome: lightPalette, typography: typo16))
        XCTAssertEqual(coord.rebuildCount, 4)
    }

    func testCodeBlockAttributedCacheCachesByLanguageTextAndPalette() {
        let cache = AgentCodeBlockAttributedCache(maxEntries: 3)
        let darkTheme = AppConfig().theme
        let darkColors = ChromeColors(
            background: darkTheme.background,
            foreground: darkTheme.foreground,
            cursor: darkTheme.cursor,
            palette: darkTheme.palette,
            isDark: true,
            p3: false
        )
        let lightColors = ChromeColors(
            background: 0xFFFFFF,
            foreground: 0x111111,
            cursor: 0x000000,
            palette: darkTheme.palette,
            isDark: false,
            p3: false
        )

        let code = "let answer = 42"
        let first = cache.attributedString(for: code, language: .swift, chromeColors: darkColors)
        let second = cache.attributedString(for: code, language: .swift, chromeColors: darkColors)
        XCTAssertEqual(String(first.characters), code)
        XCTAssertEqual(first, second)
        XCTAssertEqual(cache.entryCount, 1)

        _ = cache.attributedString(for: code, language: .swift, chromeColors: lightColors)
        XCTAssertEqual(cache.entryCount, 2)

        _ = cache.attributedString(for: "echo hi", language: .shell, chromeColors: darkColors)
        _ = cache.attributedString(for: "fn main() {}", language: .rust, chromeColors: darkColors)
        XCTAssertLessThanOrEqual(cache.entryCount, 3)
    }

    // MARK: 4. P1 — AgentAttentionInbox 1 Hz Storm & Denial Draft Isolation

    func testAttentionInboxReconcileAndPollingEmitZeroInvalidationsWhenUnchanged() throws {
        let pane1 = PaneKey.local(9801)
        let pane2 = PaneKey.local(9802)
        let prompt = PermissionPrompt(
            pane: pane1,
            id: 101,
            title: "Bash",
            body: "Run tests",
            verbatimRequest: "swift test"
        )
        let primary = [
            AgentAttentionInboxItem(
                pane: pane1,
                hostLabel: nil,
                agentName: "Claude",
                agentStatus: .needsInput,
                title: "Pane 1",
                detail: "Needs permission",
                place: "thurm",
                workspaceName: nil,
                kind: .permission(prompt),
                prompt: prompt,
                updatedAtMs: 1_700_000_000_000
            ),
        ]
        let working = [
            AgentAttentionInboxItem(
                pane: pane2,
                hostLabel: nil,
                agentName: "Codex",
                agentStatus: .working,
                title: "Pane 2",
                detail: "Building",
                place: "thurm",
                workspaceName: nil,
                kind: .working,
                prompt: nil,
                updatedAtMs: 1_700_000_001_000
            ),
        ]

        let info1 = try makePaneInfo(id: 9801, status: "NeedsInput", permission: 101)
        let permStore = PendingPermissionStore(
            isConnected: { _ in true },
            supportsPendingPrompt: { _ in true },
            supportsPermissionActions: { _ in true },
            supportsAgentInterrupt: { _ in true },
            fetchPendingPrompt: { _, c in c(.success(prompt)) },
            answerPermissionRPC: { _, _, _, c in c(.success(())) },
            interruptAgentRPC: { _, c in c(.interrupted) },
            paneInfoProvider: { $0 == pane1 ? info1 : nil },
            withdrawPermissionNotification: { _ in },
            markUserInteraction: { _ in },
            refreshPaneAfterStale: { _ in }
        )

        let model = AgentAttentionInboxModel(
            permissionStore: permStore,
            isConnected: { _ in true },
            paneInfoProvider: { $0 == pane1 ? info1 : nil },
            captureTail: { _, _, completion in
                completion("steady terminal tail output\n")
            }
        )

        // Initial populate + first capture.
        model.reconcileItems(primary: primary, working: working)
        model.pollSelectedCaptureIfNeeded()
        XCTAssertEqual(model.capturePreviews[pane1], "steady terminal tail output\n")

        var invalidations = 0
        let cancellable = model.objectWillChange.sink { _ in
            invalidations += 1
        }
        defer { cancellable.cancel() }

        // Simulate 10 unchanged 1 Hz ticks + 5 unchanged 0.5s capture polls.
        for _ in 0..<10 {
            model.reconcileItems(primary: primary, working: working)
        }
        for _ in 0..<5 {
            model.pollSelectedCaptureIfNeeded()
        }
        XCTAssertEqual(invalidations, 0, "Unchanged reconcileItems and capture polls must emit 0 invalidations")

        // Typing into denyReasonDraft must not invalidate root AgentAttentionInboxModel.
        model.enterDenialReasonMode()
        let countAfterEnter = invalidations
        for ch in "Please use cargo clippy instead" {
            model.denyReasonDraft.append(ch)
        }
        XCTAssertEqual(invalidations, countAfterEnter, "Typing denyReasonDraft must not invalidate root inbox model")
        XCTAssertEqual(model.denyReasonDraft, "Please use cargo clippy instead")

        // Positive control: an actual item change DOES invalidate the model.
        var changedWorking = working
        changedWorking[0] = AgentAttentionInboxItem(
            pane: pane2,
            hostLabel: nil,
            agentName: "Codex",
            agentStatus: .working,
            title: "Pane 2",
            detail: "Running tests",
            place: "thurm",
            workspaceName: nil,
            kind: .working,
            prompt: nil,
            updatedAtMs: 1_700_000_002_000
        )
        model.reconcileItems(primary: primary, working: changedWorking)
        XCTAssertGreaterThan(invalidations, countAfterEnter)
    }

    // MARK: 5. P1 — AgentStreamStore Host Eviction Hygiene

    func testClearHostSweepsPaneInfoRevisionAndDrainInFlight() throws {
        let store = AgentStreamStore.shared
        store.isConnected = { _ in true }
        store.hasCapability = { _, _ in true }
        // Hold requestAsync open so drainInFlight remains populated during eviction.
        store.requestAsync = { _, _, _, _ in }

        let hostAPaneInfoOnly = PaneKey("audit-host-a", 10)
        let hostAPaneDraining = PaneKey("audit-host-a", 11)
        let hostBPane = PaneKey("audit-host-b", 20)

        // Pane 10 only enters paneInfoRevision (never streams/queuedPrompts/sendingPanes).
        store.notePaneInfoUpdated(try makePaneInfo(host: "audit-host-a", id: 10, status: "Working"))
        store.notePaneInfoUpdated(try makePaneInfo(host: "audit-host-b", id: 20, status: "Working"))

        // Pane 11 queues a prompt then transitions to idle so drainInFlight inserts it.
        store.queuePrompt(pane: hostAPaneDraining, text: "Queued task", attachments: [])
        store.notePaneInfoUpdated(try makePaneInfo(host: "audit-host-a", id: 11, status: "Idle"))

        XCTAssertNotNil(store.paneInfoRevision[hostAPaneInfoOnly])
        XCTAssertTrue(store.drainInFlight.contains(hostAPaneDraining))
        XCTAssertNotNil(store.paneInfoRevision[hostBPane])

        store.clearHost("audit-host-a")

        XCTAssertNil(store.paneInfoRevision[hostAPaneInfoOnly], "clearHost must sweep paneInfoRevision even for panes without streams")
        XCTAssertNil(store.paneInfoRevision[hostAPaneDraining])
        XCTAssertFalse(store.drainInFlight.contains(hostAPaneDraining), "clearHost must sweep drainInFlight")
        XCTAssertNotNil(store.paneInfoRevision[hostBPane], "clearHost must not evict unrelated hosts")
    }

    // MARK: 6. P2 — Off-Main-Thread Lightbox Decode & InlinePermissionDock A11y / Glass

    func testLightboxOffMainThreadCGImageDecode() async throws {
        let pngData = try makeTinyPNGData(width: 6, height: 4)
        let decoded = await Task.detached(priority: .userInitiated) {
            AgentMacMediaLightboxView.decodeFullCGImage(from: pngData)
        }.value

        let image = try XCTUnwrap(decoded)
        XCTAssertEqual(image.width, 6)
        XCTAssertEqual(image.height, 4)

        let invalid = await Task.detached(priority: .userInitiated) {
            AgentMacMediaLightboxView.decodeFullCGImage(from: Data("not an image".utf8))
        }.value
        XCTAssertNil(invalid)
        XCTAssertNil(AgentMacMediaLightboxView.decodeFullCGImage(from: Data()))
    }

    func testInlinePermissionDockAccessibilityAnnouncementsAndThemeRendering() {
        let pane = PaneKey.local(9801)
        let prompt = PermissionPrompt(
            pane: pane,
            id: 500,
            title: "Bash",
            body: "Run command",
            verbatimRequest: "git status --short"
        )
        XCTAssertEqual(
            InlinePermissionDock.permissionAnnouncement(for: prompt, agentName: "Claude"),
            "Claude needs permission: git status --short"
        )

        let unverifiedPrompt = PermissionPrompt(
            pane: pane,
            id: 501,
            title: "",
            body: "Waiting",
            verbatimRequest: nil
        )
        XCTAssertEqual(
            InlinePermissionDock.permissionAnnouncement(for: unverifiedPrompt, agentName: nil),
            "Agent needs permission"
        )

        XCTAssertEqual(
            InlinePermissionDock.errorAnnouncement("  Daemon disconnected  "),
            "Permission error: Daemon disconnected"
        )
        XCTAssertNil(InlinePermissionDock.errorAnnouncement("   "))

        var announcements: [String] = []
        InlinePermissionDock.announcementPoster = { msg in
            announcements.append(msg)
        }

        let darkTheme = AppConfig().theme
        let darkChrome = ChromeColors(
            background: darkTheme.background,
            foreground: darkTheme.foreground,
            cursor: darkTheme.cursor,
            palette: darkTheme.palette,
            isDark: true,
            p3: false
        )
        let lightChrome = ChromeColors(
            background: 0xFFFFFF,
            foreground: 0x111111,
            cursor: 0x000000,
            palette: darkTheme.palette,
            isDark: false,
            p3: false
        )

        // Render collapsed pill, expanded card, and working interrupt pill across dark and light themes.
        for chrome in [darkChrome, lightChrome] {
            var collapsedState = InlinePermissionDock.DockState()
            collapsedState.adopt(prompt.identity)
            collapsedState.isCollapsed = true

            let collapsedHost = NSHostingView(rootView: InlinePermissionDock(
                prompt: prompt,
                agentName: "Claude",
                agentStatus: .needsInput,
                supportsPermissionActions: true,
                supportsInterrupt: true,
                isSubmitting: false,
                isInterrupting: false,
                errorMessage: nil,
                chrome: chrome,
                dockState: .constant(collapsedState),
                onAction: { _ in },
                onInterrupt: {}
            ))
            collapsedHost.frame = NSRect(x: 0, y: 0, width: 420, height: 60)
            collapsedHost.layoutSubtreeIfNeeded()

            let workingHost = NSHostingView(rootView: InlinePermissionDock(
                prompt: nil,
                agentName: "Claude",
                agentStatus: .working,
                supportsPermissionActions: true,
                supportsInterrupt: true,
                showWorkingInterruptPill: true,
                isSubmitting: false,
                isInterrupting: false,
                errorMessage: "Interrupt failed",
                chrome: chrome,
                dockState: .constant(InlinePermissionDock.DockState()),
                onAction: { _ in },
                onInterrupt: {},
                onDismissError: {}
            ))
            workingHost.frame = NSRect(x: 0, y: 0, width: 420, height: 60)
            workingHost.layoutSubtreeIfNeeded()
        }

        XCTAssertFalse(announcements.isEmpty, "InlinePermissionDock should post accessibility announcements when prompts or errors appear")
    }
}
