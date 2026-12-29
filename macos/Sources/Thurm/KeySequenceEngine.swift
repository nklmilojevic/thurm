import AppKit
import QuartzCore

/// Modifier mask in canonical `ctrl`, `alt`, `shift`, `cmd` order.
struct KeyModifiers: OptionSet, Hashable, Sendable {
    let rawValue: UInt8

    static let ctrl = KeyModifiers(rawValue: 1 << 0)
    static let alt = KeyModifiers(rawValue: 1 << 1)
    static let shift = KeyModifiers(rawValue: 1 << 2)
    static let cmd = KeyModifiers(rawValue: 1 << 3)

    init(rawValue: UInt8) { self.rawValue = rawValue }

    init(flags: NSEvent.ModifierFlags) {
        var m: KeyModifiers = []
        if flags.contains(.control) { m.insert(.ctrl) }
        if flags.contains(.option) { m.insert(.alt) }
        if flags.contains(.shift) { m.insert(.shift) }
        if flags.contains(.command) { m.insert(.cmd) }
        self = m
    }

    var canonicalParts: [String] {
        var out: [String] = []
        if contains(.ctrl) { out.append("ctrl") }
        if contains(.alt) { out.append("alt") }
        if contains(.shift) { out.append("shift") }
        if contains(.cmd) { out.append("cmd") }
        return out
    }

    var displaySymbols: String {
        var s = ""
        if contains(.ctrl) { s += "⌃" }
        if contains(.alt) { s += "⌥" }
        if contains(.shift) { s += "⇧" }
        if contains(.cmd) { s += "⌘" }
        return s
    }
}

/// One keystroke step in a single shortcut or multi-key sequence.
struct KeyChord: Equatable, Hashable, Sendable {
    let mods: KeyModifiers
    let key: String

    var canonical: String {
        (mods.canonicalParts + [key]).joined(separator: "+")
    }

    var displayString: String {
        mods.displaySymbols + KeySequenceParser.displayKey(key)
    }

    var isBareEscape: Bool { mods.isEmpty && key == "esc" }
    var isBareDelete: Bool { mods.isEmpty && (key == "backspace" || key == "delete") }

    var hasPrimaryModifierOrFunctionKey: Bool {
        !mods.intersection([.ctrl, .alt, .cmd]).isEmpty || KeySequenceParser.isFunctionKey(key)
    }
}

/// Parses, normalizes, formats, and converts key chords and `>`-separated sequences.
enum KeySequenceParser {
    static let maxSteps = 4

    private static let symbolToName: [Character: String] = [
        "+": "plus", "-": "minus", "=": "equal", ",": "comma", ".": "period", "/": "slash",
        "\\": "backslash", ";": "semicolon", "'": "quote", "`": "grave", "[": "left_bracket",
        "]": "right_bracket", ">": "greater", " ": "space", "\t": "tab",
    ]

    private static let keyAliases: [String: String] = [
        "plus": "plus", "minus": "minus", "equal": "equal", "comma": "comma",
        "period": "period", "slash": "slash", "backslash": "backslash", "semicolon": "semicolon",
        "quote": "quote", "grave": "grave", "backtick": "grave",
        "left_bracket": "left_bracket", "right_bracket": "right_bracket", "greater": "greater",
        "enter": "enter", "return": "enter", "esc": "esc", "escape": "esc",
        "space": "space", "tab": "tab", "backspace": "backspace", "delete": "delete",
        "left": "left", "right": "right", "up": "up", "down": "down",
        "pageup": "page_up", "page_up": "page_up",
        "pagedown": "page_down", "page_down": "page_down",
        "home": "home", "end": "end",
    ]

    private static let keyCodeToName: [UInt16: String] = [
        0x24: "enter", 0x4C: "enter",
        0x30: "tab", 0x33: "backspace", 0x35: "esc", 0x75: "delete", 0x31: "space",
        0x7B: "left", 0x7C: "right", 0x7D: "down", 0x7E: "up",
        0x74: "page_up", 0x79: "page_down", 0x73: "home", 0x77: "end",
        0x7A: "f1", 0x78: "f2", 0x63: "f3", 0x76: "f4", 0x60: "f5", 0x61: "f6",
        0x62: "f7", 0x64: "f8", 0x65: "f9", 0x6D: "f10", 0x67: "f11", 0x6F: "f12",
        0x69: "f13", 0x6B: "f14", 0x71: "f15", 0x6A: "f16", 0x40: "f17", 0x4F: "f18",
        0x50: "f19", 0x5A: "f20",
    ]

    private static let displayNames: [String: String] = [
        "plus": "+", "minus": "-", "equal": "=", "comma": ",", "period": ".", "slash": "/",
        "backslash": "\\", "semicolon": ";", "quote": "'", "grave": "`",
        "left_bracket": "[", "right_bracket": "]", "greater": ">",
        "enter": "↩", "tab": "⇥", "space": "Space", "esc": "⎋",
        "backspace": "⌫", "delete": "⌦",
        "left": "←", "right": "→", "up": "↑", "down": "↓",
        "page_up": "⇞", "page_down": "⇟", "home": "↖", "end": "↘",
    ]

    static func isFunctionKey(_ key: String) -> Bool {
        guard key.count > 1, key.hasPrefix("f"), let n = Int(key.dropFirst()) else { return false }
        return (1...35).contains(n)
    }

