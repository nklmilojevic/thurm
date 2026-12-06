import AppKit
import XCTest
@testable import Thurm

@MainActor
final class ShortcutRecorderTests: XCTestCase {
    private func keyEvent(_ keyCode: UInt16, chars: String = "", mods: NSEvent.ModifierFlags = []) -> NSEvent {
        NSEvent.keyEvent(with: .keyDown, location: .zero, modifierFlags: mods, timestamp: 0,
                         windowNumber: 0, context: nil, characters: chars,
                         charactersIgnoringModifiers: chars, isARepeat: false, keyCode: keyCode)!
    }

    func testRecorderCapturesSingleAndMultiKeySequences() {
        var session = ShortcutRecorderSession()
        session.start(initialSpec: "cmd+t")
        XCTAssertTrue(session.isRecording)
        XCTAssertEqual(session.canonicalSpec, "cmd+t")

        // Unmodified letter is rejected for step 1 so terminal typing isn't hijacked.
        if case .rejected(let msg) = session.handle(event: keyEvent(0x08, chars: "c")) {
            XCTAssertTrue(msg.contains("First stroke"))
        } else {
            XCTFail("expected rejection for unmodified step 1")
        }

        // Capture ctrl+a as step 1, then + Add step, then bare c as step 2.
        XCTAssertEqual(session.handle(event: keyEvent(0x00, chars: "a", mods: [.control])), .captured)
        XCTAssertEqual(session.canonicalSpec, "ctrl+a")
        XCTAssertTrue(session.canAddStep)

        session.addStep()
        XCTAssertEqual(session.handle(event: keyEvent(0x08, chars: "c")), .captured)
        XCTAssertEqual(session.canonicalSpec, "ctrl+a>c")
        XCTAssertEqual(session.displaySpec, "⌃A › C")

        // Delete removes the last step when >1 steps, and clears when 1 step.
        XCTAssertEqual(session.handle(event: keyEvent(0x33)), .stepRemoved)
        XCTAssertEqual(session.canonicalSpec, "ctrl+a")
        XCTAssertEqual(session.handle(event: keyEvent(0x33)), .cleared)
        XCTAssertEqual(session.canonicalSpec, "")

        // Escape cancels and restores initialSpec.
        XCTAssertEqual(session.handle(event: keyEvent(0x35)), .cancelled)
        XCTAssertFalse(session.isRecording)
        XCTAssertEqual(session.canonicalSpec, "cmd+t")
    }

    func testCatalogTracksThreeLayersAndDetectsConflicts() {
        let defaults: [(action: String, title: String, category: String, spec: String)] = [
            ("new_tab", "New Tab", "Shell", "cmd+t"),
            ("split_right", "Split Right", "Shell", "cmd+d"),
            ("split_down", "Split Down", "Shell", "shift+cmd+d"),
        ]
        let (entries, engineBindings, conflicts) = KeybindingCatalog.build(
            defaults: defaults,
            configKeybindings: [
                "ctrl+a>c": "new_tab",
                "cmd+k": "split_right",
                "cmd+k>d": "split_down",
            ],
            overlayKeybindings: ["ctrl+a>c": "new_tab"],
            commands: [],
            luaBindings: [
                Extensions.Binding(key: "ctrl+g", action: "git.sync", source: "plugin:git"),
            ],
            luaActions: [
                Extensions.Action(name: "git.sync", title: "Git Sync", category: "Git",
                                  source: "plugin:git", hidden: false),
            ]
        )

        let newTab = entries.first { $0.actionName == "new_tab" }!
        XCTAssertEqual(newTab.layer, .config)
        XCTAssertEqual(newTab.sourceDetail, "settings.toml")
        XCTAssertEqual(newTab.overridesDefault, "⌘T")
        XCTAssertEqual(newTab.tomlSnippet, "\"ctrl+a>c\" = \"new_tab\"")
        XCTAssertEqual(newTab.luaSnippet, "thurm.bind(\"ctrl+a>c\", \"new_tab\")")

        let gitSync = entries.first { $0.actionName == "git.sync" }!
        XCTAssertEqual(gitSync.layer, .lua)
        XCTAssertEqual(gitSync.sourceDetail, "plugin:git")

        // Engine includes sequences and non-cmd chords (plus prefix cmd chords).
        XCTAssertTrue(engineBindings.contains { $0.rawSpec == "ctrl+a>c" })
        XCTAssertTrue(engineBindings.contains { $0.rawSpec == "ctrl+g" })
        XCTAssertTrue(engineBindings.contains { $0.rawSpec == "cmd+k" })
        XCTAssertTrue(engineBindings.contains { $0.rawSpec == "cmd+k>d" })

        // cmd+k vs cmd+k>d is flagged as a prefix conflict.
        XCTAssertTrue(conflicts.contains { $0.kind == .prefix && $0.firstSpec == "cmd+k" && $0.secondSpec == "cmd+k>d" })

        // Exact conflict check for recording an already-claimed shortcut.
        let exact = KeybindingCatalog.conflicts(for: "ctrl+g", excludingAction: "split_right", in: entries)
        XCTAssertEqual(exact.count, 1)
        XCTAssertEqual(exact[0].kind, .exact)
        XCTAssertEqual(exact[0].secondAction, "git.sync")

        // Prefix conflict check for recording a prefix of an existing sequence.
        let prefix = KeybindingCatalog.conflicts(for: "ctrl+a", excludingAction: "split_right", in: entries)
        XCTAssertEqual(prefix.count, 1)
        XCTAssertEqual(prefix[0].kind, .prefix)
    }

