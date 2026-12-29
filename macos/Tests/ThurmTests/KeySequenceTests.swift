import AppKit
import XCTest
@testable import Thurm

@MainActor
final class KeySequenceTests: XCTestCase {
    private func keyEvent(_ keyCode: UInt16, chars: String = "", mods: NSEvent.ModifierFlags = []) -> NSEvent {
        NSEvent.keyEvent(with: .keyDown, location: .zero, modifierFlags: mods, timestamp: 0,
                         windowNumber: 0, context: nil, characters: chars,
                         charactersIgnoringModifiers: chars, isARepeat: false, keyCode: keyCode)!
    }

    func testParserNormalizesChordsAndSequences() {
        XCTAssertEqual(KeySequenceParser.normalize("Shift+Cmd+L"), "shift+cmd+l")
        XCTAssertEqual(KeySequenceParser.normalize("cmd++"), "cmd+plus")
        XCTAssertEqual(KeySequenceParser.normalize("cmd+>"), "cmd+greater")
        XCTAssertEqual(KeySequenceParser.normalize("cmd+greater"), "cmd+greater")
        XCTAssertEqual(KeySequenceParser.normalize("cmd+>>c"), "cmd+greater>c")
        XCTAssertEqual(KeySequenceParser.displaySpec("cmd+>"), "⌘>")
        XCTAssertEqual(KeySequenceParser.normalize("ctrl+a > c"), "ctrl+a>c")
        XCTAssertEqual(KeySequenceParser.normalize("Ctrl+A > Alt+V > 1 > Shift+G"), "ctrl+a>alt+v>1>shift+g")
        XCTAssertEqual(KeySequenceParser.displaySpec("ctrl+a>c"), "⌃A › C")
        XCTAssertEqual(KeySequenceParser.displaySpec("cmd+shift+d"), "⇧⌘D")
    }

    func testParserRejectsMalformedAndOverlongSequences() {
        for bad in [
            "", " ", "ctrl+a>", ">c", "ctrl+a>>c", "ctrl+a>b>c>d>e",
            "hyper+d", "cmd+", "ctrl+a>bogus",
            "cmd+cmd+a", "ctrl+control+a",
            "cmd+a\n", "cmd+\u{0085}", "cmd+\u{2028}",
            "cmd+a\u{0301}", "cmd+\u{0130}",
        ] {
            XCTAssertNil(KeySequenceParser.parse(bad), "expected nil for \(bad)")
        }
    }

    func testParserPrefersActiveLatinLayoutAndFallsBackForNonLatinInput() {
        // Default chord(from:) uses active unshifted layout (e.g. Option+a -> "alt+a" even if charsIgnoringMods is "å").
        let optionA = NSEvent.keyEvent(with: .keyDown, location: .zero, modifierFlags: [.option], timestamp: 0,
                                       windowNumber: 0, context: nil, characters: "å",
                                       charactersIgnoringModifiers: "å", isARepeat: false, keyCode: 0x00)!
        XCTAssertEqual(KeySequenceParser.chord(from: optionA)?.canonical, "alt+a")

        // Simulate active QWERTZ/AZERTY/Cyrillic unshifted layout translation without mutating OS TIS source.
        // QWERTZ: physical keyCode 0x06 ('z' in US) produces 'y'; AZERTY: 0x0C ('q' in US) produces 'a'.
        let qwertzY = keyEvent(0x06, chars: "y", mods: [.control])
        XCTAssertEqual(
            KeySequenceParser.chord(from: qwertzY, unshiftedLayoutCharacters: { $0.charactersIgnoringModifiers })?.canonical,
            "ctrl+y"
        )
        let azertyA = keyEvent(0x0C, chars: "a", mods: [.control])
        XCTAssertEqual(
            KeySequenceParser.chord(from: azertyA, unshiftedLayoutCharacters: { $0.charactersIgnoringModifiers })?.canonical,
            "ctrl+a"
        )

        // Non-Latin (Cyrillic): keyCode 0x0C types 'й', falls back to US layout 'q'.
        let cyrillicQ = keyEvent(0x0C, chars: "й", mods: [.control])
        XCTAssertEqual(
            KeySequenceParser.chord(from: cyrillicQ, unshiftedLayoutCharacters: { $0.charactersIgnoringModifiers })?.canonical,
            "ctrl+q"
        )

        // Live '>' event resolves to canonical "greater" (never fails as an empty separator).
        let greaterEvent = keyEvent(0x0A, chars: ">", mods: [.command])
        XCTAssertEqual(
            KeySequenceParser.chord(from: greaterEvent, unshiftedLayoutCharacters: { $0.charactersIgnoringModifiers })?.canonical,
            "cmd+greater"
        )
    }

