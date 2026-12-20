import AppKit
import Foundation
import Observation

/// Protocol and client-side safety bounds matching `crates/thurm-proto/src/ext.rs` and
/// `crates/thurm-proto/tests/widget_contract.json`.
enum PluginWidgetBounds {
    static let maxIdBytes = 64
    static let maxTitleBytes = 64
    static let maxShortTextBytes = 256
    static let maxMarkdownBytes = 2048
    static let maxIconBytes = 64
    static let maxPanelJsonBytes = 65_536
    static let maxActionArgsBytes = 4096
    static let maxBadgesPerPlugin = 32
    static let maxBadgesPerPane = 4
    static let maxGlobalBadges = 8
    static let maxBadgesTotal = 128
    static let maxPanelsPerPlugin = 8
    static let maxPanelsPerPane = 4
    static let maxGlobalPanels = 8
    static let maxPanelsTotal = 64
    static let maxNodesPerPanel = 128
    static let maxDepth = 6
    static let maxListItems = 64
    static let maxTableColumns = 16
    static let maxTableRows = 128
    static let maxCodeBytes = 16_384
    static let maxDiffBytes = 32_768
    static let maxTabs = 16
    static let maxStats = 16
    static let maxInputBytes = 1024
    static let maxLangBytes = 32
    static let blockMaxTypesPerPlugin = 16
    static let blockMaxOpenPerPlugin = 32
    static let blockMaxOpenTotal = 64
    static let blockMaxRenderJsonBytes = 131_072
    static let blockMaxSavedStateBytes = 262_144
    static let blockMaxArgsBytes = 16_384
    static let blockMaxNodes = 512
    static let blockMaxDockNodes = 64
}

/// Scalar sanitization, identifier grammar, and URL safety helpers for declarative plugin widgets.
enum PluginWidgetSanitizer {
    /// Returns `true` when `scalar` is forbidden in widget display strings.
    /// Operates strictly on `UnicodeScalar` (never `Character` grapheme clusters) so UAX #29
    /// `Prepend`/`Extend` prefix tricks like `\u{0600}` or `\u{0301}` cannot smuggle controls.
    static func isForbiddenScalar(_ scalar: UnicodeScalar, allowMultiline: Bool) -> Bool {
        let v = scalar.value
        if allowMultiline && (v == 0x0A || v == 0x09) {
            return false
        }
        if v <= 0x1F || v == 0x7F || (0x80...0x9F).contains(v) {
            return true
        }
        if v == 0x2028 || v == 0x2029 {
            return true
        }
        if (0x202A...0x202E).contains(v)
            || (0x2066...0x2069).contains(v)
            || v == 0x061C
            || v == 0x200E
            || v == 0x200F
        {
            return true
        }
        switch scalar.properties.generalCategory {
        case .control, .format, .lineSeparator, .paragraphSeparator:
            return true
        default:
            return false
        }
    }

    /// Strips forbidden control, format, line-separator, and bidi scalars from `raw` by iterating
    /// `.unicodeScalars`, optionally clamping to `maxBytes` UTF-8 bytes without splitting scalars.
    static func sanitizeText(_ raw: String, allowMultiline: Bool = false, maxBytes: Int? = nil) -> String {
        guard !raw.isEmpty else { return "" }
        var scalars: [UnicodeScalar] = []
        scalars.reserveCapacity(raw.unicodeScalars.count)
        var byteCount = 0
        for scalar in raw.unicodeScalars {
            if isForbiddenScalar(scalar, allowMultiline: allowMultiline) {
                continue
            }
            let scalarBytes = scalar.utf8.count
            if let maxBytes, byteCount + scalarBytes > maxBytes {
                break
            }
            scalars.append(scalar)
            byteCount += scalarBytes
        }
        return String(String.UnicodeScalarView(scalars))
    }

    /// Validates an ASCII `[a-zA-Z0-9._-]+` token via `.unicodeScalars` within `1...maxBytes`.
    static func isValidASCIIToken(_ raw: String, maxBytes: Int) -> Bool {
        let utf8Count = raw.utf8.count
        guard utf8Count > 0, utf8Count <= maxBytes else { return false }
        for scalar in raw.unicodeScalars {
            let v = scalar.value
            let ok = (v >= 0x41 && v <= 0x5A)
                || (v >= 0x61 && v <= 0x7A)
                || (v >= 0x30 && v <= 0x39)
                || v == 0x2E || v == 0x5F || v == 0x2D
            if !ok {
                return false
            }
        }
        return true
    }

    static func sanitizeId(_ raw: String?) -> String? {
        guard let raw, isValidASCIIToken(raw, maxBytes: PluginWidgetBounds.maxIdBytes) else { return nil }
        return raw
    }

    static func sanitizeIcon(_ raw: String?) -> String? {
        guard let raw, isValidASCIIToken(raw, maxBytes: PluginWidgetBounds.maxIconBytes) else { return nil }
        return raw
    }

    /// Validates a Markdown/widget URL: strictly `http` or `https` with a non-empty host, no
    /// userinfo (`user:pass@`), and no unsafe/percent-smuggled control or bidi scalars.
    static func sanitizeURL(_ raw: String) -> URL? {
        let trimmed = raw.trimmingCharacters(in: CharacterSet(charactersIn: " \t"))
        guard !trimmed.isEmpty, !TerminalURLPolicy.hasUnsafeScalars(trimmed) else { return nil }
        guard let url = URL(string: trimmed),
              TerminalURLPolicy.isAllowedWebURL(url),
              url.user == nil,
              url.password == nil,
              let components = URLComponents(string: trimmed),
              components.user == nil,
              components.password == nil,
              let host = components.host,
              !host.isEmpty
        else {
            return nil
        }
        return url
    }
}

/// ASCII whitelist and semantic alias resolver for SF Symbols used in plugin widgets.
enum PluginWidgetIcons {
    static let fallbackSymbol = "puzzlepiece.extension"

    static let semanticAliases: [String: String] = [
        "git-branch": "arrow.triangle.branch",
        "git-commit": "point.topleft.down.curvedto.point.bottomright.up",
        "git-pull-request": "arrow.triangle.pull",
        "check": "checkmark",
        "check-circle": "checkmark.circle",
        "alert-triangle": "exclamationmark.triangle",
        "warning": "exclamationmark.triangle",
        "alert-circle": "exclamationmark.circle",
        "x-circle": "xmark.circle",
        "error": "xmark.circle",
        "info": "info.circle",
        "refresh": "arrow.clockwise",
        "plus-circle": "plus.circle",
        "play-circle": "play.circle",
    ]

    static let allowedSFSymbols: Set<String> = [
        "puzzlepiece.extension",
        "arrow.triangle.branch",
        "arrow.triangle.pull",
        "point.topleft.down.curvedto.point.bottomright.up",
        "checkmark",
        "checkmark.circle",
        "checkmark.circle.fill",
        "circle",
        "circle.fill",
        "exclamationmark.triangle",
        "exclamationmark.triangle.fill",
        "exclamationmark.circle",
        "exclamationmark.circle.fill",
        "xmark",
        "xmark.circle",
        "xmark.circle.fill",
        "plus",
        "plus.circle",
        "plus.circle.fill",
        "minus",
        "minus.circle",
        "arrow.clockwise",
        "arrow.uturn.backward",
        "arrow.up.right",
        "arrow.down.circle",
        "doc.text",
        "doc.text.magnifyingglass",
        "doc",
        "folder",
        "folder.fill",
        "waveform.path.ecg",
        "sparkles",
        "bolt",
        "bolt.fill",
        "flame",
        "flame.fill",
        "play",
        "play.fill",
        "play.circle",
        "stop",
        "stop.fill",
        "pause",
        "pause.fill",
        "trash",
        "terminal",
        "info.circle",
        "info.circle.fill",
        "gear",
        "gearshape",
        "clock",
        "clock.fill",
        "hammer",
        "wrench",
        "wrench.and.screwdriver",
        "bell",
        "bell.fill",
        "tag",
        "tag.fill",
        "star",
        "star.fill",
        "list.bullet",
        "checklist",
        "chart.bar",
        "chart.pie",
        "magnifyingglass",
        "link",
        "globe",
        "server.rack",
        "cpu",
        "memorychip",
        "ladybug",
    ]

