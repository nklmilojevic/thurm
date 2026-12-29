import AppKit
import Combine
import CThurm
import SwiftUI

/// Thurm > Settings… (⌘,): every option of config.toml. Changes are saved to settings.toml
/// beside it (config.toml may be a read-only link), and apply at once. The window is SwiftUI
/// (`SettingsView`) in an NSWindow; rules and values come from `SettingsModel`, and the Rust side
/// is `thurm_settings_json` and `thurm_settings_set`.
@MainActor
final class SettingsWindow: NSObject {
    static let shared = SettingsWindow()

    private var window: NSWindow?
    private let store = SettingsStore()

    func show() {
        if window == nil { build() }
        store.reload()
        window?.makeKeyAndOrderFront(nil)
    }

    /// Shows the window on `section` (leaving a search).
    func show(section: String) {
        if window == nil { build() }
        store.reload(initialSection: section)
        if store.selectedSection != section {
            store.selectedSection = section
        }
        window?.makeKeyAndOrderFront(nil)
    }

    /// Opens Settings directly on `key`'s section, scrolls to that row, and pulses Search Spotlight.
    func open(highlighting key: String) {
        if window == nil { build() }
        store.reload(initialHighlightKey: key)
        store.highlight(key)
        window?.makeKeyAndOrderFront(nil)
    }

    /// Re-reads the settings while the window is open (a host added or changed elsewhere).
    func reload() {
        if window?.isVisible == true { store.reload() }
    }

    /// Live-updates the Settings window appearance and palette (e.g., during Theme Tweaker or
    /// Command Palette live previews).
    func applyTheme(_ theme: Theme, displayP3: Bool = false) {
        store.applyTheme(theme, displayP3: displayP3)
    }

    private func build() {
        let controller = NSHostingController(rootView: SettingsView(store: store))
        controller.sizingOptions = []
        let w = NSWindow(contentViewController: controller)
        w.title = "Settings"
        w.styleMask = [.titled, .closable, .miniaturizable, .resizable, .fullSizeContentView]
        w.isReleasedWhenClosed = false
        w.titleVisibility = .hidden
        w.titlebarAppearsTransparent = true
        w.titlebarSeparatorStyle = .none
        w.setContentSize(NSSize(width: 840, height: 600))
        w.contentMinSize = NSSize(width: 720, height: 480)
        // A frame saved by an earlier launch wins; only a first open is centered.
        if !w.setFrameUsingName("SettingsWindow") { w.center() }
        w.setFrameAutosaveName("SettingsWindow")
        store.window = w
        store.theme.apply(to: w)
        window = w
    }
}

/// The settings the window shows, and the saves that go back to Rust.
@MainActor
final class SettingsStore: ObservableObject {
    @Published private(set) var doc: SettingsDocument?
    @Published private(set) var theme: SettingsTheme = SettingsTheme.from(theme: .fallback)
    @Published private(set) var systemSounds: [String] = []
    @Published private(set) var isDaemonConnected: Bool
    @Published private(set) var backStack: [String] = []
    @Published private(set) var forwardStack: [String] = []
    @Published private(set) var revealedKeysInSection: Set<String> = []
    /// The section shown, or `nil` while searching, so that clicking any section (even the one
    /// shown before the search) leaves the results for it.
    @Published var selectedSection: String? {
        didSet {
            if let next = selectedSection {
                let previous = oldValue ?? sectionBeforeSearch
                if previous != next {
                    revealedKeysInSection.removeAll()
                }
                if !isApplyingHistoryNavigation {
                    sectionBeforeSearch = nil
                    if let previous, previous != next {
                        if backStack.last != previous {
                            backStack.append(previous)
                            if backStack.count > Self.maxHistoryDepth {
                                backStack.removeFirst(backStack.count - Self.maxHistoryDepth)
                            }
                        }
                        forwardStack.removeAll()
                    }
                }
                if !query.isEmpty { query = "" }
            }
        }
    }
    @Published var query = "" {
        didSet {
            if query.isEmpty {
                if selectedSection == nil { selectedSection = sectionBeforeSearch }
            } else if let shown = selectedSection {
                sectionBeforeSearch = shown
                selectedSection = nil
            }
        }
    }
    struct SpotlightRequest: Equatable {
        let key: String
        let generation: UInt64
    }

