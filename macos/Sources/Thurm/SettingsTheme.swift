import AppKit
import Combine
import SwiftUI

/// Dynamic, WCAG-checked theme tokens for the macOS Settings and Theme Tweaker windows,
/// derived from the active terminal `Theme` / `ChromeColors` without touching shared iOS files.
struct SettingsTheme: Equatable, Sendable {
    let isDark: Bool
    let displayP3: Bool
    let increaseContrast: Bool
    let boldText: Bool

    let windowBackgroundRGBA: ChromeRGBA
    let sidebarBackgroundRGBA: ChromeRGBA
    let cardBackgroundRGBA: ChromeRGBA
    let cardBorderRGBA: ChromeRGBA
    let rowDividerRGBA: ChromeRGBA
    let sidebarSelectionFillRGBA: ChromeRGBA
    let sidebarSelectionStrokeRGBA: ChromeRGBA
    let sidebarHoverFillRGBA: ChromeRGBA
    let controlFillRGBA: ChromeRGBA
    let controlHoverFillRGBA: ChromeRGBA
    let inputBackgroundRGBA: ChromeRGBA
    let inputBorderRGBA: ChromeRGBA
    let primaryTextRGBA: ChromeRGBA
    let secondaryTextRGBA: ChromeRGBA
    let tertiaryTextRGBA: ChromeRGBA
    let accentRGBA: ChromeRGBA
    let accentSoftRGBA: ChromeRGBA
    let accentOnSoftRGBA: ChromeRGBA
    let accentTextRGBA: ChromeRGBA
    let spotlightFillRGBA: ChromeRGBA
    let spotlightStrokeRGBA: ChromeRGBA
    let dangerRGBA: ChromeRGBA
    let dangerSoftRGBA: ChromeRGBA
    let dangerOnSoftRGBA: ChromeRGBA
    let warningRGBA: ChromeRGBA
    let warningSoftRGBA: ChromeRGBA
    let warningOnSoftRGBA: ChromeRGBA
    let successRGBA: ChromeRGBA
    let infoRGBA: ChromeRGBA
    let infoSoftRGBA: ChromeRGBA
    let infoOnSoftRGBA: ChromeRGBA
    let overridePillBgRGBA: ChromeRGBA
    let overridePillFgRGBA: ChromeRGBA
    let segmentedTrackFillRGBA: ChromeRGBA
    let segmentedSelectedFillRGBA: ChromeRGBA
    let segmentedSelectedStrokeRGBA: ChromeRGBA
    let segmentedSelectedTextRGBA: ChromeRGBA
    let segmentedInactiveTextRGBA: ChromeRGBA

    // MARK: - SwiftUI Colors