    static func displayKey(_ key: String) -> String {
        if let mapped = displayNames[key] { return mapped }
        if isFunctionKey(key) { return key.uppercased() }
        return key.uppercased()
    }

    private static let rejectedKeyScalarCategories: Set<Unicode.GeneralCategory> = [
        .control, .format, .lineSeparator, .paragraphSeparator,
    ]

    private static func hasDisallowedScalar(_ s: String) -> Bool {
        for scalar in s.unicodeScalars {
            let v = scalar.value
            if v < 0x20 || (v >= 0x7F && v <= 0x9F) { return true }
            if rejectedKeyScalarCategories.contains(scalar.properties.generalCategory) {
                return true
            }
        }
        return false
    }

    static func isValidModeName(_ name: String) -> Bool {
        guard !name.isEmpty, name.count <= 48, name.lowercased() != "exit" else { return false }
        guard let first = name.unicodeScalars.first,
              (0x30...0x39).contains(first.value) || (0x41...0x5A).contains(first.value) || (0x61...0x7A).contains(first.value)
        else { return false }
        return name.unicodeScalars.allSatisfy { scalar in
            let v = scalar.value
            return (0x30...0x39).contains(v) || (0x41...0x5A).contains(v)
                || (0x61...0x7A).contains(v) || v == 0x2D || v == 0x5F
        }
    }

    static func parseChord(_ spec: String) -> KeyChord? {
        guard !hasDisallowedScalar(spec) else { return nil }
        let trimmed = spec.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return nil }

        let rawMods: [String]
        let rawKey: String
        if trimmed == "+" {
            rawMods = []
            rawKey = "+"
        } else if trimmed.hasSuffix("++") {
            let prefix = String(trimmed.dropLast(2))
            let parts = prefix.split(separator: "+", omittingEmptySubsequences: false).map {
                $0.trimmingCharacters(in: .whitespaces)
            }
            if parts.contains(where: \.isEmpty) { return nil }
            rawMods = parts
            rawKey = "+"
        } else {
            let parts = trimmed.split(separator: "+", omittingEmptySubsequences: false).map {
                $0.trimmingCharacters(in: .whitespaces)
            }
            if parts.contains(where: \.isEmpty) { return nil }
            guard let last = parts.last else { return nil }
            rawMods = Array(parts.dropLast())
            rawKey = last
        }

        var mods: KeyModifiers = []
        for m in rawMods {
            switch m.lowercased() {
            case "ctrl", "control":
                if mods.contains(.ctrl) { return nil }
                mods.insert(.ctrl)
            case "alt", "opt", "option":
                if mods.contains(.alt) { return nil }
                mods.insert(.alt)
            case "shift":
                if mods.contains(.shift) { return nil }
                mods.insert(.shift)
            case "cmd", "command", "super":
                if mods.contains(.cmd) { return nil }
                mods.insert(.cmd)
            default: return nil
            }
        }

