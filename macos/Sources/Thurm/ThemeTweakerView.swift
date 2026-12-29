import AppKit
import Observation
import SwiftUI

/// Color slots editable in the in-app live Theme Tweaker.
enum ThemeColorSlot: Hashable, Identifiable {
    case background
    case foreground
    case cursor
    case cursorText
    case selectionBackground
    case selectionForeground
    case ansi(Int)

    var id: String {
        switch self {
        case .background: return "background"
        case .foreground: return "foreground"
        case .cursor: return "cursor"
        case .cursorText: return "cursor_text"
        case .selectionBackground: return "selection_background"
        case .selectionForeground: return "selection_foreground"
        case .ansi(let index): return "ansi_\(index)"
        }
    }

    var label: String {
        switch self {
        case .background: return "Background"
        case .foreground: return "Foreground"
        case .cursor: return "Cursor"
        case .cursorText: return "Cursor Text"
        case .selectionBackground: return "Selection"
        case .selectionForeground: return "Selection Text"
        case .ansi(let index):
            return Self.ansiNames.indices.contains(index) ? Self.ansiNames[index] : "ANSI \(index)"
        }
    }

    static let coreSlots: [ThemeColorSlot] = [
        .background, .foreground, .cursor, .cursorText, .selectionBackground, .selectionForeground,
    ]

    private static let ansiNames = [
        "Black", "Red", "Green", "Yellow", "Blue", "Magenta", "Cyan", "White",
        "Bright Black", "Bright Red", "Bright Green", "Bright Yellow",
        "Bright Blue", "Bright Magenta", "Bright Cyan", "Bright White",
    ]
}

/// Pure view-model for `ThemeTweakerView`: manages live draft edits, bounded undo history,
/// base theme reset, and strict custom theme name validation before disk persistence.
@MainActor
@Observable
final class ThemeTweakerModel {
    static let maxUndoDepth = 64
    static let maxThemeNameLength = 64

    struct Snapshot: Equatable {
        let draft: Theme
        let baseTheme: Theme
    }

    private(set) var draft: Theme
    private(set) var baseTheme: Theme
    var customName: String
    private(set) var undoStack: [Snapshot] = []
    var errorMessage: String?

    @ObservationIgnored private let onPreview: (Theme?) -> Void
    @ObservationIgnored private let onSave: (Theme) -> String?
    @ObservationIgnored private let onCompleteSave: () -> Void
    @ObservationIgnored private var savedOrClosed = false
    @ObservationIgnored private var lastEditSlot: ThemeColorSlot?
    @ObservationIgnored private var lastEditTime: Date = .distantPast
    static let undoCoalesceWindow: TimeInterval = 0.5

    init(
        baseTheme: Theme,
        suggestedName: String? = nil,
        onPreview: @escaping (Theme?) -> Void,
        onSave: @escaping (Theme) -> String?,
        onCompleteSave: @escaping () -> Void = {}
    ) {
        let normalizedBase = Self.normalizedTheme(baseTheme)
        self.baseTheme = normalizedBase
        self.draft = normalizedBase
        let initialName = suggestedName ?? "\(normalizedBase.name)-custom"
        self.customName = Self.validateThemeName(initialName) == nil ? initialName : "custom-theme"
        self.onPreview = onPreview
        self.onSave = onSave
        self.onCompleteSave = onCompleteSave
    }

    var canUndo: Bool { !undoStack.isEmpty }
    var canReset: Bool { draft != baseTheme }

    /// Normalizes the 16-entry ANSI palette so slot reads/writes are always in bounds.
    static func normalizedTheme(_ theme: Theme) -> Theme {
        var copy = theme
        let fallbackPalette = Theme.fallback.palette
        if copy.palette.count < 16 {
            for idx in copy.palette.count..<16 {
                let fallback = idx < fallbackPalette.count ? fallbackPalette[idx] : 0x888888
                copy.palette.append(fallback)
            }
        } else if copy.palette.count > 16 {
            copy.palette = Array(copy.palette.prefix(16))
        }
        return copy
    }