    func testSequenceEnginePendingFireEscapeUnmatchedAndDeterministicTimeout() {
        var now: TimeInterval = 100.0
        let engine = KeySequenceEngine(sequenceTimeout: 1.5, now: { now })

        let bindings = [
            ResolvedKeyBinding(
                sequence: KeySequenceParser.parse("ctrl+a>c")!,
                rawSpec: "ctrl+a>c",
                target: .action(name: "new_tab", args: nil, host: nil, title: "New Tab"),
                layer: .config,
                title: "New Tab"
            ),
            ResolvedKeyBinding(
                sequence: KeySequenceParser.parse("ctrl+a>v")!,
                rawSpec: "ctrl+a>v",
                target: .action(name: "split_right", args: nil, host: nil, title: "Split Right"),
                layer: .config,
                title: "Split Right"
            ),
            ResolvedKeyBinding(
                sequence: KeySequenceParser.parse("ctrl+x>k>1")!,
                rawSpec: "ctrl+x>k>1",
                target: .action(name: "close_pane", args: nil, host: nil, title: "Close Pane"),
                layer: .lua,
                title: "Close Pane"
            ),
        ]
        engine.configure(bindings: bindings, modes: [])

        // Unrelated single stroke passes straight through with zero delay.
        XCTAssertEqual(engine.handle(chord: KeySequenceParser.parseChord("b")!), .passthrough)

        // Pressing ctrl+a enters pending chord state with matching next-key hints.
        let r1 = engine.handle(chord: KeySequenceParser.parseChord("ctrl+a")!)
        guard case .pending(let hud) = r1 else {
            return XCTFail("expected .pending, got \(r1)")
        }
        XCTAssertEqual(hud.pendingPrefix, "⌃A ›")
        XCTAssertEqual(hud.hints.map(\.key), ["C", "V"])
        XCTAssertEqual(hud.hints.map(\.label), ["New Tab", "Split Right"])

        // Completing with c fires new_tab and clears pending state.
        let r2 = engine.handle(chord: KeySequenceParser.parseChord("c")!)
        guard case .fire(let fired, let postHud) = r2 else {
            return XCTFail("expected .fire, got \(r2)")
        }
        XCTAssertEqual(fired.target.actionName, "new_tab")
        XCTAssertNil(postHud)
        XCTAssertFalse(engine.isActive)

        // Escape cancels pending chord immediately.
        _ = engine.handle(chord: KeySequenceParser.parseChord("ctrl+a")!)
        XCTAssertTrue(engine.isActive)
        XCTAssertEqual(engine.handle(chord: KeySequenceParser.parseChord("esc")!), .cancelled)
        XCTAssertFalse(engine.isActive)

        // Unmatched key cancels pending chord immediately.
        _ = engine.handle(chord: KeySequenceParser.parseChord("ctrl+a")!)
        XCTAssertEqual(engine.handle(chord: KeySequenceParser.parseChord("z")!), .cancelled)
        XCTAssertFalse(engine.isActive)

        // Deterministic timeout expiration at +1.5s.
        _ = engine.handle(chord: KeySequenceParser.parseChord("ctrl+a")!)
        now += 1.49
        XCTAssertFalse(engine.expireIfNeeded())
        XCTAssertTrue(engine.isActive)
        now += 0.02
        XCTAssertTrue(engine.expireIfNeeded())
        XCTAssertFalse(engine.isActive)
        XCTAssertEqual(engine.handle(chord: KeySequenceParser.parseChord("c")!), .passthrough)

        // 3-step sequence advances across two prefixes.
        guard case .pending(let h1) = engine.handle(chord: KeySequenceParser.parseChord("ctrl+x")!) else {
            return XCTFail("expected .pending for step 1")
        }
        XCTAssertEqual(h1.pendingPrefix, "⌃X ›")
        guard case .pending(let h2) = engine.handle(chord: KeySequenceParser.parseChord("k")!) else {
            return XCTFail("expected .pending for step 2")
        }
        XCTAssertEqual(h2.pendingPrefix, "⌃X › K ›")
        guard case .fire(let f3, _) = engine.handle(chord: KeySequenceParser.parseChord("1")!) else {
            return XCTFail("expected .fire for step 3")
        }
        XCTAssertEqual(f3.target.actionName, "close_pane")
    }