        guard let key = canonicalKeyName(rawKey) else { return nil }
        return KeyChord(mods: mods, key: key)
    }

    private static func canonicalKeyName(_ raw: String) -> String? {
        guard !hasDisallowedScalar(raw) else { return nil }
        let trimmed = raw.trimmingCharacters(in: .whitespaces)
        guard !trimmed.isEmpty, !(trimmed.contains(">") && trimmed != ">") else { return nil }
        if trimmed.unicodeScalars.count == 1, let scalar = trimmed.unicodeScalars.first {
            let v = scalar.value
            if v < 0x20 || (v >= 0x7F && v <= 0x9F) { return nil }
            let ch = Character(scalar)
            if let named = symbolToName[ch] { return named }
            if ch.isWhitespace { return nil }
            let lower = String(ch).lowercased()
            guard lower.unicodeScalars.count == 1 else { return nil }
            return lower
        }
        let lower = trimmed.lowercased()
        if let named = keyAliases[lower] { return named }
        if isFunctionKey(lower) { return lower }
        return nil
    }

    /// Splits a sequence on `>` separators while keeping `+>` (e.g. `cmd+>`) together as one step.
    static func splitSteps(_ spec: String) -> [String] {
        var steps: [String] = []
        var start = spec.startIndex
        var prevNonSpace: Character?
        var idx = spec.startIndex
        while idx < spec.endIndex {
            let ch = spec[idx]
            if ch == ">" && prevNonSpace != "+" {
                steps.append(String(spec[start..<idx]))
                start = spec.index(after: idx)
                prevNonSpace = ">"
                idx = start
                continue
            }
            if !ch.isWhitespace {
                prevNonSpace = ch
            }
            idx = spec.index(after: idx)
        }
        steps.append(String(spec[start...]))
        return steps
    }

    static func parse(_ spec: String) -> [KeyChord]? {
        guard !hasDisallowedScalar(spec) else { return nil }
        let trimmed = spec.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return nil }
        let rawSteps = splitSteps(trimmed)
        guard (1...maxSteps).contains(rawSteps.count) else { return nil }
        var steps: [KeyChord] = []
        steps.reserveCapacity(rawSteps.count)
        for raw in rawSteps {
            let s = raw.trimmingCharacters(in: .whitespaces)
            guard !s.isEmpty, let chord = parseChord(s) else { return nil }
            steps.append(chord)
        }
        return steps
    }

    static func normalize(_ spec: String) -> String? {
        parse(spec)?.map(\.canonical).joined(separator: ">")
    }

    static func displaySequence(_ steps: [KeyChord]) -> String {
        steps.map(\.displayString).joined(separator: " › ")
    }

    static func displaySpec(_ spec: String) -> String {
        guard let steps = parse(spec) else { return spec }
        return displaySequence(steps)
    }

    private static func isLatinKeyScalar(_ scalar: Unicode.Scalar) -> Bool {
        let v = scalar.value
        return (v >= 0x21 && v <= 0x7E) || (v >= 0x00C0 && v <= 0x024F)
    }

    /// Extracts a `KeyChord` from a live `NSEvent` `.keyDown`.
    /// Prefers the active keyboard layout's unshifted ASCII/Latin character (QWERTZ/AZERTY/Dvorak/
    /// Colemak), falling back to `KeyMapping.usLayout` only for non-Latin input sources.
    static func chord(
        from event: NSEvent,
        allowUnmodified: Bool = true,
        unshiftedLayoutCharacters: ((NSEvent) -> String?)? = nil
    ) -> KeyChord? {
        guard event.type == .keyDown else { return nil }
        // Ignore standalone modifier keyCodes if synthesized.
        if KeyMapping.modifierKeys[event.keyCode] != nil || event.keyCode == 0x39 {
            return nil
        }
        // Ignore Globe/Fn shortcuts on non-function/non-nav keys (e.g. macOS 🌐F / 🌐E) so they
        // never masquerade as bare letter presses after stripping `.function`.
        if event.modifierFlags.contains(.function) && keyCodeToName[event.keyCode] == nil {
            return nil
        }
        let mods = KeyModifiers(flags: event.modifierFlags)
        let keyName: String
        if let named = keyCodeToName[event.keyCode] {
            keyName = named
        } else {
            let rawLayout = unshiftedLayoutCharacters?(event) ?? event.characters(byApplyingModifiers: [])
            let layoutText = (rawLayout?.isEmpty == false ? rawLayout : nil) ?? event.charactersIgnoringModifiers
            let layoutLower = layoutText?.lowercased()
            if let s = layoutLower, s.unicodeScalars.count == 1,
               let scalar = s.unicodeScalars.first,
               isLatinKeyScalar(scalar) {
                let ch = Character(scalar)
                keyName = symbolToName[ch] ?? String(ch)
            } else if let ch = KeyMapping.usLayout[event.keyCode] {
                keyName = symbolToName[ch] ?? String(ch)
            } else if let s = layoutLower, s.unicodeScalars.count == 1,
                      let scalar = s.unicodeScalars.first,
                      scalar.value >= 0x20, !(scalar.value >= 0x7F && scalar.value <= 0x9F),
                      !(scalar.value >= 0xF700 && scalar.value <= 0xF8FF),
                      !rejectedKeyScalarCategories.contains(scalar.properties.generalCategory) {
                let ch = Character(scalar)
                keyName = symbolToName[ch] ?? String(ch)
            } else {
                return nil
            }
        }
        let chord = KeyChord(mods: mods, key: keyName)
        if !allowUnmodified && !chord.hasPrimaryModifierOrFunctionKey {
            return nil
        }
        return chord
    }
}

enum KeybindingLayer: String, Comparable, Sendable {
    case `default`
    case config
    case lua

    var label: String {
        switch self {
        case .default: return "Default"
        case .config: return "Config"
        case .lua: return "Lua"
        }
    }

    private var rank: Int {
        switch self {
        case .default: return 0
        case .config: return 1
        case .lua: return 2
        }
    }

    static func < (lhs: KeybindingLayer, rhs: KeybindingLayer) -> Bool {
        lhs.rank < rhs.rank
    }
}

enum KeyBindingTarget: Equatable, Sendable {
    case action(name: String, args: String?, host: HostId?, title: String?)
    case enterMode(name: String)
    case exitMode
    case none

    static func parse(_ rawAction: String, args: String? = nil, host: HostId? = nil, title: String? = nil) -> KeyBindingTarget {
        let trimmed = rawAction.trimmingCharacters(in: .whitespacesAndNewlines)
        if trimmed == "none" { return .none }
        if trimmed == "mode:exit" { return .exitMode }
        if trimmed.hasPrefix("mode:") {
            let modeName = String(trimmed.dropFirst("mode:".count)).trimmingCharacters(in: .whitespaces)
            if !modeName.isEmpty { return .enterMode(name: modeName) }
        }
        return .action(name: trimmed, args: args, host: host, title: title)
    }

    var actionName: String {
        switch self {
        case .action(let name, _, _, _): return name
        case .enterMode(let name): return "mode:\(name)"
        case .exitMode: return "mode:exit"
        case .none: return "none"
        }
    }

    var displayTitle: String {
        switch self {
        case .action(let name, _, _, let title):
            if let title, !title.isEmpty { return title }
            return name
        case .enterMode(let name):
            return "Mode: \(name)"
        case .exitMode:
            return "Exit Mode"
        case .none:
            return "Unbound"
        }
    }
}

