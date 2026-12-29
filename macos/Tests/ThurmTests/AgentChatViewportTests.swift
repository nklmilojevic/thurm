import AppKit
import SwiftUI
import XCTest
@testable import Thurm

@MainActor
final class MountedChat {
    let window: NSWindow
    private(set) var view: NSHostingView<AnyView>!
    weak var editor: NSTextView?
    var preview: String?

    init(_ model: AgentChatPaneViewModel) {
        _ = NSApplication.shared
        let pane = model.pane
        let store = AgentStreamStore.shared
        window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 720, height: 700),
                              styleMask: [.borderless], backing: .buffered, defer: false)
        let root = AgentChatPaneView(
            pane: pane, store: store, viewModel: model, onSwitchToTerminal: {}, onFocusPane: {},
            onRegisterComposerTextView: { [weak self] in self?.editor = $0 }, onQuickLookMedia: { _ in },
            onQuickLookPath: { [weak self] in self?.preview = $0 },
            onOpenFileDiff: nil
        )
        view = NSHostingView(rootView: AnyView(root.environment(\.accessibilityEnabled, true)))
        window.isReleasedWhenClosed = false
        window.animationBehavior = .none
        view.sizingOptions = []
        window.contentView = view
        window.setFrameOrigin(NSPoint(x: -8000, y: -8000))
        window.orderBack(nil)
    }

    func control(_ name: String) -> AnyObject? {
        var seen = Set<ObjectIdentifier>()
        func find(_ node: AnyObject) -> AnyObject? {
            guard seen.insert(ObjectIdentifier(node)).inserted, let object = node as? NSObject else { return nil }
            for key in ["accessibilityLabel", "accessibilityTitle", "accessibilityValue"]
                where object.responds(to: NSSelectorFromString(key)) {
                let value = object.value(forKey: key)
                let label = (value as? NSAttributedString)?.string ?? (value as? String)
                if label == name { return node }
            }
            for child in node.accessibilityChildren?() ?? [] {
                if let match = find(child as AnyObject) { return match }
            }
            return nil
        }
        if let match = find(window) { return match }
        // A hosted NSScrollView can omit SwiftUI children from its AppKit tree.
        for y in stride(from: 4, to: view.bounds.height, by: 8) {
            for x in stride(from: 8, to: view.bounds.width, by: 16) {
                let point = window.convertPoint(toScreen: view.convert(CGPoint(x: x, y: y), to: nil))
                guard let node = view.accessibilityHitTest(point) else { continue }
                if let match = find(node as AnyObject) { return match }
            }
        }
        return nil
    }
}

@MainActor
final class AgentChatViewportTests: XCTestCase {
    private let pane = PaneKey("viewport-test", 900001)
    private var store: AgentStreamStore { .shared }
    private var previous: (@MainActor (HostId) -> Bool)!
    private var model: AgentChatPaneViewModel!
    private var chat: MountedChat!
    private var window: NSWindow { chat.window }
    private var view: NSView { chat.view }

    override func setUp() async throws {
        try await super.setUp()
        _ = NSApplication.shared
        let info = try XCTUnwrap(PaneInfo(json: [
            "id": 900001, "title": "Test", "alive": true, "cwd": "/repo/Sources",
            "agent": ["kind": "codex", "name": "Codex", "status": "Working", "session_id": "demo"]
        ], host: pane.host))
        store.notePaneInfoUpdated(info)
        previous = store.isConnected
        store.isConnected = { _ in true }
        let permissions = PendingPermissionStore(isConnected: { _ in true }, supportsAgentInterrupt: { _ in false })
        model = AgentChatPaneViewModel(pane: pane, store: store, permissionStore: permissions)
        chat = MountedChat(model)
    }

    override func tearDown() async throws {
        chat?.window.close()
        chat = nil
        model = nil
        store.clearPane(pane)
        if let previous { store.isConnected = previous }
        try await super.tearDown()
    }

    private func descendants(_ node: NSView) -> [NSView] {
        [node] + node.subviews.flatMap(descendants)
    }

    private func visibleAnswers() -> [String: CGFloat] {
        var positions: [String: CGFloat] = [:]
        for case let text as NSTextView in descendants(view) where text.string.hasPrefix("Answer") {
            let rect = view.convert(text.bounds, from: text)
            if rect.minY >= 40, rect.minY < 500 { positions[text.string] = rect.minY }
        }
        return positions
    }

    private func settle() async throws {
        view.layoutSubtreeIfNeeded()
        try await Task.sleep(for: .milliseconds(400))
        view.layoutSubtreeIfNeeded()
    }