    /// Strict validation mirroring `thurm_config::themes::validate_custom_theme_name`.
    static func validateThemeName(_ raw: String) -> String? {
        let name = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        if name.isEmpty {
            return "Enter a theme name."
        }
        if name.count > maxThemeNameLength {
            return "Theme name must be at most \(maxThemeNameLength) characters."
        }
        if name.hasPrefix(".") {
            return "Theme name cannot start with a dot ('.')."
        }
        if name.contains("..") {
            return "Theme name cannot contain '..'."
        }
        if name.contains("/") || name.contains("\\") {
            return "Theme name cannot contain path separators."
        }
        for scalar in name.unicodeScalars {
            let v = scalar.value
            let allowed = (0x41...0x5A).contains(v)
                || (0x61...0x7A).contains(v)
                || (0x30...0x39).contains(v)
                || v == 0x20 || v == 0x2D || v == 0x5F || v == 0x2E
            if !allowed {
                return "Theme name may only use letters, digits, spaces, '.', '-', and '_'."
            }
        }
        return nil
    }

    func rgb(for slot: ThemeColorSlot) -> UInt32 {
        switch slot {
        case .background: return draft.background
        case .foreground: return draft.foreground
        case .cursor: return draft.cursor
        case .cursorText: return draft.cursorText
        case .selectionBackground: return draft.selectionBackground
        case .selectionForeground: return draft.selectionForeground
        case .ansi(let index):
            return draft.palette.indices.contains(index) ? draft.palette[index] : 0x888888
        }
    }

    func hex(for slot: ThemeColorSlot) -> String {
        let value = rgb(for: slot)
        return String(format: "#%06x", value & 0xFFFFFF)
    }

    func setRGB(_ value: UInt32, for slot: ThemeColorSlot, now: Date = Date()) {
        let masked = value & 0xFFFFFF
        guard rgb(for: slot) != masked else { return }
        let shouldCoalesce = lastEditSlot == slot
            && now.timeIntervalSince(lastEditTime) <= Self.undoCoalesceWindow
        if !shouldCoalesce {
            pushUndoSnapshot()
        }
        lastEditSlot = slot
        lastEditTime = now
        switch slot {
        case .background: draft.background = masked
        case .foreground: draft.foreground = masked
        case .cursor: draft.cursor = masked
        case .cursorText: draft.cursorText = masked
        case .selectionBackground: draft.selectionBackground = masked
        case .selectionForeground: draft.selectionForeground = masked
        case .ansi(let index):
            if draft.palette.indices.contains(index) {
                draft.palette[index] = masked
            }
        }
        errorMessage = nil
        onPreview(draft)
    }

    func loadBaseTheme(_ theme: Theme) {
        let normalized = Self.normalizedTheme(theme)
        pushUndoSnapshot()
        lastEditSlot = nil
        baseTheme = normalized
        draft = normalized
        errorMessage = nil
        onPreview(draft)
    }

    func undo() {
        guard let previous = undoStack.popLast() else { return }
        lastEditSlot = nil
        baseTheme = previous.baseTheme
        draft = previous.draft
        errorMessage = nil
        onPreview(draft)
    }

    func resetToBase() {
        guard draft != baseTheme else { return }
        pushUndoSnapshot()
        lastEditSlot = nil
        draft = baseTheme
        errorMessage = nil
        onPreview(draft)
    }

    @discardableResult
    func saveCustomTheme() -> Bool {
        if let validationError = Self.validateThemeName(customName) {
            errorMessage = validationError
            return false
        }
        let trimmed = customName.trimmingCharacters(in: .whitespacesAndNewlines)
        var savedTheme = draft
        savedTheme.name = trimmed
        if let err = onSave(savedTheme) {
            errorMessage = err
            return false
        }
        errorMessage = nil
        savedOrClosed = true
        onCompleteSave()
        return true
    }

    func cancelIfNeeded() {
        guard !savedOrClosed else { return }
        savedOrClosed = true
        onPreview(nil)
    }

    private func pushUndoSnapshot() {
        let snapshot = Snapshot(draft: draft, baseTheme: baseTheme)
        if undoStack.count >= Self.maxUndoDepth {
            undoStack.removeFirst(undoStack.count - Self.maxUndoDepth + 1)
        }
        undoStack.append(snapshot)
    }
}

/// Interactive live Theme Tweaker sheet / window content.
@MainActor
struct ThemeTweakerView: View {
    @Bindable var model: ThemeTweakerModel
    let availableThemes: [ThemeChoice]
    let onSelectBaseThemeName: (String) -> Theme?
    let onDismiss: () -> Void
    @Environment(\.settingsTheme) private var theme

