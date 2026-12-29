import AppKit
import Observation
import SwiftUI

enum ShortcutRecorderOutcome: Equatable {
    case ignored
    case cancelled
    case cleared
    case stepRemoved
    case captured
    case rejected(String)
}

/// Pure, testable state machine for live shortcut & multi-key sequence recording.
struct ShortcutRecorderSession: Equatable {
    private(set) var isRecording = false
    private(set) var steps: [KeyChord] = []
    private(set) var awaitingNextStep = false
    private(set) var validationMessage: String?
    private(set) var initialSpec: String = ""

    var canonicalSpec: String {
        steps.map(\.canonical).joined(separator: ">")
    }

    var displaySpec: String {
        steps.isEmpty ? "" : KeySequenceParser.displaySequence(steps)
    }

    var canAddStep: Bool {
        isRecording && !steps.isEmpty && steps.count < KeySequenceParser.maxSteps
    }

    mutating func start(initialSpec: String) {
        self.initialSpec = initialSpec
        self.steps = KeySequenceParser.parse(initialSpec) ?? []
        self.awaitingNextStep = self.steps.isEmpty
        self.validationMessage = nil
        self.isRecording = true
    }

    mutating func cancel() {
        self.steps = KeySequenceParser.parse(initialSpec) ?? []
        self.awaitingNextStep = false
        self.validationMessage = nil
        self.isRecording = false
    }

    mutating func addStep() {
        guard isRecording, !steps.isEmpty, steps.count < KeySequenceParser.maxSteps else { return }
        awaitingNextStep = true
        validationMessage = nil
    }

    mutating func clear() {
        steps = []
        awaitingNextStep = true
        validationMessage = nil
    }

    mutating func finish() -> String {
        isRecording = false
        awaitingNextStep = false
        validationMessage = nil
        return canonicalSpec
    }

    mutating func handle(event: NSEvent) -> ShortcutRecorderOutcome {
        guard isRecording, event.type == .keyDown else { return .ignored }
        if KeyMapping.modifierKeys[event.keyCode] != nil || event.keyCode == 0x39 {
            return .ignored
        }
        let mods = KeyModifiers(flags: event.modifierFlags)
        // Bare Escape cancels recording.
        if mods.isEmpty && event.keyCode == 0x35 {
            cancel()
            return .cancelled
        }
        // Bare Backspace or Forward Delete removes the last step or clears.
        if mods.isEmpty && (event.keyCode == 0x33 || event.keyCode == 0x75) {
            validationMessage = nil
            if steps.count > 1 {
                steps.removeLast()
                awaitingNextStep = false
                return .stepRemoved
            } else {
                steps = []
                awaitingNextStep = true
                return .cleared
            }
        }

        let addingSubsequent = awaitingNextStep && !steps.isEmpty
        if addingSubsequent {
            guard steps.count < KeySequenceParser.maxSteps else {
                let msg = "Sequences support at most \(KeySequenceParser.maxSteps) steps."
                validationMessage = msg
                return .rejected(msg)
            }
            guard let chord = KeySequenceParser.chord(from: event, allowUnmodified: true) else {
                let msg = "Could not read that keystroke."
                validationMessage = msg
                return .rejected(msg)
            }
            steps.append(chord)
            awaitingNextStep = false
            validationMessage = nil
            return .captured
        } else {
            guard let chord = KeySequenceParser.chord(from: event, allowUnmodified: false) else {
                let msg = KeySequenceParser.chord(from: event, allowUnmodified: true) != nil
                    ? "First stroke needs ⌘, ⌃, ⌥, or a function key."
                    : "Could not read that keystroke."
                validationMessage = msg
                return .rejected(msg)
            }
            steps = [chord]
            awaitingNextStep = false
            validationMessage = nil
            return .captured
        }
    }

    func conflicts(forAction action: String?, originalSpec: String?,
                   in entries: [KeybindingCatalogEntry]) -> [KeybindingConflict] {
        guard !steps.isEmpty else { return [] }
        return KeybindingCatalog.conflicts(
            for: canonicalSpec,
            excludingAction: action,
            excludingSpec: originalSpec,
            in: entries
        )
    }
}

