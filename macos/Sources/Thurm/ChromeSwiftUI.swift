import SwiftUI

// MARK: Chrome in SwiftUI

extension Color {
    init(chrome c: ChromeRGBA) {
        self.init(.sRGB, red: c.red, green: c.green, blue: c.blue, opacity: c.alpha)
    }
}

extension ChromeColors {
    /// The accent, or the system's blue for a theme without one.
    var accentColor: Color { accent.map(Color.init(chrome:)) ?? .blue }

    /// Raises `foreground` contrast against `background` to at least `minimumContrast` (WCAG AA 4.5),
    /// or WCAG AAA (7.0) when Increase Contrast is active.
    func readableColor(
        _ foreground: ChromeRGBA,
        on background: ChromeRGBA,
        minimumContrast: Double = 4.5,
        increasedContrast: Bool? = nil
    ) -> Color {
        let boost: Bool
        if let increasedContrast {
            boost = increasedContrast
        } else {
            #if os(macOS)
            boost = DisplayAccessibilityPreferences.cachedIncreaseContrast
            #else
            boost = false
            #endif
        }
        let target = boost ? max(minimumContrast, 7.0) : minimumContrast
        let adjusted = ColorAdjuster.contrasted(
            foreground.rgb24,
            over: background.rgb24,
            minimum: target,
            p3: false
        )
        return Color(chrome: ChromeRGBA(adjusted))
    }

    /// WCAG 2.1 contrast ratio of `foreground` composited over `background`, measured on the
    /// unquantized sRGB channels (rounding a composite to 8 bits first can push it over 4.5:1).
    static func contrastRatio(_ foreground: ChromeRGBA, over background: ChromeRGBA) -> Double {
        let fg = foreground.alpha < 1 ? foreground.over(background) : foreground
        let lf = fg.relativeLuminance
        let lb = background.relativeLuminance
        return (max(lf, lb) + 0.05) / (min(lf, lb) + 0.05)
    }
}

extension ChromeRGBA {
    /// 0xRRGGBB integer representation (ignoring alpha).
    var rgb24: UInt32 {
        let r = UInt32((min(1, max(0, red)) * 255).rounded())
        let g = UInt32((min(1, max(0, green)) * 255).rounded())
        let b = UInt32((min(1, max(0, blue)) * 255).rounded())
        return (r << 16) | (g << 8) | b
    }

    /// WCAG 2.1 relative luminance of the (unquantized) sRGB channels, alpha ignored.
    var relativeLuminance: Double {
        func linear(_ c: Double) -> Double {
            let c = min(1, max(0, c))
            return c <= 0.04045 ? c / 12.92 : pow((c + 0.055) / 1.055, 2.4)
        }
        return 0.2126 * linear(red) + 0.7152 * linear(green) + 0.0722 * linear(blue)
    }

    /// Alpha-composites `self` over an opaque `background`.
    func over(_ background: ChromeRGBA) -> ChromeRGBA {
        let a = min(1, max(0, alpha))
        return ChromeRGBA(
            red: red * a + background.red * (1 - a),
            green: green * a + background.green * (1 - a),
            blue: blue * a + background.blue * (1 - a),
            alpha: 1
        )
    }
}

extension MarkdownBlock.TableAlignment {
    var textAlignment: TextAlignment {
        switch self {
        case .leading: .leading
        case .center: .center
        case .trailing: .trailing
        }
    }

    var alignment: Alignment {
        switch self {
        case .leading: .topLeading
        case .center: .top
        case .trailing: .topTrailing
        }
    }

    var horizontal: HorizontalAlignment {
        switch self {
        case .leading: .leading
        case .center: .center
        case .trailing: .trailing
        }
    }
}

// MARK: Accessibility Display Preferences in SwiftUI

extension ChromeColors {
    /// Surface fill that becomes fully opaque when Reduce Transparency is enabled.
    func surfaceColor(reduceTransparency: Bool, translucentOpacity: Double = 0.88) -> Color {
        Color(chrome: surface).opacity(reduceTransparency ? 1 : translucentOpacity)
    }

    /// Raised surface fill that becomes fully opaque when Reduce Transparency is enabled.
    func raisedSurfaceColor(reduceTransparency: Bool, translucentOpacity: Double = 0.95) -> Color {
        Color(chrome: surfaceRaised).opacity(reduceTransparency ? 1 : translucentOpacity)
    }

    /// Hairline stroke color with boosted contrast when Increase Contrast is enabled.
    func strokeColor(increasedContrast: Bool) -> Color {
        increasedContrast ? Color(chrome: contentPrimary.withAlpha(0.38)) : Color(chrome: stroke)
    }

    /// Stronger separator stroke color with boosted contrast when Increase Contrast is enabled.
    func strongStrokeColor(increasedContrast: Bool) -> Color {
        increasedContrast ? Color(chrome: contentPrimary.withAlpha(0.55)) : Color(chrome: strokeStrong)
    }

    /// Divider color with boosted contrast when Increase Contrast is enabled.
    func dividerColor(increasedContrast: Bool) -> Color {
        increasedContrast ? Color(chrome: canvas.mixed(0.55, with: contentPrimary)) : Color(chrome: divider)
    }

    /// Hairline width adapted for Increase Contrast.
    static func strokeWidth(increasedContrast: Bool) -> CGFloat {
        increasedContrast ? 1.25 : 0.75
    }
}

extension Font.Weight {
    /// Steps font weight up when system Bold Text (`legibilityWeight == .bold`) is enabled.
    func adapted(for legibilityWeight: LegibilityWeight?) -> Font.Weight {
        guard legibilityWeight == .bold else { return self }
        switch self {
        case .ultraLight, .thin, .light, .regular:
            return .semibold
        case .medium, .semibold:
            return .bold
        default:
            return .heavy
        }
    }
}