struct ResolvedKeyBinding: Equatable, Sendable {
    let sequence: [KeyChord]
    let rawSpec: String
    let target: KeyBindingTarget
    let layer: KeybindingLayer
    let title: String
}

struct KeyModalMap: Equatable, Sendable {
    static let maxTimeoutMs = 600_000

    let name: String
    let title: String
    let sticky: Bool
    let exclusive: Bool
    let timeoutMs: Int?
    let bindings: [ResolvedKeyBinding]
    let source: String

    init(name: String, title: String, sticky: Bool, exclusive: Bool,
         timeoutMs: Int?, bindings: [ResolvedKeyBinding], source: String) {
        self.name = name
        self.title = title
        self.sticky = sticky
        self.exclusive = exclusive
        self.timeoutMs = timeoutMs.flatMap { $0 > 0 ? min($0, Self.maxTimeoutMs) : nil }
        self.bindings = bindings
        self.source = source
    }

    var displayTitle: String {
        title.isEmpty ? name.uppercased() : title
    }

    func buildTrie() -> KeyTrieNode {
        let root = KeyTrieNode()
        for b in bindings {
            root.insert(b.sequence, binding: b)
        }
        return root
    }
}

struct PendingKeyHint: Equatable, Sendable {
    let key: String
    let label: String
    let isPrefix: Bool
}

struct PendingKeysHUDState: Equatable, Sendable {
    let modeName: String?
    let pendingPrefix: String
    let hints: [PendingKeyHint]
    let cancelLabel: String
}

final class KeyTrieNode {
    var children: [KeyChord: KeyTrieNode] = [:]
    var binding: ResolvedKeyBinding?

    var isEmpty: Bool { children.isEmpty && binding == nil }

    func insert(_ steps: [KeyChord], binding: ResolvedKeyBinding) {
        guard let first = steps.first else {
            self.binding = binding
            return
        }
        let child = children[first] ?? KeyTrieNode()
        children[first] = child
        child.insert(Array(steps.dropFirst()), binding: binding)
    }

    func node(at steps: [KeyChord]) -> KeyTrieNode? {
        var cur = self
        for step in steps {
            guard let next = cur.children[step] else { return nil }
            cur = next
        }
        return cur
    }

    func hints(limit: Int = 6) -> [PendingKeyHint] {
        let sorted = children.sorted { $0.key.displayString < $1.key.displayString }
        var out: [PendingKeyHint] = []
        out.reserveCapacity(min(limit, sorted.count))
        for (chord, child) in sorted.prefix(limit) {
            let isPrefix = !child.children.isEmpty
            let label: String
            if let b = child.binding {
                label = b.title.isEmpty ? b.target.displayTitle : b.title
            } else if isPrefix {
                label = "+\(child.leafCount())"
            } else {
                label = ""
            }
            out.append(PendingKeyHint(key: chord.displayString, label: label, isPrefix: isPrefix))
        }
        return out
    }

    private func leafCount() -> Int {
        var count = binding == nil ? 0 : 1
        for child in children.values {
            count += child.leafCount()
        }
        return count
    }
}

enum KeyDispatchResult: Equatable {
    case passthrough
    case pending(PendingKeysHUDState)
    case fire(ResolvedKeyBinding, hud: PendingKeysHUDState?)
    case enteredMode(KeyModalMap, hud: PendingKeysHUDState)
    case exitedMode
    case cancelled
    case consumed
    case missingMode(String)
}

/// Deterministic trie + modal state machine for multi-key sequences and `thurm.mode`.
final class KeySequenceEngine {
    static let defaultSequenceTimeout: TimeInterval = 1.5

    private let now: () -> TimeInterval
    var sequenceTimeout: TimeInterval

    private(set) var rootTrie = KeyTrieNode()
    private(set) var modes: [String: (map: KeyModalMap, trie: KeyTrieNode)] = [:]
    private(set) var activeMode: KeyModalMap?
    private(set) var pendingSteps: [KeyChord] = []
    private(set) var pendingDeadline: TimeInterval?
    private(set) var modeDeadline: TimeInterval?

    var isActive: Bool { activeMode != nil || !pendingSteps.isEmpty }

    init(sequenceTimeout: TimeInterval = KeySequenceEngine.defaultSequenceTimeout,
         now: @escaping () -> TimeInterval = { CACurrentMediaTime() }) {
        self.sequenceTimeout = sequenceTimeout
        self.now = now
    }

    func configure(bindings: [ResolvedKeyBinding], modes modeList: [KeyModalMap]) {
        let root = KeyTrieNode()
        for b in bindings {
            // Top-level (non-modal) bindings must never hijack unmodified typing keys
            // (e.g. bare lowercase "f" or "shift+f"); only modal maps may bind bare keys.
            guard b.sequence.first?.hasPrimaryModifierOrFunctionKey == true else { continue }
            root.insert(b.sequence, binding: b)
        }
        rootTrie = root

        var compiledModes: [String: (map: KeyModalMap, trie: KeyTrieNode)] = [:]
        for m in modeList {
            compiledModes[m.name] = (m, m.buildTrie())
        }
        modes = compiledModes

        if let active = activeMode {
            if let updated = compiledModes[active.name] {
                activeMode = updated.map
                if updated.map.timeoutMs != active.timeoutMs {
                    modeDeadline = updated.map.timeoutMs.map { now() + TimeInterval($0) / 1000.0 }
                }
            } else {
                activeMode = nil
                modeDeadline = nil
            }
        }
        pendingSteps = []
        pendingDeadline = nil
    }