    var windowBackground: Color { Self.swiftUIColor(windowBackgroundRGBA, p3: displayP3) }
    var sidebarBackground: Color { Self.swiftUIColor(sidebarBackgroundRGBA, p3: displayP3) }
    var cardBackground: Color { Self.swiftUIColor(cardBackgroundRGBA, p3: displayP3) }
    var cardBorder: Color { Self.swiftUIColor(cardBorderRGBA, p3: displayP3) }
    var rowDivider: Color { Self.swiftUIColor(rowDividerRGBA, p3: displayP3) }
    var sidebarSelectionFill: Color { Self.swiftUIColor(sidebarSelectionFillRGBA, p3: displayP3) }
    var sidebarSelectionStroke: Color { Self.swiftUIColor(sidebarSelectionStrokeRGBA, p3: displayP3) }
    var sidebarHoverFill: Color { Self.swiftUIColor(sidebarHoverFillRGBA, p3: displayP3) }
    var controlFill: Color { Self.swiftUIColor(controlFillRGBA, p3: displayP3) }
    var controlHoverFill: Color { Self.swiftUIColor(controlHoverFillRGBA, p3: displayP3) }
    var inputBackground: Color { Self.swiftUIColor(inputBackgroundRGBA, p3: displayP3) }
    var inputBorder: Color { Self.swiftUIColor(inputBorderRGBA, p3: displayP3) }
    var primaryText: Color { Self.swiftUIColor(primaryTextRGBA, p3: displayP3) }
    var secondaryText: Color { Self.swiftUIColor(secondaryTextRGBA, p3: displayP3) }
    var tertiaryText: Color { Self.swiftUIColor(tertiaryTextRGBA, p3: displayP3) }
    var accent: Color { Self.swiftUIColor(accentRGBA, p3: displayP3) }
    var accentSoft: Color { Self.swiftUIColor(accentSoftRGBA, p3: displayP3) }
    var accentOnSoft: Color { Self.swiftUIColor(accentOnSoftRGBA, p3: displayP3) }
    var accentText: Color { Self.swiftUIColor(accentTextRGBA, p3: displayP3) }
    var spotlightFill: Color { Self.swiftUIColor(spotlightFillRGBA, p3: displayP3) }
    var spotlightStroke: Color { Self.swiftUIColor(spotlightStrokeRGBA, p3: displayP3) }
    var danger: Color { Self.swiftUIColor(dangerRGBA, p3: displayP3) }
    var dangerSoft: Color { Self.swiftUIColor(dangerSoftRGBA, p3: displayP3) }
    var dangerOnSoft: Color { Self.swiftUIColor(dangerOnSoftRGBA, p3: displayP3) }
    var warning: Color { Self.swiftUIColor(warningRGBA, p3: displayP3) }
    var warningSoft: Color { Self.swiftUIColor(warningSoftRGBA, p3: displayP3) }
    var warningOnSoft: Color { Self.swiftUIColor(warningOnSoftRGBA, p3: displayP3) }
    var success: Color { Self.swiftUIColor(successRGBA, p3: displayP3) }
    var info: Color { Self.swiftUIColor(infoRGBA, p3: displayP3) }
    var infoSoft: Color { Self.swiftUIColor(infoSoftRGBA, p3: displayP3) }
    var infoOnSoft: Color { Self.swiftUIColor(infoOnSoftRGBA, p3: displayP3) }
    var overridePillBg: Color { Self.swiftUIColor(overridePillBgRGBA, p3: displayP3) }
    var overridePillFg: Color { Self.swiftUIColor(overridePillFgRGBA, p3: displayP3) }
    var segmentedTrackFill: Color { Self.swiftUIColor(segmentedTrackFillRGBA, p3: displayP3) }
    var segmentedSelectedFill: Color { Self.swiftUIColor(segmentedSelectedFillRGBA, p3: displayP3) }
    var segmentedSelectedStroke: Color { Self.swiftUIColor(segmentedSelectedStrokeRGBA, p3: displayP3) }
    var segmentedSelectedText: Color { Self.swiftUIColor(segmentedSelectedTextRGBA, p3: displayP3) }
    var segmentedInactiveText: Color { Self.swiftUIColor(segmentedInactiveTextRGBA, p3: displayP3) }

    /// Standard stroke width for cards and control borders, boosted under Increase Contrast.
    var borderWidth: CGFloat { increaseContrast ? 1.25 : 0.75 }

    /// Adapts a font weight one step heavier when macOS Bold Text is enabled.
    func fontWeight(_ standard: Font.Weight) -> Font.Weight {
        guard boldText else { return standard }
        switch standard {
        case .ultraLight, .thin, .light: return .regular
        case .regular: return .medium
        case .medium: return .semibold
        case .semibold: return .bold
        case .bold: return .heavy
        case .heavy, .black: return .black
        default: return .semibold
        }
    }

    func font(size: CGFloat, weight: Font.Weight = .regular, design: Font.Design = .default) -> Font {
        .system(size: size, weight: fontWeight(weight), design: design)
    }