    init(
        model: ThemeTweakerModel,
        availableThemes: [ThemeChoice],
        onSelectBaseThemeName: @escaping (String) -> Theme?,
        onDismiss: @escaping () -> Void
    ) {
        self.model = model
        self.availableThemes = availableThemes
        self.onSelectBaseThemeName = onSelectBaseThemeName
        self.onDismiss = onDismiss
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            headerBar
                .padding(.top, 22)
            ThemePreviewSample(theme: model.draft)
            ScrollView {
                VStack(alignment: .leading, spacing: 18) {
                    coreColorsSection
                    ansiPaletteSection
                }
                .padding(.vertical, 2)
            }
            if let errorMessage = model.errorMessage {
                Text(errorMessage)
                    .font(.caption)
                    .foregroundStyle(theme.danger)
            }
            footerBar
        }
        .padding(.horizontal, 18)
        .padding(.bottom, 18)
        .padding(.top, 14)
        .frame(minWidth: 560, minHeight: 540)
        .background(alignment: .top) {
            WindowDragArea()
                .frame(height: 36)
        }
        .background(theme.windowBackground)
        .foregroundStyle(theme.primaryText)
        .ignoresSafeArea(.container, edges: .top)
        .onDisappear {
            model.cancelIfNeeded()
        }
    }

    private var headerBar: some View {
        HStack(spacing: 12) {
            VStack(alignment: .leading, spacing: 2) {
                Text("Customize Theme")
                    .font(.system(size: 16, weight: .semibold))
                    .foregroundStyle(theme.primaryText)
                Text("Live changes preview across open panes without writing to disk until saved.")
                    .font(.system(size: 11.5))
                    .foregroundStyle(theme.secondaryText)
            }
            Spacer()
            if !availableThemes.isEmpty {
                let currentBaseName = model.baseTheme.name
                ThemePickerButton(
                    currentName: currentBaseName,
                    choices: availableThemes,
                    onSelect: { newName in
                        guard newName != model.baseTheme.name else { return }
                        if let loaded = onSelectBaseThemeName(newName) {
                            model.loadBaseTheme(loaded)
                        }
                    },
                    maxWidth: 220
                )
            }
        }
    }

    private var coreColorsSection: some View {
        VStack(alignment: .leading, spacing: 6) {
            Text("Core Colors")
                .font(.system(size: 13, weight: .semibold))
                .foregroundStyle(theme.primaryText)
                .padding(.leading, 4)
            SettingsCard(padding: 12) {
                LazyVGrid(columns: [GridItem(.flexible()), GridItem(.flexible())], spacing: 10) {
                    ForEach(ThemeColorSlot.coreSlots) { slot in
                        slotRow(slot)
                    }
                }
            }
        }
    }

    private var ansiPaletteSection: some View {
        VStack(alignment: .leading, spacing: 6) {
            Text("ANSI Palette (0\u{2013}15)")
                .font(.system(size: 13, weight: .semibold))
                .foregroundStyle(theme.primaryText)
                .padding(.leading, 4)
            SettingsCard(padding: 12) {
                LazyVGrid(columns: [GridItem(.flexible()), GridItem(.flexible())], spacing: 8) {
                    ForEach(0..<16, id: \.self) { idx in
                        slotRow(.ansi(idx))
                    }
                }
            }
        }
    }

    private func slotRow(_ slot: ThemeColorSlot) -> some View {
        HStack(spacing: 8) {
            ColorPicker(slot.label, selection: binding(for: slot), supportsOpacity: false)
                .labelsHidden()
                .accessibilityLabel(slot.label)
            VStack(alignment: .leading, spacing: 1) {
                Text(slot.label)
                    .font(.callout)
                    .foregroundStyle(theme.primaryText)
                    .lineLimit(1)
                Text(model.hex(for: slot))
                    .font(.caption2.monospaced())
                    .foregroundStyle(theme.secondaryText)
            }
            Spacer(minLength: 0)
        }
        .padding(.horizontal, 8)
        .padding(.vertical, 5)
        .background(theme.controlFill, in: RoundedRectangle(cornerRadius: 7, style: .continuous))
        .overlay(
            RoundedRectangle(cornerRadius: 7, style: .continuous)
                .strokeBorder(theme.cardBorder, lineWidth: 0.75)
        )
    }

    private var footerBar: some View {
        HStack(spacing: 10) {
            Button("Undo") { model.undo() }
                .buttonStyle(ThemedActionButtonStyle(variant: .secondary))
                .disabled(!model.canUndo)
            Button("Reset to Base") { model.resetToBase() }
                .buttonStyle(ThemedActionButtonStyle(variant: .secondary))
                .disabled(!model.canReset)
            Spacer()
            ThemedInputField(
                placeholder: "Custom theme name",
                text: $model.customName,
                width: 170,
                onSubmitAction: {
                    if model.saveCustomTheme() {
                        onDismiss()
                    }
                }
            )
            Button("Cancel") {
                model.cancelIfNeeded()
                onDismiss()
            }
            .buttonStyle(ThemedActionButtonStyle(variant: .secondary))
            .keyboardShortcut(.cancelAction)
            Button("Save as Custom Theme") {
                if model.saveCustomTheme() {
                    onDismiss()
                }
            }
            .buttonStyle(ThemedActionButtonStyle(variant: .prominent))
            .keyboardShortcut(.defaultAction)
        }
    }

    private func binding(for slot: ThemeColorSlot) -> Binding<Color> {
        let displayP3 = theme.displayP3
        return Binding(
            get: { Self.colorFromHex(model.rgb(for: slot), displayP3: displayP3) },
            set: { newColor in
                guard let rgb = Self.rgbFromColor(newColor, displayP3: displayP3) else { return }
                model.setRGB(rgb, for: slot)
            }
        )
    }

    static func colorFromHex(_ rgb: UInt32, displayP3: Bool) -> Color {
        Color(
            displayP3 ? .displayP3 : .sRGB,
            red: Double((rgb >> 16) & 0xFF) / 255.0,
            green: Double((rgb >> 8) & 0xFF) / 255.0,
            blue: Double(rgb & 0xFF) / 255.0
        )
    }

    static func rgbFromColor(_ color: Color, displayP3: Bool) -> UInt32? {
        let space: NSColorSpace = displayP3 ? .displayP3 : .sRGB
        guard let converted = NSColor(color).usingColorSpace(space) else { return nil }
        let r = UInt32(max(0, min(255, round(converted.redComponent * 255))))
        let g = UInt32(max(0, min(255, round(converted.greenComponent * 255))))
        let b = UInt32(max(0, min(255, round(converted.blueComponent * 255))))
        return (r << 16) | (g << 8) | b
    }
}

