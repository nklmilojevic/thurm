import Foundation

/// The settings window's model: `thurm_settings_json` decoded, and the pure rules the window
/// follows (search, value sources, theme and color text). Nothing here touches AppKit.

/// How a setting is shown and edited (`kind`).
enum SettingKind: String {
    case bool, int, float, text, font, color, theme, list
    /// A face of the font family, by its style name.
    case fontStyle = "font_style"
    case `enum`
    /// A table or a list of tables: shown as a summary, edited in the file.
    case table
}

/// The rules of the font style setting (`font.style`), which names a face of the family.
enum FontStyleRule {
    /// Whether the family offers `style`, matched as the renderer matches it (any case).
    static func offers(_ styles: [String], _ style: String) -> Bool {
        styles.contains { $0.caseInsensitiveCompare(style) == .orderedSame }
    }

    /// What to save for "the family's regular face": a reset of settings.toml, or an empty
    /// style there when config.toml sets one (a reset would bring that back).
    static func defaultValue(fileValue: Any?) -> Any {
        if let file = fileValue as? String, !file.isEmpty { return "" }
        return NSNull()
    }
}

/// Where a setting's value comes from (`source`).
enum SettingSource: String {
    case `default`, file, overlay

    /// The name shown beside a value.
    var label: String {
        switch self {
        case .default: return "Default"
        case .file: return "config.toml"
        case .overlay: return "settings.toml"
        }
    }
}

/// One option of the config (an entry of `settings` in `thurm_settings_json`).
struct SettingItem {
    let key: String
    let section: String
    let label: String
    let kind: SettingKind
    /// The value as JSON (`NSNull` when unset).
    let value: Any?
    let defaultValue: Any?
    /// What config.toml itself sets (`nil` when it doesn't), whatever settings.toml says.
    let fileValue: Any?
    /// What settings.toml itself sets (`nil` when it doesn't), populated for table items like `keybindings`.
    let overlayValue: Any?
    let source: SettingSource
    let doc: String
    let options: [String]
    let min: Double?
    let max: Double?
    /// For a cell of the notification matrix: the state (row) and the field (column).
    let row: String?
    let column: String?
    /// Why settings.toml's value for this setting was left out, if it was.
    let warning: String?

    init?(json: [String: Any]) {
        guard let key = jsonString(json["key"]),
              let kind = jsonString(json["kind"]).flatMap(SettingKind.init(rawValue:))
        else { return nil }
        self.key = key
        self.kind = kind
        section = jsonString(json["section"]) ?? ""
        label = jsonString(json["label"]) ?? key
        value = json["value"]
        defaultValue = json["default"]
        fileValue = json["file_value"] is NSNull ? nil : json["file_value"]
        overlayValue = json["overlay_value"] is NSNull ? nil : json["overlay_value"]
        source = jsonString(json["source"]).flatMap(SettingSource.init(rawValue:)) ?? .default
        doc = jsonString(json["doc"]) ?? ""
        options = (json["options"] as? [String]) ?? []
        min = jsonDouble(json["min"])
        max = jsonDouble(json["max"])
        row = jsonString(json["row"])
        column = jsonString(json["column"])
        warning = jsonString(json["warning"])
    }

    /// Whether settings.toml sets this option, so that Reset has something to remove.
    var isOverridden: Bool { source == .overlay }

    /// Whether the option may be unset (its default is null), as the font faces are.
    var isNullable: Bool { defaultValue is NSNull }

    /// The value as the text field or popup shows it.
    var text: String {
        if let s = value as? String { return s }
        if let list = value as? [String] { return list.joined(separator: ", ") }
        if let n = value as? NSNumber, kind == .float { return SettingNumber.format(n.doubleValue) }
        if let n = value as? NSNumber, kind != .bool { return n.stringValue }
        return ""
    }
}

struct SettingSection: Equatable, Identifiable {
    let id: String
    let label: String
}

/// A line above the form: what the config file's state means for the edits.
struct SettingsNotice: Equatable {
    let text: String
    let isError: Bool
}