    /// Returns a copy with updated accessibility display traits (e.g., from SwiftUI environment).
    func adapted(increaseContrast nextContrast: Bool, boldText nextBold: Bool) -> SettingsTheme {
        guard nextContrast != increaseContrast || nextBold != boldText else { return self }
        if nextContrast == increaseContrast {
            return SettingsTheme(
                isDark: isDark,
                displayP3: displayP3,
                increaseContrast: increaseContrast,
                boldText: nextBold,
                windowBackgroundRGBA: windowBackgroundRGBA,
                sidebarBackgroundRGBA: sidebarBackgroundRGBA,
                cardBackgroundRGBA: cardBackgroundRGBA,
                cardBorderRGBA: cardBorderRGBA,
                rowDividerRGBA: rowDividerRGBA,
                sidebarSelectionFillRGBA: sidebarSelectionFillRGBA,
                sidebarSelectionStrokeRGBA: sidebarSelectionStrokeRGBA,
                sidebarHoverFillRGBA: sidebarHoverFillRGBA,
                controlFillRGBA: controlFillRGBA,
                controlHoverFillRGBA: controlHoverFillRGBA,
                inputBackgroundRGBA: inputBackgroundRGBA,
                inputBorderRGBA: inputBorderRGBA,
                primaryTextRGBA: primaryTextRGBA,
                secondaryTextRGBA: secondaryTextRGBA,
                tertiaryTextRGBA: tertiaryTextRGBA,
                accentRGBA: accentRGBA,
                accentSoftRGBA: accentSoftRGBA,
                accentOnSoftRGBA: accentOnSoftRGBA,
                accentTextRGBA: accentTextRGBA,
                spotlightFillRGBA: spotlightFillRGBA,
                spotlightStrokeRGBA: spotlightStrokeRGBA,
                dangerRGBA: dangerRGBA,
                dangerSoftRGBA: dangerSoftRGBA,
                dangerOnSoftRGBA: dangerOnSoftRGBA,
                warningRGBA: warningRGBA,
                warningSoftRGBA: warningSoftRGBA,
                warningOnSoftRGBA: warningOnSoftRGBA,
                successRGBA: successRGBA,
                infoRGBA: infoRGBA,
                infoSoftRGBA: infoSoftRGBA,
                infoOnSoftRGBA: infoOnSoftRGBA,
                overridePillBgRGBA: overridePillBgRGBA,
                overridePillFgRGBA: overridePillFgRGBA,
                segmentedTrackFillRGBA: segmentedTrackFillRGBA,
                segmentedSelectedFillRGBA: segmentedSelectedFillRGBA,
                segmentedSelectedStrokeRGBA: segmentedSelectedStrokeRGBA,
                segmentedSelectedTextRGBA: segmentedSelectedTextRGBA,
                segmentedInactiveTextRGBA: segmentedInactiveTextRGBA
            )
        }
        let allSurfaces = [windowBackgroundRGBA, cardBackgroundRGBA, sidebarBackgroundRGBA, sidebarSelectionFillRGBA]
        let windowLum = Self.relativeLuminance(windowBackgroundRGBA, p3: displayP3)
        let isMidBrightDark = isDark && windowLum >= 0.175
        let tertiaryBase = primaryTextRGBA.mixed(isDark && !isMidBrightDark ? 0.52 : 0.54, with: cardBackgroundRGBA)
        let adaptedTertiary = Self.ensureContrast(
            tertiaryBase,
            against: allSurfaces,
            minimum: nextContrast ? 4.5 : 3.0,
            p3: displayP3
        )
        let borderTokens = Self.surfaceBorders(
            primaryText: primaryTextRGBA,
            isDark: isDark,
            increaseContrast: nextContrast
        )
        return SettingsTheme(
            isDark: isDark,
            displayP3: displayP3,
            increaseContrast: nextContrast,
            boldText: nextBold,
            windowBackgroundRGBA: windowBackgroundRGBA,
            sidebarBackgroundRGBA: sidebarBackgroundRGBA,
            cardBackgroundRGBA: cardBackgroundRGBA,
            cardBorderRGBA: borderTokens.cardBorder,
            rowDividerRGBA: borderTokens.rowDivider,
            sidebarSelectionFillRGBA: sidebarSelectionFillRGBA,
            sidebarSelectionStrokeRGBA: borderTokens.selectionStroke,
            sidebarHoverFillRGBA: borderTokens.sidebarHover,
            controlFillRGBA: borderTokens.controlFill,
            controlHoverFillRGBA: borderTokens.controlHoverFill,
            inputBackgroundRGBA: inputBackgroundRGBA,
            inputBorderRGBA: borderTokens.inputBorder,
            primaryTextRGBA: primaryTextRGBA,
            secondaryTextRGBA: secondaryTextRGBA,
            tertiaryTextRGBA: adaptedTertiary,
            accentRGBA: accentRGBA,
            accentSoftRGBA: accentSoftRGBA,
            accentOnSoftRGBA: accentOnSoftRGBA,
            accentTextRGBA: accentTextRGBA,
            spotlightFillRGBA: spotlightFillRGBA,
            spotlightStrokeRGBA: spotlightStrokeRGBA,
            dangerRGBA: dangerRGBA,
            dangerSoftRGBA: dangerSoftRGBA,
            dangerOnSoftRGBA: dangerOnSoftRGBA,
            warningRGBA: warningRGBA,
            warningSoftRGBA: warningSoftRGBA,
            warningOnSoftRGBA: warningOnSoftRGBA,
            successRGBA: successRGBA,
            infoRGBA: infoRGBA,
            infoSoftRGBA: infoSoftRGBA,
            infoOnSoftRGBA: infoOnSoftRGBA,
            overridePillBgRGBA: overridePillBgRGBA,
            overridePillFgRGBA: overridePillFgRGBA,
            segmentedTrackFillRGBA: segmentedTrackFillRGBA,
            segmentedSelectedFillRGBA: segmentedSelectedFillRGBA,
            segmentedSelectedStrokeRGBA: borderTokens.segmentedSelectedStroke,
            segmentedSelectedTextRGBA: segmentedSelectedTextRGBA,
            segmentedInactiveTextRGBA: segmentedInactiveTextRGBA
        )
    }

