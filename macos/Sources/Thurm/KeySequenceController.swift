import AppKit
import QuartzCore

/// App-wide compiled keybinding catalog, 3-layer provenance, active conflicts, and runtime
/// configuration for every window's `KeySequenceController`.
@MainActor
final class KeySequenceRegistry {
    static let shared = KeySequenceRegistry()

    private(set) var catalogEntries: [KeybindingCatalogEntry] = []
    private(set) var engineBindings: [ResolvedKeyBinding] = []
    private(set) var modes: [KeyModalMap] = []
    private(set) var conflicts: [KeybindingConflict] = []
    private(set) var overlayKeybindings: [String: String] = [:]

    weak var activeController: KeySequenceController?
    private var controllers = NSHashTable<KeySequenceController>.weakObjects()

    private init() {
        Extensions.shared.onModeChange = { [weak self] mode in
            self?.handleRemoteModeNotice(mode)
        }
    }

    func register(_ controller: KeySequenceController) {
        controllers.add(controller)
        controller.apply(bindings: engineBindings, modes: modes)
    }

    func unregister(_ controller: KeySequenceController) {
        controllers.remove(controller)
        if activeController === controller {
            activeController = nil
        }
    }

    func reload(configKeybindings: [String: String], commands: [UserCommand],
                overlayKeybindings: [String: String]? = nil,
                extensions: Extensions = .shared) {
        if let overlayKeybindings {
            self.overlayKeybindings = overlayKeybindings
        }
        let defaults = MainMenu.defaultBindings()
        var luaBindings: [Extensions.Binding] = extensions.isAvailable(for: localHost)
            ? extensions.bindings(for: localHost).map { b in
                var copy = b
                copy.host = localHost
                return copy
            }
            : []
        var luaActions: [Extensions.Action] = extensions.isAvailable(for: localHost)
            ? extensions.actions(for: localHost)
            : []

        let activeHost = extensions.activeHost
        if activeHost != localHost, extensions.isAvailable(for: activeHost) {
            let remoteActions = extensions.actions(for: activeHost).filter { $0.source != "Thurm.app" }
            let remoteNames = Set(remoteActions.map(\.name))
            let remoteBindings = extensions.bindings(for: activeHost).compactMap { b -> Extensions.Binding? in
                guard remoteNames.contains(b.action) else { return nil }
                var copy = b
                copy.host = activeHost
                return copy
            }
            luaActions.append(contentsOf: remoteActions)
            luaBindings.append(contentsOf: remoteBindings)
        }

        let rawModes = extensions.isAvailable(for: localHost) ? extensions.modes(for: localHost) : []

        let actionTitles = Dictionary(
            defaults.map { ($0.action, $0.title) }
                + commands.map { ($0.name, $0.displayTitle) }
                + luaActions.map { ($0.name, $0.title.isEmpty ? $0.name : $0.title) },
            uniquingKeysWith: { first, _ in first }
        )

        var builtModes: [KeyModalMap] = []
        for m in rawModes {
            var resolved: [ResolvedKeyBinding] = []
            for mb in m.bindings {
                guard let steps = KeySequenceParser.parse(mb.key) else { continue }
                let norm = steps.map(\.canonical).joined(separator: ">")
                let target = KeyBindingTarget.parse(mb.action, args: mb.args,
                                                    title: mb.title.isEmpty ? actionTitles[mb.action] : mb.title)
                let title = mb.title.isEmpty ? (actionTitles[mb.action] ?? target.displayTitle) : mb.title
                resolved.append(ResolvedKeyBinding(
                    sequence: steps,
                    rawSpec: norm,
                    target: target,
                    layer: .lua,
                    title: title
                ))
            }
            builtModes.append(KeyModalMap(
                name: m.name,
                title: m.title,
                sticky: m.sticky,
                exclusive: m.exclusive,
                timeoutMs: m.timeoutMs,
                bindings: resolved,
                source: m.source
            ))
        }

        let (entries, engine, detectedConflicts) = KeybindingCatalog.build(
            defaults: defaults,
            configKeybindings: configKeybindings,
            overlayKeybindings: self.overlayKeybindings,
            commands: commands,
            luaBindings: luaBindings,
            luaActions: luaActions
        )

        self.catalogEntries = entries
        self.engineBindings = engine
        self.modes = builtModes
        self.conflicts = detectedConflicts

        for controller in controllers.allObjects {
            controller.apply(bindings: engine, modes: builtModes)
        }
    }

    func handleRemoteModeNotice(_ mode: String?) {
        guard let mode else {
            for controller in controllers.allObjects {
                controller.exitMode()
            }
            return
        }
        guard let keyWindow = NSApp.keyWindow, keyWindow.isVisible,
              let target = (keyWindow.windowController as? TerminalWindowController)?.keySequenceController
        else { return }
        target.enterMode(named: mode)
    }
}

enum KeyEventDispatchPhase {
    case performKeyEquivalent
    case sendEvent
    case direct
}

/// Per-window key-sequence & modal-keymap runtime controller + HUD + timeout timer.
@MainActor
final class KeySequenceController {
    private weak var windowController: TerminalWindowController?
    private let engine = KeySequenceEngine()
    private let hud = PendingKeysIndicatorController()
    private var timeoutWork: DispatchWorkItem?
    private weak var lastPassthroughEvent: NSEvent?

    init(windowController: TerminalWindowController) {
        self.windowController = windowController
        KeySequenceRegistry.shared.register(self)
    }

    var isActive: Bool { engine.isActive }
    var activeModeName: String? { engine.activeMode?.name }