    func testNoneUnbindsDoNotEnterEngineAndConfigCommandsAreNotDuplicated() {
        let defaults: [(action: String, title: String, category: String, spec: String)] = [
            ("new_tab", "New Tab", "Shell", "cmd+t"),
            ("split_right", "Split Right", "Shell", "cmd+d"),
        ]
        let (entries, engineBindings, conflicts) = KeybindingCatalog.build(
            defaults: defaults,
            configKeybindings: [
                "ctrl+g": "none",
                "ctrl+a>c": "none",
                "cmd+t": "split_right",
            ],
            overlayKeybindings: ["cmd+t": "split_right"],
            commands: [UserCommand(name: "Deploy", key: "ctrl+shift+l")],
            luaBindings: [
                Extensions.Binding(key: "ctrl+shift+l", action: "Deploy", source: "config"),
            ],
            luaActions: []
        )

        // Neither "ctrl+g"="none" nor "ctrl+a>c"="none" enters engineBindings.
        XCTAssertFalse(engineBindings.contains { $0.rawSpec == "ctrl+g" || $0.rawSpec == "ctrl+a>c" })
        // Deduplicated [[commands]] does not emit a false exact conflict.
        XCTAssertFalse(conflicts.contains { $0.firstSpec == "ctrl+shift+l" })
        // "cmd+t" mapped to "split_right" in overlay does NOT mark "new_tab" as having an overlaySpec.
        let newTab = entries.first { $0.actionName == "new_tab" }!
        XCTAssertNil(newTab.overlaySpec)
        let splitRight = entries.first { $0.actionName == "split_right" }!
        XCTAssertEqual(splitRight.overlaySpec, "cmd+t")

        // Snippets escape quotes and backslashes safely.
        XCTAssertEqual(KeybindingCatalogEntry.escapeStringLiteral("a\"b\\c"), "a\\\"b\\\\c")
    }

    func testCmdBindingToCommandOrLuaActionEntersEngineAndDisplacesMenuShortcut() {
        _ = NSApplication.shared
        let main = MainMenu.build()
        defer { MainMenu.applyKeys([:], commands: [], in: main) }

        XCTAssertNotNil(MainMenu.keyedItem("t", [.command], in: main))
        let warnings = MainMenu.applyKeys(
            ["cmd+t": "Deploy", "cmd+shift+g": "git.sync"],
            commands: [UserCommand(name: "Deploy", key: "")],
            in: main
        )
        XCTAssertTrue(warnings.allSatisfy { !$0.contains("\"Deploy\"") })
        // Binding cmd+t to an external command displaces the built-in New Tab menu equivalent.
        XCTAssertNil(MainMenu.keyedItem("t", [.command], in: main))

        let defaults: [(action: String, title: String, category: String, spec: String)] = [
            ("new_tab", "New Tab", "Shell", "cmd+t"),
        ]
        let remoteHost = HostId("remote-box")
        let (_, engineBindings, _) = KeybindingCatalog.build(
            defaults: defaults,
            configKeybindings: ["cmd+shift+g": "git.sync", "cmd+t": "Deploy"],
            overlayKeybindings: [:],
            commands: [UserCommand(name: "Deploy", key: "")],
            luaBindings: [
                Extensions.Binding(key: "cmd+shift+l", action: "Deploy", source: "config", host: remoteHost),
            ],
            luaActions: [
                Extensions.Action(name: "git.sync", title: "Git Sync", category: "Git",
                                  source: "plugin:git", hidden: false),
            ]
        )

        // Non-default command/Lua single-stroke cmd bindings enter engineBindings so KeySequenceController fires them.
        XCTAssertTrue(engineBindings.contains { $0.rawSpec == "shift+cmd+g" })
        XCTAssertTrue(engineBindings.contains { $0.rawSpec == "cmd+t" })
        // Remote config binding (host != localHost) is preserved.
        XCTAssertTrue(engineBindings.contains { $0.rawSpec == "shift+cmd+l" })
    }

    func testRecorderCoordinatorResignsFieldEditorFocusWhenStarting() {
        _ = NSApplication.shared
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 320, height: 240),
                              styleMask: [.titled], backing: .buffered, defer: false)
        let textField = NSTextField(frame: NSRect(x: 10, y: 10, width: 200, height: 24))
        window.contentView?.addSubview(textField)
        window.makeFirstResponder(textField)
        XCTAssertTrue(window.firstResponder is NSText || window.firstResponder is NSTextField || window.firstResponder is NSTextView)

        let coordinator = RecorderMonitorCoordinator()
        coordinator.attach(window: window)
        var cancelled = false
        coordinator.start(initialSpec: "") { cancelled = true }
        defer { coordinator.stopMonitor() }

        XCTAssertFalse(cancelled)
        XCTAssertFalse(window.firstResponder is NSText || window.firstResponder is NSTextField || window.firstResponder is NSTextView)
        XCTAssertTrue(coordinator.session.isRecording)
    }
}
