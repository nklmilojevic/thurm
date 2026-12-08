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
    func readableRGBA(
        _ foreground: ChromeRGBA,
        on background: ChromeRGBA,
        minimumContrast: Double = 4.5,
        increasedContrast: Bool? = nil
    ) -> ChromeRGBA {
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
        return ChromeRGBA(adjusted)
    }

    /// Raises `foreground` contrast against `background` to at least `minimumContrast` (WCAG AA 4.5),
    /// or WCAG AAA (7.0) when Increase Contrast is active.
    func readableColor(
        _ foreground: ChromeRGBA,
        on background: ChromeRGBA,
        minimumContrast: Double = 4.5,
        increasedContrast: Bool? = nil
    ) -> Color {
        Color(chrome: readableRGBA(
            foreground,
            on: background,
            minimumContrast: minimumContrast,
            increasedContrast: increasedContrast
        ))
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