    private struct SurfaceBorderTokens {
        let cardBorder: ChromeRGBA
        let rowDivider: ChromeRGBA
        let selectionStroke: ChromeRGBA
        let sidebarHover: ChromeRGBA
        let controlFill: ChromeRGBA
        let controlHoverFill: ChromeRGBA
        let inputBorder: ChromeRGBA
        let segmentedSelectedStroke: ChromeRGBA
    }

    private static func surfaceBorders(
        primaryText: ChromeRGBA,
        isDark: Bool,
        increaseContrast: Bool
    ) -> SurfaceBorderTokens {
        let cardBorder = primaryText.withAlpha(increaseContrast ? 0.42 : 0.12)
        let rowDivider = primaryText.withAlpha(increaseContrast ? 0.30 : 0.08)
        let selectionStroke = isDark
            ? primaryText.withAlpha(increaseContrast ? 0.48 : 0.16)
            : primaryText.withAlpha(increaseContrast ? 0.44 : 0.14)
        let sidebarHover = primaryText.withAlpha(
            isDark
                ? (increaseContrast ? 0.12 : 0.065)
                : (increaseContrast ? 0.10 : 0.055)
        )
        let controlFill = primaryText.withAlpha(
            isDark
                ? (increaseContrast ? 0.12 : 0.07)
                : (increaseContrast ? 0.09 : 0.05)
        )
        let controlHoverFill = primaryText.withAlpha(
            isDark
                ? (increaseContrast ? 0.20 : 0.12)
                : (increaseContrast ? 0.16 : 0.09)
        )
        let inputBorder = primaryText.withAlpha(
            isDark
                ? (increaseContrast ? 0.48 : 0.16)
                : (increaseContrast ? 0.50 : 0.17)
        )
        let segmentedSelectedStroke = isDark
            ? ChromeRGBA(0xFFFFFF).withAlpha(increaseContrast ? 0.45 : 0.18)
            : primaryText.withAlpha(increaseContrast ? 0.44 : 0.14)
        return SurfaceBorderTokens(
            cardBorder: cardBorder,
            rowDivider: rowDivider,
            selectionStroke: selectionStroke,
            sidebarHover: sidebarHover,
            controlFill: controlFill,
            controlHoverFill: controlHoverFill,
            inputBorder: inputBorder,
            segmentedSelectedStroke: segmentedSelectedStroke
        )
    }

    // MARK: - AppKit Appearance & Colors

    @MainActor
    var nsAppearance: NSAppearance? {
        NSAppearance(named: isDark ? .darkAqua : .aqua)
    }

    @MainActor
    var colorScheme: ColorScheme {
        isDark ? .dark : .light
    }

