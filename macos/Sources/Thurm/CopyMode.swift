import AppKit
import QuartzCore

/// Visual selection mode active inside keyboard Copy Mode.
enum CopyModeSelectionKind: String, Equatable, Sendable {
    case char
    case line
    case block
}

/// Multi-key prefix or incremental search mode currently active in Copy Mode.
enum CopyModePendingKey: String, Equatable, Sendable {
    case none
    case g
    case f
    case F
    case t
    case T
    case searchForward = "search_forward"
    case searchBackward = "search_backward"
}

/// Snapshot of a pane's active Copy Mode session decoded from `thurm-ffi`.
struct CopyModeState: Equatable, Sendable {
    var active: Bool
    var selectionKind: CopyModeSelectionKind?
    var pending: CopyModePendingKey
    var count: Int?
    var searchQuery: String
    var searchForward: Bool
    var matchCount: Int
    var focusedMatchIndex: Int?
    var cursorRow: Int
    var cursorCol: Int
    var totalRows: Int
    var viewportTopRow: Int
    var viewportRows: Int
    var cols: Int

    init(
        active: Bool = true,
        selectionKind: CopyModeSelectionKind? = nil,
        pending: CopyModePendingKey = .none,
        count: Int? = nil,
        searchQuery: String = "",
        searchForward: Bool = true,
        matchCount: Int = 0,
        focusedMatchIndex: Int? = nil,
        cursorRow: Int = 0,
        cursorCol: Int = 0,
        totalRows: Int = 0,
        viewportTopRow: Int = 0,
        viewportRows: Int = 0,
        cols: Int = 0
    ) {
        self.active = active
        self.selectionKind = selectionKind
        self.pending = pending
        self.count = count
        self.searchQuery = searchQuery
        self.searchForward = searchForward
        self.matchCount = matchCount
        self.focusedMatchIndex = focusedMatchIndex
        self.cursorRow = cursorRow
        self.cursorCol = cursorCol
        self.totalRows = totalRows
        self.viewportTopRow = viewportTopRow
        self.viewportRows = viewportRows
        self.cols = cols
    }

    init?(jsonObject: [String: Any]) {
        guard jsonBool(jsonObject["active"]) == true else { return nil }
        self.active = true
        if let rawKind = jsonString(jsonObject["selection_kind"]) {
            self.selectionKind = CopyModeSelectionKind(rawValue: rawKind)
        } else {
            self.selectionKind = nil
        }
        if let rawPending = jsonString(jsonObject["pending"]),
           let parsed = CopyModePendingKey(rawValue: rawPending) {
            self.pending = parsed
        } else {
            self.pending = .none
        }
        self.count = (jsonObject["count"] as? NSNumber).map { max(0, $0.intValue) }
        self.searchQuery = jsonString(jsonObject["search_query"]) ?? ""
        self.searchForward = jsonBool(jsonObject["search_forward"]) ?? true
        self.matchCount = max(0, (jsonObject["match_count"] as? NSNumber)?.intValue ?? 0)
        self.focusedMatchIndex = (jsonObject["focused_match_index"] as? NSNumber).map { max(0, $0.intValue) }
        self.cursorRow = max(0, (jsonObject["cursor_row"] as? NSNumber)?.intValue ?? 0)
        self.cursorCol = max(0, (jsonObject["cursor_col"] as? NSNumber)?.intValue ?? 0)
        self.totalRows = max(0, (jsonObject["total_rows"] as? NSNumber)?.intValue ?? 0)
        self.viewportTopRow = max(0, (jsonObject["viewport_top_row"] as? NSNumber)?.intValue ?? 0)
        self.viewportRows = max(0, (jsonObject["viewport_rows"] as? NSNumber)?.intValue ?? 0)
        self.cols = max(0, (jsonObject["cols"] as? NSNumber)?.intValue ?? 0)
    }

    init?(jsonString: String) {
        guard let obj = JSON.decode(jsonString) as? [String: Any] else { return nil }
        self.init(jsonObject: obj)
    }
}

/// Outcome returned by `thurm_pane_copy_mode_key`.
struct CopyModeKeyResult: Equatable, Sendable {
    enum Outcome: String, Equatable, Sendable {
        case ignored
        case handled
        case exit
        case yank
    }

    var outcome: Outcome
    var yanked: String?
    var snapshot: CopyModeState?

    init(outcome: Outcome, yanked: String? = nil, snapshot: CopyModeState? = nil) {
        self.outcome = outcome
        self.yanked = yanked
        self.snapshot = snapshot
    }

    init?(jsonObject: [String: Any]) {
        guard let rawOutcome = jsonString(jsonObject["outcome"]),
              let parsed = Outcome(rawValue: rawOutcome) else { return nil }
        self.outcome = parsed
        self.yanked = jsonString(jsonObject["yanked"])
        if let snapObj = jsonObject["snapshot"] as? [String: Any] {
            self.snapshot = CopyModeState(jsonObject: snapObj)
        } else {
            self.snapshot = nil
        }
    }

    init?(jsonString: String) {
        guard let obj = JSON.decode(jsonString) as? [String: Any] else { return nil }
        self.init(jsonObject: obj)
    }
}