    /// Row key currently highlighted via Search Spotlight or Command Palette jump, paired with a
    /// monotonic generation so re-highlighting the same key re-scrolls reliably.
    @Published private(set) var spotlightRequest: SpotlightRequest?
    var spotlightKey: String? { spotlightRequest?.key }
    private static let maxHistoryDepth = 64
    private var sectionBeforeSearch: String?
    private var isApplyingHistoryNavigation = false
    private nonisolated(unsafe) var spotlightWork: DispatchWorkItem?
    private nonisolated(unsafe) var daemonObserver: NSObjectProtocol?
    private nonisolated(unsafe) var accessibilityObserver: NSObjectProtocol?
    private var lastAppliedTheme: Theme = .fallback
    private var lastAppliedDisplayP3 = false
    private var spotlightGeneration: UInt64 = 0
    private var soundsLoaded = false
    private var soundsTask: Task<Void, Never>?
    private var colorDebouncers: [String: ColorCommitDebouncer] = [:]
    private let isDaemonConnectedProvider: () -> Bool
    var colorDebounceScheduler: ColorCommitDebouncer.Scheduler = ColorCommitDebouncer.defaultScheduler
    var onCommitForTesting: ((String, Any) -> Void)?
    var filePanelService: FilePanelService = .shared
    weak var window: NSWindow?

    init(isDaemonConnectedProvider: @escaping () -> Bool = { Core.shared.isConnected }) {
        self.isDaemonConnectedProvider = isDaemonConnectedProvider
        self.isDaemonConnected = isDaemonConnectedProvider()
        daemonObserver = NotificationCenter.default.addObserver(
            forName: Core.localDaemonConnectionDidChangeNotification,
            object: nil,
            queue: .main
        ) { [weak self] _ in
            MainActor.assumeIsolated {
                guard let self else { return }
                self.isDaemonConnected = self.isDaemonConnectedProvider()
            }
        }
        accessibilityObserver = NSWorkspace.shared.notificationCenter.addObserver(
            forName: NSWorkspace.accessibilityDisplayOptionsDidChangeNotification,
            object: nil,
            queue: .main
        ) { [weak self] _ in
            MainActor.assumeIsolated {
                guard let self else { return }
                self.applyTheme(self.lastAppliedTheme, displayP3: self.lastAppliedDisplayP3)
            }
        }
    }

    deinit {
        spotlightWork?.cancel()
        soundsTask?.cancel()
        if let daemonObserver {
            NotificationCenter.default.removeObserver(daemonObserver)
        }
        if let accessibilityObserver {
            NSWorkspace.shared.notificationCenter.removeObserver(accessibilityObserver)
        }
    }

    var canGoBack: Bool { !backStack.isEmpty }
    var canGoForward: Bool { !forwardStack.isEmpty }

    func goBack() {
        guard !backStack.isEmpty else { return }
        var nextBack = backStack
        let validIDs: Set<String>? = doc.map { Set($0.populatedSections.map(\.id)) }
        let current = selectedSection ?? sectionBeforeSearch
        var target: String?
        while let candidate = nextBack.popLast() {
            guard candidate != current else { continue }
            if validIDs == nil || validIDs?.contains(candidate) == true {
                target = candidate
                break
            }
        }
        guard let target else {
            backStack = []
            return
        }
        var nextForward = forwardStack
        if let current, current != target, validIDs == nil || validIDs?.contains(current) == true {
            if nextForward.last != current {
                nextForward.append(current)
            }
        }
        isApplyingHistoryNavigation = true
        defer { isApplyingHistoryNavigation = false }
        backStack = nextBack
        forwardStack = nextForward
        sectionBeforeSearch = nil
        if !query.isEmpty { query = "" }
        selectedSection = target
        sanitizeHistory(validIDs: validIDs)
    }