    @MainActor
    var windowBackgroundNS: NSColor {
        Self.nsColor(windowBackgroundRGBA, p3: displayP3)
    }

    @MainActor
    var sidebarBackgroundNS: NSColor {
        Self.nsColor(sidebarBackgroundRGBA, p3: displayP3)
    }

    @MainActor
    func apply(to window: NSWindow?) {
        guard let window else { return }
        window.appearance = nsAppearance
        window.backgroundColor = windowBackgroundNS
        window.titlebarAppearsTransparent = true
        window.titlebarSeparatorStyle = .none
    }

    static func swiftUIColor(_ c: ChromeRGBA, p3: Bool) -> Color {
        Color(p3 ? .displayP3 : .sRGB, red: c.red, green: c.green, blue: c.blue, opacity: c.alpha)
    }

    @MainActor
    static func nsColor(_ c: ChromeRGBA, p3: Bool) -> NSColor {
        if p3 {
            return NSColor(displayP3Red: c.red, green: c.green, blue: c.blue, alpha: c.alpha)
        }
        return NSColor(srgbRed: c.red, green: c.green, blue: c.blue, alpha: c.alpha)
    }

    // MARK: - Derivation

    static func from(
        theme: Theme,
        displayP3: Bool = false,
        increaseContrast: Bool = NSWorkspace.shared.accessibilityDisplayShouldIncreaseContrast,
        boldText: Bool = false
    ) -> SettingsTheme {
        let isDark = theme.isDark
        let chrome = ChromeColors(
            background: theme.background,
            foreground: theme.foreground,
            cursor: theme.cursor,
            palette: theme.palette,
            isDark: isDark,
            p3: displayP3
        )

        let windowBg = chrome.canvas
        let windowLum = relativeLuminance(windowBg, p3: displayP3)
        let rawFg = chrome.contentPrimary

        // Mid-bright "dark" canvases (e.g. Hot Dog Stand #FF0000 with luminance ~0.21) sit near
        // the white/black crossover; lifting surfaces slightly keeps all 4 backgrounds on the dark-ink
        // side (>= 0.18) so every text & accent token achieves >= 4.5:1 across every surface.
        let isMidBrightDark = isDark && windowLum >= 0.175

        let sidebarBg: ChromeRGBA
        let cardBg: ChromeRGBA
        let selectionFill: ChromeRGBA
        let safeBaseFg: ChromeRGBA

        if isMidBrightDark {
            sidebarBg = windowBg.mixed(0.06, with: ChromeRGBA(0xFFFFFF))
            cardBg = windowBg.mixed(0.11, with: ChromeRGBA(0xFFFFFF))
            safeBaseFg = ensureContrast(rawFg, against: [windowBg, sidebarBg, cardBg], minimum: 4.5, p3: displayP3)
            selectionFill = sidebarBg.mixed(0.14, with: ChromeRGBA(0xFFFFFF))
        } else {
            sidebarBg = chrome.surface
            safeBaseFg = ensureContrast(rawFg, against: [windowBg, sidebarBg], minimum: 4.5, p3: displayP3)
            if isDark {
                cardBg = windowBg.mixed(0.055, with: safeBaseFg)
                selectionFill = sidebarBg.mixed(0.14, with: safeBaseFg)
            } else {
                if windowLum > 0.92 {
                    cardBg = windowBg.mixed(0.032, with: ChromeRGBA(0x000000))
                } else {
                    cardBg = ChromeColors.raised(theme.background, isDark: false, p3: displayP3)
                }
                selectionFill = sidebarBg.mixed(0.65, with: ChromeRGBA(0xFFFFFF))
            }
        }

        let allSurfaces = [windowBg, cardBg, sidebarBg, selectionFill]

        let primaryText = ensureContrast(
            rawFg,
            against: allSurfaces,
            minimum: 4.5,
            p3: displayP3
        )

        let secondaryMix = primaryText.mixed(isDark && !isMidBrightDark ? 0.34 : 0.36, with: cardBg)
        let secondaryText = ensureContrast(
            secondaryMix,
            against: allSurfaces,
            minimum: 4.5,
            p3: displayP3
        )

        let tertiaryMix = primaryText.mixed(isDark && !isMidBrightDark ? 0.52 : 0.54, with: cardBg)
        let tertiaryText = ensureContrast(
            tertiaryMix,
            against: allSurfaces,
            minimum: increaseContrast ? 4.5 : 3.0,
            p3: displayP3
        )

        let rawAccent = chrome.accent ?? ChromeRGBA(isDark ? 0x61AFEF : 0x0969DA)
        let accent = ensureContrast(
            rawAccent,
            against: allSurfaces,
            minimum: 4.5,
            p3: displayP3
        )
        let accentSoftAlpha = safeSoftAlpha(
            tint: accent,
            over: [cardBg, selectionFill],
            preferred: isDark ? 0.16 : 0.13,
            p3: displayP3
        )
        let accentSoft = accent.withAlpha(accentSoftAlpha)
        let accentOnSoft = ensureContrast(
            accent,
            against: [
                cardBg.mixed(accentSoftAlpha, with: accent),
                selectionFill.mixed(accentSoftAlpha, with: accent),
                cardBg,
                selectionFill,
            ],
            minimum: 4.5,
            p3: displayP3
        )
        let accentText = contrastingText(on: accent, p3: displayP3)

        let borderTokens = surfaceBorders(
            primaryText: primaryText,
            isDark: isDark,
            increaseContrast: increaseContrast
        )
        let cardBorder = borderTokens.cardBorder
        let rowDivider = borderTokens.rowDivider
        let selectionStroke = borderTokens.selectionStroke
        let sidebarHover = borderTokens.sidebarHover
        let controlFill = borderTokens.controlFill
        let controlHoverFill = borderTokens.controlHoverFill

        let inputBg = isDark
            ? cardBg.mixed(0.45, with: sidebarBg)
            : cardBg.mixed(0.65, with: ChromeRGBA(0xFFFFFF))
        let inputBorder = borderTokens.inputBorder

        let danger = ensureContrast(
            chrome.danger ?? ChromeRGBA(isDark ? 0xF38BA8 : 0xCF222E),
            against: allSurfaces,
            minimum: 4.5,
            p3: displayP3
        )
        let dangerSoftAlpha = safeSoftAlpha(
            tint: danger,
            over: [cardBg, windowBg],
            preferred: isDark ? 0.16 : 0.12,
            p3: displayP3
        )
        let dangerSoft = danger.withAlpha(dangerSoftAlpha)
        let dangerOnSoft = ensureContrast(
            danger,
            against: [cardBg.mixed(dangerSoftAlpha, with: danger), cardBg, windowBg],
            minimum: 4.5,
            p3: displayP3
        )

        let warning = ensureContrast(
            chrome.warning ?? ChromeRGBA(isDark ? 0xF9E2AF : 0x9A6700),
            against: allSurfaces,
            minimum: 4.5,
            p3: displayP3
        )
        let warningSoftAlpha = safeSoftAlpha(
            tint: warning,
            over: [cardBg, windowBg],
            preferred: 0.14,
            p3: displayP3
        )
        let warningSoft = warning.withAlpha(warningSoftAlpha)
        let warningOnSoft = ensureContrast(
            warning,
            against: [cardBg.mixed(warningSoftAlpha, with: warning), cardBg, windowBg],
            minimum: 4.5,
            p3: displayP3
        )

        let success = ensureContrast(
            chrome.success ?? ChromeRGBA(isDark ? 0xA6E3A1 : 0x1A7F37),
            against: allSurfaces,
            minimum: 4.5,
            p3: displayP3
        )

        let info = ensureContrast(
            chrome.info ?? ChromeRGBA(isDark ? 0x89B4FA : 0x0969DA),
            against: allSurfaces,
            minimum: 4.5,
            p3: displayP3
        )
        let infoSoftAlpha = safeSoftAlpha(
            tint: info,
            over: [cardBg, windowBg],
            preferred: 0.15,
            p3: displayP3
        )
        let infoSoft = info.withAlpha(infoSoftAlpha)
        let infoOnSoft = ensureContrast(
            info,
            against: [cardBg.mixed(infoSoftAlpha, with: info), cardBg, windowBg],
            minimum: 4.5,
            p3: displayP3
        )

        let segmentedTrackFill: ChromeRGBA
        let segmentedSelectedFill: ChromeRGBA
        if isMidBrightDark {
            segmentedTrackFill = windowBg
            segmentedSelectedFill = cardBg.mixed(0.24, with: ChromeRGBA(0xFFFFFF))
        } else if isDark {
            segmentedTrackFill = cardBg.mixed(0.38, with: ChromeRGBA(0x000000))
            segmentedSelectedFill = cardBg.mixed(0.18, with: ChromeRGBA(0xFFFFFF))
        } else {
            segmentedTrackFill = cardBg.mixed(0.10, with: ChromeRGBA(0x000000))
            segmentedSelectedFill = cardBg.mixed(0.90, with: ChromeRGBA(0xFFFFFF))
        }
        let segmentedSelectedStroke = borderTokens.segmentedSelectedStroke
        let segmentedSelectedText = ensureContrast(
            primaryText,
            against: [segmentedSelectedFill],
            minimum: 4.5,
            p3: displayP3
        )
        let segmentedInactiveText = ensureContrast(
            secondaryText,
            against: [segmentedTrackFill],
            minimum: 4.5,
            p3: displayP3
        )

        return SettingsTheme(
            isDark: isDark,
            displayP3: displayP3,
            increaseContrast: increaseContrast,
            boldText: boldText,
            windowBackgroundRGBA: windowBg,
            sidebarBackgroundRGBA: sidebarBg,
            cardBackgroundRGBA: cardBg,
            cardBorderRGBA: cardBorder,
            rowDividerRGBA: rowDivider,
            sidebarSelectionFillRGBA: selectionFill,
            sidebarSelectionStrokeRGBA: selectionStroke,
            sidebarHoverFillRGBA: sidebarHover,
            controlFillRGBA: controlFill,
            controlHoverFillRGBA: controlHoverFill,
            inputBackgroundRGBA: inputBg,
            inputBorderRGBA: inputBorder,
            primaryTextRGBA: primaryText,
            secondaryTextRGBA: secondaryText,
            tertiaryTextRGBA: tertiaryText,
            accentRGBA: accent,
            accentSoftRGBA: accentSoft,
            accentOnSoftRGBA: accentOnSoft,
            accentTextRGBA: accentText,
            spotlightFillRGBA: accentSoft,
            spotlightStrokeRGBA: accent.withAlpha(0.85),
            dangerRGBA: danger,
            dangerSoftRGBA: dangerSoft,
            dangerOnSoftRGBA: dangerOnSoft,
            warningRGBA: warning,
            warningSoftRGBA: warningSoft,
            warningOnSoftRGBA: warningOnSoft,
            successRGBA: success,
            infoRGBA: info,
            infoSoftRGBA: infoSoft,
            infoOnSoftRGBA: infoOnSoft,
            overridePillBgRGBA: accentSoft,
            overridePillFgRGBA: accentOnSoft,
            segmentedTrackFillRGBA: segmentedTrackFill,
            segmentedSelectedFillRGBA: segmentedSelectedFill,
            segmentedSelectedStrokeRGBA: segmentedSelectedStroke,
            segmentedSelectedTextRGBA: segmentedSelectedText,
            segmentedInactiveTextRGBA: segmentedInactiveText
        )
    }

