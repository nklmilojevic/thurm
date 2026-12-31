import AppKit
import XCTest
@testable import Thurm

@MainActor
final class InputPathAndSessionIndexTests: XCTestCase {
    private var manager: SessionManager { SessionManager.shared }
    private var savedPanes: [PaneKey: PaneInfo] = [:]
    private var savedTabCompletion = true
    private var savedSidebarTabs = true

    override func setUp() async throws {
        try await super.setUp()
        _ = NSApplication.shared
        savedPanes = manager.panes
        savedTabCompletion = manager.config.tabCompletion
        savedSidebarTabs = manager.config.sidebarTabs
    }

    override func tearDown() async throws {
        for c in manager.liveControllers {
            c.closingWithoutConfirmation = true
            c.window?.close()
        }
        manager.panes = savedPanes
        manager.config.tabCompletion = savedTabCompletion
        manager.config.sidebarTabs = savedSidebarTabs
        manager.invalidateLiveTabIndex()
        try await super.tearDown()
    }

    func testSessionManagerLiveTabIndexTracksSplitsTabsAndClosures() throws {
        manager.config.sidebarTabs = true
        let p1 = PaneKey.local(101)
        let p2 = PaneKey.local(102)
        let p3 = PaneKey.local(103)

        let c = manager.makeController(root: .leaf(p1), focused: p1, zoomed: nil, title: nil, frame: nil)
        XCTAssertTrue(manager.tab(for: p1) === c.selectedTab)
        XCTAssertTrue(manager.controller(for: p1) === c)
        XCTAssertTrue(manager.view(for: p1) === c.content.views[p1])
        XCTAssertNil(manager.tab(for: p2))

        // Split adds p2 -> panesChanged invalidates liveTabByPane.
        c.content.split(target: p1, newPane: p2, direction: .right)
        XCTAssertTrue(manager.tab(for: p2) === c.selectedTab)
        XCTAssertNotNil(manager.view(for: p2))

        // Removing p2 evicts it while keeping p1 indexed.
        XCTAssertFalse(c.content.remove(pane: p2))
        XCTAssertNil(manager.tab(for: p2))
        XCTAssertTrue(manager.tab(for: p1) === c.selectedTab)

        // Adding and removing a hosted tab updates the index immediately.
        let tab2 = TabItem(content: TabContentView(root: .leaf(p3), focused: p3, zoomed: nil))
        c.insertTab(tab2, at: 1, select: false)
        XCTAssertTrue(manager.tab(for: p3) === tab2)
        XCTAssertTrue(manager.controller(for: p3) === c)

        XCTAssertFalse(c.removeTab(tab2, detach: true))
        XCTAssertNil(manager.tab(for: p3))
        XCTAssertTrue(manager.tab(for: p1) === c.selectedTab)

        // Marking the controller closed clears all remaining pane entries.
        c.closingWithoutConfirmation = true
        c.isClosed = true
        XCTAssertNil(manager.tab(for: p1))
        XCTAssertNil(manager.controller(for: p1))
    }