    /// Resolves `raw` to a whitelisted SF Symbol name, falling back to `defaultFallback` when
    /// `raw` is invalid, unmapped, or unavailable.
    static func resolveSFSymbol(_ raw: String?, defaultFallback: String = fallbackSymbol) -> String {
        guard let raw, let valid = PluginWidgetSanitizer.sanitizeIcon(raw) else {
            return defaultFallback
        }
        let mapped = semanticAliases[valid] ?? valid
        guard allowedSFSymbols.contains(mapped) else {
            return defaultFallback
        }
        return mapped
    }

    /// Resolves an optional icon (`nil` stays `nil`; non-`nil` resolves through the whitelist with
    /// `"puzzlepiece.extension"` fallback so malformed/unknown icons never render blank).
    static func resolveOptionalSFSymbol(_ raw: String?) -> String? {
        guard let raw else { return nil }
        return resolveSFSymbol(raw, defaultFallback: fallbackSymbol)
    }

    @MainActor
    static func nsImage(for raw: String?, pointSize: CGFloat, weight: NSFont.Weight = .medium,
                        defaultFallback: String? = fallbackSymbol) -> NSImage?
    {
        let symbolName: String
        if let raw {
            symbolName = resolveSFSymbol(raw, defaultFallback: fallbackSymbol)
        } else if let defaultFallback {
            symbolName = defaultFallback
        } else {
            return nil
        }
        let img = NSImage(systemSymbolName: symbolName, accessibilityDescription: nil)
            ?? NSImage(systemSymbolName: fallbackSymbol, accessibilityDescription: nil)
        return img?.withSymbolConfiguration(.init(pointSize: pointSize, weight: weight))
    }
}

// MARK: - Wire Enums (Forward-Compatible)

enum PluginBadgeTone: String, Codable, Hashable, Sendable {
    case neutral
    case accent
    case success
    case warning
    case danger

    init(from decoder: Decoder) throws {
        let c = try decoder.singleValueContainer()
        let raw = (try? c.decode(String.self)) ?? ""
        self = Self(rawValue: raw) ?? .neutral
    }
}

enum PluginBadgeTarget: String, Codable, Hashable, Sendable {
    case both
    case sidebar
    case header

    init(from decoder: Decoder) throws {
        let c = try decoder.singleValueContainer()
        let raw = (try? c.decode(String.self)) ?? ""
        self = Self(rawValue: raw) ?? .both
    }
}

enum PluginTextStyle: String, Codable, Hashable, Sendable {
    case body
    case caption
    case mono

    init(from decoder: Decoder) throws {
        let c = try decoder.singleValueContainer()
        let raw = (try? c.decode(String.self)) ?? ""
        self = Self(rawValue: raw) ?? .body
    }
}

enum PluginProgressStyle: String, Codable, Hashable, Sendable {
    case ring
    case bar

    init(from decoder: Decoder) throws {
        let c = try decoder.singleValueContainer()
        let raw = (try? c.decode(String.self)) ?? ""
        self = Self(rawValue: raw) ?? .ring
    }
}

enum PluginButtonStyle: String, Codable, Hashable, Sendable {
    case secondary
    case primary
    case destructive

    init(from decoder: Decoder) throws {
        let c = try decoder.singleValueContainer()
        let raw = (try? c.decode(String.self)) ?? ""
        self = Self(rawValue: raw) ?? .secondary
    }
}

enum PluginWidgetsChangedKind: String, Codable, Hashable, Sendable {
    case badges
    case panels
    case all

    init(from decoder: Decoder) throws {
        let c = try decoder.singleValueContainer()
        let raw = (try? c.decode(String.self)) ?? ""
        self = Self(rawValue: raw) ?? .all
    }
}

enum PluginTableAlign: String, Codable, Hashable, Sendable {
    case left
    case center
    case right

    init(from decoder: Decoder) throws {
        let c = try decoder.singleValueContainer()
        let raw = (try? c.decode(String.self)) ?? ""
        self = Self(rawValue: raw) ?? .left
    }
}

enum PluginBlockEventKind: String, Codable, Hashable, Sendable {
    case button
    case input
    case tab
    case tableSelect = "table_select"
    case listSelect = "list_select"
    case custom

    init(from decoder: Decoder) throws {
        let c = try decoder.singleValueContainer()
        let raw = (try? c.decode(String.self)) ?? ""
        self = Self(rawValue: raw) ?? .custom
    }
}

struct PluginTableColumn: Hashable, Codable, Sendable {
    let id: String
    let label: String
    let align: PluginTableAlign
    let widthWeight: Double?

    private enum CodingKeys: String, CodingKey {
        case id, label, align
        case widthWeight = "width_weight"
    }

    init(id: String, label: String, align: PluginTableAlign = .left, widthWeight: Double? = nil) {
        self.id = PluginWidgetSanitizer.sanitizeText(id, maxBytes: PluginWidgetBounds.maxIdBytes)
        self.label = PluginWidgetSanitizer.sanitizeText(label, maxBytes: PluginWidgetBounds.maxTitleBytes)
        self.align = align
        if let w = widthWeight, w.isFinite, w > 0 {
            self.widthWeight = w
        } else {
            self.widthWeight = nil
        }
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        self.init(
            id: (try? c.decodeIfPresent(String.self, forKey: .id)) ?? "",
            label: (try? c.decodeIfPresent(String.self, forKey: .label)) ?? "",
            align: (try? c.decodeIfPresent(PluginTableAlign.self, forKey: .align)) ?? .left,
            widthWeight: try? c.decodeIfPresent(Double.self, forKey: .widthWeight)
        )
    }
}

struct PluginTableRow: Hashable, Codable, Sendable {
    let id: String?
    let cells: [String]
    let tone: PluginBadgeTone

    init(id: String? = nil, cells: [String] = [], tone: PluginBadgeTone = .neutral) {
        self.id = id.map { PluginWidgetSanitizer.sanitizeText($0, maxBytes: PluginWidgetBounds.maxIdBytes) }
        self.cells = Array(cells.prefix(PluginWidgetBounds.maxTableColumns)).map {
            PluginWidgetSanitizer.sanitizeText($0, maxBytes: PluginWidgetBounds.maxShortTextBytes)
        }
        self.tone = tone
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        self.init(
            id: try? c.decodeIfPresent(String.self, forKey: .id),
            cells: (try? c.decodeIfPresent([String].self, forKey: .cells)) ?? [],
            tone: (try? c.decodeIfPresent(PluginBadgeTone.self, forKey: .tone)) ?? .neutral
        )
    }
}

struct PluginTabItem: Hashable, Codable, Sendable {
    let id: String
    let label: String
    let icon: String?
    let badge: String?