    func goForward() {
        guard !forwardStack.isEmpty else { return }
        var nextForward = forwardStack
        let validIDs: Set<String>? = doc.map { Set($0.populatedSections.map(\.id)) }
        let current = selectedSection ?? sectionBeforeSearch
        var target: String?
        while let candidate = nextForward.popLast() {
            guard candidate != current else { continue }
            if validIDs == nil || validIDs?.contains(candidate) == true {
                target = candidate
                break
            }
        }
        guard let target else {
            forwardStack = []
            return
        }
        var nextBack = backStack
        if let current, current != target, validIDs == nil || validIDs?.contains(current) == true {
            if nextBack.last != current {
                nextBack.append(current)
            }
        }
        isApplyingHistoryNavigation = true
        defer { isApplyingHistoryNavigation = false }
        forwardStack = nextForward
        backStack = nextBack
        sectionBeforeSearch = nil
        if !query.isEmpty { query = "" }
        selectedSection = target
        sanitizeHistory(validIDs: validIDs)
    }

    func sanitizeHistory(validIDs: Set<String>?) {
        let current = selectedSection ?? sectionBeforeSearch
        func clean(_ stack: [String]) -> [String] {
            var out: [String] = []
            for id in stack {
                if let validIDs, !validIDs.contains(id) { continue }
                if out.last == id { continue }
                out.append(id)
            }
            while let last = out.last, last == current {
                out.removeLast()
            }
            return out
        }
        backStack = clean(backStack)
        forwardStack = clean(forwardStack)
    }

    var sections: [SettingSection] { doc?.populatedSections ?? [] }

    /// Applies `nextTheme` to the Settings store and synchronizes the hosting `NSWindow`.
    func applyTheme(_ nextTheme: Theme, displayP3: Bool = false) {
        lastAppliedTheme = nextTheme
        lastAppliedDisplayP3 = displayP3
        let resolved = SettingsTheme.from(theme: nextTheme, displayP3: displayP3)
        if self.theme != resolved {
            self.theme = resolved
        }
        resolved.apply(to: window)
    }

    /// Loads system & user sound names off `@MainActor` once.
    func loadSystemSoundsIfNeeded() {
        guard !soundsLoaded, soundsTask == nil else { return }
        soundsTask = Task.detached(priority: .utility) { [weak self] in
            let names = SystemSounds.names()
            guard !Task.isCancelled else { return }
            await self?.finishLoadSystemSounds(names)
        }
    }

    private func finishLoadSystemSounds(_ names: [String]) {
        guard !Task.isCancelled else { return }
        systemSounds = names
        soundsLoaded = true
        soundsTask = nil
    }

    /// Re-reads the settings from Rust and shows them again.
    func reload(initialSection: String? = nil, initialHighlightKey: String? = nil) {
        isDaemonConnected = isDaemonConnectedProvider()
        let raw = thurm_settings_json()
        let text = raw.map { String(cString: $0) } ?? ""
        if let raw { thurm_string_free(raw) }
        doc = SettingsDocument(json: text)
        let overlayMap = (doc?.setting(forKey: "keybindings")?.overlayValue as? [String: String]) ?? [:]
        let cfg = SessionManager.shared.config
        applyTheme(cfg.theme, displayP3: cfg.displayP3)
        FontCatalog.shared.loadIfNeeded()
        ThemeCatalog.shared.update(theme: cfg.theme)
        let themeSpecText = doc?.setting(forKey: "colors.theme")?.text ?? ""
        let spec = ColorThemeSpec.parse(themeSpecText)
        ThemeCatalog.shared.loadSwatches(for: [spec.light, spec.dark, cfg.theme.name])
        loadSystemSoundsIfNeeded()
        KeySequenceRegistry.shared.reload(configKeybindings: cfg.keybindings,
                                          commands: cfg.commands,
                                          overlayKeybindings: overlayMap)
        let ids = sections.map(\.id)
        let validSet = Set(ids)
        if !query.isEmpty {
            if sectionBeforeSearch.map(validSet.contains) != true { sectionBeforeSearch = ids.first }
            sanitizeHistory(validIDs: validSet)
            return
        }
        if let id = selectedSection, validSet.contains(id) {
            sanitizeHistory(validIDs: validSet)
            return
        }
        let requested = initialSection ?? initialHighlightKey.flatMap { doc?.setting(forKey: $0)?.section }
        let target = requested.flatMap { validSet.contains($0) ? $0 : nil } ?? ids.first
        isApplyingHistoryNavigation = true
        selectedSection = target
        isApplyingHistoryNavigation = false
        sanitizeHistory(validIDs: validSet)
    }

