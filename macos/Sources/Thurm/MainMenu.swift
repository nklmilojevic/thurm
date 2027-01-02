import AppKit

/// Standard AppKit Edit responder actions sent with a `nil` target so `NSWindow`,
/// `NSTextView`, SwiftUI text inputs, and `WKWebView` handle Undo/Redo via the responder chain.
@objc private protocol StandardEditActions {
    @objc func undo(_ sender: Any?)
    @objc func redo(_ sender: Any?)
}

/// Programmatic main menu (no nib). Actions are sent to the first responder, so they reach the
/// focused TerminalView, its TerminalWindowController or the AppDelegate.
@MainActor
enum MainMenu {
    // Function-key characters used as key equivalents.
    private static let upArrow = "\u{F700}"
    private static let downArrow = "\u{F701}"
    private static let leftArrow = "\u{F702}"
    private static let rightArrow = "\u{F703}"

    /// The Shell menu's Commands submenu: the config's `[[commands]]`, refilled on every load.
    static let commandsMenu = NSMenu(title: "Commands")
    private static var commandsItem: NSMenuItem?
    /// Built-in items whose key `applyKeys` changed, with the key they had.
    private static var changed: [(item: NSMenuItem, key: String, mods: NSEvent.ModifierFlags)] = []
    /// Hidden items `applyKeys` added to keep a built-in key working next to a bound one.
    private static var extraKeys: [NSMenuItem] = []
    /// Original built-in shortcut assigned in `MainMenu.item(...)` before AppKit mutates
    /// system-managed items (e.g. rewriting Toggle Full Screen `⌃⌘F` to `🌐F` / `.function`).
    private final class BuiltInShortcut: NSObject {
        let key: String
        let mods: NSEvent.ModifierFlags
        init(key: String, mods: NSEvent.ModifierFlags) {
            self.key = key
            self.mods = mods
        }
    }
    private static let builtInShortcuts = NSMapTable<NSMenuItem, BuiltInShortcut>.weakToStrongObjects()

