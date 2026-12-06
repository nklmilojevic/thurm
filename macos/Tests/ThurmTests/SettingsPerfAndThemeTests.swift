import AppKit
import XCTest
@testable import Thurm

@MainActor
final class SettingsPerfAndThemeTests: XCTestCase {

    // MARK: - 1. SettingsTheme Derivation & WCAG Contrast

    func testSettingsThemeWCAGContrastAcrossDarkLightExtremeAndFallbackThemes() {
        let tokyoNight = Theme(
            name: "Tokyo Night",
            foreground: 0xC0CAF5,
            background: 0x1A1B26,
            cursor: 0xC0CAF5,
            cursorText: 0x1A1B26,
            selectionForeground: 0xC0CAF5,
            selectionBackground: 0x33467C,
            palette: [
                0x15161E, 0xF7768E, 0x9ECE6A, 0xE0AF68,
                0x7AA2F7, 0xBB9AF7, 0x7DCFFF, 0xA9B1D6,
            ]
        )
        let gruvboxDark = Theme(
            name: "Gruvbox Dark",
            foreground: 0xEBDBB2,
            background: 0x282828,
            cursor: 0xFE8019,
            cursorText: 0x282828,
            selectionForeground: 0xEBDBB2,
            selectionBackground: 0x504945,
            palette: [
                0x282828, 0xCC241D, 0x98971A, 0xD79921,
                0x458588, 0xB16286, 0x689D6A, 0xA89984,
            ]
        )
        let pureBlack = Theme(
            name: "Pure Black",
            foreground: 0xFFFFFF,
            background: 0x000000,
            cursor: 0xFFFFFF,
            cursorText: 0x000000,
            selectionForeground: 0x000000,
            selectionBackground: 0xFFFFFF,
            palette: [
                0x000000, 0xFF5555, 0x50FA7B, 0xF1FA8C,
                0x1F3A93, 0xFF79C6, 0x8BE9FD, 0xBFBFBF, // intentionally dark blue accent on black
            ]
        )
        let catppuccinLatte = Theme(
            name: "Catppuccin Latte",
            foreground: 0x4C4F69,
            background: 0xEFF1F5,
            cursor: 0xDC8A78,
            cursorText: 0xEFF1F5,
            selectionForeground: 0x4C4F69,
            selectionBackground: 0xACB0BE,
            palette: [
                0x5C5F77, 0xD20F39, 0x40A02B, 0xDF8E1D,
                0x1E66F5, 0x8839EF, 0x179299, 0xACB0BE,
            ]
        )
        let solarizedLight = Theme(
            name: "Solarized Light",
            foreground: 0x657B83,
            background: 0xFDF6E3,
            cursor: 0x586E75,
            cursorText: 0xFDF6E3,
            selectionForeground: 0x586E75,
            selectionBackground: 0xEEE8D5,
            palette: [
                0x073642, 0xDC322F, 0x859900, 0xB58900,
                0x268BD2, 0xD33682, 0x2AA198, 0xEEE8D5,
            ]
        )
        let pureWhite = Theme(
            name: "Pure White",
            foreground: 0x000000,
            background: 0xFFFFFF,
            cursor: 0xFFFF00, // intentionally low-contrast yellow cursor
            cursorText: 0x000000,
            selectionForeground: 0xFFFFFF,
            selectionBackground: 0x000000,
            palette: [
                0x000000, 0xCC0000, 0x00AA00, 0xCCCC00,
                0x88CCFF, 0xAA00AA, 0x00AAAA, 0xCCCCCC, // intentionally pale blue accent on white
            ]
        )

        let cases: [(Theme, expectedDark: Bool)] = [
            (tokyoNight, true),
            (gruvboxDark, true),
            (pureBlack, true),
            (Theme.fallback, true),
            (catppuccinLatte, false),
            (solarizedLight, false),
            (pureWhite, false),
        ]

        for (theme, expectedDark) in cases {
            let resolved = SettingsTheme.from(theme: theme)
            XCTAssertEqual(resolved.isDark, expectedDark, theme.name)
            XCTAssertEqual(resolved.nsAppearance?.name, expectedDark ? .darkAqua : .aqua, theme.name)
            XCTAssertNotEqual(resolved.cardBackgroundRGBA, resolved.windowBackgroundRGBA, "\(theme.name) card != window")

            let primaryOnCard = SettingsTheme.contrastRatio(resolved.primaryTextRGBA, resolved.cardBackgroundRGBA)
            let primaryOnWin = SettingsTheme.contrastRatio(resolved.primaryTextRGBA, resolved.windowBackgroundRGBA)
            XCTAssertGreaterThanOrEqual(primaryOnCard, 4.5, "\(theme.name) primaryText vs card")
            XCTAssertGreaterThanOrEqual(primaryOnWin, 4.5, "\(theme.name) primaryText vs window")

            let accentOnCard = SettingsTheme.contrastRatio(resolved.accentRGBA, resolved.cardBackgroundRGBA)
            let accentOnWin = SettingsTheme.contrastRatio(resolved.accentRGBA, resolved.windowBackgroundRGBA)
            XCTAssertGreaterThanOrEqual(accentOnCard, 4.5, "\(theme.name) accent vs card")
            XCTAssertGreaterThanOrEqual(accentOnWin, 4.5, "\(theme.name) accent vs window")

            let textOnAccent = SettingsTheme.contrastRatio(resolved.accentTextRGBA, resolved.accentRGBA)
            XCTAssertGreaterThanOrEqual(textOnAccent, 4.5, "\(theme.name) accentText vs accent")
        }
    }

