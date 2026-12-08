import AppKit
import CoreText
import CThurm
import Foundation
import Observation

// MARK: - Font Catalog (off-@MainActor CoreText enumeration)

/// Cached, off-`@MainActor` font catalog built from CoreText descriptors without instantiating
/// hundreds of `NSFont` objects on the UI thread.
@MainActor
@Observable
final class FontCatalog {
    struct FaceEntry: Equatable, Hashable, Sendable {
        let name: String
        let style: String
        let title: String
        let isItalic: Bool
    }

    struct Snapshot: Equatable, Sendable {
        var monospaced: [String] = []
        var other: [String] = []
        var facesByFamily: [String: [FaceEntry]] = [:]
        var stylesByFamily: [String: [String]] = [:]
        var isLoaded = false
    }

    static let shared = FontCatalog()

    private(set) var snapshot = Snapshot()
    @ObservationIgnored private var loadTask: Task<Void, Never>?

    deinit {
        loadTask?.cancel()
    }

    func loadIfNeeded() {
        guard !snapshot.isLoaded, loadTask == nil else { return }
        loadTask = Task.detached(priority: .userInitiated) { [weak self] in
            guard let built = Self.buildSnapshot(), !Task.isCancelled else {
                await self?.clearLoadTaskIfCancelled()
                return
            }
            await self?.finishLoad(built)
        }
    }

    private func finishLoad(_ built: Snapshot) {
        guard !Task.isCancelled else {
            loadTask = nil
            return
        }
        snapshot = built
        loadTask = nil
    }

    private func clearLoadTaskIfCancelled() {
        loadTask = nil
    }

    func faces(of family: String) -> [FaceEntry] {
        guard !family.isEmpty else { return [] }
        if snapshot.isLoaded {
            return snapshot.facesByFamily[family] ?? []
        }
        return Self.loadFamilyFaces(family: family)
    }

    func styles(of family: String) -> [String] {
        guard !family.isEmpty else { return [] }
        if snapshot.isLoaded {
            return snapshot.stylesByFamily[family] ?? []
        }
        return Self.uprightStyles(from: Self.loadFamilyFaces(family: family))
    }

    nonisolated static func filterFamilies(_ families: [String], query: String) -> [String] {
        let q = query.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !q.isEmpty else { return families }
        return families.filter { $0.localizedCaseInsensitiveContains(q) }
    }

    nonisolated static func filterFaces(_ faces: [FaceEntry], query: String) -> [FaceEntry] {
        let q = query.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !q.isEmpty else { return faces }
        return faces.filter {
            $0.title.localizedCaseInsensitiveContains(q)
                || $0.name.localizedCaseInsensitiveContains(q)
                || $0.style.localizedCaseInsensitiveContains(q)
        }
    }

    nonisolated static func buildSnapshot(
        isCancelled: () -> Bool = { Task.isCancelled }
    ) -> Snapshot? {
        guard !isCancelled() else { return nil }
        let collection = CTFontCollectionCreateFromAvailableFonts(nil)
        guard !isCancelled() else { return nil }
        let descriptors = (CTFontCollectionCreateMatchingFontDescriptors(collection) as? [CTFontDescriptor]) ?? []

        var monoFamilies = Set<String>()
        var allFamilies = Set<String>()
        var facesByFamily: [String: [FaceEntry]] = [:]
        var seenFacesByFamily: [String: Set<String>] = [:]

        for descriptor in descriptors {
            guard !isCancelled() else { return nil }
            guard let family = CTFontDescriptorCopyAttribute(descriptor, kCTFontFamilyNameAttribute) as? String,
                  let name = CTFontDescriptorCopyAttribute(descriptor, kCTFontNameAttribute) as? String
            else { continue }

            let style = (CTFontDescriptorCopyAttribute(descriptor, kCTFontStyleNameAttribute) as? String) ?? name
            let traits = CTFontDescriptorCopyAttribute(descriptor, kCTFontTraitsAttribute) as? [CFString: Any]
            let symRaw = (traits?[kCTFontSymbolicTrait] as? NSNumber)?.uint32Value ?? 0
            let symbolic = CTFontSymbolicTraits(rawValue: symRaw)

            allFamilies.insert(family)
            if symbolic.contains(.traitMonoSpace) {
                monoFamilies.insert(family)
            }

            if seenFacesByFamily[family, default: []].insert(name).inserted {
                let entry = FaceEntry(
                    name: name,
                    style: style,
                    title: "\(family) \(style)",
                    isItalic: symbolic.contains(.traitItalic)
                )
                facesByFamily[family, default: []].append(entry)
            }
        }

        guard !isCancelled() else { return nil }
        let monospaced = monoFamilies.sorted {
            $0.localizedStandardCompare($1) == .orderedAscending
        }
        guard !isCancelled() else { return nil }
        let other = allFamilies.subtracting(monoFamilies).sorted {
            $0.localizedStandardCompare($1) == .orderedAscending
        }

        for family in facesByFamily.keys {
            guard !isCancelled() else { return nil }
            facesByFamily[family]?.sort {
                let cmp = $0.style.localizedStandardCompare($1.style)
                return cmp == .orderedSame
                    ? $0.name.localizedStandardCompare($1.name) == .orderedAscending
                    : cmp == .orderedAscending
            }
        }

        var stylesByFamily: [String: [String]] = [:]
        stylesByFamily.reserveCapacity(facesByFamily.count)
        for (family, faces) in facesByFamily {
            guard !isCancelled() else { return nil }
            stylesByFamily[family] = uprightStyles(from: faces)
        }

        guard !isCancelled() else { return nil }
        return Snapshot(
            monospaced: monospaced,
            other: other,
            facesByFamily: facesByFamily,
            stylesByFamily: stylesByFamily,
            isLoaded: true
        )
    }