    init(id: String, label: String, icon: String? = nil, badge: String? = nil) {
        self.id = PluginWidgetSanitizer.sanitizeText(id, maxBytes: PluginWidgetBounds.maxIdBytes)
        self.label = PluginWidgetSanitizer.sanitizeText(label, maxBytes: PluginWidgetBounds.maxTitleBytes)
        self.icon = icon.map { PluginWidgetSanitizer.sanitizeText($0, maxBytes: PluginWidgetBounds.maxIconBytes) }
        self.badge = badge.map { PluginWidgetSanitizer.sanitizeText($0, maxBytes: PluginWidgetBounds.maxTitleBytes) }
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        self.init(
            id: (try? c.decodeIfPresent(String.self, forKey: .id)) ?? "",
            label: (try? c.decodeIfPresent(String.self, forKey: .label)) ?? "",
            icon: try? c.decodeIfPresent(String.self, forKey: .icon),
            badge: try? c.decodeIfPresent(String.self, forKey: .badge)
        )
    }
}

struct PluginStatItem: Hashable, Codable, Sendable {
    let label: String
    let value: String
    let delta: String?
    let tone: PluginBadgeTone
    let icon: String?

    init(label: String, value: String, delta: String? = nil, tone: PluginBadgeTone = .neutral, icon: String? = nil) {
        self.label = PluginWidgetSanitizer.sanitizeText(label, maxBytes: PluginWidgetBounds.maxTitleBytes)
        self.value = PluginWidgetSanitizer.sanitizeText(value, maxBytes: PluginWidgetBounds.maxTitleBytes)
        self.delta = delta.map { PluginWidgetSanitizer.sanitizeText($0, maxBytes: PluginWidgetBounds.maxTitleBytes) }
        self.tone = tone
        self.icon = icon.map { PluginWidgetSanitizer.sanitizeText($0, maxBytes: PluginWidgetBounds.maxIconBytes) }
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        self.init(
            label: (try? c.decodeIfPresent(String.self, forKey: .label)) ?? "",
            value: (try? c.decodeIfPresent(String.self, forKey: .value)) ?? "",
            delta: try? c.decodeIfPresent(String.self, forKey: .delta),
            tone: (try? c.decodeIfPresent(PluginBadgeTone.self, forKey: .tone)) ?? .neutral,
            icon: try? c.decodeIfPresent(String.self, forKey: .icon)
        )
    }
}

// MARK: - Decoding Helpers

private extension KeyedDecodingContainer {
    func decodeClampedInt32(forKey key: Key, default defaultValue: Int32 = 0) -> Int32 {
        if let v = try? decodeIfPresent(Int64.self, forKey: key) {
            return Int32(clamping: v)
        }
        if let d = try? decodeIfPresent(Double.self, forKey: key), d.isFinite {
            if d >= Double(Int32.max) { return Int32.max }
            if d <= Double(Int32.min) { return Int32.min }
            return Int32(d)
        }
        return defaultValue
    }

    func decodeClampedUInt64(forKey key: Key, default defaultValue: UInt64 = 0) -> UInt64 {
        if let v = try? decodeIfPresent(UInt64.self, forKey: key) {
            return v
        }
        if let v = try? decodeIfPresent(Int64.self, forKey: key) {
            return UInt64(clamping: v)
        }
        if let d = try? decodeIfPresent(Double.self, forKey: key), d.isFinite {
            if d <= 0 { return 0 }
            if d >= Double(UInt64.max) { return UInt64.max }
            return UInt64(d)
        }
        return defaultValue
    }

    func decodeOptionalPaneId(forKey key: Key) -> UInt64? {
        if let v = try? decodeIfPresent(UInt64.self, forKey: key) {
            return v
        }
        if let v = try? decodeIfPresent(Int64.self, forKey: key), v >= 0 {
            return UInt64(v)
        }
        return nil
    }
}

// MARK: - Wire Models

struct PluginBadgeInfo: Identifiable, Hashable, Codable, Sendable {
    let plugin: String
    let id: String
    let pane: UInt64?
    let text: String
    let icon: String?
    let tone: PluginBadgeTone
    let tooltip: String?
    let target: PluginBadgeTarget
    let order: Int32
    let updatedSeq: UInt64

    var stableId: String {
        "\(plugin)\u{0}\(id)\u{0}\(pane.map(String.init) ?? "global")"
    }

    var sortTuple: (Int32, String, String, UInt64) {
        (order, plugin, id, pane ?? 0)
    }

    private enum CodingKeys: String, CodingKey {
        case plugin, id, pane, text, icon, tone, tooltip, target, order
        case updatedSeq = "updated_seq"
    }

    init(
        plugin: String,
        id: String,
        pane: UInt64?,
        text: String,
        icon: String?,
        tone: PluginBadgeTone,
        tooltip: String?,
        target: PluginBadgeTarget,
        order: Int32,
        updatedSeq: UInt64
    ) {
        self.plugin = PluginWidgetSanitizer.sanitizeText(plugin, maxBytes: 128)
        self.id = id
        self.pane = pane
        self.text = PluginWidgetSanitizer.sanitizeText(text, maxBytes: PluginWidgetBounds.maxTitleBytes)
        self.icon = icon
        self.tone = tone
        self.tooltip = tooltip.map {
            PluginWidgetSanitizer.sanitizeText($0, maxBytes: PluginWidgetBounds.maxShortTextBytes)
        }
        self.target = target
        self.order = order
        self.updatedSeq = updatedSeq
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        let rawPlugin = (try? c.decodeIfPresent(String.self, forKey: .plugin)) ?? ""
        let rawId = (try? c.decodeIfPresent(String.self, forKey: .id)) ?? ""
        let rawText = (try? c.decodeIfPresent(String.self, forKey: .text)) ?? ""
        let rawIcon = try? c.decodeIfPresent(String.self, forKey: .icon)
        let rawTooltip = try? c.decodeIfPresent(String.self, forKey: .tooltip)
        self.init(
            plugin: rawPlugin,
            id: PluginWidgetSanitizer.sanitizeText(rawId, maxBytes: PluginWidgetBounds.maxIdBytes),
            pane: c.decodeOptionalPaneId(forKey: .pane),
            text: rawText,
            icon: rawIcon.map { PluginWidgetSanitizer.sanitizeText($0, maxBytes: PluginWidgetBounds.maxIconBytes) },
            tone: (try? c.decodeIfPresent(PluginBadgeTone.self, forKey: .tone)) ?? .neutral,
            tooltip: rawTooltip,
            target: (try? c.decodeIfPresent(PluginBadgeTarget.self, forKey: .target)) ?? .both,
            order: c.decodeClampedInt32(forKey: .order),
            updatedSeq: c.decodeClampedUInt64(forKey: .updatedSeq)
        )
    }

    func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(plugin, forKey: .plugin)
        try c.encode(id, forKey: .id)
        try c.encodeIfPresent(pane, forKey: .pane)
        try c.encode(text, forKey: .text)
        try c.encodeIfPresent(icon, forKey: .icon)
        try c.encode(tone, forKey: .tone)
        try c.encodeIfPresent(tooltip, forKey: .tooltip)
        try c.encode(target, forKey: .target)
        try c.encode(order, forKey: .order)
        try c.encode(updatedSeq, forKey: .updatedSeq)
    }
}

struct PluginListItem: Hashable, Codable, Sendable {
    let id: String?
    let title: String
    let subtitle: String?
    let badge: String?
    let icon: String?
    let tone: PluginBadgeTone

    private enum CodingKeys: String, CodingKey {
        case id, title, subtitle, badge, icon, tone
    }