    /// Applies `[keybindings]` and `[[commands]]` keys to the menus, from the built-in keys up, and
    /// returns warnings for what it cannot use. A binding gives its combination to one action
    /// (shown on its item; the key the item had keeps working) or, bound to "none", to nothing.
    /// A command's key comes before both: the first item with a key equivalent gets it, so the
    /// built-in one gives it up (and has it back once no command claims it).
    @discardableResult
    static func applyKeys(_ bindings: [String: String], commands: [UserCommand],
                          in main: NSMenu? = NSApp.mainMenu) -> [String] {
        for c in changed {
            c.item.keyEquivalent = c.key
            c.item.keyEquivalentModifierMask = c.mods
        }
        changed = []
        for extra in extraKeys { extra.menu?.removeItem(extra) }
        extraKeys = []
        var warnings: [String] = []
        if let main {
            let isKnownExternalAction: (String) -> Bool = { name in
                commands.contains(where: { $0.name == name }) || Extensions.shared.hasAction(name, on: localHost)
            }
            let isValidModeTarget: (String) -> Bool = { name in
                guard name.hasPrefix("mode:") else { return false }
                let modeName = String(name.dropFirst("mode:".count)).trimmingCharacters(in: .whitespaces)
                return modeName == "exit" || KeySequenceParser.isValidModeName(modeName)
            }
            for (spec, action) in bindings.sorted(by: { $0.key < $1.key }) {
                let name = action.trimmingCharacters(in: .whitespaces)
                if KeySequenceParser.splitSteps(spec).count > 1 {
                    guard let steps = KeySequenceParser.parse(spec) else {
                        warnings.append("keybindings: cannot read \"\(spec)\"")
                        continue
                    }
                    guard steps.first?.hasPrimaryModifierOrFunctionKey == true else {
                        warnings.append("keybindings: \"\(spec)\" requires cmd, ctrl, alt, or a function key")
                        continue
                    }
                    if name != "none",
                       !isValidModeTarget(name),
                       actionItem(name, in: main) == nil,
                       !isKnownExternalAction(name) {
                        warnings.append("keybindings: unknown action \"\(name)\"")
                    }
                    continue
                }
                guard let (key, mods) = keyEquivalent(spec) else {
                    warnings.append("keybindings: cannot read \"\(spec)\"")
                    continue
                }
                if let chord = KeySequenceParser.parseChord(spec), !chord.hasPrimaryModifierOrFunctionKey {
                    warnings.append("keybindings: \"\(spec)\" requires cmd, ctrl, alt, or a function key")
                    continue
                }
                var target: NSMenuItem?
                if name != "none" {
                    if name.hasPrefix("mode:") {
                        guard isValidModeTarget(name) else {
                            warnings.append("keybindings: unknown action \"\(name)\"")
                            continue
                        }
                    } else if let found = actionItem(name, in: main) {
                        target = found
                    } else if !isKnownExternalAction(name) {
                        // A typo, or a blank, leaves the combination's default alone.
                        warnings.append("keybindings: unknown action \"\(name)\"")
                        continue
                    } // Valid external/command/Lua action without a static menu item: still displace any colliding menu shortcut below.
                }
                displace(chord(key, mods), in: main)
                if let target { bind(target, key, mods) }
            }
        }
        commandsMenu.removeAllItems()
        // Hidden entries (a key and no title) go in the menu that holds Commands, which stays
        // visible: in a hidden menu AppKit would not find their keys.
        let host = commandsItem?.menu ?? main?.items.first(where: { $0.submenu != nil })?.submenu
        var submenus: [String: NSMenu] = [:]
        for command in commands {
            let (key, mods): (String, NSEvent.ModifierFlags)
            if !command.key.isEmpty,
               let chord = KeySequenceParser.parseChord(command.key),
               !chord.hasPrimaryModifierOrFunctionKey {
                warnings.append("commands: \"\(command.key)\" requires cmd, ctrl, alt, or a function key")
                (key, mods) = ("", [])
            } else {
                (key, mods) = keyEquivalent(command.key) ?? ("", [])
            }
            if !key.isEmpty, let main { displace(chord(key, mods), in: main) }
            let entry = item(command.displayTitle, #selector(AppDelegate.runUserCommand(_:)), key, mods)
            let searchExtras = command.searchExtras
            if command.args != nil || !searchExtras.isEmpty || command.host != nil {
                var meta: [String: String] = ["name": command.name]
                if let args = command.args { meta["args"] = args }
                if !searchExtras.isEmpty { meta["search"] = searchExtras }
                if let targetHost = command.host { meta["host"] = targetHost }
                entry.representedObject = meta
            } else {
                entry.representedObject = command.name
            }
            if command.hidden {
                entry.isHidden = true
                entry.allowsKeyEquivalentWhenHidden = true
            }
            let category = command.category == "Commands" ? "" : command.category
            if command.hidden {
                guard let host else { continue }
                host.addItem(entry)
                extraKeys.append(entry)
            } else if category.isEmpty {
                commandsMenu.addItem(entry)
            } else if let sub = submenus[category] {
                sub.addItem(entry)
            } else {
                let sub = NSMenu(title: category)
                sub.addItem(entry)
                submenus[category] = sub
                let holder = NSMenuItem(title: category, action: nil, keyEquivalent: "")
                holder.submenu = sub
                commandsMenu.addItem(holder)
            }
        }
        commandsItem?.isHidden = !commands.contains { !$0.hidden }
        return warnings
    }

    /// The `[keybindings]` name of an item's identifier.
    static func actionName(_ id: NSUserInterfaceItemIdentifier?) -> String? {
        guard let raw = id?.rawValue, raw.hasPrefix("thurm.action.") else { return nil }
        let name = String(raw.dropFirst("thurm.action.".count))
        return name.isEmpty ? nil : name
    }

    /// The main menu's item of a `[keybindings]` action name.
    static func item(forAction name: String, in main: NSMenu? = NSApp.mainMenu) -> NSMenuItem? {
        main.flatMap { actionItem(name, in: $0) }
    }

    /// Collects every visible menu action with its original built-in shortcut (undoing `applyKeys`
    /// overrides via `changed`), for the 3-layer Settings inspector.
    static func defaultBindings(in main: NSMenu? = NSApp.mainMenu) -> [(action: String, title: String, category: String, spec: String)] {
        guard let main else { return [] }
        var out: [(action: String, title: String, category: String, spec: String)] = []
        var seen = Set<String>()

        func walk(_ menu: NSMenu, category: String) {
            for item in menu.items {
                if let sub = item.submenu, sub !== commandsMenu {
                    walk(sub, category: category.isEmpty ? item.title : category)
                    continue
                }
                guard !item.isHidden,
                      let name = actionName(item.identifier),
                      seen.insert(name).inserted
                else { continue }
                let builtIn = builtInShortcuts.object(forKey: item)
                let orig = changed.first(where: { $0.item === item })
                let key = builtIn?.key ?? orig?.key ?? item.keyEquivalent
                let mods = builtIn?.mods ?? orig?.mods ?? item.keyEquivalentModifierMask
                let spec = specString(key: key, mods: mods) ?? ""
                out.append((action: name, title: item.title, category: category, spec: spec))
            }
        }

        for top in main.items {
            if let sub = top.submenu {
                walk(sub, category: top.title.isEmpty ? "Thurm" : top.title)
            }
        }
        return out
    }

    /// Converts an AppKit `(keyEquivalent, modifierMask)` back into a canonical `[keybindings]` chord.
    static func specString(key: String, mods: NSEvent.ModifierFlags) -> String? {
        guard !key.isEmpty else { return nil }
        var km = KeyModifiers(flags: mods)
        let lowerKey: String
        if key.count == 1, key != key.lowercased() {
            km.insert(.shift)
            lowerKey = key.lowercased()
        } else {
            lowerKey = key
        }
        let reverseNamed: [String: String] = [
            "+": "plus", "-": "minus", "=": "equal", ",": "comma", ".": "period", "/": "slash",
            "\\": "backslash", ";": "semicolon", "'": "quote", "`": "grave",
            "[": "left_bracket", "]": "right_bracket", ">": "greater", "\r": "enter", "\u{1b}": "esc",
            " ": "space", "\t": "tab", "\u{8}": "backspace",
            String(UnicodeScalar(NSDeleteFunctionKey)!): "delete",
            leftArrow: "left", rightArrow: "right", upArrow: "up", downArrow: "down",
            String(UnicodeScalar(NSPageUpFunctionKey)!): "page_up",
            String(UnicodeScalar(NSPageDownFunctionKey)!): "page_down",
            String(UnicodeScalar(NSHomeFunctionKey)!): "home",
            String(UnicodeScalar(NSEndFunctionKey)!): "end",
        ]
        let isFunctionKeyScalar: Bool
        let keyName: String
        if let mapped = reverseNamed[lowerKey] {
            keyName = mapped
            isFunctionKeyScalar = lowerKey == leftArrow || lowerKey == rightArrow
                || lowerKey == upArrow || lowerKey == downArrow
                || lowerKey == String(UnicodeScalar(NSDeleteFunctionKey)!)
                || lowerKey == String(UnicodeScalar(NSPageUpFunctionKey)!)
                || lowerKey == String(UnicodeScalar(NSPageDownFunctionKey)!)
                || lowerKey == String(UnicodeScalar(NSHomeFunctionKey)!)
                || lowerKey == String(UnicodeScalar(NSEndFunctionKey)!)
        } else if let scalar = lowerKey.unicodeScalars.first,
                  lowerKey.unicodeScalars.count == 1,
                  Int(scalar.value) >= NSF1FunctionKey,
                  Int(scalar.value) < NSF1FunctionKey + 35 {
            keyName = "f\(Int(scalar.value) - NSF1FunctionKey + 1)"
            isFunctionKeyScalar = true
        } else {
            keyName = lowerKey
            isFunctionKeyScalar = false
        }
        // AppKit rewrites system items like Toggle Full Screen to Globe+F (`key="f"`, `mods=[.function]`).
        // `KeyModifiers` does not represent `.function`, so stripping it would produce bare `"f"`.
        if mods.contains(.function) && !isFunctionKeyScalar {
            return nil
        }
        let result = KeyChord(mods: km, key: keyName)
        guard result.hasPrimaryModifierOrFunctionKey else { return nil }
        return result.canonical
    }

    /// The identifier of a `[keybindings]` action's item. Namespaced: AppKit names an item
    /// without one after its selector ("checkForUpdates:").
    static func actionIdentifier(_ name: String) -> NSUserInterfaceItemIdentifier {
        NSUserInterfaceItemIdentifier("thurm.action." + name)
    }

    /// The item of a `[keybindings]` action name, a visible one before a hidden alias.
    private static func actionItem(_ name: String, in menu: NSMenu) -> NSMenuItem? {
        actionItem(actionIdentifier(name), in: menu)
    }

    private static func actionItem(_ id: NSUserInterfaceItemIdentifier, in menu: NSMenu) -> NSMenuItem? {
        var hidden: NSMenuItem?
        for item in menu.items {
            if let sub = item.submenu, sub !== commandsMenu, let found = actionItem(id, in: sub) {
                if !found.isHidden { return found }
                hidden = hidden ?? found
            }
            if item.identifier == id {
                if !item.isHidden { return item }
                hidden = hidden ?? item
            }
        }
        return hidden
    }

    /// Shows `key` on `item`; a hidden copy right after it keeps the key it had.
    private static func bind(_ item: NSMenuItem, _ key: String, _ mods: NSEvent.ModifierFlags) {
        if !item.keyEquivalent.isEmpty, let menu = item.menu {
            let extra = NSMenuItem(title: item.title, action: item.action, keyEquivalent: item.keyEquivalent)
            extra.keyEquivalentModifierMask = item.keyEquivalentModifierMask
            extra.target = item.target
            extra.tag = item.tag
            extra.representedObject = item.representedObject
            extra.identifier = item.identifier
            extra.isHidden = true
            extra.allowsKeyEquivalentWhenHidden = true
            menu.insertItem(extra, at: menu.index(of: item) + 1)
            extraKeys.append(extra)
        }
        setKey(item, key, mods)
    }

    /// Changes an item's key, remembering the first one it had for the next `applyKeys`.
    private static func setKey(_ item: NSMenuItem, _ key: String, _ mods: NSEvent.ModifierFlags) {
        if !changed.contains(where: { $0.item === item }) {
            changed.append((item, item.keyEquivalent, item.keyEquivalentModifierMask))
        }
        item.keyEquivalent = key
        item.keyEquivalentModifierMask = key.isEmpty ? [] : mods
    }

    /// Takes the key equivalent `target` off every item under `menu` that has it.
    private static func displace(_ target: String, in menu: NSMenu) {
        for item in menu.items {
            if let sub = item.submenu, sub !== commandsMenu { displace(target, in: sub) }
            if !item.keyEquivalent.isEmpty,
               chord(item.keyEquivalent, item.keyEquivalentModifierMask) == target {
                setKey(item, "", [])
            }
        }
    }

    /// The digit each key types by position, on the digit row and the keypad (0x5A is F20, not a
    /// digit). Layouts that need Shift for digits, like AZERTY, still send these keys' codes.
    static let digitKeys: [UInt16: String] = {
        var digits: [UInt16: String] = [:]
        for (code, char) in KeyMapping.usLayout where ("0"..."9").contains(char) {
            digits[code] = String(char)
        }
        let keypad: [UInt16: String] = [
            0x52: "0", 0x53: "1", 0x54: "2", 0x55: "3", 0x56: "4", 0x57: "5", 0x58: "6", 0x59: "7",
            0x5B: "8", 0x5C: "9",
        ]
        return digits.merging(keypad) { digit, _ in digit }
    }()

    /// A ⌘+digit the menu did not match, by key position: on AZERTY ⌘1 types "&", so the menu
    /// finds nothing. Fires the item that holds ⌘+that digit, the way the menu would, and returns
    /// true; false when no enabled item has it (a `[keybindings]` "none" leaves it unbound).
    static func physicalFallback(_ event: NSEvent) -> Bool {
        guard event.type == .keyDown,
              event.modifierFlags.intersection([.command, .shift, .control, .option]) == [.command],
              let digit = digitKeys[event.keyCode],
              let item = keyedItem(digit, [.command], in: NSApp.mainMenu),
              let action = item.action,
              let target = NSApp.target(forAction: action, to: item.target, from: item),
              enabled(item, target: target)
        else { return false }
        NSApp.sendAction(action, to: target, from: item)
        return true
    }

    /// Fallback for Command-modified menu shortcuts that AppKit's `NSMenu.performKeyEquivalent`
    /// missed (for example Shift-modified letters on synthetic / Screen Sharing events or
    /// non-Latin keyboard layouts). Invoked only from `keyDown` after the menu already passed on
    /// the event, and honors `[keybindings]` overrides (including `"none"`) and menu validation.
    static func commandKeyFallback(
        _ event: NSEvent,
        in menu: NSMenu? = NSApp.mainMenu,
        unshiftedLayoutCharacters: ((NSEvent) -> String?)? = nil
    ) -> Bool {
        guard event.type == .keyDown else { return false }
        let mods = event.modifierFlags.intersection([.command, .shift, .control, .option])
        guard mods.contains(.command) else { return false }
        if event.modifierFlags.contains(.function), fallbackNamedKeys[event.keyCode] == nil {
            return false
        }
        guard let key = fallbackMenuKey(for: event, unshiftedLayoutCharacters: unshiftedLayoutCharacters),
              let item = keyedItem(key, mods, in: menu),
              !item.isHidden || item.allowsKeyEquivalentWhenHidden,
              let action = item.action,
              let target = NSApp.target(forAction: action, to: item.target, from: item),
              enabled(item, target: target)
        else { return false }
        NSApp.sendAction(action, to: target, from: item)
        return true
    }

    private static func fallbackMenuKey(
        for event: NSEvent,
        unshiftedLayoutCharacters: ((NSEvent) -> String?)? = nil
    ) -> String? {
        if let named = fallbackNamedKeys[event.keyCode] {
            return named
        }
        let rawLayout = unshiftedLayoutCharacters?(event) ?? event.characters(byApplyingModifiers: [])
        let layoutText = (rawLayout?.isEmpty == false ? rawLayout : nil) ?? event.charactersIgnoringModifiers
        if let lower = layoutText?.lowercased(),
           lower.unicodeScalars.count == 1,
           let scalar = lower.unicodeScalars.first,
           (scalar.value >= 0x21 && scalar.value <= 0x7E) || (scalar.value >= 0x00C0 && scalar.value <= 0x024F) {
            return lower
        }
        if let ch = KeyMapping.usLayout[event.keyCode] {
            return String(ch)
        }
        return nil
    }

    private static let fallbackNamedKeys: [UInt16: String] = [
        0x24: "\r", 0x4C: "\r", // Return, keypad Enter
        0x30: "\t",             // Tab
        0x31: " ",              // Space
        0x33: "\u{8}",          // Backspace
        0x35: "\u{1b}",         // Escape
        0x75: String(UnicodeScalar(NSDeleteFunctionKey)!),
        0x7B: leftArrow, 0x7C: rightArrow, 0x7D: downArrow, 0x7E: upArrow,
        0x73: String(UnicodeScalar(NSHomeFunctionKey)!),
        0x77: String(UnicodeScalar(NSEndFunctionKey)!),
        0x74: String(UnicodeScalar(NSPageUpFunctionKey)!),
        0x79: String(UnicodeScalar(NSPageDownFunctionKey)!),
    ]

    /// Whether the menu would enable `item` with this target: its validation decides, as when the
    /// menu matches the key itself, so a disabled action stays disabled.
    static func enabled(_ item: NSMenuItem, target: Any) -> Bool {
        guard item.menu?.autoenablesItems ?? true else { return item.isEnabled }
        if let validator = target as? NSMenuItemValidation { return validator.validateMenuItem(item) }
        if let validator = target as? NSUserInterfaceValidations { return validator.validateUserInterfaceItem(item) }
        return true
    }

    static func matchesAction(
        _ action: Selector,
        event: NSEvent,
        in menu: NSMenu? = NSApp.mainMenu
    ) -> Bool {
        guard event.type == .keyDown,
              let chars = event.charactersIgnoringModifiers,
              !chars.isEmpty
        else { return false }
        let mods = event.modifierFlags.intersection([.command, .shift, .option, .control])
        if event.modifierFlags.contains(.function), fallbackNamedKeys[event.keyCode] == nil {
            return false
        }
        return keyedItem(chars, mods, in: menu)?.action == action
    }

    /// The first item under `menu` with this key equivalent, hidden copies included.
    static func keyedItem(_ key: String, _ mods: NSEvent.ModifierFlags, in menu: NSMenu?) -> NSMenuItem? {
        guard let menu else { return nil }
        let wanted = explicitChord(key, mods)
        for item in menu.items {
            if item.isHidden && !item.allowsKeyEquivalentWhenHidden { continue }
            if let sub = item.submenu {
                if sub === NSApp.servicesMenu || item.title == "Services" { continue }
                if let found = keyedItem(key, mods, in: sub) { return found }
            }
            if !item.keyEquivalent.isEmpty,
               chord(item.keyEquivalent, item.keyEquivalentModifierMask) == wanted {
                return item
            }
        }
        return nil
    }

    private static func explicitChord(_ key: String, _ mods: NSEvent.ModifierFlags) -> String {
        let m = mods.intersection([.command, .shift, .option, .control])
        return "\(m.rawValue)+\(key.lowercased())"
    }

    /// A key equivalent in one spelling: an uppercase letter is the lowercase one with Shift.
    private static func chord(_ key: String, _ mods: NSEvent.ModifierFlags) -> String {
        var m = mods.intersection([.command, .shift, .option, .control])
        if key != key.lowercased() { m.insert(.shift) }
        return "\(m.rawValue)+\(key.lowercased())"
    }

    /// One spelling for every way of writing the same chord ("CMD+T", "cmd+t"); nil for one
    /// a menu cannot show.
    static func normalizedChord(_ spec: String) -> String? {
        keyEquivalent(spec).map { chord($0.0, $0.1) }
    }

    /// A `[keybindings]` chord ("cmd+shift+l", "ctrl+alt+f5") as a menu key equivalent; nil for
    /// one a menu cannot show.
    static func keyEquivalent(_ chord: String) -> (String, NSEvent.ModifierFlags)? {
        let spec = chord.trimmingCharacters(in: .whitespaces).lowercased()
        var parts = spec.split(separator: "+").map { $0.trimmingCharacters(in: .whitespaces) }
        // "cmd++" is the plus key.
        if spec.hasSuffix("++") { parts.append("plus") }
        guard let key = parts.popLast(), !key.isEmpty else { return nil }
        var mods: NSEvent.ModifierFlags = []
        for m in parts {
            switch m {
            case "cmd", "command", "super": mods.insert(.command)
            case "ctrl", "control": mods.insert(.control)
            case "alt", "opt", "option": mods.insert(.option)
            case "shift": mods.insert(.shift)
            default: return nil
            }
        }
        let function = { (code: Int) in String(UnicodeScalar(UInt32(code))!) }
        let named: [String: String] = [
            "plus": "+", "minus": "-", "equal": "=", "comma": ",", "period": ".", "slash": "/",
            "backslash": "\\", "semicolon": ";", "quote": "'", "grave": "`", "backtick": "`",
            "left_bracket": "[", "right_bracket": "]", ">": ">", "greater": ">", "enter": "\r", "return": "\r",
            "esc": "\u{1b}", "escape": "\u{1b}", "space": " ", "tab": "\t", "backspace": "\u{8}",
            "delete": function(NSDeleteFunctionKey), "left": leftArrow, "right": rightArrow,
            "up": upArrow, "down": downArrow, "pageup": function(NSPageUpFunctionKey),
            "page_up": function(NSPageUpFunctionKey), "pagedown": function(NSPageDownFunctionKey),
            "page_down": function(NSPageDownFunctionKey), "home": function(NSHomeFunctionKey),
            "end": function(NSEndFunctionKey),
        ]
        if let k = named[key] { return (k, mods) }
        if key.count > 1, key.hasPrefix("f"), let n = Int(key.dropFirst()), (1...35).contains(n) {
            return (function(NSF1FunctionKey + n - 1), mods)
        }
        return key.count == 1 ? (key, mods) : nil
    }

    static func build() -> NSMenu {
        let main = NSMenu(title: "Main Menu")
        main.addItem(container(appMenu()))
        main.addItem(container(shellMenu()))
        main.addItem(container(editMenu()))
        main.addItem(container(viewMenu()))
        let window = windowMenu()
        main.addItem(container(window))
        let help = helpMenu()
        main.addItem(container(help))
        NSApp.windowsMenu = window
        NSApp.helpMenu = help
        return main
    }

    private static func container(_ menu: NSMenu) -> NSMenuItem {
        let item = NSMenuItem(title: menu.title, action: nil, keyEquivalent: "")
        item.submenu = menu
        return item
    }

    /// `name` is the item's `[keybindings]` action name.
    private static func item(_ title: String, _ action: Selector?, _ key: String = "",
                             _ modifiers: NSEvent.ModifierFlags = [.command], tag: Int = 0,
                             name: String? = nil) -> NSMenuItem {
        let item = NSMenuItem(title: title, action: action, keyEquivalent: key)
        let effectiveMods: NSEvent.ModifierFlags = key.isEmpty ? [] : modifiers
        item.keyEquivalentModifierMask = effectiveMods
        item.tag = tag
        item.identifier = name.map(actionIdentifier)
        if name != nil {
            builtInShortcuts.setObject(BuiltInShortcut(key: key, mods: effectiveMods), forKey: item)
        }
        return item
    }

    // MARK: Menus

    private static func appMenu() -> NSMenu {
        let menu = NSMenu(title: "Thurm")
        menu.addItem(item("About Thurm", #selector(NSApplication.orderFrontStandardAboutPanel(_:)), name: "about"))
        for updates in Updater.shared.menuItems() { menu.addItem(updates) }
        menu.addItem(.separator())
        menu.addItem(item("Settings…", #selector(AppDelegate.showSettings(_:)), ",", name: "open_config"))
        menu.addItem(item("Reload Configuration", #selector(AppDelegate.reloadConfig(_:)), ",", [.command, .shift],
                          name: "reload_config"))
        menu.addItem(item("Remotes…", #selector(AppDelegate.showRemotes(_:)), name: "remotes"))
        let integrations = NSMenu(title: "Integrations")
        integrations.delegate = Integrations.shared
        let integrationsItem = item("Integrations", nil)
        integrationsItem.submenu = integrations
        menu.addItem(integrationsItem)
        menu.addItem(.separator())
        menu.addItem(item("Secure Keyboard Entry", #selector(AppDelegate.toggleSecureInput(_:)), "i",
                          [.command, .option], name: "secure_keyboard_entry"))
        menu.addItem(.separator())
        let services = NSMenu(title: "Services")
        let servicesItem = item("Services", nil)
        servicesItem.submenu = services
        NSApp.servicesMenu = services
        menu.addItem(servicesItem)
        menu.addItem(.separator())
        menu.addItem(item("Hide Thurm", #selector(NSApplication.hide(_:)), "h", name: "hide"))
        menu.addItem(item("Hide Others", #selector(NSApplication.hideOtherApplications(_:)), "h", [.command, .option],
                          name: "hide_others"))
        menu.addItem(item("Show All", #selector(NSApplication.unhideAllApplications(_:)), name: "show_all"))
        menu.addItem(.separator())
        menu.addItem(item("Quit Thurm", #selector(NSApplication.terminate(_:)), "q", name: "quit"))
        return menu
    }

    private static func shellMenu() -> NSMenu {
        let menu = NSMenu(title: "Shell")
        menu.addItem(item("New Tab", #selector(AppDelegate.newTab(_:)), "t", name: "new_tab"))
        menu.addItem(item("New Workspace", #selector(AppDelegate.newWorkspace(_:)), "n", name: "new_workspace"))
        // ⇧⌘N, its shortcut before Thurm had one window.
        let alias = item("New Workspace", #selector(AppDelegate.newWorkspace(_:)), "n", [.command, .shift],
                         name: "new_workspace")
        alias.isHidden = true
        alias.allowsKeyEquivalentWhenHidden = true
        menu.addItem(alias)
        menu.addItem(item("New Agent Task…", #selector(AppDelegate.newAgentTask(_:)), "k", [.command, .shift],
                          name: "new_agent_task"))
        menu.addItem(item("Compare Agents in Arena…", #selector(AppDelegate.compareAgentsInArena(_:)),
                          name: "compare_arena"))
        menu.addItem(item("Switch Workspace…", #selector(AppDelegate.switchWorkspace(_:)), "o", [.command, .shift],
                          name: "switch_workspace"))
        menu.addItem(item("Switch to Agent…", #selector(AppDelegate.switchAgent(_:)), "a", [.command, .shift],
                          name: "switch_agent"))
        menu.addItem(item("Agent Attention Inbox…", #selector(AppDelegate.showAgentAttentionInbox(_:)), "i",
                          [.command, .shift], name: "agent_attention_inbox"))
        menu.addItem(item("Peek Next Waiting Agent", #selector(AppDelegate.peekNextWaitingAgent(_:)), "u",
                          [.command, .shift], name: "peek_next_waiting_agent"))
        menu.addItem(item("Go to Anything…", #selector(AppDelegate.goToAnything(_:)), "p",
                          name: "go_to_anything"))
        menu.addItem(item("Agent Wall", #selector(TerminalWindowController.toggleAgentWall(_:)), "a",
                          [.command, .control], name: "agent_wall"))
        menu.addItem(item("Rename Workspace…", #selector(AppDelegate.renameWorkspace(_:)), name: "rename_workspace"))
        menu.addItem(item("Close Workspace…", #selector(AppDelegate.closeWorkspace(_:)), name: "close_workspace"))
        menu.addItem(.separator())
        menu.addItem(item("Split Right", #selector(TerminalWindowController.splitRight(_:)), "d", name: "split_right"))
        menu.addItem(item("Split Down", #selector(TerminalWindowController.splitDown(_:)), "d", [.command, .shift],
                          name: "split_down"))
        menu.addItem(item("New Browser Preview…", #selector(AppDelegate.newBrowserPreview(_:)), "b",
                          [.command, .shift], name: "new_browser"))
        menu.addItem(item("Pick Browser Element", #selector(TerminalWindowController.pickBrowserElement(_:)),
                          name: "browser_pick_element"))
        menu.addItem(item("Hide Browser Address Bar", #selector(TerminalWindowController.toggleBrowserAddressBar(_:)),
                          name: "browser_toggle_address_bar"))
        menu.addItem(item("Copy Pane ID", #selector(TerminalWindowController.copyPaneID(_:)), name: "copy_pane_id"))
        menu.addItem(item("Copy Session Link", #selector(TerminalWindowController.copySessionLink(_:)),
                          name: "copy_session_link"))
        menu.addItem(item("Export Session Replay…", #selector(TerminalView.exportSessionReplay(_:)), name: "export_replay"))
        menu.addItem(.separator())
        menu.addItem(item("Command Palette…", #selector(AppDelegate.showCommandPalette(_:)), "p", [.command, .shift],
                          name: "command_palette"))
        menu.addItem(item("Processes & Ports…", #selector(AppDelegate.showProcesses(_:)), name: "processes"))
        menu.addItem(item("Forward Port…", #selector(AppDelegate.forwardPort(_:)), name: "forward_port"))
        menu.addItem(item("Close Port Forward…", #selector(AppDelegate.closePortForward(_:)), name: "close_port_forward"))
        let commands = item("Commands", nil)
        commands.submenu = commandsMenu
        commands.isHidden = commandsMenu.items.isEmpty
        commandsItem = commands
        menu.addItem(commands)
        menu.addItem(.separator())
        menu.addItem(item("Close Pane", #selector(AppDelegate.closeCurrent(_:)), "w", name: "close_pane"))
        menu.addItem(item("Close Tab", #selector(NSWindow.performClose(_:)), "w", [.command, .shift],
                          name: "close_tab"))
        menu.addItem(item("Undo Close", #selector(AppDelegate.undoClose(_:)), "t", [.command, .shift],
                          name: "undo_close"))
        return menu
    }

    private static func editMenu() -> NSMenu {
        let menu = NSMenu(title: "Edit")
        menu.addItem(item("Undo", #selector(StandardEditActions.undo(_:)), "z"))
        menu.addItem(item("Redo", #selector(StandardEditActions.redo(_:)), "z", [.command, .shift]))
        menu.addItem(.separator())
        menu.addItem(item("Cut", #selector(NSText.cut(_:)), "x"))
        menu.addItem(item("Copy", #selector(TerminalView.copy(_:)), "c", name: "copy"))
        menu.addItem(item("Enter Copy Mode", #selector(TerminalView.enterCopyMode(_:)), "c", [.command, .shift],
                          name: "enter_copy_mode"))
        menu.addItem(item("Paste", #selector(TerminalView.paste(_:)), "v", name: "paste"))
        menu.addItem(item("Insert Path…", #selector(TerminalView.insertPath(_:)), "p", [.command, .option],
                          name: "insert_path"))
        menu.addItem(item("Insert Files…", #selector(TerminalView.insertFiles(_:)), name: "insert_files"))
        menu.addItem(item("Insert Photos…", #selector(TerminalView.insertPhotos(_:)), name: "insert_photos"))
        menu.addItem(item("Select All", #selector(TerminalView.selectAll(_:)), "a", name: "select_all"))
        menu.addItem(.separator())
        menu.addItem(item("Clear Screen", #selector(TerminalView.clearScreen(_:)), "k", name: "clear_screen"))
        menu.addItem(item("Clear Scrollback", #selector(TerminalView.clearScrollback(_:)), "k", [.command, .option],
                          name: "clear_scrollback"))
        menu.addItem(item("Explain Last Command", #selector(TerminalView.explainLastCommand(_:)), name: "explain"))
        menu.addItem(.separator())
        menu.addItem(item("Jump to Previous Command Block", #selector(TerminalView.jumpPreviousCommandBlock(_:)),
                          upArrow, [.command, .shift], name: "previous_command_block"))
        menu.addItem(item("Jump to Next Command Block", #selector(TerminalView.jumpNextCommandBlock(_:)),
                          downArrow, [.command, .shift], name: "next_command_block"))
        menu.addItem(item("Copy Command Output", #selector(TerminalView.copyTargetedCommandOutput(_:)),
                          "y", [.command, .shift], name: "copy_command_output"))
        menu.addItem(item("Fold/Unfold Command Block", #selector(TerminalView.toggleFoldTargetedCommandBlock(_:)),
                          "l", [.command, .shift], name: "toggle_fold_command_block"))
        menu.addItem(item("Pin Command Output", #selector(TerminalView.pinTargetedCommandOutput(_:)),
                          "y", [.command, .option], name: "pin_command_output"))
        menu.addItem(item("Send Failure to Agent…", #selector(TerminalView.sendTargetedFailureToAgent(_:)),
                          "e", [.command, .shift], name: "send_failure_to_agent"))
        menu.addItem(.separator())
        menu.addItem(item("Find…", #selector(TerminalWindowController.showFind(_:)), "f", name: "find"))
        menu.addItem(item("Find Next", #selector(TerminalWindowController.findNext(_:)), "g", name: "find_next"))
        menu.addItem(item("Find Previous", #selector(TerminalWindowController.findPrevious(_:)), "g",
                          [.command, .shift], name: "find_previous"))
        return menu
    }

    private static func viewMenu() -> NSMenu {
        let menu = NSMenu(title: "View")
        menu.delegate = FloatTabMenu.shared
        menu.addItem(item("Increase Font Size", #selector(AppDelegate.increaseFontSize(_:)), "=",
                          name: "increase_font_size"))
        let plus = item("Increase Font Size", #selector(AppDelegate.increaseFontSize(_:)), "+",
                        name: "increase_font_size")
        plus.isHidden = true
        plus.allowsKeyEquivalentWhenHidden = true
        menu.addItem(plus)
        menu.addItem(item("Decrease Font Size", #selector(AppDelegate.decreaseFontSize(_:)), "-",
                          name: "decrease_font_size"))
        menu.addItem(item("Reset Font Size", #selector(AppDelegate.resetFontSize(_:)), "0", name: "reset_font_size"))
        menu.addItem(.separator())
        menu.addItem(item("Tabs in Sidebar", #selector(AppDelegate.toggleSidebarTabs(_:)), "s", [.command, .control],
                          name: "toggle_tab_style"))
        menu.addItem(item("Group Tabs by Repository", #selector(AppDelegate.toggleSidebarGroupByRepo(_:)),
                          name: "toggle_sidebar_group_by_repo"))
        menu.addItem(item("Tabs from All Workspaces", #selector(AppDelegate.toggleSidebarAllWorkspaces(_:)),
                          name: "toggle_sidebar_all_workspaces"))
        menu.addItem(item("Tabs by Host", #selector(AppDelegate.toggleSidebarByHost(_:)),
                          name: "toggle_sidebar_by_host"))
        menu.addItem(item("Only Active Tabs", #selector(AppDelegate.toggleSidebarActiveOnly(_:)),
                          name: "toggle_sidebar_active_only"))
        // The actions of the agents panel the active tabs replaced, so their bindings still work.
        for name in ["toggle_sidebar_agents", "toggle_sidebar_agents_collapsed"] {
            let alias = item("Only Active Tabs", #selector(AppDelegate.toggleSidebarActiveOnly(_:)), name: name)
            alias.isHidden = true
            alias.allowsKeyEquivalentWhenHidden = true
            menu.addItem(alias)
        }
        menu.addItem(item("Compact Tabs", #selector(AppDelegate.toggleSidebarCompact(_:)),
                          name: "toggle_sidebar_compact"))
        let usage = NSMenu(title: "Usage Limits in Sidebar")
        usage.addItem(item("Claude Code", #selector(AppDelegate.toggleSidebarUsageClaude(_:)),
                           name: "toggle_sidebar_usage_claude"))
        usage.addItem(item("Codex", #selector(AppDelegate.toggleSidebarUsageCodex(_:)),
                           name: "toggle_sidebar_usage_codex"))
        usage.addItem(item("Antigravity", #selector(AppDelegate.toggleSidebarUsageAgy(_:)),
                           name: "toggle_sidebar_usage_agy"))
        let usageItem = item("Usage Limits in Sidebar", nil)
        usageItem.submenu = usage
        menu.addItem(usageItem)
        menu.addItem(item("Hide Sidebar", #selector(AppDelegate.toggleTabSidebar(_:)), "b", name: "toggle_sidebar"))
        menu.addItem(item("Show Todo Inspector", #selector(AppDelegate.toggleTodoInspector(_:)), "b",
                          [.command, .option], name: "toggle_todo_inspector"))
        menu.addItem(item("Show Agent Chat", #selector(TerminalWindowController.togglePaneChat(_:)), "m",
                          [.command, .shift], name: "toggle_pane_chat"))
        menu.addItem(item("Show Terminal Drawer", #selector(TerminalWindowController.toggleChatTerminalDrawer(_:)), "j",
                          [.command], name: "toggle_chat_terminal_drawer"))
        menu.addItem(item("Show Diff Inspector", #selector(AppDelegate.toggleDiffInspector(_:)), "g",
                          [.command, .option], name: "toggle_diff_inspector"))
        let theme = NSMenu(title: "Theme")
        theme.delegate = ThemeMenu.shared
        let themeItem = item("Theme", nil)
        themeItem.submenu = theme
        menu.addItem(themeItem)
        menu.addItem(.separator())
        menu.addItem(item("Show Active Pane Border", #selector(AppDelegate.toggleActivePaneBorder(_:)),
                          name: "toggle_active_pane_border"))
        menu.addItem(item("Zoom Split", #selector(TerminalWindowController.toggleZoom(_:)), "\r", [.command, .shift],
                          name: "zoom_split"))
        menu.addItem(item("Show Floating Panes", #selector(TerminalWindowController.toggleFloatingPanes(_:)), "\r",
                          [.command, .option], name: "toggle_floating_panes"))
        menu.addItem(item("New Floating Pane", #selector(TerminalWindowController.newFloatingPane(_:)),
                          name: "new_floating_pane"))
        menu.addItem(item("Float Pane", #selector(TerminalWindowController.toggleFloat(_:)), name: "float_pane"))
        let edgeMenu = NSMenu(title: "Move Pane to Edge")
        for (i, d) in TerminalWindowController.edgeMoves.enumerated() {
            edgeMenu.addItem(item(d.title, #selector(TerminalWindowController.movePaneToEdge(_:)), tag: i,
                                  name: d.name))
        }
        let edgeItem = item("Move Pane to Edge", nil)
        edgeItem.toolTip = "Hold Command + Option and drag inside a pane to move it. Press Esc to cancel."
        edgeItem.submenu = edgeMenu
        menu.addItem(edgeItem)
        menu.addItem(item("Minimize Floating Pane", #selector(TerminalWindowController.minimizeFloatingPane(_:)),
                          name: "minimize_floating_pane"))
        menu.addItem(item("Move Floating Pane to New Tab",
                          #selector(TerminalWindowController.moveFloatingPaneToNewTab(_:)), name: "float_pane_to_tab"))
        let floatTab = NSMenu(title: "Float Tab Here")
        floatTab.delegate = FloatTabMenu.shared
        let floatTabItem = item("Float Tab Here", nil)
        floatTabItem.submenu = floatTab
        menu.addItem(floatTabItem)
        menu.addItem(item("Equalize Splits", #selector(TerminalWindowController.equalizeSplits(_:)), "=",
                          [.command, .control], name: "equalize_splits"))
        menu.addItem(.separator())
        let focusMods: NSEvent.ModifierFlags = [.command, .option]
        menu.addItem(item("Select Split Left", #selector(TerminalWindowController.focusLeft(_:)), leftArrow, focusMods,
                          name: "focus_left"))
        menu.addItem(item("Select Split Right", #selector(TerminalWindowController.focusRight(_:)), rightArrow,
                          focusMods, name: "focus_right"))
        menu.addItem(item("Select Split Above", #selector(TerminalWindowController.focusUp(_:)), upArrow, focusMods,
                          name: "focus_up"))
        menu.addItem(item("Select Split Below", #selector(TerminalWindowController.focusDown(_:)), downArrow, focusMods,
                          name: "focus_down"))
        menu.addItem(.separator())
        let resizeMods: NSEvent.ModifierFlags = [.command, .control]
        menu.addItem(item("Move Divider Left", #selector(TerminalWindowController.resizeLeft(_:)), leftArrow,
                          resizeMods, name: "resize_left"))
        menu.addItem(item("Move Divider Right", #selector(TerminalWindowController.resizeRight(_:)), rightArrow,
                          resizeMods, name: "resize_right"))
        menu.addItem(item("Move Divider Up", #selector(TerminalWindowController.resizeUp(_:)), upArrow, resizeMods,
                          name: "resize_up"))
        menu.addItem(item("Move Divider Down", #selector(TerminalWindowController.resizeDown(_:)), downArrow,
                          resizeMods, name: "resize_down"))
        menu.addItem(.separator())
        let moveMods: NSEvent.ModifierFlags = [.command, .control, .shift]
        menu.addItem(item("Move Pane Left", #selector(TerminalWindowController.movePaneLeft(_:)), leftArrow, moveMods,
                          name: "move_pane_left"))
        menu.addItem(item("Move Pane Right", #selector(TerminalWindowController.movePaneRight(_:)), rightArrow,
                          moveMods, name: "move_pane_right"))
        menu.addItem(item("Move Pane Up", #selector(TerminalWindowController.movePaneUp(_:)), upArrow, moveMods,
                          name: "move_pane_up"))
        menu.addItem(item("Move Pane Down", #selector(TerminalWindowController.movePaneDown(_:)), downArrow, moveMods,
                          name: "move_pane_down"))
        menu.addItem(.separator())
        menu.addItem(item("Toggle Full Screen", #selector(NSWindow.toggleFullScreen(_:)), "f", [.command, .control],
                          name: "toggle_fullscreen"))
        return menu
    }

    private static func windowMenu() -> NSMenu {
        let menu = NSMenu(title: "Window")
        menu.addItem(item("Minimize", #selector(NSWindow.performMiniaturize(_:)), "m", name: "minimize"))
        menu.addItem(item("Zoom", #selector(NSWindow.performZoom(_:)), name: "maximize"))
        menu.addItem(.separator())
        menu.addItem(item("Show Previous Tab", #selector(NSWindow.selectPreviousTab(_:)), "[", [.command, .shift],
                          name: "previous_tab"))
        menu.addItem(item("Show Next Tab", #selector(NSWindow.selectNextTab(_:)), "]", [.command, .shift],
                          name: "next_tab"))
        menu.addItem(item("Back", #selector(AppDelegate.tabBack(_:)), "[", name: "tab_back"))
        menu.addItem(item("Forward", #selector(AppDelegate.tabForward(_:)), "]", name: "tab_forward"))
        for n in 1...9 {
            let title = n == 9 ? "Select Last Tab" : "Select Tab \(n)"
            menu.addItem(item(title, #selector(TerminalWindowController.selectTabByNumber(_:)), "\(n)", [.command],
                              tag: n, name: n == 9 ? "select_last_tab" : "select_tab_\(n)"))
        }
        menu.addItem(.separator())
        menu.addItem(item("Move Tab to New Window", #selector(NSWindow.moveTabToNewWindow(_:)),
                          name: "move_tab_to_new_window"))
        menu.addItem(item("Move Tab to New Workspace", #selector(TerminalWindowController.moveTabToNewWorkspace(_:)),
                          name: "move_tab_to_new_workspace"))
        let moveTo = NSMenu(title: "Move Tab to Workspace")
        moveTo.delegate = MoveTabMenuDelegate.shared
        let moveToItem = item("Move Tab to Workspace", nil)
        moveToItem.submenu = moveTo
        menu.addItem(moveToItem)
        menu.addItem(item("Merge All Windows", #selector(NSWindow.mergeAllWindows(_:)),
                          name: "merge_all_windows"))
        menu.addItem(item("Mute Tab", #selector(TerminalWindowController.toggleMuteTab(_:)),
                          name: "toggle_mute_tab"))
        menu.addItem(item("Mark Tab as Unread", #selector(TerminalWindowController.toggleUnreadTab(_:)),
                          name: "mark_tab_unread"))
        menu.addItem(item("Pin Tab", #selector(TerminalWindowController.togglePinTab(_:)), name: "toggle_pin_tab"))
        menu.addItem(.separator())
        menu.addItem(item("Quick Terminal", #selector(AppDelegate.toggleQuickTerminal(_:)), name: "quick_terminal"))
        menu.addItem(.separator())
        let workspaces = NSMenu(title: "Workspaces")
        workspaces.delegate = WorkspaceMenuDelegate.shared
        let workspacesItem = item("Workspaces", nil)
        workspacesItem.submenu = workspaces
        menu.addItem(workspacesItem)
        menu.addItem(.separator())
        menu.addItem(item("Bring All to Front", #selector(NSApplication.arrangeInFront(_:)),
                          name: "bring_all_to_front"))
        return menu
    }

    private static func helpMenu() -> NSMenu {
        let menu = NSMenu(title: "Help")
        menu.addItem(item("Open Configuration File", #selector(AppDelegate.openConfig(_:)), name: "open_config_file"))
        menu.addItem(.separator())
        menu.addItem(item("Diagnostics…", #selector(AppDelegate.showDiagnostics(_:))))
        menu.addItem(item("Copy Debug Info", #selector(AppDelegate.copyDebugInfo(_:))))
        return menu
    }
}

@MainActor
final class FloatTabMenu: NSObject, NSMenuDelegate {
    static let shared = FloatTabMenu()

    func menuNeedsUpdate(_ menu: NSMenu) {
        let manager = SessionManager.shared
        let sources = manager.currentRegularController.map { manager.floatTabSources(into: $0.selectedTab) } ?? []
        guard menu.title == "Float Tab Here" else {
            menu.items.first { $0.submenu?.delegate === self }?.isHidden = sources.isEmpty
            return
        }
        menu.removeAllItems()
        guard let dst = manager.currentRegularController?.selectedTab else { return }
        for src in sources {
            let title = src.titleOverride ?? manager.panes[src.focusedPane]?.displayTitle ?? "Tab"
            menu.addItem(BlockMenuItem(title) { [weak src, weak dst] in
                guard let src, let dst else { return }
                manager.floatTab(src, into: dst)
            })
        }
    }
}

/// View > Theme, rebuilt every time it opens from the current config.
@MainActor
final class ThemeMenu: NSObject, NSMenuDelegate {
    static let shared = ThemeMenu()

    func menuNeedsUpdate(_ menu: NSMenu) {
        menu.removeAllItems()
        let cfg = SessionManager.shared.config
        let browse = NSMenuItem(title: "Browse Themes…", action: #selector(browse(_:)), keyEquivalent: "")
        browse.target = self
        menu.addItem(browse)
        menu.addItem(.separator())
        let follow = NSMenuItem(title: "Match System Appearance", action: #selector(toggleFollow(_:)),
                                keyEquivalent: "")
        follow.target = self
        follow.state = cfg.followsAppearance ? .on : .off
        menu.addItem(follow)
        menu.addItem(.separator())
        if cfg.followsAppearance {
            menu.addItem(.sectionHeader(title: "Light Appearance"))
            addThemes(cfg.themes.filter { !$0.dark }, selected: cfg.themeLight, to: menu)
            menu.addItem(.separator())
            menu.addItem(.sectionHeader(title: "Dark Appearance"))
            addThemes(cfg.themes.filter { $0.dark }, selected: cfg.themeDark, to: menu)
        } else {
            addThemes(cfg.themes, selected: cfg.theme.name, to: menu)
        }
    }

    /// Thurm's own themes, then the collection in a "More Themes" submenu with one submenu per
    /// first letter (hundreds of them). The current theme is checked wherever it is, and so is
    /// the path leading to it.
    private func addThemes(_ themes: [ThemeChoice], selected: String, to menu: NSMenu) {
        for t in themes where t.own {
            menu.addItem(themeItem(t.name, selected: selected))
        }
        let more = themes.filter { !$0.own }
        guard !more.isEmpty else { return }
        let moreMenu = NSMenu()
        var groups: [(String, [ThemeChoice])] = []
        for t in more {
            let first = t.name.first.map { $0.isLetter ? String($0).uppercased() : "#" } ?? "#"
            if groups.last?.0 == first {
                groups[groups.count - 1].1.append(t)
            } else {
                groups.append((first, [t]))
            }
        }
        for (letter, list) in groups {
            let sub = NSMenu()
            for t in list { sub.addItem(themeItem(t.name, selected: selected)) }
            let item = NSMenuItem(title: letter == "#" ? "0–9" : letter, action: nil, keyEquivalent: "")
            item.submenu = sub
            item.state = list.contains { $0.name == selected } ? .mixed : .off
            moreMenu.addItem(item)
        }
        let item = NSMenuItem(title: "More Themes", action: nil, keyEquivalent: "")
        item.submenu = moreMenu
        item.state = more.contains { $0.name == selected } ? .mixed : .off
        menu.addItem(item)
    }

    private func themeItem(_ name: String, selected: String) -> NSMenuItem {
        let item = NSMenuItem(title: name, action: #selector(choose(_:)), keyEquivalent: "")
        item.target = self
        item.representedObject = name
        item.state = name == selected ? .on : .off
        return item
    }

    @objc private func choose(_ sender: NSMenuItem) {
        guard let name = sender.representedObject as? String else { return }
        SessionManager.shared.chooseTheme(name)
    }

    @objc private func browse(_ sender: NSMenuItem) {
        SessionManager.shared.showThemePicker()
    }

    @objc private func toggleFollow(_ sender: NSMenuItem) {
        SessionManager.shared.toggleFollowAppearance()
    }
}

/// Window > Workspaces: the list, rebuilt when opened.
@MainActor
final class WorkspaceMenuDelegate: NSObject, NSMenuDelegate {
    static let shared = WorkspaceMenuDelegate()

    func menuNeedsUpdate(_ menu: NSMenu) {
        SessionManager.shared.fillWorkspaceMenu(menu)
        // File has these actions (with their shortcuts); keep only the list here.
        while let last = menu.items.last, !(last.isSeparatorItem) { menu.removeItem(last) }
        if let last = menu.items.last, last.isSeparatorItem { menu.removeItem(last) }
    }
}

@MainActor
final class MoveTabMenuDelegate: NSObject, NSMenuDelegate {
    static let shared = MoveTabMenuDelegate()

    func menuNeedsUpdate(_ menu: NSMenu) {
        let sm = SessionManager.shared
        sm.fillMoveTabMenu(menu, for: sm.currentController)
    }
}
