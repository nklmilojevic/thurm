import AppKit
import XCTest
@testable import Thurm

@MainActor
final class MainMenuTests: XCTestCase {
    private func parse(_ chord: String) -> (String, NSEvent.ModifierFlags)? {
        MainMenu.keyEquivalent(chord)
    }

    func testLettersAndModifiers() {
        let (key, mods) = parse("cmd+shift+L")!
        XCTAssertEqual(key, "l")
        XCTAssertEqual(mods, [.command, .shift])
        XCTAssertEqual(parse("ctrl+alt+1")!.1, [.control, .option])
        XCTAssertEqual(parse(" option + k ")!.0, "k")
    }

    func testNamedKeys() {
        XCTAssertEqual(parse("cmd++")!.0, "+")
        XCTAssertEqual(parse("cmd+plus")!.0, "+")
        XCTAssertEqual(parse("cmd+enter")!.0, "\r")
        XCTAssertEqual(parse("cmd+left_bracket")!.0, "[")
        XCTAssertEqual(parse("cmd+left")!.0, "\u{F702}")
        XCTAssertEqual(parse("f5")!.0, String(UnicodeScalar(UInt32(NSF5FunctionKey))!))
    }

    private func menuItem(_ title: String, _ key: String, _ mods: NSEvent.ModifierFlags,
                          name: String) -> NSMenuItem {
        let item = NSMenuItem(title: title, action: nil, keyEquivalent: key)
        item.keyEquivalentModifierMask = mods
        item.identifier = MainMenu.actionIdentifier(name)
        return item
    }

    /// A Shell menu with Split Right (⌘D), Split Down (⇧⌘D) and New Tab (⌘T).
    private func shellMenu() -> (NSMenu, NSMenu, right: NSMenuItem, down: NSMenuItem, tab: NSMenuItem) {
        let main = NSMenu(title: "Main")
        let shell = NSMenu(title: "Shell")
        let right = menuItem("Split Right", "d", [.command], name: "split_right")
        let down = menuItem("Split Down", "d", [.command, .shift], name: "split_down")
        let tab = menuItem("New Tab", "t", [.command], name: "new_tab")
        for item in [right, down, tab] { shell.addItem(item) }
        let container = NSMenuItem(title: "Shell", action: nil, keyEquivalent: "")
        container.submenu = shell
        main.addItem(container)
        return (main, shell, right, down, tab)
    }

    override func tearDown() async throws {
        MainMenu.applyKeys([:], commands: [], in: nil)
        try await super.tearDown()
    }

    /// A command's key comes before a built-in item's, which has it back once no command does.
    func testCommandKeysDisplaceBuiltInOnes() {
        let (main, _, _, split, tab) = shellMenu()

        MainMenu.applyKeys([:], commands: [UserCommand(name: "Layout", key: "cmd+shift+d")], in: main)
        XCTAssertEqual(split.keyEquivalent, "")
        XCTAssertEqual(tab.keyEquivalent, "t")

        MainMenu.applyKeys([:], commands: [UserCommand(name: "Tab", key: "cmd+t")], in: main)
        XCTAssertEqual(split.keyEquivalent, "d")
        XCTAssertEqual(split.keyEquivalentModifierMask, [.command, .shift])
        XCTAssertEqual(tab.keyEquivalent, "")

        MainMenu.applyKeys([:], commands: [], in: main)
        XCTAssertEqual(tab.keyEquivalent, "t")
    }

    /// A binding moves the combination to its action, shown on its item; the key that item had
    /// stays on a hidden copy, and everything is back once the binding is gone.
    func testBindingMovesAKeyToAnAction() {
        let (main, shell, right, down, tab) = shellMenu()

        let warnings = MainMenu.applyKeys(["cmd+shift+d": "split_right"], commands: [], in: main)
        XCTAssertEqual(warnings, [])
        XCTAssertEqual(right.keyEquivalent, "d")
        XCTAssertEqual(right.keyEquivalentModifierMask, [.command, .shift])
        XCTAssertEqual(down.keyEquivalent, "")
        XCTAssertEqual(tab.keyEquivalent, "t")
        let extra = shell.items[1]
        XCTAssertTrue(extra.isHidden)
        XCTAssertTrue(extra.allowsKeyEquivalentWhenHidden)
        XCTAssertEqual(extra.identifier, MainMenu.actionIdentifier("split_right"))
        XCTAssertEqual(extra.keyEquivalent, "d")
        XCTAssertEqual(extra.keyEquivalentModifierMask, [.command])

        MainMenu.applyKeys([:], commands: [], in: main)
        XCTAssertEqual(shell.items.count, 3)
        XCTAssertEqual(right.keyEquivalentModifierMask, [.command])
        XCTAssertEqual(down.keyEquivalent, "d")
        XCTAssertEqual(down.keyEquivalentModifierMask, [.command, .shift])
    }