    init(
        id: String? = nil,
        title: String,
        subtitle: String? = nil,
        badge: String? = nil,
        icon: String? = nil,
        tone: PluginBadgeTone = .neutral
    ) {
        self.id = id.map { PluginWidgetSanitizer.sanitizeText($0, maxBytes: PluginWidgetBounds.maxIdBytes) }
        self.title = PluginWidgetSanitizer.sanitizeText(title, maxBytes: PluginWidgetBounds.maxShortTextBytes)
        self.subtitle = subtitle.map {
            PluginWidgetSanitizer.sanitizeText($0, maxBytes: PluginWidgetBounds.maxShortTextBytes)
        }
        self.badge = badge.map {
            PluginWidgetSanitizer.sanitizeText($0, maxBytes: PluginWidgetBounds.maxShortTextBytes)
        }
        self.icon = icon.map { PluginWidgetSanitizer.sanitizeText($0, maxBytes: PluginWidgetBounds.maxIconBytes) }
        self.tone = tone
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        let rawId = try? c.decodeIfPresent(String.self, forKey: .id)
        let rawTitle = (try? c.decodeIfPresent(String.self, forKey: .title)) ?? ""
        let rawSubtitle = try? c.decodeIfPresent(String.self, forKey: .subtitle)
        let rawBadge = try? c.decodeIfPresent(String.self, forKey: .badge)
        let rawIcon = try? c.decodeIfPresent(String.self, forKey: .icon)
        let tone = (try? c.decodeIfPresent(PluginBadgeTone.self, forKey: .tone)) ?? .neutral
        self.init(id: rawId, title: rawTitle, subtitle: rawSubtitle, badge: rawBadge, icon: rawIcon, tone: tone)
    }
}

enum PluginWidgetNode: Hashable, Codable, Sendable {
    case section(title: String?, children: [PluginWidgetNode])
    case row(children: [PluginWidgetNode])
    case text(text: String, tone: PluginBadgeTone, style: PluginTextStyle, multiline: Bool)
    case markdown(text: String)
    case keyValue(key: String, value: String, tone: PluginBadgeTone, monospace: Bool)
    case progress(value: Double, max: Double, label: String?, sublabel: String?, style: PluginProgressStyle, tone: PluginBadgeTone)
    case list(title: String?, items: [PluginListItem], emptyText: String?)
    case button(id: String, label: String, icon: String?, style: PluginButtonStyle, disabled: Bool, action: String?)
    case table(id: String? = nil, columns: [PluginTableColumn], rows: [PluginTableRow], emptyText: String?, selectable: Bool, selectedRow: String?)
    case tabs(id: String, tabs: [PluginTabItem], active: String?)
    case code(text: String, lang: String?, startLine: UInt32?)
    case diff(text: String, path: String?)
    case stats(items: [PluginStatItem])
    case badge(text: String, tone: PluginBadgeTone, icon: String?)
    case input(id: String, value: String, placeholder: String?, submitLabel: String?)
    case unknown