    private nonisolated static func loadFamilyFaces(family: String) -> [FaceEntry] {
        let attrs: [CFString: Any] = [kCTFontFamilyNameAttribute: family]
        let queryDesc = CTFontDescriptorCreateWithAttributes(attrs as CFDictionary)
        let mandatory = Set([kCTFontFamilyNameAttribute as String]) as CFSet
        let matches = (CTFontDescriptorCreateMatchingFontDescriptors(queryDesc, mandatory) as? [CTFontDescriptor]) ?? []
        var out: [FaceEntry] = []
        var seen = Set<String>()
        for descriptor in matches {
            guard let name = CTFontDescriptorCopyAttribute(descriptor, kCTFontNameAttribute) as? String else { continue }
            guard seen.insert(name).inserted else { continue }
            let style = (CTFontDescriptorCopyAttribute(descriptor, kCTFontStyleNameAttribute) as? String) ?? name
            let traits = CTFontDescriptorCopyAttribute(descriptor, kCTFontTraitsAttribute) as? [CFString: Any]
            let symRaw = (traits?[kCTFontSymbolicTrait] as? NSNumber)?.uint32Value ?? 0
            let symbolic = CTFontSymbolicTraits(rawValue: symRaw)
            out.append(FaceEntry(
                name: name,
                style: style,
                title: "\(family) \(style)",
                isItalic: symbolic.contains(.traitItalic)
            ))
        }
        out.sort {
            let cmp = $0.style.localizedStandardCompare($1.style)
            return cmp == .orderedSame
                ? $0.name.localizedStandardCompare($1.name) == .orderedAscending
                : cmp == .orderedAscending
        }
        return out
    }

    private nonisolated static func uprightStyles(from faces: [FaceEntry]) -> [String] {
        var seen = Set<String>()
        var styles: [String] = []
        for face in faces where !face.isItalic {
            if seen.insert(face.style).inserted {
                styles.append(face.style)
            }
        }
        return styles
    }
}

// MARK: - Theme Catalog (off-@MainActor swatch cache + search filter)

@MainActor
@Observable
final class ThemeCatalog {
    struct Swatch: Equatable, Sendable {
        let background: UInt32
        let foreground: UInt32
        let accent: UInt32
        let secondary: UInt32
        let isDark: Bool

        static func from(_ theme: Theme) -> Swatch {
            let accent = ChromeColors.accentRGB(
                background: theme.background,
                foreground: theme.foreground,
                cursor: theme.cursor,
                palette: theme.palette,
                p3: false
            ) ?? (theme.palette.count > 4 ? theme.palette[4] : theme.cursor)
            let secondary = theme.palette.count > 2 ? theme.palette[2] : (theme.palette.count > 1 ? theme.palette[1] : theme.foreground)
            return Swatch(
                background: theme.background,
                foreground: theme.foreground,
                accent: accent,
                secondary: secondary,
                isDark: theme.isDark
            )
        }
    }