/// Translates `NSEvent` key presses into `thurm_proto::KeyEvent` JSON for Copy Mode dispatch.
@MainActor
enum CopyModeKeyTranslator {
    private static let namedKeyNames: [UInt32: String] = [
        KeyMapping.escape: "Escape",
        KeyMapping.enter: "Enter",
        KeyMapping.tab: "Tab",
        KeyMapping.backspace: "Backspace",
        KeyMapping.insert: "Insert",
        KeyMapping.delete: "Delete",
        KeyMapping.left: "Left",
        KeyMapping.right: "Right",
        KeyMapping.up: "Up",
        KeyMapping.down: "Down",
        KeyMapping.pageUp: "PageUp",
        KeyMapping.pageDown: "PageDown",
        KeyMapping.home: "Home",
        KeyMapping.end: "End",
        KeyMapping.capsLock: "CapsLock",
        KeyMapping.scrollLock: "ScrollLock",
        KeyMapping.numLock: "NumLock",
        KeyMapping.printScreen: "PrintScreen",
        KeyMapping.pause: "Pause",
        KeyMapping.menu: "Menu",
        KeyMapping.kp0 + 0: "Kp0",
        KeyMapping.kp0 + 1: "Kp1",
        KeyMapping.kp0 + 2: "Kp2",
        KeyMapping.kp0 + 3: "Kp3",
        KeyMapping.kp0 + 4: "Kp4",
        KeyMapping.kp0 + 5: "Kp5",
        KeyMapping.kp0 + 6: "Kp6",
        KeyMapping.kp0 + 7: "Kp7",
        KeyMapping.kp0 + 8: "Kp8",
        KeyMapping.kp0 + 9: "Kp9",
        KeyMapping.kpDecimal: "KpDecimal",
        KeyMapping.kpDivide: "KpDivide",
        KeyMapping.kpMultiply: "KpMultiply",
        KeyMapping.kpSubtract: "KpSubtract",
        KeyMapping.kpAdd: "KpAdd",
        KeyMapping.kpEnter: "KpEnter",
        KeyMapping.kpEqual: "KpEqual",
        KeyMapping.leftShift: "LeftShift",
        KeyMapping.leftControl: "LeftControl",
        KeyMapping.leftAlt: "LeftAlt",
        KeyMapping.leftSuper: "LeftSuper",
        KeyMapping.rightShift: "RightShift",
        KeyMapping.rightControl: "RightControl",
        KeyMapping.rightAlt: "RightAlt",
        KeyMapping.rightSuper: "RightSuper",
        KeyMapping.volumeDown: "VolumeDown",
        KeyMapping.volumeUp: "VolumeUp",
        KeyMapping.volumeMute: "VolumeMute",
    ]

    static func namedKeyValue(for code: UInt32) -> Any? {
        if let name = namedKeyNames[code] {
            return name
        }
        if code >= KeyMapping.f1, code < KeyMapping.f1 + 35 {
            return ["F": Int(code - KeyMapping.f1 + 1)]
        }
        return nil
    }

    /// Converts a `.keyDown` `NSEvent` into a serialized `thurm_proto::KeyEvent` JSON string.
    /// Returns `nil` if the event cannot be represented as a key press/repeat.
    static func keyEventJSON(from event: NSEvent, optionAsAlt: OptionAsAlt) -> String? {
        guard event.type == .keyDown else { return nil }
        let flags = event.modifierFlags
        let action = event.isARepeat ? "Repeat" : "Press"
        let keyCode = event.keyCode

        if let namedCode = KeyMapping.named[keyCode],
           let namedValue = namedKeyValue(for: namedCode) {
            // Named keys (arrows, Escape, Enter, Backspace, F-keys) always treat Option as Alt.
            let mods = KeyMapping.mods(flags, optionIsAlt: true)
            let keyText: String
            if KeyMapping.isKeypad(keyCode), !flags.contains(.control),
               let chars = event.characters, KeyMapping.isPrintable(chars) {
                keyText = chars
            } else {
                keyText = ""
            }
            let obj: [String: Any] = [
                "key": ["Named": namedValue],
                "mods": Int(mods),
                "action": action,
                "text": keyText,
                "shifted": NSNull(),
                "base_layout": NSNull(),
            ]
            return JSON.encode(obj)
        }

        let optionIsAlt = KeyMapping.optionActsAsAlt(event, setting: optionAsAlt)
        let mods = KeyMapping.mods(flags, optionIsAlt: optionIsAlt)
        let base = KeyMapping.baseLayoutScalar(keyCode)

        var text = ""
        if !flags.contains(.control), !optionIsAlt,
           let chars = event.characters, KeyMapping.isPrintable(chars) {
            text = chars
        }

        let code = KeyMapping.lowercasedScalar(event.characters(byApplyingModifiers: []))
            ?? KeyMapping.lowercasedScalar(event.charactersIgnoringModifiers)
            ?? KeyMapping.lowercasedScalar(text.isEmpty ? nil : text)
            ?? base
        guard code != 0, let scalar = UnicodeScalar(code) else { return nil }

        let shiftedVal: Any
        if let s = event.characters(byApplyingModifiers: .shift),
           let first = s.unicodeScalars.first,
           first.value >= 0x20, first.value != 0x7F {
            shiftedVal = String(first)
        } else {
            shiftedVal = NSNull()
        }

        let baseVal: Any
        if base != 0, base != code, let baseScalar = UnicodeScalar(base) {
            baseVal = String(baseScalar)
        } else {
            baseVal = NSNull()
        }

        let obj: [String: Any] = [
            "key": ["Char": String(scalar)],
            "mods": Int(mods),
            "action": action,
            "text": text,
            "shifted": shiftedVal,
            "base_layout": baseVal,
        ]
        return JSON.encode(obj)
    }
}

