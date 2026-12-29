import AppKit
import Combine
import XCTest
@testable import Thurm

@MainActor
final class SettingsPerfAndThemeTests: XCTestCase {

    // MARK: - 1. SettingsTheme Derivation & WCAG Contrast

    private func assertSettingsThemePassesWCAG(_ theme: Theme, file: StaticString = #filePath, line: UInt = #line) {
        let resolved = SettingsTheme.from(theme: theme)
        XCTAssertEqual(resolved.isDark, theme.isDark, theme.name, file: file, line: line)
        XCTAssertEqual(resolved.nsAppearance?.name, theme.isDark ? .darkAqua : .aqua, theme.name, file: file, line: line)
        XCTAssertNotEqual(resolved.cardBackgroundRGBA, resolved.windowBackgroundRGBA, "\(theme.name) card != window", file: file, line: line)

        let surfaces: [(String, ChromeRGBA)] = [
            ("window", resolved.windowBackgroundRGBA),
            ("card", resolved.cardBackgroundRGBA),
            ("sidebar", resolved.sidebarBackgroundRGBA),
            ("selection", resolved.sidebarSelectionFillRGBA),
        ]

        for (label, bg) in surfaces {
            XCTAssertGreaterThanOrEqual(
                SettingsTheme.contrastRatio(resolved.primaryTextRGBA, bg), 4.5,
                "\(theme.name) primaryText vs \(label)", file: file, line: line
            )
            XCTAssertGreaterThanOrEqual(
                SettingsTheme.contrastRatio(resolved.secondaryTextRGBA, bg), 4.5,
                "\(theme.name) secondaryText vs \(label)", file: file, line: line
            )
            XCTAssertGreaterThanOrEqual(
                SettingsTheme.contrastRatio(resolved.tertiaryTextRGBA, bg), 3.0,
                "\(theme.name) tertiaryText vs \(label)", file: file, line: line
            )
            XCTAssertGreaterThanOrEqual(
                SettingsTheme.contrastRatio(resolved.accentRGBA, bg), 4.5,
                "\(theme.name) accent vs \(label)", file: file, line: line
            )
        }

        XCTAssertGreaterThanOrEqual(
            SettingsTheme.contrastRatio(resolved.accentTextRGBA, resolved.accentRGBA), 4.5,
            "\(theme.name) accentText vs accent", file: file, line: line
        )

        let cardAccentSoft = resolved.cardBackgroundRGBA.mixed(
            resolved.accentSoftRGBA.alpha,
            with: resolved.accentRGBA
        )
        let selectionAccentSoft = resolved.sidebarSelectionFillRGBA.mixed(
            resolved.accentSoftRGBA.alpha,
            with: resolved.accentRGBA
        )
        XCTAssertGreaterThanOrEqual(
            SettingsTheme.contrastRatio(resolved.accentOnSoftRGBA, cardAccentSoft), 4.5,
            "\(theme.name) accentOnSoft vs card+accentSoft", file: file, line: line
        )
        XCTAssertGreaterThanOrEqual(
            SettingsTheme.contrastRatio(resolved.accentOnSoftRGBA, selectionAccentSoft), 4.5,
            "\(theme.name) accentOnSoft vs selection+accentSoft", file: file, line: line
        )

        let cardDangerSoft = resolved.cardBackgroundRGBA.mixed(
            resolved.dangerSoftRGBA.alpha,
            with: resolved.dangerRGBA
        )
        XCTAssertGreaterThanOrEqual(
            SettingsTheme.contrastRatio(resolved.dangerOnSoftRGBA, cardDangerSoft), 4.5,
            "\(theme.name) dangerOnSoft vs card+dangerSoft", file: file, line: line
        )
        let cardWarningSoft = resolved.cardBackgroundRGBA.mixed(
            resolved.warningSoftRGBA.alpha,
            with: resolved.warningRGBA
        )
        XCTAssertGreaterThanOrEqual(
            SettingsTheme.contrastRatio(resolved.warningOnSoftRGBA, cardWarningSoft), 4.5,
            "\(theme.name) warningOnSoft vs card+warningSoft", file: file, line: line
        )
        let cardInfoSoft = resolved.cardBackgroundRGBA.mixed(
            resolved.infoSoftRGBA.alpha,
            with: resolved.infoRGBA
        )
        XCTAssertGreaterThanOrEqual(
            SettingsTheme.contrastRatio(resolved.infoOnSoftRGBA, cardInfoSoft), 4.5,
            "\(theme.name) infoOnSoft vs card+infoSoft", file: file, line: line
        )

        XCTAssertGreaterThanOrEqual(
            SettingsTheme.contrastRatio(resolved.segmentedSelectedTextRGBA, resolved.segmentedSelectedFillRGBA), 4.5,
            "\(theme.name) segmentedSelectedText vs segmentedSelectedFill", file: file, line: line
        )
        XCTAssertGreaterThanOrEqual(
            SettingsTheme.contrastRatio(resolved.segmentedInactiveTextRGBA, resolved.segmentedTrackFillRGBA), 4.5,
            "\(theme.name) segmentedInactiveText vs segmentedTrackFill", file: file, line: line
        )
        XCTAssertGreaterThan(
            SettingsTheme.relativeLuminance(resolved.segmentedSelectedFillRGBA),
            SettingsTheme.relativeLuminance(resolved.segmentedTrackFillRGBA),
            "\(theme.name) segmentedSelectedFill must be lighter than segmentedTrackFill", file: file, line: line
        )
        XCTAssertGreaterThanOrEqual(
            SettingsTheme.contrastRatio(resolved.segmentedSelectedFillRGBA, resolved.segmentedTrackFillRGBA), 1.15,
            "\(theme.name) segmentedSelectedFill vs segmentedTrackFill separation", file: file, line: line
        )
    }