@MainActor
@Observable
final class RecorderMonitorCoordinator {
    var session = ShortcutRecorderSession()
    private static weak var active: RecorderMonitorCoordinator?
    @ObservationIgnored private weak var hostWindow: NSWindow?
    @ObservationIgnored private nonisolated(unsafe) var monitor: Any?
    @ObservationIgnored private nonisolated(unsafe) var observers: [NSObjectProtocol] = []
    @ObservationIgnored private var cancelHandler: (() -> Void)?

    deinit {
        if let monitor { NSEvent.removeMonitor(monitor) }
        for obs in observers { NotificationCenter.default.removeObserver(obs) }
    }

    func attach(window: NSWindow?) {
        hostWindow = window
    }

    func start(initialSpec: String, onCancel: @escaping () -> Void) {
        if let prev = Self.active, prev !== self {
            prev.cancelExternal()
        }
        stopMonitor()
        Self.active = self
        cancelHandler = onCancel
        session.start(initialSpec: initialSpec)

        if hostWindow == nil {
            hostWindow = NSApp.keyWindow
        }
        if let w = hostWindow,
           w.firstResponder is NSText || w.firstResponder is NSTextField || w.firstResponder is NSTextView {
            w.makeFirstResponder(nil)
        }
        let nc = NotificationCenter.default
        if let w = hostWindow {
            observers.append(nc.addObserver(forName: NSWindow.didResignKeyNotification, object: w, queue: .main) { [weak self] _ in
                MainActor.assumeIsolated { self?.cancelExternal() }
            })
            observers.append(nc.addObserver(forName: NSWindow.willCloseNotification, object: w, queue: .main) { [weak self] _ in
                MainActor.assumeIsolated { self?.cancelExternal() }
            })
        }
        observers.append(nc.addObserver(forName: NSApplication.didResignActiveNotification, object: NSApp, queue: .main) { [weak self] _ in
            MainActor.assumeIsolated { self?.cancelExternal() }
        })

        monitor = NSEvent.addLocalMonitorForEvents(matching: .keyDown) { [weak self] event in
            guard let self else { return event }
            guard let w = self.hostWindow,
                  event.window === w,
                  w.isKeyWindow,
                  w.attachedSheet == nil,
                  !(w.firstResponder is NSText),
                  !(w.firstResponder is NSTextField),
                  !(w.firstResponder is NSTextView)
            else {
                self.cancelExternal()
                return event
            }
            let outcome = self.session.handle(event: event)
            switch outcome {
            case .ignored:
                return event
            case .cancelled:
                self.stopMonitor()
                self.cancelHandler?()
                self.cancelHandler = nil
                return nil
            case .cleared, .stepRemoved, .captured, .rejected:
                return nil
            }
        }
    }

    func stopMonitor() {
        if let monitor {
            NSEvent.removeMonitor(monitor)
            self.monitor = nil
        }
        for obs in observers {
            NotificationCenter.default.removeObserver(obs)
        }
        observers.removeAll()
        if Self.active === self {
            Self.active = nil
        }
    }

    func cancelExternal() {
        guard session.isRecording || monitor != nil else { return }
        stopMonitor()
        session.cancel()
        cancelHandler?()
        cancelHandler = nil
    }

    func cancel(onCancel: () -> Void) {
        stopMonitor()
        session.cancel()
        cancelHandler = nil
        onCancel()
    }
}

private struct RecorderWindowAccessor: NSViewRepresentable {
    let onWindow: (NSWindow?) -> Void

    func makeNSView(context: Context) -> NSView {
        let view = WindowProbeView()
        view.onWindow = onWindow
        return view
    }

    func updateNSView(_ nsView: NSView, context: Context) {
        (nsView as? WindowProbeView)?.onWindow = onWindow
        onWindow(nsView.window)
    }

    private final class WindowProbeView: NSView {
        var onWindow: ((NSWindow?) -> Void)?
        override func viewDidMoveToWindow() {
            super.viewDidMoveToWindow()
            onWindow?(window)
        }
    }
}

/// Interactive shortcut & multi-key sequence recorder with inline conflict alert.
struct ShortcutRecorder: View {
    let actionName: String?
    let currentSpec: String
    let entries: [KeybindingCatalogEntry]
    let onSave: (_ newSpec: String) -> Void
    var onCancel: (() -> Void)? = nil