/// Pure formatting helpers for the Copy Mode pane-header badge and bottom status pill.
enum CopyModeStatusPresentation {
    static func headerBadgeText(for state: CopyModeState) -> String {
        switch state.selectionKind {
        case nil: return "COPY"
        case .char: return "COPY · VISUAL"
        case .line: return "COPY · LINE"
        case .block: return "COPY · BLOCK"
        }
    }

    static func pendingToken(for state: CopyModeState) -> String? {
        let countText = state.count.map(String.init) ?? ""
        let keyText: String
        switch state.pending {
        case .none: keyText = ""
        case .g: keyText = "g"
        case .f: keyText = "f"
        case .F: keyText = "F"
        case .t: keyText = "t"
        case .T: keyText = "T"
        case .searchForward, .searchBackward: keyText = ""
        }
        let combined = countText + keyText
        return combined.isEmpty ? nil : combined
    }

    static func searchText(for state: CopyModeState) -> String? {
        let editing = state.pending == .searchForward || state.pending == .searchBackward
        guard editing || !state.searchQuery.isEmpty else { return nil }
        let prefix = state.searchForward ? "/" : "?"
        if state.matchCount > 0 {
            let current = state.focusedMatchIndex.map { "\($0 + 1)" } ?? "-"
            return "\(prefix)\(state.searchQuery) (\(current)/\(state.matchCount))"
        }
        if !state.searchQuery.isEmpty {
            return "\(prefix)\(state.searchQuery) (0/0)"
        }
        return prefix
    }

    /// Formats the compact bottom status pill text, or returns `nil` when nothing needs to be shown.
    static func bottomPillText(for state: CopyModeState, includeModeBadge: Bool) -> String? {
        var parts: [String] = []
        if includeModeBadge {
            parts.append(headerBadgeText(for: state))
        }
        if let search = searchText(for: state) {
            parts.append(search)
        }
        if let pending = pendingToken(for: state) {
            parts.append(pending)
        }
        return parts.isEmpty ? nil : parts.joined(separator: " · ")
    }
}

/// Compact themed bottom status pill inside a `TerminalView` for incremental Copy Mode search
/// (`/query (2/7)`), count/pending key sequences (`3g`), and headerless Copy Mode indicator.
@MainActor
final class CopyModeStatusPillView: NSView {
    private let label = NSTextField(labelWithString: "")

    override init(frame frameRect: NSRect) {
        super.init(frame: frameRect)
        wantsLayer = true
        layer?.cornerRadius = ChromeRadius.control
        layer?.borderWidth = ChromeStroke.width
        shadow = NSShadow()
        layer?.shadowOpacity = 0.22
        layer?.shadowRadius = 6
        layer?.shadowOffset = CGSize(width: 0, height: -2)

        label.font = .monospacedSystemFont(ofSize: 11.5, weight: .semibold)
        label.lineBreakMode = .byTruncatingMiddle
        label.maximumNumberOfLines = 1
        addSubview(label)
        applyTheme()
    }

    required init?(coder: NSCoder) {
        fatalError("init(coder:) is not supported")
    }

    override var isFlipped: Bool { true }

    /// Strictly click-through: never steals clicks from the terminal below.
    override func hitTest(_ point: NSPoint) -> NSView? { nil }

    override func viewDidChangeEffectiveAppearance() {
        super.viewDidChangeEffectiveAppearance()
        applyTheme()
    }

    func update(text: String, maxWidth: CGFloat) {
        label.stringValue = text
        applyTheme()
        let natural = label.intrinsicContentSize
        let clampedW = max(44, min(maxWidth, ceil(natural.width) + 20))
        let height = max(24, ceil(natural.height) + 10)
        frame = NSRect(x: frame.origin.x, y: frame.origin.y, width: clampedW, height: height)
        label.frame = NSRect(x: 10, y: (height - natural.height) / 2,
                             width: max(0, clampedW - 20), height: natural.height)
    }

    func applyTheme() {
        effectiveAppearance.performAsCurrentDrawingAppearance {
            let chrome = SessionManager.shared.config.chrome
            layer?.backgroundColor = chrome.surfaceRaised.withAlphaComponent(0.95).cgColor
            layer?.borderColor = chrome.strokeStrong.cgColor
            label.textColor = chrome.contentPrimary
        }
    }
}