    // MARK: - 2. SettingsDocument & SettingsStore Cached Indices & Search Parity

    func testSettingsDocumentCachesIndicesAndMatchesSearchParity() throws {
        let json = """
        {
          "config_path": "/tmp/config.toml",
          "overlay_path": "/tmp/settings.toml",
          "config_read_only": false,
          "overlay_exists": true,
          "sections": [
            {"id": "appearance", "label": "Appearance"},
            {"id": "font", "label": "Font"},
            {"id": "empty_section", "label": "Empty"},
            {"id": "notifications", "label": "Notifications"}
          ],
          "settings": [
            {"key": "colors.theme", "section": "appearance", "label": "Theme", "kind": "theme",
             "value": "thurm", "default": "thurm", "source": "default", "doc": "Terminal theme."},
            {"key": "cursor.blink", "section": "appearance", "label": "Blink", "kind": "bool",
             "value": true, "default": false, "source": "overlay", "doc": "Blink the cursor."},
            {"key": "font.size", "section": "font", "label": "Size", "kind": "float",
             "value": 15.0, "default": 16.0, "source": "file", "doc": "Font size in points."},
            {"key": "notifications.waiting.notify", "section": "notifications", "label": "Waiting: Notify",
             "kind": "bool", "value": true, "default": true, "source": "default", "doc": "Show notification.",
             "row": "waiting", "column": "notify"}
          ],
          "warnings": [],
          "error": null
        }
        """
        let doc = try XCTUnwrap(SettingsDocument(json: json))

        // Cached populatedSections omits empty_section
        XCTAssertEqual(doc.populatedSections.map(\.id), ["appearance", "font", "notifications"])
        XCTAssertEqual(doc.label(ofSection: "appearance"), "Appearance")
        XCTAssertEqual(doc.label(ofSection: "missing"), "missing")

        // O(1) lookup
        XCTAssertEqual(doc.setting(forKey: "cursor.blink")?.label, "Blink")
        XCTAssertNil(doc.setting(forKey: "no.such.key"))

        // Pre-split groupsBySection
        let appearanceGroups = doc.groups(forSection: "appearance")
        XCTAssertEqual(appearanceGroups.map(\.heading), ["Theme", "Cursor"])
        XCTAssertEqual(doc.groups(forSection: "notifications").map(\.isMatrix), [true])

        // Overridden sections & counts
        XCTAssertEqual(doc.overriddenSections, ["appearance"])
        XCTAssertEqual(doc.overriddenCountBySection["appearance"], 1)
        XCTAssertNil(doc.overriddenCountBySection["font"])

        // Indexed search parity against SettingsSearch.matches
        for query in ["", "  ", "FONT", "blink cursor", "points", "notifications waiting", "nonexistent"] {
            let expected = SettingsSearch.matches(doc.settings, query: query, sectionLabel: doc.label(ofSection:))
                .map(\.key)
            let actual = doc.groups(matching: query).flatMap(\.items).map(\.key)
            XCTAssertEqual(actual, expected, "Mismatch for query '\(query)'")
        }

        let store = SettingsStore()
        store.loadForTesting(doc)
        XCTAssertEqual(store.setting("font.size")?.source, .file)
        XCTAssertNil(store.setting("unknown"))
    }

