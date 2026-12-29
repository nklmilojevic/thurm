import AppKit
import CThurm

/// Selectable icons for `[[remote]]` hosts. Preset names map to SF Symbols on macOS; any other
/// valid SF Symbol name works too (as `[programs]` does), falling back to `"globe"`.
enum RemoteIcon {
    struct Preset: Equatable, Identifiable, Sendable {
        /// Value written to `[[remote]].icon` (`""` resets to the default globe).
        let id: String
        let label: String
        let symbol: String
    }

    static let defaultSymbol = "globe"

    static let presets: [Preset] = [
        Preset(id: "", label: "Default", symbol: "globe"),
        Preset(id: "mac-studio", label: "Mac Studio", symbol: "macstudio"),
        Preset(id: "mac-mini", label: "Mac mini", symbol: "macmini"),
        Preset(id: "macbook", label: "MacBook", symbol: "macbook"),
        Preset(id: "imac", label: "iMac", symbol: "desktopcomputer"),
        Preset(id: "mac-pro", label: "Mac Pro", symbol: "macpro.gen3"),
        Preset(id: "pc", label: "PC", symbol: "pc"),
        Preset(id: "server", label: "Server", symbol: "server.rack"),
        Preset(id: "cloud", label: "Cloud", symbol: "cloud"),
        Preset(id: "cpu", label: "Compute", symbol: "cpu"),
        Preset(id: "drive", label: "Storage", symbol: "externaldrive"),
        Preset(id: "terminal", label: "Terminal", symbol: "terminal"),
    ]

    private static let byId: [String: String] = Dictionary(
        uniqueKeysWithValues: presets.filter { !$0.id.isEmpty }.map { ($0.id, $0.symbol) }
    )

    /// The preset id matching a saved `[[remote]].icon` value (`""` for default, `nil` for a
    /// custom SF Symbol outside `presets`).
    static func presetId(for raw: String?) -> String? {
        guard let trimmed = raw?.trimmingCharacters(in: .whitespacesAndNewlines), !trimmed.isEmpty else {
            return ""
        }
        if byId[trimmed] != nil { return trimmed }
        if let match = presets.first(where: { !$0.id.isEmpty && $0.symbol == trimmed }) {
            return match.id
        }
        if trimmed == defaultSymbol { return "" }
        return nil
    }

    /// The SF Symbol name for a remote host's `icon` setting.
    static func symbol(
        for raw: String?,
        symbolExists: (String) -> Bool = { NSImage(systemSymbolName: $0, accessibilityDescription: nil) != nil }
    ) -> String {
        guard let trimmed = raw?.trimmingCharacters(in: .whitespacesAndNewlines), !trimmed.isEmpty else {
            return defaultSymbol
        }
        let candidate = byId[trimmed] ?? trimmed
        return symbolExists(candidate) ? candidate : defaultSymbol
    }
}

/// `config.window.option_as_alt`.
enum OptionAsAlt: String, Sendable {
    case none, left, right, both, automatic
}

/// `config.window.pane_headers`: how per-pane header strips are displayed.
enum PaneHeadersMode: String, Sendable {
    case always, hover, hidden
}

/// `config.window.toolbar_visibility`: how the top toolbar and tab strip are displayed.
enum ToolbarVisibility: String, Sendable {
    case always, hover, hidden
}

/// `config.window.app_icon_visibility`: where Thurm shows its icon on macOS.
enum AppIconVisibility: String, Sendable {
    case dockOnly = "dock_only"
    case dockAndMenuBar = "dock_and_menu_bar"
    case menuBarOnly = "menu_bar_only"
}

/// `config.terminal.custom_url_schemes`: policy for opening custom URL schemes from terminal links.
enum CustomURLSchemesPolicy: String, Sendable {
    case ask, always, never
}

/// `config.quick_terminal.position`: the screen edge the quick terminal slides in from.
enum QuickTerminalPosition: String, Sendable {
    case top, bottom, left, right, center
}

/// Resolved color theme (colors are 0xRRGGBB).
struct Theme: Equatable, Sendable {
    var name: String
    var foreground: UInt32
    var background: UInt32
    var cursor: UInt32
    var cursorText: UInt32
    var selectionForeground: UInt32
    var selectionBackground: UInt32
    var palette: [UInt32]