    func testAsyncTabCompletionEmptyReplyForwardsFallbackAndStaleQueryCancels() throws {
        let p1 = PaneKey.local(201)
        let c = manager.makeController(root: .leaf(p1), focused: p1, zoomed: nil, title: nil, frame: nil)
        let view = try XCTUnwrap(c.content.views[p1])
        view.completionFocusOverrideForTesting = true
        manager.config.tabCompletion = true
        manager.panes[p1] = PaneInfo(json: ["id": p1.id, "at_prompt": true])

        var pendingCallbacks: [(Any?) -> Void] = []
        var sentFallbackTabs: [(PaneKey, UInt8)] = []
        var sentInputs: [(PaneKey, String)] = []
        view.completionRequester = { _, cb in
            pendingCallbacks.append(cb)
        }
        view.fallbackTabSender = { pane, action in
            sentFallbackTabs.append((pane, action))
        }
        view.plainInputSenderForTesting = { pane, text in
            sentInputs.append((pane, text))
        }

        // Synchronous start returns immediately without blocking and queues one async query.
        XCTAssertTrue(view.startCompletion(action: KeyActionCode.press))
        XCTAssertEqual(pendingCallbacks.count, 1)
        XCTAssertTrue(sentFallbackTabs.isEmpty)

        // Empty daemon reply while query is still current forwards literal Tab once.
        pendingCallbacks[0](["Completions": ["word": "foo", "items": []]])
        XCTAssertEqual(sentFallbackTabs.count, 1)
        XCTAssertEqual(sentFallbackTabs[0].0, p1)
        XCTAssertEqual(sentFallbackTabs[0].1, KeyActionCode.press)
        XCTAssertNil(view.pendingFallbackTab)

        // Closing completion while a Tab query is pending flushes fallback Tab once and ignores late reply.
        XCTAssertTrue(view.startCompletion(action: KeyActionCode.repeating))
        XCTAssertEqual(pendingCallbacks.count, 2)
        view.closeCompletion()
        XCTAssertEqual(sentFallbackTabs.count, 2)
        XCTAssertEqual(sentFallbackTabs[1].1, KeyActionCode.repeating)
        pendingCallbacks[1](["Completions": ["word": "bar", "items": []]])
        XCTAssertEqual(sentFallbackTabs.count, 2)

        // Detaching (pane/tab closing) cancels pending fallback Tab without sending it.
        XCTAssertTrue(view.startCompletion(action: KeyActionCode.press))
        XCTAssertEqual(pendingCallbacks.count, 3)
        view.detach()
        pendingCallbacks[2](["Completions": ["word": "baz", "items": []]])
        XCTAssertEqual(sentFallbackTabs.count, 2)

        // Exiting the pane (alive == false) before the daemon replies suppresses fallback Tab.
        view.isDetached = false
        manager.panes[p1] = PaneInfo(json: ["id": p1.id, "at_prompt": true])
        XCTAssertTrue(view.startCompletion(action: KeyActionCode.press))
        XCTAssertEqual(pendingCallbacks.count, 4)
        manager.panes[p1] = PaneInfo(json: ["id": p1.id, "at_prompt": true, "alive": false])
        pendingCallbacks[3](["Completions": ["word": "qux", "items": []]])
        XCTAssertEqual(sentFallbackTabs.count, 2)
        XCTAssertNil(view.pendingFallbackTab)

        // Off-prompt or disabled tabCompletion bypasses async request synchronously.
        view.isDetached = false
        manager.panes[p1] = PaneInfo(json: ["id": p1.id, "at_prompt": false])
        XCTAssertFalse(view.startCompletion(action: KeyActionCode.press))
        XCTAssertEqual(pendingCallbacks.count, 4)
    }

    func testAsyncTabCompletionSupersedeByKeyDownFlushesTabBeforeNextKey() throws {
        let p1 = PaneKey.local(203)
        let c = manager.makeController(root: .leaf(p1), focused: p1, zoomed: nil, title: nil, frame: nil)
        let view = try XCTUnwrap(c.content.views[p1])
        view.completionFocusOverrideForTesting = true
        manager.config.tabCompletion = true
        manager.panes[p1] = PaneInfo(json: ["id": p1.id, "at_prompt": true])

        var pendingCallbacks: [(Any?) -> Void] = []
        var orderedEvents: [String] = []
        view.completionRequester = { _, cb in
            pendingCallbacks.append(cb)
        }
        view.fallbackTabSender = { pane, action in
            orderedEvents.append("tab:\(pane.id):\(action)")
        }
        view.keySenderForTesting = { pane, _, code, _, action, text in
            orderedEvents.append("key:\(pane.id):\(code):\(action):\(text ?? "")")
        }
        view.plainInputSenderForTesting = { pane, text in
            orderedEvents.append("input:\(pane.id):\(text)")
        }

        let tabEvent = try XCTUnwrap(NSEvent.keyEvent(
            with: .keyDown,
            location: .zero,
            modifierFlags: [],
            timestamp: 0,
            windowNumber: c.window?.windowNumber ?? 0,
            context: nil,
            characters: "\t",
            charactersIgnoringModifiers: "\t",
            isARepeat: false,
            keyCode: 48
        ))
        let aEvent = try XCTUnwrap(NSEvent.keyEvent(
            with: .keyDown,
            location: .zero,
            modifierFlags: [],
            timestamp: 0,
            windowNumber: c.window?.windowNumber ?? 0,
            context: nil,
            characters: "a",
            charactersIgnoringModifiers: "a",
            isARepeat: false,
            keyCode: 0
        ))

        // Rapid typing: Tab followed immediately by 'a' before daemon replies.
        view.keyDown(with: tabEvent)
        XCTAssertEqual(pendingCallbacks.count, 1)
        XCTAssertTrue(orderedEvents.isEmpty)

        view.keyDown(with: aEvent)
        // Pending Tab MUST be flushed synchronously BEFORE 'a'.
        XCTAssertEqual(orderedEvents, [
            "tab:\(p1.id):\(KeyActionCode.press)",
            "key:\(p1.id):97:\(KeyActionCode.press):a",
        ])

        // Late completion reply (even with candidates) must not show UI or double-send Tab.
        pendingCallbacks[0](["Completions": ["word": "f", "items": [["text": "foo", "kind": "file"]]]])
        XCTAssertFalse(view.completion.isVisible)
        XCTAssertEqual(orderedEvents.count, 2)

        // Direct insertText outside keyDown also flushes pending Tab before inserting text.
        view.keyDown(with: tabEvent)
        XCTAssertEqual(pendingCallbacks.count, 2)
        view.insertText("z", replacementRange: NSRange(location: NSNotFound, length: 0))
        XCTAssertEqual(Array(orderedEvents.dropFirst(2)), [
            "tab:\(p1.id):\(KeyActionCode.press)",
            "input:\(p1.id):z",
        ])
        pendingCallbacks[1](["Completions": ["word": "", "items": []]])
        XCTAssertEqual(orderedEvents.count, 4)

        // Paste while a Tab query is pending flushes Tab synchronously before pasted text.
        var pasted: [String] = []
        view.pasteText = { text in
            orderedEvents.append("paste:\(text)")
            pasted.append(text)
        }
        view.keyDown(with: tabEvent)
        XCTAssertEqual(pendingCallbacks.count, 3)
        view.closeCompletion() // called at start of paste(_:) / insertPath(_:)
        view.type("hello")
        XCTAssertEqual(Array(orderedEvents.dropFirst(4)), [
            "tab:\(p1.id):\(KeyActionCode.press)",
            "paste:hello",
        ])
        XCTAssertEqual(pasted, ["hello"])
        pendingCallbacks[2](["Completions": ["word": "", "items": []]])
        XCTAssertEqual(orderedEvents.count, 6)
    }