    // MARK: - 3. Selective ConfigReloadImpact

    func testConfigReloadImpactSelectiveInvalidation() {
        let baseline = AppConfig()
        let unchanged = AppConfig()
        XCTAssertEqual(
            ConfigReloadImpact.diff(old: baseline, new: unchanged),
            ConfigReloadImpact(
                invalidateFontShaper: false,
                updatePaneMetrics: false,
                invalidatePaneIcons: false,
                themeChanged: false
            )
        )

        // Unrelated setting toggle (cursorBlink / notificationsEnabled / customURLSchemes)
        let nonMetric = AppConfig()
        nonMetric.cursorBlink = !baseline.cursorBlink
        nonMetric.notificationsEnabled = !baseline.notificationsEnabled
        nonMetric.customURLSchemes = .never
        XCTAssertEqual(
            ConfigReloadImpact.diff(old: baseline, new: nonMetric),
            ConfigReloadImpact(
                invalidateFontShaper: false,
                updatePaneMetrics: false,
                invalidatePaneIcons: false,
                themeChanged: false
            )
        )

        // Font settings trigger both FontShaper invalidation & pane metrics update
        for mutate: (AppConfig) -> Void in [
            { $0.fontSize = 18 },
            { $0.fontFamily = "Menlo" },
            { $0.fontStyle = "Bold" },
            { $0.lineHeight = 1.25 },
            { $0.letterSpacing = 1.0 },
            { $0.fontThicken = false },
            { $0.thickenStrength = 0.5 },
            { $0.nerdFontSymbols = false },
            { $0.fontFeatures = ["calt"] },
            { $0.fontFallback = ["Monaco"] },
            { $0.fontFamilyBold = "Menlo-Bold" },
        ] {
            let next = AppConfig()
            mutate(next)
            let impact = ConfigReloadImpact.diff(old: baseline, new: next)
            XCTAssertTrue(impact.invalidateFontShaper)
            XCTAssertTrue(impact.updatePaneMetrics)
            XCTAssertFalse(impact.invalidatePaneIcons)
        }

        // Padding / anchor changes update pane metrics without invalidating FontShaper
        for mutate: (AppConfig) -> Void in [
            { $0.paddingX = 16 },
            { $0.paddingY = 12 },
            { $0.terminalAnchor = .bottom },
        ] {
            let next = AppConfig()
            mutate(next)
            let impact = ConfigReloadImpact.diff(old: baseline, new: next)
            XCTAssertFalse(impact.invalidateFontShaper)
            XCTAssertTrue(impact.updatePaneMetrics)
            XCTAssertFalse(impact.invalidatePaneIcons)
        }

        // Theme change invalidates PaneIcons and marks themeChanged without touching FontShaper or metrics
        let themed = AppConfig()
        themed.theme = Theme(
            name: "alt",
            foreground: 0xEEEEEE,
            background: 0x112233,
            cursor: 0xFFAA00,
            cursorText: 0x112233,
            selectionForeground: 0x112233,
            selectionBackground: 0xFFAA00,
            palette: []
        )
        XCTAssertEqual(
            ConfigReloadImpact.diff(old: baseline, new: themed),
            ConfigReloadImpact(
                invalidateFontShaper: false,
                updatePaneMetrics: false,
                invalidatePaneIcons: true,
                themeChanged: true
            )
        )
    }