    static let fallback = Theme(name: "thurm",
                                foreground: 0xD6DDE6,
                                background: 0x0E1116,
                                cursor: 0x9FB4C8,
                                cursorText: 0x0E1116,
                                selectionForeground: 0x0E1116,
                                selectionBackground: 0x9FB4C8,
                                palette: [])

    /// Relative luminance of the background below 0.5 (same rule as `Theme::is_dark`).
    var isDark: Bool { luminance(background) < 0.5 }
}

/// A built-in theme as listed by `Config::ui_json`.
extension Theme {
    /// From the JSON of `thurm_proto`'s / `thurm_config::Theme` (missing fields: the fallback's).
    init(json t: [String: Any]) {
        var theme = Theme.fallback
        theme.name = jsonString(t["name"]) ?? theme.name
        theme.foreground = UInt32(truncatingIfNeeded: jsonUInt64(t["foreground"]) ?? UInt64(theme.foreground))
        theme.background = UInt32(truncatingIfNeeded: jsonUInt64(t["background"]) ?? UInt64(theme.background))
        theme.cursor = UInt32(truncatingIfNeeded: jsonUInt64(t["cursor"]) ?? UInt64(theme.cursor))
        theme.cursorText = UInt32(truncatingIfNeeded: jsonUInt64(t["cursor_text"]) ?? UInt64(theme.cursorText))
        theme.selectionForeground = UInt32(truncatingIfNeeded:
            jsonUInt64(t["selection_foreground"]) ?? UInt64(theme.selectionForeground))
        theme.selectionBackground = UInt32(truncatingIfNeeded:
            jsonUInt64(t["selection_background"]) ?? UInt64(theme.selectionBackground))
        if let palette = t["palette"] as? [Any] {
            theme.palette = palette.map { UInt32(truncatingIfNeeded: jsonUInt64($0) ?? 0) }
        }
        self = theme
    }

    func jsonObject() -> [String: Any] {
        var pal = Array(palette.prefix(16))
        while pal.count < 16 {
            pal.append(pal.last ?? foreground)
        }
        return [
            "name": name,
            "foreground": foreground,
            "background": background,
            "cursor": cursor,
            "cursor_text": cursorText,
            "selection_foreground": selectionForeground,
            "selection_background": selectionBackground,
            "palette": pal,
        ]
    }

    func toJSONString() -> String {
        JSON.encode(jsonObject())
    }
}

struct ThemeChoice: Sendable {
    let name: String
    let dark: Bool
    /// One of Thurm's own themes (the rest come from the bundled collection).
    let own: Bool
}

func luminance(_ rgb: UInt32) -> Double {
    func lin(_ c: UInt32) -> Double {
        let v = Double(c & 0xFF) / 255
        return v <= 0.04045 ? v / 12.92 : pow((v + 0.055) / 1.055, 2.4)
    }
    return 0.2126 * lin(rgb >> 16) + 0.7152 * lin(rgb >> 8) + 0.0722 * lin(rgb)
}

/// Whether the app is currently drawn in a dark appearance.
@MainActor
var systemIsDark: Bool {
    NSApp.effectiveAppearance.bestMatch(from: [.darkAqua, .aqua]) == .darkAqua
}

struct AgentPreset: Sendable {
    let name: String
    let command: [String]
}

/// An entry of the Commands menu: a `[[commands]]` entry, or an action of a plugin. The daemon
/// runs it by name; `key` is a `[keybindings]`-style chord.
struct UserCommand: Equatable, Sendable {
    let name: String
    let key: String
    var title: String = ""
    var description: String = ""
    /// A submenu of the Commands menu ("Git"); none for "" and "Commands".
    var category: String = ""
    /// Only on its key, not in the menu or the palette.
    var hidden = false
    /// What the action gets on this entry, as JSON (a key bound with arguments).
    var args: String? = nil
    /// Extra search terms for the command palette (not shown in menus).
    var keywords: [String] = []
    /// Daemon host that provides this action (`nil` means `localHost`).
    var host: HostId? = nil

    var displayTitle: String { title.isEmpty ? name : title }

    /// Extra text indexed by the command palette (keywords and description).
    var searchExtras: String {
        let parts = keywords.filter { !$0.isEmpty } + (description.isEmpty ? [] : [description])
        return parts.joined(separator: " ")
    }
}

/// `colors.display_p3` of the loaded config: theme colors are Display P3 values, as the
/// terminal draws them, so the chrome around it matches.
@MainActor
var themeColorsAreDisplayP3 = false

