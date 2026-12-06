import AppKit
import SwiftUI

// MARK: - Shared Themed Card & Control Primitives

/// Rounded card container styled from `@Environment(\.settingsTheme)`.
struct SettingsCard<Content: View>: View {
    @Environment(\.settingsTheme) private var theme
    private let padding: CGFloat
    @ViewBuilder private let content: () -> Content

    init(padding: CGFloat = 0, @ViewBuilder content: @escaping () -> Content) {
        self.padding = padding
        self.content = content
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            content()
        }
        .padding(padding)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(
            RoundedRectangle(cornerRadius: 12, style: .continuous)
                .fill(theme.cardBackground)
        )
        .overlay(
            RoundedRectangle(cornerRadius: 12, style: .continuous)
                .strokeBorder(theme.cardBorder, lineWidth: 1)
        )
    }
}

struct ThemedHairline: View {
    @Environment(\.settingsTheme) private var theme

    var body: some View {
        Rectangle()
            .fill(theme.rowDivider)
            .frame(height: 1)
    }
}

struct ThemedInputField: View {
    let placeholder: String
    @Binding var text: String
    var alignment: TextAlignment = .leading
    var width: CGFloat? = nil
    var onSubmitAction: (() -> Void)? = nil
    @Environment(\.settingsTheme) private var theme
    @FocusState private var isFocused: Bool

    var body: some View {
        TextField("", text: $text, prompt: Text(placeholder).foregroundColor(theme.tertiaryText))
            .textFieldStyle(.plain)
            .multilineTextAlignment(alignment)
            .foregroundStyle(theme.primaryText)
            .focused($isFocused)
            .onSubmit { onSubmitAction?() }
            .padding(.horizontal, 10)
            .padding(.vertical, 5)
            .frame(width: width)
            .background(
                RoundedRectangle(cornerRadius: 7, style: .continuous)
                    .fill(theme.inputBackground)
            )
            .overlay(
                RoundedRectangle(cornerRadius: 7, style: .continuous)
                    .strokeBorder(isFocused ? theme.accent : theme.inputBorder, lineWidth: isFocused ? 1.5 : 1)
            )
    }
}

struct ThemedActionButtonStyle: ButtonStyle {
    enum Variant { case secondary, prominent, destructive }

    let variant: Variant
    @Environment(\.settingsTheme) private var theme
    @Environment(\.isEnabled) private var isEnabled

    func makeBody(configuration: Configuration) -> some View {
        configuration.label
            .font(.callout.weight(.medium))
            .padding(.horizontal, 11)
            .padding(.vertical, 5)
            .foregroundStyle(foregroundColor)
            .background(
                RoundedRectangle(cornerRadius: 7, style: .continuous)
                    .fill(backgroundColor(pressed: configuration.isPressed))
            )
            .overlay(
                RoundedRectangle(cornerRadius: 7, style: .continuous)
                    .strokeBorder(borderColor, lineWidth: 1)
            )
            .opacity(isEnabled ? 1 : 0.5)
    }

    private var foregroundColor: Color {
        switch variant {
        case .secondary: return theme.primaryText
        case .prominent: return theme.accentText
        case .destructive: return theme.dangerOnSoft
        }
    }

    private func backgroundColor(pressed: Bool) -> Color {
        switch variant {
        case .secondary:
            return pressed ? theme.controlHoverFill : theme.controlFill
        case .prominent:
            return pressed ? theme.accent.opacity(0.84) : theme.accent
        case .destructive:
            return pressed ? theme.danger.opacity(0.24) : theme.dangerSoft
        }
    }

    private var borderColor: Color {
        switch variant {
        case .secondary: return theme.inputBorder
        case .prominent: return .clear
        case .destructive: return theme.danger.opacity(0.35)
        }
    }
}

// MARK: - Theme Swatch & Searchable Theme Picker Popover

/// Mini 4-dot palette preview for a theme choice.
struct ThemeSwatchDots: View {
    let swatch: ThemeCatalog.Swatch?
    let fallbackDark: Bool
    @Environment(\.settingsTheme) private var theme

    private var bgColor: Color {
        if let swatch { return rgbColor(swatch.background) }
        return fallbackDark ? Color(red: 0.08, green: 0.1, blue: 0.14) : Color(red: 0.94, green: 0.95, blue: 0.97)
    }