/// Compact live terminal sample card reflecting draft background, foreground, cursor, selection, and ANSI swatches.
private struct ThemePreviewSample: View {
    let theme: Theme
    @Environment(\.settingsTheme) private var settingsTheme

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack(spacing: 6) {
                Text("~/thurm")
                    .foregroundStyle(color(slot: 4))
                Text("git:(main)")
                    .foregroundStyle(color(slot: 2))
                Text("echo \"preview\"")
                    .foregroundStyle(color(theme.foreground))
                Text("selected")
                    .padding(.horizontal, 4)
                    .background(color(theme.selectionBackground))
                    .foregroundStyle(color(theme.selectionForeground))
                Text(" ")
                    .padding(.horizontal, 2)
                    .background(color(theme.cursor))
                    .foregroundStyle(color(theme.cursorText))
            }
            .font(.system(size: 12, weight: .regular, design: .monospaced))
            HStack(spacing: 4) {
                ForEach(0..<16, id: \.self) { index in
                    RoundedRectangle(cornerRadius: 2.5, style: .continuous)
                        .fill(color(slot: index))
                        .frame(height: 10)
                }
            }
        }
        .padding(12)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(color(theme.background), in: RoundedRectangle(cornerRadius: 10, style: .continuous))
        .overlay(
            RoundedRectangle(cornerRadius: 10, style: .continuous)
                .stroke(settingsTheme.cardBorder, lineWidth: 1)
        )
    }

    private func color(_ rgb: UInt32) -> Color {
        Color(
            settingsTheme.displayP3 ? .displayP3 : .sRGB,
            red: Double((rgb >> 16) & 0xFF) / 255.0,
            green: Double((rgb >> 8) & 0xFF) / 255.0,
            blue: Double(rgb & 0xFF) / 255.0
        )
    }

    private func color(slot: Int) -> Color {
        let fallback = Theme.fallback.palette.indices.contains(slot) ? Theme.fallback.palette[slot] : theme.foreground
        let rgb = theme.palette.indices.contains(slot) ? theme.palette[slot] : fallback
        return color(rgb)
    }
}