    // MARK: - WCAG Contrast Math

    static func relativeLuminance(_ c: ChromeRGBA, p3: Bool = false) -> Double {
        func linearize(_ v: Double) -> Double {
            let x = min(1, max(0, v))
            return x <= 0.04045 ? x / 12.92 : pow((x + 0.055) / 1.055, 2.4)
        }
        let r = linearize(c.red)
        let g = linearize(c.green)
        let b = linearize(c.blue)
        return p3
            ? 0.2290 * r + 0.6917 * g + 0.0793 * b
            : 0.2126 * r + 0.7152 * g + 0.0722 * b
    }

    static func contrastRatio(_ a: ChromeRGBA, _ b: ChromeRGBA, p3: Bool = false) -> Double {
        let la = relativeLuminance(a, p3: p3)
        let lb = relativeLuminance(b, p3: p3)
        return (max(la, lb) + 0.05) / (min(la, lb) + 0.05)
    }

    static func contrastingText(on background: ChromeRGBA, p3: Bool = false) -> ChromeRGBA {
        let white = ChromeRGBA(0xFFFFFF)
        let nearBlack = ChromeRGBA(0x0B0D10)
        let pureBlack = ChromeRGBA(0x000000)
        let cw = contrastRatio(white, background, p3: p3)
        let cnb = contrastRatio(nearBlack, background, p3: p3)
        if cw >= cnb {
            return cw >= 4.5 ? white : pureBlack
        }
        return cnb >= 4.5 ? nearBlack : pureBlack
    }