    func testModalKeymapsStickyOneShotExclusiveAndTimeout() {
        var now: TimeInterval = 50.0
        let engine = KeySequenceEngine(now: { now })

        let resizeMode = KeyModalMap(
            name: "resize",
            title: "Resize",
            sticky: true,
            exclusive: true,
            timeoutMs: 3000,
            bindings: [
                ResolvedKeyBinding(sequence: KeySequenceParser.parse("h")!, rawSpec: "h",
                                   target: .action(name: "resize_left", args: nil, host: nil, title: "Left"),
                                   layer: .lua, title: "Left"),
                ResolvedKeyBinding(sequence: KeySequenceParser.parse("q")!, rawSpec: "q",
                                   target: .exitMode, layer: .lua, title: "Quit"),
            ],
            source: "plugin:init"
        )
        let quickMode = KeyModalMap(
            name: "quick",
            title: "Quick",
            sticky: false,
            exclusive: false,
            timeoutMs: nil,
            bindings: [
                ResolvedKeyBinding(sequence: KeySequenceParser.parse("c")!, rawSpec: "c",
                                   target: .action(name: "new_tab", args: nil, host: nil, title: "New Tab"),
                                   layer: .lua, title: "New Tab"),
            ],
            source: "plugin:init"
        )

        let rootBindings = [
            ResolvedKeyBinding(sequence: KeySequenceParser.parse("ctrl+a>r")!, rawSpec: "ctrl+a>r",
                               target: .enterMode(name: "resize"), layer: .config, title: "Mode: resize"),
            ResolvedKeyBinding(sequence: KeySequenceParser.parse("ctrl+a>q")!, rawSpec: "ctrl+a>q",
                               target: .enterMode(name: "quick"), layer: .config, title: "Mode: quick"),
        ]
        engine.configure(bindings: rootBindings, modes: [resizeMode, quickMode])

        // Enter sticky exclusive resize mode via sequence.
        _ = engine.handle(chord: KeySequenceParser.parseChord("ctrl+a")!)
        guard case .enteredMode(let entered, let hud) = engine.handle(chord: KeySequenceParser.parseChord("r")!) else {
            return XCTFail("expected .enteredMode")
        }
        XCTAssertEqual(entered.name, "resize")
        XCTAssertEqual(hud.modeName, "Resize")

        // Sticky mode stays active across matched action and refreshes timeout.
        now += 2.0
        guard case .fire(let left, let stillHud) = engine.handle(chord: KeySequenceParser.parseChord("h")!) else {
            return XCTFail("expected .fire in sticky mode")
        }
        XCTAssertEqual(left.target.actionName, "resize_left")
        XCTAssertNotNil(stillHud)
        XCTAssertEqual(engine.activeMode?.name, "resize")

        // Exclusive sticky mode consumes unmatched keys without exiting.
        XCTAssertEqual(engine.handle(chord: KeySequenceParser.parseChord("x")!), .consumed)
        XCTAssertEqual(engine.activeMode?.name, "resize")

        // Explicit mode:exit leaves mode.
        XCTAssertEqual(engine.handle(chord: KeySequenceParser.parseChord("q")!), .exitedMode)
        XCTAssertNil(engine.activeMode)

        // Escape always exits modal mode safely.
        _ = engine.enterMode(named: "resize")
        XCTAssertEqual(engine.handle(chord: KeySequenceParser.parseChord("esc")!), .exitedMode)
        XCTAssertNil(engine.activeMode)

        // Timed mode expires deterministically.
        _ = engine.enterMode(named: "resize")
        now += 3.1
        XCTAssertTrue(engine.expireIfNeeded())
        XCTAssertNil(engine.activeMode)

        // One-shot non-exclusive mode exits after a matched action.
        _ = engine.handle(chord: KeySequenceParser.parseChord("ctrl+a")!)
        guard case .enteredMode(let q, _) = engine.handle(chord: KeySequenceParser.parseChord("q")!) else {
            return XCTFail("expected .enteredMode quick")
        }
        XCTAssertEqual(q.name, "quick")
        guard case .fire(let tab, let qHud) = engine.handle(chord: KeySequenceParser.parseChord("c")!) else {
            return XCTFail("expected .fire in one-shot mode")
        }
        XCTAssertEqual(tab.target.actionName, "new_tab")
        XCTAssertNil(qHud)
        XCTAssertNil(engine.activeMode)
    }