    static let shared = ThemeCatalog()
    private static let lazyBatchSize = 40

    private(set) var swatches: [String: Swatch] = [:]
    @ObservationIgnored private var loadedNames = Set<String>()
    @ObservationIgnored private var pendingNames: [String] = []
    @ObservationIgnored private var pendingSet = Set<String>()
    @ObservationIgnored private var loadTask: Task<Void, Never>?

    deinit {
        loadTask?.cancel()
    }

    /// Updates or inserts the cached swatch immediately (e.g. after saving/overwriting a custom theme).
    func update(theme: Theme) {
        swatches[theme.name] = Swatch.from(theme)
        loadedNames.insert(theme.name)
    }

    /// Clears cached state for `name` so the next lookup reloads it from disk/core.
    func invalidate(name: String) {
        swatches.removeValue(forKey: name)
        loadedNames.remove(name)
    }

    /// Loads swatches for specific theme names/paths without dropping requests when a batch is in flight.
    func loadSwatches(for names: [String]) {
        enqueue(names: names)
    }

    /// Lazily loads the full theme catalog in chunked background batches (used only when opening a picker).
    func loadCatalogLazily(for choices: [ThemeChoice]) {
        enqueue(names: choices.map(\.name))
    }

    private func enqueue(names: [String]) {
        for name in names where !name.isEmpty {
            guard !loadedNames.contains(name), swatches[name] == nil, pendingSet.insert(name).inserted else {
                continue
            }
            pendingNames.append(name)
        }
        drainPendingIfNeeded()
    }

    private func drainPendingIfNeeded() {
        guard loadTask == nil, !pendingNames.isEmpty else { return }
        let chunk = Array(pendingNames.prefix(Self.lazyBatchSize))
        pendingNames.removeFirst(chunk.count)
        for name in chunk {
            pendingSet.remove(name)
        }

        loadTask = Task.detached(priority: .utility) { [weak self] in
            var batch: [String: Swatch] = [:]
            batch.reserveCapacity(chunk.count)
            for name in chunk {
                if Task.isCancelled { return }
                if let theme = Self.loadThemeOffMain(named: name) {
                    batch[name] = Swatch.from(theme)
                }
            }
            guard !Task.isCancelled else { return }
            await self?.finishBatch(chunk: chunk, batch: batch)
        }
    }

    private func finishBatch(chunk: [String], batch: [String: Swatch]) {
        guard !Task.isCancelled else { return }
        loadedNames.formUnion(chunk)
        for (k, v) in batch where swatches[k] == nil {
            swatches[k] = v
        }
        loadTask = nil
        drainPendingIfNeeded()
    }

    func swatch(for name: String) -> Swatch? {
        swatches[name]
    }

    nonisolated static func filterChoices(_ choices: [ThemeChoice], current: String, query: String) -> [ThemeChoice] {
        let base: [ThemeChoice]
        if !current.isEmpty, !choices.contains(where: { $0.name == current }) {
            base = [ThemeChoice(name: current, dark: true, own: false)] + choices
        } else {
            base = choices
        }
        let q = query.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !q.isEmpty else { return base }
        return base.filter { choice in
            if choice.name.localizedCaseInsensitiveContains(q) { return true }
            if choice.name.contains("/") {
                let title = URL(fileURLWithPath: choice.name).deletingPathExtension().lastPathComponent
                return title.localizedCaseInsensitiveContains(q)
            }
            return false
        }
    }

    private nonisolated static func loadThemeOffMain(named name: String) -> Theme? {
        let text: String? = name.withCString { ptr in
            guard let raw = thurm_theme_json(ptr) else { return nil }
            let out = String(cString: raw)
            thurm_string_free(raw)
            return out
        }
        guard let text, let dict = JSON.decode(text) as? [String: Any] else { return nil }
        return Theme(json: dict)
    }
}

// MARK: - Color Picker Debouncer

/// Coalesces continuous color-picker drag updates so `thurm_settings_set` + config reloads do
/// not fire at 60Hz while dragging.
@MainActor
final class ColorCommitDebouncer {
    typealias Scheduler = @MainActor (_ delay: TimeInterval, _ action: @escaping @MainActor () -> Void) -> () -> Void

    private let delay: TimeInterval
    private let schedule: Scheduler
    private let onCommit: (String, Any) -> Void
    private nonisolated(unsafe) var cancelPending: (() -> Void)?
    private var pendingCommit: (key: String, hex: String)?

