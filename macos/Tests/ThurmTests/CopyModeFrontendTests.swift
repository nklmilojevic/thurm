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

        // Cmd+ shortcut bypasses Copy Mode key interception (e.g. Cmd+X passes through as Super key).
        let cmdEv = try makeKeyEvent(characters: "x", ignoringModifiers: "x", modifiers: [.command], keyCode: 0x07)
        view.keyDown(with: cmdEv)
        XCTAssertEqual(copyModeKeys.count, 1, "Cmd+ shortcuts must bypass Copy Mode key dispatch")
        XCTAssertEqual(ptyKeys.count, 1)

        // Select a cell in the snapshot so triggerCopyPulse() also engages when Reduce Motion is off.
        let info = view.accessibilitySnapshot.info
        var cells = view.accessibilitySnapshot.cells
        cells[0].flags |= CellFlag.selected
        view.accessibilitySnapshot.applyTestFrame(info: info, cells: cells)

        // Yank ('y'): writes injected clipboard, triggers copy pulse, clears Copy Mode & pill.
        let yEv = try makeKeyEvent(characters: "y", keyCode: 0x10)
        view.keyDown(with: yEv)
        XCTAssertEqual(copiedTexts, ["hello"])
        XCTAssertEqual(pulseHooks, 1)
        XCTAssertEqual(view.isCopyPulseActiveForTesting, !Motion.reduced)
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

        // Re-enter and simulate external core exit (e.g. alt-screen transition).
        view.enterCopyMode(nil)
        XCTAssertTrue(view.isInCopyMode)
        activeCoreState = nil
        view.syncCopyModeStateFromCore()
        XCTAssertFalse(view.isInCopyMode)
    }

    func testMainMenuAndValidationExposeEnterCopyMode() throws {
        _ = NSApplication.shared
        let main = MainMenu.build()
        let item = try XCTUnwrap(MainMenu.item(forAction: "enter_copy_mode", in: main))
        XCTAssertEqual(item.title, "Enter Copy Mode")
        XCTAssertEqual(item.keyEquivalent, "c")
        XCTAssertEqual(item.keyEquivalentModifierMask, [.command, .shift])

        let view = TerminalView(pane: .local(1))
        defer { view.detach() }
        XCTAssertTrue(view.validateMenuItem(item))
        XCTAssertEqual(item.title, "Enter Copy Mode")

        view.copyModeEnterForTesting = { _ in CopyModeState() }
        view.enterCopyMode(nil)
        XCTAssertTrue(view.validateMenuItem(item))
        XCTAssertEqual(item.title, "Exit Copy Mode")
    }
}