    func testAsyncTabCompletionUnfocusOrMarkedTextStillForwardsFallbackOnceAndMatchSuppressesFallback() throws {
        let p1 = PaneKey.local(204)
        let c = manager.makeController(root: .leaf(p1), focused: p1, zoomed: nil, title: nil, frame: nil)
        let view = try XCTUnwrap(c.content.views[p1])
        view.completionFocusOverrideForTesting = true
        manager.config.tabCompletion = true
        manager.panes[p1] = PaneInfo(json: ["id": p1.id, "at_prompt": true])

        var pendingCallbacks: [(Any?) -> Void] = []
        var sentFallbackTabs: [(PaneKey, UInt8)] = []
        var sentInputs: [(PaneKey, String)] = []
        view.completionRequester = { _, cb in
            pendingCallbacks.append(cb)
        }
        view.fallbackTabSender = { pane, action in
            sentFallbackTabs.append((pane, action))
        }
        view.plainInputSenderForTesting = { pane, text in
            sentInputs.append((pane, text))
        }

        // (1) Losing focus before daemon reply sends fallback Tab once and suppresses completion UI.
        XCTAssertTrue(view.startCompletion(action: KeyActionCode.press))
        view.completionFocusOverrideForTesting = false
        pendingCallbacks[0](["Completions": ["word": "f", "items": [
            ["text": "foo", "kind": "file"],
            ["text": "far", "kind": "file"],
        ]]])
        XCTAssertFalse(view.completion.isVisible)
        XCTAssertEqual(sentFallbackTabs.count, 1)
        XCTAssertTrue(sentInputs.isEmpty)

        // (2) Acquiring markedText before daemon reply sends fallback Tab once and suppresses completion UI.
        view.completionFocusOverrideForTesting = true
        XCTAssertTrue(view.startCompletion(action: KeyActionCode.press))
        view.setMarkedText("あ", selectedRange: NSRange(location: 0, length: 1),
                           replacementRange: NSRange(location: NSNotFound, length: 0))
        pendingCallbacks[1](["Completions": ["word": "f", "items": [["text": "foo", "kind": "file"]]]])
        XCTAssertFalse(view.completion.isVisible)
        XCTAssertEqual(sentFallbackTabs.count, 2)
        XCTAssertTrue(sentInputs.isEmpty)

        // (3) Normal single completion match inserts completion and suppresses fallback Tab.
        view.unmarkText()
        XCTAssertTrue(view.startCompletion(action: KeyActionCode.press))
        pendingCallbacks[2](["Completions": ["word": "fo", "items": [["text": "foobar", "kind": "file"]]]])
        XCTAssertEqual(sentFallbackTabs.count, 2)
        XCTAssertEqual(sentInputs.count, 1)
        XCTAssertEqual(sentInputs[0].1, "obar ")
        // Closing completion afterwards must not emit a late fallback Tab.
        view.closeCompletion()
        XCTAssertEqual(sentFallbackTabs.count, 2)
    }

