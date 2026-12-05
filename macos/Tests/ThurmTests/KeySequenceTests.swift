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
        XCTAssertEqual(KeySequenceParser.normalize("ctrl+a > c"), "ctrl+a>c")
        XCTAssertEqual(KeySequenceParser.normalize("Ctrl+A > Alt+V > 1 > Shift+G"), "ctrl+a>alt+v>1>shift+g")
        XCTAssertEqual(KeySequenceParser.displaySpec("ctrl+a>c"), "⌃A › C")
        XCTAssertEqual(KeySequenceParser.displaySpec("cmd+shift+d"), "⇧⌘D")
    }

    func testParserRejectsMalformedAndOverlongSequences() {
        for bad in ["", " ", "ctrl+a>", ">c", "ctrl+a>>c", "ctrl+a>b>c>d>e", "hyper+d", "cmd+", "ctrl+a>bogus"] {
            XCTAssertNil(KeySequenceParser.parse(bad), "expected nil for \(bad)")
        }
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
        let warnings = MainMenu.applyKeys([
            "ctrl+a>c": "new_tab",
            "ctrl+a>r": "mode:resize",
        ], commands: [], in: main)
        XCTAssertEqual(warnings, [])
        MainMenu.applyKeys([:], commands: [], in: main)
    }
}