    var hasPendingCommit: Bool { pendingCommit != nil }

    deinit {
        cancelPending?()
    }

    init(
        delay: TimeInterval = 0.15,
        schedule: @escaping Scheduler = ColorCommitDebouncer.defaultScheduler,
        onCommit: @escaping (String, Any) -> Void
    ) {
        self.delay = delay
        self.schedule = schedule
        self.onCommit = onCommit
    }

    static func defaultScheduler(delay: TimeInterval, action: @escaping @MainActor () -> Void) -> () -> Void {
        let work = DispatchWorkItem {
            MainActor.assumeIsolated {
                action()
            }
        }
        DispatchQueue.main.asyncAfter(deadline: .now() + delay, execute: work)
        return { work.cancel() }
    }

    func scheduleCommit(key: String, hex: String, savedHex: String?) {
        if let savedHex, savedHex == hex {
            cancel()
            return
        }
        cancelPending?()
        pendingCommit = (key: key, hex: hex)
        cancelPending = schedule(delay) { [weak self] in
            guard let self, let pending = self.pendingCommit, pending.key == key, pending.hex == hex else { return }
            self.pendingCommit = nil
            self.cancelPending = nil
            self.onCommit(key, hex)
        }
    }

    func commitImmediately(key: String, value: Any) {
        cancel()
        onCommit(key, value)
    }

    func flushIfPending() {
        guard let pending = pendingCommit else { return }
        cancel()
        onCommit(pending.key, pending.hex)
    }

    func cancel() {
        cancelPending?()
        cancelPending = nil
        pendingCommit = nil
    }
}

// MARK: - Selective Config Reload Impact

/// Computes which expensive subsystems actually need invalidation when `AppConfig` reloads.
struct ConfigReloadImpact: Equatable, Sendable {
    let invalidateFontShaper: Bool
    let updatePaneMetrics: Bool
    let invalidatePaneIcons: Bool
    let themeChanged: Bool

    static let all = ConfigReloadImpact(
        invalidateFontShaper: true,
        updatePaneMetrics: true,
        invalidatePaneIcons: true,
        themeChanged: true
    )

    @MainActor
    static func diff(old: AppConfig, new: AppConfig) -> ConfigReloadImpact {
        let fontChanged = old.fontFamily != new.fontFamily
            || old.fontStyle != new.fontStyle
            || old.fontSize != new.fontSize
            || old.lineHeight != new.lineHeight
            || old.letterSpacing != new.letterSpacing
            || old.fontFallback != new.fontFallback
            || old.fontFamilyBold != new.fontFamilyBold
            || old.fontFamilyItalic != new.fontFamilyItalic
            || old.fontFamilyBoldItalic != new.fontFamilyBoldItalic
            || old.fontThicken != new.fontThicken
            || old.thickenStrength != new.thickenStrength
            || old.nerdFontSymbols != new.nerdFontSymbols
            || old.fontFeatures != new.fontFeatures

        let metricsChanged = fontChanged
            || old.paddingX != new.paddingX
            || old.paddingY != new.paddingY
            || old.terminalAnchor != new.terminalAnchor

        let themeChanged = old.theme != new.theme
            || old.displayP3 != new.displayP3

        let iconsChanged = themeChanged
            || old.themeIcons != new.themeIcons
            || old.programMarks != new.programMarks
            || old.opacity != new.opacity

        return ConfigReloadImpact(
            invalidateFontShaper: fontChanged,
            updatePaneMetrics: metricsChanged,
            invalidatePaneIcons: iconsChanged,
            themeChanged: themeChanged
        )
    }
}

// MARK: - Cached SF Symbol Resolution

extension SettingsSectionIcons {
    @MainActor
    private static var resolvedSymbolCache: [String: String] = [:]

    @MainActor
    static func resolvedSymbol(for section: String) -> String {
        if let hit = resolvedSymbolCache[section] {
            return hit
        }
        let candidate = symbol(for: section)
        let resolved: String
        if NSImage(systemSymbolName: candidate, accessibilityDescription: nil) != nil {
            resolved = candidate
        } else if section == "ai", NSImage(systemSymbolName: "sparkles", accessibilityDescription: nil) != nil {
            resolved = "sparkles"
        } else {
            resolved = "gearshape"
        }
        resolvedSymbolCache[section] = resolved
        return resolved
    }
}