/// The whole window: `thurm_settings_json`.
struct SettingsDocument {
    let configPath: String
    let overlayPath: String
    let configReadOnly: Bool
    let overlayExists: Bool
    let sections: [SettingSection]
    let settings: [SettingItem]
    let warnings: [String]
    /// Why `config.toml` does not load, if it does not.
    let error: String?

    /// Precomputed caches so SwiftUI `body`, search, and sidebar redraws run in O(1) without
    /// scanning or lowercasing on every render/keystroke.
    private let settingsByKey: [String: SettingItem]
    private let sectionLabelsById: [String: String]
    /// The sections that have settings, in the window's order.
    let populatedSections: [SettingSection]
    /// Pre-split subgroups per section id.
    let groupsBySection: [String: [SettingGroup]]
    /// Sections that contain at least one override in `settings.toml`.
    let overriddenSections: Set<String>
    /// Number of overridden settings per section id.
    let overriddenCountBySection: [String: Int]
    private let searchIndex: [(item: SettingItem, haystack: String)]

    init?(json text: String) {
        guard let root = JSON.decode(text) as? [String: Any] else { return nil }
        configPath = jsonString(root["config_path"]) ?? ""
        overlayPath = jsonString(root["overlay_path"]) ?? ""
        configReadOnly = jsonBool(root["config_read_only"]) ?? false
        overlayExists = jsonBool(root["overlay_exists"]) ?? false
        let decodedSections: [SettingSection] = (root["sections"] as? [[String: Any]] ?? []).compactMap { s in
            guard let id = jsonString(s["id"]) else { return nil }
            return SettingSection(id: id, label: jsonString(s["label"]) ?? id)
        }
        let decodedSettings = (root["settings"] as? [[String: Any]] ?? []).compactMap(SettingItem.init(json:))
        sections = decodedSections
        settings = decodedSettings
        warnings = root["warnings"] as? [String] ?? []
        error = jsonString(root["error"])

        var byKey: [String: SettingItem] = [:]
        byKey.reserveCapacity(decodedSettings.count)
        var itemsBySection: [String: [SettingItem]] = [:]
        var overriddenCounts: [String: Int] = [:]
        for item in decodedSettings {
            byKey[item.key] = item
            itemsBySection[item.section, default: []].append(item)
            if item.isOverridden {
                overriddenCounts[item.section, default: 0] += 1
            }
        }
        settingsByKey = byKey

        var labelsById: [String: String] = [:]
        labelsById.reserveCapacity(decodedSections.count)
        for section in decodedSections {
            labelsById[section.id] = section.label
        }
        sectionLabelsById = labelsById

        populatedSections = decodedSections.filter { !(itemsBySection[$0.id]?.isEmpty ?? true) }

        var splitGroups: [String: [SettingGroup]] = [:]
        splitGroups.reserveCapacity(populatedSections.count)
        for section in populatedSections {
            splitGroups[section.id] = SettingGroups.split(itemsBySection[section.id] ?? [])
        }
        groupsBySection = splitGroups

        overriddenCountBySection = overriddenCounts
        overriddenSections = Set(overriddenCounts.keys)

        searchIndex = decodedSettings.map { item in
            let sectionLabel = labelsById[item.section] ?? item.section
            return (item: item, haystack: SettingsSearch.haystack(item: item, sectionLabel: sectionLabel))
        }
    }

    func setting(forKey key: String) -> SettingItem? {
        settingsByKey[key]
    }

    func label(ofSection id: String) -> String {
        sectionLabelsById[id] ?? id
    }

    /// Pre-split subgroups for `sectionId`, or `[]` if missing.
    func groups(forSection sectionId: String) -> [SettingGroup] {
        groupsBySection[sectionId] ?? []
    }

    /// The settings matching `query` (see `SettingsSearch`), grouped by section in order.
    func groups(matching query: String) -> [(section: SettingSection, items: [SettingItem])] {
        let words = SettingsSearch.words(query)
        let matches: [SettingItem]
        if words.isEmpty {
            matches = settings
        } else {
            matches = searchIndex.compactMap { entry in
                words.allSatisfy { entry.haystack.contains($0) } ? entry.item : nil
            }
        }
        var bySection: [String: [SettingItem]] = [:]
        for item in matches {
            bySection[item.section, default: []].append(item)
        }
        return populatedSections.compactMap { section in
            guard let items = bySection[section.id], !items.isEmpty else { return nil }
            return (section: section, items: items)
        }
    }