    static func ensureContrast(
        _ fg: ChromeRGBA,
        against backgrounds: [ChromeRGBA],
        minimum: Double = 4.5,
        p3: Bool = false
    ) -> ChromeRGBA {
        let opaqueFg = fg.withAlpha(1)
        func minContrast(_ candidate: ChromeRGBA) -> Double {
            backgrounds.map { contrastRatio(candidate, $0.withAlpha(1), p3: p3) }.min() ?? 21.0
        }
        if minContrast(opaqueFg) >= minimum {
            return opaqueFg
        }

        func bisect(toward target: ChromeRGBA) -> ChromeRGBA? {
            if minContrast(target) < minimum {
                return nil
            }
            var lo = 0.0
            var hi = 1.0
            var best = target
            for _ in 0..<20 {
                let mid = (lo + hi) * 0.5
                let candidate = opaqueFg.mixed(mid, with: target)
                if minContrast(candidate) >= minimum {
                    best = candidate
                    hi = mid
                } else {
                    lo = mid
                }
            }
            return best
        }

        let white = ChromeRGBA(0xFFFFFF)
        let black = ChromeRGBA(0x000000)
        let avgBgLum = backgrounds.isEmpty
            ? 0.5
            : backgrounds.map { relativeLuminance($0, p3: p3) }.reduce(0, +) / Double(backgrounds.count)
        let primaryTarget = avgBgLum < 0.5 ? white : black
        let fallbackTarget = avgBgLum < 0.5 ? black : white

        if let hit = bisect(toward: primaryTarget) {
            return hit
        }
        if let hit = bisect(toward: fallbackTarget) {
            return hit
        }
        return minContrast(white) >= minContrast(black) ? white : black
    }

