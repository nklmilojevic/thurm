import AppKit
import XCTest
@testable import Thurm

@MainActor
final class CopyModeFrontendTests: XCTestCase {
    private func makeKeyEvent(
        characters: String,
        ignoringModifiers: String? = nil,
        modifiers: NSEvent.ModifierFlags = [],
        keyCode: UInt16,
        isRepeat: Bool = false
    ) throws -> NSEvent {
        try XCTUnwrap(NSEvent.keyEvent(
            with: .keyDown,
            location: .zero,
            modifierFlags: modifiers,
            timestamp: 0,
            windowNumber: 0,
            context: nil,
            characters: characters,
            charactersIgnoringModifiers: ignoringModifiers ?? characters,
            isARepeat: isRepeat,
            keyCode: keyCode
        ))
    }

    func testCopyModeStateAndOutcomeDecoding() throws {
        let stateJSON = """
        {
          "active": true,
          "selection_kind": "block",
          "pending": "search_forward",
          "count": 12,
          "search_query": "needle",
          "search_forward": true,
          "match_count": 7,
          "focused_match_index": 1,
          "cursor_row": 42,
          "cursor_col": 9,
          "total_rows": 120,
          "viewport_top_row": 30,
          "viewport_rows": 24,
          "cols": 80
        }
        """
        let state = try XCTUnwrap(CopyModeState(jsonString: stateJSON))
        XCTAssertTrue(state.active)
        XCTAssertEqual(state.selectionKind, .block)
        XCTAssertEqual(state.pending, .searchForward)
        XCTAssertEqual(state.count, 12)
        XCTAssertEqual(state.searchQuery, "needle")
        XCTAssertTrue(state.searchForward)
        XCTAssertEqual(state.matchCount, 7)
        XCTAssertEqual(state.focusedMatchIndex, 1)
        XCTAssertEqual(state.cursorRow, 42)
        XCTAssertEqual(state.cursorCol, 9)
        XCTAssertEqual(state.totalRows, 120)

        XCTAssertNil(CopyModeState(jsonString: #"{"active":false}"#))

        let yankResult = try XCTUnwrap(CopyModeKeyResult(jsonString: #"{"outcome":"yank","yanked":"hello world"}"#))
        XCTAssertEqual(yankResult.outcome, .yank)
        XCTAssertEqual(yankResult.yanked, "hello world")
        XCTAssertNil(yankResult.snapshot)

        let handledResult = try XCTUnwrap(CopyModeKeyResult(jsonString: #"{"outcome":"handled","snapshot":{"active":true,"selection_kind":"line","pending":"g","count":3,"search_query":"","search_forward":true,"match_count":0,"focused_match_index":null,"cursor_row":1,"cursor_col":0,"total_rows":10}}"#))
        XCTAssertEqual(handledResult.outcome, .handled)
        XCTAssertEqual(handledResult.snapshot?.selectionKind, .line)
        XCTAssertEqual(handledResult.snapshot?.pending, .g)
        XCTAssertEqual(handledResult.snapshot?.count, 3)
    }

    func testKeyEventTranslationMatchesCopyKeyContract() throws {
        // Plain char 'j'
        let jEv = try makeKeyEvent(characters: "j", keyCode: 0x26)
        let jJSON = try XCTUnwrap(CopyModeKeyTranslator.keyEventJSON(from: jEv, optionAsAlt: .none))
        let jObj = try XCTUnwrap(JSON.decode(jJSON) as? [String: Any])
        XCTAssertEqual((jObj["key"] as? [String: Any])?["Char"] as? String, "j")
        XCTAssertEqual(jObj["mods"] as? Int, 0)
        XCTAssertEqual(jObj["action"] as? String, "Press")
        XCTAssertEqual(jObj["text"] as? String, "j")

        // Shifted '?'
        let qEv = try makeKeyEvent(characters: "?", ignoringModifiers: "/", modifiers: [.shift], keyCode: 0x2C)
        let qJSON = try XCTUnwrap(CopyModeKeyTranslator.keyEventJSON(from: qEv, optionAsAlt: .none))
        let qObj = try XCTUnwrap(JSON.decode(qJSON) as? [String: Any])
        XCTAssertEqual((qObj["key"] as? [String: Any])?["Char"] as? String, "/")
        XCTAssertEqual(qObj["mods"] as? Int, Int(KeyMods.shift))
        XCTAssertEqual(qObj["text"] as? String, "?")

        // Ctrl+u (repeat)
        let cuEv = try makeKeyEvent(characters: "\u{15}", ignoringModifiers: "u", modifiers: [.control], keyCode: 0x20, isRepeat: true)
        let cuJSON = try XCTUnwrap(CopyModeKeyTranslator.keyEventJSON(from: cuEv, optionAsAlt: .none))
        let cuObj = try XCTUnwrap(JSON.decode(cuJSON) as? [String: Any])
        XCTAssertEqual((cuObj["key"] as? [String: Any])?["Char"] as? String, "u")
        XCTAssertEqual(cuObj["mods"] as? Int, Int(KeyMods.ctrl))
        XCTAssertEqual(cuObj["action"] as? String, "Repeat")
        XCTAssertEqual(cuObj["text"] as? String, "")

        // Escape & PageUp
        let escEv = try makeKeyEvent(characters: "\u{1b}", keyCode: 0x35)
        let escObj = try XCTUnwrap(JSON.decode(try XCTUnwrap(CopyModeKeyTranslator.keyEventJSON(from: escEv, optionAsAlt: .none))) as? [String: Any])
        XCTAssertEqual((escObj["key"] as? [String: Any])?["Named"] as? String, "Escape")

        let pgUpEv = try makeKeyEvent(characters: "", keyCode: 0x74)
        let pgUpObj = try XCTUnwrap(JSON.decode(try XCTUnwrap(CopyModeKeyTranslator.keyEventJSON(from: pgUpEv, optionAsAlt: .none))) as? [String: Any])
        XCTAssertEqual((pgUpObj["key"] as? [String: Any])?["Named"] as? String, "PageUp")

        // Option acts as Alt sets ALT modifier (so CopyKey::from_key_event ignores it).
        let altEv = try makeKeyEvent(characters: "f", ignoringModifiers: "f", modifiers: [.option], keyCode: 0x03)
        let altObj = try XCTUnwrap(JSON.decode(try XCTUnwrap(CopyModeKeyTranslator.keyEventJSON(from: altEv, optionAsAlt: .both))) as? [String: Any])
        XCTAssertEqual(altObj["mods"] as? Int, Int(KeyMods.alt))

        // Option dead-key (option_as_alt = .none with empty characters) is dropped cleanly.
        let optDeadEv = try makeKeyEvent(characters: "", ignoringModifiers: "e", modifiers: [.option], keyCode: 0x0E)
        XCTAssertNil(CopyModeKeyTranslator.keyEventJSON(from: optDeadEv, optionAsAlt: .none))

        // Normal-mode dead key ('^' on Shift+6) resolves via deadKeyDisplayProvider, never leaking '6'.
        let prevProvider = CopyModeKeyTranslator.deadKeyDisplayProvider
        defer { CopyModeKeyTranslator.deadKeyDisplayProvider = prevProvider }
        CopyModeKeyTranslator.deadKeyDisplayProvider = { keyCode, flags in
            (keyCode == 0x16 && flags.contains(.shift)) ? "^" : nil
        }
        let deadCaretEv = try makeKeyEvent(characters: "", ignoringModifiers: "6", modifiers: [.shift], keyCode: 0x16)
        let deadCaretJSON = try XCTUnwrap(CopyModeKeyTranslator.keyEventJSON(from: deadCaretEv, optionAsAlt: .none))
        let deadCaretObj = try XCTUnwrap(JSON.decode(deadCaretJSON) as? [String: Any])
        XCTAssertEqual((deadCaretObj["key"] as? [String: Any])?["Char"] as? String, "^")
        XCTAssertEqual(deadCaretObj["text"] as? String, "^")

        // Non-printable shifted scalar (C1 / AppKit function-key PUA) is excluded from shifted field.
        XCTAssertFalse(CopyModeKeyTranslator.isPrintableScalar(0x85))
        XCTAssertFalse(CopyModeKeyTranslator.isPrintableScalar(0xF700))
        XCTAssertTrue(CopyModeKeyTranslator.isPrintableScalar(0x41))
    }

    func testHeaderBadgeAndSearchStatusPillFormatting() {
        var state = CopyModeState()
        XCTAssertEqual(CopyModeStatusPresentation.headerBadgeText(for: state), "COPY")
        XCTAssertNil(CopyModeStatusPresentation.bottomPillText(for: state, includeModeBadge: false))
        XCTAssertEqual(CopyModeStatusPresentation.bottomPillText(for: state, includeModeBadge: true), "COPY")

        state.selectionKind = .char
        XCTAssertEqual(CopyModeStatusPresentation.headerBadgeText(for: state), "COPY · VISUAL")

        state.selectionKind = .line
        XCTAssertEqual(CopyModeStatusPresentation.headerBadgeText(for: state), "COPY · LINE")

        state.selectionKind = .block
        XCTAssertEqual(CopyModeStatusPresentation.headerBadgeText(for: state), "COPY · BLOCK")

        state.selectionKind = nil
        state.count = 3
        state.pending = .g
        XCTAssertEqual(CopyModeStatusPresentation.bottomPillText(for: state, includeModeBadge: false), "3g")

        state.count = nil
        state.pending = .searchForward
        state.searchForward = true
        state.searchQuery = "query"
        state.matchCount = 7
        state.focusedMatchIndex = 1
        XCTAssertEqual(CopyModeStatusPresentation.bottomPillText(for: state, includeModeBadge: false), "/query (2/7)")

        state.pending = .searchBackward
        state.searchForward = false
        state.searchQuery = "err"
        state.matchCount = 0
        state.focusedMatchIndex = nil
        XCTAssertEqual(CopyModeStatusPresentation.bottomPillText(for: state, includeModeBadge: false), "?err (0/0)")
    }

    func testPaneHeaderShowsAndClearsCopyBadge() {
        let pane = PaneKey.local(7)
        let header = PaneHeader(pane: pane)
        XCTAssertNil(header.copyBadgeTextForTesting)

        var state = CopyModeState()
        header.update(focused: true, copyMode: state)
        XCTAssertEqual(header.copyBadgeTextForTesting, "COPY")

        state.selectionKind = .block
        header.update(focused: true, copyMode: state)
        XCTAssertEqual(header.copyBadgeTextForTesting, "COPY · BLOCK")

        header.update(focused: true, copyMode: nil)
        XCTAssertNil(header.copyBadgeTextForTesting)
    }

    func testTerminalViewCopyModeDispatchYankPulseAndCmdPassthrough() throws {
        let pane = PaneKey.local(42)
        let view = TerminalView(pane: pane)
        view.frame = NSRect(x: 0, y: 0, width: 320, height: 180)
        view.accessibilitySnapshot.show(lines: ["hello world"], cols: 20)
        defer { view.detach() }

        var ptyKeys: [UInt32] = []
        var ptyInputs: [String] = []
        var copyModeKeys: [String] = []
        var copiedTexts: [String] = []
        var pulseHooks = 0
        var activeCoreState: CopyModeState?

        view.keySenderForTesting = { _, _, code, _, _, _ in ptyKeys.append(code) }
        view.plainInputSenderForTesting = { _, text in ptyInputs.append(text) }
        view.copyModeClipboardWriter = { copiedTexts.append($0) }
        view.copyModePulseTriggeredForTesting = { pulseHooks += 1 }
        view.copyModeEnterForTesting = { _ in
            let s = CopyModeState(cursorRow: 0, cursorCol: 0, totalRows: 1)
            activeCoreState = s
            return s
        }
        view.copyModeExitForTesting = { _ in
            let was = activeCoreState != nil
            activeCoreState = nil
            return was
        }
        view.copyModeStateForTesting = { _ in activeCoreState }
        view.copyModeKeyForTesting = { _, json in
            copyModeKeys.append(json)
            let obj = JSON.decode(json) as? [String: Any]
            let key = obj?["key"] as? [String: Any]
            if key?["Char"] as? String == "/" {
                let next = CopyModeState(pending: .searchForward, searchQuery: "", searchForward: true)
                activeCoreState = next
                return CopyModeKeyResult(outcome: .handled, snapshot: next)
            }
            if key?["Char"] as? String == "y" {
                activeCoreState = nil
                return CopyModeKeyResult(outcome: .yank, yanked: "hello")
            }
            return CopyModeKeyResult(outcome: .ignored, snapshot: activeCoreState)
        }

        // Enter Copy Mode.
        view.enterCopyMode(nil)
        XCTAssertTrue(view.isInCopyMode)

        // Typing '/' enters incremental search & shows bottom status pill.
        let slashEv = try makeKeyEvent(characters: "/", keyCode: 0x2C)
        view.keyDown(with: slashEv)
        XCTAssertEqual(copyModeKeys.count, 1)
        XCTAssertTrue(ptyKeys.isEmpty, "Copy Mode key must not leak to PTY")
        XCTAssertTrue(ptyInputs.isEmpty)
        XCTAssertNotNil(view.copyModePill)
        XCTAssertFalse(view.copyModePill?.isHidden ?? true)

        // Unbound Cmd+X and Cmd+Backspace must NOT dispatch Copy Mode keys AND must NOT leak to PTY.
        let cmdEv = try makeKeyEvent(characters: "x", ignoringModifiers: "x", modifiers: [.command], keyCode: 0x07)
        view.keyDown(with: cmdEv)
        let cmdBackspaceEv = try makeKeyEvent(characters: "\u{08}", ignoringModifiers: "\u{08}", modifiers: [.command], keyCode: 0x33)
        view.keyDown(with: cmdBackspaceEv)
        XCTAssertEqual(copyModeKeys.count, 1, "Cmd+ shortcuts must bypass Copy Mode key dispatch")
        XCTAssertTrue(ptyKeys.isEmpty, "Cmd+ keys must not leak to PTY while in Copy Mode")
        XCTAssertTrue(ptyInputs.isEmpty, "Cmd+Backspace line-edit sequence must not leak to PTY while in Copy Mode")

        // Dictation / Character Viewer insertText outside keyDown feeds search when pending, never PTY.
        view.insertText("ab", replacementRange: NSRange(location: NSNotFound, length: 0))
        XCTAssertEqual(copyModeKeys.count, 3)
        XCTAssertTrue(ptyInputs.isEmpty, "insertText in Copy Mode must never leak to PTY")

        // copy(_:) during pending search must NOT synthesize 'y' or fall through to selectedText.
        view.copy(nil)
        XCTAssertEqual(copyModeKeys.count, 3)
        XCTAssertTrue(copiedTexts.isEmpty)

        // Mouse down/drag/up and scrollWheel in Copy Mode never arm mouse tracking or leak to PTY.
        let mouseDownEv = try XCTUnwrap(NSEvent.mouseEvent(
            with: .leftMouseDown,
            location: NSPoint(x: 10, y: 10),
            modifierFlags: [],
            timestamp: 0,
            windowNumber: 0,
            context: nil,
            eventNumber: 0,
            clickCount: 1,
            pressure: 1
        ))
        view.mouseDown(with: mouseDownEv)
        XCTAssertNil(view.pressedButton)

        // Reset pending to .none with selection, verify copy pulse survives renderNow()!
        let info = view.accessibilitySnapshot.info
        var cells = view.accessibilitySnapshot.cells
        cells[0].flags |= CellFlag.selected
        view.accessibilitySnapshot.applyTestFrame(info: info, cells: cells)
        view.reduceMotionOverrideForTesting = false
        let layer = CALayer()
        view.layer = layer
        view.metricsChanged()

        let visualState = CopyModeState(selectionKind: .char, cursorRow: 0, cursorCol: 0, totalRows: 1)
        view.applyCopyModeKeyResult(CopyModeKeyResult(outcome: .handled, snapshot: visualState))

        // Yank ('y'): writes injected clipboard, captures transient spans, survives renderNow().
        let yEv = try makeKeyEvent(characters: "y", keyCode: 0x10)
        view.keyDown(with: yEv)
        XCTAssertEqual(copiedTexts, ["hello"])
        XCTAssertEqual(pulseHooks, 1)
        XCTAssertFalse(view.transientCopyPulseSpans.isEmpty)
        // Clear CellFlag.selected in snapshot (simulating post-exit Rust grid) and run renderNow().
        cells[0].flags &= ~CellFlag.selected
        view.accessibilitySnapshot.applyTestFrame(info: info, cells: cells)
        view.renderNow()
        XCTAssertTrue(view.isCopyPulseActiveForTesting, "Copy pulse must remain active across renderNow() after Copy Mode yank")
        XCTAssertFalse(view.isInCopyMode)
        XCTAssertNil(view.copyModePill)

        // Re-enter, set visual selection, and invoke Edit > Copy (`copy(nil)`): yanks & exits.
        view.enterCopyMode(nil)
        let visualNext = CopyModeState(selectionKind: .char, cursorRow: 0, cursorCol: 2, totalRows: 1)
        view.applyCopyModeKeyResult(CopyModeKeyResult(outcome: .handled, snapshot: visualNext))
        XCTAssertEqual(view.copyModeState?.selectionKind, .char)
        view.copy(nil)
        XCTAssertEqual(copiedTexts, ["hello", "hello"])
        XCTAssertEqual(pulseHooks, 2)
        XCTAssertFalse(view.isInCopyMode)

        // Empty yank must NOT clobber clipboard or trigger copy pulse.
        view.enterCopyMode(nil)
        view.applyCopyModeKeyResult(CopyModeKeyResult(outcome: .yank, yanked: ""))
        XCTAssertEqual(copiedTexts, ["hello", "hello"])
        XCTAssertEqual(pulseHooks, 2)
        XCTAssertFalse(view.isInCopyMode)

        // .ignored / .handled with snapshot == nil recovers UI immediately instead of trapping user.
        view.enterCopyMode(nil)
        XCTAssertTrue(view.isInCopyMode)
        view.applyCopyModeKeyResult(CopyModeKeyResult(outcome: .ignored, snapshot: nil))
        XCTAssertFalse(view.isInCopyMode)

        view.enterCopyMode(nil)
        XCTAssertTrue(view.isInCopyMode)
        view.applyCopyModeKeyResult(CopyModeKeyResult(outcome: .handled, snapshot: nil))
        XCTAssertFalse(view.isInCopyMode)

        // Going offline exits both UI and core Copy Mode cleanly.
        view.enterCopyMode(nil)
        XCTAssertTrue(view.isInCopyMode)
        XCTAssertNotNil(activeCoreState)
        view.setOffline("Reconnecting")
        XCTAssertFalse(view.isInCopyMode)
        XCTAssertNil(activeCoreState)
        view.setOffline(nil)

        // Re-enter and simulate external core exit (e.g. alt-screen transition).
        view.enterCopyMode(nil)
        XCTAssertTrue(view.isInCopyMode)
        activeCoreState = nil
        view.syncCopyModeStateFromCore()
        XCTAssertFalse(view.isInCopyMode)

        // Normal-mode insertText outside keyDown is dropped and never leaks to PTY.
        view.enterCopyMode(nil)
        view.insertText("dictated", replacementRange: NSRange(location: NSNotFound, length: 0))
        XCTAssertTrue(ptyInputs.isEmpty)

        // Cmd+F / Cmd+G are no-ops while search or find is pending, and active once pending == .none.
        let beforeSearchCount = copyModeKeys.count
        view.applyCopyModeKeyResult(CopyModeKeyResult(
            outcome: .handled,
            snapshot: CopyModeState(pending: .searchForward, searchQuery: "ab", searchForward: true)
        ))
        view.beginCopyModeSearch(forward: true)
        view.stepCopyModeSearch(forward: true)
        XCTAssertEqual(copyModeKeys.count, beforeSearchCount, "Cmd+F/Cmd+G must not fire while pending != .none")
        // Transitioning out of text-input pending clears any active marked text.
        view.setMarkedText("kan", selectedRange: NSRange(location: 3, length: 0), replacementRange: NSRange(location: NSNotFound, length: 0))
        XCTAssertTrue(view.hasMarkedText())
        view.applyCopyModeKeyResult(CopyModeKeyResult(outcome: .handled, snapshot: CopyModeState(pending: .none)))
        XCTAssertFalse(view.hasMarkedText(), "Leaving search pending must clear stale IME marked text")

        view.beginCopyModeSearch(forward: true)
        view.applyCopyModeKeyResult(CopyModeKeyResult(outcome: .handled, snapshot: CopyModeState(pending: .none)))
        view.stepCopyModeSearch(forward: true)
        XCTAssertEqual(copyModeKeys.count, beforeSearchCount + 2)

        // Multi-char commit during `f`/`F`/`t`/`T` stops after the first char clears pending.
        var findPending = true
        view.copyModeKeyForTesting = { _, json in
            copyModeKeys.append(json)
            if findPending {
                findPending = false
                return CopyModeKeyResult(outcome: .handled, snapshot: CopyModeState(pending: .none))
            }
            return CopyModeKeyResult(outcome: .exit)
        }
        view.applyCopyModeKeyResult(CopyModeKeyResult(outcome: .handled, snapshot: CopyModeState(pending: .f)))
        let beforeMultiChar = copyModeKeys.count
        view.dispatchCopyModeTextInput("xy")
        XCTAssertEqual(copyModeKeys.count, beforeMultiChar + 1, "Trailing chars after char-find completion must not run as Vim commands")
        XCTAssertTrue(view.isInCopyMode)

        // Named keys (e.g. Backspace) while IME marked text is active in search route to interpretKeyEvents instead of deleting from search query directly.
        view.applyCopyModeKeyResult(CopyModeKeyResult(outcome: .handled, snapshot: CopyModeState(pending: .searchForward, searchQuery: "ab", searchForward: true)))
        view.setMarkedText("k", selectedRange: NSRange(location: 1, length: 0), replacementRange: NSRange(location: NSNotFound, length: 0))
        let backspaceEv = try makeKeyEvent(characters: "\u{7f}", ignoringModifiers: "\u{7f}", keyCode: 0x33)
        let beforeMarkedBackspace = copyModeKeys.count
        view.keyDown(with: backspaceEv)
        XCTAssertEqual(copyModeKeys.count, beforeMarkedBackspace, "Backspace while IME marked text is active must go to IME, not directly to Copy Mode")
        XCTAssertTrue(ptyKeys.isEmpty)
        XCTAssertTrue(ptyInputs.isEmpty)
        view.clearCopyModeUI()
        XCTAssertFalse(view.hasMarkedText())

        // Non-Copy-Mode copy(_:) clears any stale transient Copy Mode pulse spans.
        view.transientCopyPulseSpans = [CopyPulseSpan(row: 0, startCol: 0, endCol: 2)]
        view.copy(nil)
        XCTAssertTrue(view.transientCopyPulseSpans.isEmpty)

        // Detaching while in Copy Mode exits both UI and core Copy Mode.
        view.enterCopyMode(nil)
        XCTAssertTrue(view.isInCopyMode)
        XCTAssertNotNil(activeCoreState)
        view.detach()
        XCTAssertFalse(view.isInCopyMode)
        XCTAssertNil(activeCoreState)
    }

    func testCopyModeOverlayAdaptsToZoomAndFloatingHeaders() throws {
        let cfg = SessionManager.shared.config
        let prevPaneHeaders = cfg.paneHeaders
        cfg.paneHeaders = .always
        defer { cfg.paneHeaders = prevPaneHeaders }

        let p1 = PaneKey.local(1)
        let p2 = PaneKey.local(2)
        let p3 = PaneKey.local(3)
        let root = SplitNode.split(axis: .horizontal, ratio: 0.5, first: .leaf(p1), second: .leaf(p2))
        let content = TabContentView(root: root, focused: p1, zoomed: nil,
                                     floating: [FloatingPane(pane: p3, frame: [0.2, 0.2, 0.4, 0.4])])
        content.frame = NSRect(x: 0, y: 0, width: 800, height: 600)
        content.layoutPanes()
        defer { content.detachAll() }

        let v1 = try XCTUnwrap(content.views[p1])
        let v3 = try XCTUnwrap(content.views[p3])
        v1.copyModeEnterForTesting = { _ in CopyModeState() }
        v3.copyModeEnterForTesting = { _ in CopyModeState() }

        // Multi-pane with headers: plain COPY mode lives in PaneHeader, no duplicate bottom pill.
        v1.enterCopyMode(nil)
        XCTAssertTrue(content.showsHeaders)
        XCTAssertNil(v1.copyModePill)

        // Zooming hides tiled headers (`showsHeaders == false`): bottom pill appears with "COPY"!
        content.zoomedPane = p1
        content.layoutPanes()
        XCTAssertFalse(content.showsHeaders)
        XCTAssertNotNil(v1.copyModePill)

        // Floating pane ALWAYS has a header even when zoomed/headerless: no duplicate bottom pill!
        v3.enterCopyMode(nil)
        XCTAssertNil(v3.copyModePill)
    }

    func testMainMenuAndValidationExposeEnterCopyMode() throws {
        _ = NSApplication.shared
        let main = MainMenu.build()
        let item = try XCTUnwrap(MainMenu.item(forAction: "enter_copy_mode", in: main))
        let pasteItem = try XCTUnwrap(MainMenu.item(forAction: "paste", in: main))
        let selectAllItem = try XCTUnwrap(MainMenu.item(forAction: "select_all", in: main))
        let copyItem = try XCTUnwrap(MainMenu.item(forAction: "copy", in: main))
        XCTAssertEqual(item.title, "Enter Copy Mode")
        XCTAssertEqual(item.keyEquivalent, "c")
        XCTAssertEqual(item.keyEquivalentModifierMask, [.command, .shift])

        let view = TerminalView(pane: .local(1))
        defer { view.detach() }
        XCTAssertTrue(view.validateMenuItem(item))
        XCTAssertTrue(view.validateMenuItem(pasteItem))
        XCTAssertTrue(view.validateMenuItem(selectAllItem))
        XCTAssertEqual(item.title, "Enter Copy Mode")

        view.copyModeEnterForTesting = { _ in CopyModeState() }
        view.enterCopyMode(nil)
        XCTAssertTrue(view.validateMenuItem(item))
        XCTAssertFalse(view.validateMenuItem(pasteItem))
        XCTAssertFalse(view.validateMenuItem(selectAllItem))
        XCTAssertFalse(view.validateMenuItem(copyItem), "Copy disabled without visual selection in Copy Mode")
        XCTAssertEqual(item.title, "Exit Copy Mode")
    }

    func testWindowControllerEnterCopyModeWorksWhenFocusIsOutsideTerminalView() throws {
        _ = NSApplication.shared
        let manager = SessionManager.shared
        let savedConfig = manager.config
        manager.config = AppConfig()
        defer { manager.config = savedConfig }

        let pane = PaneKey(localHost, 991)
        let controller = manager.makeController(root: .leaf(pane), focused: pane, zoomed: nil, title: nil, frame: nil)
        defer {
            controller.closingWithoutConfirmation = true
            controller.window?.close()
        }
        let window = try XCTUnwrap(controller.window)
        let tv = try XCTUnwrap(controller.content.focusedView)
        tv.copyModeEnterForTesting = { _ in CopyModeState() }
        tv.copyModeExitForTesting = { _ in true }

        // Move firstResponder off TerminalView (e.g. onto the window or sidebar).
        window.makeFirstResponder(window)
        XCTAssertFalse(window.firstResponder === tv)

        let main = MainMenu.build()
        defer {
            for top in main.items { top.submenu?.removeAllItems() }
            main.removeAllItems()
        }
        let item = try XCTUnwrap(MainMenu.item(forAction: "enter_copy_mode", in: main))
        XCTAssertTrue(controller.validateMenuItem(item))
        XCTAssertEqual(item.title, "Enter Copy Mode")

        controller.enterCopyMode(item)
        XCTAssertTrue(tv.isInCopyMode)
        XCTAssertTrue(window.firstResponder === tv, "Entering Copy Mode should focus the active terminal pane")
        XCTAssertTrue(controller.validateMenuItem(item))
        XCTAssertEqual(item.title, "Exit Copy Mode")

        controller.enterCopyMode(item)
        XCTAssertFalse(tv.isInCopyMode)
        XCTAssertTrue(controller.validateMenuItem(item))
        XCTAssertEqual(item.title, "Enter Copy Mode")
    }

    func testCmdShiftCFallbackTogglesCopyModeWhenMenuMissesKeyEquivalent() throws {
        let app = NSApplication.shared
        let savedMenu = app.mainMenu
        let main = MainMenu.build()
        defer {
            app.mainMenu = savedMenu
            for top in main.items { top.submenu?.removeAllItems() }
            main.removeAllItems()
        }

        let item = try XCTUnwrap(MainMenu.item(forAction: "enter_copy_mode", in: main))
        let view = TerminalView(pane: .local(992))
        defer { view.detach() }
        view.copyModeEnterForTesting = { _ in CopyModeState() }
        view.copyModeExitForTesting = { _ in true }
        item.target = view
        app.mainMenu = main

        let cmdShiftC = NSEvent.keyEvent(
            with: .keyDown, location: .zero, modifierFlags: [.command, .shift], timestamp: 0,
            windowNumber: 0, context: nil, characters: "C", charactersIgnoringModifiers: "C",
            isARepeat: false, keyCode: 0x08
        )!
        XCTAssertFalse(view.isInCopyMode)
        view.keyDown(with: cmdShiftC)
        XCTAssertTrue(view.isInCopyMode, "Cmd+Shift+C fallback should enter Copy Mode")
        view.keyDown(with: cmdShiftC)
        XCTAssertFalse(view.isInCopyMode, "Cmd+Shift+C fallback should exit Copy Mode")
    }
}