    func testKeyUpSkipsLegacyModeAndEmptyMarkedTextDoesNotOverlay() throws {
        let reportEventTypes: UInt32 = 1 << 19

        XCTAssertFalse(TerminalView.shouldForwardKeyRelease(modes: 0, hasCommand: false, hasMarkedText: false))
        XCTAssertFalse(TerminalView.shouldForwardKeyRelease(modes: TermMode.altScreen, hasCommand: false, hasMarkedText: false))
        XCTAssertTrue(TerminalView.shouldForwardKeyRelease(modes: reportEventTypes, hasCommand: false, hasMarkedText: false))
        XCTAssertFalse(TerminalView.shouldForwardKeyRelease(modes: reportEventTypes, hasCommand: true, hasMarkedText: false))
        XCTAssertFalse(TerminalView.shouldForwardKeyRelease(modes: reportEventTypes, hasCommand: false, hasMarkedText: true))

        let view = TerminalView(pane: .local(202))
        XCTAssertFalse(view.hasMarkedText())
        view.unmarkText()
        XCTAssertNil(view.markedLabel)
        view.keyTextAccumulator = []
        view.insertText("a", replacementRange: NSRange(location: NSNotFound, length: 0))
        XCTAssertEqual(view.keyTextAccumulator ?? [], ["a"])
        XCTAssertNil(view.markedLabel)
    }

    func testTerminalCompositionReportsTheActiveUTF16SelectionAndCommitsOnce() throws {
        let view = TerminalView(pane: .local(202))
        defer { view.detach() }
        let none = NSRange(location: NSNotFound, length: 0)
        var sent: [String] = []
        view.plainInputSenderForTesting = { _, text in sent.append(text) }
        let preedit = NSAttributedString(string: "🌸よみ", attributes: [.underlineStyle: 1])
        let selection = NSRange(location: 2, length: 1)
        view.setMarkedText(preedit, selectedRange: selection, replacementRange: none)
        XCTAssertTrue(view.hasMarkedText())
        XCTAssertEqual(view.markedLabel?.stringValue, preedit.string)
        XCTAssertEqual(view.markedRange(), NSRange(location: 0, length: 4))
        XCTAssertEqual(view.selectedRange(), selection)
        var actual = none
        let chosen = view.attributedSubstring(forProposedRange: selection, actualRange: &actual)
        XCTAssertEqual(chosen?.string, "よ")
        XCTAssertEqual(chosen?.attribute(.underlineStyle, at: 0, effectiveRange: nil) as? Int, 1)
        XCTAssertEqual(actual, selection)
        let emoji = NSRange(location: 0, length: 2)
        XCTAssertEqual(view.attributedSubstring(forProposedRange: emoji, actualRange: nil)?.string, "🌸")
        XCTAssertTrue(sent.isEmpty)

        let caret = NSRange(location: 2, length: 0)
        view.setMarkedText("読み", selectedRange: caret, replacementRange: view.markedRange())
        XCTAssertEqual(view.selectedRange(), caret)
        XCTAssertEqual(view.attributedSubstring(forProposedRange: view.markedRange(), actualRange: nil)?.string, "読み")
        XCTAssertNil(view.attributedSubstring(forProposedRange: selection, actualRange: nil))
        view.insertText(NSAttributedString(string: "読み"), replacementRange: view.markedRange())
        XCTAssertEqual(sent, ["読み"])
        XCTAssertFalse(view.hasMarkedText())
        XCTAssertEqual(view.selectedRange(), none)
        XCTAssertNil(view.markedLabel)
        XCTAssertNil(view.attributedSubstring(forProposedRange: emoji, actualRange: nil))
    }

    func testTerminalCompositionRejectsInvalidRangesAndClearsOnCancellation() {
        let view = TerminalView(pane: .local(203))
        defer { view.detach() }
        view.plainInputSenderForTesting = { _, _ in XCTFail("cancelling composition must not send text") }
        let none = NSRange(location: NSNotFound, length: 0)
        let valid = NSRange(location: 0, length: 1)
        for range in [none, NSRange(location: -1, length: 1), NSRange(location: 0, length: -1),
                      NSRange(location: 2, length: 0), NSRange(location: 1, length: Int.max)] {
            view.setMarkedText("あ", selectedRange: valid, replacementRange: none)
            view.setMarkedText("い", selectedRange: range, replacementRange: view.markedRange())
            XCTAssertEqual(view.selectedRange(), none)
            XCTAssertNil(view.attributedSubstring(forProposedRange: range, actualRange: nil))
            XCTAssertEqual(view.attributedSubstring(forProposedRange: valid, actualRange: nil)?.string, "い")
        }

        view.setMarkedText("か", selectedRange: valid, replacementRange: none)
        view.unmarkText()
        XCTAssertEqual(view.selectedRange(), none)
        XCTAssertEqual(view.markedRange(), none)
        XCTAssertNil(view.attributedSubstring(forProposedRange: valid, actualRange: nil))

        view.setMarkedText("き", selectedRange: valid, replacementRange: none)
        view.setMarkedText("", selectedRange: NSRange(location: 0, length: 0), replacementRange: view.markedRange())
        XCTAssertEqual(view.selectedRange(), none)
        XCTAssertFalse(view.hasMarkedText())
        XCTAssertNil(view.markedLabel)
    }
}