    /// The file to edit a value the window can't: where it is set now. A list or table in
    /// settings.toml replaces config.toml's whole, so one config.toml sets is edited there.
    func editPath(for item: SettingItem) -> String {
        item.source == .file ? configPath : overlayPath
    }

    /// What the file state means for the edits, in one line; nil when there is nothing to say.
    var notice: SettingsNotice? {
        var parts: [String] = []
        if let error {
            parts.append("config.toml could not be loaded (\(error)). Thurm uses the defaults until it is fixed.")
        } else if configReadOnly {
            parts.append("config.toml is read-only (another tool manages it). Changes are saved to settings.toml.")
        }
        if let first = warnings.first {
            let more = warnings.count > 1 ? " (+\(warnings.count - 1) more)" : ""
            parts.append("Ignored in settings.toml: \(first)\(more).")
        }
        guard !parts.isEmpty else { return nil }
        return SettingsNotice(text: parts.joined(separator: " "), isError: error != nil)
    }
}

/// The text a setting shows in a form.
enum SettingText {
    static let summaryLimit = 90

    /// The first sentence of a setting's doc, cut at a word boundary past `limit` characters.
    static func summary(_ text: String, limit: Int = summaryLimit) -> String {
        let trimmed = text.trimmingCharacters(in: .whitespacesAndNewlines)
        var sentence = trimmed
        var index = trimmed.startIndex
        while index < trimmed.endIndex {
            let next = trimmed.index(after: index)
            if ".!?".contains(trimmed[index]), next == trimmed.endIndex || trimmed[next].isWhitespace {
                sentence = String(trimmed[...index])
                break
            }
            index = next
        }
        guard sentence.count > limit else { return sentence }
        let cut = sentence.prefix(limit)
        guard let space = cut.lastIndex(of: " ") else { return cut + "\u{2026}" }
        return String(cut[..<space]) + "\u{2026}"
    }

    /// An enum value as a label: `copy-paste` reads as "Copy paste".
    static func optionTitle(_ value: String) -> String {
        let spaced = value.replacingOccurrences(of: "-", with: " ").replacingOccurrences(of: "_", with: " ")
        return spaced.prefix(1).uppercased() + spaced.dropFirst()
    }
}

/// The subgroups of a section's rows: a heading for each table of keys that shares a section
/// with others (`colors.*`, `cursor.*` in Appearance), and the notification matrix.
struct SettingGroup {
    let heading: String?
    let items: [SettingItem]

    var isMatrix: Bool { items.contains { $0.row != nil } }
}

enum SettingGroups {
    private static let tables = [
        "colors": "Colors",
        "cursor": "Cursor",
        "ssh_agent": "SSH Agent",
        "ssh_agent_socket": "SSH Agent",
        "tailscale": "Tailscale",
    ]
    private static let headingOrder = ["Theme", "Colors", "Cursor", "SSH Agent"]

    static func heading(for item: SettingItem) -> String? {
        if item.key == "colors.theme" { return "Theme" }
        let table = item.key.split(separator: ".").first.map(String.init) ?? ""
        return tables[table]
    }

    /// The groups of `items` in the order they show: plain rows first, by heading, then the matrix.
    static func split(_ items: [SettingItem]) -> [SettingGroup] {
        var headings: [String?] = []
        var buckets: [String: [SettingItem]] = [:]
        for item in items where item.row == nil {
            let heading = heading(for: item)
            let key = heading ?? ""
            if buckets[key] == nil { headings.append(heading) }
            buckets[key, default: []].append(item)
        }
        func rank(_ heading: String?) -> Int {
            guard let heading else { return 0 }
            return headingOrder.firstIndex(of: heading).map { $0 + 1 } ?? headingOrder.count + 1
        }
        let ordered = headings.enumerated()
            .sorted { (rank($0.element), $0.offset) < (rank($1.element), $1.offset) }
            .map(\.element)
        var groups = ordered.map { SettingGroup(heading: $0, items: buckets[$0 ?? ""] ?? []) }
        let matrix = items.filter { $0.row != nil }
        if !matrix.isEmpty { groups.append(SettingGroup(heading: "States", items: matrix)) }
        return groups
    }
}