    /// Plugins' actions go in a submenu per category; a hidden one only keeps its key.
    func testCommandsGoInCategorySubmenus() {
        let (main, shell, _, _, _) = shellMenu()
        MainMenu.applyKeys([:], commands: [
            UserCommand(name: "Deploy", key: ""),
            UserCommand(name: "git.sync", key: "cmd+shift+y", title: "Sync", category: "Git"),
            UserCommand(name: "git.log", key: "", title: "Log", category: "Git"),
            UserCommand(name: "init.key.3", key: "cmd+shift+u", hidden: true),
        ], in: main)
        let menu = MainMenu.commandsMenu
        XCTAssertEqual(menu.items.map(\.title), ["Deploy", "Git"])
        XCTAssertEqual(menu.items[1].submenu?.items.map(\.title), ["Sync", "Log"])
        XCTAssertEqual(menu.items[1].submenu?.items[0].representedObject as? String, "git.sync")
        XCTAssertEqual(menu.items[1].submenu?.items[0].keyEquivalent, "y")
        // The hidden one sits in a visible menu, where AppKit finds its key.
        let hidden = shell.items.last!
        XCTAssertEqual(hidden.representedObject as? String, "init.key.3")
        XCTAssertTrue(hidden.isHidden)
        XCTAssertTrue(hidden.allowsKeyEquivalentWhenHidden)
        XCTAssertEqual(hidden.keyEquivalent, "u")
        // Only hidden ones: their keys still work, and they go with the next build.
        MainMenu.applyKeys([:], commands: [UserCommand(name: "init.key.4", key: "cmd+shift+i", hidden: true)],
                           in: main)
        XCTAssertTrue(MainMenu.commandsMenu.items.isEmpty)
        XCTAssertEqual(shell.items.filter { $0.representedObject as? String == "init.key.3" }.count, 0)
        XCTAssertEqual(shell.items.last?.keyEquivalent, "i")
        XCTAssertFalse(shell.items.last?.menu?.items.isEmpty ?? true)
    }

    func testBindingToNoneRemovesAKey() {
        let (main, _, right, down, tab) = shellMenu()
        MainMenu.applyKeys(["cmd+t": "none", "CMD+D": " none "], commands: [], in: main)
        XCTAssertEqual(tab.keyEquivalent, "")
        XCTAssertEqual(right.keyEquivalent, "")
        XCTAssertEqual(down.keyEquivalent, "d")
    }

    /// An item without a key just takes the bound one; a command still comes first.
    func testBindingAnItemWithoutAKeyAndCommandsAfterBindings() {
        let (main, shell, _, _, tab) = shellMenu()
        let rename = menuItem("Rename Workspace…", "", [], name: "rename_workspace")
        shell.addItem(rename)
        MainMenu.applyKeys(["cmd+shift+r": "rename_workspace", "cmd+n": "new_tab"],
                           commands: [UserCommand(name: "Reload", key: "cmd+shift+r")], in: main)
        XCTAssertEqual(rename.keyEquivalent, "")
        XCTAssertEqual(tab.keyEquivalent, "n")
        XCTAssertEqual(shell.items.filter { $0.isHidden }.map(\.keyEquivalent), ["t"])
    }

    func testBadBindingsWarnAndLeaveDefaults() {
        let (main, _, right, _, tab) = shellMenu()
        let warnings = MainMenu.applyKeys(["cmd+d": "split_sideways", "hyper+d": "split_right", "cmd+t": " "],
                                          commands: [], in: main)
        XCTAssertEqual(warnings, ["keybindings: unknown action \"split_sideways\"",
                                  "keybindings: unknown action \"\"",
                                  "keybindings: cannot read \"hyper+d\""])
        XCTAssertEqual(right.keyEquivalent, "d")
        XCTAssertEqual(tab.keyEquivalent, "t")
    }

    /// The action names of the visible items under `menu`.
    private func actionNames(in menu: NSMenu) -> [String] {
        menu.items.flatMap { item -> [String] in
            let sub = item.submenu.map { actionNames(in: $0) } ?? []
            let prefix = MainMenu.actionIdentifier("").rawValue
            guard !item.isHidden, let id = item.identifier?.rawValue, id.hasPrefix(prefix) else { return sub }
            return [String(id.dropFirst(prefix.count))] + sub
        }
    }