    func testSettingsThemeWCAGContrastAcrossDarkLightExtremeAndFallbackThemes() {
        let syntheticThemes = [
            Theme(
                name: "Tokyo Night",
                foreground: 0xC0CAF5, background: 0x1A1B26, cursor: 0xC0CAF5, cursorText: 0x1A1B26,
                selectionForeground: 0xC0CAF5, selectionBackground: 0x33467C,
                palette: [0x15161E, 0xF7768E, 0x9ECE6A, 0xE0AF68, 0x7AA2F7, 0xBB9AF7, 0x7DCFFF, 0xA9B1D6]
            ),
            Theme(
                name: "Atom One Dark",
                foreground: 0xABB2BF, background: 0x21252B, cursor: 0x528BFF, cursorText: 0x21252B,
                selectionForeground: 0xABB2BF, selectionBackground: 0x3E4451,
                palette: [0x21252B, 0xE06C75, 0x98C379, 0xE5C07B, 0x61AFEF, 0xC678DD, 0x56B6C2, 0xABB2BF]
            ),
            Theme(
                name: "Blue Dolphin",
                foreground: 0xC5F4FF, background: 0x006984, cursor: 0xFFCC00, cursorText: 0x006984,
                selectionForeground: 0x006984, selectionBackground: 0xC5F4FF,
                palette: [0x292D3E, 0xFF8288, 0xB4FA72, 0xF4F99D, 0x82AAFF, 0xE891FF, 0x89DDFF, 0xFFFFFF]
            ),
            Theme(
                name: "C64",
                foreground: 0x7869C4, background: 0x40318D, cursor: 0x7869C4, cursorText: 0x40318D,
                selectionForeground: 0x40318D, selectionBackground: 0x7869C4,
                palette: [0x000000, 0x883932, 0x55A049, 0xBFCE72, 0x40318D, 0x8B3F96, 0x67B6BD, 0xFFFFFF]
            ),
            Theme(
                name: "Bluloco Dark",
                foreground: 0xABB2BF, background: 0x282C34, cursor: 0xFFCC00, cursorText: 0x282C34,
                selectionForeground: 0xABB2BF, selectionBackground: 0x3E4451,
                palette: [0x282C34, 0xFC2F52, 0x25A45C, 0xFF936A, 0x3476FF, 0x7A82DA, 0x4483AA, 0xABB2BF]
            ),
            Theme(
                name: "Hot Dog Stand",
                foreground: 0xFFFF00, background: 0xFF0000, cursor: 0xFFFFFF, cursorText: 0x000000,
                selectionForeground: 0xFF0000, selectionBackground: 0xFFFF00,
                palette: [0x000000, 0xFF0000, 0x00FF00, 0xFFFF00, 0x0000FF, 0xFF00FF, 0x00FFFF, 0xFFFFFF]
            ),
            Theme(
                name: "Fairyfloss",
                foreground: 0xF8F8F2, background: 0x5A5475, cursor: 0xFFB8D1, cursorText: 0x5A5475,
                selectionForeground: 0xF8F8F2, selectionBackground: 0x8077A8,
                palette: [0x42395D, 0xFF857F, 0xC2FFDF, 0xFFEA00, 0x55B5DB, 0xFFB8D1, 0xC5A3FF, 0xF8F8F2]
            ),
            Theme(
                name: "CGA",
                foreground: 0xAAAAAA, background: 0x000000, cursor: 0xB8B8B8, cursorText: 0x000000,
                selectionForeground: 0x000000, selectionBackground: 0xAAAAAA,
                palette: [0x000000, 0xAA0000, 0x00AA00, 0xAA5500, 0x0000AA, 0xAA00AA, 0x00AAAA, 0xAAAAAA]
            ),
            Theme(
                name: "Pure Black",
                foreground: 0xFFFFFF, background: 0x000000, cursor: 0xFFFFFF, cursorText: 0x000000,
                selectionForeground: 0x000000, selectionBackground: 0xFFFFFF,
                palette: [0x000000, 0xFF5555, 0x50FA7B, 0xF1FA8C, 0x1F3A93, 0xFF79C6, 0x8BE9FD, 0xBFBFBF]
            ),
            Theme(
                name: "Catppuccin Latte",
                foreground: 0x4C4F69, background: 0xEFF1F5, cursor: 0xDC8A78, cursorText: 0xEFF1F5,
                selectionForeground: 0x4C4F69, selectionBackground: 0xACB0BE,
                palette: [0x5C5F77, 0xD20F39, 0x40A02B, 0xDF8E1D, 0x1E66F5, 0x8839EF, 0x179299, 0xACB0BE]
            ),
            Theme(
                name: "Solarized Light",
                foreground: 0x657B83, background: 0xFDF6E3, cursor: 0x586E75, cursorText: 0xFDF6E3,
                selectionForeground: 0x586E75, selectionBackground: 0xEEE8D5,
                palette: [0x073642, 0xDC322F, 0x859900, 0xB58900, 0x268BD2, 0xD33682, 0x2AA198, 0xEEE8D5]
            ),
            Theme(
                name: "Pure White",
                foreground: 0x000000, background: 0xFFFFFF, cursor: 0xFFFF00, cursorText: 0x000000,
                selectionForeground: 0xFFFFFF, selectionBackground: 0x000000,
                palette: [0x000000, 0xCC0000, 0x00AA00, 0xCCCC00, 0x88CCFF, 0xAA00AA, 0x00AAAA, 0xCCCCCC]
            ),
            Theme.fallback,
        ]

        for theme in syntheticThemes {
            assertSettingsThemePassesWCAG(theme)
        }
    }