/// Groups populated Settings sections into native System Settings sidebar clusters while preserving
/// every section (unknown or future sections cleanly fall into the last group).
enum SettingsSidebarGroups {
    static let groupOrder: [[String]] = [
        ["appearance", "font", "window"],
        ["terminal", "keys", "quick_terminal", "notifications"],
        ["session", "agents", "programs", "ai", "plugins"],
        ["remotes", "security", "updates"],
    ]

    static func grouped(_ sections: [SettingSection]) -> [[SettingSection]] {
        guard !sections.isEmpty else { return [] }
        var byID: [String: [SettingSection]] = [:]
        var knownIDs = Set<String>()
        for group in groupOrder {
            knownIDs.formUnion(group)
        }
        var unknown: [SettingSection] = []
        for section in sections {
            if knownIDs.contains(section.id) {
                byID[section.id, default: []].append(section)
            } else {
                unknown.append(section)
            }
        }
        var result: [[SettingSection]] = []
        for (index, groupIDs) in groupOrder.enumerated() {
            var bucket: [SettingSection] = []
            for id in groupIDs {
                if let matched = byID[id] {
                    bucket.append(contentsOf: matched)
                }
            }
            if index == groupOrder.count - 1 {
                bucket.append(contentsOf: unknown)
            }
            if !bucket.isEmpty {
                result.append(bucket)
            }
        }
        return result
    }
}

/// Compact metadata for enum settings rendered as capsule segmented pills instead of popup menus.
struct SettingSegmentedChoice: Equatable, Identifiable {
    let value: String
    let label: String
    let symbol: String?

    var id: String { value }
}

enum SettingSegmentedCatalog {
    static let supportedKeys: Set<String> = [
        "cursor.style",
        "window.animation_speed",
        "window.padding_extend",
        "session.quit",
        "updates.channel",
        "terminal.custom_url_schemes",
        "window.option_as_alt",
    ]

    static func choices(for item: SettingItem) -> [SettingSegmentedChoice]? {
        guard item.kind == .enum, supportedKeys.contains(item.key), !item.options.isEmpty else {
            return nil
        }
        return item.options.map { option in
            SettingSegmentedChoice(
                value: option,
                label: shortLabel(for: item.key, option: option),
                symbol: symbol(for: item.key, option: option)
            )
        }
    }

    private static func shortLabel(for key: String, option: String) -> String {
        switch (key, option) {
        case ("window.padding_extend", "automatic"), ("window.option_as_alt", "automatic"):
            return "Auto"
        default:
            return SettingText.optionTitle(option)
        }
    }

    private static func symbol(for key: String, option: String) -> String? {
        guard key == "cursor.style" else { return nil }
        switch option {
        case "block": return "square.fill"
        case "beam": return "character.cursor.ibeam"
        case "underline": return "underline"
        default: return nil
        }
    }
}

/// The SF Symbol of each section's tile in the sidebar.
enum SettingsSectionIcons {
    private static let symbols = [
        "appearance": "paintpalette",
        "font": "textformat",
        "window": "macwindow",
        "terminal": "terminal",
        "session": "clock.arrow.circlepath",
        "security": "lock.shield",
        "notifications": "bell.badge",
        "agents": "sparkles",
        "ai": "apple.intelligence",
        "programs": "app.badge",
        "plugins": "puzzlepiece.extension",
        "updates": "arrow.down.circle",
        "quick_terminal": "rectangle.topthird.inset.filled",
        "keys": "keyboard",
        "remotes": "network",
    ]

    static func symbol(for section: String) -> String {
        symbols[section] ?? "gearshape"
    }
}

/// The sounds a notification can play: `default`, `none`, and the sound files of the system and
/// of the user (`~/Library/Sounds`), by name.
enum SystemSounds {
    /// The file types `NSSound(named:)` plays from the sound folders.
    static let extensions: Set<String> = ["aiff", "aif", "aifc", "caf", "wav", "mp3", "m4a", "snd"]