    // MARK: - 4. ColorControl Debounce Coalescing

    func testColorCommitDebouncerCoalescesAndFlushesWithoutSleeps() {
        var scheduled: [(delay: TimeInterval, cancelled: Bool, action: @MainActor () -> Void)] = []
        var commits: [(key: String, hex: String?)] = []

        let debouncer = ColorCommitDebouncer(
            delay: 0.15,
            schedule: { delay, action in
                let idx = scheduled.count
                scheduled.append((delay: delay, cancelled: false, action: action))
                return {
                    scheduled[idx].cancelled = true
                }
            },
            onCommit: { key, value in
                commits.append((key: key, hex: value as? String))
            }
        )

        // Rapid continuous drag ticks coalesce: earlier timers are cancelled
        debouncer.scheduleCommit(key: "colors.background", hex: "#111111", savedHex: "#0e1116")
        debouncer.scheduleCommit(key: "colors.background", hex: "#222222", savedHex: "#0e1116")
        debouncer.scheduleCommit(key: "colors.background", hex: "#333333", savedHex: "#0e1116")

        XCTAssertEqual(scheduled.count, 3)
        XCTAssertEqual(scheduled[0].delay, 0.15, accuracy: 1e-6)
        XCTAssertTrue(scheduled[0].cancelled)
        XCTAssertTrue(scheduled[1].cancelled)
        XCTAssertFalse(scheduled[2].cancelled)
        XCTAssertTrue(debouncer.hasPendingCommit)
        XCTAssertTrue(commits.isEmpty)

        // Firing cancelled timers is a no-op; firing the final timer commits once
        scheduled[0].action()
        scheduled[1].action()
        XCTAssertTrue(commits.isEmpty)

        scheduled[2].action()
        XCTAssertEqual(commits.count, 1)
        XCTAssertEqual(commits[0].key, "colors.background")
        XCTAssertEqual(commits[0].hex, "#333333")
        XCTAssertFalse(debouncer.hasPendingCommit)

        // Dragging back to the already-saved hex cancels pending work and commits nothing
        debouncer.scheduleCommit(key: "colors.cursor", hex: "#444444", savedHex: "#000000")
        XCTAssertTrue(debouncer.hasPendingCommit)
        debouncer.scheduleCommit(key: "colors.cursor", hex: "#000000", savedHex: "#000000")
        XCTAssertFalse(debouncer.hasPendingCommit)
        XCTAssertTrue(scheduled[3].cancelled)

        // commitImmediately cancels pending debounced commit and applies at once
        debouncer.scheduleCommit(key: "colors.cursor", hex: "#555555", savedHex: "#000000")
        debouncer.commitImmediately(key: "colors.cursor", value: NSNull())
        XCTAssertFalse(debouncer.hasPendingCommit)
        XCTAssertTrue(scheduled[4].cancelled)
        XCTAssertEqual(commits.count, 2)
        XCTAssertNil(commits[1].hex)

        // flushIfPending commits immediately on disappear
        debouncer.scheduleCommit(key: "colors.foreground", hex: "#abcdef", savedHex: "#ffffff")
        debouncer.flushIfPending()
        XCTAssertFalse(debouncer.hasPendingCommit)
        XCTAssertEqual(commits.count, 3)
        XCTAssertEqual(commits[2].hex, "#abcdef")
    }

    // MARK: - 5. Live SettingsStore.applyTheme Window Sync

