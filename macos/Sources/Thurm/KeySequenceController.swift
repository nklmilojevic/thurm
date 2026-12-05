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
        let luaBindings = extensions.isAvailable(for: localHost) ? extensions.bindings(for: localHost) : []
        let luaActions = extensions.isAvailable(for: localHost) ? extensions.actions(for: localHost) : []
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
        guard let target = activeController ?? controllers.allObjects.first else { return }
        if let mode {
            target.enterMode(named: mode)
        } else {
            target.exitMode()
        }
    }
}

/// Per-window key-sequence & modal-keymap runtime controller + HUD + timeout timer.
@MainActor
final class KeySequenceController {
    private weak var windowController: TerminalWindowController?
    private let engine = KeySequenceEngine()
    private let hud = PendingKeysIndicatorController()
    private var timeoutWork: DispatchWorkItem?
    private var lastEvaluatedEventNumber: Int?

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
        engine.cancelAll()
        hud.dismiss(immediate: true)
    }

    func teardown() {
        cancelTimeout()
        engine.cancelAll()
        hud.dismiss(immediate: true)
        KeySequenceRegistry.shared.unregister(self)
    }

    /// Handles a `.keyDown` event from `performKeyEquivalent` or `sendEvent`. Returns `true`
    /// when consumed by the sequence engine or active modal keymap.
    func handleKeyEvent(_ event: NSEvent) -> Bool {
        guard event.type == .keyDown, let window = windowController?.window else { return false }
        if lastEvaluatedEventNumber == event.eventNumber {
            return false
        }
        lastEvaluatedEventNumber = event.eventNumber

        // Never hijack typing inside search/text fields or active IME composition.
        if window.firstResponder is NSTextView || CommandPalette.shared.isVisible {
            if engine.isActive { focusLost() }
            return false
        }
        if let tv = window.firstResponder as? TerminalView, tv.hasMarkedText() {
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
            return true
        }
    }

    private func dispatch(_ target: KeyBindingTarget) {
        switch target {
        case .action(let name, let args, let host, _):
            if args == nil, let item = MainMenu.item(forAction: name), let sel = item.action {
                if let resolved = Extensions.target(for: sel, item: item, in: windowController?.window),
                   MainMenu.enabled(item, target: resolved.target) {
                    NSApp.sendAction(sel, to: resolved.target, from: item)
                    return
                }
                if let appTarget = NSApp.target(forAction: sel, to: item.target, from: item),
                   MainMenu.enabled(item, target: appTarget) {
                    NSApp.sendAction(sel, to: appTarget, from: item)
                    return
                }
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