    private var fgColor: Color {
        if let swatch { return rgbColor(swatch.foreground) }
        return fallbackDark ? Color(white: 0.85) : Color(white: 0.2)
    }

    private var accentColor: Color {
        if let swatch { return rgbColor(swatch.accent) }
        return theme.accent
    }

    private var secondaryColor: Color {
        if let swatch { return rgbColor(swatch.secondary) }
        return theme.success
    }

    var body: some View {
        HStack(spacing: 2.5) {
            dot(bgColor)
            dot(fgColor)
            dot(accentColor)
            dot(secondaryColor)
        }
        .padding(.horizontal, 5)
        .padding(.vertical, 3.5)
        .background(
            Capsule()
                .fill(bgColor.opacity(0.85))
        )
        .overlay(
            Capsule()
                .strokeBorder(theme.cardBorder, lineWidth: 0.8)
        )
    }

    private func dot(_ color: Color) -> some View {
        Circle()
            .fill(color)
            .frame(width: 6.5, height: 6.5)
            .overlay(
                Circle()
                    .strokeBorder(Color.primary.opacity(0.15), lineWidth: 0.4)
            )
    }

    private func rgbColor(_ rgb: UInt32) -> Color {
        Color(
            theme.displayP3 ? .displayP3 : .sRGB,
            red: Double((rgb >> 16) & 0xFF) / 255.0,
            green: Double((rgb >> 8) & 0xFF) / 255.0,
            blue: Double(rgb & 0xFF) / 255.0
        )
    }
}

/// Sleek themed picker button opening a fast searchable `LazyVStack` popover of themes.
@MainActor
struct ThemePickerButton: View {
    let currentName: String
    let choices: [ThemeChoice]
    let onSelect: (String) -> Void
    var onChooseFile: (() -> Void)? = nil
    var minWidth: CGFloat = 196

    @Environment(\.settingsTheme) private var theme
    @ObservedObject private var catalog = ThemeCatalog.shared
    @State private var isPresented = false
    @State private var searchText = ""

    private var displayTitle: String {
        currentName.contains("/")
            ? URL(fileURLWithPath: currentName).deletingPathExtension().lastPathComponent
            : currentName
    }

    private var currentChoice: ThemeChoice? {
        choices.first { $0.name == currentName }
    }

    var body: some View {
        Button {
            catalog.loadCatalogLazily(for: choices)
            searchText = ""
            isPresented = true
        } label: {
            HStack(spacing: 8) {
                ThemeSwatchDots(
                    swatch: catalog.swatch(for: currentName),
                    fallbackDark: currentChoice?.dark ?? theme.isDark
                )
                Text(displayTitle)
                    .font(.callout)
                    .foregroundStyle(theme.primaryText)
                    .lineLimit(1)
                    .truncationMode(.tail)
                Spacer(minLength: 4)
                Image(systemName: "chevron.up.chevron.down")
                    .font(.caption2.weight(.semibold))
                    .foregroundStyle(theme.secondaryText)
            }
            .padding(.horizontal, 9)
            .padding(.vertical, 5)
            .frame(minWidth: minWidth)
            .background(
                RoundedRectangle(cornerRadius: 7, style: .continuous)
                    .fill(theme.inputBackground)
            )
            .overlay(
                RoundedRectangle(cornerRadius: 7, style: .continuous)
                    .strokeBorder(theme.inputBorder, lineWidth: 1)
            )
        }
        .buttonStyle(.plain)
        .onAppear {
            catalog.loadSwatches(for: [currentName])
        }
        .onChange(of: currentName) { _, nextName in
            catalog.loadSwatches(for: [nextName])
        }
        .popover(isPresented: $isPresented, arrowEdge: .bottom) {
            ThemePickerPopover(
                currentName: currentName,
                choices: choices,
                searchText: $searchText,
                onSelect: { selected in
                    isPresented = false
                    onSelect(selected)
                },
                onChooseFile: onChooseFile.map { action in
                    {
                        isPresented = false
                        action()
                    }
                }
            )
            .environment(\.settingsTheme, theme)
            .preferredColorScheme(theme.colorScheme)
        }
    }
}