    func testSettingsThemePassesWCAGAcrossAllBundledThemes() throws {
        let cfg = AppConfig.load()
        XCTAssertGreaterThan(cfg.themes.count, 500)
        for choice in cfg.themes {
            let raw = try XCTUnwrap(Core.shared.themeJSON(choice.name), "Missing theme JSON for \(choice.name)")
            let dict = try XCTUnwrap(JSON.decode(raw) as? [String: Any])
            let theme = Theme(json: dict)
            assertSettingsThemePassesWCAG(theme)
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

    // MARK: - 7. Color Drag vs ResetSlot Debounce Race

    func testSettingsStoreResetCancelsPendingColorDragCommitAndPreventsStaleFlush() {
        let store = SettingsStore()
        var scheduled: [(cancelled: Bool, action: @MainActor () -> Void)] = []
        var commits: [(key: String, isNull: Bool, hex: String?)] = []

        store.colorDebounceScheduler = { _, action in
            let idx = scheduled.count
            scheduled.append((cancelled: false, action: action))
            return {
                scheduled[idx].cancelled = true
            }
        }
        store.onCommitForTesting = { key, value in
            commits.append((key: key, isNull: value is NSNull, hex: value as? String))
        }

        // User drags custom color picker -> schedules debounced commit
        store.scheduleColorCommit(key: "colors.background", hex: "#123456", savedHex: "#0e1116")
        XCTAssertTrue(store.hasPendingColorCommit(for: "colors.background"))
        XCTAssertEqual(scheduled.count, 1)
        XCTAssertFalse(scheduled[0].cancelled)

        // User clicks ResetSlot (NSNull) before 150ms timer fires
        store.commit("colors.background", NSNull())
        XCTAssertFalse(store.hasPendingColorCommit(for: "colors.background"))
        XCTAssertTrue(scheduled[0].cancelled)
        XCTAssertEqual(commits.count, 1)
        XCTAssertTrue(commits[0].isNull)

        // Stale timer callback & onDisappear flush must NOT overwrite the Reset
        scheduled[0].action()
        store.flushPendingColorCommit(for: "colors.background")
        XCTAssertEqual(commits.count, 1)
    }

    // MARK: - 8. ThemeCatalog Swatch Update & Invalidation

    func testThemeCatalogUpdateAndInvalidate() {
        let catalog = ThemeCatalog.shared
        let name = "test-custom-\(UUID().uuidString)"
        let initial = Theme(
            name: name,
            foreground: 0xEEEEEE,
            background: 0x111111,
            cursor: 0xFF0000,
            cursorText: 0x111111,
            selectionForeground: 0x111111,
            selectionBackground: 0xEEEEEE,
            palette: [0x111111, 0xAA0000, 0x00AA00, 0xAAAA00, 0x0000AA]
        )
        catalog.update(theme: initial)
        XCTAssertEqual(catalog.swatch(for: name)?.background, 0x111111)

        var updated = initial
        updated.background = 0x223344
        catalog.update(theme: updated)
        XCTAssertEqual(catalog.swatch(for: name)?.background, 0x223344)

        catalog.invalidate(name: name)
        XCTAssertNil(catalog.swatch(for: name))
    }

    // MARK: - 9. ThemeTweaker Display-P3 & sRGB Color Round-Trip

    func testThemeTweakerColorRoundTripMatchesColorSpaceWithoutDrift() {
        let samples: [UInt32] = [0x000000, 0xFFFFFF, 0xFF3366, 0x1A8FE3, 0x22CC88, 0x7AA2F7, 0xC0CAF5]
        for displayP3 in [false, true] {
            for rgb in samples {
                let swiftUIColor = ThemeTweakerView.colorFromHex(rgb, displayP3: displayP3)
                let roundTripped = ThemeTweakerView.rgbFromColor(swiftUIColor, displayP3: displayP3)
                XCTAssertEqual(
                    roundTripped,
                    rgb,
                    "color round-trip drifted for #\(String(format: "%06x", rgb)) (displayP3=\(displayP3))"
                )
            }
        }
    }

    // MARK: - 10. SettingsStore Back/Forward History Navigation

    func testSettingsStoreHistoryBackForwardDeduplicationAndSearchBehavior() {
        let store = SettingsStore()
        XCTAssertFalse(store.canGoBack)
        XCTAssertFalse(store.canGoForward)

        // First section assignment establishes baseline without pushing history.
        store.selectedSection = "appearance"
        XCTAssertFalse(store.canGoBack)
        XCTAssertFalse(store.canGoForward)

        // Navigating to new sections records backStack.
        store.selectedSection = "font"
        store.selectedSection = "window"
        XCTAssertEqual(store.backStack, ["appearance", "font"])
        XCTAssertEqual(store.forwardStack, [])
        XCTAssertTrue(store.canGoBack)
        XCTAssertFalse(store.canGoForward)

        // Deduplicate consecutive same-section clicks.
        store.selectedSection = "window"
        XCTAssertEqual(store.backStack, ["appearance", "font"])

        // Back moves to font and pushes window to forwardStack.
        store.goBack()
        XCTAssertEqual(store.selectedSection, "font")
        XCTAssertEqual(store.backStack, ["appearance"])
        XCTAssertEqual(store.forwardStack, ["window"])
        XCTAssertTrue(store.canGoForward)

        // Clicking already-selected section does not wipe forwardStack.
        store.selectedSection = "font"
        XCTAssertEqual(store.forwardStack, ["window"])

        // Back to appearance, then forward to font.
        store.goBack()
        XCTAssertEqual(store.selectedSection, "appearance")
        XCTAssertEqual(store.forwardStack, ["window", "font"])
        XCTAssertFalse(store.canGoBack)

        store.goForward()
        XCTAssertEqual(store.selectedSection, "font")
        XCTAssertEqual(store.backStack, ["appearance"])
        XCTAssertEqual(store.forwardStack, ["window"])

        // Navigating to a fresh section clears forwardStack.
        store.selectedSection = "terminal"
        XCTAssertEqual(store.backStack, ["appearance", "font"])
        XCTAssertEqual(store.forwardStack, [])

        // Search and clear restores previous section without mutating history.
        store.query = "blink"
        XCTAssertNil(store.selectedSection)
        store.query = ""
        XCTAssertEqual(store.selectedSection, "terminal")
        XCTAssertEqual(store.backStack, ["appearance", "font"])
        XCTAssertEqual(store.forwardStack, [])

        // Selecting a different section from search records the pre-search section.
        store.query = "tailscale"
        XCTAssertNil(store.selectedSection)
        store.selectedSection = "remotes"
        XCTAssertEqual(store.query, "")
        XCTAssertEqual(store.selectedSection, "remotes")
        XCTAssertEqual(store.backStack, ["appearance", "font", "terminal"])

        // Pressing Back while actively searching clears search and steps back.
        store.query = "ssh"
        XCTAssertNil(store.selectedSection)
        store.goBack()
        XCTAssertEqual(store.query, "")
        XCTAssertEqual(store.selectedSection, "terminal")
        XCTAssertEqual(store.forwardStack, ["remotes"])
        XCTAssertEqual(store.backStack, ["appearance", "font"])
    }

    // MARK: - 11. SettingsSidebarGroups Clustering & Unknown Section Preservation

    func testSettingsSidebarGroupsCoversEverySectionAndAppendsUnknownSections() {
        XCTAssertTrue(SettingsSidebarGroups.grouped([]).isEmpty)

        let allKnownIDs = [
            "appearance", "font", "window",
            "terminal", "keys", "quick_terminal", "notifications",
            "session", "agents", "programs", "ai", "plugins",
            "remotes", "security", "updates",
        ]
        // Shuffle input to verify grouping places every section in its cluster cleanly.
        let shuffled = allKnownIDs.reversed().map { SettingSection(id: $0, label: $0.capitalized) }
        let grouped = SettingsSidebarGroups.grouped(shuffled)

        XCTAssertEqual(grouped.count, 4)
        XCTAssertEqual(grouped[0].map(\.id), ["appearance", "font", "window"])
        XCTAssertEqual(grouped[1].map(\.id), ["terminal", "keys", "quick_terminal", "notifications"])
        XCTAssertEqual(grouped[2].map(\.id), ["session", "agents", "programs", "ai", "plugins"])
        XCTAssertEqual(grouped[3].map(\.id), ["remotes", "security", "updates"])

        let flattenedIDs = grouped.flatMap { $0 }.map(\.id)
        XCTAssertEqual(flattenedIDs.count, allKnownIDs.count)
        XCTAssertEqual(Set(flattenedIDs), Set(allKnownIDs))

        // Unknown / future sections fall cleanly into the last group even when Group 4 is otherwise empty.
        let partialWithUnknown = [
            SettingSection(id: "appearance", label: "Appearance"),
            SettingSection(id: "experimental", label: "Experimental"),
            SettingSection(id: "future_tools", label: "Future Tools"),
        ]
        let partialGrouped = SettingsSidebarGroups.grouped(partialWithUnknown)
        XCTAssertEqual(partialGrouped.map { $0.map(\.id) }, [
            ["appearance"],
            ["experimental", "future_tools"],
        ])
    }

    // MARK: - 12. Segmented Catalog Exclusions & Compact Controls

    func testSettingSegmentedCatalogExcludesFiveOptionEnumsAndIncludesCompactEnums() throws {
        let optionAsAlt = try XCTUnwrap(SettingItem(json: [
            "key": "window.option_as_alt",
            "section": "window",
            "label": "Option as Alt",
            "kind": "enum",
            "value": "automatic",
            "default": "none",
            "source": "default",
            "doc": "Option key behavior.",
            "options": ["none", "left", "right", "both", "automatic"],
        ]))
        XCTAssertNil(SettingSegmentedCatalog.choices(for: optionAsAlt))

        for (key, options) in [
            ("cursor.style", ["block", "beam", "underline"]),
            ("window.animation_speed", ["normal", "slow", "slower"]),
            ("window.padding_extend", ["off", "automatic", "always"]),
            ("session.quit", ["detach", "terminate"]),
            ("updates.channel", ["auto", "release", "tip"]),
            ("terminal.custom_url_schemes", ["ask", "always", "never"]),
            ("terminal.command_blocks_gutter", ["quiet", "always", "off"]),
            ("terminal.command_blocks_sticky_header", ["scrollback", "always", "off"]),
        ] {
            let item = try XCTUnwrap(SettingItem(json: [
                "key": key,
                "section": "appearance",
                "label": key,
                "kind": "enum",
                "value": options[0],
                "default": options[0],
                "source": "default",
                "doc": "",
                "options": options,
            ]))
            let choices = try XCTUnwrap(SettingSegmentedCatalog.choices(for: item), "Expected segmented choices for \(key)")
            XCTAssertEqual(choices.map(\.value), options)
            XCTAssertTrue(choices.allSatisfy { $0.symbol == nil })
        }
    }

    // MARK: - 13. Cold-Start Initial Section, Stale History Pruning, Revealed Keys & Daemon Status

    func testColdStartHighlightStalePruningRevealedKeysAndDaemonConnectionNotification() throws {
        let fullJSON = """
        {
          "config_path": "/tmp/config.toml",
          "overlay_path": "/tmp/settings.toml",
          "config_read_only": false,
          "overlay_exists": false,
          "sections": [
            {"id": "appearance", "label": "Appearance"},
            {"id": "font", "label": "Font"},
            {"id": "remotes", "label": "Remotes"}
          ],
          "settings": [
            {"key": "colors.theme", "section": "appearance", "label": "Theme", "kind": "theme",
             "value": "thurm", "default": "thurm", "source": "default", "doc": ""},
            {"key": "font.size", "section": "font", "label": "Size", "kind": "float",
             "value": 16, "default": 16, "source": "default", "doc": ""},
            {"key": "remote", "section": "remotes", "label": "Remote hosts", "kind": "table",
             "value": [], "default": [], "source": "default", "doc": ""},
            {"key": "push.relay", "section": "remotes", "label": "Push relay", "kind": "text",
             "value": "", "default": "", "source": "default", "doc": ""},
            {"key": "ios.manifest_url", "section": "remotes", "label": "Install manifest address", "kind": "text",
             "value": "", "default": "", "source": "default", "doc": ""},
            {"key": "wireguard.enabled", "section": "remotes", "label": "WireGuard", "kind": "bool",
             "value": false, "default": false, "source": "default", "doc": ""},
            {"key": "ssh_agent", "section": "remotes", "label": "SSH agent", "kind": "enum",
             "value": "system", "default": "system", "source": "default", "doc": "", "options": ["system", "custom"]},
            {"key": "ssh_agent_socket", "section": "remotes", "label": "Custom socket path", "kind": "text",
             "value": "", "default": "", "source": "default", "doc": ""},
            {"key": "tailscale.enabled", "section": "remotes", "label": "Serve over Tailscale", "kind": "bool",
             "value": false, "default": false, "source": "default", "doc": ""}
          ],
          "warnings": [],
          "error": null
        }
        """
        let doc = try XCTUnwrap(SettingsDocument(json: fullJSON))

        // Cold start directly on initialSection leaves canGoBack == false
        let coldSectionStore = SettingsStore()
        coldSectionStore.loadForTesting(doc, initialSection: "remotes")
        XCTAssertEqual(coldSectionStore.selectedSection, "remotes")
        XCTAssertFalse(coldSectionStore.canGoBack)
        XCTAssertFalse(coldSectionStore.canGoForward)

        // Cold start directly on initialHighlightKey + highlight(_:) leaves canGoBack == false
        let coldHighlightStore = SettingsStore()
        coldHighlightStore.loadForTesting(doc, initialHighlightKey: "ssh_agent_socket")
        coldHighlightStore.highlight("ssh_agent_socket")
        XCTAssertEqual(coldHighlightStore.selectedSection, "remotes")
        XCTAssertFalse(coldHighlightStore.canGoBack)
        XCTAssertTrue(coldHighlightStore.revealedKeysInSection.contains("ssh_agent_socket"))

        // Switching away from remotes clears revealedKeysInSection
        coldHighlightStore.selectedSection = "appearance"
        XCTAssertFalse(coldHighlightStore.revealedKeysInSection.contains("ssh_agent_socket"))

        // Stale & duplicate history pruning: when "font" disappears from doc, backStack prunes cleanly
        let navStore = SettingsStore()
        navStore.loadForTesting(doc, initialSection: "appearance")
        navStore.selectedSection = "font"
        navStore.selectedSection = "remotes"
        XCTAssertEqual(navStore.backStack, ["appearance", "font"])

        let prunedJSON = """
        {
          "config_path": "/tmp/config.toml",
          "overlay_path": "/tmp/settings.toml",
          "config_read_only": false,
          "overlay_exists": false,
          "sections": [
            {"id": "appearance", "label": "Appearance"},
            {"id": "remotes", "label": "Remotes"}
          ],
          "settings": [
            {"key": "colors.theme", "section": "appearance", "label": "Theme", "kind": "theme",
             "value": "thurm", "default": "thurm", "source": "default", "doc": ""},
            {"key": "remote", "section": "remotes", "label": "Remote hosts", "kind": "table",
             "value": [], "default": [], "source": "default", "doc": ""}
          ],
          "warnings": [],
          "error": null
        }
        """
        let prunedDoc = try XCTUnwrap(SettingsDocument(json: prunedJSON))
        navStore.loadForTesting(prunedDoc)
        XCTAssertEqual(navStore.backStack, ["appearance"])
        navStore.goBack()
        XCTAssertEqual(navStore.selectedSection, "appearance")
        XCTAssertFalse(navStore.canGoBack)

        // Remotes SettingGroups headings are distinct and properly ordered
        let remoteGroups = doc.groups(forSection: "remotes")
        XCTAssertEqual(
            remoteGroups.map(\.heading),
            ["Remote Hosts", "Push Relay", "iOS Builds", "WireGuard", "SSH Agent", "Tailscale"]
        )

        // Daemon connection notification updates SettingsStore.isDaemonConnected
        var stubConnected = false
        let daemonStore = SettingsStore(isDaemonConnectedProvider: { stubConnected })
        XCTAssertFalse(daemonStore.isDaemonConnected)

        let becameConnected = expectation(description: "daemon connected notification flips state to true")
        let connectSub = daemonStore.$isDaemonConnected
            .dropFirst()
            .first(where: { $0 })
            .sink { _ in becameConnected.fulfill() }
        stubConnected = true
        NotificationCenter.default.post(name: Core.localDaemonConnectionDidChangeNotification, object: nil)
        wait(for: [becameConnected], timeout: 2.0)
        connectSub.cancel()
        XCTAssertTrue(daemonStore.isDaemonConnected)

        let becameDisconnected = expectation(description: "daemon disconnected notification flips state to false")
        let disconnectSub = daemonStore.$isDaemonConnected
            .dropFirst()
            .first(where: { !$0 })
            .sink { _ in becameDisconnected.fulfill() }
        stubConnected = false
        NotificationCenter.default.post(name: Core.localDaemonConnectionDidChangeNotification, object: nil)
        wait(for: [becameDisconnected], timeout: 2.0)
        disconnectSub.cancel()
        XCTAssertFalse(daemonStore.isDaemonConnected)
    }
}