    func cancelAll() {
        pendingSteps = []
        pendingDeadline = nil
        activeMode = nil
        modeDeadline = nil
    }

    /// Expires stale pending sequence or timed mode; returns true if anything expired.
    @discardableResult
    func expireIfNeeded() -> Bool {
        let current = now()
        var changed = false
        if let deadline = pendingDeadline, current >= deadline {
            pendingSteps = []
            pendingDeadline = nil
            changed = true
        }
        if let deadline = modeDeadline, current >= deadline {
            activeMode = nil
            modeDeadline = nil
            pendingSteps = []
            pendingDeadline = nil
            changed = true
        }
        return changed
    }

    /// Earliest next expiration timestamp if any timer is needed.
    var nextExpirationTime: TimeInterval? {
        switch (pendingDeadline, modeDeadline) {
        case (let a?, let b?): return min(a, b)
        case (let a?, nil): return a
        case (nil, let b?): return b
        case (nil, nil): return nil
        }
    }

    func enterMode(named name: String) -> PendingKeysHUDState? {
        guard let entry = modes[name] else { return nil }
        pendingSteps = []
        pendingDeadline = nil
        activeMode = entry.map
        modeDeadline = entry.map.timeoutMs.map { now() + TimeInterval($0) / 1000.0 }
        return hudState
    }

    func exitMode() {
        activeMode = nil
        modeDeadline = nil
        pendingSteps = []
        pendingDeadline = nil
    }

    var hudState: PendingKeysHUDState? {
        guard activeMode != nil || !pendingSteps.isEmpty else { return nil }
        let baseTrie = activeMode.flatMap { modes[$0.name]?.trie } ?? rootTrie
        let node = baseTrie.node(at: pendingSteps) ?? baseTrie
        let prefix = pendingSteps.isEmpty ? "" : KeySequenceParser.displaySequence(pendingSteps) + " ›"
        let cancelLabel = pendingSteps.isEmpty ? "Exit" : "Cancel"
        return PendingKeysHUDState(
            modeName: activeMode?.displayTitle,
            pendingPrefix: prefix,
            hints: node.hints(limit: 6),
            cancelLabel: cancelLabel
        )
    }

    func handle(chord: KeyChord) -> KeyDispatchResult {
        _ = expireIfNeeded()
        let current = now()

        if !pendingSteps.isEmpty && chord.isBareEscape {
            pendingSteps = []
            pendingDeadline = nil
            return .cancelled
        }
        if pendingSteps.isEmpty && activeMode != nil && chord.isBareEscape {
            exitMode()
            return .exitedMode
        }

        let activeTrie = activeMode.flatMap { modes[$0.name]?.trie } ?? rootTrie
        guard let currentNode = activeTrie.node(at: pendingSteps),
              let next = currentNode.children[chord]
        else {
            if !pendingSteps.isEmpty {
                pendingSteps = []
                pendingDeadline = nil
                return .cancelled
            }
            if let mode = activeMode {
                if !mode.sticky {
                    exitMode()
                    return mode.exclusive ? .exitedMode : .passthrough
                }
                return mode.exclusive ? .consumed : .passthrough
            }
            return .passthrough
        }

        // Prefix node takes priority over exact collision so deeper sequences remain reachable.
        if !next.children.isEmpty {
            pendingSteps.append(chord)
            pendingDeadline = current + sequenceTimeout
            return .pending(hudState!)
        }

        pendingSteps = []
        pendingDeadline = nil

        guard let binding = next.binding else {
            return .consumed
        }

        switch binding.target {
        case .enterMode(let targetMode):
            guard let hud = enterMode(named: targetMode), let mode = activeMode else {
                exitMode()
                return .missingMode(targetMode)
            }
            return .enteredMode(mode, hud: hud)
        case .exitMode:
            exitMode()
            return .exitedMode
        case .none:
            if let mode = activeMode, !mode.sticky {
                exitMode()
            }
            return .consumed
        case .action:
            if let mode = activeMode {
                if mode.sticky {
                    if let ms = mode.timeoutMs {
                        modeDeadline = current + TimeInterval(ms) / 1000.0
                    }
                    return .fire(binding, hud: hudState)
                } else {
                    exitMode()
                    return .fire(binding, hud: nil)
                }
            }
            return .fire(binding, hud: nil)
        }
    }
}

/// A collision detected between two keybindings across layers.
struct KeybindingConflict: Equatable, Identifiable, Sendable {
    enum Kind: String, Equatable, Sendable {
        case exact
        case prefix
    }

    let id: String
    let kind: Kind
    let firstSpec: String
    let firstAction: String
    let firstLayer: KeybindingLayer
    let secondSpec: String
    let secondAction: String
    let secondLayer: KeybindingLayer

    var message: String {
        let firstDisplay = KeySequenceParser.displaySpec(firstSpec)
        let secondDisplay = KeySequenceParser.displaySpec(secondSpec)
        switch kind {
        case .exact:
            return "\(firstDisplay) is bound to both \(firstAction) (\(firstLayer.label)) and \(secondAction) (\(secondLayer.label))."
        case .prefix:
            return "\(firstDisplay) (\(firstAction)) shadows prefix of \(secondDisplay) (\(secondAction))."
        }
    }
}