    private enum CodingKeys: String, CodingKey {
        case kind
        case title, children
        case text, tone, style, multiline
        case key, value, monospace
        case max, label, sublabel
        case items
        case emptyText = "empty_text"
        case id, icon, disabled, action
        case columns, rows, selectable
        case selectedRow = "selected_row"
        case tabs, active
        case lang
        case startLine = "start_line"
        case path
        case placeholder
        case submitLabel = "submit_label"
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        let kind = (try? c.decodeIfPresent(String.self, forKey: .kind)) ?? ""
        switch kind {
        case "section":
            let title = (try? c.decodeIfPresent(String.self, forKey: .title)).map {
                PluginWidgetSanitizer.sanitizeText($0, maxBytes: PluginWidgetBounds.maxTitleBytes)
            }
            let children = (try? c.decodeIfPresent([PluginWidgetNode].self, forKey: .children)) ?? []
            self = .section(title: title, children: children)
        case "row":
            let children = (try? c.decodeIfPresent([PluginWidgetNode].self, forKey: .children)) ?? []
            self = .row(children: children)
        case "text":
            let multiline = (try? c.decodeIfPresent(Bool.self, forKey: .multiline)) ?? false
            let maxBytes = multiline ? PluginWidgetBounds.maxMarkdownBytes : PluginWidgetBounds.maxShortTextBytes
            let rawText = (try? c.decodeIfPresent(String.self, forKey: .text)) ?? ""
            let text = PluginWidgetSanitizer.sanitizeText(rawText, allowMultiline: multiline, maxBytes: maxBytes)
            let tone = (try? c.decodeIfPresent(PluginBadgeTone.self, forKey: .tone)) ?? .neutral
            let style = (try? c.decodeIfPresent(PluginTextStyle.self, forKey: .style)) ?? .body
            self = .text(text: text, tone: tone, style: style, multiline: multiline)
        case "markdown":
            let rawText = (try? c.decodeIfPresent(String.self, forKey: .text)) ?? ""
            let text = PluginWidgetSanitizer.sanitizeText(
                rawText,
                allowMultiline: true,
                maxBytes: PluginWidgetBounds.maxMarkdownBytes
            )
            self = .markdown(text: text)
        case "key_value":
            let key = PluginWidgetSanitizer.sanitizeText(
                (try? c.decodeIfPresent(String.self, forKey: .key)) ?? "",
                maxBytes: PluginWidgetBounds.maxTitleBytes
            )
            let value = PluginWidgetSanitizer.sanitizeText(
                (try? c.decodeIfPresent(String.self, forKey: .value)) ?? "",
                maxBytes: PluginWidgetBounds.maxShortTextBytes
            )
            let tone = (try? c.decodeIfPresent(PluginBadgeTone.self, forKey: .tone)) ?? .neutral
            let monospace = (try? c.decodeIfPresent(Bool.self, forKey: .monospace)) ?? false
            self = .keyValue(key: key, value: value, tone: tone, monospace: monospace)
        case "progress":
            let rawVal = (try? c.decodeIfPresent(Double.self, forKey: .value)) ?? 0
            let rawMax = (try? c.decodeIfPresent(Double.self, forKey: .max)) ?? 1.0
            let safeMax = (rawMax.isFinite && rawMax > 0) ? rawMax : 1.0
            let safeVal = (rawVal.isFinite && rawVal >= 0) ? rawVal : 0
            let label = (try? c.decodeIfPresent(String.self, forKey: .label)).map {
                PluginWidgetSanitizer.sanitizeText($0, maxBytes: PluginWidgetBounds.maxShortTextBytes)
            }
            let sublabel = (try? c.decodeIfPresent(String.self, forKey: .sublabel)).map {
                PluginWidgetSanitizer.sanitizeText($0, maxBytes: PluginWidgetBounds.maxShortTextBytes)
            }
            let style = (try? c.decodeIfPresent(PluginProgressStyle.self, forKey: .style)) ?? .ring
            let tone = (try? c.decodeIfPresent(PluginBadgeTone.self, forKey: .tone)) ?? .neutral
            self = .progress(value: safeVal, max: safeMax, label: label, sublabel: sublabel, style: style, tone: tone)
        case "list":
            let title = (try? c.decodeIfPresent(String.self, forKey: .title)).map {
                PluginWidgetSanitizer.sanitizeText($0, maxBytes: PluginWidgetBounds.maxShortTextBytes)
            }
            let items = Array(((try? c.decodeIfPresent([PluginListItem].self, forKey: .items)) ?? [])
                .prefix(PluginWidgetBounds.maxListItems))
            let emptyText = (try? c.decodeIfPresent(String.self, forKey: .emptyText)).map {
                PluginWidgetSanitizer.sanitizeText($0, maxBytes: PluginWidgetBounds.maxShortTextBytes)
            }
            self = .list(title: title, items: items, emptyText: emptyText)
        case "button":
            let id = PluginWidgetSanitizer.sanitizeText(
                (try? c.decodeIfPresent(String.self, forKey: .id)) ?? "",
                maxBytes: PluginWidgetBounds.maxIdBytes
            )
            let label = PluginWidgetSanitizer.sanitizeText(
                (try? c.decodeIfPresent(String.self, forKey: .label)) ?? "",
                maxBytes: PluginWidgetBounds.maxTitleBytes
            )
            let icon = (try? c.decodeIfPresent(String.self, forKey: .icon)).map {
                PluginWidgetSanitizer.sanitizeText($0, maxBytes: PluginWidgetBounds.maxIconBytes)
            }
            let style = (try? c.decodeIfPresent(PluginButtonStyle.self, forKey: .style)) ?? .secondary
            let disabled = (try? c.decodeIfPresent(Bool.self, forKey: .disabled)) ?? false
            let action = (try? c.decodeIfPresent(String.self, forKey: .action)).map {
                PluginWidgetSanitizer.sanitizeText($0, maxBytes: PluginWidgetBounds.maxIdBytes)
            }
            self = .button(id: id, label: label, icon: icon, style: style, disabled: disabled, action: action)
        case "table":
            let id = (try? c.decodeIfPresent(String.self, forKey: .id)).map {
                PluginWidgetSanitizer.sanitizeText($0, maxBytes: PluginWidgetBounds.maxIdBytes)
            }
            let cols = Array(((try? c.decodeIfPresent([PluginTableColumn].self, forKey: .columns)) ?? [])
                .prefix(PluginWidgetBounds.maxTableColumns))
            let rows = Array(((try? c.decodeIfPresent([PluginTableRow].self, forKey: .rows)) ?? [])
                .prefix(PluginWidgetBounds.maxTableRows))
            let emptyText = (try? c.decodeIfPresent(String.self, forKey: .emptyText)).map {
                PluginWidgetSanitizer.sanitizeText($0, maxBytes: PluginWidgetBounds.maxShortTextBytes)
            }
            let selectable = (try? c.decodeIfPresent(Bool.self, forKey: .selectable)) ?? false
            let selectedRow = (try? c.decodeIfPresent(String.self, forKey: .selectedRow)).map {
                PluginWidgetSanitizer.sanitizeText($0, maxBytes: PluginWidgetBounds.maxIdBytes)
            }
            self = .table(id: id, columns: cols, rows: rows, emptyText: emptyText, selectable: selectable, selectedRow: selectedRow)
        case "tabs":
            let id = PluginWidgetSanitizer.sanitizeText(
                (try? c.decodeIfPresent(String.self, forKey: .id)) ?? "",
                maxBytes: PluginWidgetBounds.maxIdBytes
            )
            let tabs = Array(((try? c.decodeIfPresent([PluginTabItem].self, forKey: .tabs)) ?? [])
                .prefix(PluginWidgetBounds.maxTabs))
            let active = (try? c.decodeIfPresent(String.self, forKey: .active)).map {
                PluginWidgetSanitizer.sanitizeText($0, maxBytes: PluginWidgetBounds.maxIdBytes)
            }
            self = .tabs(id: id, tabs: tabs, active: active)
        case "code":
            let rawText = (try? c.decodeIfPresent(String.self, forKey: .text)) ?? ""
            let text = PluginWidgetSanitizer.sanitizeText(
                rawText,
                allowMultiline: true,
                maxBytes: PluginWidgetBounds.maxCodeBytes
            )
            let lang = (try? c.decodeIfPresent(String.self, forKey: .lang)).map {
                PluginWidgetSanitizer.sanitizeText($0, maxBytes: PluginWidgetBounds.maxLangBytes)
            }
            let rawStart = (try? c.decodeIfPresent(Int64.self, forKey: .startLine))
            let startLine = rawStart.map { UInt32(clamping: max(0, $0)) }
            self = .code(text: text, lang: lang, startLine: startLine)
        case "diff":
            let rawText = (try? c.decodeIfPresent(String.self, forKey: .text)) ?? ""
            let text = PluginWidgetSanitizer.sanitizeText(
                rawText,
                allowMultiline: true,
                maxBytes: PluginWidgetBounds.maxDiffBytes
            )
            let path = (try? c.decodeIfPresent(String.self, forKey: .path)).map {
                PluginWidgetSanitizer.sanitizeText($0, maxBytes: PluginWidgetBounds.maxShortTextBytes)
            }
            self = .diff(text: text, path: path)
        case "stats":
            let items = Array(((try? c.decodeIfPresent([PluginStatItem].self, forKey: .items)) ?? [])
                .prefix(PluginWidgetBounds.maxStats))
            self = .stats(items: items)
        case "badge":
            let text = PluginWidgetSanitizer.sanitizeText(
                (try? c.decodeIfPresent(String.self, forKey: .text)) ?? "",
                maxBytes: PluginWidgetBounds.maxTitleBytes
            )
            let tone = (try? c.decodeIfPresent(PluginBadgeTone.self, forKey: .tone)) ?? .neutral
            let icon = (try? c.decodeIfPresent(String.self, forKey: .icon)).map {
                PluginWidgetSanitizer.sanitizeText($0, maxBytes: PluginWidgetBounds.maxIconBytes)
            }
            self = .badge(text: text, tone: tone, icon: icon)
        case "input":
            let id = PluginWidgetSanitizer.sanitizeText(
                (try? c.decodeIfPresent(String.self, forKey: .id)) ?? "",
                maxBytes: PluginWidgetBounds.maxIdBytes
            )
            let value = PluginWidgetSanitizer.sanitizeText(
                (try? c.decodeIfPresent(String.self, forKey: .value)) ?? "",
                maxBytes: PluginWidgetBounds.maxInputBytes
            )
            let placeholder = (try? c.decodeIfPresent(String.self, forKey: .placeholder)).map {
                PluginWidgetSanitizer.sanitizeText($0, maxBytes: PluginWidgetBounds.maxShortTextBytes)
            }
            let submitLabel = (try? c.decodeIfPresent(String.self, forKey: .submitLabel)).map {
                PluginWidgetSanitizer.sanitizeText($0, maxBytes: PluginWidgetBounds.maxTitleBytes)
            }
            self = .input(id: id, value: value, placeholder: placeholder, submitLabel: submitLabel)
        default:
            self = .unknown
        }
    }