/// Converts 0xRRGGBB to an NSColor.
@MainActor
func colorFromRGB(_ rgb: UInt32, alpha: CGFloat = 1) -> NSColor {
    let r = CGFloat((rgb >> 16) & 0xFF) / 255
    let g = CGFloat((rgb >> 8) & 0xFF) / 255
    let b = CGFloat(rgb & 0xFF) / 255
    if themeColorsAreDisplayP3 { return NSColor(displayP3Red: r, green: g, blue: b, alpha: alpha) }
    return NSColor(srgbRed: r, green: g, blue: b, alpha: alpha)
}

/// The UI relevant part of the user's config, parsed from `thurm_config_json()`
/// (see `Config::ui_json` in crates/thurm-config).
extension AppConfig: FontSettings {}

final class AppConfig {
    // [font]
    var fontFamily = "JetBrains Mono"
    var fontStyle: String?
    var fontSize: CGFloat = 16
    var lineHeight: CGFloat = 1
    var letterSpacing: CGFloat = 0
    var fontFallback: [String] = ["SF Mono", "Menlo"]
    var fontFamilyBold: String?
    var fontFamilyItalic: String?
    var fontFamilyBoldItalic: String?
    var fontThicken = true
    /// 0...1 (`thicken_strength / 255`).
    var thickenStrength: CGFloat = 1
    var nerdFontSymbols = true
    /// OpenType features for CoreText (ligature switches already folded in by the Rust side).
    var fontFeatures: [String] = []

    // [window]
    var paddingX: CGFloat = 8
    var paddingY: CGFloat = 6
    var paddingExtend: PaddingExtendMode = .automatic
    var programHeaderColor = false
    var opacity: CGFloat = 1
    var optionAsAlt: OptionAsAlt = .none
    var columns = 110
    var rows = 32
    var confirmClose = true
    var unfocusedSplitDim: CGFloat = 0.25
    /// `window.active_pane_border`: outline the focused split pane in the accent color.
    var activePaneBorder = false
    /// `window.auto_balance`: even out a tab's splits when a pane opens or closes.
    var autoBalance = true
    var paneHeaders: PaneHeadersMode = .always
    var toolbarVisibility: ToolbarVisibility = .always
    var paneGap: CGFloat = 6
    var focusFollowsMouse = false
    var pinchToZoom = true
    var animationSpeed = AnimationSpeed.normal
    /// `window.tab_style == "sidebar"`: vertical tabs instead of the native tab bar.
    var sidebarTabs = true
    var quitAfterLastWindow = false
    var appIconVisibility: AppIconVisibility = .dockOnly
    /// `window.blur` > 0: blur what is behind a translucent window.
    var blur = 0
    /// `window.material`: the chrome's backdrop when the window is translucent.
    var material = WindowMaterial.theme
    var sidebarWidth: CGFloat = 240
    /// `window.sidebar_group_by_repo`: the sidebar's tabs under their repository.
    var sidebarGroupByRepo = true
    /// `window.sidebar_all_workspaces`: every workspace's tabs in the sidebar.
    var sidebarAllWorkspaces = false
    /// `window.sidebar_by_host`: every host's tabs in the sidebar, under the host.
    var sidebarByHost = true
    /// `window.sidebar_host`: with `sidebarByHost`, the one host listed (nil: every host).
    var sidebarHost: HostId?
    /// `window.sidebar_active_only`: only the tabs where something is going on.
    var sidebarActiveOnly = false
    /// `window.sidebar_compact`: single-line rows in the sidebar (icon and title only).
    var sidebarCompact = true
    var mouseNavigationButtons = true
    /// `window.sidebar_usage_claude` / `_codex` / `_agy`: whose subscription limits show below the tabs.
    var sidebarUsage: Set<UsageProvider> = []

    // [cursor]
    var cursorBlink = false
    var cursorThickness: CGFloat = 2
    var cursorShader: CursorShaderPreset = .none
    var cursorShaderCustomPath = ""
    var cursorShaderMinDistance: Int = CursorEffectTimeline.defaultMinHorizontalDistance

    // [terminal]
    var scrollMultiplier: CGFloat = 3
    var smoothScroll = true
    var smoothResize = true
    var tabCompletion = true
    var selectionCornerRadius: Float = 3.0
    var copyPulse = true
    var terminalAnchor: TerminalAnchorMode = .top
    var commandBlocksGutter: CommandBlockGutterMode = .quiet
    var commandBlocksStickyHeader: CommandBlockStickyHeaderMode = .scrollback
    var commandBlocksBadges = true
    var customURLSchemes: CustomURLSchemesPolicy = .ask
    var trustedURLSchemes: [String] = []