    @State private var coordinator = RecorderMonitorCoordinator()
    @Environment(\.settingsTheme) private var theme

    private var conflicts: [KeybindingConflict] {
        coordinator.session.conflicts(forAction: actionName, originalSpec: currentSpec, in: entries)
    }

    var body: some View {
        VStack(alignment: .trailing, spacing: 6) {
            if coordinator.session.isRecording {
                recordingControls
                if let msg = coordinator.session.validationMessage {
                    Text(msg)
                        .font(.caption)
                        .foregroundStyle(theme.warning)
                }
                if !conflicts.isEmpty {
                    conflictAlert
                }
            } else {
                displayButton
            }
        }
        .background(
            RecorderWindowAccessor { window in
                coordinator.attach(window: window)
            }
            .frame(width: 0, height: 0)
        )
        .onDisappear {
            coordinator.cancelExternal()
        }
    }

    private var displayButton: some View {
        Button {
            coordinator.start(initialSpec: currentSpec) {
                onCancel?()
            }
        } label: {
            HStack(spacing: 4) {
                if currentSpec.isEmpty {
                    Text("Record\u{2026}")
                        .foregroundStyle(theme.secondaryText)
                } else {
                    SequencePillsView(steps: KeySequenceParser.parse(currentSpec) ?? [], rawFallback: currentSpec)
                }
            }
            .foregroundStyle(theme.primaryText)
            .padding(.horizontal, 9)
            .padding(.vertical, 4)
            .background(theme.controlFill, in: RoundedRectangle(cornerRadius: 6, style: .continuous))
            .overlay(
                RoundedRectangle(cornerRadius: 6, style: .continuous)
                    .strokeBorder(theme.inputBorder, lineWidth: 1)
            )
        }
        .buttonStyle(.plain)
        .help("Click to record a shortcut or multi-key sequence")
    }

    private var recordingControls: some View {
        HStack(spacing: 6) {
            HStack(spacing: 4) {
                if coordinator.session.steps.isEmpty {
                    Text("Press shortcut\u{2026}")
                        .font(.callout)
                        .foregroundStyle(theme.secondaryText)
                } else {
                    SequencePillsView(steps: coordinator.session.steps, rawFallback: "")
                    if coordinator.session.awaitingNextStep {
                        Text("\u{203A} \u{2026}")
                            .font(.system(.callout, design: .monospaced).weight(.semibold))
                            .foregroundStyle(theme.accent)
                    }
                }
            }
            .foregroundStyle(theme.primaryText)
            .padding(.horizontal, 9)
            .padding(.vertical, 4)
            .background(theme.accentSoft, in: RoundedRectangle(cornerRadius: 6, style: .continuous))
            .overlay(
                RoundedRectangle(cornerRadius: 6, style: .continuous)
                    .strokeBorder(theme.accent, lineWidth: 1)
            )

            if coordinator.session.canAddStep {
                Button("+ Add step") {
                    coordinator.session.addStep()
                }
                .buttonStyle(ThemedActionButtonStyle(variant: .secondary))
                .help("Append another chord step (up to \(KeySequenceParser.maxSteps))")
            }

            Button("Clear") {
                coordinator.session.clear()
            }
            .buttonStyle(ThemedActionButtonStyle(variant: .secondary))
            .help("Clear shortcut (or press Delete)")

            Button("Cancel") {
                coordinator.cancel { onCancel?() }
            }
            .buttonStyle(ThemedActionButtonStyle(variant: .secondary))
            .help("Cancel recording (or press Esc)")

            Button(conflicts.isEmpty ? "Save" : "Overwrite") {
                coordinator.stopMonitor()
                let saved = coordinator.session.finish()
                onSave(saved)
            }
            .buttonStyle(ThemedActionButtonStyle(variant: .prominent))
            .disabled(coordinator.session.steps.isEmpty && currentSpec.isEmpty)
        }
    }