    static func names(in directories: [String] = ["/System/Library/Sounds",
                                                  FileManager.default.homeDirectoryForCurrentUser
                                                      .appendingPathComponent("Library/Sounds").path]) -> [String] {
        var names = Set<String>()
        for directory in directories {
            let urls = (try? FileManager.default.contentsOfDirectory(
                at: URL(fileURLWithPath: directory), includingPropertiesForKeys: [.isRegularFileKey],
                options: .skipsHiddenFiles)) ?? []
            for url in urls where extensions.contains(url.pathExtension.lowercased()) {
                guard (try? url.resourceValues(forKeys: [.isRegularFileKey]).isRegularFile) == true else { continue }
                names.insert(url.deletingPathExtension().lastPathComponent)
            }
        }
        return names.sorted()
    }
}

/// A list setting as one text field: its elements comma-separated. A list that wouldn't come back
/// unchanged through that (an element with a comma, surrounding spaces, or nothing in it) is edited
/// in the file instead.
enum SettingList {
    static func elements(_ value: Any?) -> [String] {
        (value as? [Any])?.compactMap { $0 as? String } ?? []
    }

    static func isEditableAsText(_ value: Any?) -> Bool {
        let list = elements(value)
        return parse(list.joined(separator: ", ")) == list
    }

    static func parse(_ text: String) -> [String] {
        text.split(separator: ",").map { $0.trimmingCharacters(in: .whitespaces) }.filter { !$0.isEmpty }
    }
}

/// Pure validation & normalization helpers for `terminal.trusted_url_schemes` in Settings.
enum TrustedURLSchemeList {
    static let maxCount = 256

    /// Validates `raw` against RFC 3986 scheme syntax (`[a-z][a-z0-9+.-]*`), rejects blocked
    /// dangerous schemes, prompt-only network/remote-shell schemes, and `http`/`https`, and
    /// returns the lowercase ASCII scheme.
    static func normalize(_ raw: String) -> String? {
        var trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        if trimmed.hasSuffix("://") {
            trimmed = String(trimmed.dropLast(3))
        } else if trimmed.hasSuffix(":") {
            trimmed = String(trimmed.dropLast(1))
        }
        guard let lower = TerminalURLPolicy.normalizeRFC3986Scheme(trimmed),
              !TerminalURLPolicy.blockedSchemes.contains(lower),
              !TerminalURLPolicy.promptOnlySchemes.contains(lower),
              !TerminalURLPolicy.alwaysAllowedSchemes.contains(lower)
        else { return nil }
        return lower
    }

    static func adding(_ raw: String, to existing: [String]) -> [String]? {
        guard let normalized = normalize(raw), existing.count < maxCount else { return nil }
        var out = existing.compactMap(normalize)
        if !out.contains(normalized) {
            out.append(normalized)
        }
        return out
    }

    static func removing(_ scheme: String, from existing: [String]) -> [String] {
        let lower = scheme.lowercased()
        return existing.filter { $0.lowercased() != lower }
    }
}

/// Search over settings: a query matches when each of its words appears in the setting's label,
/// key, comment or section (case-insensitively).
enum SettingsSearch {
    static func words(_ query: String) -> [String] {
        query.lowercased().components(separatedBy: .whitespaces).filter { !$0.isEmpty }
    }

    static func haystack(item: SettingItem, sectionLabel: String) -> String {
        [item.label, item.key, item.doc, sectionLabel]
            .joined(separator: " ")
            .lowercased()
    }

    static func matches(_ items: [SettingItem], query: String, sectionLabel: (String) -> String) -> [SettingItem] {
        let queryWords = words(query)
        guard !queryWords.isEmpty else { return items }
        return items.filter { item in
            let text = haystack(item: item, sectionLabel: sectionLabel(item.section))
            return queryWords.allSatisfy { text.contains($0) }
        }
    }
}

/// The numbers a number control takes and gives back.
enum SettingNumber {
    /// The number typed into a field (`,` or `.` as the decimal separator); nil unless it is finite.
    static func parse(_ text: String) -> Double? {
        let normalized = text.trimmingCharacters(in: .whitespaces).replacingOccurrences(of: ",", with: ".")
        guard let value = Double(normalized), value.isFinite else { return nil }
        return value
    }