    func apply(bindings: [ResolvedKeyBinding], modes: [KeyModalMap]) {
        cancelTimeout()
        engine.configure(bindings: bindings, modes: modes)
        syncHUD()
        scheduleNextTimeout()
    }

    func enterMode(named name: String) {
        cancelTimeout()
        if engine.enterMode(named: name) != nil {
            syncHUD()
            scheduleNextTimeout()
        } else {
            windowController?.content.focusedView?.showToast("Unknown mode \"\(name)\"")
        }
    }

    func exitMode() {
        cancelTimeout()
        engine.exitMode()
        syncHUD()
    }

    func focusLost() {
        cancelTimeout()
        lastPassthroughEvent = nil
        engine.cancelAll()
        hud.dismiss(immediate: true)
    }

    func teardown() {
        cancelTimeout()
        lastPassthroughEvent = nil
        engine.cancelAll()
        hud.dismiss(immediate: true)
        KeySequenceRegistry.shared.unregister(self)
    }

    /// Handles a `.keyDown` event from `performKeyEquivalent` or `sendEvent`. Returns `true`
    /// when consumed by the sequence engine or active modal keymap.
    func handleKeyEvent(_ event: NSEvent, phase: KeyEventDispatchPhase = .direct) -> Bool {
        guard event.type == .keyDown,
              let window = windowController?.window,
              window.isKeyWindow,
              window.attachedSheet == nil
        else { return false }

        switch phase {
        case .sendEvent:
            if lastPassthroughEvent === event {
                lastPassthroughEvent = nil
                return false
            }
            lastPassthroughEvent = nil
        case .performKeyEquivalent, .direct:
            lastPassthroughEvent = nil
        }

        // Never hijack typing inside search/text fields or active IME composition.
        if window.firstResponder is NSText || window.firstResponder is NSTextField
            || window.firstResponder is NSTextView || CommandPalette.shared.isVisible {
            if engine.isActive { focusLost() }
            return false
        }
        if let tv = window.firstResponder as? TerminalView, tv.hasMarkedText() {
            return false
        }
        if let tv = window.firstResponder as? TerminalView, tv.isInCopyMode,
           !event.modifierFlags.contains(.command), !engine.isActive {
            return false
        }

        // Ignore key-repeat while entering/advancing a sequence prefix (repeats inside sticky
        // mode are useful for e.g. resize h/j/k/l!).
        if event.isARepeat && engine.activeMode == nil {
            return false
        }

        guard let chord = KeySequenceParser.chord(from: event, allowUnmodified: true) else {
            return false
        }

        let result = engine.handle(chord: chord)
        switch result {
        case .passthrough:
            if phase == .performKeyEquivalent {
                lastPassthroughEvent = event
            }
            syncHUD()
            scheduleNextTimeout()
            return false
        case .pending(let state):
            hud.show(state, in: window.contentView)
            scheduleNextTimeout()
            return true
        case .enteredMode(_, let state):
            hud.show(state, in: window.contentView)
            scheduleNextTimeout()
            return true
        case .exitedMode, .cancelled, .consumed:
            syncHUD()
            scheduleNextTimeout()
            return true
        case .missingMode(let name):
            syncHUD()
            scheduleNextTimeout()
            windowController?.content.focusedView?.showToast("Unknown mode \"\(name)\"")
            return true
        case .fire(let binding, let state):
            if let state {
                hud.show(state, in: window.contentView)
            } else {
                hud.dismiss()
            }
            scheduleNextTimeout()
            dispatch(binding.target)
            // If the dispatched action moved focus to a text input (e.g. FindBar), exit active mode/HUD.
            if window.firstResponder is NSText || window.firstResponder is NSTextField
                || window.firstResponder is NSTextView {
                focusLost()
            }
            return true
        }
    }

    private func dispatch(_ target: KeyBindingTarget) {
        switch target {
        case .action(let name, let args, let host, _):
            let activeHost = host ?? localHost
            let overriddenByPlugin = Extensions.shared.hasAction(name, on: activeHost)
            if args == nil, !overriddenByPlugin, let item = MainMenu.item(forAction: name) {
                guard let sel = item.action else { return }
                if let resolved = Extensions.target(for: sel, item: item, in: windowController?.window) {
                    if MainMenu.enabled(item, target: resolved.target) {
                        NSApp.sendAction(sel, to: resolved.target, from: item)
                    }
                    return
                }
                if let appTarget = NSApp.target(forAction: sel, to: item.target, from: item),
                   MainMenu.enabled(item, target: appTarget) {
                    NSApp.sendAction(sel, to: appTarget, from: item)
                }
                return
            }
            SessionManager.shared.runUserCommand(name, args: args, host: host)
        case .enterMode(let name):
            enterMode(named: name)
        case .exitMode:
            exitMode()
        case .none:
            break
        }
    }

    private func syncHUD() {
        if let state = engine.hudState {
            hud.show(state, in: windowController?.window?.contentView)
        } else {
            hud.dismiss()
        }
    }

    private func cancelTimeout() {
        timeoutWork?.cancel()
        timeoutWork = nil
    }

    private func scheduleNextTimeout() {
        cancelTimeout()
        guard let next = engine.nextExpirationTime else { return }
        let delay = max(0.01, next - CACurrentMediaTime())
        let work = DispatchWorkItem { [weak self] in
            MainActor.assumeIsolated {
                guard let self else { return }
                if self.engine.expireIfNeeded() {
                    self.syncHUD()
                }
                self.scheduleNextTimeout()
            }
        }
        timeoutWork = work
        DispatchQueue.main.asyncAfter(deadline: .now() + delay, execute: work)
    }
}