    private var conflictAlert: some View {
        VStack(alignment: .leading, spacing: 4) {
            HStack(alignment: .top, spacing: 6) {
                Image(systemName: "exclamationmark.triangle.fill")
                    .foregroundStyle(theme.warningOnSoft)
                    .font(.caption)
                VStack(alignment: .leading, spacing: 2) {
                    Text("Shortcut Conflict")
                        .font(.caption.weight(.semibold))
                        .foregroundStyle(theme.primaryText)
                    ForEach(conflicts) { conflict in
                        Text(conflict.message)
                            .font(.caption)
                            .foregroundStyle(theme.secondaryText)
                            .fixedSize(horizontal: false, vertical: true)
                    }
                    if conflicts.contains(where: { $0.firstLayer == .lua || $0.secondLayer == .lua }) {
                        Text("Note: Lua bindings take precedence over settings.toml at runtime.")
                            .font(.caption)
                            .foregroundStyle(theme.warningOnSoft)
                            .fixedSize(horizontal: false, vertical: true)
                    }
                }
                Spacer(minLength: 8)
                Button("Overwrite") {
                    coordinator.stopMonitor()
                    let saved = coordinator.session.finish()
                    onSave(saved)
                }
                .buttonStyle(ThemedActionButtonStyle(variant: .prominent))
                Button("Cancel") {
                    coordinator.cancel { onCancel?() }
                }
                .buttonStyle(ThemedActionButtonStyle(variant: .secondary))
            }
        }
        .padding(8)
        .background(theme.warningSoft, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
        .overlay(
            RoundedRectangle(cornerRadius: 8, style: .continuous)
                .strokeBorder(theme.warning.opacity(0.35), lineWidth: 1)
        )
    }
}

private struct SequencePillsView: View {
    let steps: [KeyChord]
    let rawFallback: String
    @Environment(\.settingsTheme) private var theme

    private struct StepItem: Identifiable {
        let id: String
        let index: Int
        let chord: KeyChord
    }

    private var indexedSteps: [StepItem] {
        steps.enumerated().map { idx, chord in
            StepItem(id: "\(idx):\(chord.canonical)", index: idx, chord: chord)
        }
    }

    var body: some View {
        if steps.isEmpty {
            Text(rawFallback)
                .font(.system(.callout, design: .monospaced))
                .foregroundStyle(theme.primaryText)
        } else {
            HStack(spacing: 3) {
                ForEach(indexedSteps) { item in
                    if item.index > 0 {
                        Text("\u{203A}")
                            .font(.caption.weight(.bold))
                            .foregroundStyle(theme.secondaryText)
                    }
                    Text(item.chord.displayString)
                        .font(.system(.callout, design: .monospaced).weight(.medium))
                        .foregroundStyle(theme.primaryText)
                }
            }
        }
    }
}

private struct SourceBadge: View {
    let layer: KeybindingLayer
    let detail: String
    @Environment(\.settingsTheme) private var theme

    private var foreground: Color {
        switch layer {
        case .default: return theme.secondaryText
        case .config: return theme.infoOnSoft
        case .lua: return theme.accentOnSoft
        }
    }

    private var background: Color {
        switch layer {
        case .default: return theme.controlFill
        case .config: return theme.infoSoft
        case .lua: return theme.accentSoft
        }
    }

    var body: some View {
        Text(layer.label)
            .font(.caption2.weight(.semibold))
            .padding(.horizontal, 6)
            .padding(.vertical, 1.5)
            .foregroundStyle(foreground)
            .background(background, in: Capsule())
            .help(detail)
    }
}

/// Visual Keybindings Inspector & Shortcut Recorder replacing the raw table row in Settings.
struct KeybindingsRows: View {
    enum Filter: String, CaseIterable, Identifiable {
        case all = "All"
        case sequences = "Sequences"
        case config = "Config"
        case lua = "Lua"
        case defaults = "Default"
        case overridden = "Overridden"
        var id: String { rawValue }
    }

    let item: SettingItem
    @ObservedObject var store: SettingsStore
    @Environment(\.settingsTheme) private var theme

    @State private var searchText = ""
    @State private var filter: Filter = .all
    @State private var addingCustom = false
    @State private var newActionName = "new_tab"
    @State private var newSpec = ""
    @State private var copiedBanner: String?

    private var overlayMap: [String: String] {
        (item.overlayValue as? [String: String]) ?? [:]
    }

