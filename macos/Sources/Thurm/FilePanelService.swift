import AppKit
import UniformTypeIdentifiers

@MainActor
protocol FilePanelPresenting: AnyObject {
    func presentOpen(
        options: FilePanelService.OpenOptions,
        mode: FilePanelService.PresentationMode,
        completion: @escaping @MainActor ([URL]?) -> Void
    )
    func presentSave(
        options: FilePanelService.SaveOptions,
        mode: FilePanelService.PresentationMode,
        completion: @escaping @MainActor (URL?) -> Void
    )
}

@MainActor
final class AppKitFilePanelPresenter: FilePanelPresenting {
    func presentOpen(
        options: FilePanelService.OpenOptions,
        mode: FilePanelService.PresentationMode,
        completion: @escaping @MainActor ([URL]?) -> Void
    ) {
        let panel = NSOpenPanel()
        FilePanelService.configure(panel, with: options)
        switch mode {
        case .sheet(let window):
            panel.beginSheetModal(for: window) { response in
                MainActor.assumeIsolated {
                    let result = Self.openResult(for: response, urls: panel.urls)
                    panel.orderOut(nil)
                    completion(result)
                }
            }
        case .modeless:
            panel.begin { response in
                MainActor.assumeIsolated {
                    completion(Self.openResult(for: response, urls: panel.urls))
                }
            }
        }
    }

    func presentSave(
        options: FilePanelService.SaveOptions,
        mode: FilePanelService.PresentationMode,
        completion: @escaping @MainActor (URL?) -> Void
    ) {
        let panel = NSSavePanel()
        FilePanelService.configure(panel, with: options)
        switch mode {
        case .sheet(let window):
            panel.beginSheetModal(for: window) { response in
                MainActor.assumeIsolated {
                    let result = Self.saveResult(for: response, url: panel.url)
                    panel.orderOut(nil)
                    completion(result)
                }
            }
        case .modeless:
            panel.begin { response in
                MainActor.assumeIsolated {
                    completion(Self.saveResult(for: response, url: panel.url))
                }
            }
        }
    }

    static func openResult(for response: NSApplication.ModalResponse, urls: [URL]) -> [URL]? {
        guard response == .OK, !urls.isEmpty else { return nil }
        return urls
    }

    static func saveResult(for response: NSApplication.ModalResponse, url: URL?) -> URL? {
        guard response == .OK else { return nil }
        return url
    }
}

/// Centralized, sheet-capable AppKit file-panel presentation service.
///
/// Presents asynchronously via `beginSheetModal(for:)` whenever a non-sheet-busy parent window is
/// available so unrelated windows stay interactive, and falls back to modeless `begin` when no
/// eligible parent window exists (headless, menu-bar, hidden/miniaturized, or sheet-busy).
@MainActor
final class FilePanelService {
    static let shared = FilePanelService()

    struct OpenOptions: Equatable, Sendable {
        var title: String?
        var message: String?
        var prompt: String?
        var directoryURL: URL?
        var allowedContentTypes: [UTType]?
        var allowsMultipleSelection: Bool
        var canChooseFiles: Bool
        var canChooseDirectories: Bool
        var canCreateDirectories: Bool?
        var showsHiddenFiles: Bool?
        var resolvesAliases: Bool?

        init(
            title: String? = nil,
            message: String? = nil,
            prompt: String? = nil,
            directoryURL: URL? = nil,
            allowedContentTypes: [UTType]? = nil,
            allowsMultipleSelection: Bool = false,
            canChooseFiles: Bool = true,
            canChooseDirectories: Bool = false,
            canCreateDirectories: Bool? = nil,
            showsHiddenFiles: Bool? = nil,
            resolvesAliases: Bool? = nil
        ) {
            self.title = title
            self.message = message
            self.prompt = prompt
            self.directoryURL = directoryURL
            self.allowedContentTypes = allowedContentTypes
            self.allowsMultipleSelection = allowsMultipleSelection
            self.canChooseFiles = canChooseFiles
            self.canChooseDirectories = canChooseDirectories
            self.canCreateDirectories = canCreateDirectories
            self.showsHiddenFiles = showsHiddenFiles
            self.resolvesAliases = resolvesAliases
        }
    }

    struct SaveOptions: Equatable, Sendable {
        var title: String?
        var message: String?
        var prompt: String?
        var directoryURL: URL?
        var allowedContentTypes: [UTType]?
        var allowsOtherFileTypes: Bool?
        var canCreateDirectories: Bool
        var showsHiddenFiles: Bool?
        var nameFieldStringValue: String?
        var isExtensionHidden: Bool?

        init(
            title: String? = nil,
            message: String? = nil,
            prompt: String? = nil,
            directoryURL: URL? = nil,
            allowedContentTypes: [UTType]? = nil,
            allowsOtherFileTypes: Bool? = nil,
            canCreateDirectories: Bool = true,
            showsHiddenFiles: Bool? = nil,
            nameFieldStringValue: String? = nil,
            isExtensionHidden: Bool? = nil
        ) {
            self.title = title
            self.message = message
            self.prompt = prompt
            self.directoryURL = directoryURL
            self.allowedContentTypes = allowedContentTypes
            self.allowsOtherFileTypes = allowsOtherFileTypes
            self.canCreateDirectories = canCreateDirectories
            self.showsHiddenFiles = showsHiddenFiles
            self.nameFieldStringValue = nameFieldStringValue
            self.isExtensionHidden = isExtensionHidden
        }
    }