    func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        switch self {
        case .section(let title, let children):
            try c.encode("section", forKey: .kind)
            try c.encodeIfPresent(title, forKey: .title)
            try c.encode(children, forKey: .children)
        case .row(let children):
            try c.encode("row", forKey: .kind)
            try c.encode(children, forKey: .children)
        case .text(let text, let tone, let style, let multiline):
            try c.encode("text", forKey: .kind)
            try c.encode(text, forKey: .text)
            try c.encode(tone, forKey: .tone)
            try c.encode(style, forKey: .style)
            try c.encode(multiline, forKey: .multiline)
        case .markdown(let text):
            try c.encode("markdown", forKey: .kind)
            try c.encode(text, forKey: .text)
        case .keyValue(let key, let value, let tone, let monospace):
            try c.encode("key_value", forKey: .kind)
            try c.encode(key, forKey: .key)
            try c.encode(value, forKey: .value)
            try c.encode(tone, forKey: .tone)
            try c.encode(monospace, forKey: .monospace)
        case .progress(let value, let max, let label, let sublabel, let style, let tone):
            try c.encode("progress", forKey: .kind)
            try c.encode(value, forKey: .value)
            try c.encode(max, forKey: .max)
            try c.encodeIfPresent(label, forKey: .label)
            try c.encodeIfPresent(sublabel, forKey: .sublabel)
            try c.encode(style, forKey: .style)
            try c.encode(tone, forKey: .tone)
        case .list(let title, let items, let emptyText):
            try c.encode("list", forKey: .kind)
            try c.encodeIfPresent(title, forKey: .title)
            try c.encode(items, forKey: .items)
            try c.encodeIfPresent(emptyText, forKey: .emptyText)
        case .button(let id, let label, let icon, let style, let disabled, let action):
            try c.encode("button", forKey: .kind)
            try c.encode(id, forKey: .id)
            try c.encode(label, forKey: .label)
            try c.encodeIfPresent(icon, forKey: .icon)
            try c.encode(style, forKey: .style)
            try c.encode(disabled, forKey: .disabled)
            try c.encodeIfPresent(action, forKey: .action)
        case .table(let id, let columns, let rows, let emptyText, let selectable, let selectedRow):
            try c.encode("table", forKey: .kind)
            try c.encodeIfPresent(id, forKey: .id)
            try c.encode(columns, forKey: .columns)
            try c.encode(rows, forKey: .rows)
            try c.encodeIfPresent(emptyText, forKey: .emptyText)
            try c.encode(selectable, forKey: .selectable)
            try c.encodeIfPresent(selectedRow, forKey: .selectedRow)
        case .tabs(let id, let tabs, let active):
            try c.encode("tabs", forKey: .kind)
            try c.encode(id, forKey: .id)
            try c.encode(tabs, forKey: .tabs)
            try c.encodeIfPresent(active, forKey: .active)
        case .code(let text, let lang, let startLine):
            try c.encode("code", forKey: .kind)
            try c.encode(text, forKey: .text)
            try c.encodeIfPresent(lang, forKey: .lang)
            try c.encodeIfPresent(startLine, forKey: .startLine)
        case .diff(let text, let path):
            try c.encode("diff", forKey: .kind)
            try c.encode(text, forKey: .text)
            try c.encodeIfPresent(path, forKey: .path)
        case .stats(let items):
            try c.encode("stats", forKey: .kind)
            try c.encode(items, forKey: .items)
        case .badge(let text, let tone, let icon):
            try c.encode("badge", forKey: .kind)
            try c.encode(text, forKey: .text)
            try c.encode(tone, forKey: .tone)
            try c.encodeIfPresent(icon, forKey: .icon)
        case .input(let id, let value, let placeholder, let submitLabel):
            try c.encode("input", forKey: .kind)
            try c.encode(id, forKey: .id)
            try c.encode(value, forKey: .value)
            try c.encodeIfPresent(placeholder, forKey: .placeholder)
            try c.encodeIfPresent(submitLabel, forKey: .submitLabel)
        case .unknown:
            try c.encode("unknown", forKey: .kind)
        }
    }

    /// Clamps tree depth (`<= PluginWidgetBounds.maxDepth`) and total recursive node count.
    static func clampNodes(_ nodes: [PluginWidgetNode], maxNodes: Int = PluginWidgetBounds.maxNodesPerPanel) -> [PluginWidgetNode] {
        var remaining = maxNodes
        func clamp(_ node: PluginWidgetNode, depth: Int) -> PluginWidgetNode? {
            guard depth <= PluginWidgetBounds.maxDepth, remaining > 0 else { return nil }
            remaining -= 1
            switch node {
            case .section(let title, let children):
                let bounded = children.compactMap { clamp($0, depth: depth + 1) }
                return .section(title: title, children: bounded)
            case .row(let children):
                let bounded = children.compactMap { clamp($0, depth: depth + 1) }
                return .row(children: bounded)
            case .list(let title, let items, let emptyText):
                let cap = min(PluginWidgetBounds.maxListItems, remaining)
                let boundedItems = Array(items.prefix(max(0, cap)))
                remaining -= boundedItems.count
                return .list(title: title, items: boundedItems, emptyText: emptyText)
            case .table(let id, let columns, let rows, let emptyText, let selectable, let selectedRow):
                let cap = min(PluginWidgetBounds.maxTableRows, remaining)
                let boundedRows = Array(rows.prefix(max(0, cap)))
                remaining -= boundedRows.count
                return .table(id: id, columns: columns, rows: boundedRows, emptyText: emptyText, selectable: selectable, selectedRow: selectedRow)
            case .tabs(let id, let tabs, let active):
                let cap = min(PluginWidgetBounds.maxTabs, remaining)
                let boundedTabs = Array(tabs.prefix(max(0, cap)))
                remaining -= boundedTabs.count
                return .tabs(id: id, tabs: boundedTabs, active: active)
            case .stats(let items):
                let cap = min(PluginWidgetBounds.maxStats, remaining)
                let boundedItems = Array(items.prefix(max(0, cap)))
                remaining -= boundedItems.count
                return .stats(items: boundedItems)
            default:
                return node
            }
        }
        return nodes.compactMap { clamp($0, depth: 1) }
    }
}

struct PluginPanelInfo: Identifiable, Hashable, Codable, Sendable {
    let plugin: String
    let id: String
    let pane: UInt64?
    let title: String
    let icon: String?
    let order: Int32
    let nodes: [PluginWidgetNode]
    let updatedSeq: UInt64

    var stableId: String {
        "\(plugin)\u{0}\(id)\u{0}\(pane.map(String.init) ?? "global")"
    }

    private enum CodingKeys: String, CodingKey {
        case plugin, id, pane, title, icon, order, nodes
        case updatedSeq = "updated_seq"
    }

    init(
        plugin: String,
        id: String,
        pane: UInt64?,
        title: String,
        icon: String?,
        order: Int32,
        nodes: [PluginWidgetNode],
        updatedSeq: UInt64
    ) {
        self.plugin = PluginWidgetSanitizer.sanitizeText(plugin, maxBytes: 128)
        self.id = id
        self.pane = pane
        let cleanTitle = PluginWidgetSanitizer.sanitizeText(title, maxBytes: PluginWidgetBounds.maxTitleBytes)
        self.title = cleanTitle.isEmpty ? id : cleanTitle
        self.icon = icon
        self.order = order
        self.nodes = PluginWidgetNode.clampNodes(nodes)
        self.updatedSeq = updatedSeq
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        let rawPlugin = (try? c.decodeIfPresent(String.self, forKey: .plugin)) ?? ""
        let rawId = (try? c.decodeIfPresent(String.self, forKey: .id)) ?? ""
        let rawTitle = (try? c.decodeIfPresent(String.self, forKey: .title)) ?? ""
        let rawIcon = try? c.decodeIfPresent(String.self, forKey: .icon)
        let rawNodes = (try? c.decodeIfPresent([PluginWidgetNode].self, forKey: .nodes)) ?? []
        self.init(
            plugin: rawPlugin,
            id: PluginWidgetSanitizer.sanitizeText(rawId, maxBytes: PluginWidgetBounds.maxIdBytes),
            pane: c.decodeOptionalPaneId(forKey: .pane),
            title: rawTitle,
            icon: rawIcon.map { PluginWidgetSanitizer.sanitizeText($0, maxBytes: PluginWidgetBounds.maxIconBytes) },
            order: c.decodeClampedInt32(forKey: .order),
            nodes: rawNodes,
            updatedSeq: c.decodeClampedUInt64(forKey: .updatedSeq)
        )
    }
}