    func testPendingKeysHUDShowsIsClickThroughAndDismissesCleanly() {
        _ = NSApplication.shared
        let host = NSView(frame: NSRect(x: 0, y: 0, width: 640, height: 480))
        let controller = PendingKeysIndicatorController()
        let state = PendingKeysHUDState(
            modeName: "Resize",
            pendingPrefix: "⌃A ›",
            hints: [
                PendingKeyHint(key: "H", label: "Left", isPrefix: false),
                PendingKeyHint(key: "L", label: "Right", isPrefix: false),
            ],
            cancelLabel: "Exit"
        )
        controller.show(state, in: host)
        XCTAssertTrue(controller.isVisible)
        XCTAssertEqual(host.subviews.count, 1)
        let hudView = host.subviews[0]
        XCTAssertNil(hudView.hitTest(NSPoint(x: 10, y: 10)))

        controller.dismiss(immediate: true)
        XCTAssertFalse(controller.isVisible)
        XCTAssertTrue(host.subviews.isEmpty)
    }

    func testMainMenuAcceptsSequencesAndModeTriggersWithoutWarnings() {
        _ = NSApplication.shared
        let main = MainMenu.build()
        defer { MainMenu.applyKeys([:], commands: [], in: main) }
        let warnings = MainMenu.applyKeys([
            "ctrl+a>c": "new_tab",
            "ctrl+a>r": "mode:resize",
            "ctrl+a>d": "Deploy",
            "cmd+>": "split_right",
        ], commands: [UserCommand(name: "Deploy", key: "")], in: main)
        XCTAssertEqual(warnings, [])
        XCTAssertEqual(MainMenu.keyedItem(">", [.command], in: main)?.identifier,
                       MainMenu.actionIdentifier("split_right"))

        let greaterWarnings = MainMenu.applyKeys(["cmd+greater": "new_tab"], commands: [], in: main)
        XCTAssertEqual(greaterWarnings, [])
        XCTAssertEqual(MainMenu.keyedItem(">", [.command], in: main)?.identifier,
                       MainMenu.actionIdentifier("new_tab"))

        let badMode = MainMenu.applyKeys(["ctrl+a>x": "mode:"], commands: [], in: main)
        XCTAssertEqual(badMode, ["keybindings: unknown action \"mode:\""])
    }

    func testModalTimeoutClampsAndReconcilesAcrossConfigure() {
        var now: TimeInterval = 10.0
        let engine = KeySequenceEngine(now: { now })
        let m1 = KeyModalMap(name: "resize", title: "Resize", sticky: true, exclusive: true,
                             timeoutMs: 999_999, bindings: [], source: "plugin:init")
        XCTAssertEqual(m1.timeoutMs, 600_000)
        let mZero = KeyModalMap(name: "zero", title: "Zero", sticky: true, exclusive: true,
                                timeoutMs: 0, bindings: [], source: "plugin:init")
        XCTAssertNil(mZero.timeoutMs)

        engine.configure(bindings: [], modes: [m1])
        _ = engine.enterMode(named: "resize")
        XCTAssertEqual(engine.modeDeadline, 610.0)

        let m2 = KeyModalMap(name: "resize", title: "Resize", sticky: true, exclusive: true,
                             timeoutMs: 2000, bindings: [], source: "plugin:init")
        now = 20.0
        engine.configure(bindings: [], modes: [m2])
        XCTAssertEqual(engine.modeDeadline, 22.0)
    }

