import AppKit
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
final class ThemeTweakerModel: ObservableObject {
    static let maxUndoDepth = 64
    static let maxThemeNameLength = 64

    struct Snapshot: Equatable {
        let draft: Theme
        let baseTheme: Theme
    }

    @Published private(set) var draft: Theme
    @Published private(set) var baseTheme: Theme
    @Published var customName: String
    @Published private(set) var undoStack: [Snapshot] = []
    @Published var errorMessage: String?

    private let onPreview: (Theme?) -> Void
    private let onSave: (Theme) -> String?
    private let onCompleteSave: () -> Void
    private var savedOrClosed = false
    private var lastEditSlot: ThemeColorSlot?
    private var lastEditTime: Date = .distantPast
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
    @ObservedObject var model: ThemeTweakerModel
    let availableThemes: [ThemeChoice]
    let onSelectBaseThemeName: (String) -> Theme?
    let onDismiss: () -> Void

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
            ThemePreviewSample(theme: model.draft)
            ScrollView {
                VStack(alignment: .leading, spacing: 14) {
                    coreColorsSection
                    ansiPaletteSection
                }
                .padding(.vertical, 2)
            }
            if let errorMessage = model.errorMessage {
                Text(errorMessage)
                    .font(.caption)
                    .foregroundStyle(.red)
            }
            footerBar
        }
        .padding(18)
        .frame(minWidth: 520, minHeight: 500)
        .onDisappear {
            model.cancelIfNeeded()
        }
    }

    private var headerBar: some View {
        HStack(spacing: 12) {
            VStack(alignment: .leading, spacing: 2) {
                Text("Customize Theme")
                    .font(.title2.weight(.semibold))
                Text("Live changes preview across open panes without writing to disk until saved.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
            Spacer()
            if !availableThemes.isEmpty {
                let currentBaseName = model.baseTheme.name
                Picker("Base", selection: Binding(
                    get: { currentBaseName },
                    set: { newName in
                        guard newName != model.baseTheme.name else { return }
                        if let loaded = onSelectBaseThemeName(newName) {
                            model.loadBaseTheme(loaded)
                        }
                    }
                )) {
                    if !availableThemes.contains(where: { $0.name == currentBaseName }) {
                        Text(currentBaseName).tag(currentBaseName)
                    }
                    ForEach(availableThemes, id: \.name) { entry in
                        Text(entry.name).tag(entry.name)
                    }
                }
                .frame(width: 210)
            }
        }
    }

    private var coreColorsSection: some View {
        GroupBox("Core Colors") {
            LazyVGrid(columns: [GridItem(.flexible()), GridItem(.flexible())], spacing: 10) {
                ForEach(ThemeColorSlot.coreSlots) { slot in
                    slotRow(slot)
                }
            }
            .padding(6)
        }
    }

    private var ansiPaletteSection: some View {
        GroupBox("ANSI Palette (0–15)") {
            LazyVGrid(columns: [GridItem(.flexible()), GridItem(.flexible())], spacing: 8) {
                ForEach(0..<16, id: \.self) { idx in
                    slotRow(.ansi(idx))
                }
            }
            .padding(6)
        }
    }

    private func slotRow(_ slot: ThemeColorSlot) -> some View {
        HStack(spacing: 8) {
            ColorPicker("", selection: binding(for: slot), supportsOpacity: false)
                .labelsHidden()
            VStack(alignment: .leading, spacing: 1) {
                Text(slot.label)
                    .font(.callout)
                    .lineLimit(1)
                Text(model.hex(for: slot))
                    .font(.caption2.monospaced())
                    .foregroundStyle(.secondary)
            }
            Spacer(minLength: 0)
        }
        .padding(.horizontal, 6)
        .padding(.vertical, 4)
        .background(Color.primary.opacity(0.04), in: RoundedRectangle(cornerRadius: 6, style: .continuous))
    }

    private var footerBar: some View {
        HStack(spacing: 10) {
            Button("Undo") { model.undo() }
                .disabled(!model.canUndo)
            Button("Reset to Base") { model.resetToBase() }
                .disabled(!model.canReset)
            Spacer()
            TextField("Custom theme name", text: $model.customName)
                .textFieldStyle(.roundedBorder)
                .frame(width: 170)
                .onSubmit {
                    if model.saveCustomTheme() {
                        onDismiss()
                    }
                }
            Button("Cancel") {
                model.cancelIfNeeded()
                onDismiss()
            }
            .keyboardShortcut(.cancelAction)
            Button("Save as Custom Theme") {
                if model.saveCustomTheme() {
                    onDismiss()
                }
            }
            .keyboardShortcut(.defaultAction)
            .buttonStyle(.borderedProminent)
        }
    }

    private func binding(for slot: ThemeColorSlot) -> Binding<Color> {
        Binding(
            get: { colorFromHex(model.rgb(for: slot)) },
            set: { newColor in
                guard let srgb = NSColor(newColor).usingColorSpace(.sRGB) else { return }
                let r = UInt32(max(0, min(255, round(srgb.redComponent * 255))))
                let g = UInt32(max(0, min(255, round(srgb.greenComponent * 255))))
                let b = UInt32(max(0, min(255, round(srgb.blueComponent * 255))))
                model.setRGB((r << 16) | (g << 8) | b, for: slot)
            }
        )
    }

    private func colorFromHex(_ rgb: UInt32) -> Color {
        Color(
            red: Double((rgb >> 16) & 0xFF) / 255.0,
            green: Double((rgb >> 8) & 0xFF) / 255.0,
            blue: Double(rgb & 0xFF) / 255.0
        )
    }
}

/// Compact live terminal sample card reflecting draft background, foreground, cursor, selection, and ANSI swatches.
private struct ThemePreviewSample: View {
    let theme: Theme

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
        .background(color(theme.background), in: RoundedRectangle(cornerRadius: 8, style: .continuous))
        .overlay(
            RoundedRectangle(cornerRadius: 8, style: .continuous)
                .stroke(Color.primary.opacity(0.18), lineWidth: 1)
        )
    }

    private func color(_ rgb: UInt32) -> Color {
        Color(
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

/// Hosts the live Theme Tweaker in a dedicated floating/standard window without persisting until Save.
@MainActor
final class ThemeTweakerWindowController: NSObject, NSWindowDelegate {
    static let shared = ThemeTweakerWindowController()

    private var window: NSWindow?
    private var activeModel: ThemeTweakerModel?

    func show() {
        if let existing = window, existing.isVisible {
            existing.makeKeyAndOrderFront(nil)
            return
        }
        let sm = SessionManager.shared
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
        let view = ThemeTweakerView(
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
        let hosting = NSHostingController(rootView: view)
        let win = NSWindow(contentViewController: hosting)
        win.title = "Customize Theme"
        win.styleMask = NSWindow.StyleMask([.titled, .closable, .miniaturizable, .resizable])
        win.isReleasedWhenClosed = false
        win.delegate = self
        win.setContentSize(NSSize(width: 560, height: 540))
        win.center()
        window = win
        win.makeKeyAndOrderFront(nil)
    }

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