/// One effective or overridden keybinding row for Settings inspection and conflict checks.
struct KeybindingCatalogEntry: Equatable, Identifiable, Sendable {
    let id: String
    let actionName: String
    let actionTitle: String
    let category: String
    let spec: String
    let layer: KeybindingLayer
    let sourceDetail: String
    let defaultSpec: String?
    let fileSpec: String?
    let overlaySpec: String?
    let args: String?

    var displaySpec: String {
        spec.isEmpty ? "Unbound" : KeySequenceParser.displaySpec(spec)
    }

    var isSequence: Bool {
        (KeySequenceParser.parse(spec)?.count ?? 0) > 1
    }

    var isModeTrigger: Bool {
        actionName.hasPrefix("mode:")
    }

    var overridesDefault: String? {
        guard layer != .default, let def = defaultSpec, !def.isEmpty, def != spec else { return nil }
        return KeySequenceParser.displaySpec(def)
    }

    static func escapeStringLiteral(_ s: String) -> String {
        s.replacingOccurrences(of: "\\", with: "\\\\")
            .replacingOccurrences(of: "\"", with: "\\\"")
            .replacingOccurrences(of: "\n", with: "\\n")
            .replacingOccurrences(of: "\r", with: "\\r")
    }

    var tomlSnippet: String {
        guard !spec.isEmpty else { return "" }
        return "\"\(Self.escapeStringLiteral(spec))\" = \"\(Self.escapeStringLiteral(actionName))\""
    }

    var luaSnippet: String {
        guard !spec.isEmpty else { return "" }
        return "thurm.bind(\"\(Self.escapeStringLiteral(spec))\", \"\(Self.escapeStringLiteral(actionName))\")"
    }
}