    func testControllerGatesNonKeyWindowsAndDeduplicatesOnlyMatchedPerformKeyEquivalentPair() {
        _ = NSApplication.shared
        final class KeyableWindow: NSWindow {
            var fakeKey = false
            override var isKeyWindow: Bool { fakeKey }
        }
        let window = KeyableWindow(contentRect: NSRect(x: 0, y: 0, width: 400, height: 300),
                                   styleMask: [.titled], backing: .buffered, defer: false)
        let tab = TabItem(root: .leaf(PaneKey(localHost, 1)),
                          focused: PaneKey(localHost, 1), zoomed: nil)
        let wc = TerminalWindowController(tabs: [tab], selectedIndex: 0, contentSize: NSSize(width: 400, height: 300))
        wc.window = window
        defer { wc.keySequenceController.teardown() }

        let ctrl = wc.keySequenceController
        ctrl.apply(bindings: [
            ResolvedKeyBinding(sequence: KeySequenceParser.parse("ctrl+a>c")!,
                               rawSpec: "ctrl+a>c",
                               target: .action(name: "new_tab", args: nil, host: nil, title: "New Tab"),
                               layer: .config, title: "New Tab"),
        ], modes: [])

        // Non-key window never intercepts keys.
        let prefix = keyEvent(0x00, chars: "a", mods: [.control])
        XCTAssertFalse(ctrl.handleKeyEvent(prefix, phase: .performKeyEquivalent))
        XCTAssertFalse(ctrl.isActive)

        // Key window intercepts consecutive synthetic events (eventNumber == 0).
        window.fakeKey = true
        let passthrough = keyEvent(0x0B, chars: "b", mods: [.control])
        XCTAssertFalse(ctrl.handleKeyEvent(passthrough, phase: .performKeyEquivalent))
        // Exact same event delivered next to sendEvent is deduplicated.
        XCTAssertFalse(ctrl.handleKeyEvent(passthrough, phase: .sendEvent))

        // Distinct synthetic events (all eventNumber == 0) are NOT dropped!
        let synth1 = keyEvent(0x00, chars: "a", mods: [.control])
        XCTAssertTrue(ctrl.handleKeyEvent(synth1, phase: .performKeyEquivalent))
        XCTAssertTrue(ctrl.isActive)

        let synthCancel = keyEvent(0x35, chars: "\u{1b}")
        XCTAssertTrue(ctrl.handleKeyEvent(synthCancel, phase: .sendEvent))
        XCTAssertFalse(ctrl.isActive)

        // Text-view first responder never steals keys and exits active pending/mode state.
        let textView = NSTextView(frame: .zero)
        window.contentView?.addSubview(textView)
        window.makeFirstResponder(textView)
        XCTAssertFalse(ctrl.handleKeyEvent(keyEvent(0x00, chars: "a", mods: [.control]), phase: .sendEvent))
        XCTAssertFalse(ctrl.isActive)
    }

