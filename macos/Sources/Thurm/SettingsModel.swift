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
    /// Non-secret profile summary objects, populated for the `wireguard` setting.
    let profiles: [[String: Any]]?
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
        profiles = json["profiles"] as? [[String: Any]]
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

    /// Configured `[wireguard.<name>]` tunnel profiles (redacted, never containing raw keys).
    var wireguardProfiles: [WireGuardProfileEntry] {
        WireGuardProfileEntry.entries(from: setting(forKey: "wireguard"), configReadOnly: configReadOnly)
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
        "remote": "Remote Hosts",
        "push": "Push Relay",
        "ios": "iOS Builds",
        "wireguard": "WireGuard",
        "iroh": "Iroh",
        "colors": "Colors",
        "cursor": "Cursor",
        "ssh_agent": "SSH Agent",
        "ssh_agent_socket": "SSH Agent",
        "tailscale": "Tailscale",
    ]
    private static let headingOrder = [
        "Theme", "Colors", "Cursor",
        "Permission Policy",
        "Remote Hosts", "Push Relay", "iOS Builds", "WireGuard", "Iroh", "SSH Agent", "Tailscale",
    ]

    static func heading(for item: SettingItem) -> String? {
        if item.key == "colors.theme" { return "Theme" }
        if item.key.hasPrefix("agents.policy.") { return "Permission Policy" }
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
        "agents.default_view",
        "updates.channel",
        "terminal.custom_url_schemes",
        "terminal.command_blocks_gutter",
        "terminal.command_blocks_sticky_header",
    ]

    static func choices(for item: SettingItem) -> [SettingSegmentedChoice]? {
        guard item.kind == .enum, supportedKeys.contains(item.key), !item.options.isEmpty else {
            return nil
        }
        return item.options.map { option in
            SettingSegmentedChoice(
                value: option,
                label: shortLabel(for: item.key, option: option),
                symbol: nil
            )
        }
    }

    private static func shortLabel(for key: String, option: String) -> String {
        switch (key, option) {
        case ("window.padding_extend", "automatic"):
            return "Auto"
        default:
            return SettingText.optionTitle(option)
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

enum AiApiKeyValidationError: Error, Equatable, LocalizedError, Sendable {
    case empty
    case redactedSentinel
    case controlCharacters

    var errorDescription: String? {
        switch self {
        case .empty:
            return "Enter an API key before saving."
        case .redactedSentinel:
            return "API key cannot be set to [REDACTED]."
        case .controlCharacters:
            return "API key must not contain control characters."
        }
    }
}

/// Pure rules for `[ai]` settings in `SettingsView` (`ai.api_key` redaction & `ai.provider` labels).
enum AiSettingsRules {
    static let redactedSentinel = "[REDACTED]"

    /// Never pre-fills `"[REDACTED]"` or stored secrets into the `SecureField`.
    static func initialDraft(for _: SettingItem?) -> String {
        ""
    }

    static func hasConfiguredKey(_ item: SettingItem?) -> Bool {
        guard let raw = item?.value as? String else { return false }
        return !raw.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
    }

    static func placeholder(for item: SettingItem?) -> String {
        hasConfiguredKey(item) ? "Configured (hidden)" : "Enter API key"
    }

    static func validatedKeyForSave(_ draft: String) -> Result<String, AiApiKeyValidationError> {
        let trimmed = draft.trimmingCharacters(in: .whitespacesAndNewlines)
        if trimmed.isEmpty {
            return .failure(.empty)
        }
        if trimmed == redactedSentinel {
            return .failure(.redactedSentinel)
        }
        let hasControl = draft.unicodeScalars.contains { scalar in
            let v = scalar.value
            return v <= 0x1F || v == 0x7F || (v >= 0x80 && v <= 0x9F) || v == 0x2028 || v == 0x2029
        }
        if hasControl {
            return .failure(.controlCharacters)
        }
        return .success(draft)
    }

    static func canSave(draft: String) -> Bool {
        if case .success = validatedKeyForSave(draft) { return true }
        return false
    }

    static func canClear(item: SettingItem?) -> Bool {
        guard let item else { return false }
        return item.isOverridden
    }

    static func providerLabel(_ raw: String) -> String {
        switch raw {
        case "apple": return "Apple Intelligence"
        case "ollama": return "Ollama"
        case "mlx": return "MLX"
        case "openai_compatible": return "OpenAI Compatible"
        default: return raw.isEmpty ? "Default" : SettingText.optionTitle(raw)
        }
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

/// Connection mode of a `[[remote]]` host.
enum RemoteHostMode: String, Codable, CaseIterable, Hashable, Sendable {
    case thurmd = "thurmd"
    case direct = "direct"

    var title: String {
        switch self {
        case .thurmd: return "Thurm Daemon"
        case .direct: return "Direct SSH / Mosh"
        }
    }
}

/// Transport used by a `mode = "direct"` `[[remote]]` host.
enum DirectHostTransport: String, Codable, CaseIterable, Hashable, Sendable {
    case mosh = "mosh"
    case moshOnly = "mosh_only"
    case ssh = "ssh"

    var pickerLabel: String {
        switch self {
        case .mosh: return "Mosh (SSH fallback)"
        case .moshOnly: return "Mosh only"
        case .ssh: return "SSH only"
        }
    }

    var badgeLabel: String {
        switch self {
        case .mosh: return "Direct \u{00B7} Mosh"
        case .moshOnly: return "Direct \u{00B7} Mosh Only"
        case .ssh: return "Direct \u{00B7} SSH"
        }
    }
}

/// Pure validation rules for direct SSH/Mosh `[[remote]]` host configuration in Settings.
enum DirectHostValidation {
    private static func isUnsafeUnicodeScalar(_ scalar: UnicodeScalar) -> Bool {
        let v = scalar.value
        if v <= 0x1F || v == 0x7F || (v >= 0x80 && v <= 0x9F) {
            return true
        }
        switch scalar.properties.generalCategory {
        case .control, .format, .lineSeparator, .paragraphSeparator:
            return true
        default:
            break
        }
        switch v {
        case 0x00AD,
             0x0600...0x0605,
             0x061C,
             0x06DD,
             0x070F,
             0x0890...0x0891,
             0x08E2,
             0x180E,
             0x200B...0x200F,
             0x2028...0x202E,
             0x2060...0x2064,
             0x2066...0x206F,
             0xFEFF,
             0xFFF9...0xFFFB,
             0x110BD,
             0x110CD,
             0x13430...0x1343F,
             0x1BCA0...0x1BCA3,
             0x1D173...0x1D17A,
             0xE0001,
             0xE0020...0xE007F:
            return true
        default:
            return false
        }
    }

    static func validateUser(_ raw: String) -> String? {
        let u = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        if u.isEmpty { return nil }
        if u.hasPrefix("-") {
            return "SSH user must not start with '-'."
        }
        for scalar in u.unicodeScalars {
            if scalar.properties.isWhitespace || isUnsafeUnicodeScalar(scalar)
                || scalar == "@" || scalar == ":" || scalar == "/"
                || scalar == "'" || scalar == "\\" || scalar == "\""
                || scalar == "%" || scalar == "$" {
                return "SSH user contains invalid characters."
            }
        }
        return nil
    }

    static func validateIdentityFile(_ raw: String) -> String? {
        let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        if trimmed.isEmpty { return nil }
        if raw.unicodeScalars.contains(where: isUnsafeUnicodeScalar) {
            return "Identity file path contains invalid control or format characters."
        }
        return nil
    }

    static func validateMoshServer(_ raw: String) -> String? {
        if raw.unicodeScalars.contains(where: isUnsafeUnicodeScalar) {
            return "Mosh server path must not contain control or format characters."
        }
        let s = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        if s.isEmpty { return nil }
        if s.hasPrefix("-") {
            return "Mosh server path must not start with '-'."
        }
        for scalar in s.unicodeScalars {
            let v = scalar.value
            let ok = (v >= 0x41 && v <= 0x5A)
                || (v >= 0x61 && v <= 0x7A)
                || (v >= 0x30 && v <= 0x39)
                || scalar == "." || scalar == "_" || scalar == "/" || scalar == "~" || scalar == "-"
            if !ok {
                return "Mosh server path may only contain ASCII letters, digits, and . _ / ~ -"
            }
        }
        if s.split(separator: "/").contains("..") {
            return "Mosh server path must not contain '..' segments."
        }
        return nil
    }

    static func validateMoshPorts(_ raw: String) -> String? {
        let s = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        if s.isEmpty { return nil }
        func parsePort(_ part: Substring) -> Int? {
            guard !part.isEmpty, part.unicodeScalars.allSatisfy({ $0.value >= 0x30 && $0.value <= 0x39 }),
                  let p = Int(part), (1...65535).contains(p) else { return nil }
            return p
        }
        let parts = s.split(separator: ":", omittingEmptySubsequences: false)
        switch parts.count {
        case 1:
            guard parsePort(parts[0]) != nil else {
                return "Mosh ports must be a port (1–65535) or START:END range."
            }
        case 2:
            guard let start = parsePort(parts[0]), let end = parsePort(parts[1]), start <= end else {
                return "Mosh port range must be START:END with 1 ≤ START ≤ END ≤ 65535."
            }
        default:
            return "Mosh ports must be a port (1–65535) or START:END range."
        }
        return nil
    }

    static func validateHostKeyFingerprint(_ raw: String) -> String? {
        if raw.unicodeScalars.contains(where: isUnsafeUnicodeScalar) {
            return "Host key fingerprint must not contain control or format characters."
        }
        let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        guard trimmed.hasPrefix("SHA256:") else {
            return "Host key fingerprint must start with \"SHA256:\"."
        }
        let b64 = String(trimmed.dropFirst("SHA256:".count))
        guard !b64.isEmpty,
              !b64.unicodeScalars.contains(where: { $0.properties.isWhitespace || isUnsafeUnicodeScalar($0) })
        else {
            return "Host key fingerprint must be SHA256:<base64> without whitespace."
        }
        let rem = b64.count % 4
        guard rem != 1 else {
            return "Host key fingerprint is not valid base64."
        }
        let padded = rem == 0 ? b64 : b64 + String(repeating: "=", count: 4 - rem)
        guard let decoded = Data(base64Encoded: padded), decoded.count == 32 else {
            return "Host key fingerprint must decode to a 32-byte SHA-256 digest."
        }
        return nil
    }

    static func validateCombination(
        transport: DirectHostTransport,
        wireguard: String?,
        user: String? = nil,
        identityFile: String? = nil,
        moshServer: String? = nil,
        moshPorts: String? = nil
    ) -> String? {
        _ = wireguard
        let ms = moshServer?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
        let mp = moshPorts?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
        if transport == .ssh {
            if !ms.isEmpty {
                return "Mosh server path cannot be set when transport is SSH only."
            }
            if !mp.isEmpty {
                return "Mosh port range cannot be set when transport is SSH only."
            }
        }
        if let user, let err = validateUser(user) { return err }
        if let identityFile, let err = validateIdentityFile(identityFile) { return err }
        if let err = validateMoshServer(ms) { return err }
        if let err = validateMoshPorts(mp) { return err }
        return nil
    }
}

/// A `[[remote]]` host, as the `remote` setting's value lists it.
struct RemoteHostEntry: Equatable, Hashable, Identifiable, Sendable {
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
    /// Named `[wireguard.<name>]` tunnel profile, when connections route over WireGuard.
    let wireguard: String?
    /// Iroh peer-to-peer QUIC EndpointId (64-char lowercase hex), when configured on `[[remote]]`.
    let irohEndpointId: String?
    /// Optional custom `https://` Iroh relay URL for this `[[remote]]`.
    let irohRelayUrl: String?
    /// `thurmd` (remote daemon) vs `direct` (pure-Rust SSH/Mosh).
    let mode: RemoteHostMode
    /// Direct transport (`mosh`, `mosh_only`, `ssh`); `nil` defaults to `.mosh` in direct mode.
    let transport: DirectHostTransport?
    /// Optional SSH user override for direct hosts.
    let user: String?
    /// Optional private key path for direct hosts.
    let identityFile: String?
    /// Pinned SHA-256 host key fingerprints for direct hosts.
    let hostKeys: [String]
    /// Optional remote `mosh-server` path for direct hosts.
    let moshServer: String?
    /// Optional UDP port or `START:END` range for direct hosts.
    let moshPorts: String?

    var id: String { name }

    var isDirect: Bool { mode == .direct }
    var hasIroh: Bool { irohEndpointId != nil }
    var effectiveTransport: DirectHostTransport { transport ?? .mosh }
    var effectiveForwardLinks: Bool { mode == .thurmd && forwardLinks }
    var directBadgeLabel: String { effectiveTransport.badgeLabel }

    static let clipboardChoices = ["ask", "always", "never"]

    init(
        name: String,
        target: String,
        enabled: Bool = true,
        clipboardRead: String = "ask",
        tailnet: String? = nil,
        forwardLinks: Bool = true,
        icon: String? = nil,
        wireguard: String? = nil,
        irohEndpointId: String? = nil,
        irohRelayUrl: String? = nil,
        mode: RemoteHostMode = .thurmd,
        transport: DirectHostTransport? = nil,
        user: String? = nil,
        identityFile: String? = nil,
        hostKeys: [String] = [],
        moshServer: String? = nil,
        moshPorts: String? = nil
    ) {
        self.name = name
        self.target = target
        self.enabled = enabled
        self.clipboardRead = clipboardRead
        self.tailnet = tailnet
        self.forwardLinks = forwardLinks
        self.icon = icon
        self.wireguard = wireguard
        self.irohEndpointId = irohEndpointId
        self.irohRelayUrl = irohRelayUrl
        self.mode = mode
        self.transport = transport
        self.user = user
        self.identityFile = identityFile
        self.hostKeys = hostKeys
        self.moshServer = moshServer
        self.moshPorts = moshPorts
    }

    init?(json: [String: Any]) {
        guard let name = jsonString(json["name"]) else { return nil }
        let icon = Self.nonEmptyTrimmed(json["icon"])
        let wg = Self.nonEmptyTrimmed(json["wireguard"])
        let irohDict = json["iroh"] as? [String: Any]
        let irohId = Self.nonEmptyTrimmed(irohDict?["endpoint_id"])
        let irohRelay = Self.nonEmptyTrimmed(irohDict?["relay_url"])
        let mode = jsonString(json["mode"]).flatMap(RemoteHostMode.init(rawValue:)) ?? .thurmd
        let transport = jsonString(json["transport"]).flatMap(DirectHostTransport.init(rawValue:))
        let user = Self.nonEmptyTrimmed(json["user"])
        let identityFile = Self.nonEmptyTrimmed(json["identity_file"])
        let hostKeys = (json["host_keys"] as? [Any])?.compactMap { Self.nonEmptyTrimmed($0) } ?? []
        let moshServer = Self.nonEmptyTrimmed(json["mosh_server"])
        let moshPorts = Self.nonEmptyTrimmed(json["mosh_ports"])
        let forwardLinks = mode == .direct ? false : (jsonBool(json["forward_links"]) ?? true)
        self.init(
            name: name,
            target: jsonString(json["host"]) ?? "",
            enabled: jsonBool(json["enabled"]) ?? true,
            clipboardRead: jsonString(json["clipboard_read"]) ?? "ask",
            tailnet: jsonString(json["tailnet"]),
            forwardLinks: forwardLinks,
            icon: icon,
            wireguard: wg,
            irohEndpointId: irohId,
            irohRelayUrl: irohRelay,
            mode: mode,
            transport: transport,
            user: user,
            identityFile: identityFile,
            hostKeys: hostKeys,
            moshServer: moshServer,
            moshPorts: moshPorts
        )
    }

    private static func nonEmptyTrimmed(_ raw: Any?) -> String? {
        guard let s = jsonString(raw)?.trimmingCharacters(in: .whitespacesAndNewlines), !s.isEmpty else {
            return nil
        }
        return s
    }

    /// The hosts of the `remote` setting's value (none when it is unset).
    static func entries(_ value: Any?) -> [RemoteHostEntry] {
        (value as? [[String: Any]] ?? []).compactMap(RemoteHostEntry.init(json:))
    }
}

/// Non-secret summary of a `[wireguard.<name>]` tunnel profile decoded from `SettingsDocument`.
/// Never stores or exposes raw `private_key` or `preshared_key` material.
struct WireGuardProfileEntry: Equatable, Identifiable, Sendable {
    let name: String
    let endpoint: String?
    let serverPublicKey: String?
    let address: String?
    let configFile: String?
    let privateKeyFile: String?
    let presharedKeyFile: String?
    let mtu: Int?
    let persistentKeepalive: Int?
    let allowedIPs: [String]?
    let hasPrivateKey: Bool
    let hasPresharedKey: Bool
    let source: SettingSource
    let inFile: Bool
    let inOverlay: Bool
    /// `true` when `config.toml` defines this profile and `config.toml` is read-only.
    let inReadOnlyBase: Bool

    var id: String { name }

    /// `true` when defined only in a read-only `config.toml` (cannot be edited/removed in place).
    var fromReadOnlyBase: Bool {
        inReadOnlyBase && !inOverlay
    }

    /// `true` when defined in a read-only `config.toml` and overridden in `settings.toml`
    /// (removing resets only the `settings.toml` override back to `config.toml`).
    var isReadOnlyOverride: Bool {
        inReadOnlyBase && inOverlay
    }

    var isLinkedConfigFile: Bool {
        configFile?.isEmpty == false
    }

    init(
        name: String,
        endpoint: String? = nil,
        serverPublicKey: String? = nil,
        address: String? = nil,
        configFile: String? = nil,
        privateKeyFile: String? = nil,
        presharedKeyFile: String? = nil,
        mtu: Int? = nil,
        persistentKeepalive: Int? = nil,
        allowedIPs: [String]? = nil,
        hasPrivateKey: Bool = false,
        hasPresharedKey: Bool = false,
        source: SettingSource = .overlay,
        inFile: Bool = false,
        inOverlay: Bool = true,
        inReadOnlyBase: Bool = false
    ) {
        self.name = name
        self.endpoint = endpoint
        self.serverPublicKey = serverPublicKey
        self.address = address
        self.configFile = configFile
        self.privateKeyFile = privateKeyFile
        self.presharedKeyFile = presharedKeyFile
        self.mtu = mtu
        self.persistentKeepalive = persistentKeepalive
        self.allowedIPs = allowedIPs
        self.hasPrivateKey = hasPrivateKey
        self.hasPresharedKey = hasPresharedKey
        self.source = source
        self.inFile = inFile
        self.inOverlay = inOverlay
        self.inReadOnlyBase = inReadOnlyBase
    }

    /// Decodes redacted WireGuard profiles from the `wireguard` setting item.
    /// Prefers structured `profiles` metadata emitted by `thurm_settings_json()`, and falls back
    /// cleanly to `value`/`file_value`/`overlay_value` maps. Secret values are never extracted.
    static func entries(from item: SettingItem?, configReadOnly: Bool) -> [WireGuardProfileEntry] {
        guard let item else { return [] }
        if let summaries = item.profiles {
            return summaries.compactMap { summary in
                guard let name = jsonString(summary["name"]), !name.isEmpty else { return nil }
                let inFile = jsonBool(summary["in_file"]) ?? false
                let inOverlay = jsonBool(summary["in_overlay"]) ?? (jsonString(summary["source"]) == "overlay")
                let source = jsonString(summary["source"]).flatMap(SettingSource.init(rawValue:))
                    ?? (inOverlay ? .overlay : .file)
                return WireGuardProfileEntry(
                    name: name,
                    endpoint: nonEmptyString(summary["endpoint"]),
                    serverPublicKey: nonEmptyString(summary["server_public_key"]),
                    address: nonEmptyString(summary["address"]) ?? nonEmptyString(summary["client_ip"]),
                    configFile: nonEmptyString(summary["config_file"]),
                    privateKeyFile: nonEmptyString(summary["private_key_file"]),
                    presharedKeyFile: nonEmptyString(summary["preshared_key_file"]),
                    mtu: jsonInt(summary["mtu"]),
                    persistentKeepalive: jsonInt(summary["persistent_keepalive"])
                        ?? jsonInt(summary["persistent_keepalive_secs"]),
                    allowedIPs: nonEmptyStringList(summary["allowed_ips"]),
                    hasPrivateKey: jsonBool(summary["has_private_key"])
                        ?? hasKeyPresence(summary, inlineKey: "private_key", fileKey: "private_key_file"),
                    hasPresharedKey: jsonBool(summary["has_preshared_key"])
                        ?? hasKeyPresence(summary, inlineKey: "preshared_key", fileKey: "preshared_key_file"),
                    source: source,
                    inFile: inFile,
                    inOverlay: inOverlay,
                    inReadOnlyBase: inFile && configReadOnly
                )
            }
            .sorted { $0.name.localizedStandardCompare($1.name) == .orderedAscending }
        }

        guard let valueMap = item.value as? [String: Any] else { return [] }
        let fileMap = item.fileValue as? [String: Any] ?? [:]
        let overlayMap = item.overlayValue as? [String: Any] ?? [:]

        return valueMap.keys.sorted { $0.localizedStandardCompare($1) == .orderedAscending }.compactMap { name in
            guard let raw = valueMap[name] as? [String: Any] else { return nil }
            let inFile = fileMap[name] != nil
            let inOverlay = overlayMap[name] != nil || (!inFile && item.source == .overlay)
            let source: SettingSource = inOverlay ? .overlay : (inFile ? .file : item.source)
            return WireGuardProfileEntry(
                name: name,
                endpoint: nonEmptyString(raw["endpoint"]),
                serverPublicKey: nonEmptyString(raw["server_public_key"]),
                address: nonEmptyString(raw["address"]) ?? nonEmptyString(raw["client_ip"]),
                configFile: nonEmptyString(raw["config_file"]),
                privateKeyFile: nonEmptyString(raw["private_key_file"]),
                presharedKeyFile: nonEmptyString(raw["preshared_key_file"]),
                mtu: jsonInt(raw["mtu"]),
                persistentKeepalive: jsonInt(raw["persistent_keepalive"])
                    ?? jsonInt(raw["persistent_keepalive_secs"]),
                allowedIPs: nonEmptyStringList(raw["allowed_ips"]),
                hasPrivateKey: hasKeyPresence(raw, inlineKey: "private_key", fileKey: "private_key_file"),
                hasPresharedKey: hasKeyPresence(raw, inlineKey: "preshared_key", fileKey: "preshared_key_file"),
                source: source,
                inFile: inFile,
                inOverlay: inOverlay,
                inReadOnlyBase: inFile && configReadOnly
            )
        }
    }

    private static func nonEmptyString(_ raw: Any?) -> String? {
        guard let s = jsonString(raw)?.trimmingCharacters(in: .whitespacesAndNewlines), !s.isEmpty else {
            return nil
        }
        return s
    }

    private static func nonEmptyStringList(_ raw: Any?) -> [String]? {
        guard let list = raw as? [Any] else { return nil }
        let items = list.compactMap { ($0 as? String)?.trimmingCharacters(in: .whitespacesAndNewlines) }
            .filter { !$0.isEmpty }
        return items.isEmpty ? nil : items
    }

    private static func hasKeyPresence(_ dict: [String: Any], inlineKey: String, fileKey: String) -> Bool {
        if let inline = dict[inlineKey], !(inline is NSNull) {
            if let s = inline as? String {
                if !s.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty { return true }
            } else {
                return true
            }
        }
        return nonEmptyString(dict[fileKey]) != nil
    }
}

/// Pure validation, naming, payload-building, and guard rules for WireGuard tunnels in Settings.
enum WireGuardProfileRules {
    static let redactedSentinel = "[REDACTED]"
    static let minMTU = 1280
    static let maxMTU = 1420

    /// Suggests a valid `[wireguard.<name>]` identifier from a `.conf` filename or path.
    static func suggestName(fromConfFilename filename: String) -> String {
        let base = URL(fileURLWithPath: filename).lastPathComponent
        let stem: String
        if base.lowercased().hasSuffix(".conf") {
            stem = String(base.dropLast(5))
        } else {
            stem = base
        }
        var out = ""
        var prevDash = false
        for scalar in stem.unicodeScalars {
            let v = scalar.value
            let isLower = v >= 0x61 && v <= 0x7A
            let isUpper = v >= 0x41 && v <= 0x5A
            let isDigit = v >= 0x30 && v <= 0x39
            if isLower || isDigit {
                out.append(Character(scalar))
                prevDash = false
            } else if isUpper {
                if let lowered = UnicodeScalar(v + 32) {
                    out.append(Character(lowered))
                }
                prevDash = false
            } else if scalar == "_" {
                out.append("_")
                prevDash = false
            } else if scalar == "-" || scalar == " " || scalar == "." {
                if !out.isEmpty && !prevDash {
                    out.append("-")
                    prevDash = true
                }
            }
        }
        while out.hasPrefix("-") || out.hasPrefix("_") { out.removeFirst() }
        while out.hasSuffix("-") || out.hasSuffix("_") { out.removeLast() }
        return String(out.prefix(32))
    }

    /// Suggests a non-colliding tunnel name from `filename`, appending `-2`, `-3`, ... if needed.
    static func uniqueSuggestedName(fromConfFilename filename: String, existing: Set<String>) -> String {
        let base = suggestName(fromConfFilename: filename)
        guard !base.isEmpty else { return "" }
        if !existing.contains(base) { return base }
        for n in 2...99 {
            let suffix = "-\(n)"
            let trimmedBase = String(base.prefix(32 - suffix.count))
            let candidate = trimmedBase + suffix
            if !existing.contains(candidate) {
                return candidate
            }
        }
        return base
    }

    /// Validates a `[wireguard.<name>]` profile name (`1..=32` ASCII letters, digits, `-`, `_`).
    static func validateName(_ name: String) -> String? {
        let trimmed = name.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty, trimmed.unicodeScalars.count <= 32 else {
            return "Tunnel name must be 1–32 characters."
        }
        for scalar in trimmed.unicodeScalars {
            let v = scalar.value
            let ok = (v >= 0x41 && v <= 0x5A)
                || (v >= 0x61 && v <= 0x7A)
                || (v >= 0x30 && v <= 0x39)
                || scalar == "-"
                || scalar == "_"
            if !ok {
                return "Tunnel name may only contain letters, digits, '-' and '_'."
            }
        }
        return nil
    }

    /// Validates a standard base64 32-byte non-zero WireGuard key without echoing key bytes.
    static func validateBase64Key32(_ raw: String, label: String) -> String? {
        let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        if trimmed == redactedSentinel {
            return "\(label) cannot be the redacted placeholder."
        }
        guard trimmed.utf8.count == 44, trimmed.hasSuffix("="),
              let data = Data(base64Encoded: trimmed), data.count == 32
        else {
            return "\(label) must be a 44-character standard base64 32-byte key."
        }
        if data.allSatisfy({ $0 == 0 }) {
            return "\(label) must not be all zeros."
        }
        return nil
    }

    /// Validates an Add/Edit WireGuard tunnel form draft before submitting to Rust.
    static func validateDraft(
        name: String,
        isEditing: Bool,
        hasExistingPrivateKey: Bool = false,
        configFile: String,
        endpoint: String,
        serverPublicKey: String,
        address: String,
        privateKey: String,
        presharedKey: String,
        allowedIPs: String,
        mtu: String,
        persistentKeepalive: String
    ) -> String? {
        if let err = validateName(name) { return err }
        let trimmedConfigFile = configFile.trimmingCharacters(in: .whitespacesAndNewlines)
        let trimmedEndpoint = endpoint.trimmingCharacters(in: .whitespacesAndNewlines)
        let trimmedPub = serverPublicKey.trimmingCharacters(in: .whitespacesAndNewlines)
        let trimmedAddress = address.trimmingCharacters(in: .whitespacesAndNewlines)
        let trimmedPriv = privateKey.trimmingCharacters(in: .whitespacesAndNewlines)
        let trimmedPsk = presharedKey.trimmingCharacters(in: .whitespacesAndNewlines)
        let trimmedAllowed = allowedIPs.trimmingCharacters(in: .whitespacesAndNewlines)
        let trimmedMTU = mtu.trimmingCharacters(in: .whitespacesAndNewlines)
        let trimmedKeepalive = persistentKeepalive.trimmingCharacters(in: .whitespacesAndNewlines)

        if trimmedConfigFile.isEmpty {
            if trimmedEndpoint.isEmpty { return "Endpoint is required (for example, vpn.example.com:51820)." }
            if trimmedPub.isEmpty { return "Server public key is required." }
            if trimmedAddress.isEmpty { return "Client address is required (for example, 10.0.10.2/24)." }
            if !(isEditing && hasExistingPrivateKey) && trimmedPriv.isEmpty {
                return "Private key is required."
            }
        }
        if !trimmedEndpoint.isEmpty, !looksLikeEndpoint(trimmedEndpoint) {
            return "Endpoint must be host:port, IPv4:port, or [IPv6]:port with a non-zero port."
        }
        if !trimmedPub.isEmpty, let err = validateBase64Key32(trimmedPub, label: "Server public key") {
            return err
        }
        if !trimmedPriv.isEmpty, let err = validateBase64Key32(trimmedPriv, label: "Private key") {
            return err
        }
        if !trimmedPsk.isEmpty, let err = validateBase64Key32(trimmedPsk, label: "Preshared key") {
            return err
        }
        if !trimmedAddress.isEmpty {
            let parts = trimmedAddress.split(separator: ",", omittingEmptySubsequences: false)
                .map { $0.trimmingCharacters(in: .whitespaces) }
            if parts.isEmpty || parts.contains(where: { $0.isEmpty || !$0.contains("/") }) {
                return "Client address must be one or more CIDRs (for example, 10.0.10.2/24)."
            }
        }
        if !trimmedAllowed.isEmpty {
            let parts = trimmedAllowed.split(separator: ",", omittingEmptySubsequences: false)
                .map { $0.trimmingCharacters(in: .whitespaces) }
            if parts.contains(where: { $0.isEmpty || !$0.contains("/") }) {
                return "Allowed IPs must be comma-separated CIDRs (for example, 10.0.10.0/24, fd00::/64)."
            }
        }
        if !trimmedMTU.isEmpty {
            guard let parsed = Int(trimmedMTU), (minMTU...maxMTU).contains(parsed) else {
                return "MTU must be between \(minMTU) and \(maxMTU)."
            }
        }
        if !trimmedKeepalive.isEmpty {
            guard let parsed = Int(trimmedKeepalive), (0...65535).contains(parsed) else {
                return "Persistent keepalive must be 0 (off) to 65535 seconds."
            }
        }
        return nil
    }

    /// Builds the JSON payload passed to `thurm_wireguard_save`. Never populates `[REDACTED]` as a key.
    static func buildSavePayload(
        isEditing: Bool,
        configFile: String,
        endpoint: String,
        serverPublicKey: String,
        address: String,
        privateKey: String,
        presharedKey: String,
        clearPresharedKey: Bool,
        allowedIPs: String,
        mtu: String,
        persistentKeepalive: String
    ) -> [String: Any] {
        var payload: [String: Any] = [:]
        let cf = configFile.trimmingCharacters(in: .whitespacesAndNewlines)
        if !cf.isEmpty { payload["config_file"] = cf }
        let ep = endpoint.trimmingCharacters(in: .whitespacesAndNewlines)
        if !ep.isEmpty { payload["endpoint"] = ep }
        let pub = serverPublicKey.trimmingCharacters(in: .whitespacesAndNewlines)
        if !pub.isEmpty { payload["server_public_key"] = pub }
        let addr = address.trimmingCharacters(in: .whitespacesAndNewlines)
        if !addr.isEmpty { payload["address"] = addr }

        let priv = privateKey.trimmingCharacters(in: .whitespacesAndNewlines)
        if !priv.isEmpty && priv != redactedSentinel {
            payload["private_key"] = priv
        }

        if clearPresharedKey && isEditing {
            payload["clear_preshared_key"] = true
        } else {
            let psk = presharedKey.trimmingCharacters(in: .whitespacesAndNewlines)
            if !psk.isEmpty && psk != redactedSentinel {
                payload["preshared_key"] = psk
            }
        }

        let ips = SettingList.parse(allowedIPs)
        if !ips.isEmpty { payload["allowed_ips"] = ips }

        if let parsedMTU = Int(mtu.trimmingCharacters(in: .whitespacesAndNewlines)) {
            payload["mtu"] = parsedMTU
        }
        if let parsedKA = Int(persistentKeepalive.trimmingCharacters(in: .whitespacesAndNewlines)) {
            payload["persistent_keepalive_secs"] = parsedKA
        }
        return payload
    }

    /// Names of remote hosts currently referencing `profileName`.
    static func referencingHosts(for profileName: String, in hosts: [RemoteHostEntry]) -> [String] {
        hosts.filter { $0.wireguard == profileName }.map(\.name)
    }

    /// Reason editing is disabled for `profile`, or `nil` when editing is allowed.
    static func editDisabledReason(profile: WireGuardProfileEntry) -> String? {
        if profile.fromReadOnlyBase {
            return "Defined in read-only config.toml; edit it there."
        }
        return nil
    }

    /// Reason deleting (or resetting an override) is disabled for `profile`, or `nil` when allowed.
    /// When `profile.isReadOnlyOverride` is `true`, removing resets only the `settings.toml`
    /// override and keeps `config.toml`'s definition intact, so referencing hosts remain valid.
    static func deleteDisabledReason(profile: WireGuardProfileEntry, referencingHosts: [String]) -> String? {
        if profile.isReadOnlyOverride {
            return nil
        }
        if !referencingHosts.isEmpty {
            let list = referencingHosts.joined(separator: ", ")
            let noun = referencingHosts.count == 1 ? "remote host" : "remote hosts"
            return "Used by \(noun) \(list). Unassign WireGuard in Host Details before removing."
        }
        if profile.fromReadOnlyBase {
            return "Defined in read-only config.toml; remove it there."
        }
        return nil
    }

    /// Whether `address` will be parsed as a Tailnet target (which cannot combine with WireGuard).
    static func isTailnetAddress(_ address: String) -> Bool {
        let trimmed = address.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return false }
        let lower = trimmed.lowercased()
        if lower.hasPrefix("wss://") || lower.hasPrefix("ws://") { return true }
        if lower.hasPrefix("ssh://") || trimmed.contains("@") || trimmed.contains("://") { return false }
        let hostPart: String
        if let colon = lower.firstIndex(of: ":"), !lower[lower.index(after: colon)...].contains(":") {
            hostPart = String(lower[..<colon])
        } else {
            hostPart = lower
        }
        return hostPart.trimmingCharacters(in: CharacterSet(charactersIn: ".")).hasSuffix(".ts.net")
    }

    /// Compact row subtitle for Settings › Remotes › WireGuard.
    static func subtitle(for profile: WireGuardProfileEntry) -> String {
        if let cf = profile.configFile, !cf.isEmpty {
            if let ep = profile.endpoint, !ep.isEmpty {
                return "\(cf) \u{00B7} \(ep)"
            }
            return cf
        }
        let parts = [profile.endpoint, profile.address].compactMap { $0 }.filter { !$0.isEmpty }
        return parts.joined(separator: " \u{00B7} ")
    }

    private static func looksLikeEndpoint(_ s: String) -> Bool {
        if s.hasPrefix("[") {
            guard let close = s.firstIndex(of: "]") else { return false }
            let after = s[s.index(after: close)...]
            guard after.hasPrefix(":"), let port = Int(after.dropFirst()), (1...65535).contains(port) else {
                return false
            }
            return close > s.index(after: s.startIndex)
        }
        guard let colon = s.lastIndex(of: ":") else { return false }
        let host = s[..<colon]
        let portStr = s[s.index(after: colon)...]
        guard !host.isEmpty, !host.contains(":"), let port = Int(portStr), (1...65535).contains(port) else {
            return false
        }
        return true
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

// MARK: - Declarative Agent Permission Policy & Audit Models

/// Fallback action when no rule in `[[agents.policy.rules]]` matches (`ask < escalate < deny`).
enum AgentPolicyDefault: String, CaseIterable, Codable, Comparable, Sendable {
    case ask
    case escalate
    case deny

    private var severity: Int {
        switch self {
        case .ask: return 0
        case .escalate: return 1
        case .deny: return 2
        }
    }

    static func < (lhs: AgentPolicyDefault, rhs: AgentPolicyDefault) -> Bool {
        lhs.severity < rhs.severity
    }

    var title: String {
        switch self {
        case .ask: return "Ask"
        case .escalate: return "Escalate"
        case .deny: return "Deny"
        }
    }

    var summary: String {
        switch self {
        case .ask: return "Prompt normally when no rule matches."
        case .escalate: return "Escalate unmatched prompts with time-sensitive alerts."
        case .deny: return "Automatically deny unmatched permission requests."
        }
    }
}

/// Action taken when a declarative `AgentPolicyRule` matches a permission request.
enum AgentPolicyAction: String, CaseIterable, Codable, Sendable {
    case allow
    case deny
    case escalate
    case ask

    var title: String {
        switch self {
        case .allow: return "Allow"
        case .deny: return "Deny"
        case .escalate: return "Escalate"
        case .ask: return "Ask"
        }
    }
}

/// One ordered first-match permission policy rule (`[[agents.policy.rules]]`).
struct AgentPolicyRule: Equatable, Codable, Sendable {
    var name: String
    var action: AgentPolicyAction
    var agents: [String]
    var tools: [String]
    var commandGlob: String?
    var commandRegex: String?
    var pathGlob: String?
    var workspace: String?
    var repo: String?
    var withinRepo: Bool?
    var allowOutsideRepo: Bool
    var allowShellOperators: Bool
    var allowDestructive: Bool

    enum CodingKeys: String, CodingKey {
        case name
        case action
        case agents
        case tools
        case commandGlob = "command_glob"
        case commandRegex = "command_regex"
        case pathGlob = "path_glob"
        case workspace
        case repo
        case withinRepo = "within_repo"
        case allowOutsideRepo = "allow_outside_repo"
        case allowShellOperators = "allow_shell_operators"
        case allowDestructive = "allow_destructive"
    }

    init(
        name: String = "",
        action: AgentPolicyAction = .ask,
        agents: [String] = [],
        tools: [String] = [],
        commandGlob: String? = nil,
        commandRegex: String? = nil,
        pathGlob: String? = nil,
        workspace: String? = nil,
        repo: String? = nil,
        withinRepo: Bool? = nil,
        allowOutsideRepo: Bool = false,
        allowShellOperators: Bool = false,
        allowDestructive: Bool = false
    ) {
        self.name = name
        self.action = action
        self.agents = agents
        self.tools = tools
        self.commandGlob = commandGlob
        self.commandRegex = commandRegex
        self.pathGlob = pathGlob
        self.workspace = workspace
        self.repo = repo
        self.withinRepo = withinRepo
        self.allowOutsideRepo = allowOutsideRepo
        self.allowShellOperators = allowShellOperators
        self.allowDestructive = allowDestructive
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        name = try c.decodeIfPresent(String.self, forKey: .name) ?? ""
        action = try c.decodeIfPresent(AgentPolicyAction.self, forKey: .action) ?? .ask
        agents = try c.decodeIfPresent([String].self, forKey: .agents) ?? []
        tools = try c.decodeIfPresent([String].self, forKey: .tools) ?? []
        commandGlob = try c.decodeIfPresent(String.self, forKey: .commandGlob)
        commandRegex = try c.decodeIfPresent(String.self, forKey: .commandRegex)
        pathGlob = try c.decodeIfPresent(String.self, forKey: .pathGlob)
        workspace = try c.decodeIfPresent(String.self, forKey: .workspace)
        repo = try c.decodeIfPresent(String.self, forKey: .repo)
        withinRepo = try c.decodeIfPresent(Bool.self, forKey: .withinRepo)
        allowOutsideRepo = try c.decodeIfPresent(Bool.self, forKey: .allowOutsideRepo) ?? false
        allowShellOperators = try c.decodeIfPresent(Bool.self, forKey: .allowShellOperators) ?? false
        allowDestructive = try c.decodeIfPresent(Bool.self, forKey: .allowDestructive) ?? false
    }

    /// Compact selector summary shown in the rule list row.
    var selectorSummary: String {
        var parts: [String] = []
        if !agents.isEmpty { parts.append("agents: \(agents.joined(separator: ", "))") }
        if !tools.isEmpty { parts.append("tools: \(tools.joined(separator: ", "))") }
        if let commandGlob, !commandGlob.isEmpty { parts.append("cmd: \(commandGlob)") }
        if let commandRegex, !commandRegex.isEmpty { parts.append("regex: /\(commandRegex)/") }
        if let pathGlob, !pathGlob.isEmpty { parts.append("path: \(pathGlob)") }
        if let workspace, !workspace.isEmpty { parts.append("workspace: \(workspace)") }
        if let repo, !repo.isEmpty { parts.append("repo: \(repo)") }
        return parts.isEmpty ? "No selectors" : parts.joined(separator: " \u{00B7} ")
    }

    var hasDangerousAllowOptIn: Bool {
        action == .allow && (allowOutsideRepo || allowShellOperators || allowDestructive)
    }

    var optInBadges: [String] {
        var badges: [String] = []
        if allowOutsideRepo { badges.append("Outside Repo") }
        if allowShellOperators { badges.append("Shell Ops") }
        if allowDestructive { badges.append("Destructive") }
        if withinRepo == false && !allowOutsideRepo { badges.append("Within Repo Off") }
        return badges
    }
}

/// Decoded payload from `thurm_agent_policy_json()`.
struct AgentPolicySnapshot: Equatable, Codable, Sendable {
    var defaultAction: AgentPolicyDefault
    var auditEnabled: Bool
    var auditMaxEntries: Int
    var source: String
    var lockedDefault: AgentPolicyDefault?
    var fileDenyRules: [AgentPolicyRule]
    var rules: [AgentPolicyRule]
    var error: String?

    enum CodingKeys: String, CodingKey {
        case defaultAction = "default"
        case auditEnabled = "audit_enabled"
        case auditMaxEntries = "audit_max_entries"
        case source
        case lockedDefault = "locked_default"
        case fileDenyRules = "file_deny_rules"
        case rules
        case error
    }

    init(
        defaultAction: AgentPolicyDefault = .ask,
        auditEnabled: Bool = true,
        auditMaxEntries: Int = 1000,
        source: String = "default",
        lockedDefault: AgentPolicyDefault? = nil,
        fileDenyRules: [AgentPolicyRule] = [],
        rules: [AgentPolicyRule] = [],
        error: String? = nil
    ) {
        self.defaultAction = defaultAction
        self.auditEnabled = auditEnabled
        self.auditMaxEntries = auditMaxEntries
        self.source = source
        self.lockedDefault = lockedDefault
        self.fileDenyRules = fileDenyRules
        self.rules = rules
        self.error = error
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        defaultAction = try c.decodeIfPresent(AgentPolicyDefault.self, forKey: .defaultAction) ?? .ask
        auditEnabled = try c.decodeIfPresent(Bool.self, forKey: .auditEnabled) ?? true
        auditMaxEntries = try c.decodeIfPresent(Int.self, forKey: .auditMaxEntries) ?? 1000
        source = try c.decodeIfPresent(String.self, forKey: .source) ?? "default"
        lockedDefault = try c.decodeIfPresent(AgentPolicyDefault.self, forKey: .lockedDefault)
        fileDenyRules = try c.decodeIfPresent([AgentPolicyRule].self, forKey: .fileDenyRules) ?? []
        rules = try c.decodeIfPresent([AgentPolicyRule].self, forKey: .rules) ?? []
        error = try c.decodeIfPresent(String.self, forKey: .error)
    }

    init?(jsonString: String) {
        guard let data = jsonString.data(using: .utf8) else { return nil }
        guard let decoded = try? JSONDecoder().decode(AgentPolicySnapshot.self, from: data) else {
            return nil
        }
        self = decoded
    }

    /// Valid choices for `default` respecting `config.toml`'s non-relaxable floor.
    var allowedDefaults: [AgentPolicyDefault] {
        AgentPolicyDefault.allCases.filter { isDefaultAllowed($0) }
    }

    func isDefaultAllowed(_ candidate: AgentPolicyDefault) -> Bool {
        guard let floor = lockedDefault else { return true }
        return candidate >= floor
    }
}

/// JSON payload passed to `thurm_agent_policy_save`.
struct AgentPolicySavePayload: Equatable, Codable, Sendable {
    var defaultAction: AgentPolicyDefault
    var auditEnabled: Bool
    var auditMaxEntries: Int
    var rules: [AgentPolicyRule]

    enum CodingKeys: String, CodingKey {
        case defaultAction = "default"
        case auditEnabled = "audit_enabled"
        case auditMaxEntries = "audit_max_entries"
        case rules
    }

    func encodeJSON() -> String? {
        let encoder = JSONEncoder()
        encoder.outputFormatting = [.sortedKeys]
        guard let data = try? encoder.encode(self) else { return nil }
        return String(data: data, encoding: .utf8)
    }
}

/// Pure Swift validation rules mirroring `thurm-config/src/policy.rs` and `overlay::save_agent_policy`.
enum AgentPolicyValidation {
    static let maxRules = 256
    static let minAuditEntries = 10
    static let maxAuditEntries = 10_000
    static let maxNameBytes = 128
    static let maxSelectorListLen = 128
    static let maxPatternBytes = 512
    private static let maxGlobBraceDepth = 8

    static func containsControlScalar(_ text: String) -> Bool {
        text.unicodeScalars.contains { scalar in
            let v = scalar.value
            return v <= 0x1F || v == 0x7F || (v >= 0x80 && v <= 0x9F)
        }
    }

    static func containsNul(_ text: String) -> Bool {
        text.unicodeScalars.contains { $0.value == 0 }
    }

    static func normalizeOptionalPattern(_ raw: String) -> String? {
        let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        return trimmed.isEmpty ? nil : trimmed
    }

    static func validateGlobSyntax(_ pattern: String) -> String? {
        if pattern.isEmpty { return "Glob pattern must not be empty." }
        if pattern.utf8.count > maxPatternBytes {
            return "Glob pattern exceeds \(maxPatternBytes) bytes."
        }
        if containsNul(pattern) {
            return "Glob pattern must not contain NUL bytes."
        }
        var depth = 0
        var escaped = false
        for scalar in pattern.unicodeScalars {
            if escaped {
                escaped = false
                continue
            }
            switch scalar {
            case "\\":
                escaped = true
            case "{":
                depth += 1
                if depth > maxGlobBraceDepth {
                    return "Glob brace nesting exceeds \(maxGlobBraceDepth) levels."
                }
            case "}":
                guard depth > 0 else {
                    return "Unmatched '}' in glob pattern."
                }
                depth -= 1
            default:
                break
            }
        }
        if escaped {
            return "Trailing '\\' in glob pattern."
        }
        if depth != 0 {
            return "Unclosed '{' in glob pattern."
        }
        return nil
    }

    static func validateRule(_ rule: AgentPolicyRule, index: Int) -> String? {
        let label = rule.name.isEmpty
            ? "Rule #\(index + 1)"
            : "Rule \"\(rule.name)\""

        if rule.name.utf8.count > maxNameBytes {
            return "\(label): name exceeds \(maxNameBytes) bytes."
        }
        if containsControlScalar(rule.name) {
            return "\(label): name must not contain control characters."
        }
        if rule.withinRepo == true && rule.allowOutsideRepo {
            return "\(label): cannot combine Within Repo with Allow Outside Repo."
        }

        let hasSelector = !rule.agents.isEmpty
            || !rule.tools.isEmpty
            || rule.commandGlob != nil
            || rule.commandRegex != nil
            || rule.pathGlob != nil
            || rule.workspace != nil
            || rule.repo != nil
        if !hasSelector {
            return "\(label): specify at least one selector (agents, tools, command glob, command regex, path glob, workspace, or repo)."
        }

        if rule.agents.count > maxSelectorListLen {
            return "\(label): agents list exceeds \(maxSelectorListLen) entries."
        }
        for agent in rule.agents {
            if agent.isEmpty {
                return "\(label): agent entries must not be empty."
            }
            if agent.utf8.count > maxNameBytes {
                return "\(label): agent entry exceeds \(maxNameBytes) bytes."
            }
            if containsControlScalar(agent) {
                return "\(label): agent entry must not contain control characters."
            }
        }

        if rule.tools.count > maxSelectorListLen {
            return "\(label): tools list exceeds \(maxSelectorListLen) entries."
        }
        for tool in rule.tools {
            if tool.isEmpty {
                return "\(label): tool entries must not be empty."
            }
            if tool.utf8.count > maxNameBytes {
                return "\(label): tool entry exceeds \(maxNameBytes) bytes."
            }
            if containsControlScalar(tool) {
                return "\(label): tool entry must not contain control characters."
            }
            if let err = validateGlobSyntax(tool) {
                return "\(label): tool glob \"\(tool)\": \(err)"
            }
        }

        if let commandGlob = rule.commandGlob {
            if let err = validateGlobSyntax(commandGlob) {
                return "\(label): command glob: \(err)"
            }
        }

        if let commandRegex = rule.commandRegex {
            if commandRegex.isEmpty {
                return "\(label): command regex must not be empty."
            }
            if commandRegex.utf8.count > maxPatternBytes {
                return "\(label): command regex exceeds \(maxPatternBytes) bytes."
            }
            if containsNul(commandRegex) {
                return "\(label): command regex must not contain NUL bytes."
            }
            // Exact Rust `regex` syntax/DFA bounds are validated authoritatively on save by
            // `thurm_agent_policy_save` (avoids ICU `NSRegularExpression` dialect mismatches).
        }

        if let pathGlob = rule.pathGlob {
            if let err = validateGlobSyntax(pathGlob) {
                return "\(label): path glob: \(err)"
            }
        }

        if let workspace = rule.workspace {
            if containsControlScalar(workspace) {
                return "\(label): workspace pattern must not contain control characters."
            }
            if let err = validateGlobSyntax(workspace) {
                return "\(label): workspace: \(err)"
            }
        }

        if let repo = rule.repo {
            if containsControlScalar(repo) {
                return "\(label): repo pattern must not contain control characters."
            }
            if let err = validateGlobSyntax(repo) {
                return "\(label): repo: \(err)"
            }
        }

        return nil
    }

    static func validateSave(
        defaultAction: AgentPolicyDefault,
        auditEnabled _: Bool,
        auditMaxEntries: Int,
        rules: [AgentPolicyRule],
        lockedDefault: AgentPolicyDefault?,
        fileDenyRuleCount: Int
    ) -> String? {
        if let floor = lockedDefault, defaultAction < floor {
            return "Cannot relax config.toml policy default (\(floor.rawValue)) to \(defaultAction.rawValue)."
        }
        guard (minAuditEntries...maxAuditEntries).contains(auditMaxEntries) else {
            return "Audit retention limit must be between \(minAuditEntries) and \(maxAuditEntries)."
        }
        let total = fileDenyRuleCount + rules.count
        guard total <= maxRules else {
            return "Total rules (\(total), including \(fileDenyRuleCount) locked in config.toml) exceeds maximum \(maxRules)."
        }
        for (idx, rule) in rules.enumerated() {
            if let err = validateRule(rule, index: idx) {
                return err
            }
        }
        return nil
    }
}

/// Typed error returned by `GetPolicyAudit` / `ClearPolicyAudit`.
struct PolicyAuditError: Error, Equatable, LocalizedError, Sendable {
    let message: String
    init(_ message: String) { self.message = message }
    var errorDescription: String? { message }
}

/// Decision outcome recorded in `PolicyAuditEntry`.
enum PolicyDecisionKind: String, CaseIterable, Codable, Sendable {
    case allow
    case deny
    case escalate
    case ask

    var title: String {
        switch self {
        case .allow: return "Allow"
        case .deny: return "Deny"
        case .escalate: return "Escalate"
        case .ask: return "Ask"
        }
    }
}

/// Strips control characters before rendering untrusted audit fields in UI.
enum PolicyAuditTextSanitizer {
    static func sanitize(_ text: String) -> String {
        var out = String.UnicodeScalarView()
        out.reserveCapacity(text.unicodeScalars.count)
        for scalar in text.unicodeScalars {
            let v = scalar.value
            if scalar == "\n" || scalar == "\r" || scalar == "\t" {
                out.append(" ")
            } else if v <= 0x1F || v == 0x7F || (v >= 0x80 && v <= 0x9F) {
                continue
            } else {
                out.append(scalar)
            }
        }
        return String(out).trimmingCharacters(in: .whitespaces)
    }
}

/// One recorded `[agents.policy]` decision from `Response::PolicyAudit` or `Event::PolicyAuditAdded`.
struct PolicyAuditEntry: Identifiable, Equatable, Codable, Sendable {
    let id: UInt64
    let timestampMs: UInt64
    let pane: UInt64
    let agent: String
    let workspace: String?
    let repoRoot: String?
    let tool: String?
    let verbatimRequest: String?
    let decision: PolicyDecisionKind
    let ruleName: String?
    let safetyOverride: String?
    let escalated: Bool

    enum CodingKeys: String, CodingKey {
        case id
        case timestampMs = "timestamp_ms"
        case pane
        case agent
        case workspace
        case repoRoot = "repo_root"
        case tool
        case verbatimRequest = "verbatim_request"
        case decision
        case ruleName = "rule_name"
        case safetyOverride = "safety_override"
        case escalated
    }

    init(
        id: UInt64,
        timestampMs: UInt64,
        pane: UInt64,
        agent: String,
        workspace: String? = nil,
        repoRoot: String? = nil,
        tool: String? = nil,
        verbatimRequest: String? = nil,
        decision: PolicyDecisionKind,
        ruleName: String? = nil,
        safetyOverride: String? = nil,
        escalated: Bool = false
    ) {
        self.id = id
        self.timestampMs = timestampMs
        self.pane = pane
        self.agent = agent
        self.workspace = workspace
        self.repoRoot = repoRoot
        self.tool = tool
        self.verbatimRequest = verbatimRequest
        self.decision = decision
        self.ruleName = ruleName
        self.safetyOverride = safetyOverride
        self.escalated = escalated
    }

    init?(json: Any?) {
        guard let d = json as? [String: Any],
              let id = jsonUInt64(d["id"]),
              let timestampMs = jsonUInt64(d["timestamp_ms"]),
              let pane = jsonUInt64(d["pane"]),
              let agent = jsonString(d["agent"]),
              let decisionRaw = jsonString(d["decision"]),
              let decision = PolicyDecisionKind(rawValue: decisionRaw)
        else { return nil }
        self.id = id
        self.timestampMs = timestampMs
        self.pane = pane
        self.agent = agent
        self.workspace = jsonString(d["workspace"])
        self.repoRoot = jsonString(d["repo_root"])
        self.tool = jsonString(d["tool"])
        self.verbatimRequest = jsonString(d["verbatim_request"])
        self.decision = decision
        self.ruleName = jsonString(d["rule_name"])
        self.safetyOverride = jsonString(d["safety_override"])
        self.escalated = jsonBool(d["escalated"]) ?? false
    }

    var sanitizedAgent: String { PolicyAuditTextSanitizer.sanitize(agent) }
    var sanitizedTool: String? { tool.map(PolicyAuditTextSanitizer.sanitize).flatMap { $0.isEmpty ? nil : $0 } }
    var sanitizedVerbatimRequest: String? {
        verbatimRequest.map(PolicyAuditTextSanitizer.sanitize).flatMap { $0.isEmpty ? nil : $0 }
    }
    var sanitizedRuleName: String? {
        ruleName.map(PolicyAuditTextSanitizer.sanitize).flatMap { $0.isEmpty ? nil : $0 }
    }
    var sanitizedSafetyOverride: String? {
        safetyOverride.map(PolicyAuditTextSanitizer.sanitize).flatMap { $0.isEmpty ? nil : $0 }
    }
    var sanitizedWorkspace: String? {
        workspace.map(PolicyAuditTextSanitizer.sanitize).flatMap { $0.isEmpty ? nil : $0 }
    }
}