    func setting(_ key: String) -> SettingItem? {
        doc?.setting(forKey: key)
    }

    /// Switches to `key`'s section, exits search, and triggers a transient Search Spotlight
    /// highlight around that row.
    func highlight(_ key: String, section explicitSection: String? = nil, autoClearAfter: TimeInterval = 1.8) {
        spotlightWork?.cancel()
        spotlightWork = nil
        spotlightGeneration &+= 1
        let targetSection = explicitSection ?? setting(key)?.section
        if let targetSection {
            selectedSection = targetSection
        } else if !query.isEmpty {
            query = ""
        }
        revealedKeysInSection.insert(key)
        let gen = spotlightGeneration
        spotlightRequest = SpotlightRequest(key: key, generation: gen)
        let duration = Motion.reduced ? max(autoClearAfter, 2.0) : autoClearAfter
        let work = DispatchWorkItem { [weak self] in
            MainActor.assumeIsolated {
                guard let self, self.spotlightGeneration == gen else { return }
                self.spotlightRequest = nil
            }
        }
        spotlightWork = work
        DispatchQueue.main.asyncAfter(deadline: .now() + duration, execute: work)
    }

    /// Jumps from a Settings search result directly into its section and spotlights its row.
    func selectSearchResult(_ item: SettingItem) {
        highlight(item.key, section: item.section)
    }

    /// Loads Settings document for direct tests without mutating window visibility.
    func loadForTesting(_ document: SettingsDocument, initialSection: String? = nil, initialHighlightKey: String? = nil) {
        doc = document
        let ids = document.populatedSections.map(\.id)
        let validSet = Set(ids)
        if selectedSection == nil || (selectedSection.map { !validSet.contains($0) } ?? false) {
            let requested = initialSection ?? initialHighlightKey.flatMap { document.setting(forKey: $0)?.section }
            let target = requested.flatMap { validSet.contains($0) ? $0 : nil } ?? ids.first
            isApplyingHistoryNavigation = true
            selectedSection = target
            isApplyingHistoryNavigation = false
        }
        sanitizeHistory(validIDs: validSet)
    }

    private func finishCommit(_ raw: UnsafeMutablePointer<CChar>?, failureTitle: String) -> Bool {
        var failure: String?
        if let raw {
            failure = String(cString: raw)
            thurm_string_free(raw)
        }
        if let failure {
            let alert = NSAlert()
            alert.messageText = failureTitle
            alert.informativeText = failure
            if let window { alert.beginSheetModal(for: window) } else { alert.runModal() }
            reload()
            return false
        }
        SessionManager.shared.reloadConfig(notifyDaemon: true, showToast: false)
        if window?.isVisible != true {
            reload()
        }
        return true
    }

    func hasPendingColorCommit(for key: String) -> Bool {
        colorDebouncers[key]?.hasPendingCommit == true
    }

    func scheduleColorCommit(key: String, hex: String, savedHex: String?) {
        let debouncer: ColorCommitDebouncer
        if let existing = colorDebouncers[key] {
            debouncer = existing
        } else {
            let created = ColorCommitDebouncer(delay: 0.15, schedule: colorDebounceScheduler) { [weak self] k, v in
                self?.performCommit(k, v)
            }
            colorDebouncers[key] = created
            debouncer = created
        }
        debouncer.scheduleCommit(key: key, hex: hex, savedHex: savedHex)
    }