    /// Picks the largest alpha <= `preferred` such that `tint` (or a contrast-adjusted version of
    /// `tint`) can achieve `>= 4.5:1` over both `backgrounds` and `tint` composited at that alpha.
    private static func safeSoftAlpha(
        tint: ChromeRGBA,
        over backgrounds: [ChromeRGBA],
        preferred: Double,
        p3: Bool
    ) -> Double {
        let white = ChromeRGBA(0xFFFFFF)
        let black = ChromeRGBA(0x000000)
        func passes(_ alpha: Double) -> Bool {
            let combined = backgrounds + backgrounds.map { $0.mixed(alpha, with: tint) }
            let bestWhite = combined.map { contrastRatio(white, $0.withAlpha(1), p3: p3) }.min() ?? 0
            let bestBlack = combined.map { contrastRatio(black, $0.withAlpha(1), p3: p3) }.min() ?? 0
            return max(bestWhite, bestBlack) >= 4.5
        }
        if passes(preferred) { return preferred }
        var lo = 0.0
        var hi = preferred
        for _ in 0..<12 {
            let mid = (lo + hi) * 0.5
            if passes(mid) {
                lo = mid
            } else {
                hi = mid
            }
        }
        return lo
    }
}

private struct SettingsThemeKey: EnvironmentKey {
    static let defaultValue = SettingsTheme.from(theme: .fallback)
}

extension EnvironmentValues {
    var settingsTheme: SettingsTheme {
        get { self[SettingsThemeKey.self] }
        set { self[SettingsThemeKey.self] = newValue }
    }
}

@MainActor
final class SettingsThemeBox: ObservableObject {
    @Published var theme: SettingsTheme

    init(theme: SettingsTheme) {
        self.theme = theme
    }
}