    private var catalog: (entries: [KeybindingCatalogEntry], conflicts: [KeybindingConflict]) {
        let cfg = SessionManager.shared.config
        let ext = Extensions.shared
        let built = KeybindingCatalog.build(
            defaults: MainMenu.defaultBindings(),
            configKeybindings: cfg.keybindings,
            overlayKeybindings: overlayMap,
            commands: cfg.commands,
            luaBindings: ext.isAvailable(for: localHost) ? ext.bindings(for: localHost) : [],
            luaActions: ext.isAvailable(for: localHost) ? ext.actions(for: localHost) : []
        )
        return (built.entries, built.conflicts)
    }

    private var modes: [KeyModalMap] {
        KeySequenceRegistry.shared.modes
    }

    private var filteredEntries: [KeybindingCatalogEntry] {
        let q = searchText.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        return catalog.entries.filter { entry in
            switch filter {
            case .all: break
            case .sequences: guard entry.isSequence else { return false }
            case .config: guard entry.layer == .config else { return false }
            case .lua: guard entry.layer == .lua else { return false }
            case .defaults: guard entry.layer == .default else { return false }
            case .overridden: guard entry.overridesDefault != nil || entry.overlaySpec != nil else { return false }
            }
            guard !q.isEmpty else { return true }
            return entry.actionTitle.lowercased().contains(q)
                || entry.actionName.lowercased().contains(q)
                || entry.spec.lowercased().contains(q)
                || entry.displaySpec.lowercased().contains(q)
                || entry.category.lowercased().contains(q)
        }
    }

    var body: some View {
        let built = catalog
        let entries = filteredEntries
        VStack(alignment: .leading, spacing: 12) {
            if !built.conflicts.isEmpty {
                conflictBanner(built.conflicts)
            }

            HStack(spacing: 8) {
                ThemedInputField(placeholder: "Filter actions or shortcuts\u{2026}", text: $searchText)
                ThemedPopupPicker(title: filter.rawValue, accessibilityLabel: "Filter keybindings") {
                    Picker("Filter keybindings", selection: $filter) {
                        ForEach(Filter.allCases) { f in
                            Text(f.rawValue).tag(f)
                        }
                    }
                    .pickerStyle(.inline)
                    .labelsHidden()
                    .accessibilityLabel("Filter keybindings")
                }
                Button("+ Add Sequence") {
                    addingCustom.toggle()
                }
                .buttonStyle(ThemedActionButtonStyle(variant: .secondary))
            }

            if addingCustom {
                addCustomRow(entries: built.entries)
            }

            if let copiedBanner {
                Text(copiedBanner)
                    .font(.caption)
                    .foregroundStyle(theme.success)
            }

            VStack(spacing: 0) {
                ForEach(Array(entries.enumerated()), id: \.element.id) { idx, entry in
                    KeybindingEntryRow(
                        entry: entry,
                        allEntries: built.entries,
                        overlayMap: overlayMap,
                        onSave: { newSpec in save(entry: entry, newSpec: newSpec) },
                        onReset: { reset(entry: entry) },
                        onCopyTOML: { copy(entry.tomlSnippet, label: "Copied TOML binding") },
                        onCopyLua: { copy(entry.luaSnippet, label: "Copied Lua binding") }
                    )
                    if idx + 1 < entries.count {
                        ThemedHairline()
                    }
                }
            }

            if !modes.isEmpty {
                ThemedHairline()
                Text("Modal Keymaps (Lua)")
                    .font(.headline)
                    .foregroundStyle(theme.primaryText)
                ForEach(modes, id: \.name) { mode in
                    ModalMapSummaryRow(mode: mode) { snippet in
                        copy(snippet, label: "Copied Lua mode snippet")
                    }
                }
            }

            HStack {
                Spacer()
                Button(item.source == .file ? "Open config.toml\u{2026}" : "Edit in settings.toml\u{2026}") {
                    store.editTable(item)
                }
                .buttonStyle(ThemedActionButtonStyle(variant: .secondary))
            }
        }
        .padding(.vertical, 2)
    }