/// Observes `SettingsThemeBox` so `ThemeTweakerView` updates live when the active theme changes.
@MainActor
struct ThemeTweakerRootView: View {
    let themeBox: SettingsThemeBox
    let model: ThemeTweakerModel
    let availableThemes: [ThemeChoice]
    let onSelectBaseThemeName: (String) -> Theme?
    let onDismiss: () -> Void
    @Environment(\.colorSchemeContrast) private var colorSchemeContrast
    @Environment(\.legibilityWeight) private var legibilityWeight

    static func resolvedTheme(
        base: SettingsTheme,
        colorSchemeContrast: ColorSchemeContrast,
        legibilityWeight: LegibilityWeight?
    ) -> SettingsTheme {
        base.adapted(
            increaseContrast: colorSchemeContrast == .increased,
            boldText: legibilityWeight == .bold
        )
    }

    var body: some View {
        let resolvedTheme = Self.resolvedTheme(
            base: themeBox.theme,
            colorSchemeContrast: colorSchemeContrast,
            legibilityWeight: legibilityWeight
        )
        ThemeTweakerView(
            model: model,
            availableThemes: availableThemes,
            onSelectBaseThemeName: onSelectBaseThemeName,
            onDismiss: onDismiss
        )
        .environment(\.settingsTheme, resolvedTheme)
        .preferredColorScheme(resolvedTheme.colorScheme)
    }
}

/// Hosts the live Theme Tweaker in a dedicated floating/standard window without persisting until Save.
@MainActor
final class ThemeTweakerWindowController: NSObject, NSWindowDelegate {
    static let shared = ThemeTweakerWindowController()

    private var window: NSWindow?
    private var activeModel: ThemeTweakerModel?
    private let themeBox = SettingsThemeBox(theme: SettingsTheme.from(theme: .fallback))

    func applyTheme(_ theme: Theme, displayP3: Bool = false) {
        let resolved = SettingsTheme.from(theme: theme, displayP3: displayP3)
        if themeBox.theme != resolved {
            themeBox.theme = resolved
        }
        resolved.apply(to: window)
    }

    func show() {
        let sm = SessionManager.shared
        applyTheme(sm.config.theme, displayP3: sm.config.displayP3)
        ThemeCatalog.shared.loadSwatches(for: [sm.config.theme.name])
        if let existing = window, existing.isVisible {
            existing.makeKeyAndOrderFront(nil)
            return
        }
        let base = sm.config.theme
        let model = ThemeTweakerModel(
            baseTheme: base,
            onPreview: { [weak sm] draft in
                sm?.previewCustomTheme(draft)
            },
            onSave: { [weak sm] draft in
                sm?.saveAndSelectCustomTheme(draft)
            }
        )
        activeModel = model
        let view = ThemeTweakerRootView(
            themeBox: themeBox,
            model: model,
            availableThemes: sm.config.themes,
            onSelectBaseThemeName: { name in
                guard let json = Core.shared.themeJSON(name),
                      let dict = JSON.decode(json) as? [String: Any] else { return nil }
                return Theme(json: dict)
            },
            onDismiss: { [weak self] in
                self?.close()
            }
        )
        // Relinquish the previous hidden window's autosave registration before creating a new
        // window so AppKit allows the replacement window to own the same frame autosave name.
        if let previous = window {
            previous.delegate = nil
            previous.setFrameAutosaveName("")
            window = nil
        }

        let hosting = NSHostingController(rootView: view)
        hosting.sizingOptions = []
        let win = NSWindow(contentViewController: hosting)
        win.title = "Customize Theme"
        win.styleMask = NSWindow.StyleMask([.titled, .closable, .miniaturizable, .resizable, .fullSizeContentView])
        win.isReleasedWhenClosed = false
        win.titleVisibility = .hidden
        win.titlebarAppearsTransparent = true
        win.titlebarSeparatorStyle = .none
        win.delegate = self
        win.setContentSize(NSSize(width: 600, height: 580))
        win.contentMinSize = NSSize(width: 560, height: 540)
        if !win.setFrameUsingName(Self.frameAutosaveName) { win.center() }
        win.setFrameAutosaveName(Self.frameAutosaveName)
        themeBox.theme.apply(to: win)
        window = win
        win.makeKeyAndOrderFront(nil)
    }

    static let frameAutosaveName = "ThemeTweakerWindow"
    var windowForTesting: NSWindow? { window }

    func close() {
        activeModel?.cancelIfNeeded()
        window?.orderOut(nil)
        activeModel = nil
    }

    func windowWillClose(_ notification: Notification) {
        activeModel?.cancelIfNeeded()
        activeModel = nil
    }
}