    // [session]
    var quitTerminates = false

    // [security]
    var autoSecureInput = true
    var secureInputIndicator = true
    var confirmMultilinePaste = true

    // [notifications]
    var notificationsEnabled = true
    var programNotifications = true
    var bellBadge = true
    var notices: [NoticeState: StateNotice] = [
        .working: StateNotice(tabIndicator: true, notify: false, badge: false, sound: "none"),
        .waiting: StateNotice(tabIndicator: true, notify: true, badge: true, sound: "default"),
        .blocked: StateNotice(tabIndicator: true, notify: true, badge: true, sound: "default"),
        .finished: StateNotice(tabIndicator: true, notify: true, badge: true, sound: "default"),
        .failed: StateNotice(tabIndicator: true, notify: true, badge: true, sound: "default"),
        .idle: StateNotice(tabIndicator: true, notify: false, badge: false, sound: "none"),
    ]

    // [ai]
    var aiExplain = false

    // [agents]
    static let defaultBringToMiddlePauseMs: UInt64 = 800
    static let minBringToMiddlePauseMs: UInt64 = 200
    static let maxBringToMiddlePauseMs: UInt64 = 5000
    var agentDefaultView: AgentDefaultView = .terminal
    var bringToMiddle = true
    var bringToMiddlePauseMs: UInt64 = AppConfig.defaultBringToMiddlePauseMs
    var parkedUrgencySort = true

    // [programs]
    var nvimSplitDelegation = true

    // [push]
    struct Push: Sendable {
        var enabled = true
        var relay: String?
        var code: String?
    }
    var push = Push()

    // [updates]
    var updateChannel = "auto"
    var checkForUpdates = true
    var downloadUpdates = false
    var quietUpdateRelaunch = false

    // [quick_terminal]
    var quickHotkey = ""
    var quickPosition: QuickTerminalPosition = .top
    var quickSize: CGFloat = 0.4
    var quickAutohide = true
    /// "main": the screen with the menu bar, else the one with the mouse pointer.
    var quickOnMainScreen = false
    var quickAnimationDuration: TimeInterval = 0.2
    /// nil: `opacity` (the window's).
    var quickOpacity: CGFloat?

    // [colors]
    var improveContrast = false
    var themePalette = false
    var blendBackgrounds = false
    var displayP3 = false
    var linearBlending = false
    var themeIcons = true

    /// What the renderer does to cell colors. The theme palette implies better contrast.
    var colorAdjustments: ColorAdjustments {
        ColorAdjustments(minimumContrast: improveContrast || themePalette ? Self.improvedContrast : 1,
                         palette: Array(theme.palette.prefix(16)),
                         mapText: themePalette,
                         blendBackgrounds: blendBackgrounds,
                         displayP3: displayP3)
    }
    /// The contrast ratio "Improve text contrast" raises text to (WCAG AA, as Rex).
    static let improvedContrast = 4.5

    var theme = Theme.fallback
    /// `colors.theme`, split into its light and dark halves (equal for a single theme).
    var themeLight = Theme.fallback.name
    var themeDark = Theme.fallback.name
    var followsAppearance: Bool { themeLight != themeDark }
    var themes: [ThemeChoice] = []
    var agentPresets: [AgentPreset] = []
    /// `[[commands]]`, in the Shell menu's Commands submenu (and so in the command palette).
    var commands: [UserCommand] = []
    /// `[keybindings]`: chord → action name, or "none".
    var keybindings: [String: String] = [:]
    /// Programs with their own mark: 24x24 path data by icon id (`[programs]`).
    var programMarks: [String: String] = [:]
    /// `[[remote]]` hosts, by name (connected in the background; see Remote.swift).
    var remoteNames: [String] = []
    /// Enabled `[[remote]]` hosts (`enabled != false`), which auto-connect at startup.
    var enabledRemoteNames: [String] = []
    /// `[[remote]]` icons, by host name (preset id or SF Symbol; unset = default globe).
    var remoteIcons: [HostId: String] = [:]
    /// Explicit session-link aliases (`[[remote]].aliases`) mapping an incoming host alias (e.g.
    /// `"Work Mac"`) to its canonical configured `[[remote]].name` (e.g. `"Work-Mac"`).
    var remoteSessionLinkAliases: [String: HostId] = [:]
    var configPath = ""
    var loadError: String?
    /// Settings the config file has that this build doesn't know (ignored).
    var loadWarnings: [String] = []