struct PluginWidgetsSnapshot: Equatable, Codable, Sendable {
    let badges: [PluginBadgeInfo]
    let panels: [PluginPanelInfo]
    let seq: UInt64

    private enum CodingKeys: String, CodingKey {
        case badges, panels, seq
    }

    init(badges: [PluginBadgeInfo] = [], panels: [PluginPanelInfo] = [], seq: UInt64 = 0) {
        self.badges = Array(badges.prefix(PluginWidgetBounds.maxBadgesTotal))
        self.panels = Array(panels.prefix(PluginWidgetBounds.maxPanelsTotal))
        self.seq = seq
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        let badges = (try? c.decodeIfPresent([PluginBadgeInfo].self, forKey: .badges)) ?? []
        let panels = (try? c.decodeIfPresent([PluginPanelInfo].self, forKey: .panels)) ?? []
        let seq = c.decodeClampedUInt64(forKey: .seq)
        self.init(badges: badges, panels: panels, seq: seq)
    }
}

struct PluginWidgetsChangedNotice: Equatable, Codable, Sendable {
    let kind: PluginWidgetsChangedKind
    let seq: UInt64
    let pane: UInt64?
    let plugin: String?

    private enum CodingKeys: String, CodingKey {
        case kind, seq, pane, plugin
    }

    init(kind: PluginWidgetsChangedKind = .all, seq: UInt64 = 0, pane: UInt64? = nil, plugin: String? = nil) {
        self.kind = kind
        self.seq = seq
        self.pane = pane
        self.plugin = plugin.map { PluginWidgetSanitizer.sanitizeText($0, maxBytes: 128) }
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        let kind = (try? c.decodeIfPresent(PluginWidgetsChangedKind.self, forKey: .kind)) ?? .all
        let seq = c.decodeClampedUInt64(forKey: .seq)
        let pane = c.decodeOptionalPaneId(forKey: .pane)
        let plugin = try? c.decodeIfPresent(String.self, forKey: .plugin)
        self.init(kind: kind, seq: seq, pane: pane, plugin: plugin)
    }
}

struct PluginBlockTypeInfo: Identifiable, Hashable, Codable, Sendable {
    let plugin: String
    let id: String
    let title: String
    let icon: String?
    let description: String?

    var stableId: String { "\(plugin)\u{0}\(id)" }

    init(plugin: String, id: String, title: String, icon: String? = nil, description: String? = nil) {
        self.plugin = PluginWidgetSanitizer.sanitizeText(plugin, maxBytes: 128)
        self.id = PluginWidgetSanitizer.sanitizeText(id, maxBytes: PluginWidgetBounds.maxIdBytes)
        let cleanTitle = PluginWidgetSanitizer.sanitizeText(title, maxBytes: PluginWidgetBounds.maxTitleBytes)
        self.title = cleanTitle.isEmpty ? self.id : cleanTitle
        self.icon = icon.map { PluginWidgetSanitizer.sanitizeText($0, maxBytes: PluginWidgetBounds.maxIconBytes) }
        self.description = description.map { PluginWidgetSanitizer.sanitizeText($0, maxBytes: 256) }
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        self.init(
            plugin: (try? c.decodeIfPresent(String.self, forKey: .plugin)) ?? "",
            id: (try? c.decodeIfPresent(String.self, forKey: .id)) ?? "",
            title: (try? c.decodeIfPresent(String.self, forKey: .title)) ?? "",
            icon: try? c.decodeIfPresent(String.self, forKey: .icon),
            description: try? c.decodeIfPresent(String.self, forKey: .description)
        )
    }
}

struct PluginBlockInfo: Identifiable, Hashable, Codable, Sendable {
    let id: String
    let plugin: String
    let kind: String
    let title: String
    let icon: String?
    let pane: UInt64?
    let nodes: [PluginWidgetNode]
    let dock: [PluginWidgetNode]
    let hasRendered: Bool
    let initializing: Bool
    let updatedSeq: UInt64

    private enum CodingKeys: String, CodingKey {
        case id, plugin, kind, title, icon, pane, nodes, dock
        case hasRendered = "has_rendered"
        case initializing
        case updatedSeq = "updated_seq"
    }

    init(
        id: String,
        plugin: String,
        kind: String,
        title: String,
        icon: String? = nil,
        pane: UInt64? = nil,
        nodes: [PluginWidgetNode] = [],
        dock: [PluginWidgetNode] = [],
        hasRendered: Bool = false,
        initializing: Bool = false,
        updatedSeq: UInt64 = 0
    ) {
        self.id = PluginWidgetSanitizer.sanitizeText(id, maxBytes: PluginWidgetBounds.maxIdBytes)
        self.plugin = PluginWidgetSanitizer.sanitizeText(plugin, maxBytes: 128)
        self.kind = PluginWidgetSanitizer.sanitizeText(kind, maxBytes: PluginWidgetBounds.maxIdBytes)
        let cleanTitle = PluginWidgetSanitizer.sanitizeText(title, maxBytes: PluginWidgetBounds.maxTitleBytes)
        self.title = cleanTitle.isEmpty ? self.kind : cleanTitle
        self.icon = icon.map { PluginWidgetSanitizer.sanitizeText($0, maxBytes: PluginWidgetBounds.maxIconBytes) }
        self.pane = pane
        self.nodes = PluginWidgetNode.clampNodes(nodes, maxNodes: PluginWidgetBounds.blockMaxNodes)
        self.dock = PluginWidgetNode.clampNodes(dock, maxNodes: PluginWidgetBounds.blockMaxDockNodes)
        self.hasRendered = hasRendered
        self.initializing = initializing
        self.updatedSeq = updatedSeq
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        self.init(
            id: (try? c.decodeIfPresent(String.self, forKey: .id)) ?? "",
            plugin: (try? c.decodeIfPresent(String.self, forKey: .plugin)) ?? "",
            kind: (try? c.decodeIfPresent(String.self, forKey: .kind)) ?? "",
            title: (try? c.decodeIfPresent(String.self, forKey: .title)) ?? "",
            icon: try? c.decodeIfPresent(String.self, forKey: .icon),
            pane: c.decodeOptionalPaneId(forKey: .pane),
            nodes: (try? c.decodeIfPresent([PluginWidgetNode].self, forKey: .nodes)) ?? [],
            dock: (try? c.decodeIfPresent([PluginWidgetNode].self, forKey: .dock)) ?? [],
            hasRendered: (try? c.decodeIfPresent(Bool.self, forKey: .hasRendered)) ?? false,
            initializing: (try? c.decodeIfPresent(Bool.self, forKey: .initializing)) ?? false,
            updatedSeq: c.decodeClampedUInt64(forKey: .updatedSeq)
        )
    }

    func toSpec(host: HostId) -> PluginBlockSpec {
        PluginBlockSpec(id: id, plugin: plugin, kind: kind, title: title, icon: icon, host: host, pane: pane)
    }
}

struct PluginPanelActionInvoke: Equatable, Codable, Sendable {
    let plugin: String
    let panelId: String
    let buttonId: String
    let pane: UInt64?

    private enum CodingKeys: String, CodingKey {
        case plugin
        case panelId = "panel_id"
        case buttonId = "button_id"
        case pane
    }
}

// MARK: - Reactive Widget Store