    private func row(_ seq: Int) -> AgentItem {
        let kind: AgentItemKind = seq.isMultiple(of: 2)
            ? .assistant(text: "Answer \(seq). A long paragraph wraps as the pane resizes while more history loads.")
            : .user(text: "Question \(seq)")
        return AgentItem(seq: UInt64(seq), kind: kind)
    }

    private func snapshot(_ items: [AgentItem], session: String = "demo", prepend: Bool = false) {
        model.stream.applySnapshot(.init(pane: 900001, supported: true, agentKind: "codex", sessionId: session,
                                         items: items, totalItems: 400), prepend: prepend)
    }

    private func scrollView() throws -> NSScrollView {
        try XCTUnwrap(descendants(view).compactMap { $0 as? NSScrollView }.first { $0.bounds.height > 300 })
    }

    private func move(_ scroll: NSScrollView, by delta: CGFloat) {
        NotificationCenter.default.post(name: NSScrollView.willStartLiveScrollNotification, object: scroll)
        let clip = scroll.contentView
        clip.scroll(to: NSPoint(x: 0, y: clip.bounds.minY + delta))
        scroll.reflectScrolledClipView(clip)
        NotificationCenter.default.post(name: NSScrollView.didEndLiveScrollNotification, object: scroll)
    }

    private func press(_ name: String) async throws {
        let control = try XCTUnwrap(chat.control(name), name)
        XCTAssertTrue(control.accessibilityPerformPress(), name)
        try await settle()
    }

    func testLegacyStopPausesTheQueue() async throws {
        let saved = store.hasCapability
        defer { store.hasCapability = saved }
        store.hasCapability = { _, capability in capability == "agent-stream" }
        XCTAssertTrue(store.queuePrompt(pane: pane, text: "Later", attachments: []))
        try await settle()
        try await press("Stop active agent turn")
        XCTAssertEqual(store.promptQueue(for: pane).pauseReason, .interrupted)
    }

