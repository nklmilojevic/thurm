import AppKit
import SwiftUI

// MARK: - Window Drag Region

/// Transparent AppKit region allowing window dragging from empty header/titlebar bands
/// under `.fullSizeContentView` without hijacking clicks on controls above it.
struct WindowDragArea: NSViewRepresentable {
    func makeNSView(context: Context) -> NSView {
        DragView()
    }

    func updateNSView(_ nsView: NSView, context: Context) {}

    final class DragView: NSView {
        var doubleClickHandler: @MainActor (NSWindow) -> Void = { window in
            TitlebarDoubleClick.current.perform(on: window)
        }

        override var mouseDownCanMoveWindow: Bool { true }

        override func mouseDown(with event: NSEvent) {
            guard let window else { return }
            if event.clickCount == 2 {
                doubleClickHandler(window)
                return
            }
            window.performDrag(with: event)
        }
    }
}

// MARK: - Shared Themed Card & Control Primitives

/// Rounded card container styled from `@Environment(\.settingsTheme)`.
struct SettingsCard<Content: View>: View {
    @Environment(\.settingsTheme) private var theme
    private let padding: CGFloat
    private let content: Content

    init(padding: CGFloat = 0, @ViewBuilder content: () -> Content) {
        self.padding = padding
        self.content = content()
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            content
        }
        .padding(padding)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(
            RoundedRectangle(cornerRadius: 11, style: .continuous)
                .fill(theme.cardBackground)
        )
        .overlay(
            RoundedRectangle(cornerRadius: 11, style: .continuous)
                .strokeBorder(theme.cardBorder, lineWidth: theme.borderWidth)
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

/// Native borderless inline pop-up button with subtle hover pill and up/down chevron.
struct ThemedPopupPicker<MenuContent: View>: View {
    let title: String
    var isMuted: Bool = false
    var accessibilityLabel: String? = nil
    private let menuContent: MenuContent

    @Environment(\.settingsTheme) private var theme
    @Environment(\.isEnabled) private var isEnabled
    @State private var isHovered = false

    init(
        title: String,
        isMuted: Bool = false,
        accessibilityLabel: String? = nil,
        @ViewBuilder menuContent: () -> MenuContent
    ) {
        self.title = title
        self.isMuted = isMuted
        self.accessibilityLabel = accessibilityLabel
        self.menuContent = menuContent()
    }

    var body: some View {
        Group {
            if let accessibilityLabel {
                menu
                    .accessibilityLabel(accessibilityLabel)
                    .accessibilityValue(title)
            } else {
                menu
            }
        }
    }

    private var menu: some View {
        Menu {
            menuContent
        } label: {
            HStack(spacing: 5) {
                Text(title)
                    .font(theme.font(size: 13))
                    .foregroundStyle(textColor)
                    .lineLimit(1)
                    .truncationMode(.tail)
                Image(systemName: "chevron.up.chevron.down")
                    .font(.system(size: 10, weight: .semibold))
                    .foregroundStyle(isEnabled ? theme.secondaryText : theme.tertiaryText)
            }
            .padding(.horizontal, 8)
            .padding(.vertical, 4)
            .background(
                RoundedRectangle(cornerRadius: 6, style: .continuous)
                    .fill(isHovered && isEnabled ? theme.controlFill : Color.clear)
            )
            .contentShape(RoundedRectangle(cornerRadius: 6, style: .continuous))
            .frame(maxWidth: 220, alignment: .trailing)
        }
        .menuStyle(.button)
        .buttonStyle(.plain)
        .menuIndicator(.hidden)
        .fixedSize()
        .onHover { isHovered = $0 }
    }

    private var textColor: Color {
        if !isEnabled { return theme.tertiaryText }
        return isMuted ? theme.secondaryText : theme.primaryText
    }
}

/// Sleek native capsule segmented pill control for compact 2–3 option enums.
struct ThemedSegmentedControl: View {
    let choices: [SettingSegmentedChoice]
    let selectedValue: String
    let onSelect: (String) -> Void

    @Environment(\.settingsTheme) private var theme
    @Environment(\.isEnabled) private var isEnabled
    @State private var hoveredValue: String?
    @MainActor
    private static var symbolCache: [String: Bool] = [:]

    private static func hasSymbol(_ name: String) -> Bool {
        if let cached = symbolCache[name] { return cached }
        let exists = NSImage(systemSymbolName: name, accessibilityDescription: nil) != nil
        symbolCache[name] = exists
        return exists
    }

    var body: some View {
        HStack(spacing: 2) {
            ForEach(choices) { choice in
                let isSelected = choice.value == selectedValue
                let isHovered = hoveredValue == choice.value
                Button {
                    if choice.value != selectedValue {
                        onSelect(choice.value)
                    }
                } label: {
                    HStack(spacing: 4) {
                        if let symbol = choice.symbol, Self.hasSymbol(symbol) {
                            Image(systemName: symbol)
                                .font(.system(size: 10.5, weight: .medium))
                        }
                        Text(choice.label)
                            .font(theme.font(size: 12, weight: isSelected ? .medium : .regular))
                            .lineLimit(1)
                    }
                    .foregroundStyle(isSelected ? theme.segmentedSelectedText : (isHovered ? theme.primaryText : theme.segmentedInactiveText))
                    .padding(.horizontal, 8)
                    .padding(.vertical, 3.5)
                    .background(
                        Capsule()
                            .fill(isSelected ? theme.segmentedSelectedFill : (isHovered ? theme.sidebarHoverFill : Color.clear))
                    )
                    .overlay(
                        Capsule()
                            .strokeBorder(isSelected ? theme.segmentedSelectedStroke : Color.clear, lineWidth: theme.borderWidth)
                    )
                    .contentShape(Capsule())
                }
                .buttonStyle(.plain)
                .accessibilityLabel(choice.label)
                .accessibilityAddTraits(isSelected ? .isSelected : [])
                .onHover { over in
                    hoveredValue = over ? choice.value : (hoveredValue == choice.value ? nil : hoveredValue)
                }
            }
        }
        .padding(2.5)
        .background(
            Capsule()
                .fill(theme.segmentedTrackFill)
        )
        .overlay(
            Capsule()
                .strokeBorder(theme.cardBorder, lineWidth: 0.5)
        )
        .fixedSize()
        .opacity(isEnabled ? 1 : 0.5)
    }
}

/// Calm capsule button style for secondary actions ("Add Host…", "Pair iPhone…", etc.).
struct ThemedPillButtonStyle: ButtonStyle {
    enum Variant { case secondary, prominent }

    var variant: Variant = .secondary
    @Environment(\.settingsTheme) private var theme
    @Environment(\.isEnabled) private var isEnabled

    func makeBody(configuration: Configuration) -> some View {
        configuration.label
            .font(.system(size: 12.5, weight: .medium))
            .padding(.horizontal, 12)
            .padding(.vertical, 5)
            .foregroundStyle(variant == .prominent ? theme.accentText : theme.primaryText)
            .background(
                Capsule()
                    .fill(backgroundColor(pressed: configuration.isPressed))
            )
            .overlay(
                Capsule()
                    .strokeBorder(variant == .prominent ? Color.clear : theme.cardBorder, lineWidth: 0.75)
            )
            .opacity(isEnabled ? 1 : 0.5)
    }

    private func backgroundColor(pressed: Bool) -> Color {
        switch variant {
        case .secondary:
            return pressed ? theme.controlHoverFill : theme.controlFill
        case .prominent:
            return pressed ? theme.accent.opacity(0.84) : theme.accent
        }
    }
}

/// Native macOS-style squircle sidebar icon (22x22, 5.5pt continuous corner radius) with
/// subtle top-to-bottom shading gradient and crisp white SF Symbol.
struct SidebarSquircleIcon: View {
    let sectionID: String
    let symbol: String

    private var palette: (top: Color, bottom: Color) {
        Self.colors(for: sectionID)
    }

    var body: some View {
        ZStack {
            RoundedRectangle(cornerRadius: 5.5, style: .continuous)
                .fill(
                    LinearGradient(
                        colors: [palette.top, palette.bottom],
                        startPoint: .top,
                        endPoint: .bottom
                    )
                )
            RoundedRectangle(cornerRadius: 5.5, style: .continuous)
                .strokeBorder(Color.white.opacity(0.18), lineWidth: 0.5)
            Image(systemName: symbol)
                .font(.system(size: 11.5, weight: .semibold))
                .foregroundStyle(.white)
        }
        .frame(width: 22, height: 22)
    }

    private static func colors(for sectionID: String) -> (top: Color, bottom: Color) {
        switch sectionID {
        case "appearance":
            return (Color(red: 0.56, green: 0.36, blue: 0.96), Color(red: 0.42, green: 0.22, blue: 0.86))
        case "font":
            return (Color(red: 0.24, green: 0.53, blue: 0.96), Color(red: 0.13, green: 0.36, blue: 0.84))
        case "window":
            return (Color(red: 0.44, green: 0.50, blue: 0.58), Color(red: 0.31, green: 0.37, blue: 0.45))
        case "terminal":
            return (Color(red: 0.16, green: 0.64, blue: 0.36), Color(red: 0.09, green: 0.47, blue: 0.25))
        case "keys":
            return (Color(red: 0.46, green: 0.49, blue: 0.55), Color(red: 0.33, green: 0.36, blue: 0.42))
        case "quick_terminal":
            return (Color(red: 0.06, green: 0.52, blue: 0.80), Color(red: 0.03, green: 0.39, blue: 0.66))
        case "notifications":
            return (Color(red: 0.92, green: 0.33, blue: 0.26), Color(red: 0.78, green: 0.16, blue: 0.14))
        case "session":
            return (Color(red: 0.05, green: 0.56, blue: 0.52), Color(red: 0.03, green: 0.42, blue: 0.39))
        case "agents":
            return (Color(red: 0.92, green: 0.30, blue: 0.60), Color(red: 0.74, green: 0.13, blue: 0.42))
        case "programs":
            return (Color(red: 0.86, green: 0.40, blue: 0.07), Color(red: 0.72, green: 0.28, blue: 0.04))
        case "ai":
            return (Color(red: 0.68, green: 0.36, blue: 0.96), Color(red: 0.41, green: 0.37, blue: 0.92))
        case "plugins":
            return (Color(red: 0.51, green: 0.28, blue: 0.92), Color(red: 0.36, green: 0.16, blue: 0.74))
        case "remotes":
            return (Color(red: 0.40, green: 0.42, blue: 0.94), Color(red: 0.27, green: 0.25, blue: 0.78))
        case "security":
            return (Color(red: 0.18, green: 0.46, blue: 0.92), Color(red: 0.12, green: 0.30, blue: 0.74))
        case "updates":
            return (Color(red: 0.08, green: 0.56, blue: 0.84), Color(red: 0.04, green: 0.40, blue: 0.66))
        default:
            return (Color(red: 0.47, green: 0.50, blue: 0.56), Color(red: 0.34, green: 0.37, blue: 0.43))
        }
    }
}

struct ThemedInputField: View {
    let placeholder: String
    @Binding var text: String
    var alignment: TextAlignment = .leading
    var width: CGFloat? = nil
    var accessibilityLabel: String? = nil
    var onSubmitAction: (() -> Void)? = nil
    @Environment(\.settingsTheme) private var theme
    @FocusState private var isFocused: Bool

    var body: some View {
        let label = accessibilityLabel ?? placeholder
        TextField(label, text: $text, prompt: Text(placeholder).foregroundStyle(theme.tertiaryText))
            .textFieldStyle(.plain)
            .multilineTextAlignment(alignment)
            .foregroundStyle(theme.primaryText)
            .accessibilityLabel(label)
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
    var maxWidth: CGFloat = 240
    var accessibilityLabel: String? = nil

    @Environment(\.settingsTheme) private var theme
    @ObservedObject private var catalog = ThemeCatalog.shared
    @State private var isPresented = false
    @State private var isHovered = false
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
        Group {
            if let accessibilityLabel {
                pickerButton
                    .accessibilityLabel(accessibilityLabel)
                    .accessibilityValue(displayTitle)
            } else {
                pickerButton
            }
        }
        .frame(maxWidth: maxWidth, alignment: .trailing)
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

    private var pickerButton: some View {
        Button {
            catalog.loadCatalogLazily(for: choices)
            searchText = ""
            isPresented = true
        } label: {
            HStack(spacing: 7) {
                ThemeSwatchDots(
                    swatch: catalog.swatch(for: currentName),
                    fallbackDark: currentChoice?.dark ?? theme.isDark
                )
                Text(displayTitle)
                    .font(theme.font(size: 13))
                    .foregroundStyle(theme.primaryText)
                    .lineLimit(1)
                    .truncationMode(.tail)
                Image(systemName: "chevron.up.chevron.down")
                    .font(.system(size: 10, weight: .semibold))
                    .foregroundStyle(theme.secondaryText)
            }
            .padding(.horizontal, 8)
            .padding(.vertical, 4)
            .background(
                RoundedRectangle(cornerRadius: 6, style: .continuous)
                    .fill(isHovered ? theme.controlFill : Color.clear)
            )
            .overlay(
                RoundedRectangle(cornerRadius: 6, style: .continuous)
                    .strokeBorder(isHovered ? theme.cardBorder : Color.clear, lineWidth: theme.borderWidth)
            )
            .contentShape(RoundedRectangle(cornerRadius: 6, style: .continuous))
            .onHover { isHovered = $0 }
        }
        .buttonStyle(.plain)
    }
}

/// Cached filtered result for `ThemePickerPopover` so pointer hover never re-runs filtering.
struct ThemePickerFilterCache {
    struct ChoiceStamp: Equatable {
        let name: String
        let dark: Bool
        let own: Bool
    }

    struct Key: Equatable {
        let currentName: String
        let query: String
        let choices: [ChoiceStamp]

        init(choices: [ThemeChoice], current: String, query: String) {
            self.currentName = current
            self.query = query
            self.choices = choices.map { ChoiceStamp(name: $0.name, dark: $0.dark, own: $0.own) }
        }
    }

    private(set) var key: Key
    private(set) var filtered: [ThemeChoice]
    private(set) var evaluationCount: Int

    init(choices: [ThemeChoice], current: String, query: String) {
        let initialKey = Key(choices: choices, current: current, query: query)
        self.key = initialKey
        self.filtered = ThemeCatalog.filterChoices(choices, current: current, query: query)
        self.evaluationCount = 1
    }

    mutating func updateIfNeeded(choices: [ThemeChoice], current: String, query: String) {
        let nextKey = Key(choices: choices, current: current, query: query)
        guard nextKey != key else { return }
        key = nextKey
        filtered = ThemeCatalog.filterChoices(choices, current: current, query: query)
        evaluationCount += 1
    }
}

@MainActor
private struct ThemeChoiceRow: View {
    let choice: ThemeChoice
    let isSelected: Bool
    let swatch: ThemeCatalog.Swatch?
    let onSelect: () -> Void

    @Environment(\.settingsTheme) private var theme
    @State private var isHovered = false

    private var label: String {
        choice.name.contains("/")
            ? URL(fileURLWithPath: choice.name).deletingPathExtension().lastPathComponent
            : choice.name
    }

    var body: some View {
        Button {
            onSelect()
        } label: {
            HStack(spacing: 8) {
                ThemeSwatchDots(
                    swatch: swatch,
                    fallbackDark: choice.dark
                )
                Text(label)
                    .font(.callout.weight(theme.fontWeight(isSelected ? .semibold : .regular)))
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
        .accessibilityLabel(label)
        .accessibilityAddTraits(isSelected ? .isSelected : [])
        .onHover { isHovered = $0 }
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
    @State private var filterCache: ThemePickerFilterCache

    init(
        currentName: String,
        choices: [ThemeChoice],
        searchText: Binding<String>,
        onSelect: @escaping (String) -> Void,
        onChooseFile: (() -> Void)?
    ) {
        self.currentName = currentName
        self.choices = choices
        self._searchText = searchText
        self.onSelect = onSelect
        self.onChooseFile = onChooseFile
        self._filterCache = State(initialValue: ThemePickerFilterCache(
            choices: choices,
            current: currentName,
            query: searchText.wrappedValue
        ))
    }

    private var filterKey: ThemePickerFilterCache.Key {
        ThemePickerFilterCache.Key(choices: choices, current: currentName, query: searchText)
    }

    var body: some View {
        let filtered = filterCache.filtered
        VStack(spacing: 0) {
            HStack(spacing: 7) {
                Image(systemName: "magnifyingglass")
                    .font(.caption)
                    .foregroundStyle(theme.secondaryText)
                TextField(
                    "Search themes",
                    text: $searchText,
                    prompt: Text("Search \(choices.count) themes\u{2026}").foregroundStyle(theme.tertiaryText)
                )
                .textFieldStyle(.plain)
                .font(.callout)
                .foregroundStyle(theme.primaryText)
                .accessibilityLabel("Search themes")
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
                    .accessibilityLabel("Clear search")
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
                            ThemeChoiceRow(
                                choice: choice,
                                isSelected: choice.name == currentName,
                                swatch: catalog.swatch(for: choice.name),
                                onSelect: { onSelect(choice.name) }
                            )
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
            filterCache.updateIfNeeded(choices: choices, current: currentName, query: searchText)
            searchFocused = true
        }
        .onChange(of: filterKey) { _, _ in
            filterCache.updateIfNeeded(choices: choices, current: currentName, query: searchText)
        }
    }
}

// MARK: - Live Terminal Palette Preview Banner

/// Compact terminal-palette preview banner shown inside Settings › Appearance › Theme
/// and reused cleanly across theme states.
struct AppearanceThemeBanner: View {
    let activeTheme: Theme
    var onCustomize: (() -> Void)? = nil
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
                    .foregroundStyle(rgbColor(activeTheme.foreground).opacity(0.88))
                    .lineLimit(1)
                Text(activeTheme.isDark ? "Dark" : "Light")
                    .font(.caption2.weight(.medium))
                    .foregroundStyle(rgbColor(activeTheme.foreground).opacity(0.7))
                    .padding(.horizontal, 6)
                    .padding(.vertical, 1.5)
                    .background(rgbColor(activeTheme.foreground).opacity(0.1), in: Capsule())
                Spacer()
                if let onCustomize {
                    Button {
                        onCustomize()
                    } label: {
                        HStack(spacing: 4) {
                            Image(systemName: "slider.horizontal.3")
                                .font(.system(size: 10.5, weight: .medium))
                            Text("Customize\u{2026}")
                                .font(.caption.weight(.medium))
                        }
                        .foregroundStyle(rgbColor(activeTheme.foreground).opacity(0.92))
                        .padding(.horizontal, 9)
                        .padding(.vertical, 3.5)
                        .background(rgbColor(activeTheme.foreground).opacity(0.13), in: Capsule())
                        .overlay(
                            Capsule()
                                .strokeBorder(rgbColor(activeTheme.foreground).opacity(0.20), lineWidth: 0.75)
                        )
                    }
                    .buttonStyle(.plain)
                    .help("Customize palette, cursor, and selection colors live")
                }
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