    /// One line for a toast about `loadWarnings`.
    var warningSummary: String? {
        guard let first = loadWarnings.first else { return nil }
        let more = loadWarnings.count > 1 ? " (+\(loadWarnings.count - 1) more)" : ""
        return "Config: \(first)\(more)"
    }

    /// Loads (and on first run creates) the config through the Rust core, resolving the
    /// theme for the current system appearance.
    @MainActor
    static func load() -> AppConfig {
        let cfg = AppConfig()
        if let raw = thurm_config_json(systemIsDark) {
            let text = String(cString: raw)
            thurm_string_free(raw)
            if let obj = JSON.decode(text) as? [String: Any] {
                cfg.apply(obj)
            } else {
                cfg.loadError = "config JSON could not be parsed"
            }
        }
        if cfg.configPath.isEmpty, let raw = thurm_config_path() {
            cfg.configPath = String(cString: raw)
            thurm_string_free(raw)
        }
        return cfg
    }

    @MainActor
    func apply(_ root: [String: Any]) {
        loadError = jsonString(root["error"])
        loadWarnings = root["warnings"] as? [String] ?? []
        configPath = jsonString(root["config_path"]) ?? ""
        if let features = root["font_features"] as? [String] {
            fontFeatures = features
        }
        if let presets = root["agent_presets"] as? [[String: Any]] {
            agentPresets = presets.compactMap { p in
                guard let name = jsonString(p["name"]) else { return nil }
                return AgentPreset(name: name, command: (p["command"] as? [String]) ?? [])
            }
        }
        if let marks = root["program_icons"] as? [String: String] {
            programMarks = marks
        }
        if let t = root["theme"] as? [String: Any] {
            self.theme = Theme(json: t)
        }
        if let spec = root["theme_spec"] as? [String: Any] {
            themeLight = jsonString(spec["light"]) ?? themeLight
            themeDark = jsonString(spec["dark"]) ?? themeDark
        }
        if let list = root["themes"] as? [[String: Any]] {
            themes = list.compactMap { t in
                guard let name = jsonString(t["name"]) else { return nil }
                return ThemeChoice(name: name, dark: jsonBool(t["dark"]) ?? true, own: jsonBool(t["own"]) ?? true)
            }
        }
        guard let c = root["config"] as? [String: Any] else { return }

        commands = (c["commands"] as? [[String: Any]] ?? []).compactMap { cmd in
            guard let name = jsonString(cmd["name"]) else { return nil }
            return UserCommand(name: name, key: jsonString(cmd["key"]) ?? "")
        }
        keybindings = c["keybindings"] as? [String: String] ?? [:]

        if let font = c["font"] as? [String: Any] {
            fontFamily = jsonString(font["family"]) ?? fontFamily
            fontStyle = jsonString(font["style"]).flatMap { $0.isEmpty ? nil : $0 }
            // Clamped as the daemon validates them: sizes become pixel counts (`Int(...)`).
            fontSize = CGFloat(clamped(font["size"], 4, 200) ?? Double(fontSize))
            lineHeight = CGFloat(clamped(font["line_height"], 0.5, 4) ?? Double(lineHeight))
            letterSpacing = CGFloat(clamped(font["letter_spacing"], -20, 100) ?? Double(letterSpacing))
            if let fb = font["fallback"] as? [String] { fontFallback = fb }
            fontFamilyBold = jsonString(font["family_bold"]).flatMap { $0.isEmpty ? nil : $0 }
            fontFamilyItalic = jsonString(font["family_italic"]).flatMap { $0.isEmpty ? nil : $0 }
            fontFamilyBoldItalic = jsonString(font["family_bold_italic"]).flatMap { $0.isEmpty ? nil : $0 }
            fontThicken = jsonBool(font["thicken"]) ?? fontThicken
            thickenStrength = CGFloat(min(255, max(0, jsonInt(font["thicken_strength"]) ?? 255))) / 255
            nerdFontSymbols = jsonBool(font["nerd_font_symbols"]) ?? nerdFontSymbols
        }
        if let w = c["window"] as? [String: Any] {
            paddingX = CGFloat(clamped(w["padding_x"], 0, 200) ?? Double(paddingX))
            paddingY = CGFloat(clamped(w["padding_y"], 0, 200) ?? Double(paddingY))
            if let ext = jsonString(w["padding_extend"]).flatMap(PaddingExtendMode.init(rawValue:)) {
                paddingExtend = ext
            }
            programHeaderColor = jsonBool(w["program_header_color"]) ?? programHeaderColor
            opacity = CGFloat(min(1, max(0.05, jsonDouble(w["opacity"]) ?? Double(opacity))))
            if let o = jsonString(w["option_as_alt"]), let v = OptionAsAlt(rawValue: o) { optionAsAlt = v }
            columns = min(1000, max(10, jsonInt(w["columns"]) ?? columns))
            rows = min(1000, max(3, jsonInt(w["rows"]) ?? rows))
            confirmClose = jsonBool(w["confirm_close"]) ?? confirmClose
            unfocusedSplitDim = CGFloat(min(1, max(0, jsonDouble(w["unfocused_split_dim"])
                ?? Double(unfocusedSplitDim))))
            activePaneBorder = jsonBool(w["active_pane_border"]) ?? activePaneBorder
            autoBalance = jsonBool(w["auto_balance"]) ?? autoBalance
            if let ph = jsonString(w["pane_headers"]).flatMap(PaneHeadersMode.init(rawValue:)) {
                paneHeaders = ph
            } else if let legacy = jsonBool(w["pane_headers"]) {
                paneHeaders = legacy ? .always : .hidden
            }
            if let tv = jsonString(w["toolbar_visibility"]).flatMap(ToolbarVisibility.init(rawValue:)) {
                toolbarVisibility = tv
            }
            paneGap = CGFloat(clamped(w["pane_gap"], 0, 64) ?? Double(paneGap))
            focusFollowsMouse = jsonBool(w["focus_follows_mouse"]) ?? focusFollowsMouse
            pinchToZoom = jsonBool(w["pinch_to_zoom"]) ?? pinchToZoom
            if let a = jsonString(w["animation_speed"]).flatMap(AnimationSpeed.init(rawValue:)) { animationSpeed = a }
            if let style = jsonString(w["tab_style"]) { sidebarTabs = style == "sidebar" }
            blur = min(100, max(0, jsonInt(w["blur"]) ?? blur))
            if let m = jsonString(w["material"]).flatMap(WindowMaterial.init(rawValue:)) { material = m }
            quitAfterLastWindow = jsonBool(w["quit_after_last_window"]) ?? quitAfterLastWindow
            if let v = jsonString(w["app_icon_visibility"]).flatMap(AppIconVisibility.init(rawValue:)) {
                appIconVisibility = v
            }
            sidebarWidth = CGFloat(min(480, max(180, jsonDouble(w["sidebar_width"]) ?? Double(sidebarWidth))))
            sidebarGroupByRepo = jsonBool(w["sidebar_group_by_repo"]) ?? sidebarGroupByRepo
            sidebarAllWorkspaces = jsonBool(w["sidebar_all_workspaces"]) ?? sidebarAllWorkspaces
            sidebarByHost = jsonBool(w["sidebar_by_host"]) ?? sidebarByHost
            if let host = jsonString(w["sidebar_host"]) { sidebarHost = host.isEmpty ? nil : host }
            sidebarActiveOnly = jsonBool(w["sidebar_active_only"]) ?? sidebarActiveOnly
            sidebarCompact = jsonBool(w["sidebar_compact"]) ?? sidebarCompact
            mouseNavigationButtons = jsonBool(w["mouse_navigation_buttons"]) ?? mouseNavigationButtons
            for p in UsageProvider.allCases {
                if let on = jsonBool(w["sidebar_usage_\(p.rawValue)"]) {
                    if on { sidebarUsage.insert(p) } else { sidebarUsage.remove(p) }
                }
            }
        }
        if let colors = c["colors"] as? [String: Any] {
            improveContrast = jsonBool(colors["improve_contrast"]) ?? improveContrast
            themePalette = jsonBool(colors["theme_palette"]) ?? themePalette
            blendBackgrounds = jsonBool(colors["blend_backgrounds"]) ?? blendBackgrounds
            displayP3 = jsonBool(colors["display_p3"]) ?? displayP3
            linearBlending = jsonBool(colors["linear_blending"]) ?? linearBlending
            themeIcons = jsonBool(colors["theme_icons"]) ?? themeIcons
        }
        themeColorsAreDisplayP3 = displayP3
        if let cur = c["cursor"] as? [String: Any] {
            cursorBlink = jsonBool(cur["blink"]) ?? cursorBlink
            cursorThickness = CGFloat(clamped(cur["thickness"], 0, 20) ?? Double(cursorThickness))
            if let s = jsonString(cur["shader"]).flatMap(CursorShaderPreset.init(rawValue:)) {
                cursorShader = s
            }
            if let p = jsonString(cur["shader_custom_path"]) {
                cursorShaderCustomPath = p
            }
            cursorShaderMinDistance = min(CursorEffectTimeline.maxMinHorizontalDistance,
                                          max(0, jsonInt(cur["shader_min_distance"]) ?? cursorShaderMinDistance))
        }
        if let term = c["terminal"] as? [String: Any] {
            smoothScroll = jsonBool(term["smooth_scroll"]) ?? smoothScroll
            smoothResize = jsonBool(term["smooth_resize"]) ?? smoothResize
            tabCompletion = jsonBool(term["tab_completion"]) ?? tabCompletion
            scrollMultiplier = CGFloat(clamped(term["scroll_multiplier"], 0.1, 100) ?? Double(scrollMultiplier))
            selectionCornerRadius = Float(clamped(term["selection_corner_radius"], 0, 32)
                ?? Double(selectionCornerRadius))
            copyPulse = jsonBool(term["copy_pulse"]) ?? copyPulse
            if let anchor = jsonString(term["terminal_anchor"]).flatMap(TerminalAnchorMode.init(rawValue:)) {
                terminalAnchor = anchor
            }
            if let gutter = jsonString(term["command_blocks_gutter"]).flatMap(CommandBlockGutterMode.init(rawValue:)) {
                commandBlocksGutter = gutter
            }
            if let sticky = jsonString(term["command_blocks_sticky_header"]).flatMap(CommandBlockStickyHeaderMode.init(rawValue:)) {
                commandBlocksStickyHeader = sticky
            }
            commandBlocksBadges = jsonBool(term["command_blocks_badges"]) ?? commandBlocksBadges
            if let policy = jsonString(term["custom_url_schemes"]).flatMap(CustomURLSchemesPolicy.init(rawValue:)) {
                customURLSchemes = policy
            }
            if let trusted = term["trusted_url_schemes"] as? [String] {
                var seen = Set<String>()
                trustedURLSchemes = trusted.compactMap { raw in
                    let normalized = raw.lowercased()
                    guard seen.insert(normalized).inserted else { return nil }
                    return normalized
                }
            }
        }
        if let session = c["session"] as? [String: Any] {
            quitTerminates = (jsonString(session["quit"]) ?? "detach") == "terminate"
        }
        if let sec = c["security"] as? [String: Any] {
            autoSecureInput = jsonBool(sec["auto_secure_input"]) ?? autoSecureInput
            secureInputIndicator = jsonBool(sec["secure_input_indicator"]) ?? secureInputIndicator
            confirmMultilinePaste = jsonBool(sec["confirm_multiline_paste"]) ?? confirmMultilinePaste
        }
        if let n = c["notifications"] as? [String: Any] {
            notificationsEnabled = jsonBool(n["enabled"]) ?? notificationsEnabled
            programNotifications = jsonBool(n["program_notifications"]) ?? programNotifications
            bellBadge = jsonBool(n["bell_badge"]) ?? bellBadge
            for state in NoticeState.allCases {
                guard let row = n[state.rawValue] as? [String: Any] else { continue }
                var notice = notices[state] ?? StateNotice()
                notice.tabIndicator = jsonBool(row["tab_indicator"]) ?? notice.tabIndicator
                notice.notify = jsonBool(row["notify"]) ?? notice.notify
                notice.badge = jsonBool(row["badge"]) ?? notice.badge
                notice.sound = jsonString(row["sound"]) ?? notice.sound
                notices[state] = notice
            }
        }
        if let ai = c["ai"] as? [String: Any] {
            aiExplain = (jsonBool(ai["enabled"]) ?? false) && (jsonBool(ai["explain"]) ?? true)
        }
        if let agents = c["agents"] as? [String: Any] {
            if let view = jsonString(agents["default_view"]).flatMap(AgentDefaultView.init(rawValue:)) {
                agentDefaultView = view
            }
            bringToMiddle = jsonBool(agents["bring_to_middle"]) ?? bringToMiddle
            if let pause = jsonUInt64(agents["bring_to_middle_pause_ms"]) {
                bringToMiddlePauseMs = min(
                    max(pause, Self.minBringToMiddlePauseMs),
                    Self.maxBringToMiddlePauseMs
                )
            }
            parkedUrgencySort = jsonBool(agents["parked_urgency_sort"]) ?? parkedUrgencySort
        }
        if let programs = c["programs"] as? [String: Any] {
            nvimSplitDelegation = jsonBool(programs["nvim_split_delegation"]) ?? nvimSplitDelegation
        }
        if let p = c["push"] as? [String: Any] {
            push = Push(enabled: jsonBool(p["enabled"]) ?? true,
                        relay: jsonString(p["relay"]).flatMap { $0.isEmpty ? nil : $0 },
                        code: jsonString(p["code"]).flatMap { $0.isEmpty ? nil : $0 })
        }
        if let u = c["updates"] as? [String: Any] {
            updateChannel = jsonString(u["channel"]) ?? updateChannel
            checkForUpdates = jsonBool(u["check_automatically"]) ?? checkForUpdates
            downloadUpdates = jsonBool(u["download_automatically"]) ?? downloadUpdates
            quietUpdateRelaunch = jsonBool(u["quiet_update_relaunch"]) ?? quietUpdateRelaunch
        }
        if let q = c["quick_terminal"] as? [String: Any] {
            quickHotkey = jsonString(q["hotkey"]) ?? quickHotkey
            if let p = jsonString(q["position"]).flatMap(QuickTerminalPosition.init(rawValue:)) { quickPosition = p }
            quickSize = CGFloat(min(1, max(0.1, jsonDouble(q["size"]) ?? Double(quickSize))))
            quickAutohide = jsonBool(q["autohide"]) ?? quickAutohide
            quickOnMainScreen = jsonString(q["screen"]) == "main"
            quickAnimationDuration = clamped(q["animation_duration"], 0, 5) ?? quickAnimationDuration
            quickOpacity = jsonDouble(q["opacity"]).map { CGFloat(min(1, max(0.05, $0))) }
        }
        if let remotes = c["remote"] as? [[String: Any]] {
            remoteNames = remotes.compactMap { jsonString($0["name"]) }
            enabledRemoteNames = remotes.compactMap { r in
                guard let name = jsonString(r["name"]) else { return nil }
                let enabled = jsonBool(r["enabled"]) ?? true
                return enabled ? name : nil
            }
            remoteIcons = Dictionary(uniqueKeysWithValues: remotes.compactMap { r in
                guard let name = jsonString(r["name"]),
                      let icon = jsonString(r["icon"])?.trimmingCharacters(in: .whitespacesAndNewlines),
                      !icon.isEmpty else { return nil }
                return (name, icon)
            })
            let knownNames = Set(remoteNames)
            var aliasMap: [String: HostId] = [:]
            var ambiguousAliases = Set<String>()
            for r in remotes {
                guard let name = jsonString(r["name"]),
                      let aliases = r["aliases"] as? [Any] else { continue }
                for raw in aliases {
                    guard let alias = raw as? String,
                          alias != localHost,
                          !knownNames.contains(alias),
                          ExternalRoute.isValidSessionHost(alias) else { continue }
                    if aliasMap[alias] != nil || ambiguousAliases.contains(alias) {
                        aliasMap.removeValue(forKey: alias)
                        ambiguousAliases.insert(alias)
                    } else {
                        aliasMap[alias] = name
                    }
                }
            }
            remoteSessionLinkAliases = aliasMap
        }
    }

    /// The SF Symbol shown for `host` in the sidebar, popover, tab strip and pickers.
    func hostSymbol(for host: HostId) -> String {
        if host == localHost { return "laptopcomputer" }
        return RemoteIcon.symbol(for: remoteIcons[host])
    }

    /// The sidebar's background (and the gutters between split cards): a step off the terminal
    /// background, darker like Catppuccin's mantle.
    @MainActor
    var sidebarColor: NSColor {
        chrome.surface.withAlphaComponent(opacity)
    }

    /// Color used for the thin split dividers.
    @MainActor
    var dividerColor: NSColor {
        chrome.divider
    }
}