    func testSummaryOnlyWriteNeverRequestsGitOrOffersFileActions() async throws {
        model.fetchWorkingDiff = { _ in
            XCTFail("An unverified summary triggered a working diff")
            return GitDiff(root: "/repo", branch: "main", files: [])
        }
        snapshot([AgentItem(seq: 1, kind: .toolCall(callId: "write", name: "Write",
            summary: "Auth.swift", detail: #"{"TargetFile":"Auth.swift"}"#, isDiff: false))])
        try await settle()
        try await press("Changes")
        XCTAssertNotNil(chat.control("Auth.swift"))
        XCTAssertNil(chat.control("Quick Look"))
        XCTAssertNil(chat.control("Review diff for Auth.swift"))
    }

    func testTruncatedEditCanReviewOnlyItsRecordedText() async throws {
        model.fetchWorkingDiff = { _ in
            XCTFail("Headerless text must never cause a Git lookup")
            return GitDiff(root: "/repo", branch: "main", files: [])
        }
        let body = "--- a/decoy.swift\n+++ b/decoy.swift\n+line\n"
        snapshot([AgentItem(seq: 1, kind: .toolCall(callId: "edit", name: "Edit",
            summary: "real.swift", detail: body, isDiff: true))])
        try await settle()
        try await press("Changes")
        XCTAssertNil(chat.control("Quick Look"))
        XCTAssertNil(chat.control("Review diff for decoy.swift"))
        try await press("Review diff for real.swift")
        XCTAssertNotNil(chat.control(body))
    }

    func testWriteReviewsCurrentWorkingDiff() async throws {
        let expected = pane
        model.fetchWorkingDiff = { requested in
            XCTAssertEqual(requested, expected)
            return GitDiff(root: "/repo", branch: "main", files: [
                GitDiffFile(path: "Auth.swift", status: .modified, patch: "wrong file"),
                GitDiffFile(path: "Sources/Auth.swift", status: .modified, patch: "-old contents\n+new contents")
            ])
        }
        snapshot([AgentItem(seq: 1, kind: .toolCall(callId: "write", name: "write_to_file",
            summary: "Writing a file", detail: #"{"TargetFile":"Auth.swift"}"#, isDiff: false))])
        try await settle()
        try await press("Changes")
        XCTAssertNotNil(chat.control("Quick Look"))
        try await press("Review diff for Auth.swift")
        XCTAssertNotNil(chat.control("-old contents\n+new contents"))
    }

    func testInspectorFileRowUsesAnotherLineForNestedPaths() {
        func height(_ path: String) -> CGFloat {
            let row = AgentMacFileActionRow(
                pane: pane, path: path, chrome: SessionManager.shared.config.chrome,
                onQuickLook: {}, onOpenDiff: nil
            )
            return NSHostingView(rootView: row.frame(width: 274)).fittingSize.height
        }
        let single = height("Search.swift")
        let nested = height("Sources/Search.swift")
        XCTAssertGreaterThan(nested, single)
        XCTAssertEqual(height(String(repeating: "LongFolder/", count: 30) + "Search.swift"), nested, accuracy: 1)
    }

    func testExpandedRelativeAliasesRefreshAfterEarlierWriteSucceeds() async throws {
        try await checkExpandedAliases("Auth.swift", "./Auth.swift", successfulCall: 1)
    }

    func testExpandedAbsoluteAliasRefreshesAfterLaterRelativeWriteSucceeds() async throws {
        try await checkExpandedAliases("/repo//Sources/./Auth.swift", "./Auth.swift", successfulCall: 2)
    }

    func testExpandedAliasesUseFetchedGitRootWhenPaneDirectoryIsUnknown() async throws {
        let info = try XCTUnwrap(PaneInfo(json: [
            "id": 900001, "title": "Test", "alive": true,
            "agent": ["kind": "codex", "name": "Codex", "status": "Working", "session_id": "demo"]
        ], host: pane.host))
        store.notePaneInfoUpdated(info)
        XCTAssertNil(model.paneState.cwd)
        try await checkExpandedAliases("Sources/Auth.swift", "/repo/Sources/Auth.swift", successfulCall: 1)
    }

    private func checkExpandedAliases(_ first: String, _ second: String, successfulCall: UInt64) async throws {
        var fetches = 0
        let stale = "-before\n+stale"
        var patch = stale
        model.fetchWorkingDiff = { _ in
            fetches += 1
            return GitDiff(root: "/repo", branch: "main", files: [
                GitDiffFile(path: "Sources/Auth.swift", status: .modified, patch: patch),
                GitDiffFile(path: "Other/Auth.swift", status: .modified, patch: "other directory")
            ])
        }
        let paths = [first, second, "/repo/Other/Auth.swift"]
        var calls = paths.enumerated().map { index, path in
            AgentItem(seq: UInt64(index + 1), kind: .toolCall(callId: String(index + 1), name: "write_to_file",
                summary: "Writing a file", detail: #"{"TargetFile":"\#(path)"}"#, isDiff: false))
        }
        calls.append(AgentItem(seq: 4, kind: .toolCall(callId: "4", name: "Write",
            summary: first, detail: "File contents", isDiff: false)))
        snapshot(calls)
        try await settle()
        try await press("Changes")
        for path in paths { try await press("Review diff for \(path)") }
        XCTAssertEqual(fetches, 3)
        XCTAssertNotNil(chat.control(stale))
        XCTAssertNotNil(chat.control("other directory"))

        func finish(_ call: UInt64, seq: UInt64, failed: Bool) {
            model.stream.applyDelta(.init(pane: 900001, supported: true, agentKind: "codex", sessionId: "demo",
                items: [AgentItem(seq: seq, kind: .toolResult(callId: String(call), name: nil,
                    output: "finished", isError: failed, truncated: false))], totalItems: 400))
        }
        finish(4, seq: 5, failed: false)
        try await settle()
        XCTAssertEqual(fetches, 3, "A matching summary must not invalidate a verified file")
        patch = "-before\n+saved"
        finish(successfulCall, seq: 6, failed: false)
        try await settle()
        XCTAssertEqual(fetches, 5, "Both aliases should refresh, leaving the other directory alone")
        XCTAssertNil(chat.control(stale))
        XCTAssertNotNil(chat.control(patch))
        finish(successfulCall == 1 ? 2 : 1, seq: 7, failed: true)
        try await settle()
        XCTAssertEqual(fetches, 5)
        XCTAssertNil(chat.control(stale))
        XCTAssertNotNil(chat.control(patch))
        XCTAssertNotNil(chat.control("other directory"))
    }

    func testExpandedReviewLoadsWhenWriteReplacesRecordedPatch() async throws {
        var fetches = 0
        var patchOnDisk = "-before\n+unchanged"
        model.fetchWorkingDiff = { _ in
            fetches += 1
            return GitDiff(root: "/repo", branch: "main", files: [
                GitDiffFile(path: "Sources/Auth.swift", status: .modified, patch: patchOnDisk)
            ])
        }
        let patch = "--- Auth.swift\n+++ Auth.swift\n-before\n+recorded"
        let edit = AgentItem(seq: 1, kind: .toolCall(callId: "edit", name: "Edit",
            summary: "Auth.swift", detail: patch, isDiff: true))
        snapshot([edit])
        try await settle()
        try await press("Changes")
        try await press("Review diff for Auth.swift")
        XCTAssertNotNil(chat.control(patch))
        snapshot([edit, AgentItem(seq: 2, kind: .toolCall(callId: "write", name: "write_to_file",
            summary: "Write Auth.swift", detail: #"{"TargetFile":"Auth.swift"}"#, isDiff: false))])
        try await settle()
        XCTAssertEqual(fetches, 1)
        XCTAssertNotNil(chat.control(patchOnDisk))
        model.stream.applyDelta(.init(pane: 900001, supported: true, agentKind: "codex", sessionId: "demo",
            items: [AgentItem(seq: 3, kind: .toolCall(callId: "again", name: "write_to_file",
                summary: "Write Auth.swift", detail: #"{"TargetFile":"Auth.swift"}"#, isDiff: false))], totalItems: 400))
        try await settle()
        XCTAssertEqual(fetches, 2)
        XCTAssertNotNil(chat.control(patchOnDisk))
        func result(_ seq: UInt64, call: String, failed: Bool) {
            model.stream.applyDelta(.init(pane: 900001, supported: true, agentKind: "codex", sessionId: "demo",
                items: [AgentItem(seq: seq, kind: .toolResult(callId: call, name: nil,
                    output: "finished", isError: failed, truncated: false))], totalItems: 400))
        }
        patchOnDisk = "-before\n+first write succeeded"
        result(4, call: "write", failed: false)
        try await settle()
        XCTAssertEqual(fetches, 3)
        XCTAssertNotNil(chat.control(patchOnDisk))
        result(5, call: "again", failed: true)
        try await settle()
        XCTAssertEqual(fetches, 3, "A later failure must not reload the patch")
        XCTAssertNotNil(chat.control(patchOnDisk))
        model.stream.applyDelta(.init(pane: 900001, supported: true, agentKind: "codex", sessionId: "demo",
            items: [AgentItem(seq: 6, kind: .toolCall(callId: "last", name: "write_to_file",
                summary: "Write Auth.swift", detail: #"{"TargetFile":"Auth.swift"}"#, isDiff: false))], totalItems: 400))
        try await settle()
        XCTAssertEqual(fetches, 4)
        patchOnDisk = "-before\n+latest write succeeded"
        result(7, call: "last", failed: false)
        try await settle()
        XCTAssertEqual(fetches, 5)
        XCTAssertNotNil(chat.control(patchOnDisk))
    }

    private func mountAcpEdit(_ patch: String, session: String = "demo", agent: String = "codex") async throws {
        model.fetchWorkingDiff = { _ in
            XCTFail("A recorded ACP edit must not request a working diff")
            return GitDiff(root: "/repo", branch: "main", files: [])
        }
        model.paneState.setAcpState(AcpSessionState(pane: 900001, agent: agent, sessionId: session))
        snapshot([
            AgentItem(seq: 1, kind: .toolCall(callId: "tc-1", name: "edit", summary: "Edit main.rs",
                                             detail: patch, isDiff: true)),
            AgentItem(seq: 2, kind: .toolResult(callId: "tc-1", name: nil, output: "Applied edit",
                                               isError: false, truncated: false))
        ])
        try await settle()
        try await press("Changes")
    }

    func testAcpTranslatorSingleFileReplacementUsesRecordedPathAndPatch() async throws {
        let patch = "--- src/main.rs\n+++ src/main.rs\n-let x = 1;\n+let x = 2;\n"
        try await mountAcpEdit(patch)
        try await press("Quick Look")
        XCTAssertEqual(chat.preview, "src/main.rs")
        try await press("Review diff for src/main.rs")
        XCTAssertNotNil(chat.control(patch))
    }

    func testAcpAdditionUsesMatchingSessionForAmbiguousRepeatedHeaders() async throws {
        let patch = "--- src/main.rs\n+++ src/main.rs\n+let x = 2;\n"
        try await mountAcpEdit(patch)
        try await press("Quick Look")
        XCTAssertEqual(chat.preview, "src/main.rs")
        try await press("Review diff for src/main.rs")
        XCTAssertNotNil(chat.control(patch))
    }

    func testAcpDiffPreservesTruncationNoticeAfterCompleteLine() async throws {
        let patch = "--- src/main.rs\n+++ src/main.rs\n+let x = 2;\n\n… [diff truncated]"
        try await mountAcpEdit(patch)
        try await press("Review diff for src/main.rs")
        XCTAssertNotNil(chat.control(patch))
    }

    func testUnrelatedAcpSessionCannotAuthorizeAnAmbiguousEdit() async throws {
        try await mountAcpEdit("--- src/main.rs\n+++ src/main.rs\n+let x = 2;\n", session: "elsewhere")
        XCTAssertNil(chat.control("Quick Look"))
        XCTAssertNil(chat.control("Review diff for src/main.rs"))
    }

    func testUnrelatedAcpProviderCannotAuthorizeAnAmbiguousEdit() async throws {
        try await mountAcpEdit("--- src/main.rs\n+++ src/main.rs\n+let x = 2;\n", agent: "pi")
        XCTAssertNil(chat.control("Quick Look"))
        XCTAssertNil(chat.control("Review diff for src/main.rs"))
    }

    func testAcpRequiresMatchingHeaderPaths() async throws {
        try await mountAcpEdit("--- a/old.rs\n+++ b/decoy.rs\n-old\n+new\n")
        XCTAssertNil(chat.control("Quick Look"))
        XCTAssertNil(chat.control("Review diff for decoy.rs"))
    }

    func testAcpEditKeepsMarkerLikeSourceInTheFirstFile() async throws {
        let first = "--- src/main.rs\n+++ src/main.rs\n--- old\n+++ new\n"
        let second = "--- tests/main.rs\n+++ tests/main.rs\n+new test\n"
        try await mountAcpEdit(first + "\n" + second)
        XCTAssertNil(chat.control("Review diff for new"))
        try await press("Review diff for src/main.rs")
        XCTAssertNotNil(chat.control(first))
        try await press("Review diff for tests/main.rs")
        XCTAssertNotNil(chat.control(second))
    }

    func testUnifiedAndApplyPatchSectionsKeepTheirOwnFileActions() async throws {
        let unified = "--- a/src/main.rs\n+++ b/src/main.rs\n@@ -1 +1 @@\n--- old\n+++ new"
        let patch = "*** Update File: tests/main.rs\n@@\n-previous\n+current"
        snapshot([
            AgentItem(seq: 1, kind: .toolCall(callId: "unified", name: "edit_file", summary: "Edit main.rs",
                                             detail: unified, isDiff: true)),
            AgentItem(seq: 2, kind: .toolCall(callId: "patch", name: "apply_patch", summary: "patch",
                                             detail: patch, isDiff: true))
        ])
        try await settle()
        try await press("Changes")
        try await press("Review diff for src/main.rs")
        XCTAssertNotNil(chat.control(unified))
        try await press("Review diff for tests/main.rs")
        XCTAssertNotNil(chat.control(patch))
        XCTAssertNil(chat.control("Review diff for new"))
    }

    func testChangesOpensRecordedDiffAndQuickLooksFullPath() async throws {
        try await checkChanges(width: 1060)
    }

    func testNarrowChangesAllowsDiffReview() async throws {
        try await checkChanges(width: 520)
    }

    private func checkChanges(width: CGFloat) async throws {
        window.setContentSize(NSSize(width: width, height: 740))
        let diff = "--- Sources/Client/Auth.swift\n+++ Sources/Client/Auth.swift\n-old\n+new"
        snapshot([AgentItem(seq: 1, kind: .toolCall(callId: "write", name: "edit",
            summary: "Edit Auth.swift", detail: diff, isDiff: true))])
        try await settle()
        try await press("Changes")
        XCTAssertTrue(try XCTUnwrap(chat.control("Changes")).isAccessibilitySelected())
        XCTAssertFalse(try XCTUnwrap(chat.control("Plan")).isAccessibilitySelected())
        if width < 840 { XCTAssertNil(chat.control("Stop active agent turn")) }
        try await press("Quick Look")
        XCTAssertEqual(chat.preview, "Sources/Client/Auth.swift")
        try await press("Review diff for Sources/Client/Auth.swift")
        XCTAssertNotNil(chat.control(diff))
    }

    func testFindNavigatesToFirstIncomingMatch() async throws {
        snapshot((101...150).map(row))
        model.isFindVisible = true
        model.findQuery = "Incoming"
        try await settle()
        XCTAssertTrue(model.findMatches.isEmpty)
        snapshot([AgentItem(seq: 81, kind: .user(text: "Incoming one")),
                  AgentItem(seq: 82, kind: .assistant(text: "Incoming two"))], prepend: true)
        try await settle()
        XCTAssertEqual(model.scrollToItemRequest?.id, "u-81")
        XCTAssertEqual(model.activeFindMatchID, "u-81")
        XCTAssertLessThan(try scrollView().contentView.bounds.minY, 100)
        model.stepFind(forward: true)
        XCTAssertEqual(model.scrollToItemRequest?.id, "a-82")
    }

    func testResizePreservesCodeAndTableBelowWrappingProse() async throws {
        let prose = String(repeating: "Several words wrap as the pane gets narrower. ", count: 32)
        let code = (1...20).map { "let value\($0) = \($0)" }.joined(separator: "\n")
        let table = (1...20).map { "| Row | \($0) |" }.joined(separator: "\n")
        let body = "\(prose)\n\n```swift\n\(code)\n```\n\n\(prose)\n\n| Name | N |\n| --- | --- |\n\(table)\n\n\(prose)"
        snapshot([AgentItem(seq: 1, kind: .assistant(text: body))])
        try await settle()
        let scroll = try scrollView()
        func blockY(_ index: Int) throws -> CGFloat {
            let clip = scroll.contentView
            let blocks = descendants(scroll).compactMap { $0 as? NSScrollView }
                .filter { $0 !== scroll && $0.bounds.height > 200 }
                .map { clip.convert($0.bounds, from: $0).minY - clip.bounds.minY }.sorted()
            XCTAssertEqual(blocks.count, 2)
            return try XCTUnwrap(blocks.dropFirst(index).first)
        }
        for i in 0...1 {
            move(scroll, by: try blockY(i) + 90)
            try await settle()
            XCTAssertEqual(try blockY(i), -90, accuracy: 3)
            window.setContentSize(NSSize(width: i == 0 ? 360 : 720, height: 700))
            try await settle()
            XCTAssertEqual(try blockY(i), -90, accuracy: 3)
        }
    }

    func testResizeKeepsTheSameLineInUnevenProse() async throws {
        let short = (1...36).map { "Line \($0)" }
        let long = Array(repeating: "Several words that will wrap when the pane gets narrower. ", count: 90)
        let body = (short + ["Read here"] + long).joined(separator: "\n\n")
        snapshot([AgentItem(seq: 1, kind: .assistant(text: body))])
        try await settle()
        let scroll = try scrollView()
        func lineY() throws -> CGFloat {
            let text = try XCTUnwrap(descendants(view).compactMap { $0 as? SelectableProseTextView.ProseNSTextView }
                .first { $0.string.contains("Read here") })
            let layout = try XCTUnwrap(text.layoutManager)
            let index = (text.string as NSString).range(of: "Read here").location
            let rect = layout.lineFragmentRect(forGlyphAt: layout.glyphIndexForCharacter(at: index), effectiveRange: nil)
            return scroll.contentView.convert(rect, from: text).minY - scroll.contentView.bounds.minY
        }
        move(scroll, by: try lineY() + 3)
        try await settle()
        let before = try lineY()
        XCTAssertEqual(before, -3, accuracy: 2)
        window.setContentSize(NSSize(width: 340, height: 700))
        try await settle()
        XCTAssertEqual(try lineY(), before, accuracy: 3)
    }

    func testPrependExtendsExpandedActivityAboveVisibleStep() async throws {
        func tool(_ seq: Int) -> AgentItem {
            AgentItem(seq: UInt64(seq), kind: .toolCall(callId: "c\(seq)", name: "read",
                summary: "file\(seq).swift", detail: nil, isDiff: false))
        }
        snapshot((101...145).map(tool) + [row(146)])
        try await settle()
        try await press("Reading file145.swift")
        let scroll = try scrollView()
        move(scroll, by: -scroll.contentView.bounds.minY)
        try await settle()
        let label = "Reading file117.swift"
        func stepY() throws -> CGFloat {
            let frame = try XCTUnwrap(chat.control(label), label).accessibilityFrame()
            return window.convertToScreen(scroll.convert(scroll.bounds, to: nil)).maxY - frame.maxY
        }
        move(scroll, by: try stepY() + 2)
        try await settle()
        let before = try stepY()
        XCTAssertEqual(before, -2, accuracy: 3)
        snapshot((81...100).map(tool), prepend: true)
        try await settle()
        XCTAssertEqual(try stepY(), before, accuracy: 3)
    }

    func testFindRefreshesSameCountSnapshotToolOutputAndBoundedTrim() async throws {
        let stream = PaneAgentStream(maxItems: 4)
        model.bindStream(stream)
        snapshot([row(1), row(2), row(3)])
        model.isFindVisible = true
        model.findQuery = "Needle"
        try await settle()
        XCTAssertTrue(model.findMatches.isEmpty)

        let call = AgentItem(seq: 3, kind: .toolCall(callId: "read", name: "read",
            summary: "config", detail: nil, isDiff: false))
        snapshot([AgentItem(seq: 1, kind: .user(text: "Needle")), row(2), call])
        try await settle()
        XCTAssertEqual(model.findMatches, ["u-1"])
        XCTAssertEqual(model.scrollToItemRequest?.id, "u-1")

        func append(_ item: AgentItem) {
            stream.applyDelta(.init(pane: 900001, supported: true, agentKind: "codex", sessionId: "demo",
                                    items: [item], totalItems: 400))
        }
        append(AgentItem(seq: 4, kind: .toolResult(callId: "read", name: nil, output: "Needle",
                                                  isError: false, truncated: false)))
        try await settle()
        XCTAssertEqual(model.findMatches, ["u-1", "activity-3"])
        append(AgentItem(seq: 5, kind: .assistant(text: "Needle")))
        try await settle()
        XCTAssertEqual(model.findMatches, ["activity-3", "a-5"])
    }

    func testFindPreservesSelectionAndReadingOnPrependAndAppend() async throws {
        snapshot((101...160).map(row))
        model.isFindVisible = true
        model.findQuery = "Answer"
        try await settle()
        model.stepFind(forward: true)
        try await settle()
        XCTAssertEqual(model.activeFindMatchID, "a-104")
        let token = try XCTUnwrap(model.scrollToItemRequest?.token)
        let scroll = try scrollView()
        move(scroll, by: 900)
        try await settle()
        let passage = try XCTUnwrap(visibleAnswers().min { $0.value < $1.value })
        snapshot((81...100).map(row), prepend: true)
        try await settle()
        XCTAssertEqual(model.findMatches.first, "a-82")
        XCTAssertEqual(model.activeFindMatchIndex, 11)
        XCTAssertEqual(model.activeFindMatchID, "a-104")
        XCTAssertEqual(model.scrollToItemRequest?.token, token)
        XCTAssertEqual(try XCTUnwrap(visibleAnswers()[passage.key]), passage.value, accuracy: 16)
        model.stream.applyDelta(.init(pane: 900001, supported: true, agentKind: "codex", sessionId: "demo",
                                      items: [row(161), row(162)], totalItems: 400))
        try await settle()
        XCTAssertEqual(model.findMatches.last, "a-162")
        XCTAssertEqual(model.activeFindMatchID, "a-104")
        XCTAssertEqual(model.scrollToItemRequest?.token, token)
        XCTAssertEqual(try XCTUnwrap(visibleAnswers()[passage.key]), passage.value, accuracy: 16)
        model.stepFind(forward: true)
        XCTAssertEqual(model.scrollToItemRequest?.id, "a-106")
        XCTAssertNotEqual(model.scrollToItemRequest?.token, token)
    }

    func testFindReopensAndSearchesReplacementOfEqualSize() async throws {
        snapshot((1...4).map(row))
        model.isFindVisible = true
        model.findQuery = "Answer"
        try await settle()
        try await press("Activity")
        XCTAssertNotNil(chat.control("Close details"))
        model.findFocusToken += 1
        try await settle()
        XCTAssertNil(chat.control("Close details"))
        model.stepFind(forward: true)
        XCTAssertEqual(model.activeFindMatchIndex, 1)
        snapshot((11...14).map(row), session: "new")
        try await settle()
        XCTAssertEqual(model.findMatches, ["a-12", "a-14"])
        XCTAssertEqual(model.activeFindMatchIndex, 0)
        model.stepFind(forward: true)
        XCTAssertEqual(model.scrollToItemRequest?.id, "a-14")
    }

    func testPermissionSurvivesNarrowingAndWaitsForPriorReply() async throws {
        let saved = store.requestAsync
        defer { store.requestAsync = saved }
        var reply: (@MainActor @Sendable (Any?) -> Void)?
        store.requestAsync = { object, _, _, complete in
            if let ext = (object as? [String: Any])?["Ext"] as? [String: Any],
               ext["method"] as? String == "acp.permission" { reply = complete }
            else { complete(nil) }
        }
        func request(_ id: Int) {
            store.recordAcpState(host: pane.host, payload: [
                "pane": 900001, "agent": "codex", "session_id": "demo", "turn_active": true,
                "pending_permission_id": id, "pending_permission_request": "Read file \(id)",
                "permission_options": [["option_id": "allow", "name": "Allow \(id)", "kind": "allow_once"]]
            ])
        }
        window.setContentSize(NSSize(width: 960, height: 740))
        request(1)
        try await settle()
        try await press("Activity")
        XCTAssertNotNil(chat.control("Close details"))
        window.setContentSize(NSSize(width: 520, height: 740))
        try await settle()
        XCTAssertNil(chat.control("Close details"))
        try await press("Allow 1")
        let complete = try XCTUnwrap(reply)
        request(2)
        try await settle()
        for name in ["Allow 2", "Cancel"] {
            XCTAssertFalse(try XCTUnwrap(chat.control(name)).isAccessibilityEnabled())
        }
        complete(["Text": "{}"])
        try await settle()
        XCTAssertTrue(try XCTUnwrap(chat.control("Allow 2")).isAccessibilityEnabled())
    }

    func testConnectedDraftAndSelectableProseReflowInNarrowSplits() async throws {
        model.composerDraft.draftText = "Test the empty query."
        model.paneState.setAcpState(AcpSessionState(pane: 900001, agent: "codex", sessionId: "demo",
                                                   supportsSteering: true, turnActive: true))
        model.stream.applySnapshot(.init(pane: 900001, supported: true, agentKind: "codex", sessionId: "demo",
                                         items: (1...4).map(row), totalItems: 4), prepend: false)
        for width: CGFloat in [960, 380, 320, 260] {
            window.setContentSize(NSSize(width: width, height: 740))
            try await settle()
            XCTAssertEqual(view.bounds.width, width)
            let editor = try XCTUnwrap(chat.editor)
            XCTAssertTrue(view.bounds.contains(view.convert(editor.bounds, from: editor)))
            XCTAssertFalse(editor.visibleRect.isEmpty)
            for name in ["Queue next", "Other delivery options"] {
                let control = try XCTUnwrap(chat.control(name), name)
                let rect = window.convertFromScreen(control.accessibilityFrame())
                XCTAssertFalse(rect.isEmpty, name)
                XCTAssertTrue(view.bounds.contains(rect), "\(name) \(rect) in \(view.bounds)")
            }
            let prose = descendants(view).compactMap { $0 as? SelectableProseTextView.ProseNSTextView }
            XCTAssertEqual(prose.count, 2)
            let rects = try prose.map { text in
                let rect = view.convert(text.bounds, from: text)
                XCTAssertGreaterThanOrEqual(rect.minX, 0)
                XCTAssertLessThanOrEqual(rect.maxX, width)
                let container = try XCTUnwrap(text.textContainer)
                let layout = try XCTUnwrap(text.layoutManager)
                layout.ensureLayout(for: container)
                XCTAssertEqual(container.containerSize.width, rect.width, accuracy: 1)
                XCTAssertGreaterThanOrEqual(rect.height + 1, layout.usedRect(for: container).height)
                return rect
            }.sorted { $0.minY < $1.minY }
            if rects.count == 2 {
                XCTAssertGreaterThan(rects[1].minY - rects[0].maxY, 40, "Leave room for the user turn")
            }
        }
    }

    func testReadingSurvivesStreamingPrependAndResizeUntilJumpToLatest() async throws {
        model.stream.applySnapshot(.init(pane: 900001, supported: true, agentKind: "codex", sessionId: "demo",
                                         items: (201...400).map(row), hasMore: true, totalItems: 400), prepend: false)
        try await settle()
        let scroll = try scrollView()
        move(scroll, by: -900)
        try await settle()
        let passage = try XCTUnwrap(visibleAnswers().min { $0.value < $1.value })
        model.stream.applyDelta(.init(pane: 900001, supported: true, agentKind: "codex", sessionId: "demo",
                                      items: (401...406).map(row), hasMore: true, totalItems: 406))
        try await settle()
        XCTAssertEqual(try XCTUnwrap(visibleAnswers()[passage.key]), passage.value, accuracy: 16)
        model.stream.applySnapshot(.init(pane: 900001, supported: true, agentKind: "codex", sessionId: "demo",
                                         items: (101...200).map(row), hasMore: true, totalItems: 406), prepend: true)
        try await settle()
        XCTAssertEqual(try XCTUnwrap(visibleAnswers()[passage.key]), passage.value, accuracy: 16)
        window.setContentSize(NSSize(width: 430, height: 700))
        try await settle()
        XCTAssertNotNil(visibleAnswers()[passage.key])
        NotificationCenter.default.post(name: NSScrollView.willStartLiveScrollNotification, object: scroll)
        XCTAssertTrue(try XCTUnwrap(chat.control("Jump to latest")).accessibilityPerformPress())
        try await settle()
        NotificationCenter.default.post(name: NSScrollView.didEndLiveScrollNotification, object: scroll)
        try await settle()
        let end = try XCTUnwrap(scroll.documentView).bounds.maxY
        XCTAssertEqual(scroll.documentVisibleRect.maxY, end, accuracy: 2)
        model.stream.applyDelta(.init(pane: 900001, supported: true, agentKind: "codex", sessionId: "demo",
                                      items: (407...430).map(row), hasMore: true, totalItems: 430))
        try await settle()
        XCTAssertGreaterThan(try XCTUnwrap(scroll.documentView).bounds.maxY, end + 100)
        try await settle()
        XCTAssertEqual(scroll.documentVisibleRect.maxY, try XCTUnwrap(scroll.documentView).bounds.maxY, accuracy: 2)
    }
}