enum KeybindingCatalog {
    /// Builds 3-layer catalog entries (`Default` -> `Config` -> `Lua`), active runtime
    /// `KeySequenceEngine` bindings, and all conflicts.
    static func build(
        defaults: [(action: String, title: String, category: String, spec: String)],
        configKeybindings: [String: String],
        overlayKeybindings: [String: String],
        commands: [UserCommand],
        luaBindings: [Extensions.Binding],
        luaActions: [Extensions.Action]
    ) -> (entries: [KeybindingCatalogEntry], engineBindings: [ResolvedKeyBinding], conflicts: [KeybindingConflict]) {
        var actionMeta: [String: (title: String, category: String)] = [:]
        var defaultByAction: [String: String] = [:]
        for d in defaults {
            actionMeta[d.action] = (d.title, d.category)
            if !d.spec.isEmpty, defaultByAction[d.action] == nil {
                defaultByAction[d.action] = KeySequenceParser.normalize(d.spec) ?? d.spec
            }
        }
        for c in commands {
            actionMeta[c.name] = (c.displayTitle, c.category.isEmpty ? "Commands" : c.category)
        }
        for a in luaActions where actionMeta[a.name] == nil {
            actionMeta[a.name] = (a.title.isEmpty ? a.name : a.title, a.category.isEmpty ? "Plugins" : a.category)
        }

        // Track active chord -> winning binding across layers (Default < Config < Lua).
        struct LayerRecord {
            let spec: String
            let steps: [KeyChord]
            let action: String
            let layer: KeybindingLayer
            let sourceDetail: String
            let args: String?
            let host: HostId?
        }

        var byChord: [String: LayerRecord] = [:]
        var layerRecords: [LayerRecord] = []

        func parseTopLevel(_ spec: String) -> [KeyChord]? {
            guard let steps = KeySequenceParser.parse(spec),
                  steps.first?.hasPrimaryModifierOrFunctionKey == true
            else { return nil }
            return steps
        }

        for d in defaults where !d.spec.isEmpty {
            if let steps = parseTopLevel(d.spec) {
                let norm = steps.map(\.canonical).joined(separator: ">")
                let rec = LayerRecord(spec: norm, steps: steps, action: d.action, layer: .default,
                                      sourceDetail: "Built-in", args: nil, host: nil)
                if byChord[norm] == nil {
                    byChord[norm] = rec
                    layerRecords.append(rec)
                }
            }
        }

        for c in commands where !c.key.isEmpty {
            if let steps = parseTopLevel(c.key) {
                let norm = steps.map(\.canonical).joined(separator: ">")
                let rec = LayerRecord(spec: norm, steps: steps, action: c.name, layer: .config,
                                      sourceDetail: "[[commands]]", args: c.args, host: c.host)
                byChord[norm] = rec
                layerRecords.append(rec)
            }
        }

        let normalizedOverlay: Set<String> = Set(overlayKeybindings.keys.compactMap(KeySequenceParser.normalize))
        for (rawKey, rawAction) in configKeybindings.sorted(by: { $0.key < $1.key }) {
            let action = rawAction.trimmingCharacters(in: .whitespacesAndNewlines)
            guard !action.isEmpty, let steps = parseTopLevel(rawKey) else { continue }
            let norm = steps.map(\.canonical).joined(separator: ">")
            let inOverlay = normalizedOverlay.contains(norm)
            let rec = LayerRecord(spec: norm, steps: steps, action: action, layer: .config,
                                  sourceDetail: inOverlay ? "settings.toml" : "config.toml",
                                  args: nil, host: nil)
            byChord[norm] = rec
            layerRecords.append(rec)
        }

        for b in luaBindings where !(b.source == "config" && (b.host == nil || b.host == localHost)) {
            let isLuaSource = b.source.hasPrefix("plugin:")
            let layer: KeybindingLayer = isLuaSource ? .lua : .config
            guard let steps = parseTopLevel(b.key) else { continue }
            let norm = steps.map(\.canonical).joined(separator: ">")
            let rec = LayerRecord(spec: norm, steps: steps, action: b.action, layer: layer,
                                  sourceDetail: b.source.isEmpty ? "Lua" : b.source,
                                  args: b.args, host: b.host)
            byChord[norm] = rec
            layerRecords.append(rec)
        }

        // Build catalog entries for every known action + every custom sequence/mode trigger.
        var entries: [KeybindingCatalogEntry] = []
        var activeByAction: [String: LayerRecord] = [:]
        for rec in byChord.values where rec.action != "none" {
            // Keep highest-layer or first binding as primary display for that action.
            if let existing = activeByAction[rec.action] {
                if rec.layer > existing.layer || (rec.layer == existing.layer && rec.spec < existing.spec) {
                    activeByAction[rec.action] = rec
                }
            } else {
                activeByAction[rec.action] = rec
            }
        }

        var seenActions = Set<String>()
        for d in defaults {
            guard seenActions.insert(d.action).inserted else { continue }
            let active = activeByAction[d.action]
            let defaultNorm = defaultByAction[d.action]
            // Check if the default chord itself was explicitly overridden to "none" or another action.
            let defaultClaimedByOther = defaultNorm.flatMap { byChord[$0] }.map { $0.action != d.action } ?? false
            let spec = active?.spec ?? (defaultClaimedByOther ? "" : (defaultNorm ?? ""))
            let layer = active?.layer ?? (defaultClaimedByOther ? (defaultNorm.flatMap { byChord[$0]?.layer } ?? .config) : .default)
            let sourceDetail = active?.sourceDetail ?? (defaultClaimedByOther ? (defaultNorm.flatMap { byChord[$0]?.sourceDetail } ?? "Unbound") : "Built-in")
            let overlaySpec = overlayKeybindings.first { _, v in
                v.trimmingCharacters(in: .whitespaces) == d.action
            }.map { KeySequenceParser.normalize($0.key) ?? $0.key }
                ?? defaultNorm.flatMap { def in
                    overlayKeybindings.first { k, v in
                        KeySequenceParser.normalize(k) == def
                            && v.trimmingCharacters(in: .whitespaces) == "none"
                    }.map { _ in def }
                }
            let fileSpec = configKeybindings.first { k, v in
                v.trimmingCharacters(in: .whitespaces) == d.action && !normalizedOverlay.contains(KeySequenceParser.normalize(k) ?? k)
            }?.key
            entries.append(KeybindingCatalogEntry(
                id: "action:\(d.action)",
                actionName: d.action,
                actionTitle: d.title,
                category: d.category,
                spec: spec,
                layer: layer,
                sourceDetail: sourceDetail,
                defaultSpec: defaultNorm,
                fileSpec: fileSpec,
                overlaySpec: overlaySpec,
                args: active?.args
            ))
        }

        // Add additional non-default bindings (extra chords, Lua actions, mode triggers, sequences).
        for rec in byChord.values.sorted(by: { $0.spec < $1.spec }) where rec.action != "none" {
            let isDefaultActionPrimary = seenActions.contains(rec.action) && activeByAction[rec.action]?.spec == rec.spec
            if isDefaultActionPrimary { continue }
            let meta = actionMeta[rec.action]
            let title = meta?.title ?? KeyBindingTarget.parse(rec.action).displayTitle
            let category = meta?.category ?? (rec.action.hasPrefix("mode:") ? "Modes" : "Custom")
            entries.append(KeybindingCatalogEntry(
                id: "binding:\(rec.spec)->\(rec.action)",
                actionName: rec.action,
                actionTitle: title,
                category: category,
                spec: rec.spec,
                layer: rec.layer,
                sourceDetail: rec.sourceDetail,
                defaultSpec: defaultByAction[rec.action],
                fileSpec: rec.sourceDetail == "config.toml" ? rec.spec : nil,
                overlaySpec: rec.sourceDetail == "settings.toml" ? rec.spec : nil,
                args: rec.args
            ))
        }

        // Engine bindings: all active (non-"none") sequences (>1 step), mode triggers, non-cmd
        // single chords, non-default command/Lua actions (which have no static menu item), and any
        // cmd single chord shadowed as a sequence prefix.
        let defaultActionNames = Set(defaults.map(\.action))
        let activeForEngine = byChord.values.filter { $0.action != "none" }
        var engineBindings: [ResolvedKeyBinding] = []
        for rec in activeForEngine {
            // Never register top-level unmodified typing keys (such as bare "f") into the
            // root key sequence engine; they belong only inside modal keymaps.
            guard rec.steps.first?.hasPrimaryModifierOrFunctionKey == true else { continue }
            let target = KeyBindingTarget.parse(rec.action, args: rec.args, host: rec.host,
                                                title: actionMeta[rec.action]?.title)
            let isMultiStep = rec.steps.count > 1
            let isMode = rec.action.hasPrefix("mode:")
            let hasCmd = rec.steps.first?.mods.contains(.cmd) == true
            let isNonDefaultAction = !defaultActionNames.contains(rec.action)
            // Single-stroke `cmd+...` built-in actions are dispatched by MainMenu / AppKit directly,
            // EXCEPT if another active binding uses it as a prefix (handled by engine trie naturally!).
            let isPrefix = activeForEngine.contains {
                $0.steps.count > rec.steps.count && Array($0.steps.prefix(rec.steps.count)) == rec.steps
            }
            if isMultiStep || isMode || !hasCmd || isPrefix || isNonDefaultAction {
                let title = actionMeta[rec.action]?.title ?? target.displayTitle
                engineBindings.append(ResolvedKeyBinding(
                    sequence: rec.steps,
                    rawSpec: rec.spec,
                    target: target,
                    layer: rec.layer,
                    title: title
                ))
            }
        }

        let activeRecords = byChord.values.filter { $0.action != "none" }.sorted { $0.spec < $1.spec }
        var conflicts: [KeybindingConflict] = []
        // Prefix conflicts among active chords.
        for i in 0..<activeRecords.count {
            for j in (i + 1)..<activeRecords.count {
                let a = activeRecords[i]
                let b = activeRecords[j]
                if a.steps.count < b.steps.count && Array(b.steps.prefix(a.steps.count)) == a.steps {
                    conflicts.append(KeybindingConflict(
                        id: "prefix:\(a.spec):\(b.spec)",
                        kind: .prefix,
                        firstSpec: a.spec,
                        firstAction: a.action,
                        firstLayer: a.layer,
                        secondSpec: b.spec,
                        secondAction: b.action,
                        secondLayer: b.layer
                    ))
                }
            }
        }
        // Same-layer duplicate chords or cross-layer shadowed non-default overrides when multiple
        // non-default layers define the same chord for different actions.
        var byNorm: [String: [LayerRecord]] = [:]
        for rec in layerRecords where rec.action != "none" {
            byNorm[rec.spec, default: []].append(rec)
        }
        for (spec, list) in byNorm where list.count > 1 {
            let nonDefault = list.filter { $0.layer != .default }
            if nonDefault.count > 1 {
                let first = nonDefault[0]
                let last = nonDefault[nonDefault.count - 1]
                if first.action != last.action {
                    conflicts.append(KeybindingConflict(
                        id: "exact:\(spec):\(first.action):\(last.action)",
                        kind: .exact,
                        firstSpec: spec,
                        firstAction: first.action,
                        firstLayer: first.layer,
                        secondSpec: spec,
                        secondAction: last.action,
                        secondLayer: last.layer
                    ))
                }
            }
        }

        return (entries, engineBindings, conflicts)
    }