@MainActor
private struct ThemePickerPopover: View {
    let currentName: String
    let choices: [ThemeChoice]
    @Binding var searchText: String
    let onSelect: (String) -> Void
    let onChooseFile: (() -> Void)?

    @Environment(\.settingsTheme) private var theme
    @ObservedObject private var catalog = ThemeCatalog.shared
    @FocusState private var searchFocused: Bool
    @State private var hoveredName: String?

    private var filtered: [ThemeChoice] {
        ThemeCatalog.filterChoices(choices, current: currentName, query: searchText)
    }

    var body: some View {
        VStack(spacing: 0) {
            HStack(spacing: 7) {
                Image(systemName: "magnifyingglass")
                    .font(.caption)
                    .foregroundStyle(theme.secondaryText)
                TextField(
                    "",
                    text: $searchText,
                    prompt: Text("Search \(choices.count) themes\u{2026}").foregroundColor(theme.tertiaryText)
                )
                .textFieldStyle(.plain)
                .font(.callout)
                .foregroundStyle(theme.primaryText)
                .focused($searchFocused)
                if !searchText.isEmpty {
                    Button {
                        searchText = ""
                    } label: {
                        Image(systemName: "xmark.circle.fill")
                            .font(.caption)
                            .foregroundStyle(theme.secondaryText)
                    }
                    .buttonStyle(.plain)
                }
            }
            .padding(.horizontal, 10)
            .padding(.vertical, 7)
            .background(
                RoundedRectangle(cornerRadius: 7, style: .continuous)
                    .fill(theme.inputBackground)
            )
            .overlay(
                RoundedRectangle(cornerRadius: 7, style: .continuous)
                    .strokeBorder(theme.inputBorder, lineWidth: 1)
            )
            .padding(10)

            ThemedHairline()

            if filtered.isEmpty {
                VStack(spacing: 6) {
                    Text("No matching themes")
                        .font(.callout.weight(.medium))
                        .foregroundStyle(theme.primaryText)
                    Text("Try another name or choose a theme file.")
                        .font(.caption)
                        .foregroundStyle(theme.secondaryText)
                }
                .frame(maxWidth: .infinity, maxHeight: .infinity)
                .padding(20)
            } else {
                ScrollView {
                    LazyVStack(alignment: .leading, spacing: 2) {
                        ForEach(filtered, id: \.name) { choice in
                            let isSelected = choice.name == currentName
                            let isHovered = hoveredName == choice.name
                            let label = choice.name.contains("/")
                                ? URL(fileURLWithPath: choice.name).deletingPathExtension().lastPathComponent
                                : choice.name
                            Button {
                                onSelect(choice.name)
                            } label: {
                                HStack(spacing: 8) {
                                    ThemeSwatchDots(
                                        swatch: catalog.swatch(for: choice.name),
                                        fallbackDark: choice.dark
                                    )
                                    Text(label)
                                        .font(.callout.weight(isSelected ? .semibold : .regular))
                                        .foregroundStyle(theme.primaryText)
                                        .lineLimit(1)
                                        .truncationMode(.tail)
                                    Spacer(minLength: 6)
                                    if choice.own {
                                        Text("Thurm")
                                            .font(.caption2.weight(.medium))
                                            .foregroundStyle(theme.secondaryText)
                                            .padding(.horizontal, 5)
                                            .padding(.vertical, 1)
                                            .background(theme.controlFill, in: Capsule())
                                    }
                                    Image(systemName: "checkmark")
                                        .font(.caption.weight(.semibold))
                                        .foregroundStyle(theme.accent)
                                        .opacity(isSelected ? 1 : 0)
                                }
                                .padding(.horizontal, 8)
                                .padding(.vertical, 5)
                                .frame(maxWidth: .infinity, alignment: .leading)
                                .background(
                                    RoundedRectangle(cornerRadius: 6, style: .continuous)
                                        .fill(isSelected ? theme.accentSoft : (isHovered ? theme.sidebarHoverFill : Color.clear))
                                )
                                .contentShape(Rectangle())
                            }
                            .buttonStyle(.plain)
                            .onHover { over in
                                hoveredName = over ? choice.name : (hoveredName == choice.name ? nil : hoveredName)
                            }
                        }
                    }
                    .padding(6)
                }
            }

            if let onChooseFile {
                ThemedHairline()
                Button {
                    onChooseFile()
                } label: {
                    HStack(spacing: 6) {
                        Image(systemName: "doc.badge.plus")
                            .font(.callout)
                        Text("Choose Theme File\u{2026}")
                            .font(.callout.weight(.medium))
                        Spacer()
                    }
                    .foregroundStyle(theme.accent)
                    .padding(.horizontal, 12)
                    .padding(.vertical, 9)
                    .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
            }
        }
        .frame(width: 310, height: 360)
        .background(theme.cardBackground)
        .onAppear {
            catalog.loadCatalogLazily(for: choices)
            searchFocused = true
        }
    }
}

// MARK: - Live Terminal Palette Preview Banner

/// Compact terminal-palette preview banner shown inside Settings › Appearance › Theme
/// and reused cleanly across theme states.
struct AppearanceThemeBanner: View {
    let activeTheme: Theme
    @Environment(\.settingsTheme) private var theme

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack(spacing: 8) {
                HStack(spacing: 5) {
                    Circle().fill(Color(red: 0.93, green: 0.42, blue: 0.37)).frame(width: 8, height: 8)
                    Circle().fill(Color(red: 0.96, green: 0.75, blue: 0.31)).frame(width: 8, height: 8)
                    Circle().fill(Color(red: 0.38, green: 0.78, blue: 0.39)).frame(width: 8, height: 8)
                }
                Text(activeTheme.name)
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(rgbColor(activeTheme.foreground).opacity(0.85))
                    .lineLimit(1)
                Spacer()
                Text(activeTheme.isDark ? "Dark" : "Light")
                    .font(.caption2.weight(.medium))
                    .foregroundStyle(rgbColor(activeTheme.foreground).opacity(0.7))
                    .padding(.horizontal, 6)
                    .padding(.vertical, 1.5)
                    .background(rgbColor(activeTheme.foreground).opacity(0.1), in: Capsule())
            }