/// Central reactive store for declarative plugin badges and inspector panels across hosts.
@MainActor
@Observable
final class PluginWidgetStore {
    static let didChangeNotification = Notification.Name("ThurmPluginWidgetsDidChange")

    private(set) var badgesByHost: [HostId: [PluginBadgeInfo]] = [:]
    private(set) var panelsByHost: [HostId: [PluginPanelInfo]] = [:]
    private(set) var seqByHost: [HostId: UInt64] = [:]

    init() {}

    static func decodeSnapshot(from value: Any?) -> PluginWidgetsSnapshot? {
        let data: Data
        if let rawData = value as? Data {
            data = rawData
        } else if let text = value as? String, let utf8 = text.data(using: .utf8) {
            data = utf8
        } else if let obj = value, JSONSerialization.isValidJSONObject(obj),
                  let serialized = try? JSONSerialization.data(withJSONObject: obj)
        {
            data = serialized
        } else {
            return nil
        }
        return try? JSONDecoder().decode(PluginWidgetsSnapshot.self, from: data)
    }

    static func decodeNotice(from value: Any?) -> PluginWidgetsChangedNotice? {
        let data: Data
        if let rawData = value as? Data {
            data = rawData
        } else if let text = value as? String, let utf8 = text.data(using: .utf8) {
            data = utf8
        } else if let obj = value, JSONSerialization.isValidJSONObject(obj),
                  let serialized = try? JSONSerialization.data(withJSONObject: obj)
        {
            data = serialized
        } else {
            return nil
        }
        return try? JSONDecoder().decode(PluginWidgetsChangedNotice.self, from: data)
    }

    func applySnapshot(_ snapshot: PluginWidgetsSnapshot, for host: HostId = localHost, notify: Bool = true) {
        let sortedBadges = snapshot.badges
            .filter { !$0.id.isEmpty && !$0.plugin.isEmpty }
            .sorted {
                ($0.order, $0.plugin, $0.id, $0.pane ?? 0) < ($1.order, $1.plugin, $1.id, $1.pane ?? 0)
            }
        let sortedPanels = snapshot.panels
            .filter { !$0.id.isEmpty && !$0.plugin.isEmpty }
            .sorted {
                ($0.order, $0.plugin, $0.id, $0.pane ?? 0) < ($1.order, $1.plugin, $1.id, $1.pane ?? 0)
            }
        let prevBadges = badgesByHost[host] ?? []
        let prevPanels = panelsByHost[host] ?? []
        let badgesChanged = prevBadges != sortedBadges
        let panelsChanged = prevPanels != sortedPanels
        let changed = badgesChanged || panelsChanged
        if badgesChanged {
            if sortedBadges.isEmpty {
                badgesByHost.removeValue(forKey: host)
            } else {
                badgesByHost[host] = sortedBadges
            }
        }
        if panelsChanged {
            if sortedPanels.isEmpty {
                panelsByHost.removeValue(forKey: host)
            } else {
                panelsByHost[host] = sortedPanels
            }
        }
        if seqByHost[host] != snapshot.seq {
            seqByHost[host] = snapshot.seq
        }
        if changed && notify {
            NotificationCenter.default.post(name: Self.didChangeNotification, object: self, userInfo: ["host": host])
        }
    }

    @discardableResult
    func clearHost(_ host: HostId, notify: Bool = true) -> Bool {
        let hadBadges = !(badgesByHost[host]?.isEmpty ?? true)
        let hadPanels = !(panelsByHost[host]?.isEmpty ?? true)
        if badgesByHost[host] != nil {
            badgesByHost.removeValue(forKey: host)
        }
        if panelsByHost[host] != nil {
            panelsByHost.removeValue(forKey: host)
        }
        if seqByHost[host] != nil {
            seqByHost.removeValue(forKey: host)
        }
        let hadAny = hadBadges || hadPanels
        if hadAny && notify {
            NotificationCenter.default.post(name: Self.didChangeNotification, object: self, userInfo: ["host": host])
        }
        return hadAny
    }

    /// Pane-scoped badges for a single pane, filtered by target (`sidebar` excludes `.header`,
    /// `header` excludes `.sidebar`), sorted deterministically and capped at `maxBadgesPerPane` (4).
    func paneBadges(for pane: PaneKey, target: PluginBadgeTarget) -> [PluginBadgeInfo] {
        guard let list = badgesByHost[pane.host], !list.isEmpty else { return [] }
        let filtered = list.filter { badge in
            guard badge.pane == pane.id else { return false }
            switch target {
            case .sidebar: return badge.target != .header
            case .header: return badge.target != .sidebar
            case .both: return true
            }
        }
        return Array(filtered.prefix(PluginWidgetBounds.maxBadgesPerPane))
    }

    /// Pane-scoped sidebar badges across a tab's panes (focused pane first), deduplicated and
    /// capped at `maxBadgesPerPane` (4).
    func sidebarBadges(for panes: [PaneKey]) -> [PluginBadgeInfo] {
        guard !panes.isEmpty else { return [] }
        var seen: Set<String> = []
        var result: [PluginBadgeInfo] = []
        for pane in panes {
            for badge in paneBadges(for: pane, target: .sidebar) {
                if seen.insert(badge.stableId).inserted {
                    result.append(badge)
                    if result.count >= PluginWidgetBounds.maxBadgesPerPane {
                        return result
                    }
                }
            }
        }
        return result
    }

    /// Global badges (`pane == nil`) for `host`, capped at `maxGlobalBadges` (8).
    func globalBadges(for host: HostId, target: PluginBadgeTarget = .both) -> [PluginBadgeInfo] {
        guard let list = badgesByHost[host], !list.isEmpty else { return [] }
        let filtered = list.filter { badge in
            guard badge.pane == nil else { return false }
            switch target {
            case .sidebar: return badge.target != .header
            case .header: return badge.target != .sidebar
            case .both: return true
            }
        }
        return Array(filtered.prefix(PluginWidgetBounds.maxGlobalBadges))
    }

    /// Panels visible for `pane`: matching pane-scoped panels (`<= 4`) and global panels (`<= 8`),
    /// sorted by `(order, plugin, id, pane)`. If a plugin registers both a pane-scoped and a
    /// global panel with the same `id`, the pane-scoped one takes precedence.
    func panels(for pane: PaneKey) -> [PluginPanelInfo] {
        guard let list = panelsByHost[pane.host], !list.isEmpty else { return [] }
        let paneScoped = Array(list.filter { $0.pane == pane.id }.prefix(PluginWidgetBounds.maxPanelsPerPane))
        let paneKeys = Set(paneScoped.map { "\($0.plugin)\u{0}\($0.id)" })
        let globalScoped = Array(
            list.filter { $0.pane == nil && !paneKeys.contains("\($0.plugin)\u{0}\($0.id)") }
                .prefix(PluginWidgetBounds.maxGlobalPanels)
        )
        return (paneScoped + globalScoped).sorted {
            ($0.order, $0.plugin, $0.id, $0.pane ?? 0) < ($1.order, $1.plugin, $1.id, $1.pane ?? 0)
        }
    }

    /// Resolves a specific panel for `pane` (preferring pane-scoped exact match, else global).
    func panel(plugin: String, id: String, for pane: PaneKey) -> PluginPanelInfo? {
        guard let list = panelsByHost[pane.host] else { return nil }
        if let exact = list.first(where: { $0.plugin == plugin && $0.id == id && $0.pane == pane.id }) {
            return exact
        }
        return list.first(where: { $0.plugin == plugin && $0.id == id && $0.pane == nil })
    }
}