    func testSettingsStoreApplyThemeUpdatesThemeAndNSWindow() {
        let store = SettingsStore()
        let window = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 600, height: 400),
            styleMask: [.titled, .closable],
            backing: .buffered,
            defer: false
        )
        store.window = window

        let lightTheme = Theme(
            name: "Latte",
            foreground: 0x4C4F69,
            background: 0xEFF1F5,
            cursor: 0xDC8A78,
            cursorText: 0xEFF1F5,
            selectionForeground: 0x4C4F69,
            selectionBackground: 0xACB0BE,
            palette: [0x5C5F77, 0xD20F39, 0x40A02B, 0xDF8E1D, 0x1E66F5]
        )
        store.applyTheme(lightTheme, displayP3: false)
        XCTAssertFalse(store.theme.isDark)
        XCTAssertEqual(window.appearance?.name, .aqua)
        XCTAssertTrue(window.titlebarAppearsTransparent)
        XCTAssertEqual(window.backgroundColor, store.theme.windowBackgroundNS)

        let darkTheme = Theme(
            name: "Mocha",
            foreground: 0xCDD6F4,
            background: 0x1E1E2E,
            cursor: 0xF5E0DC,
            cursorText: 0x1E1E2E,
            selectionForeground: 0xCDD6F4,
            selectionBackground: 0x585B70,
            palette: [0x45475A, 0xF38BA8, 0xA6E3A1, 0xF9E2AF, 0x89B4FA]
        )
        store.applyTheme(darkTheme, displayP3: true)
        XCTAssertTrue(store.theme.isDark)
        XCTAssertTrue(store.theme.displayP3)
        XCTAssertEqual(window.appearance?.name, .darkAqua)
        XCTAssertEqual(window.backgroundColor, store.theme.windowBackgroundNS)
    }

    // MARK: - 6. FontCatalog & ThemeCatalog Search Filters

    func testFontAndThemeCatalogSearchFilters() {
        let families = ["JetBrains Mono", "Menlo", "SF Mono", "Helvetica Neue"]
        XCTAssertEqual(FontCatalog.filterFamilies(families, query: ""), families)
        XCTAssertEqual(FontCatalog.filterFamilies(families, query: "  mono "), ["JetBrains Mono", "SF Mono"])
        XCTAssertEqual(FontCatalog.filterFamilies(families, query: "men"), ["Menlo"])

        let faces = [
            FontCatalog.FaceEntry(name: "JetBrainsMono-Regular", style: "Regular", title: "JetBrains Mono Regular", isItalic: false),
            FontCatalog.FaceEntry(name: "JetBrainsMono-BoldItalic", style: "Bold Italic", title: "JetBrains Mono Bold Italic", isItalic: true),
        ]
        XCTAssertEqual(FontCatalog.filterFaces(faces, query: "italic").map(\.name), ["JetBrainsMono-BoldItalic"])
        XCTAssertEqual(FontCatalog.filterFaces(faces, query: "REGULAR").map(\.name), ["JetBrainsMono-Regular"])

        let themes = [
            ThemeChoice(name: "thurm", dark: true, own: true),
            ThemeChoice(name: "Catppuccin Mocha", dark: true, own: false),
            ThemeChoice(name: "Catppuccin Latte", dark: false, own: false),
        ]
        XCTAssertEqual(ThemeCatalog.filterChoices(themes, current: "thurm", query: "").map(\.name),
                       ["thurm", "Catppuccin Mocha", "Catppuccin Latte"])
        XCTAssertEqual(ThemeCatalog.filterChoices(themes, current: "thurm", query: "latte").map(\.name),
                       ["Catppuccin Latte"])
        // Custom file path not in list is included when matching
        XCTAssertEqual(
            ThemeCatalog.filterChoices(themes, current: "/Users/me/custom-nord.toml", query: "nord").map(\.name),
            ["/Users/me/custom-nord.toml"]
        )
    }
}