    func testAppKitFnFullscreenRewriteNeverBindsBareLowercaseF() throws {
        _ = NSApplication.shared
        // 1. MainMenu.specString rejects AppKit Globe+letter (`.function` without primary mods)
        //    and unmodified printable characters, while keeping real function/arrow shortcuts.
        XCTAssertNil(MainMenu.specString(key: "f", mods: [.function]))
        XCTAssertNil(MainMenu.specString(key: "f", mods: []))
        XCTAssertNil(MainMenu.specString(key: "F", mods: [.shift]))
        XCTAssertEqual(MainMenu.specString(key: "f", mods: [.command, .control]), "ctrl+cmd+f")
        let f5 = String(UnicodeScalar(UInt32(NSF5FunctionKey))!)
        XCTAssertEqual(MainMenu.specString(key: f5, mods: [.function]), "f5")
        XCTAssertEqual(MainMenu.specString(key: "\u{F702}", mods: [.command, .option, .function]), "alt+cmd+left")

        // 2. Even if AppKit mutates View > Toggle Full Screen to Globe+F (`[.function]`),
        //    MainMenu.defaultBindings preserves `"ctrl+cmd+f"` and KeybindingCatalog never emits
        //    a bare `"f"` top-level engine binding.
        let menu = MainMenu.build()
        let toggleFS = try XCTUnwrap(MainMenu.item(forAction: "toggle_fullscreen", in: menu))
        toggleFS.keyEquivalent = "f"
        toggleFS.keyEquivalentModifierMask = [.function]

        let defaults = MainMenu.defaultBindings(in: menu)
        let fsDefault = try XCTUnwrap(defaults.first { $0.action == "toggle_fullscreen" })
        XCTAssertEqual(fsDefault.spec, "ctrl+cmd+f")

        let (entries, engineBindings, _) = KeybindingCatalog.build(
            defaults: defaults,
            configKeybindings: ["f": "toggle_fullscreen", "shift+g>x": "new_tab"],
            overlayKeybindings: [:],
            commands: [],
            luaBindings: [Extensions.Binding(key: "j", action: "close_pane", args: nil, source: "plugin:test", host: localHost)],
            luaActions: []
        )
        XCTAssertFalse(engineBindings.contains { $0.rawSpec == "f" || $0.sequence.first?.hasPrimaryModifierOrFunctionKey == false })
        let invalidSpecs: Set<String> = ["f", "shift+g>x", "j"]
        XCTAssertFalse(entries.contains { invalidSpecs.contains($0.spec) })

        let warnings = MainMenu.applyKeys(["f": "toggle_fullscreen", "shift+g>x": "new_tab"], commands: [], in: menu)
        XCTAssertEqual(warnings.count, 2)
        XCTAssertTrue(warnings.allSatisfy { $0.contains("requires cmd, ctrl, alt, or a function key") })

        // 3. KeySequenceEngine.configure refuses bare unmodified top-level chords even if supplied
        //    directly, while preserving modal bare-letter bindings and top-level function keys.
        let engine = KeySequenceEngine()
        engine.configure(bindings: [
            ResolvedKeyBinding(sequence: KeySequenceParser.parse("f")!, rawSpec: "f",
                               target: .action(name: "toggle_fullscreen", args: nil, host: nil, title: "Toggle Full Screen"),
                               layer: .default, title: "Toggle Full Screen"),
            ResolvedKeyBinding(sequence: KeySequenceParser.parse("f5")!, rawSpec: "f5",
                               target: .action(name: "reload_config", args: nil, host: nil, title: "Reload"),
                               layer: .config, title: "Reload"),
        ], modes: [])
        XCTAssertEqual(engine.handle(chord: KeySequenceParser.parseChord("f")!), .passthrough)
        if case .fire(let fired, _) = engine.handle(chord: KeySequenceParser.parseChord("f5")!) {
            XCTAssertEqual(fired.target.actionName, "reload_config")
        } else {
            XCTFail("top-level function key f5 should still fire")
        }

        // 4. Live NSEvent Globe+F (`[.function]` on non-function key) is ignored by chord(from:),
        //    whereas arrow/F-keys with `.function` still decode normally.
        XCTAssertNil(KeySequenceParser.chord(from: keyEvent(0x03, chars: "f", mods: [.function])))
        XCTAssertEqual(KeySequenceParser.chord(from: keyEvent(0x7B, chars: "\u{F702}", mods: [.command, .option, .function]))?.canonical,
                       "alt+cmd+left")
        XCTAssertEqual(KeySequenceParser.chord(from: keyEvent(0x60, chars: f5, mods: [.function]))?.canonical, "f5")
    }
}