    /// Each action names one visible menu item, and the configuration docs list them all.
    func testActionNamesMatchTheDocs() throws {
        _ = NSApplication.shared
        let names = actionNames(in: MainMenu.build())
        XCTAssertEqual(names.count, Set(names).count)
        let docs = URL(fileURLWithPath: #filePath)
            .deletingLastPathComponent().deletingLastPathComponent().deletingLastPathComponent()
            .deletingLastPathComponent().appendingPathComponent("docs/src/content/docs/configuration.md")
        let text = try String(contentsOf: docs, encoding: .utf8)
        let section = try XCTUnwrap(text.components(separatedBy: "## Key bindings").last?
            .components(separatedBy: "\n## ").first)
        let listed = section.split(separator: "\n").filter { $0.hasPrefix("| `") }
            .map { String($0.split(separator: "`")[1]) }
        XCTAssertEqual(names, listed)
    }

    /// The agents panel's actions became Only Active Tabs: bindings to them keep working.
    func testRetiredAgentsPanelActionsToggleActiveTabs() {
        _ = NSApplication.shared
        let main = MainMenu.build()
        let warnings = MainMenu.applyKeys(["cmd+ctrl+alt+j": "toggle_sidebar_agents",
                                           "cmd+ctrl+alt+k": "toggle_sidebar_agents_collapsed"], commands: [], in: main)
        XCTAssertEqual(warnings, [])
        for key in ["j", "k"] {
            XCTAssertEqual(MainMenu.keyedItem(key, [.command, .control, .option], in: main)?.action,
                           #selector(AppDelegate.toggleSidebarActiveOnly(_:)))
        }
        MainMenu.applyKeys([:], commands: [], in: main)
    }

    func testNavigationShortcutAndExistingPickers() {
        _ = NSApplication.shared
        let main = MainMenu.build()
        MainMenu.applyKeys([:], commands: [], in: main)
        for (key, mods, name) in [
            ("p", NSEvent.ModifierFlags.command, "go_to_anything"),
            ("p", [.command, .shift], "command_palette"),
            ("o", [.command, .shift], "switch_workspace"),
            ("a", [.command, .shift], "switch_agent"),
        ] {
            XCTAssertEqual(MainMenu.keyedItem(key, mods, in: main)?.identifier, MainMenu.actionIdentifier(name))
        }
        XCTAssertEqual(MainMenu.keyedItem("p", [.command], in: main)?.action,
                       #selector(AppDelegate.goToAnything(_:)))
        XCTAssertEqual(MainMenu.applyKeys(["cmd+g": "go_to_anything"], commands: [], in: main), [])
        XCTAssertEqual(MainMenu.keyedItem("g", [.command], in: main)?.identifier,
                       MainMenu.actionIdentifier("go_to_anything"))
        XCTAssertEqual(MainMenu.keyedItem("p", [.command], in: main)?.identifier,
                       MainMenu.actionIdentifier("go_to_anything"))
        MainMenu.applyKeys(["cmd+p": "none"], commands: [], in: main)
        XCTAssertNil(MainMenu.keyedItem("p", [.command], in: main))
        XCTAssertEqual(MainMenu.keyedItem("p", [.command, .shift], in: main)?.identifier,
                       MainMenu.actionIdentifier("command_palette"))
        MainMenu.applyKeys([:], commands: [UserCommand(name: "Print", key: "cmd+p")], in: main)
        XCTAssertEqual(MainMenu.keyedItem("p", [.command], in: main)?.title, "Print")
    }

    func testUnknownKeysAndModifiersAreRejected() {
        XCTAssertNil(parse(""))
        XCTAssertNil(parse("cmd+"))
        XCTAssertNil(parse("hyper+k"))
        XCTAssertNil(parse("cmd+launchpad"))
    }

    /// Digits follow key positions: the digit row whatever it types, and the keypad, but not F20.
    func testDigitKeysByPosition() {
        XCTAssertEqual(MainMenu.digitKeys[0x12], "1")
        XCTAssertEqual(MainMenu.digitKeys[0x17], "5")
        XCTAssertEqual(MainMenu.digitKeys[0x1C], "8")
        XCTAssertEqual(MainMenu.digitKeys[0x19], "9")
        XCTAssertEqual(MainMenu.digitKeys[0x1D], "0")
        XCTAssertEqual(MainMenu.digitKeys[0x53], "1")
        XCTAssertEqual(MainMenu.digitKeys[0x59], "7")
        XCTAssertEqual(MainMenu.digitKeys[0x5B], "8")
        XCTAssertEqual(MainMenu.digitKeys[0x5C], "9")
        XCTAssertNil(MainMenu.digitKeys[0x5A])
        XCTAssertNil(MainMenu.digitKeys[0x0C])
    }

    /// ⌘1 finds Select Tab 1, the item a binding moved the combination to, or nothing for "none".
    func testDigitLookupFollowsBindings() {
        _ = NSApplication.shared
        let main = MainMenu.build()
        let select = MainMenu.actionIdentifier("select_tab_1")

        MainMenu.applyKeys([:], commands: [], in: main)
        XCTAssertEqual(MainMenu.keyedItem("1", [.command], in: main)?.identifier, select)
        XCTAssertNil(MainMenu.keyedItem("1", [.command, .shift], in: main))

        MainMenu.applyKeys(["cmd+1": "new_tab"], commands: [], in: main)
        XCTAssertEqual(MainMenu.keyedItem("1", [.command], in: main)?.identifier, MainMenu.actionIdentifier("new_tab"))

        MainMenu.applyKeys(["cmd+1": "none"], commands: [], in: main)
        XCTAssertNil(MainMenu.keyedItem("1", [.command], in: main))
    }

    private final class Receiver: NSObject, NSMenuItemValidation {
        var enabled = true
        var calls = 0
        @objc func fire(_ sender: Any?) { calls += 1 }
        func validateMenuItem(_ menuItem: NSMenuItem) -> Bool { enabled }
    }

    private func digitEvent(_ code: UInt16, _ typed: String, _ mods: NSEvent.ModifierFlags) -> NSEvent {
        NSEvent.keyEvent(with: .keyDown, location: .zero, modifierFlags: mods, timestamp: 0,
                         windowNumber: 0, context: nil, characters: typed,
                         charactersIgnoringModifiers: typed, isARepeat: false, keyCode: code)!
    }

    /// AZERTY ⌘1 types "&": the fallback fires the item bound to ⌘1 once, unless its validation
    /// disables it, the key is unbound or other modifiers are held.
    func testPhysicalFallbackDispatchesValidatedItem() {
        let app = NSApplication.shared
        let saved = app.mainMenu
        defer { app.mainMenu = saved }
        let receiver = Receiver()
        let item = NSMenuItem(title: "Select Tab 1", action: #selector(Receiver.fire(_:)), keyEquivalent: "1")
        item.keyEquivalentModifierMask = [.command]
        item.target = receiver
        let sub = NSMenu(title: "Window")
        sub.addItem(item)
        let main = NSMenu()
        main.addItem(NSMenuItem(title: "Window", action: nil, keyEquivalent: ""))
        main.items[0].submenu = sub
        app.mainMenu = main

        XCTAssertTrue(MainMenu.physicalFallback(digitEvent(0x12, "&", [.command])))
        XCTAssertEqual(receiver.calls, 1)
        XCTAssertTrue(MainMenu.physicalFallback(digitEvent(0x53, "1", [.command])))
        XCTAssertEqual(receiver.calls, 2)

        XCTAssertFalse(MainMenu.physicalFallback(digitEvent(0x12, "1", [.command, .shift])))
        XCTAssertFalse(MainMenu.physicalFallback(digitEvent(0x13, "é", [.command])))

        receiver.enabled = false
        XCTAssertFalse(MainMenu.physicalFallback(digitEvent(0x12, "&", [.command])))
        sub.autoenablesItems = false
        receiver.enabled = true
        item.isEnabled = false
        XCTAssertFalse(MainMenu.physicalFallback(digitEvent(0x12, "&", [.command])))
        XCTAssertEqual(receiver.calls, 2)

        item.isEnabled = true
        item.keyEquivalent = ""
        XCTAssertFalse(MainMenu.physicalFallback(digitEvent(0x12, "&", [.command])))
        XCTAssertEqual(receiver.calls, 2)
    }

    /// Synthetic / Screen Sharing and non-Latin Cmd+Shift+C events that AppKit's NSMenu
    /// misses still dispatch the validated menu item while honoring overrides and Latin layouts.
    func testCommandKeyFallbackDispatchesCmdShiftCAndRespectsLayoutsAndOverrides() {
        let app = NSApplication.shared
        let saved = app.mainMenu
        defer { app.mainMenu = saved }

        let receiver = Receiver()
        let copyMode = NSMenuItem(title: "Enter Copy Mode", action: #selector(Receiver.fire(_:)), keyEquivalent: "c")
        copyMode.keyEquivalentModifierMask = [.command, .shift]
        copyMode.target = receiver
        let other = NSMenuItem(title: "Other Y", action: #selector(Receiver.fire(_:)), keyEquivalent: "y")
        other.keyEquivalentModifierMask = [.command]
        other.target = receiver
        let edit = NSMenu(title: "Edit")
        edit.addItem(copyMode)
        edit.addItem(other)
        let main = NSMenu()
        main.addItem(NSMenuItem(title: "Edit", action: nil, keyEquivalent: ""))
        main.items[0].submenu = edit
        app.mainMenu = main

        // Synthetic uppercase "C" with [.command, .shift] (Screen Sharing / VNC style).
        let synthCmdShiftC = NSEvent.keyEvent(
            with: .keyDown, location: .zero, modifierFlags: [.command, .shift], timestamp: 0,
            windowNumber: 0, context: nil, characters: "C", charactersIgnoringModifiers: "C",
            isARepeat: false, keyCode: 0x08
        )!
        XCTAssertTrue(MainMenu.commandKeyFallback(synthCmdShiftC, in: main, unshiftedLayoutCharacters: { _ in nil }))
        XCTAssertEqual(receiver.calls, 1)

        // Non-Latin layout (e.g. Cyrillic "Ц" on physical 'c' keyCode 0x08) falls back to US layout.
        let nonLatinCmdShiftC = NSEvent.keyEvent(
            with: .keyDown, location: .zero, modifierFlags: [.command, .shift], timestamp: 0,
            windowNumber: 0, context: nil, characters: "Ц", charactersIgnoringModifiers: "Ц",
            isARepeat: false, keyCode: 0x08
        )!
        XCTAssertTrue(MainMenu.commandKeyFallback(nonLatinCmdShiftC, in: main, unshiftedLayoutCharacters: { _ in "ц" }))
        XCTAssertEqual(receiver.calls, 2)

        // Latin layout (e.g. QWERTZ 'z' on physical 'y' keyCode 0x10) must NOT remap to US 'y'.
        let qwertzCmdZ = NSEvent.keyEvent(
            with: .keyDown, location: .zero, modifierFlags: [.command], timestamp: 0,
            windowNumber: 0, context: nil, characters: "z", charactersIgnoringModifiers: "z",
            isARepeat: false, keyCode: 0x10
        )!
        XCTAssertFalse(MainMenu.commandKeyFallback(qwertzCmdZ, in: main, unshiftedLayoutCharacters: { _ in "z" }))
        XCTAssertEqual(receiver.calls, 2)

        // Globe/Fn modified letter must not trigger a non-function menu shortcut.
        let globeCmdShiftC = NSEvent.keyEvent(
            with: .keyDown, location: .zero, modifierFlags: [.command, .shift, .function], timestamp: 0,
            windowNumber: 0, context: nil, characters: "C", charactersIgnoringModifiers: "C",
            isARepeat: false, keyCode: 0x08
        )!
        XCTAssertFalse(MainMenu.commandKeyFallback(globeCmdShiftC, in: main, unshiftedLayoutCharacters: { _ in "c" }))
        XCTAssertEqual(receiver.calls, 2)

        // Disabled validation prevents dispatch.
        receiver.enabled = false
        XCTAssertFalse(MainMenu.commandKeyFallback(synthCmdShiftC, in: main, unshiftedLayoutCharacters: { _ in nil }))
        XCTAssertEqual(receiver.calls, 2)

        // Unbound ("none") shortcut does not dispatch.
        receiver.enabled = true
        copyMode.keyEquivalent = ""
        XCTAssertFalse(MainMenu.commandKeyFallback(synthCmdShiftC, in: main, unshiftedLayoutCharacters: { _ in nil }))
        XCTAssertEqual(receiver.calls, 2)
    }

    func testToggleDiffInspectorMenuActionAndShortcut() throws {
        _ = NSApplication.shared
        let main = MainMenu.build()
        let warnings = MainMenu.applyKeys([:], commands: [], in: main)
        XCTAssertEqual(warnings, [])

        let diffItem = try XCTUnwrap(MainMenu.item(forAction: "toggle_diff_inspector", in: main))
        XCTAssertEqual(diffItem.title, "Show Diff Inspector")
        XCTAssertEqual(diffItem.keyEquivalent, "g")
        XCTAssertEqual(diffItem.keyEquivalentModifierMask, [.command, .option])
        XCTAssertEqual(diffItem.action, #selector(AppDelegate.toggleDiffInspector(_:)))

        // Confirm no shortcut collision with find_previous (Cmd+Shift+G) or toggle_todo_inspector (Cmd+Opt+B).
        XCTAssertEqual(
            MainMenu.keyedItem("g", [.command, .option], in: main)?.identifier,
            MainMenu.actionIdentifier("toggle_diff_inspector")
        )
        XCTAssertEqual(
            MainMenu.keyedItem("g", [.command, .shift], in: main)?.identifier,
            MainMenu.actionIdentifier("find_previous")
        )
        XCTAssertEqual(
            MainMenu.keyedItem("b", [.command, .option], in: main)?.identifier,
            MainMenu.actionIdentifier("toggle_todo_inspector")
        )

        // Verify custom keybinding override works cleanly.
        let overrideWarnings = MainMenu.applyKeys(["cmd+ctrl+g": "toggle_diff_inspector"], commands: [], in: main)
        XCTAssertEqual(overrideWarnings, [])
        XCTAssertEqual(
            MainMenu.keyedItem("g", [.command, .control], in: main)?.identifier,
            MainMenu.actionIdentifier("toggle_diff_inspector")
        )
        MainMenu.applyKeys([:], commands: [], in: main)
    }

    func testInspectorMenuValidationReflectsActiveMode() throws {
        try XCTSkipIf(MTLCreateSystemDefaultDevice() == nil, "no Metal device")
        _ = try XCTUnwrap(MetalContext.shared, "Metal pipeline initialization failed")
        _ = NSApplication.shared

        let main = MainMenu.build()
        let todoItem = try XCTUnwrap(MainMenu.item(forAction: "toggle_todo_inspector", in: main))
        let diffItem = try XCTUnwrap(MainMenu.item(forAction: "toggle_diff_inspector", in: main))

        let p1 = PaneKey.local(9001)
        let tab = TabItem(root: .leaf(p1), focused: p1, zoomed: nil)
        let wc = SessionManager.shared.makeController(tabs: [tab], selectedIndex: 0, frame: NSRect(x: 0, y: 0, width: 1000, height: 640))
        defer {
            wc.keySequenceController.teardown()
            tab.content.detachAll()
            wc.close()
        }
        wc.window?.makeKeyAndOrderFront(nil)

        let delegate = AppDelegate()
        wc.setInspector(open: false, mode: nil)
        XCTAssertTrue(delegate.validateMenuItem(todoItem))
        XCTAssertTrue(delegate.validateMenuItem(diffItem))
        XCTAssertEqual(todoItem.title, "Show Todo Inspector")
        XCTAssertEqual(diffItem.title, "Show Diff Inspector")

        wc.toggleDiffInspector(nil)
        XCTAssertTrue(wc.isInspectorOpen)
        XCTAssertEqual(wc.inspectorMode, .diff)
        XCTAssertTrue(delegate.validateMenuItem(todoItem))
        XCTAssertTrue(delegate.validateMenuItem(diffItem))
        XCTAssertEqual(todoItem.title, "Show Todo Inspector")
        XCTAssertEqual(diffItem.title, "Hide Diff Inspector")

        wc.toggleTodoInspector(nil)
        XCTAssertTrue(wc.isInspectorOpen)
        XCTAssertEqual(wc.inspectorMode, .tasks)
        XCTAssertTrue(delegate.validateMenuItem(todoItem))
        XCTAssertTrue(delegate.validateMenuItem(diffItem))
        XCTAssertEqual(todoItem.title, "Hide Todo Inspector")
        XCTAssertEqual(diffItem.title, "Show Diff Inspector")

        wc.toggleTodoInspector(nil)
        XCTAssertFalse(wc.isInspectorOpen)
        XCTAssertTrue(delegate.validateMenuItem(todoItem))
        XCTAssertTrue(delegate.validateMenuItem(diffItem))
        XCTAssertEqual(todoItem.title, "Show Todo Inspector")
        XCTAssertEqual(diffItem.title, "Show Diff Inspector")
    }

    func testPerformableCopyForwardsCmdCWhenNoNativeSelection() throws {
        let app = NSApplication.shared
        let savedMenu = app.mainMenu
        defer { app.mainMenu = savedMenu }

        let main = MainMenu.build()
        _ = MainMenu.applyKeys([:], commands: [], in: main)
        app.mainMenu = main

        let copyItem = try XCTUnwrap(MainMenu.item(forAction: "copy", in: main))
        let win = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 320, height: 180),
            styleMask: [.titled],
            backing: .buffered,
            defer: false
        )
        let view = TerminalView(pane: .local(9042))
        view.frame = NSRect(x: 0, y: 0, width: 320, height: 180)
        win.contentView = view
        win.makeFirstResponder(view)
        defer { view.detach() }

        var sentKeys: [(kind: UInt32, code: UInt32, mods: UInt8, action: UInt8, text: String?)] = []
        view.keySenderForTesting = { _, kind, code, mods, action, text in
            sentKeys.append((kind, code, mods, action, text))
        }

        XCTAssertFalse(view.validateMenuItem(copyItem))

        let setModes: (UInt32) -> Void = { modes in
            view.accessibilitySnapshot.show(lines: ["prompt"], cols: 20)
            var modeInfo = view.accessibilitySnapshot.info
            modeInfo.modes = modes
            view.accessibilitySnapshot.applyTestFrame(info: modeInfo, cells: view.accessibilitySnapshot.cells)
        }

        let cmdC = try XCTUnwrap(NSEvent.keyEvent(
            with: .keyDown,
            location: .zero,
            modifierFlags: [.command],
            timestamp: 0,
            windowNumber: win.windowNumber,
            context: nil,
            characters: "c",
            charactersIgnoringModifiers: "c",
            isARepeat: false,
            keyCode: 0x08
        ))
        let cmdLeft = try XCTUnwrap(NSEvent.keyEvent(
            with: .keyDown,
            location: .zero,
            modifierFlags: [.command, .numericPad, .function],
            timestamp: 0,
            windowNumber: win.windowNumber,
            context: nil,
            characters: String(UnicodeScalar(NSLeftArrowFunctionKey)!),
            charactersIgnoringModifiers: String(UnicodeScalar(NSLeftArrowFunctionKey)!),
            isARepeat: false,
            keyCode: 0x7B
        ))

        setModes(0)
        XCTAssertFalse(view.performKeyEquivalent(with: cmdC))
        XCTAssertTrue(sentKeys.isEmpty)

        _ = MainMenu.applyKeys(["cmd+left": "copy"], commands: [], in: main)
        XCTAssertFalse(view.performKeyEquivalent(with: cmdLeft))
        XCTAssertTrue(sentKeys.isEmpty)

        _ = MainMenu.applyKeys([:], commands: [], in: main)
        let cmdF5 = try XCTUnwrap(NSEvent.keyEvent(
            with: .keyDown,
            location: .zero,
            modifierFlags: [.command, .function],
            timestamp: 0,
            windowNumber: win.windowNumber,
            context: nil,
            characters: String(UnicodeScalar(NSF5FunctionKey)!),
            charactersIgnoringModifiers: String(UnicodeScalar(NSF5FunctionKey)!),
            isARepeat: false,
            keyCode: 0x60
        ))
        view.keyDown(with: cmdF5)
        XCTAssertEqual(sentKeys.count, 1)
        XCTAssertEqual(sentKeys.first?.kind, KeyKind.named)
        XCTAssertEqual(sentKeys.first?.code, KeyMapping.named[0x60])
        XCTAssertEqual(sentKeys.first?.mods, KeyMods.superKey)

        sentKeys.removeAll()
        setModes(1 << 18)
        XCTAssertTrue(view.performKeyEquivalent(with: cmdC))
        XCTAssertEqual(sentKeys.count, 1)
        XCTAssertEqual(sentKeys.first?.kind, KeyKind.text)
        XCTAssertEqual(sentKeys.first?.code, UInt32(UnicodeScalar("c").value))
        XCTAssertEqual(sentKeys.first?.mods, KeyMods.superKey)
        XCTAssertEqual(sentKeys.first?.action, KeyActionCode.press)
        XCTAssertNil(sentKeys.first?.text)

        sentKeys.removeAll()
        let capsCmdC = try XCTUnwrap(NSEvent.keyEvent(
            with: .keyDown,
            location: .zero,
            modifierFlags: [.command, .capsLock],
            timestamp: 0,
            windowNumber: win.windowNumber,
            context: nil,
            characters: "C",
            charactersIgnoringModifiers: "C",
            isARepeat: false,
            keyCode: 0x08
        ))
        XCTAssertTrue(view.performKeyEquivalent(with: capsCmdC))
        XCTAssertEqual(sentKeys.count, 1)
        XCTAssertEqual(sentKeys.first?.code, UInt32(UnicodeScalar("c").value))
        XCTAssertEqual(sentKeys.first?.mods, KeyMods.superKey | KeyMods.capsLock)

        sentKeys.removeAll()
        _ = MainMenu.applyKeys(["cmd+c": "new_tab"], commands: [], in: main)
        XCTAssertFalse(view.performKeyEquivalent(with: cmdC))
        XCTAssertTrue(sentKeys.isEmpty)

        _ = MainMenu.applyKeys([:], commands: [], in: main)
        var hasSelection = true
        view.hasSelectionForTesting = { hasSelection }
        XCTAssertTrue(view.validateMenuItem(copyItem))
        XCTAssertFalse(view.performKeyEquivalent(with: cmdC))
        XCTAssertTrue(sentKeys.isEmpty)

        hasSelection = false
        view.copyModeEnterForTesting = { _ in CopyModeState(cursorRow: 0, cursorCol: 0, totalRows: 1) }
        view.copyModeExitForTesting = { _ in true }
        view.enterCopyMode(nil)
        XCTAssertTrue(view.isInCopyMode)
        XCTAssertFalse(view.performKeyEquivalent(with: cmdC))
        XCTAssertTrue(sentKeys.isEmpty)
        view.exitCopyModeSession()

        let nonLatinCmdC = try XCTUnwrap(NSEvent.keyEvent(
            with: .keyDown,
            location: .zero,
            modifierFlags: [.command],
            timestamp: 0,
            windowNumber: win.windowNumber,
            context: nil,
            characters: "с",
            charactersIgnoringModifiers: "с",
            isARepeat: false,
            keyCode: 0x08
        ))
        XCTAssertFalse(view.performKeyEquivalent(with: nonLatinCmdC))
        view.keyDown(with: nonLatinCmdC)
        XCTAssertEqual(sentKeys.count, 1)
        XCTAssertEqual(sentKeys.first?.mods, KeyMods.superKey)

        sentKeys.removeAll()
        var plainInputs: [String] = []
        view.plainInputSenderForTesting = { _, text in plainInputs.append(text) }
        _ = MainMenu.applyKeys(["cmd+left": "copy"], commands: [], in: main)
        XCTAssertTrue(view.performKeyEquivalent(with: cmdLeft))
        XCTAssertEqual(sentKeys.count, 1)
        XCTAssertEqual(sentKeys.first?.kind, KeyKind.named)
        XCTAssertEqual(sentKeys.first?.code, KeyMapping.named[0x7B])
        XCTAssertEqual(sentKeys.first?.mods, KeyMods.superKey)
        XCTAssertTrue(plainInputs.isEmpty)

        sentKeys.removeAll()
        _ = MainMenu.applyKeys([:], commands: [], in: main)
        setModes(1 << 19)
        XCTAssertTrue(view.performKeyEquivalent(with: cmdC))
        let cmdCUp = try XCTUnwrap(NSEvent.keyEvent(
            with: .keyUp,
            location: .zero,
            modifierFlags: [.command],
            timestamp: 0,
            windowNumber: win.windowNumber,
            context: nil,
            characters: "c",
            charactersIgnoringModifiers: "c",
            isARepeat: false,
            keyCode: 0x08
        ))
        view.keyUp(with: cmdCUp)
        XCTAssertEqual(sentKeys.count, 2)
        XCTAssertEqual(sentKeys[0].action, KeyActionCode.press)
        XCTAssertEqual(sentKeys[0].mods, KeyMods.superKey)
        XCTAssertEqual(sentKeys[1].action, KeyActionCode.release)
        XCTAssertEqual(sentKeys[1].code, UInt32(UnicodeScalar("c").value))
        XCTAssertEqual(sentKeys[1].mods, KeyMods.superKey)

        sentKeys.removeAll()
        let cmdKUp = try XCTUnwrap(NSEvent.keyEvent(
            with: .keyUp,
            location: .zero,
            modifierFlags: [.command],
            timestamp: 0,
            windowNumber: win.windowNumber,
            context: nil,
            characters: "k",
            charactersIgnoringModifiers: "k",
            isARepeat: false,
            keyCode: 0x28
        ))
        view.keyUp(with: cmdKUp)
        XCTAssertTrue(sentKeys.isEmpty)
    }
}