    func flushPendingColorCommit(for key: String) {
        colorDebouncers[key]?.flushIfPending()
    }

    /// The setting `key` as the control holds it: `value`, or NSNull to reset it.
    /// Synchronously cancels any pending debounced color drag commit for `key`.
    func commit(_ key: String, _ value: Any) {
        colorDebouncers[key]?.cancel()
        performCommit(key, value)
    }

    private func performCommit(_ key: String, _ value: Any) {
        if let onCommitForTesting {
            onCommitForTesting(key, value)
            return
        }
        _ = finishCommit(thurm_settings_set(key, JSON.encode(value)),
                         failureTitle: "The setting was not saved")
    }

    /// Saves or clears a single `[keybindings]` entry (`chord` -> `action`, or `nil` to remove
    /// from `settings.toml`) and reloads the config.
    @discardableResult
    func commitKeybinding(chord: String, action: String?) -> Bool {
        finishCommit(thurm_settings_set_keybinding(chord, action),
                     failureTitle: "The keybinding was not saved")
    }

    func revealFiles() {
        guard let doc else { return }
        var urls = [URL(fileURLWithPath: doc.configPath)]
        if doc.overlayExists { urls.append(URL(fileURLWithPath: doc.overlayPath)) }
        NSWorkspace.shared.activateFileViewerSelecting(urls.filter { FileManager.default.fileExists(atPath: $0.path) })
    }

    func openOverlay() {
        let raw = thurm_settings_overlay_path()
        let path = raw.map { String(cString: $0) } ?? ""
        if let raw { thurm_string_free(raw) }
        guard !path.isEmpty else { return }
        NSWorkspace.shared.open(URL(fileURLWithPath: path))
        reload()
    }

    /// Opens the file a value the window can't edit is set in (see `SettingsDocument.editPath`).
    func editTable(_ item: SettingItem) {
        guard let doc else { return }
        let path = doc.editPath(for: item)
        if path == doc.overlayPath {
            openOverlay()
        } else {
            NSWorkspace.shared.open(URL(fileURLWithPath: path))
        }
    }

    static let themeFileOpenOptions = FilePanelService.OpenOptions(
        message: "Choose a theme file (Thurm's TOML, or an iTerm2-style palette).",
        allowsMultipleSelection: false,
        canChooseFiles: true,
        canChooseDirectories: false
    )

    /// Presents the theme-file open panel asynchronously as a sheet on `window` when available.
    func chooseThemeFile(completion: @escaping @MainActor (String?) -> Void) {
        filePanelService.open(options: Self.themeFileOpenOptions, window: window) { urls in
            completion(urls?.first?.path)
        }
    }

    /// Presents the theme-file open panel as a sheet on `window` and commits the chosen path
    /// into the requested light/dark slot while preserving the latest sibling slot value.
    func chooseThemeFile(forKey key: String, isLight: Bool, fallbackText: String) {
        chooseThemeFile { [weak self] path in
            guard let self, let path else { return }
            let latest = ColorThemeSpec.parse(self.setting(key)?.text ?? fallbackText)
            let encoded = isLight
                ? ColorThemeSpec.encode(light: path, dark: latest.dark)
                : ColorThemeSpec.encode(light: latest.light, dark: path)
            self.commit(key, encoded)
        }
    }

    /// The color a theme gives `key`, for a color that is not set.
    func themeColor(for key: String) -> NSColor? {
        let theme = SessionManager.shared.config.theme
        switch key {
        case "colors.foreground": return colorFromRGB(theme.foreground)
        case "colors.background": return colorFromRGB(theme.background)
        case "colors.cursor": return colorFromRGB(theme.cursor)
        case "colors.cursor_text": return colorFromRGB(theme.cursorText)
        case "colors.selection_foreground": return colorFromRGB(theme.selectionForeground)
        case "colors.selection_background": return colorFromRGB(theme.selectionBackground)
        default: return nil
        }
    }
}
