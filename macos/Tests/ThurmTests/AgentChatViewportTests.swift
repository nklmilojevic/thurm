import AppKit
import SwiftUI
import XCTest
@testable import Thurm

@MainActor
final class AgentChatViewportTests: XCTestCase {
    func testReadingSurvivesStreamingPrependAndResizeUntilJumpToLatest() async throws {
        try await replay(checkReflow: false)
    }

    func testConnectedDraftAndSelectableProseReflowInNarrowSplits() async throws {
        try await replay(checkReflow: true)
    }

    private func replay(checkReflow: Bool) async throws {
        _ = NSApplication.shared
        let store = AgentStreamStore.shared
        let pane = PaneKey("viewport-test", 900001)
        let info = try XCTUnwrap(PaneInfo(json: [
            "id": 900001, "title": "Test", "alive": true,
            "agent": ["kind": "codex", "name": "Codex", "status": "Working", "session_id": "demo"]
        ], host: pane.host))
        store.notePaneInfoUpdated(info)
        defer { store.clearPane(pane) }
        let previous = store.isConnected
        store.isConnected = { _ in true }
        defer { store.isConnected = previous }
        let permissions = PendingPermissionStore(isConnected: { _ in true }, supportsAgentInterrupt: { _ in true })
        let model = AgentChatPaneViewModel(pane: pane, store: store, permissionStore: permissions)
        let root = AgentChatPaneView(
            pane: pane, store: store, viewModel: model, onSwitchToTerminal: {}, onFocusPane: {},
            onRegisterComposerTextView: { _ in }, onQuickLookMedia: { _ in }, onQuickLookPath: { _ in },
            onOpenFileDiff: { _ in }
        )
        let view = NSHostingView(rootView: root)
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 720, height: 700),
                              styleMask: [.borderless], backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        view.sizingOptions = []
        window.contentView = view
        window.setFrameOrigin(NSPoint(x: -8000, y: -8000))
        window.orderBack(nil)
        defer { window.close() }

        func descendants(_ node: NSView) -> [NSView] {
            [node] + node.subviews.flatMap(descendants)
        }
        func visibleAnswers() -> [String: CGFloat] {
            var positions: [String: CGFloat] = [:]
            for case let text as NSTextView in descendants(view) where text.string.hasPrefix("Answer") {
                let rect = view.convert(text.bounds, from: text)
                if rect.minY >= 40, rect.minY < 500 { positions[text.string] = rect.minY }
            }
            return positions
        }
        func settle() async throws {
            view.layoutSubtreeIfNeeded()
            try await Task.sleep(for: .milliseconds(400))
            view.layoutSubtreeIfNeeded()
        }
        func row(_ seq: Int) -> AgentItem {
            let kind: AgentItemKind = seq.isMultiple(of: 2)
                ? .assistant(text: "Answer \(seq). A long paragraph wraps as the pane resizes while more history loads.")
                : .user(text: "Question \(seq)")
            return AgentItem(seq: UInt64(seq), kind: kind)
        }
        if checkReflow {
            model.composerDraft.draftText = "Test the empty query."
            model.paneState.setAcpState(AcpSessionState(pane: 900001, agent: "codex", sessionId: "demo",
                                                       supportsSteering: true, turnActive: true))
            model.stream.applySnapshot(.init(pane: 900001, supported: true, agentKind: "codex", sessionId: "demo",
                                             items: (1...4).map(row), totalItems: 4), prepend: false)
            for width: CGFloat in [960, 380, 320, 260] {
                window.setContentSize(NSSize(width: width, height: 740))
                try await settle()
                XCTAssertEqual(view.bounds.width, width)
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
            return
        }
        model.stream.applySnapshot(.init(pane: 900001, supported: true, agentKind: "codex", sessionId: "demo",
                                         items: (201...400).map(row), hasMore: true, totalItems: 400), prepend: false)
        try await settle()
        let scroll = try XCTUnwrap(descendants(view).compactMap { $0 as? NSScrollView }.first { $0.bounds.height > 300 })
        let clip = scroll.contentView
        NotificationCenter.default.post(name: NSScrollView.willStartLiveScrollNotification, object: scroll)
        clip.scroll(to: NSPoint(x: 0, y: clip.bounds.minY - 900))
        scroll.reflectScrolledClipView(clip)
        NotificationCenter.default.post(name: NSScrollView.didEndLiveScrollNotification, object: scroll)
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
        model.scrollToBottomToken += 1
        try await settle()
        XCTAssertEqual(scroll.documentVisibleRect.maxY, try XCTUnwrap(scroll.documentView).bounds.maxY, accuracy: 2)
    }
}