    /// Checks whether recording `candidateSpec` collides with any existing entry (exact or prefix).
    static func conflicts(
        for candidateSpec: String,
        excludingAction: String? = nil,
        excludingSpec: String? = nil,
        in entries: [KeybindingCatalogEntry]
    ) -> [KeybindingConflict] {
        guard let candSteps = KeySequenceParser.parse(candidateSpec) else { return [] }
        let candNorm = candSteps.map(\.canonical).joined(separator: ">")
        let exclNorm = excludingSpec.flatMap(KeySequenceParser.normalize)
        var out: [KeybindingConflict] = []
        for entry in entries where !entry.spec.isEmpty {
            if let excludingAction, entry.actionName == excludingAction,
               exclNorm == nil || entry.spec == exclNorm {
                continue
            }
            guard let entrySteps = KeySequenceParser.parse(entry.spec) else { continue }
            if entrySteps == candSteps {
                if entry.actionName != excludingAction {
                    out.append(KeybindingConflict(
                        id: "rec-exact:\(candNorm):\(entry.actionName)",
                        kind: .exact,
                        firstSpec: candNorm,
                        firstAction: excludingAction ?? "new binding",
                        firstLayer: .config,
                        secondSpec: entry.spec,
                        secondAction: entry.actionName,
                        secondLayer: entry.layer
                    ))
                }
            } else if (candSteps.count < entrySteps.count && Array(entrySteps.prefix(candSteps.count)) == candSteps)
                || (entrySteps.count < candSteps.count && Array(candSteps.prefix(entrySteps.count)) == entrySteps) {
                let isCandShorter = candSteps.count < entrySteps.count
                out.append(KeybindingConflict(
                    id: "rec-prefix:\(candNorm):\(entry.spec)",
                    kind: .prefix,
                    firstSpec: isCandShorter ? candNorm : entry.spec,
                    firstAction: isCandShorter ? (excludingAction ?? "new binding") : entry.actionName,
                    firstLayer: isCandShorter ? .config : entry.layer,
                    secondSpec: isCandShorter ? entry.spec : candNorm,
                    secondAction: isCandShorter ? entry.actionName : (excludingAction ?? "new binding"),
                    secondLayer: isCandShorter ? entry.layer : .config
                ))
            }
        }
        return out
    }
}