    /// The decimals a `float` setting keeps.
    static let decimals = 2

    /// The value saved for `number` in a control of `kind`: whole numbers for `int`, two
    /// decimals for `float` (rounded). Nil when the number cannot be saved for that kind.
    static func value(_ number: Double, kind: SettingKind) -> Any? {
        guard number.isFinite else { return nil }
        switch kind {
        case .int:
            let whole = number.rounded()
            // Stay well inside Int, so the conversion cannot trap.
            guard abs(whole) < 9.0e18 else { return nil }
            return Int(whole)
        case .float:
            return rounded(number)
        default:
            return number
        }
    }

    /// `number` to `decimals` places.
    static func rounded(_ number: Double) -> Double {
        let scale = pow(10, Double(decimals))
        return (number * scale).rounded() / scale
    }

    /// `number` as a control shows it: at most `decimals` places, no trailing zeros.
    static func format(_ number: Double) -> String {
        var text = String(format: "%.\(decimals)f", rounded(number))
        if text.contains(".") {
            while text.hasSuffix("0") { text.removeLast() }
            if text.hasSuffix(".") { text.removeLast() }
        }
        return text == "-0" ? "0" : text
    }
}

/// `#rrggbb`, `rrggbb`, `0xrrggbb` or `#rgb`, as the config takes colors.
enum HexColor {
    static func parse(_ text: String) -> (red: Int, green: Int, blue: Int)? {
        var hex = text.trimmingCharacters(in: .whitespaces)
        if hex.hasPrefix("#") { hex.removeFirst() } else if hex.hasPrefix("0x") { hex.removeFirst(2) }
        if hex.count == 3 {
            hex = hex.map { "\($0)\($0)" }.joined()
        }
        guard hex.count == 6, let value = UInt32(hex, radix: 16) else { return nil }
        return (Int(value >> 16 & 0xFF), Int(value >> 8 & 0xFF), Int(value & 0xFF))
    }

    static func format(red: Int, green: Int, blue: Int) -> String {
        String(format: "#%02x%02x%02x", red, green, blue)
    }
}

/// A `[[remote]]` host, as the `remote` setting's value lists it.
struct RemoteHostEntry: Equatable, Identifiable {
    let name: String
    /// The ssh target.
    let target: String
    let enabled: Bool
    /// `ask`, `always` or `never`.
    let clipboardRead: String
    /// Its daemon's tailnet address, when it is reached over the tailnet instead of ssh.
    let tailnet: String?
    /// Its `localhost` links open through a forward (`forward_links`).
    let forwardLinks: Bool
    /// Sidebar icon preset id or SF Symbol name (`nil` = default globe).
    let icon: String?

    var id: String { name }

    static let clipboardChoices = ["ask", "always", "never"]

    init(name: String, target: String, enabled: Bool = true, clipboardRead: String = "ask", tailnet: String? = nil,
         forwardLinks: Bool = true, icon: String? = nil) {
        self.name = name
        self.target = target
        self.enabled = enabled
        self.clipboardRead = clipboardRead
        self.tailnet = tailnet
        self.forwardLinks = forwardLinks
        self.icon = icon
    }

    init?(json: [String: Any]) {
        guard let name = jsonString(json["name"]) else { return nil }
        let icon = jsonString(json["icon"])?.trimmingCharacters(in: .whitespacesAndNewlines)
        self.init(name: name, target: jsonString(json["host"]) ?? "", enabled: jsonBool(json["enabled"]) ?? true,
                  clipboardRead: jsonString(json["clipboard_read"]) ?? "ask", tailnet: jsonString(json["tailnet"]),
                  forwardLinks: jsonBool(json["forward_links"]) ?? true,
                  icon: (icon?.isEmpty == false) ? icon : nil)
    }

    /// The hosts of the `remote` setting's value (none when it is unset).
    static func entries(_ value: Any?) -> [RemoteHostEntry] {
        (value as? [[String: Any]] ?? []).compactMap(RemoteHostEntry.init(json:))
    }
}

