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
@Observable
private final class MutablePermissionDockHarnessModel {
    var prompt: PermissionPrompt? = nil
    var errorMessage: String? = nil
    var dockState = InlinePermissionDock.DockState()
}

private struct MutablePermissionDockHarnessView: View {
    @Bindable var model: MutablePermissionDockHarnessModel
    let chrome: ChromeColors

    var body: some View {
        InlinePermissionDock(
            prompt: model.prompt,
            agentName: "Claude",
            agentStatus: model.prompt == nil ? .working : .needsInput,
            supportsPermissionActions: true,
            supportsInterrupt: true,
            showWorkingInterruptPill: true,
            isSubmitting: false,
            isInterrupting: false,
            errorMessage: model.errorMessage,
            chrome: chrome,
            dockState: $model.dockState,
            onAction: { _ in },
            onInterrupt: {},
            onDismissError: { model.errorMessage = nil }
        )
    }
}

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

    private func makeTinyImageData(width: Int = 4, height: Int = 4, type: UTType = .png) throws -> Data {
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
        let dest = try XCTUnwrap(CGImageDestinationCreateWithData(data, type.identifier as CFString, 1, nil))
        CGImageDestinationAddImage(dest, cg, nil)
        XCTAssertTrue(CGImageDestinationFinalize(dest))
        return data as Data
    }

    private func makeTinyPNGData(width: Int = 4, height: Int = 4) throws -> Data {
        try makeTinyImageData(width: width, height: height, type: .png)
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

    func testAgentPanePermissionStateCoalescesBurstAndKeepsPlaceholderStable() async throws {
        let paneA = PaneKey.local(9801)
        let paneB = PaneKey.local(9802)
        let infoA = try makePaneInfo(id: 9801, status: "NeedsInput", permission: 303, message: "Approve Bash")
        SessionManager.shared.panes[paneA] = infoA

        let permStore = PendingPermissionStore(
            isConnected: { _ in true },
            supportsPendingPrompt: { _ in true },
            supportsPermissionActions: { _ in true },
            supportsAgentInterrupt: { _ in true },
            fetchPendingPrompt: { _, completion in completion(.success(nil)) },
            answerPermissionRPC: { _, _, _, completion in completion(.success(())) },
            interruptAgentRPC: { _, completion in completion(.interrupted) },
            paneInfoProvider: { $0 == paneA ? infoA : nil },
            withdrawPermissionNotification: { _ in },
            markUserInteraction: { _ in },
            refreshPaneAfterStale: { _ in }
        )

        let observerA = AgentPanePermissionState(pane: paneA, permissionStore: permStore)
        let initialPrompt = try XCTUnwrap(observerA.prompt)
        XCTAssertEqual(initialPrompt.id, 303)
        XCTAssertFalse(initialPrompt.hasVerbatimRequest)

        // Refreshing a pane-info-only placeholder twice must keep receivedAt stable and not fire observation.
        let placeholderChanged = OSAllocatedUnfairLock(initialState: false)
        withObservationTracking {
            _ = observerA.prompt
        } onChange: {
            placeholderChanged.withLock { $0 = true }
        }
        try await Task.sleep(for: .milliseconds(10))
        observerA.refresh(info: infoA)
        observerA.refresh(info: infoA)
        XCTAssertFalse(placeholderChanged.withLock { $0 }, "Same-identity synthesized placeholder must remain stable across refreshes")
        XCTAssertEqual(observerA.prompt?.receivedAt, initialPrompt.receivedAt)

        // Bursting multiple store notifications in one turn must coalesce into a single main-queue refresh.
        let refreshesBeforeBurst = observerA.refreshCount
        permStore.recordNotifyPrompt(pane: paneB, title: "Bash", body: "1", permission: 1, request: "echo 1")
        permStore.recordNotifyPrompt(pane: paneB, title: "Bash", body: "2", permission: 2, request: "echo 2")
        permStore.recordNotifyPrompt(pane: paneB, title: "Bash", body: "3", permission: 3, request: "echo 3")
        try await Task.sleep(for: .milliseconds(30))
        XCTAssertEqual(observerA.refreshCount - refreshesBeforeBurst, 1, "Burst of store notifications must coalesce into one refresh")

        // Upgrading the same-ID placeholder with a hydrated verbatim prompt MUST notify observers.
        let hydratedChanged = OSAllocatedUnfairLock(initialState: false)
        withObservationTracking {
            _ = observerA.prompt
        } onChange: {
            hydratedChanged.withLock { $0 = true }
        }
        permStore.recordNotifyPrompt(pane: paneA, title: "Bash", body: "Approve Bash", permission: 303, request: "swift test")
        try await Task.sleep(for: .milliseconds(30))
        XCTAssertTrue(hydratedChanged.withLock { $0 })
        XCTAssertEqual(observerA.prompt?.trimmedVerbatimRequest, "swift test")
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

        // Equal contents in a distinct Array buffer must hit the cache and adopt the new buffer without recomputing.
        let freshCopy = Array(stream.displayItems)
        let fromCopy = cache.summaries(for: freshCopy, gitRoot: "/repo", cwd: "/repo")
        XCTAssertEqual(fromCopy, first)
        XCTAssertEqual(cache.recomputeCount, 1)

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

        // Byte-exact keying: canonically equivalent NFC vs NFD Unicode must not collide in parsed code bodies.
        let nfc = "```swift\nlet s = \"caf\u{00E9}\"\n```"
        let nfd = "```swift\nlet s = \"cafe\u{0301}\"\n```"
        XCTAssertEqual(nfc, nfd)
        XCTAssertNotEqual(Array(nfc.utf8), Array(nfd.utf8))

        let unicodeCache = AgentAssistantMarkdownCache(maxEntries: 8)
        let parsedNFC = unicodeCache.parsedTurn(for: nfc)
        let parsedNFD = unicodeCache.parsedTurn(for: nfd)
        XCTAssertEqual(unicodeCache.entryCount, 2)
        guard case .code(_, _, let nfcBody) = parsedNFC.segments.first,
              case .code(_, _, let nfdBody) = parsedNFD.segments.first else {
            return XCTFail("Expected code segments for NFC and NFD turns")
        }
        XCTAssertEqual(Array(nfcBody.utf8), Array("let s = \"caf\u{00E9}\"".utf8))
        XCTAssertEqual(Array(nfdBody.utf8), Array("let s = \"cafe\u{0301}\"".utf8))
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

        // Byte-exact keying for canonically equivalent code blocks.
        let unicodeCache = AgentCodeBlockAttributedCache(maxEntries: 8)
        let nfcCode = "let s = \"caf\u{00E9}\""
        let nfdCode = "let s = \"cafe\u{0301}\""
        let attrNFC = unicodeCache.attributedString(for: nfcCode, language: .swift, chromeColors: darkColors)
        let attrNFD = unicodeCache.attributedString(for: nfdCode, language: .swift, chromeColors: darkColors)
        XCTAssertEqual(unicodeCache.entryCount, 2)
        XCTAssertEqual(Array(String(attrNFC.characters).utf8), Array(nfcCode.utf8))
        XCTAssertEqual(Array(String(attrNFD.characters).utf8), Array(nfdCode.utf8))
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
        var supportsActions = false
        var supportsInterrupt = false
        let permStore = PendingPermissionStore(
            isConnected: { _ in true },
            supportsPendingPrompt: { _ in true },
            supportsPermissionActions: { _ in supportsActions },
            supportsAgentInterrupt: { _ in supportsInterrupt },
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
        XCTAssertFalse(model.selectedHostCapabilities.supportsPermissionActions)
        XCTAssertFalse(model.selectedHostCapabilities.supportsAgentInterrupt)

        let invalidations = OSAllocatedUnfairLock(initialState: 0)
        func armTracking() {
            withObservationTracking {
                _ = model.primaryItems
                _ = model.workingItems
                _ = model.selectedPane
                _ = model.isEditingDenialReason
                _ = model.validationError
                _ = model.statusMessage
                _ = model.capturePreviews
                _ = model.permissionErrors
                _ = model.selectedHostCapabilities
            } onChange: {
                invalidations.withLock { $0 += 1 }
            }
        }

        armTracking()

        // Simulate 10 unchanged 1 Hz ticks + 5 unchanged 0.5s capture polls.
        for _ in 0..<10 {
            model.reconcileItems(primary: primary, working: working)
        }
        for _ in 0..<5 {
            model.pollSelectedCaptureIfNeeded()
        }
        XCTAssertEqual(invalidations.withLock { $0 }, 0, "Unchanged reconcileItems and capture polls must emit 0 invalidations")

        // When the selected host's capabilities change across reconnect without item changes,
        // selectedHostCapabilities must notify its observers so triageFooter refreshes.
        let capabilitiesChanged = OSAllocatedUnfairLock(initialState: false)
        withObservationTracking {
            _ = model.selectedHostCapabilities
        } onChange: {
            capabilitiesChanged.withLock { $0 = true }
        }
        supportsActions = true
        supportsInterrupt = true
        model.reconcileItems(primary: primary, working: working)
        XCTAssertTrue(capabilitiesChanged.withLock { $0 }, "Changed host capabilities must notify selectedHostCapabilities observers")
        XCTAssertEqual(invalidations.withLock { $0 }, 1, "Changed host capabilities must publish once")
        XCTAssertTrue(model.selectedHostCapabilities.supportsPermissionActions)
        XCTAssertTrue(model.selectedHostCapabilities.supportsAgentInterrupt)
        armTracking()
        model.reconcileItems(primary: primary, working: working)
        XCTAssertEqual(invalidations.withLock { $0 }, 1, "Subsequent unchanged capability ticks must emit 0 invalidations")

        // Typing into denyReasonDraft must not invalidate root AgentAttentionInboxModel.
        model.enterDenialReasonMode()
        armTracking()
        let countAfterEnter = invalidations.withLock { $0 }
        for ch in "Please use cargo clippy instead" {
            model.denyReasonDraft.append(ch)
        }
        XCTAssertEqual(invalidations.withLock { $0 }, countAfterEnter, "Typing denyReasonDraft must not invalidate root inbox model")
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
        XCTAssertGreaterThan(invalidations.withLock { $0 }, countAfterEnter)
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
        let hostAStateOnly = PaneKey("audit-host-a", 12)
        let hostASummaryOnly = PaneKey("audit-host-a", 13)
        let hostBPane = PaneKey("audit-host-b", 20)
        let hostBStateOnly = PaneKey("audit-host-b", 21)
        let hostBSummaryOnly = PaneKey("audit-host-b", 22)

        // Pane 10 only enters paneInfoRevision (never streams/queuedPrompts/sendingPanes).
        store.notePaneInfoUpdated(try makePaneInfo(host: "audit-host-a", id: 10, status: "Working"))
        store.notePaneInfoUpdated(try makePaneInfo(host: "audit-host-b", id: 20, status: "Working"))

        // Pane 11 queues a prompt then transitions to idle so drainInFlight inserts it.
        store.queuePrompt(pane: hostAPaneDraining, text: "Queued task", attachments: [])
        store.notePaneInfoUpdated(try makePaneInfo(host: "audit-host-a", id: 11, status: "Idle"))

        // Independent paneState-only and turnSummaryCache-only keys on both hosts.
        let stateABefore = store.paneState(for: hostAStateOnly)
        let summaryABefore = store.turnSummaryCache(for: hostASummaryOnly)
        let stateBBefore = store.paneState(for: hostBStateOnly)
        let summaryBBefore = store.turnSummaryCache(for: hostBSummaryOnly)

        XCTAssertNotNil(store.paneInfoRevision[hostAPaneInfoOnly])
        XCTAssertTrue(store.drainInFlight.contains(hostAPaneDraining))
        XCTAssertNotNil(store.paneInfoRevision[hostBPane])

        store.clearHost("audit-host-a")

        XCTAssertNil(store.paneInfoRevision[hostAPaneInfoOnly], "clearHost must sweep paneInfoRevision even for panes without streams")
        XCTAssertNil(store.paneInfoRevision[hostAPaneDraining])
        XCTAssertFalse(store.drainInFlight.contains(hostAPaneDraining), "clearHost must sweep drainInFlight")
        XCTAssertFalse(store.paneState(for: hostAStateOnly) === stateABefore, "clearHost must evict paneState-only entries")
        XCTAssertFalse(store.turnSummaryCache(for: hostASummaryOnly) === summaryABefore, "clearHost must evict turnSummaryCache-only entries")

        XCTAssertNotNil(store.paneInfoRevision[hostBPane], "clearHost must not evict unrelated hosts")
        XCTAssertTrue(store.paneState(for: hostBStateOnly) === stateBBefore, "clearHost must retain unrelated host paneState")
        XCTAssertTrue(store.turnSummaryCache(for: hostBSummaryOnly) === summaryBBefore, "clearHost must retain unrelated host turnSummaryCache")
    }

    // MARK: 6. P2 — Off-Main-Thread Lightbox Decode & InlinePermissionDock A11y / Glass

    func testLightboxOffMainThreadCGImageDecodeAndOriginalCopy() async throws {
        let pngData = try makeTinyPNGData(width: 6, height: 4)
        let ranOnMainThread = OSAllocatedUnfairLock(initialState: true)
        let decoded = await AgentMacMediaLightboxView.decodeImageOffMainThread(pngData) { data, limit in
            ranOnMainThread.withLock { $0 = Thread.isMainThread }
            return AgentMacMediaLightboxView.decodeFullCGImage(from: data, maxDimension: limit)
        }

        XCTAssertFalse(ranOnMainThread.withLock { $0 }, "Production lightbox decode path must execute off the main thread")
        let image = try XCTUnwrap(decoded)
        XCTAssertEqual(image.width, 6)
        XCTAssertEqual(image.height, 4)

        let invalid = await AgentMacMediaLightboxView.decodeImageOffMainThread(Data("not an image".utf8))
        XCTAssertNil(invalid)
        XCTAssertNil(AgentMacMediaLightboxView.decodeFullCGImage(from: Data()))
        XCTAssertNil(AgentMacMediaLightboxView.decodeFullCGImage(from: pngData, maxDimension: 0))

        // Original PNG copy writes exact bytes directly without invoking off-main transcoding.
        let pasteboard = NSPasteboard.withUniqueName()
        defer { pasteboard.releaseGlobally() }
        let pngTranscoderCalled = OSAllocatedUnfairLock(initialState: false)
        let pngCopied = await AgentMacMediaLightboxView.copyOriginalImageToPasteboard(
            data: pngData,
            mimeType: "image/png",
            pasteboard: pasteboard,
            transcoder: { data in
                pngTranscoderCalled.withLock { $0 = true }
                return AgentMacMediaLightboxView.transcodeToPNG(data)
            }
        )
        XCTAssertTrue(pngCopied)
        XCTAssertFalse(pngTranscoderCalled.withLock { $0 }, "PNG input must skip transcoding")
        XCTAssertEqual(pasteboard.data(forType: .png), pngData)
        XCTAssertTrue(PasteboardCache.shared.hasImage(pasteboard))
        XCTAssertEqual(TerminalView.pngData(pasteboard), pngData)

        // Non-PNG (JPEG) copy prepares PNG off the main thread, preserves original JPEG bytes verbatim,
        // and writes both types eagerly so pasting back via PasteboardCache + TerminalView.pngData is non-blocking.
        let jpegData = try makeTinyImageData(width: 8, height: 6, type: .jpeg)
        let jpegType = NSPasteboard.PasteboardType(UTType.jpeg.identifier)
        let jpegTranscodedOffMain = OSAllocatedUnfairLock(initialState: false)
        let jpegCopied = await AgentMacMediaLightboxView.copyOriginalImageToPasteboard(
            data: jpegData,
            mimeType: "image/jpeg",
            pasteboard: pasteboard,
            transcoder: { data in
                jpegTranscodedOffMain.withLock { $0 = !Thread.isMainThread }
                return AgentMacMediaLightboxView.transcodeToPNG(data)
            }
        )
        XCTAssertTrue(jpegCopied)
        XCTAssertTrue(jpegTranscodedOffMain.withLock { $0 }, "JPEG-to-PNG preparation must run off the main thread")
        XCTAssertEqual(pasteboard.data(forType: jpegType), jpegData, "Original JPEG bytes must survive verbatim")
        XCTAssertTrue(PasteboardCache.shared.hasImage(pasteboard), "Copied JPEG must advertise a pasteable image type")
        let pastedPNG = try XCTUnwrap(TerminalView.pngData(pasteboard), "Copied JPEG must provide prepared PNG data")
        let pastedCG = try XCTUnwrap(AgentMacMediaLightboxView.decodeFullCGImage(from: pastedPNG))
        XCTAssertEqual(pastedCG.width, 8)
        XCTAssertEqual(pastedCG.height, 6)

        // Race guard 1: a slower JPEG copy must NOT overwrite a newer PNG copy that completed while transcoding.
        let entered1 = OSAllocatedUnfairLock(initialState: false)
        let releaseTranscoder = DispatchSemaphore(value: 0)
        let slowJPEGToken = AgentMacMediaLightboxView.beginImageCopy(on: pasteboard)
        let slowJPEGTask = Task { @MainActor in
            await AgentMacMediaLightboxView.copyOriginalImageToPasteboard(
                data: jpegData,
                mimeType: "image/jpeg",
                pasteboard: pasteboard,
                token: slowJPEGToken,
                transcoder: { data in
                    entered1.withLock { $0 = true }
                    _ = releaseTranscoder.wait(timeout: .now() + 5)
                    return AgentMacMediaLightboxView.transcodeToPNG(data)
                }
            )
        }
        let deadline1 = Date().addingTimeInterval(2)
        while !entered1.withLock({ $0 }), Date() < deadline1 {
            try await Task.sleep(for: .milliseconds(5))
        }
        XCTAssertTrue(entered1.withLock { $0 }, "JPEG transcoder should start off the main actor")
        let newerPNGToken = AgentMacMediaLightboxView.beginImageCopy(on: pasteboard)
        let newerPNGCopied = await AgentMacMediaLightboxView.copyOriginalImageToPasteboard(
            data: pngData,
            mimeType: "image/png",
            pasteboard: pasteboard,
            token: newerPNGToken
        )
        XCTAssertTrue(newerPNGCopied)
        releaseTranscoder.signal()
        let slowJPEGWrote = await slowJPEGTask.value
        XCTAssertFalse(slowJPEGWrote, "Superseded JPEG copy must skip writing to the pasteboard")
        XCTAssertEqual(pasteboard.data(forType: .png), pngData, "Newer PNG must remain intact on the pasteboard")
        XCTAssertNil(pasteboard.data(forType: jpegType))

        // Race guard 2: an external clipboard write while transcoding must also prevent overwriting.
        let entered2 = OSAllocatedUnfairLock(initialState: false)
        let release2 = DispatchSemaphore(value: 0)
        let token2 = AgentMacMediaLightboxView.beginImageCopy(on: pasteboard)
        let slowJPEGTask2 = Task { @MainActor in
            await AgentMacMediaLightboxView.copyOriginalImageToPasteboard(
                data: jpegData,
                mimeType: "image/jpeg",
                pasteboard: pasteboard,
                token: token2,
                transcoder: { data in
                    entered2.withLock { $0 = true }
                    _ = release2.wait(timeout: .now() + 5)
                    return AgentMacMediaLightboxView.transcodeToPNG(data)
                }
            )
        }
        let deadline2 = Date().addingTimeInterval(2)
        while !entered2.withLock({ $0 }), Date() < deadline2 {
            try await Task.sleep(for: .milliseconds(5))
        }
        XCTAssertTrue(entered2.withLock { $0 })
        pasteboard.clearContents()
        pasteboard.setString("copied in another app", forType: .string)
        release2.signal()
        let slowJPEGWrote2 = await slowJPEGTask2.value
        XCTAssertFalse(slowJPEGWrote2, "JPEG copy must not overwrite an external pasteboard change")
        XCTAssertEqual(pasteboard.string(forType: .string), "copied in another app")
        XCTAssertNil(pasteboard.data(forType: jpegType))
    }

    private func collectAccessibilityLabels(in root: AnyObject) -> Set<String> {
        var labels: Set<String> = []
        var visited: Set<ObjectIdentifier> = []
        var stack: [AnyObject] = [root]
        let labelSel = #selector(NSAccessibilityProtocol.accessibilityLabel)
        let titleSel = #selector(NSAccessibilityProtocol.accessibilityTitle)
        let childrenSel = #selector(NSAccessibilityProtocol.accessibilityChildren)
        let navChildrenSel = #selector(NSAccessibilityProtocol.accessibilityChildrenInNavigationOrder)

        while let node = stack.popLast() {
            let oid = ObjectIdentifier(node)
            guard visited.insert(oid).inserted else { continue }
            if let obj = node as? NSObject {
                if obj.responds(to: labelSel),
                   let label = obj.perform(labelSel)?.takeUnretainedValue() as? String,
                   !label.isEmpty {
                    labels.insert(label)
                }
                if obj.responds(to: titleSel),
                   let title = obj.perform(titleSel)?.takeUnretainedValue() as? String,
                   !title.isEmpty {
                    labels.insert(title)
                }
                if obj.responds(to: childrenSel),
                   let children = obj.perform(childrenSel)?.takeUnretainedValue() as? [Any] {
                    for child in children {
                        stack.append(child as AnyObject)
                    }
                }
                if obj.responds(to: navChildrenSel),
                   let navChildren = obj.perform(navChildrenSel)?.takeUnretainedValue() as? [Any] {
                    for child in navChildren {
                        stack.append(child as AnyObject)
                    }
                }
            }
            if let view = node as? NSView {
                for subview in view.subviews {
                    stack.append(subview)
                }
            }
        }
        return labels
    }

    func testInlinePermissionDockAccessibilityAnnouncementsAndThemeRendering() async {
        let pane = PaneKey.local(9801)
        let placeholderPrompt = PermissionPrompt(
            pane: pane,
            id: 500,
            title: "Claude",
            body: "Needs permission",
            verbatimRequest: nil
        )
        let verifiedPrompt = PermissionPrompt(
            pane: pane,
            id: 500,
            title: "Bash",
            body: "Run command",
            verbatimRequest: "git status --short"
        )
        XCTAssertEqual(
            InlinePermissionDock.permissionAnnouncement(for: verifiedPrompt, agentName: "Claude"),
            "Claude needs permission: git status --short"
        )
        XCTAssertEqual(
            InlinePermissionDock.permissionAnnouncement(for: placeholderPrompt, agentName: nil),
            "Claude needs permission"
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

        // Render collapsed pill, expanded card with error, and working interrupt pill across dark and light themes.
        let renderWindow = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 560, height: 240),
            styleMask: [.titled],
            backing: .buffered,
            defer: false
        )
        defer { renderWindow.orderOut(nil) }

        for chrome in [darkChrome, lightChrome] {
            var collapsedState = InlinePermissionDock.DockState()
            collapsedState.adopt(verifiedPrompt.identity)
            collapsedState.isCollapsed = true

            let collapsedHost = NSHostingView(rootView: InlinePermissionDock(
                prompt: verifiedPrompt,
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
            renderWindow.contentView = collapsedHost
            collapsedHost.layoutSubtreeIfNeeded()
            let collapsedSize = collapsedHost.fittingSize
            XCTAssertGreaterThan(collapsedSize.width, 0)
            XCTAssertGreaterThan(collapsedSize.height, 0)

            var expandedState = InlinePermissionDock.DockState()
            expandedState.adopt(verifiedPrompt.identity)
            let expandedHost = NSHostingView(rootView: InlinePermissionDock(
                prompt: verifiedPrompt,
                agentName: "Claude",
                agentStatus: .needsInput,
                supportsPermissionActions: true,
                supportsInterrupt: true,
                isSubmitting: false,
                isInterrupting: false,
                errorMessage: "Permission RPC failed",
                chrome: chrome,
                dockState: .constant(expandedState),
                onAction: { _ in },
                onInterrupt: {},
                onDismissError: {}
            ))
            expandedHost.frame = NSRect(x: 0, y: 0, width: 560, height: 220)
            renderWindow.contentView = expandedHost
            expandedHost.layoutSubtreeIfNeeded()
            let expandedSize = expandedHost.fittingSize
            XCTAssertGreaterThan(
                expandedSize.height,
                collapsedSize.height,
                "Expanded card with error banner must lay out taller than collapsed pill"
            )
            // When the host accessibility tree is active (e.g. VoiceOver), verify the icon buttons are labeled.
            let expandedLabels = collectAccessibilityLabels(in: expandedHost)
            if !expandedLabels.isEmpty {
                XCTAssertTrue(expandedLabels.contains(InlinePermissionDock.collapseButtonAccessibilityLabel))
                XCTAssertTrue(expandedLabels.contains(InlinePermissionDock.dismissErrorButtonAccessibilityLabel))
            }
            XCTAssertEqual(InlinePermissionDock.collapseButtonAccessibilityLabel, "Collapse permission dock")
            XCTAssertEqual(InlinePermissionDock.dismissErrorButtonAccessibilityLabel, "Dismiss error")
            XCTAssertEqual(
                InlinePermissionDock.expandButtonAccessibilityLabel(agentName: "Claude"),
                "Expand permission prompt for Claude"
            )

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
            renderWindow.contentView = workingHost
            workingHost.layoutSubtreeIfNeeded()
            XCTAssertGreaterThan(workingHost.fittingSize.width, 0)
            XCTAssertGreaterThan(workingHost.fittingSize.height, 0)
        }

        // Mounted mutable dock: assert exact announcement sequence for placeholder -> hydrated -> error.
        announcements.removeAll()
        let harness = MutablePermissionDockHarnessModel()
        let window = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 560, height: 260),
            styleMask: [.titled],
            backing: .buffered,
            defer: false
        )
        let host = NSHostingView(rootView: MutablePermissionDockHarnessView(model: harness, chrome: darkChrome))
        host.frame = NSRect(x: 0, y: 0, width: 560, height: 260)
        window.contentView = host
        host.layoutSubtreeIfNeeded()
        try? await Task.sleep(for: .milliseconds(30))
        XCTAssertEqual(announcements, [])

        // 1. Placeholder prompt arrives.
        harness.prompt = placeholderPrompt
        host.layoutSubtreeIfNeeded()
        try? await Task.sleep(for: .milliseconds(40))
        XCTAssertEqual(announcements, ["Claude needs permission"])

        // 2. Same-ID placeholder hydrates with exact verbatim command (must announce the command without resetting collapse/draft).
        harness.dockState.isCollapsed = false
        harness.prompt = verifiedPrompt
        host.layoutSubtreeIfNeeded()
        try? await Task.sleep(for: .milliseconds(40))
        XCTAssertEqual(announcements, [
            "Claude needs permission",
            "Claude needs permission: git status --short",
        ])

        // 3. Error arrives independently.
        harness.errorMessage = "Daemon timeout"
        host.layoutSubtreeIfNeeded()
        try? await Task.sleep(for: .milliseconds(40))
        XCTAssertEqual(announcements, [
            "Claude needs permission",
            "Claude needs permission: git status --short",
            "Permission error: Daemon timeout",
        ])
        window.orderOut(nil)
    }

    func testIncrementalApplyDeltaMatchesFullRebuildAcrossStreamingLifecycle() throws {
        let stream = PaneAgentStream(maxItems: 14)
        var objectWillChangeCount = 0
        let cancellable = stream.objectWillChange.sink { _ in
            objectWillChangeCount += 1
        }
        defer { cancellable.cancel() }

        func assertParity(context: String, file: StaticString = #filePath, line: UInt = #line) {
            let expectedTimeline = AgentTimelineEntry.build(from: stream.items)
            let expectedDisplay = AgentChatDisplayItem.group(from: expectedTimeline)
            var expectedAttachments: [UInt64: [AgentMediaRef]] = [:]
            for item in stream.items where !item.attachments.isEmpty {
                expectedAttachments[item.seq] = item.attachments
            }
            let expectedPlan = AgentPlanCardModel.parseLatestTranscriptPlan(in: stream.items)

            XCTAssertEqual(stream.timeline, expectedTimeline, "timeline mismatch at \(context)", file: file, line: line)
            XCTAssertEqual(stream.displayItems, expectedDisplay, "displayItems mismatch at \(context)", file: file, line: line)
            XCTAssertEqual(stream.attachmentsBySeq, expectedAttachments, "attachments mismatch at \(context)", file: file, line: line)
            XCTAssertEqual(stream.cachedTranscriptPlan, expectedPlan, "plan mismatch at \(context)", file: file, line: line)
        }

        let attach1 = try XCTUnwrap(AgentMediaRef(json: [
            "Path": [
                "id": "aaaabbbbccccddddeeeeffff00001111",
                "path": "artifacts/shot.png",
            ],
        ]))
        let snap = AgentStreamSnapshot(
            pane: 1,
            supported: true,
            agentKind: "claude",
            sessionId: "s1",
            items: [
                AgentItem(seq: 1, timestampMs: 1_000, kind: .user(text: "Start"), attachments: [attach1]),
                AgentItem(seq: 2, timestampMs: nil, kind: .toolCall(callId: "c1", name: "", summary: "run", detail: nil, isDiff: false)),
            ],
            hasMore: false,
            totalItems: 2
        )
        stream.applySnapshot(snap, prepend: false)
        assertParity(context: "initial snapshot")
        let rev0 = stream.displayItemsRevision
        let initialRebuildGen = stream.displayItemsRebuildGeneration

        let deltaSteps: [(String, [AgentItem])] = [
            // Tool result fills missing name & timestampMs on an existing activity group.
            ("toolResult backfill", [
                AgentItem(seq: 3, timestampMs: 1_500, kind: .toolResult(callId: "c1", name: "Bash", output: "ok", isError: false, truncated: false)),
            ]),
            // Thinking + open tool + plan tool update in one multi-item delta.
            ("thinking + open tool + plan", [
                AgentItem(seq: 4, timestampMs: 1_600, kind: .thinking(text: "Planning next step")),
                AgentItem(seq: 5, timestampMs: 1_700, kind: .toolCall(callId: "c2", name: "Edit", summary: "/repo/a.swift", detail: nil, isDiff: true)),
                AgentItem(seq: 6, timestampMs: 1_800, kind: .toolCall(callId: "c3", name: "TodoWrite", summary: "", detail: #"{"todos":[{"content":"Step A","status":"in_progress"},{"content":"Step B","status":"pending"}]}"#, isDiff: false)),
            ]),
            // Orphan toolResult (unknown callId) + assistant message + notice + other.
            ("orphan + assistant + notice", [
                AgentItem(seq: 7, timestampMs: 1_900, kind: .toolResult(callId: "orphan", name: nil, output: "err", isError: true, truncated: true)),
                AgentItem(seq: 8, timestampMs: 2_000, kind: .assistant(text: "Halfway done."), attachments: [attach1]),
                AgentItem(seq: 9, timestampMs: 2_100, kind: .notice(text: "Rate limit warning", isError: false)),
                AgentItem(seq: 10, timestampMs: 2_200, kind: .other(label: "tokens", text: "1.2k")),
            ]),
            // Next user message settles still-open tools (c2, c3) in earlier activity group!
            ("user settles open tools", [
                AgentItem(seq: 11, timestampMs: 2_500, kind: .user(text: "Continue")),
            ]),
            // Out-of-order + duplicate seq delta (tests dedup fallback while staying incremental).
            ("out-of-order + dup seq", [
                AgentItem(seq: 11, timestampMs: 2_500, kind: .user(text: "Duplicate ignored")),
                AgentItem(seq: 13, timestampMs: 2_700, kind: .assistant(text: "Cleared plan")),
                AgentItem(seq: 12, timestampMs: 2_550, kind: .toolCall(callId: "c4-old", name: "TodoWrite", summary: "", detail: #"{"todos":[{"content":"Stale","status":"pending"}]}"#, isDiff: false)),
                AgentItem(seq: 12, timestampMs: 2_600, kind: .toolCall(callId: "c4", name: "TodoWrite", summary: "", detail: #"{"todos":[]}"#, isDiff: false)),
            ]),
            // Evicts the user and call, leaving the orphan result at the start of a multi-step group.
            ("trim into activity group", [
                AgentItem(seq: 14, timestampMs: 2_800, kind: .thinking(text: "Checking")),
                AgentItem(seq: 15, timestampMs: 2_900, kind: .toolCall(callId: "c5", name: "Read", summary: "/repo/b.swift", detail: nil, isDiff: false)),
                AgentItem(seq: 16, timestampMs: 3_000, kind: .toolResult(callId: "c5", name: "Read", output: "done", isError: false, truncated: false)),
            ]),
        ]

        let cache = AgentTurnSummaryCache()
        var prevRev = rev0
        for (stepIdx, (label, batch)) in deltaSteps.enumerated() {
            let changesBefore = objectWillChangeCount
            let delta = AgentStreamDelta(
                pane: 1,
                supported: true,
                agentKind: "claude",
                sessionId: "s1",
                reset: false,
                items: batch,
                hasMore: false,
                totalItems: batch.map(\.seq).max() ?? 0
            )
            stream.applyDelta(delta)
            XCTAssertGreaterThan(objectWillChangeCount, changesBefore, "objectWillChange must fire at \(label)")
            XCTAssertGreaterThan(stream.displayItemsRevision, prevRev, "displayItemsRevision must advance at \(label)")
            prevRev = stream.displayItemsRevision
            XCTAssertEqual(stream.displayItemsRebuildGeneration, initialRebuildGen, label)
            if stepIdx == 4 {
                XCTAssertEqual(stream.items.map(\.seq), Array(1...13))
                let item11 = try XCTUnwrap(stream.items.first(where: { $0.seq == 11 }))
                XCTAssertEqual(item11.kind, .user(text: "Continue"))
                let item12 = try XCTUnwrap(stream.items.first(where: { $0.seq == 12 }))
                XCTAssertEqual(
                    item12.kind,
                    .toolCall(callId: "c4", name: "TodoWrite", summary: "", detail: #"{"todos":[]}"#, isDiff: false)
                )
                let item13 = try XCTUnwrap(stream.items.first(where: { $0.seq == 13 }))
                XCTAssertEqual(item13.kind, .assistant(text: "Cleared plan"))
            }
            assertParity(context: label)
            XCTAssertEqual(
                cache.summaries(for: stream, gitRoot: "/repo", cwd: "/repo"),
                AgentChatDisplayItem.turnSummaries(in: stream.displayItems, gitRoot: "/repo", cwd: "/repo"),
                "turnSummaries cache mismatch at \(label)"
            )
        }

        // Post-trim incremental delta (with raised backfill ceiling) must advance displayItemsRevision
        // without bumping displayItemsRebuildGeneration.
        stream.retainHistoryCeilingDuringBackfill = true
        let changesBeforePostTrim = objectWillChangeCount
        stream.applyDelta(AgentStreamDelta(
            pane: 1,
            supported: true,
            agentKind: "claude",
            sessionId: "s1",
            reset: false,
            items: [
                AgentItem(seq: 17, timestampMs: 3_100, kind: .toolCall(callId: "c6", name: "Edit", summary: "/repo/c.swift", detail: nil, isDiff: true)),
                AgentItem(seq: 18, timestampMs: 3_200, kind: .assistant(text: "Post-trim incremental")),
            ],
            hasMore: true,
            totalItems: 18
        ))
        XCTAssertGreaterThan(objectWillChangeCount, changesBeforePostTrim)
        XCTAssertGreaterThan(stream.displayItemsRevision, prevRev)
        XCTAssertEqual(stream.displayItemsRebuildGeneration, initialRebuildGen)
        assertParity(context: "post-trim incremental")
        XCTAssertEqual(
            cache.summaries(for: stream, gitRoot: "/repo", cwd: "/repo"),
            AgentChatDisplayItem.turnSummaries(in: stream.displayItems, gitRoot: "/repo", cwd: "/repo"),
            "turnSummaries cache mismatch at post-trim incremental"
        )

        // Duplicate no-op delta with unchanged metadata must emit 0 objectWillChange notifications.
        let changesBeforeDup = objectWillChangeCount
        stream.applyDelta(AgentStreamDelta(
            pane: 1,
            supported: true,
            agentKind: "claude",
            sessionId: "s1",
            reset: false,
            items: [
                AgentItem(seq: 18, timestampMs: 3_200, kind: .assistant(text: "Duplicate ignored")),
            ],
            hasMore: true,
            totalItems: 18
        ))
        XCTAssertEqual(objectWillChangeCount, changesBeforeDup, "duplicate no-op delta must not emit objectWillChange")

        // Prepending older history with unchanged hasMore/totalItems/isLoading/isLoadingOlder
        // must still emit objectWillChange via explicit send().
        XCTAssertTrue(stream.hasMore)
        XCTAssertEqual(stream.totalItems, 18)
        XCTAssertFalse(stream.isLoading)
        XCTAssertFalse(stream.isLoadingOlder)
        let changesBeforePrepend = objectWillChangeCount
        stream.applySnapshot(
            AgentStreamSnapshot(
                pane: 1,
                supported: true,
                agentKind: "claude",
                sessionId: "s1",
                items: [
                    AgentItem(seq: 1, timestampMs: 1_000, kind: .user(text: "Start"), attachments: [attach1]),
                    AgentItem(seq: 2, timestampMs: 1_050, kind: .toolCall(callId: "c1", name: "Bash", summary: "run", detail: nil, isDiff: false)),
                ],
                hasMore: true,
                totalItems: 18
            ),
            prepend: true
        )
        XCTAssertTrue(stream.hasMore)
        XCTAssertEqual(stream.totalItems, 18)
        XCTAssertFalse(stream.isLoading)
        XCTAssertFalse(stream.isLoadingOlder)
        XCTAssertGreaterThan(objectWillChangeCount, changesBeforePrepend, "prepend snapshot must emit objectWillChange")
        assertParity(context: "prepend snapshot")

        // delta.reset: true with unchanged metadata must emit objectWillChange before replacing
        // `items` and rebuild cleanly.
        let preResetSeqs = stream.items.map(\.seq)
        var resetObservedSeqs: [[UInt64]] = []
        let resetObserver = stream.objectWillChange.sink { _ in
            resetObservedSeqs.append(stream.items.map(\.seq))
        }
        defer { resetObserver.cancel() }
        stream.applyDelta(AgentStreamDelta(
            pane: 1,
            supported: true,
            agentKind: "claude",
            sessionId: "s1",
            reset: true,
            items: [
                AgentItem(seq: 1, timestampMs: 4_000, kind: .user(text: "Fresh session")),
                AgentItem(seq: 2, timestampMs: 4_100, kind: .assistant(text: "Reset complete")),
            ],
            hasMore: true,
            totalItems: 18
        ))
        XCTAssertFalse(resetObservedSeqs.isEmpty, "delta.reset must emit objectWillChange")
        XCTAssertEqual(
            resetObservedSeqs.first,
            preResetSeqs,
            "first objectWillChange on delta.reset must fire before replacing items"
        )
        XCTAssertEqual(stream.items.map(\.seq), [1, 2])
        assertParity(context: "delta reset")
    }

    func testTurnSummaryCacheUsesDisplayItemsRevisionAndStreamIdentity() {
        let streamA = PaneAgentStream()
        let streamB = PaneAgentStream()

        streamA.applySnapshot(
            AgentStreamSnapshot(
                pane: 1,
                supported: true,
                agentKind: "claude",
                sessionId: "sA",
                items: [
                    AgentItem(seq: 1, timestampMs: 1_000, kind: .user(text: "Edit A")),
                    AgentItem(seq: 2, timestampMs: 2_000, kind: .toolCall(callId: "c1", name: "Edit", summary: "/repo/a.swift", detail: nil, isDiff: true)),
                    AgentItem(seq: 3, timestampMs: 4_000, kind: .assistant(text: "Done A")),
                ],
                hasMore: false,
                totalItems: 3
            ),
            prepend: false
        )
        streamB.applySnapshot(
            AgentStreamSnapshot(
                pane: 2,
                supported: true,
                agentKind: "claude",
                sessionId: "sB",
                items: [
                    AgentItem(seq: 1, timestampMs: 1_000, kind: .user(text: "Edit B")),
                    AgentItem(seq: 2, timestampMs: 2_000, kind: .toolCall(callId: "c2", name: "Edit", summary: "/repo/b.swift", detail: nil, isDiff: true)),
                    AgentItem(seq: 3, timestampMs: 5_000, kind: .assistant(text: "Done B")),
                ],
                hasMore: false,
                totalItems: 3
            ),
            prepend: false
        )
        XCTAssertEqual(streamA.displayItemsRevision, streamB.displayItemsRevision)

        let cache = AgentTurnSummaryCache()
        let s1 = cache.summaries(for: streamA, gitRoot: "/repo", cwd: "/repo")
        XCTAssertEqual(cache.recomputeCount, 1)
        XCTAssertEqual(cache.fullRecomputeCount, 1)
        XCTAssertEqual(s1["a-3"]?.editedFiles, ["a.swift"])

        // Repeated calls with same stream & revision hit O(1) cache.
        for _ in 0..<5 {
            XCTAssertEqual(cache.summaries(for: streamA, gitRoot: "/repo", cwd: "/repo"), s1)
        }
        XCTAssertEqual(cache.recomputeCount, 1)
        XCTAssertEqual(cache.fullRecomputeCount, 1)

        // Switching to a different stream instance with the same revision number must NOT collide.
        let s2 = cache.summaries(for: streamB, gitRoot: "/repo", cwd: "/repo")
        XCTAssertEqual(cache.recomputeCount, 2)
        XCTAssertEqual(cache.fullRecomputeCount, 2)
        XCTAssertEqual(s2["a-3"]?.editedFiles, ["b.swift"])

        // Tail-only streaming delta on streamB uses the O(tail) fast path: bumps recomputeCount
        // without incrementing fullRecomputeCount.
        let revBeforeTail = streamB.displayItemsRevision
        let genBeforeTail = streamB.displayItemsRebuildGeneration
        XCTAssertEqual(
            streamB.earliestMutatedDisplayIndex(after: revBeforeTail, rebuildGeneration: genBeforeTail),
            streamB.displayItems.count
        )
        streamB.applyDelta(AgentStreamDelta(
            pane: 2,
            supported: true,
            agentKind: "claude",
            sessionId: "sB",
            reset: false,
            items: [
                AgentItem(seq: 4, timestampMs: 6_000, kind: .toolCall(callId: "c3", name: "Edit", summary: "/repo/c.swift", detail: nil, isDiff: true)),
                AgentItem(seq: 5, timestampMs: 7_000, kind: .assistant(text: "Done C")),
            ],
            hasMore: false,
            totalItems: 5
        ))
        XCTAssertEqual(
            streamB.earliestMutatedDisplayIndex(after: revBeforeTail, rebuildGeneration: genBeforeTail),
            3
        )
        let s3 = cache.summaries(for: streamB, gitRoot: "/repo", cwd: "/repo")
        XCTAssertEqual(cache.recomputeCount, 3)
        XCTAssertEqual(cache.fullRecomputeCount, 2)
        XCTAssertEqual(s3["a-5"]?.editedFiles, ["c.swift"])
    }

    func testTurnSummaryCacheHandlesSettledPrefixBackfillLogOverflowRebuildMismatchAndStreamDealloc() {
        // (a) Late `.toolResult` backfilling `name: "Edit"` into an activity group before a
        // finalized `.assistant` turn (`minMutated < settledPrefixCount`) must recompute settled turns.
        do {
            let stream = PaneAgentStream()
            stream.applySnapshot(
                AgentStreamSnapshot(
                    pane: 10,
                    supported: true,
                    agentKind: "claude",
                    sessionId: "s-late",
                    items: [
                        AgentItem(seq: 1, timestampMs: 1_000, kind: .user(text: "Patch file")),
                        AgentItem(seq: 2, timestampMs: 1_100, kind: .toolCall(callId: "late1", name: "", summary: "/repo/late.swift", detail: nil, isDiff: false)),
                        AgentItem(seq: 3, timestampMs: 1_200, kind: .assistant(text: "Finished")),
                    ],
                    hasMore: false,
                    totalItems: 3
                ),
                prepend: false
            )
            let cache = AgentTurnSummaryCache()
            let before = cache.summaries(for: stream, gitRoot: "/repo", cwd: "/repo")
            XCTAssertEqual(before["a-3"]?.editedFiles, [])
            XCTAssertEqual(cache.fullRecomputeCount, 1)
            let revBefore = stream.displayItemsRevision
            let genBefore = stream.displayItemsRebuildGeneration

            stream.applyDelta(AgentStreamDelta(
                pane: 10,
                supported: true,
                agentKind: "claude",
                sessionId: "s-late",
                reset: false,
                items: [
                    AgentItem(seq: 4, timestampMs: 1_300, kind: .toolResult(callId: "late1", name: "Edit", output: "ok", isError: false, truncated: false)),
                ],
                hasMore: false,
                totalItems: 4
            ))
            XCTAssertEqual(
                stream.earliestMutatedDisplayIndex(after: revBefore, rebuildGeneration: genBefore),
                1
            )
            let after = cache.summaries(for: stream, gitRoot: "/repo", cwd: "/repo")
            XCTAssertEqual(cache.fullRecomputeCount, 2)
            XCTAssertEqual(after["a-3"]?.editedFiles, ["late.swift"])
            XCTAssertEqual(
                after,
                AgentChatDisplayItem.turnSummaries(in: stream.displayItems, gitRoot: "/repo", cwd: "/repo")
            )
        }

        // (b) >64 incremental deltas overflowing `displayMutationLog` must fall back to full scan
        // and reflect earlier settled mutations evicted from the ring buffer.
        do {
            let stream = PaneAgentStream()
            stream.applySnapshot(
                AgentStreamSnapshot(
                    pane: 11,
                    supported: true,
                    agentKind: "claude",
                    sessionId: "s-overflow",
                    items: [
                        AgentItem(seq: 1, timestampMs: 1_000, kind: .user(text: "Start")),
                        AgentItem(seq: 2, timestampMs: 1_100, kind: .toolCall(callId: "old1", name: "", summary: "/repo/overflow.swift", detail: nil, isDiff: false)),
                        AgentItem(seq: 3, timestampMs: 1_200, kind: .assistant(text: "Initial")),
                    ],
                    hasMore: false,
                    totalItems: 3
                ),
                prepend: false
            )
            let cache = AgentTurnSummaryCache()
            let initial = cache.summaries(for: stream, gitRoot: "/repo", cwd: "/repo")
            XCTAssertEqual(initial["a-3"]?.editedFiles, [])
            XCTAssertEqual(cache.fullRecomputeCount, 1)
            let revBefore = stream.displayItemsRevision
            let genBefore = stream.displayItemsRebuildGeneration

            // Delta 1 mutates before settledPrefixCount; 63 more thinking deltas fill the
            // 64-entry ring buffer without overflowing, and the 65th mutation evicts delta 1.
            stream.applyDelta(AgentStreamDelta(
                pane: 11,
                supported: true,
                agentKind: "claude",
                sessionId: "s-overflow",
                reset: false,
                items: [
                    AgentItem(seq: 4, timestampMs: 1_300, kind: .toolResult(callId: "old1", name: "Edit", output: "ok", isError: false, truncated: false)),
                ],
                hasMore: false,
                totalItems: 4
            ))
            for idx in 0..<63 {
                let seq = UInt64(5 + idx)
                stream.applyDelta(AgentStreamDelta(
                    pane: 11,
                    supported: true,
                    agentKind: "claude",
                    sessionId: "s-overflow",
                    reset: false,
                    items: [
                        AgentItem(seq: seq, timestampMs: 1_400 + seq, kind: .thinking(text: "step \(idx)")),
                    ],
                    hasMore: false,
                    totalItems: seq
                ))
            }
            XCTAssertEqual(stream.displayItemsRebuildGeneration, genBefore)
            XCTAssertEqual(
                stream.earliestMutatedDisplayIndex(after: revBefore, rebuildGeneration: genBefore),
                1,
                "at exactly 64 mutations, the original revision must still resolve to index 1"
            )
            // 65th mutation overflows the 64-entry ring buffer without triggering a full rebuild.
            stream.applyDelta(AgentStreamDelta(
                pane: 11,
                supported: true,
                agentKind: "claude",
                sessionId: "s-overflow",
                reset: false,
                items: [
                    AgentItem(seq: 68, timestampMs: 1_468, kind: .thinking(text: "step 63")),
                ],
                hasMore: false,
                totalItems: 68
            ))
            XCTAssertEqual(stream.displayItemsRebuildGeneration, genBefore)
            XCTAssertNil(stream.earliestMutatedDisplayIndex(after: revBefore, rebuildGeneration: genBefore))
            let afterOverflow = cache.summaries(for: stream, gitRoot: "/repo", cwd: "/repo")
            XCTAssertEqual(cache.fullRecomputeCount, 2)
            XCTAssertEqual(afterOverflow["a-3"]?.editedFiles, ["overflow.swift"])
            XCTAssertEqual(
                afterOverflow,
                AgentChatDisplayItem.turnSummaries(in: stream.displayItems, gitRoot: "/repo", cwd: "/repo")
            )
        }

        // (c) Replacing the entire window forces a rebuild and a full summary scan.
        do {
            let stream = PaneAgentStream(maxItems: 3)
            stream.applySnapshot(
                AgentStreamSnapshot(
                    pane: 12,
                    supported: true,
                    agentKind: "claude",
                    sessionId: "s-trim",
                    items: [
                        AgentItem(seq: 1, timestampMs: 1_000, kind: .user(text: "First")),
                        AgentItem(seq: 2, timestampMs: 1_100, kind: .toolCall(callId: "t1", name: "Edit", summary: "/repo/first.swift", detail: nil, isDiff: true)),
                        AgentItem(seq: 3, timestampMs: 1_200, kind: .assistant(text: "Done 1")),
                    ],
                    hasMore: false,
                    totalItems: 3
                ),
                prepend: false
            )
            let cache = AgentTurnSummaryCache()
            let s1 = cache.summaries(for: stream, gitRoot: "/repo", cwd: "/repo")
            XCTAssertEqual(s1["a-3"]?.editedFiles, ["first.swift"])
            XCTAssertEqual(cache.fullRecomputeCount, 1)
            let revBefore = stream.displayItemsRevision
            let genBefore = stream.displayItemsRebuildGeneration

            stream.applyDelta(AgentStreamDelta(
                pane: 12,
                supported: true,
                agentKind: "claude",
                sessionId: "s-trim",
                reset: false,
                items: [
                    AgentItem(seq: 4, timestampMs: 1_300, kind: .user(text: "Second")),
                    AgentItem(seq: 5, timestampMs: 1_400, kind: .toolCall(callId: "t2", name: "Edit", summary: "/repo/second.swift", detail: nil, isDiff: true)),
                    AgentItem(seq: 6, timestampMs: 1_500, kind: .assistant(text: "Done 2")),
                ],
                hasMore: false,
                totalItems: 6
            ))
            XCTAssertEqual(stream.displayItemsRebuildGeneration, genBefore + 1)
            XCTAssertNil(stream.earliestMutatedDisplayIndex(after: revBefore, rebuildGeneration: genBefore))
            let s2 = cache.summaries(for: stream, gitRoot: "/repo", cwd: "/repo")
            XCTAssertEqual(cache.fullRecomputeCount, 2)
            XCTAssertNil(s2["a-3"])
            XCTAssertEqual(s2["a-6"]?.editedFiles, ["second.swift"])
            XCTAssertEqual(
                s2,
                AgentChatDisplayItem.turnSummaries(in: stream.displayItems, gitRoot: "/repo", cwd: "/repo")
            )
        }

        // (d) Deallocating a cached `PaneAgentStream` must NOT falsely hit the `displayItems` overload.
        do {
            let cache = AgentTurnSummaryCache()
            weak var weakStream: PaneAgentStream?
            var savedDisplayItems: [AgentChatDisplayItem] = []

            do {
                let ephemeral = PaneAgentStream()
                weakStream = ephemeral
                ephemeral.applySnapshot(
                    AgentStreamSnapshot(
                        pane: 13,
                        supported: true,
                        agentKind: "claude",
                        sessionId: "s-dealloc",
                        items: [
                            AgentItem(seq: 1, timestampMs: 1_000, kind: .user(text: "Ephemeral")),
                            AgentItem(seq: 2, timestampMs: 1_100, kind: .toolCall(callId: "e1", name: "Edit", summary: "/repo/ephemeral.swift", detail: nil, isDiff: true)),
                            AgentItem(seq: 3, timestampMs: 1_200, kind: .assistant(text: "Done")),
                        ],
                        hasMore: false,
                        totalItems: 3
                    ),
                    prepend: false
                )
                let fromStream = cache.summaries(for: ephemeral, gitRoot: "/repo", cwd: "/repo")
                XCTAssertEqual(fromStream["a-3"]?.editedFiles, ["ephemeral.swift"])
                savedDisplayItems = ephemeral.displayItems
            }

            XCTAssertNil(weakStream, "ephemeral PaneAgentStream must deallocate before displayItems call")
            let countBefore = cache.recomputeCount
            let fullBefore = cache.fullRecomputeCount
            let fromArray = cache.summaries(
                for: savedDisplayItems,
                gitRoot: "/repo",
                cwd: "/repo"
            )
            XCTAssertEqual(cache.recomputeCount, countBefore + 1)
            XCTAssertEqual(cache.fullRecomputeCount, fullBefore + 1)
            XCTAssertEqual(fromArray["a-3"]?.editedFiles, ["ephemeral.swift"])
            XCTAssertEqual(
                fromArray,
                AgentChatDisplayItem.turnSummaries(in: savedDisplayItems, gitRoot: "/repo", cwd: "/repo")
            )
        }
    }

    func testSlidingHistoryMatchesFreshFoldAcrossToolAndTurnBoundaries() {
        let call: AgentItemKind = .toolCall(callId: "x", name: "Edit", summary: "/repo/a", detail: nil, isDiff: true)
        let result: AgentItemKind = .toolResult(callId: "x", name: nil, output: "late", isError: true, truncated: true)
        let user: AgentItemKind = .user(text: "next")
        let answer: AgentItemKind = .assistant(text: "done")
        let kinds: [AgentItemKind] = [
            user, call, result, answer, user, .thinking(text: "work"), answer,
            user, call, answer, user, result, answer, user, call, call, result,
            .thinking(text: "more"), answer, user, call, answer, user, answer,
            user, answer, user, result, .other(label: "tokens", text: "10"), answer,
            user, answer, user, answer, user, answer, user, answer,
            .toolCall(callId: "plan", name: "write_todos", summary: "- [x] Done", detail: nil, isDiff: false),
            answer, user, answer, user, answer, user, answer, user,
            .thinking(text: "first"), .thinking(text: "second"), call, answer, result, user, answer,
        ]
        let all = kinds.enumerated().map { index, kind in
            AgentItem(seq: UInt64(index + 1), timestampMs: UInt64(index * 100), kind: kind,
                      attachments: [.path(id: "m\(index)", path: "file", cwd: nil, mime: nil, alt: nil)])
        }
        func check(limit: Int, batchSize: Int) {
            let stream = PaneAgentStream(maxItems: limit)
            let cache = AgentTurnSummaryCache()
            let lagging = AgentTurnSummaryCache()
            for start in stride(from: 0, to: all.count, by: batchSize) {
                let index = min(start + batchSize, all.count) - 1
                let item = all[index]
                stream.applyDelta(AgentStreamDelta(
                    pane: 1, supported: true, agentKind: "claude", sessionId: "s",
                    reset: false, items: Array(all[start...index]), hasMore: false, totalItems: item.seq
                ))
                let context = "limit \(limit), batch \(batchSize), seq \(item.seq)"
                let expected = Array(all[...index].suffix(limit))
                let timeline = AgentTimelineEntry.build(from: expected)
                let display = AgentChatDisplayItem.group(from: timeline)
                XCTAssertEqual(stream.items, expected, context)
                XCTAssertEqual(stream.earliestSeq, expected.first?.seq, context)
                XCTAssertEqual(stream.hasMore, index >= limit, context)
                XCTAssertEqual(stream.totalItems, item.seq, context)
                XCTAssertEqual(stream.cachedTranscriptPlan, AgentPlanCardModel.parseLatestTranscriptPlan(in: expected), context)
                XCTAssertEqual(stream.timeline, timeline, context)
                XCTAssertEqual(stream.displayItems, display, context)
                XCTAssertEqual(stream.attachmentsBySeq, Dictionary(uniqueKeysWithValues: expected.map {
                    ($0.seq, $0.attachments)
                }), context)
                let summaries = AgentChatDisplayItem.turnSummaries(in: display)
                XCTAssertEqual(cache.summaries(for: stream, gitRoot: nil, cwd: nil), summaries, context)
                if (start / batchSize).isMultiple(of: 3) {
                    XCTAssertEqual(lagging.summaries(for: stream, gitRoot: nil, cwd: nil), summaries, context)
                }
            }
        }
        for limit in [1, 4, 7, 12] {
            for size in [1, 2, 3, 8] { check(limit: limit, batchSize: size) }
        }
    }

    func testTrimWithBatchedLateResultRefoldsSettledToolSummary() {
        let stream = PaneAgentStream(maxItems: 7)
        let cache = AgentTurnSummaryCache()
        let seed = [
            AgentItem(seq: 1, kind: .notice(text: "old", isError: false)),
            AgentItem(seq: 2, kind: .user(text: "First")),
            AgentItem(seq: 3, kind: .assistant(text: "Done")),
            AgentItem(seq: 4, kind: .user(text: "Second")),
            AgentItem(seq: 5, kind: .toolCall(callId: "late", name: "", summary: "/repo/a.swift", detail: nil, isDiff: false)),
            AgentItem(seq: 6, kind: .assistant(text: "Finished")),
        ]
        stream.applySnapshot(.init(pane: 1, supported: true, agentKind: "claude", sessionId: "s",
                                   items: seed, hasMore: false, totalItems: 6), prepend: false)
        XCTAssertEqual(cache.summaries(for: stream, gitRoot: "/repo", cwd: nil)["a-6"]?.editedFiles, [])
        let generation = stream.displayItemsRebuildGeneration
        let folds = cache.fullRecomputeCount
        let batch = [
            AgentItem(seq: 7, kind: .toolResult(callId: "late", name: "Edit", output: "ok", isError: false, truncated: false)),
            AgentItem(seq: 8, kind: .assistant(text: "More")),
        ]
        stream.applyDelta(.init(pane: 1, supported: true, agentKind: "claude", sessionId: "s",
                                items: batch, totalItems: 8))
        XCTAssertEqual(stream.items, Array(seed.dropFirst()) + batch)
        XCTAssertEqual(stream.displayItemsRebuildGeneration, generation)
        let summaries = cache.summaries(for: stream, gitRoot: "/repo", cwd: nil)
        XCTAssertEqual(cache.fullRecomputeCount, folds + 1)
        XCTAssertEqual(summaries["a-6"]?.editedFiles, ["a.swift"])
        let display = AgentChatDisplayItem.group(from: AgentTimelineEntry.build(from: stream.items))
        XCTAssertEqual(summaries, AgentChatDisplayItem.turnSummaries(in: display, gitRoot: "/repo", cwd: nil))
    }

    func testSteadyStatePerformanceAtDefaultHistoryCeilingSeparateFromAppendOnly() {
        func makeTurnItems(startSeq: UInt64, count: Int, thinking: Bool = false) -> [AgentItem] {
            var out: [AgentItem] = []
            out.reserveCapacity(count)
            for idx in 0..<count {
                let seq = startSeq + UInt64(idx)
                let ts = 1_000 + seq * 10
                let phase = idx % (thinking ? 5 : 4)
                switch (phase, thinking) {
                case (0, _):
                    out.append(AgentItem(seq: seq, timestampMs: ts, kind: .user(text: "Prompt \(seq)")))
                case (1, true):
                    out.append(AgentItem(seq: seq, timestampMs: ts, kind: .thinking(text: "Checking")))
                case (1, false), (2, true):
                    out.append(AgentItem(seq: seq, timestampMs: ts, kind: .toolCall(callId: "c\(seq)", name: "Edit", summary: "/repo/f\(seq % 20).swift", detail: nil, isDiff: true)))
                case (2, false), (3, true):
                    out.append(AgentItem(seq: seq, timestampMs: ts, kind: .toolResult(callId: "c\(seq - 1)", name: "Edit", output: "ok", isError: false, truncated: false)))
                default:
                    out.append(AgentItem(seq: seq, timestampMs: ts, kind: .assistant(text: "Response \(seq)")))
                }
            }
            return out
        }

        // 1. Append-only below the default 1,500-item ceiling (incremental path).
        let appendOnlyStream = PaneAgentStream()
        let appendOnlyCache = AgentTurnSummaryCache()
        let seedBelowCeiling = makeTurnItems(startSeq: 1, count: 1_200)
        appendOnlyStream.applySnapshot(
            AgentStreamSnapshot(
                pane: 20,
                supported: true,
                agentKind: "claude",
                sessionId: "s-append-only",
                items: seedBelowCeiling,
                hasMore: false,
                totalItems: 1_200
            ),
            prepend: false
        )
        _ = appendOnlyCache.summaries(for: appendOnlyStream, gitRoot: "/repo", cwd: "/repo")
        let appendRebuildBefore = appendOnlyStream.displayItemsRebuildGeneration
        let appendFullBefore = appendOnlyCache.fullRecomputeCount
        let appendUsers = (1_201...1_240).map { makeTurnItems(startSeq: UInt64($0), count: 1)[0] }
        let tAppend0 = CFAbsoluteTimeGetCurrent()
        for item in appendUsers {
            appendOnlyStream.applyDelta(AgentStreamDelta(
                pane: 20,
                supported: true,
                agentKind: "claude",
                sessionId: "s-append-only",
                reset: false,
                items: [item],
                hasMore: false,
                totalItems: item.seq
            ))
            _ = appendOnlyCache.summaries(for: appendOnlyStream, gitRoot: "/repo", cwd: "/repo")
        }
        let appendOnlyMs = (CFAbsoluteTimeGetCurrent() - tAppend0) * 1_000.0
        XCTAssertEqual(appendOnlyStream.displayItemsRebuildGeneration, appendRebuildBefore)
        XCTAssertEqual(appendOnlyCache.fullRecomputeCount, appendFullBefore)

        func measureCeiling(_ label: String, seed: [AgentItem], incoming: [AgentItem], batchSize: Int) -> Double {
            let stream = PaneAgentStream()
            let cache = AgentTurnSummaryCache()
            stream.applySnapshot(.init(pane: 21, supported: true, agentKind: "claude", sessionId: "s",
                                       items: seed, hasMore: false, totalItems: 1_500), prepend: false)
            XCTAssertFalse(stream.retainHistoryCeilingDuringBackfill)
            XCTAssertEqual(stream.items.count, 1_500)
            _ = cache.summaries(for: stream, gitRoot: "/repo", cwd: "/repo")
            let generation = stream.displayItemsRebuildGeneration
            let folds = cache.fullRecomputeCount
            let batches = stride(from: 0, to: incoming.count, by: batchSize).map {
                Array(incoming[$0..<($0 + batchSize)])
            }
            XCTAssertEqual(batches.count, 40)
            let start = CFAbsoluteTimeGetCurrent()
            for batch in batches {
                stream.applyDelta(.init(pane: 21, supported: true, agentKind: "claude", sessionId: "s",
                                        items: batch, totalItems: batch.last!.seq))
                _ = cache.summaries(for: stream, gitRoot: "/repo", cwd: "/repo")
            }
            let elapsed = (CFAbsoluteTimeGetCurrent() - start) * 1_000
            XCTAssertEqual(stream.items, Array((seed + incoming).suffix(1_500)), label)
            XCTAssertTrue(stream.hasMore)
            XCTAssertEqual(stream.displayItemsRebuildGeneration, generation, label)
            XCTAssertEqual(cache.fullRecomputeCount, folds, label)
            let timeline = AgentTimelineEntry.build(from: stream.items)
            let display = AgentChatDisplayItem.group(from: timeline)
            XCTAssertEqual(stream.timeline, timeline, label)
            XCTAssertEqual(stream.displayItems, display, label)
            XCTAssertEqual(cache.summaries(for: stream, gitRoot: "/repo", cwd: "/repo"),
                           AgentChatDisplayItem.turnSummaries(in: display, gitRoot: "/repo", cwd: "/repo"), label)
            return elapsed
        }

        let seed = makeTurnItems(startSeq: 1, count: 1_500)
        let users = (1_501...1_540).map { makeTurnItems(startSeq: UInt64($0), count: 1)[0] }
        let qa = measureCeiling("QA users", seed: seed, incoming: users, batchSize: 1)
        let incoming = makeTurnItems(startSeq: 1_501, count: 40)
        let mixedTurns = AgentTimelineEntry.build(from: incoming)
        XCTAssertEqual(mixedTurns.count, 30)
        XCTAssertEqual(AgentChatDisplayItem.turnSummaries(in: AgentChatDisplayItem.group(from: mixedTurns)).count, 10)
        let mixed = measureCeiling("mixed", seed: seed, incoming: incoming, batchSize: 1)
        let burst = measureCeiling("burst", seed: seed, incoming: makeTurnItems(startSeq: 1_501, count: 160), batchSize: 4)
        let steps = makeTurnItems(startSeq: 1, count: 1_500, thinking: true)
        let single = measureCeiling("multi-step", seed: steps,
                                    incoming: makeTurnItems(startSeq: 1_501, count: 40, thinking: true), batchSize: 1)
        let split = measureCeiling("split burst", seed: steps,
                                   incoming: makeTurnItems(startSeq: 1_501, count: 120, thinking: true), batchSize: 3)
        print(String(format: "AgentChatPerf: append_only_40=%.2fms ceiling_trim_1500_40=%.2fms mixed=%.2fms burst4=%.2fms steps=%.2fms steps3=%.2fms",
                     appendOnlyMs, qa, mixed, burst, single, split))
    }

    func testSyntaxHighlighterCoalescesLargePlainAndCommentBlocksLosslessly() throws {
        let proseLine = "here are plain documentation words and identifiers like foo_bar across lines.\n"
        let largeMarkdown = String(repeating: proseLine, count: 550)
        XCTAssertLessThanOrEqual(largeMarkdown.utf8.count, SyntaxHighlighter.maxBlockBytes)

        let mdTokens = SyntaxHighlighter.tokenize(largeMarkdown, language: .markdown)
        XCTAssertEqual(mdTokens.count, 1)
        XCTAssertEqual(mdTokens.first?.kind, .plain)
        XCTAssertEqual(mdTokens.first?.text, largeMarkdown)

        let commentBody = "/*\n" + String(repeating: "comment text line without closing stars\n", count: 800) + "*/\nlet x = 1"
        XCTAssertLessThanOrEqual(commentBody.utf8.count, SyntaxHighlighter.maxBlockBytes)
        let swiftTokens = SyntaxHighlighter.tokenize(commentBody, language: .swift)
        XCTAssertEqual(swiftTokens.map(\.text).joined(), commentBody)
        let commentTokens = swiftTokens.filter { $0.kind == .comment }
        XCTAssertEqual(commentTokens.count, 1, "800-line block comment must coalesce into a single .comment token")
        let commentToken = try XCTUnwrap(commentTokens.first)
        XCTAssertTrue(commentToken.text.hasPrefix("/*\n"))
        XCTAssertTrue(commentToken.text.hasSuffix("*/"))
        XCTAssertTrue(swiftTokens.contains(where: { $0.kind == .keyword && $0.text == "let" }))
    }
}