    private func conflictBanner(_ conflicts: [KeybindingConflict]) -> some View {
        VStack(alignment: .leading, spacing: 4) {
            Label("\(conflicts.count) Keybinding \(conflicts.count == 1 ? "Conflict" : "Conflicts") Detected",
                  systemImage: "exclamationmark.triangle.fill")
                .font(.callout.weight(.semibold))
                .foregroundStyle(theme.warningOnSoft)
            ForEach(conflicts.prefix(4)) { c in
                Text(c.message)
                    .font(.caption)
                    .foregroundStyle(theme.secondaryText)
            }
        }
        .padding(10)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(theme.warningSoft, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
        .overlay(
            RoundedRectangle(cornerRadius: 8, style: .continuous)
                .strokeBorder(theme.warning.opacity(0.35), lineWidth: 1)
        )
    }

    private func addCustomRow(entries: [KeybindingCatalogEntry]) -> some View {
        let actionChoices = entries.map(\.actionName).filter { !$0.isEmpty }
        return VStack(alignment: .leading, spacing: 8) {
            HStack(spacing: 8) {
                Text("Action")
                    .font(.callout.weight(.medium))
                    .foregroundStyle(theme.primaryText)
                ThemedInputField(placeholder: "e.g. new_tab or mode:resize", text: $newActionName)
                if !actionChoices.isEmpty {
                    Menu("Pick") {
                        ForEach(Array(Set(actionChoices)).sorted(), id: \.self) { name in
                            Button(name) { newActionName = name }
                        }
                        ForEach(modes, id: \.name) { mode in
                            Button("mode:\(mode.name)") { newActionName = "mode:\(mode.name)" }
                        }
                    }
                    .fixedSize()
                }
            }
            HStack {
                Text("Sequence")
                    .font(.callout.weight(.medium))
                    .foregroundStyle(theme.primaryText)
                Spacer()
                ShortcutRecorder(
                    actionName: newActionName,
                    currentSpec: newSpec,
                    entries: entries,
                    onSave: { recorded in
                        let action = newActionName.trimmingCharacters(in: .whitespacesAndNewlines)
                        guard !recorded.isEmpty, !action.isEmpty else { return }
                        guard store.commitKeybinding(chord: recorded, action: action) else { return }
                        newSpec = ""
                        addingCustom = false
                    },
                    onCancel: {
                        addingCustom = false
                    }
                )
            }
        }
        .padding(10)
        .background(theme.controlFill, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
        .overlay(
            RoundedRectangle(cornerRadius: 8, style: .continuous)
                .strokeBorder(theme.cardBorder, lineWidth: 1)
        )
    }

    private func save(entry: KeybindingCatalogEntry, newSpec: String) {
        if newSpec.isEmpty {
            var noneChord: String?
            if let def = entry.defaultSpec, !def.isEmpty {
                guard store.commitKeybinding(chord: def, action: "none") else { return }
                noneChord = def
            } else if let fileSpec = entry.fileSpec, !fileSpec.isEmpty {
                guard store.commitKeybinding(chord: fileSpec, action: "none") else { return }
                noneChord = fileSpec
            }
            if let oldOverlay = entry.overlaySpec, oldOverlay != noneChord {
                store.commitKeybinding(chord: oldOverlay, action: nil)
            }
            return
        }
        guard store.commitKeybinding(chord: newSpec, action: entry.actionName) else { return }
        if let oldOverlay = entry.overlaySpec, oldOverlay != newSpec {
            store.commitKeybinding(chord: oldOverlay, action: nil)
        }
    }

    private func reset(entry: KeybindingCatalogEntry) {
        if let oldOverlay = entry.overlaySpec {
            store.commitKeybinding(chord: oldOverlay, action: nil)
        }
    }

    private func copy(_ text: String, label: String) {
        guard !text.isEmpty else { return }
        NSPasteboard.general.clearContents()
        NSPasteboard.general.setString(text, forType: .string)
        copiedBanner = label
    }
}

private struct KeybindingEntryRow: View {
    let entry: KeybindingCatalogEntry
    let allEntries: [KeybindingCatalogEntry]
    let overlayMap: [String: String]
    let onSave: (_ newSpec: String) -> Void
    let onReset: () -> Void
    let onCopyTOML: () -> Void
    let onCopyLua: () -> Void
    @Environment(\.settingsTheme) private var theme

    private var hasOverlayOverride: Bool {
        entry.overlaySpec != nil
    }

    var body: some View {
        HStack(alignment: .top, spacing: 10) {
            VStack(alignment: .leading, spacing: 3) {
                HStack(spacing: 6) {
                    Text(entry.actionTitle)
                        .font(.body)
                        .foregroundStyle(theme.primaryText)
                    SourceBadge(layer: entry.layer, detail: entry.sourceDetail)
                    if let prev = entry.overridesDefault {
                        Text("overrides Default (\(prev))")
                            .font(.caption)
                            .foregroundStyle(theme.secondaryText)
                    }
                }
                Text("\(entry.category) \u{00B7} \(entry.actionName)")
                    .font(.caption)
                    .foregroundStyle(theme.secondaryText)
            }
            Spacer(minLength: 8)
            HStack(spacing: 6) {
                ShortcutRecorder(
                    actionName: entry.actionName,
                    currentSpec: entry.spec,
                    entries: allEntries,
                    onSave: onSave
                )
                Menu {
                    Button("Copy as TOML", action: onCopyTOML)
                        .disabled(entry.tomlSnippet.isEmpty)
                    Button("Copy as Lua", action: onCopyLua)
                        .disabled(entry.luaSnippet.isEmpty)
                } label: {
                    Image(systemName: "ellipsis.circle")
                        .foregroundStyle(theme.secondaryText)
                }
                .menuStyle(.borderlessButton)
                .fixedSize()
                if hasOverlayOverride {
                    Button(action: onReset) {
                        Image(systemName: "arrow.uturn.backward")
                            .foregroundStyle(theme.secondaryText)
                    }
                    .buttonStyle(.borderless)
                    .help("Reset this keybinding override in settings.toml")
                }
            }
        }
        .padding(.vertical, 8)
    }
}

private struct ModalMapSummaryRow: View {
    let mode: KeyModalMap
    let onCopyLua: (String) -> Void
    @Environment(\.settingsTheme) private var theme

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            HStack(spacing: 6) {
                Text(mode.displayTitle)
                    .font(.callout.weight(.semibold))
                    .foregroundStyle(theme.primaryText)
                Text(mode.sticky ? "Sticky" : "One-shot")
                    .font(.caption2.weight(.medium))
                    .padding(.horizontal, 6)
                    .padding(.vertical, 1)
                    .background(theme.accentSoft, in: Capsule())
                    .foregroundStyle(theme.accentOnSoft)
                Text(mode.exclusive ? "Exclusive" : "Passthrough")
                    .font(.caption2)
                    .foregroundStyle(theme.secondaryText)
                if let ms = mode.timeoutMs {
                    Text("\(ms) ms")
                        .font(.caption2)
                        .foregroundStyle(theme.secondaryText)
                }
                Spacer()
                Button("Copy as Lua") {
                    let entries = mode.bindings.map {
                        let key = KeybindingCatalogEntry.escapeStringLiteral($0.rawSpec)
                        let act = KeybindingCatalogEntry.escapeStringLiteral($0.target.actionName)
                        return "  [\"\(key)\"] = \"\(act)\""
                    }.joined(separator: ",\n")
                    let modeName = KeybindingCatalogEntry.escapeStringLiteral(mode.name)
                    let snippet = "thurm.mode(\"\(modeName)\", {\n  sticky = \(mode.sticky),\n  exclusive = \(mode.exclusive),\n  bindings = {\n\(entries)\n  }\n})"
                    onCopyLua(snippet)
                }
                .buttonStyle(ThemedActionButtonStyle(variant: .secondary))
            }
            if !mode.bindings.isEmpty {
                Text(mode.bindings.map { "\(KeySequenceParser.displaySpec($0.rawSpec)) \u{2192} \($0.title)" }.joined(separator: "  \u{00B7}  "))
                    .font(.caption)
                    .foregroundStyle(theme.secondaryText)
            }
        }
        .padding(10)
        .background(theme.controlFill, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
        .overlay(
            RoundedRectangle(cornerRadius: 8, style: .continuous)
                .strokeBorder(theme.cardBorder, lineWidth: 1)
        )
    }
}