/// Typed setting value carried by Command Palette actions so toggles/enums work identically on
/// writable configs, read-only Nix/Home-Manager configs, and 3-part keys via `thurm_settings_set`.
enum SettingPaletteValue: Equatable {
    case bool(Bool)
    case string(String)

    var anyValue: Any {
        switch self {
        case .bool(let v): return v
        case .string(let v): return v
        }
    }
}

/// Pure descriptor generated from `SettingsDocument` for Command Palette unified settings actions.
struct SettingsPaletteActionDescriptor: Equatable {
    enum Operation: Equatable {
        case setValue(key: String, value: SettingPaletteValue)
        case openInSettings(key: String)
    }

    let key: String
    let section: String
    let title: String
    let detail: String
    let searchText: String
    let shortcut: String
    let operation: Operation
}

/// Generates live, non-blocking Command Palette action descriptors directly from `SettingsDocument`.
enum SettingsPaletteActions {
    static func generate(from doc: SettingsDocument) -> [SettingsPaletteActionDescriptor] {
        var out: [SettingsPaletteActionDescriptor] = []
        for item in doc.settings {
            let sectionLabel = doc.label(ofSection: item.section)
            let displayLabel = item.row.map { "\(item.label) (\($0.capitalized))" } ?? item.label
            let baseSearch = "\(item.label) \(item.key) \(sectionLabel) \(item.doc)"

            switch item.kind {
            case .bool:
                let current = (item.value as? NSNumber)?.boolValue == true
                let next = !current
                let transition = current ? "On \u{2192} Off" : "Off \u{2192} On"
                let detail = item.row == nil ? "Setting \u{00B7} \(sectionLabel)" : "Setting \u{00B7} \(sectionLabel) \u{00B7} \(SettingText.optionTitle(item.row ?? ""))"
                out.append(SettingsPaletteActionDescriptor(
                    key: item.key,
                    section: item.section,
                    title: "Setting: \(displayLabel) (\(transition))",
                    detail: detail,
                    searchText: "Setting \(displayLabel) \(baseSearch) toggle \(current ? "off disable" : "on enable")",
                    shortcut: current ? "On" : "Off",
                    operation: .setValue(key: item.key, value: .bool(next))
                ))

            case .enum where !item.options.isEmpty:
                let current = item.text
                let idx = item.options.firstIndex(of: current) ?? -1
                let next = item.options[(idx + 1) % item.options.count]
                let currentTitle = current.isEmpty ? "Default" : SettingText.optionTitle(current)
                let nextTitle = SettingText.optionTitle(next)
                out.append(SettingsPaletteActionDescriptor(
                    key: item.key,
                    section: item.section,
                    title: "Setting: \(displayLabel) (\(currentTitle) \u{2192} \(nextTitle))",
                    detail: "Setting \u{00B7} \(sectionLabel)",
                    searchText: "Setting \(displayLabel) \(baseSearch) \(current) \(next) cycle",
                    shortcut: currentTitle,
                    operation: .setValue(key: item.key, value: .string(next))
                ))
                for option in item.options {
                    let optionTitle = SettingText.optionTitle(option)
                    out.append(SettingsPaletteActionDescriptor(
                        key: item.key,
                        section: item.section,
                        title: "Setting: \(displayLabel): \(optionTitle)",
                        detail: "Setting \u{00B7} \(sectionLabel)",
                        searchText: "Setting \(displayLabel) \(optionTitle) \(option) \(baseSearch)",
                        shortcut: option == current ? "current" : "",
                        operation: .setValue(key: item.key, value: .string(option))
                    ))
                }

            default:
                let summary = item.kind == .table ? "Edit in Settings" : (item.text.isEmpty ? sectionLabel : "\(sectionLabel) \u{00B7} \(item.text)")
                out.append(SettingsPaletteActionDescriptor(
                    key: item.key,
                    section: item.section,
                    title: "Setting: \(displayLabel)\u{2026}",
                    detail: "Setting \u{00B7} \(summary)",
                    searchText: "Setting Open \(displayLabel) \(baseSearch) \(item.text)",
                    shortcut: "",
                    operation: .openInSettings(key: item.key)
                ))
            }
        }
        return out
    }
}