    struct WindowSheetEligibility: Equatable, Sendable {
        let isVisible: Bool
        let isMiniaturized: Bool
        let hasAttachedSheet: Bool
        let isSheet: Bool
        let isDisallowedUtilityPanel: Bool

        var canHostSheet: Bool {
            isVisible && !isMiniaturized && !hasAttachedSheet && !isSheet && !isDisallowedUtilityPanel
        }

        @MainActor
        init(window: NSWindow) {
            self.isVisible = window.isVisible
            self.isMiniaturized = window.isMiniaturized
            self.hasAttachedSheet = window.attachedSheet != nil
            self.isSheet = window.isSheet
            self.isDisallowedUtilityPanel =
                window is NSSavePanel || window is NSColorPanel || window is NSFontPanel
        }

        init(
            isVisible: Bool,
            isMiniaturized: Bool,
            hasAttachedSheet: Bool,
            isSheet: Bool = false,
            isDisallowedUtilityPanel: Bool = false
        ) {
            self.isVisible = isVisible
            self.isMiniaturized = isMiniaturized
            self.hasAttachedSheet = hasAttachedSheet
            self.isSheet = isSheet
            self.isDisallowedUtilityPanel = isDisallowedUtilityPanel
        }
    }

    enum PresentationMode: Equatable {
        case sheet(NSWindow)
        case modeless
    }

    typealias KeyWindowProvider = @MainActor () -> NSWindow?
    typealias WindowEligibilityEvaluator = @MainActor (NSWindow) -> WindowSheetEligibility

    var presenter: any FilePanelPresenting
    var keyWindowProvider: KeyWindowProvider
    var eligibilityEvaluator: WindowEligibilityEvaluator

    init(
        presenter: any FilePanelPresenting = AppKitFilePanelPresenter(),
        keyWindowProvider: @escaping KeyWindowProvider = { NSApp?.keyWindow },
        eligibilityEvaluator: @escaping WindowEligibilityEvaluator = { WindowSheetEligibility(window: $0) }
    ) {
        self.presenter = presenter
        self.keyWindowProvider = keyWindowProvider
        self.eligibilityEvaluator = eligibilityEvaluator
    }

    /// Resolves whether a panel should attach as a sheet to `explicitWindow` (or `keyWindowProvider`
    /// when `explicitWindow` is nil) or fall back to modeless presentation.
    func resolvePresentation(for explicitWindow: NSWindow?) -> PresentationMode {
        guard let candidate = explicitWindow ?? keyWindowProvider(),
              eligibilityEvaluator(candidate).canHostSheet
        else {
            return .modeless
        }
        return .sheet(candidate)
    }

    func open(
        options: OpenOptions = OpenOptions(),
        window: NSWindow? = nil,
        completion: @escaping @MainActor ([URL]?) -> Void
    ) {
        let mode = resolvePresentation(for: window)
        presenter.presentOpen(options: options, mode: mode, completion: completion)
    }

    func save(
        options: SaveOptions = SaveOptions(),
        window: NSWindow? = nil,
        completion: @escaping @MainActor (URL?) -> Void
    ) {
        let mode = resolvePresentation(for: window)
        presenter.presentSave(options: options, mode: mode, completion: completion)
    }

    static func configure(_ panel: NSOpenPanel, with options: OpenOptions) {
        if let title = options.title { panel.title = title }
        if let message = options.message { panel.message = message }
        if let prompt = options.prompt { panel.prompt = prompt }
        if let directoryURL = options.directoryURL { panel.directoryURL = directoryURL }
        if let allowedContentTypes = options.allowedContentTypes {
            panel.allowedContentTypes = allowedContentTypes
        }
        panel.allowsMultipleSelection = options.allowsMultipleSelection
        panel.canChooseFiles = options.canChooseFiles
        panel.canChooseDirectories = options.canChooseDirectories
        if let canCreateDirectories = options.canCreateDirectories {
            panel.canCreateDirectories = canCreateDirectories
        }
        if let showsHiddenFiles = options.showsHiddenFiles {
            panel.showsHiddenFiles = showsHiddenFiles
        }
        if let resolvesAliases = options.resolvesAliases {
            panel.resolvesAliases = resolvesAliases
        }
    }

    static func configure(_ panel: NSSavePanel, with options: SaveOptions) {
        if let title = options.title { panel.title = title }
        if let message = options.message { panel.message = message }
        if let prompt = options.prompt { panel.prompt = prompt }
        if let directoryURL = options.directoryURL { panel.directoryURL = directoryURL }
        if let allowedContentTypes = options.allowedContentTypes {
            panel.allowedContentTypes = allowedContentTypes
        }
        if let allowsOtherFileTypes = options.allowsOtherFileTypes {
            panel.allowsOtherFileTypes = allowsOtherFileTypes
        }
        panel.canCreateDirectories = options.canCreateDirectories
        if let showsHiddenFiles = options.showsHiddenFiles {
            panel.showsHiddenFiles = showsHiddenFiles
        }
        if let nameFieldStringValue = options.nameFieldStringValue {
            panel.nameFieldStringValue = nameFieldStringValue
        }
        if let isExtensionHidden = options.isExtensionHidden {
            panel.isExtensionHidden = isExtensionHidden
        }
    }
}