            HStack(spacing: 6) {
                Text("~/dev/thurm")
                    .foregroundStyle(paletteColor(4))
                Text("main")
                    .foregroundStyle(paletteColor(2))
                Text("cargo test")
                    .foregroundStyle(rgbColor(activeTheme.foreground))
                Text("pass")
                    .padding(.horizontal, 4)
                    .background(rgbColor(activeTheme.selectionBackground), in: RoundedRectangle(cornerRadius: 3))
                    .foregroundStyle(rgbColor(activeTheme.selectionForeground))
                Text(" ")
                    .padding(.horizontal, 2)
                    .background(rgbColor(activeTheme.cursor))
                    .foregroundStyle(rgbColor(activeTheme.cursorText))
            }
            .font(.system(size: 12, weight: .regular, design: .monospaced))
            .lineLimit(1)

            HStack(spacing: 4) {
                ForEach(0..<8, id: \.self) { index in
                    RoundedRectangle(cornerRadius: 3, style: .continuous)
                        .fill(paletteColor(index))
                        .frame(height: 8)
                        .overlay(
                            RoundedRectangle(cornerRadius: 3, style: .continuous)
                                .strokeBorder(rgbColor(activeTheme.foreground).opacity(0.12), lineWidth: 0.5)
                        )
                }
            }
        }
        .padding(12)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(
            RoundedRectangle(cornerRadius: 9, style: .continuous)
                .fill(rgbColor(activeTheme.background))
        )
        .overlay(
            RoundedRectangle(cornerRadius: 9, style: .continuous)
                .strokeBorder(theme.cardBorder, lineWidth: 1)
        )
    }

    private func rgbColor(_ rgb: UInt32) -> Color {
        Color(
            theme.displayP3 ? .displayP3 : .sRGB,
            red: Double((rgb >> 16) & 0xFF) / 255.0,
            green: Double((rgb >> 8) & 0xFF) / 255.0,
            blue: Double(rgb & 0xFF) / 255.0
        )
    }

    private func paletteColor(_ slot: Int) -> Color {
        let fallback = Theme.fallback.palette.indices.contains(slot) ? Theme.fallback.palette[slot] : activeTheme.foreground
        let rgb = activeTheme.palette.indices.contains(slot) ? activeTheme.palette[slot] : fallback
        return rgbColor(rgb)
    }
}
