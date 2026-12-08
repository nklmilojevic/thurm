import AppKit
import os
import UniformTypeIdentifiers
import XCTest
@testable import Thurm

@MainActor
private final class MockSheetWindow: NSWindow {
    var stubIsVisible: Bool
    var stubIsMiniaturized: Bool
    var stubAttachedSheet: NSWindow?
    var stubIsSheet: Bool

    init(
        isVisible: Bool = true,
        isMiniaturized: Bool = false,
        attachedSheet: NSWindow? = nil,
        isSheet: Bool = false
    ) {
        self.stubIsVisible = isVisible
        self.stubIsMiniaturized = isMiniaturized
        self.stubAttachedSheet = attachedSheet
        self.stubIsSheet = isSheet
        super.init(
            contentRect: NSRect(x: 0, y: 0, width: 320, height: 200),
            styleMask: [.titled, .closable],
            backing: .buffered,
            defer: true
        )
    }

    override var isVisible: Bool { stubIsVisible }
    override var isMiniaturized: Bool { stubIsMiniaturized }
    override var attachedSheet: NSWindow? { stubAttachedSheet }
    override var isSheet: Bool { stubIsSheet }
}

@MainActor
private final class RecordingFilePanelPresenter: FilePanelPresenting {
    struct OpenCall {
        let options: FilePanelService.OpenOptions
        let mode: FilePanelService.PresentationMode
        let completion: @MainActor ([URL]?) -> Void
    }

    struct SaveCall {
        let options: FilePanelService.SaveOptions
        let mode: FilePanelService.PresentationMode
        let completion: @MainActor (URL?) -> Void
    }

    var openCalls: [OpenCall] = []
    var saveCalls: [SaveCall] = []

    var autoCompleteOpenResult: [URL]?
    var autoCompleteOpenEnabled = false
    var autoCompleteSaveResult: URL?
    var autoCompleteSaveEnabled = false

    func presentOpen(
        options: FilePanelService.OpenOptions,
        mode: FilePanelService.PresentationMode,
        completion: @escaping @MainActor ([URL]?) -> Void
    ) {
        openCalls.append(OpenCall(options: options, mode: mode, completion: completion))
        if autoCompleteOpenEnabled {
            completion(autoCompleteOpenResult)
        }
    }

    func presentSave(
        options: FilePanelService.SaveOptions,
        mode: FilePanelService.PresentationMode,
        completion: @escaping @MainActor (URL?) -> Void
    ) {
        saveCalls.append(SaveCall(options: options, mode: mode, completion: completion))
        if autoCompleteSaveEnabled {
            completion(autoCompleteSaveResult)
        }
    }
}

@MainActor
final class AuditR2MacOSFilePanelServiceTests: XCTestCase {

    // MARK: - Window Resolution & Sheet Eligibility

    func testResolvePresentationPrefersExplicitEligibleWindowOverKeyWindow() {
        let explicit = MockSheetWindow(isVisible: true)
        let key = MockSheetWindow(isVisible: true)
        let service = FilePanelService(
            presenter: RecordingFilePanelPresenter(),
            keyWindowProvider: { key }
        )

        XCTAssertEqual(service.resolvePresentation(for: explicit), .sheet(explicit))
    }

    func testResolvePresentationFallsBackToModelessWhenExplicitWindowHasAttachedSheet() {
        let activeSheet = MockSheetWindow(isVisible: true)
        let busyExplicit = MockSheetWindow(isVisible: true, attachedSheet: activeSheet)
        let unrelatedKey = MockSheetWindow(isVisible: true)
        let service = FilePanelService(
            presenter: RecordingFilePanelPresenter(),
            keyWindowProvider: { unrelatedKey }
        )

        // Must neither attach a second sheet to busyExplicit nor steal unrelatedKey.
        XCTAssertEqual(service.resolvePresentation(for: busyExplicit), .modeless)
    }

    func testResolvePresentationFallsBackToModelessWhenExplicitWindowHiddenOrMiniaturized() {
        let hidden = MockSheetWindow(isVisible: false)
        let miniaturized = MockSheetWindow(isVisible: true, isMiniaturized: true)
        let unrelatedKey = MockSheetWindow(isVisible: true)
        let service = FilePanelService(
            presenter: RecordingFilePanelPresenter(),
            keyWindowProvider: { unrelatedKey }
        )

        XCTAssertEqual(service.resolvePresentation(for: hidden), .modeless)
        XCTAssertEqual(service.resolvePresentation(for: miniaturized), .modeless)
    }

    func testResolvePresentationDefaultsToKeyWindowWhenExplicitWindowIsNil() {
        let key = MockSheetWindow(isVisible: true)
        let service = FilePanelService(
            presenter: RecordingFilePanelPresenter(),
            keyWindowProvider: { key }
        )

        XCTAssertEqual(service.resolvePresentation(for: nil), .sheet(key))
    }

    func testResolvePresentationFallsBackToModelessWhenKeyWindowBusyOrAbsent() {
        let busyKey = MockSheetWindow(isVisible: true, attachedSheet: MockSheetWindow())
        let busyService = FilePanelService(
            presenter: RecordingFilePanelPresenter(),
            keyWindowProvider: { busyKey }
        )
        XCTAssertEqual(busyService.resolvePresentation(for: nil), .modeless)

        let headlessService = FilePanelService(
            presenter: RecordingFilePanelPresenter(),
            keyWindowProvider: { nil }
        )
        XCTAssertEqual(headlessService.resolvePresentation(for: nil), .modeless)

        // Active modal sheets (e.g. ImportWireGuardSheet, NewTaskSheet, lightbox) must not stack a
        // nested sheet on top of themselves; they fall back to modeless presentation.
        let activeModalSheet = MockSheetWindow(isVisible: true, isSheet: true)
        let nestedSheetService = FilePanelService(
            presenter: RecordingFilePanelPresenter(),
            keyWindowProvider: { activeModalSheet }
        )
        XCTAssertEqual(nestedSheetService.resolvePresentation(for: nil), .modeless)
        XCTAssertEqual(nestedSheetService.resolvePresentation(for: activeModalSheet), .modeless)
    }

    func testWindowSheetEligibilityRejectsSystemUtilityPanelsAndUnorderedWindows() {
        let unordered = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 200, height: 150),
            styleMask: [.titled],
            backing: .buffered,
            defer: true
        )
        XCTAssertFalse(FilePanelService.WindowSheetEligibility(window: unordered).canHostSheet)

        let openPanel = NSOpenPanel()
        let openEligibility = FilePanelService.WindowSheetEligibility(window: openPanel)
        XCTAssertTrue(openEligibility.isDisallowedUtilityPanel)
        XCTAssertFalse(openEligibility.canHostSheet)

        let savePanel = NSSavePanel()
        let saveEligibility = FilePanelService.WindowSheetEligibility(window: savePanel)
        XCTAssertTrue(saveEligibility.isDisallowedUtilityPanel)
        XCTAssertFalse(saveEligibility.canHostSheet)

        let explicitEligibility = FilePanelService.WindowSheetEligibility(
            isVisible: true,
            isMiniaturized: false,
            hasAttachedSheet: false,
            isDisallowedUtilityPanel: true
        )
        XCTAssertFalse(explicitEligibility.canHostSheet)
    }

    // MARK: - Panel Configuration & Result Normalization

    func testConfigureOpenPanelAppliesAllOptions() {
        let panel = NSOpenPanel()
        let dirURL = URL(fileURLWithPath: "/tmp", isDirectory: true)
        let options = FilePanelService.OpenOptions(
            title: "Select Config",
            message: "Pick one or more files",
            prompt: "Choose",
            directoryURL: dirURL,
            allowedContentTypes: [.json, .plainText],
            allowsMultipleSelection: true,
            canChooseFiles: true,
            canChooseDirectories: true,
            canCreateDirectories: true,
            showsHiddenFiles: true,
            resolvesAliases: false
        )

        FilePanelService.configure(panel, with: options)

        XCTAssertEqual(panel.title, "Select Config")
        XCTAssertEqual(panel.message, "Pick one or more files")
        XCTAssertEqual(panel.prompt, "Choose")
        XCTAssertEqual(panel.directoryURL?.standardizedFileURL, dirURL.standardizedFileURL)
        XCTAssertEqual(panel.allowedContentTypes, [.json, .plainText])
        XCTAssertTrue(panel.allowsMultipleSelection)
        XCTAssertTrue(panel.canChooseFiles)
        XCTAssertTrue(panel.canChooseDirectories)
        XCTAssertTrue(panel.canCreateDirectories)
        XCTAssertTrue(panel.showsHiddenFiles)
        XCTAssertFalse(panel.resolvesAliases)
    }

    func testConfigureSavePanelAppliesAllOptions() {
        let panel = NSSavePanel()
        let dirURL = URL(fileURLWithPath: "/tmp", isDirectory: true)
        let options = FilePanelService.SaveOptions(
            title: "Export Replay",
            message: "Choose destination",
            prompt: "Export",
            directoryURL: dirURL,
            allowedContentTypes: [.plainText],
            allowsOtherFileTypes: true,
            canCreateDirectories: false,
            showsHiddenFiles: true,
            nameFieldStringValue: "session.cast",
            isExtensionHidden: false
        )

        FilePanelService.configure(panel, with: options)

        XCTAssertEqual(panel.title, "Export Replay")
        XCTAssertEqual(panel.message, "Choose destination")
        XCTAssertEqual(panel.prompt, "Export")
        XCTAssertEqual(panel.directoryURL?.standardizedFileURL, dirURL.standardizedFileURL)
        XCTAssertEqual(panel.allowedContentTypes, [.plainText])
        XCTAssertTrue(panel.allowsOtherFileTypes)
        XCTAssertFalse(panel.canCreateDirectories)
        XCTAssertTrue(panel.showsHiddenFiles)
        XCTAssertEqual(panel.nameFieldStringValue, "session.cast")
        XCTAssertFalse(panel.isExtensionHidden)
    }

    func testConfigureLeavesOptionalAppKitDefaultsWhenNil() {
        let openPanel = NSOpenPanel()
        let defaultOpenTitle = openPanel.title
        let defaultOpenPrompt = openPanel.prompt
        FilePanelService.configure(openPanel, with: FilePanelService.OpenOptions())
        XCTAssertEqual(openPanel.title, defaultOpenTitle)
        XCTAssertEqual(openPanel.prompt, defaultOpenPrompt)
        XCTAssertTrue(openPanel.canChooseFiles)
        XCTAssertFalse(openPanel.canChooseDirectories)
        XCTAssertFalse(openPanel.allowsMultipleSelection)

        let savePanel = NSSavePanel()
        let defaultSaveTitle = savePanel.title
        let defaultSavePrompt = savePanel.prompt
        FilePanelService.configure(savePanel, with: FilePanelService.SaveOptions())
        XCTAssertEqual(savePanel.title, defaultSaveTitle)
        XCTAssertEqual(savePanel.prompt, defaultSavePrompt)
        XCTAssertTrue(savePanel.canCreateDirectories)
    }

    func testAppKitResultNormalizationHandlesOKCancelAndEmptySelections() {
        let url = URL(fileURLWithPath: "/tmp/example.txt")
        XCTAssertEqual(AppKitFilePanelPresenter.openResult(for: .OK, urls: [url]), [url])
        XCTAssertNil(AppKitFilePanelPresenter.openResult(for: .OK, urls: []))
        XCTAssertNil(AppKitFilePanelPresenter.openResult(for: .cancel, urls: [url]))

        XCTAssertEqual(AppKitFilePanelPresenter.saveResult(for: .OK, url: url), url)
        XCTAssertNil(AppKitFilePanelPresenter.saveResult(for: .OK, url: nil))
        XCTAssertNil(AppKitFilePanelPresenter.saveResult(for: .cancel, url: url))
    }

    // MARK: - Service Dispatch & Completion Forwarding

    func testOpenAndSaveForwardModeOptionsAndDeliverConfirmOrCancel() {
        let presenter = RecordingFilePanelPresenter()
        let window = MockSheetWindow(isVisible: true)
        let service = FilePanelService(presenter: presenter, keyWindowProvider: { nil })

        let expectedOpenURLs = [URL(fileURLWithPath: "/tmp/a.png"), URL(fileURLWithPath: "/tmp/b.png")]
        var receivedOpen: [[URL]?] = []
        service.open(
            options: FilePanelService.OpenOptions(prompt: "Attach", allowsMultipleSelection: true),
            window: window
        ) { urls in
            receivedOpen.append(urls)
        }
        XCTAssertEqual(presenter.openCalls.count, 1)
        XCTAssertEqual(presenter.openCalls[0].mode, .sheet(window))
        XCTAssertEqual(presenter.openCalls[0].options.prompt, "Attach")
        XCTAssertTrue(presenter.openCalls[0].options.allowsMultipleSelection)
        presenter.openCalls[0].completion(expectedOpenURLs)
        XCTAssertEqual(receivedOpen.count, 1)
        XCTAssertEqual(receivedOpen[0], expectedOpenURLs)

        let expectedSaveURL = URL(fileURLWithPath: "/tmp/out.cast")
        var receivedSave: [URL?] = []
        service.save(
            options: FilePanelService.SaveOptions(nameFieldStringValue: "out.cast"),
            window: nil
        ) { url in
            receivedSave.append(url)
        }
        XCTAssertEqual(presenter.saveCalls.count, 1)
        XCTAssertEqual(presenter.saveCalls[0].mode, .modeless)
        XCTAssertEqual(presenter.saveCalls[0].options.nameFieldStringValue, "out.cast")
        presenter.saveCalls[0].completion(nil)
        XCTAssertEqual(receivedSave.count, 1)
        XCTAssertNil(receivedSave[0])

        service.save(
            options: FilePanelService.SaveOptions(nameFieldStringValue: "out.cast"),
            window: window
        ) { url in
            receivedSave.append(url)
        }
        XCTAssertEqual(presenter.saveCalls[1].mode, .sheet(window))
        presenter.saveCalls[1].completion(expectedSaveURL)
        XCTAssertEqual(receivedSave[1], expectedSaveURL)
    }

    // MARK: - Migrated Call-Site Regressions

    func testSettingsStoreChooseThemeFileRoutesAsSheetThroughFilePanelService() throws {
        let presenter = RecordingFilePanelPresenter()
        let window = MockSheetWindow(isVisible: true)
        let service = FilePanelService(presenter: presenter, keyWindowProvider: { nil })
        let store = SettingsStore(isDaemonConnectedProvider: { false })
        store.window = window
        store.filePanelService = service

        let themeURL = URL(fileURLWithPath: "/tmp/custom-theme.toml")
        var asyncResults: [String?] = []
        store.chooseThemeFile { asyncResults.append($0) }
        XCTAssertEqual(presenter.openCalls.count, 1)
        XCTAssertEqual(presenter.openCalls[0].mode, .sheet(window))
        XCTAssertEqual(presenter.openCalls[0].options, SettingsStore.themeFileOpenOptions)
        presenter.openCalls[0].completion([themeURL])
        XCTAssertEqual(asyncResults, [themeURL.path])

        // When Settings window already hosts a sheet, falls back cleanly to modeless.
        window.stubAttachedSheet = MockSheetWindow(isVisible: true)
        store.chooseThemeFile { asyncResults.append($0) }
        XCTAssertEqual(presenter.openCalls[1].mode, .modeless)
        presenter.openCalls[1].completion(nil)
        XCTAssertEqual(asyncResults, [themeURL.path, nil])

        // Slot-aware helper commits the chosen path while preserving the sibling slot and ignoring cancel.
        var committed: [(String, String)] = []
        store.onCommitForTesting = { key, value in
            if let text = value as? String {
                committed.append((key, text))
            }
        }
        window.stubAttachedSheet = nil
        store.chooseThemeFile(forKey: "colors.theme", isLight: true, fallbackText: "light:day,dark:night")
        XCTAssertEqual(presenter.openCalls[2].mode, .sheet(window))
        presenter.openCalls[2].completion([themeURL])
        XCTAssertEqual(committed.count, 1)
        XCTAssertEqual(committed[0].0, "colors.theme")
        XCTAssertEqual(committed[0].1, ColorThemeSpec.encode(light: themeURL.path, dark: "night"))

        store.chooseThemeFile(forKey: "colors.theme", isLight: false, fallbackText: "light:day,dark:night")
        presenter.openCalls[3].completion(nil)
        XCTAssertEqual(committed.count, 1)

        // If the document reloads and updates the sibling slot while the picker is open, the
        // latest sibling slot is preserved instead of being clobbered by stale fallbackText.
        let reloadedJSON = """
        {
          "config_path": "/tmp/config.toml",
          "overlay_path": "/tmp/settings.toml",
          "config_read_only": false,
          "overlay_exists": true,
          "sections": [{"id": "appearance", "label": "Appearance"}],
          "settings": [
            {
              "key": "colors.theme",
              "section": "appearance",
              "label": "Theme",
              "kind": "theme",
              "value": "light:day,dark:midnight",
              "default": "default",
              "file_value": null,
              "overlay_value": "light:day,dark:midnight",
              "source": "overlay",
              "doc": "Theme",
              "options": [],
              "min": null,
              "max": null,
              "row": null,
              "column": null,
              "warning": null
            }
          ],
          "warnings": [],
          "error": null
        }
        """
        store.chooseThemeFile(forKey: "colors.theme", isLight: true, fallbackText: "light:day,dark:night")
        let reloadedDoc = try XCTUnwrap(SettingsDocument(json: reloadedJSON))
        store.loadForTesting(reloadedDoc)
        presenter.openCalls[4].completion([themeURL])
        XCTAssertEqual(committed.count, 2)
        XCTAssertEqual(committed[1].1, ColorThemeSpec.encode(light: themeURL.path, dark: "midnight"))
    }

    func testWireGuardConfFileOpenOptionsConfiguresPanelWithConfUTType() {
        let options = WireGuardSettingsView.confFileOpenOptions
        XCTAssertEqual(options.message, "Choose a WireGuard .conf file to import.")
        XCTAssertTrue(options.canChooseFiles)
        XCTAssertFalse(options.canChooseDirectories)
        XCTAssertFalse(options.allowsMultipleSelection)
        if let confType = UTType(filenameExtension: "conf") {
            XCTAssertEqual(options.allowedContentTypes, [confType])
        }

        let panel = NSOpenPanel()
        FilePanelService.configure(panel, with: options)
        XCTAssertEqual(panel.message, "Choose a WireGuard .conf file to import.")
        XCTAssertTrue(panel.canChooseFiles)
        XCTAssertFalse(panel.canChooseDirectories)
        XCTAssertFalse(panel.allowsMultipleSelection)
        if let confType = UTType(filenameExtension: "conf") {
            XCTAssertEqual(panel.allowedContentTypes, [confType])
        }
    }

    func testNewTaskSheetBrowseRepositoryUpdatesModelRefreshesSamePathAndHandlesDealloc() async {
        let presenter = RecordingFilePanelPresenter()
        let keyWindow = MockSheetWindow(isVisible: true)
        let service = FilePanelService(presenter: presenter, keyWindowProvider: { keyWindow })

        var trustLoadPaths: [String] = []
        let model = NewTaskSheetModel(
            initialMode: .single,
            initialRepoPath: "/tmp/repo-a",
            initialHost: localHost,
            availableHosts: [localHost],
            presetsProvider: { _ in [] },
            trustLoader: { path in
                trustLoadPaths.append(path)
                return .empty
            }
        )
        let view = NewTaskSheetView(model: model, onCancel: {}, onLaunch: { _ in })

        // 1. Selecting a different directory updates model.repoPath.
        view.browseRepository(using: service)
        XCTAssertEqual(presenter.openCalls.count, 1)
        XCTAssertEqual(presenter.openCalls[0].mode, .sheet(keyWindow))
        XCTAssertFalse(presenter.openCalls[0].options.canChooseFiles)
        XCTAssertTrue(presenter.openCalls[0].options.canChooseDirectories)
        XCTAssertFalse(presenter.openCalls[0].options.allowsMultipleSelection)
        XCTAssertEqual(presenter.openCalls[0].options.prompt, "Select Repository")
        XCTAssertEqual(presenter.openCalls[0].options.directoryURL, URL(fileURLWithPath: "/tmp/repo-a"))

        presenter.openCalls[0].completion([URL(fileURLWithPath: "/tmp/repo-b")])
        XCTAssertEqual(model.repoPath, "/tmp/repo-b")
        await model.activeTrustRefreshTaskForTesting?.value
        let loadsAfterPathChange = trustLoadPaths.count

        // 2. Cancelling leaves repoPath untouched.
        view.browseRepository(using: service)
        presenter.openCalls[1].completion(nil)
        XCTAssertEqual(model.repoPath, "/tmp/repo-b")

        // 3. Selecting the same directory keeps repoPath and triggers refreshProjectTrust.
        view.browseRepository(using: service)
        XCTAssertEqual(presenter.openCalls[2].options.directoryURL, URL(fileURLWithPath: "/tmp/repo-b"))
        presenter.openCalls[2].completion([URL(fileURLWithPath: "/tmp/repo-b")])
        XCTAssertEqual(model.repoPath, "/tmp/repo-b")
        await model.activeTrustRefreshTaskForTesting?.value
        XCTAssertEqual(trustLoadPaths.count, loadsAfterPathChange + 1)
        XCTAssertEqual(trustLoadPaths.last, "/tmp/repo-b")

        // 4. Blank repoPath leaves directoryURL nil.
        XCTAssertNil(NewTaskSheetView.repositoryOpenOptions(currentPath: "").directoryURL)

        // 5. Async completion after model deallocation does not retain or crash.
        weak var weakModel: NewTaskSheetModel?
        var danglingCompletion: (@MainActor ([URL]?) -> Void)?
        do {
            let ephemeralModel = NewTaskSheetModel(
                initialMode: .single,
                initialRepoPath: "",
                initialHost: localHost,
                availableHosts: [localHost],
                presetsProvider: { _ in [] },
                trustLoader: { _ in .empty }
            )
            weakModel = ephemeralModel
            let ephemeralView = NewTaskSheetView(model: ephemeralModel, onCancel: {}, onLaunch: { _ in })
            ephemeralView.browseRepository(using: service)
            danglingCompletion = presenter.openCalls.last?.completion
        }
        XCTAssertNil(weakModel)
        danglingCompletion?([URL(fileURLWithPath: "/tmp/ignored")])
    }

    func testTerminalViewInsertFilesRoutesThroughFilePanelServiceWithSheetAndWeakSelf() throws {
        let shared = FilePanelService.shared
        let savedPresenter = shared.presenter
        let savedKeyWindow = shared.keyWindowProvider
        let savedEligibility = shared.eligibilityEvaluator
        defer {
            shared.presenter = savedPresenter
            shared.keyWindowProvider = savedKeyWindow
            shared.eligibilityEvaluator = savedEligibility
        }

        let presenter = RecordingFilePanelPresenter()
        shared.presenter = presenter
        shared.keyWindowProvider = { nil }
        shared.eligibilityEvaluator = { FilePanelService.WindowSheetEligibility(window: $0) }

        let dir = FileManager.default.temporaryDirectory
            .appendingPathComponent("thurm-fps-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }

        let fileURL = dir.appendingPathComponent("note one.txt")
        try Data("hello".utf8).write(to: fileURL)

        var typed: [String] = []
        weak var weakTerminal: TerminalView?
        var danglingCompletion: (@MainActor ([URL]?) -> Void)?

        autoreleasepool {
            let window = MockSheetWindow(isVisible: true)
            window.isReleasedWhenClosed = false
            let terminal = TerminalView(pane: .local(42))
            weakTerminal = terminal
            terminal.setOffline(nil)
            terminal.pasteText = { typed.append($0) }
            window.contentView = terminal

            terminal.insertFiles(nil)
            XCTAssertEqual(presenter.openCalls.count, 1)
            XCTAssertEqual(presenter.openCalls[0].mode, .sheet(window))
            XCTAssertEqual(presenter.openCalls[0].options, TerminalView.insertFilesOpenOptions)
            XCTAssertEqual(presenter.openCalls[0].options.resolvesAliases, false)
            XCTAssertTrue(presenter.openCalls[0].options.allowsMultipleSelection)
            XCTAssertEqual(presenter.openCalls[0].options.prompt, "Insert")

            // Confirm inserts shell-escaped path.
            presenter.openCalls[0].completion([fileURL])
            XCTAssertEqual(typed, [TerminalView.shellEscape(fileURL.path)! + " "])

            // Cancel is a no-op.
            terminal.insertFiles(nil)
            presenter.openCalls[1].completion(nil)
            XCTAssertEqual(typed.count, 1)

            // Sheet-busy parent window falls back to modeless.
            window.stubAttachedSheet = MockSheetWindow(isVisible: true)
            terminal.insertFiles(nil)
            XCTAssertEqual(presenter.openCalls[2].mode, .modeless)
            danglingCompletion = presenter.openCalls[2].completion

            window.contentView = nil
            window.close()
        }

        RunLoop.main.run(until: Date().addingTimeInterval(0.02))
        XCTAssertNil(weakTerminal)
        // Deallocated TerminalView ignores late async completion without crashing or typing.
        danglingCompletion?([fileURL])
        XCTAssertEqual(typed.count, 1)
    }

    func testReplayAndLightboxSaveOptionsPreserveExpectedDefaults() {
        let replayOptions = TerminalView.replaySaveOptions(defaultName: "pane-7.cast")
        XCTAssertEqual(replayOptions.nameFieldStringValue, "pane-7.cast")
        XCTAssertTrue(replayOptions.canCreateDirectories)
        XCTAssertEqual(replayOptions.isExtensionHidden, false)
        XCTAssertEqual(replayOptions.allowsOtherFileTypes, true)
        if let castType = UTType(filenameExtension: "cast") {
            XCTAssertEqual(replayOptions.allowedContentTypes, [castType])
        }

        let replayPanel = NSSavePanel()
        FilePanelService.configure(replayPanel, with: replayOptions)
        XCTAssertEqual(replayPanel.nameFieldStringValue, "pane-7.cast")
        XCTAssertTrue(replayPanel.canCreateDirectories)
        XCTAssertFalse(replayPanel.isExtensionHidden)
        XCTAssertTrue(replayPanel.allowsOtherFileTypes)

        let media = AgentMediaRef.path(
            id: "img-1",
            path: "/tmp/screenshot.png",
            cwd: nil,
            mime: "image/png",
            alt: "screenshot"
        )
        let imageOptions = AgentMacMediaLightboxView.saveImageOptions(for: media)
        XCTAssertEqual(imageOptions.nameFieldStringValue, media.displayTitle)
        XCTAssertTrue(imageOptions.canCreateDirectories)
    }

    func testLightboxImageSavesExecuteInConfirmationOrderOffMainThread() throws {
        let dir = FileManager.default.temporaryDirectory
            .appendingPathComponent("thurm-fps-save-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }

        let destination = dir.appendingPathComponent("export.png")
        let firstStarted = DispatchSemaphore(value: 0)
        let releaseFirst = DispatchSemaphore(value: 0)
        let secondFinished = DispatchSemaphore(value: 0)
        let ranOffMainFlags = OSAllocatedUnfairLock(initialState: [Bool]())

        AgentMacMediaLightboxView.enqueueImageSave(
            data: Data("first".utf8),
            to: destination,
            writer: { data, url in
                ranOffMainFlags.withLock { $0.append(!Thread.isMainThread) }
                firstStarted.signal()
                _ = releaseFirst.wait(timeout: .now() + .seconds(2))
                try data.write(to: url, options: .atomic)
            }
        )
        XCTAssertEqual(firstStarted.wait(timeout: .now() + .seconds(2)), .success)

        AgentMacMediaLightboxView.enqueueImageSave(
            data: Data("second".utf8),
            to: destination,
            writer: { data, url in
                ranOffMainFlags.withLock { $0.append(!Thread.isMainThread) }
                try data.write(to: url, options: .atomic)
                secondFinished.signal()
            }
        )

        // Allow the delayed first write to finish; the serial queue must execute second strictly after.
        releaseFirst.signal()
        XCTAssertEqual(secondFinished.wait(timeout: .now() + .seconds(2)), .success)

        XCTAssertEqual(try Data(contentsOf: destination), Data("second".utf8))
        XCTAssertEqual(ranOffMainFlags.withLock { $0 }, [true, true])
    }

    func testComposerImagePickerDoesNotRetainDraftThroughErrorCallback() {
        let presenter = RecordingFilePanelPresenter()
        let keyWindow = MockSheetWindow(isVisible: true)
        let service = FilePanelService(presenter: presenter, keyWindowProvider: { keyWindow })

        weak var weakDraft: ComposerDraftState?
        var recordedCompletion: (@MainActor ([URL]?) -> Void)?

        do {
            let draft = ComposerDraftState()
            weakDraft = draft
            let errorReporter = ComposerDraftState.makeErrorReporter(for: draft)
            ComposerDraftState.presentImageFilePicker(
                for: draft,
                using: service,
                onError: errorReporter
            )
            XCTAssertEqual(presenter.openCalls.count, 1)
            XCTAssertEqual(presenter.openCalls[0].mode, .sheet(keyWindow))
            XCTAssertEqual(presenter.openCalls[0].options, ComposerDraftState.imageAttachmentOpenOptions)
            recordedCompletion = presenter.openCalls[0].completion
        }

        XCTAssertNil(weakDraft, "Picker completion and error reporter must not strongly retain ComposerDraftState")
        // Late selection after composer close must be a safe no-op.
        recordedCompletion?([URL(fileURLWithPath: "/tmp/nonexistent-late-image.png")])
        XCTAssertNil(weakDraft)
    }

    func testWireGuardConfFilePickerAndSelectionStateTransitions() {
        let presenter = RecordingFilePanelPresenter()
        let settingsWindow = MockSheetWindow(isVisible: true)
        let service = FilePanelService(presenter: presenter, keyWindowProvider: { nil })

        var selected: [URL] = []
        WireGuardSettingsView.presentConfFilePicker(using: service, window: settingsWindow) { url in
            selected.append(url)
        }
        XCTAssertEqual(presenter.openCalls.count, 1)
        XCTAssertEqual(presenter.openCalls[0].mode, .sheet(settingsWindow))
        XCTAssertEqual(presenter.openCalls[0].options, WireGuardSettingsView.confFileOpenOptions)

        let pickedURL = URL(fileURLWithPath: "/tmp/home.conf")
        presenter.openCalls[0].completion([pickedURL])
        XCTAssertEqual(selected, [pickedURL])

        // Busy window falls back to modeless and cancel is a no-op.
        settingsWindow.stubAttachedSheet = MockSheetWindow(isVisible: true)
        WireGuardSettingsView.presentConfFilePicker(using: service, window: settingsWindow) { url in
            selected.append(url)
        }
        XCTAssertEqual(presenter.openCalls[1].mode, .modeless)
        presenter.openCalls[1].completion(nil)
        XCTAssertEqual(selected, [pickedURL])

        // Selection state transition clears failure and suggests a unique name only when blank.
        var fileURL = URL(fileURLWithPath: "/tmp/old.conf")
        var failure: String? = "Previous error"
        var name = "   "
        WireGuardSettingsView.applySelectedConfURL(
            URL(fileURLWithPath: "/tmp/office.conf"),
            fileURL: &fileURL,
            failure: &failure,
            name: &name,
            existingNames: ["office"]
        )
        XCTAssertEqual(fileURL, URL(fileURLWithPath: "/tmp/office.conf"))
        XCTAssertNil(failure)
        XCTAssertEqual(name, "office-2")

        // Non-empty user-entered name is preserved when choosing a different file.
        failure = "Another error"
        WireGuardSettingsView.applySelectedConfURL(
            URL(fileURLWithPath: "/tmp/other.conf"),
            fileURL: &fileURL,
            failure: &failure,
            name: &name,
            existingNames: ["office"]
        )
        XCTAssertEqual(fileURL, URL(fileURLWithPath: "/tmp/other.conf"))
        XCTAssertNil(failure)
        XCTAssertEqual(name, "office-2")
    }

    func testTerminalViewPromptAndSaveReplayWritesCastAndRespectsCancelAndSheetMode() async throws {
        let shared = FilePanelService.shared
        let savedPresenter = shared.presenter
        let savedKeyWindow = shared.keyWindowProvider
        let savedEligibility = shared.eligibilityEvaluator
        defer {
            shared.presenter = savedPresenter
            shared.keyWindowProvider = savedKeyWindow
            shared.eligibilityEvaluator = savedEligibility
        }

        let presenter = RecordingFilePanelPresenter()
        shared.presenter = presenter
        shared.keyWindowProvider = { nil }
        shared.eligibilityEvaluator = { FilePanelService.WindowSheetEligibility(window: $0) }

        let dir = FileManager.default.temporaryDirectory
            .appendingPathComponent("thurm-fps-replay-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }

        let window = MockSheetWindow(isVisible: true)
        window.isReleasedWhenClosed = false
        let terminal = TerminalView(pane: .local(77))
        terminal.setOffline(nil)
        window.contentView = terminal
        defer {
            window.contentView = nil
            window.close()
        }

        let castContent = "{\"version\":2,\"width\":80,\"height\":24}\n[0.1,\"o\",\"hi\"]\n"
        let payload = ReplayCastPayload(pane: 77, cast: castContent, truncated: false)

        // 1. Eligible window presents save panel as a sheet; cancel writes nothing.
        terminal.promptAndSaveReplay(payload, defaultName: "session.cast")
        XCTAssertEqual(presenter.saveCalls.count, 1)
        XCTAssertEqual(presenter.saveCalls[0].mode, .sheet(window))
        XCTAssertEqual(presenter.saveCalls[0].options, TerminalView.replaySaveOptions(defaultName: "session.cast"))
        presenter.saveCalls[0].completion(nil)

        let cancelledURL = dir.appendingPathComponent("cancelled.cast")
        XCTAssertFalse(FileManager.default.fileExists(atPath: cancelledURL.path))

        // 2. Sheet-busy window falls back to modeless; confirm writes cast file and shows toast.
        window.stubAttachedSheet = MockSheetWindow(isVisible: true)
        let destURL = dir.appendingPathComponent("session.cast")
        terminal.promptAndSaveReplay(payload, defaultName: "session.cast")
        XCTAssertEqual(presenter.saveCalls.count, 2)
        XCTAssertEqual(presenter.saveCalls[1].mode, .modeless)
        presenter.saveCalls[1].completion(destURL)

        let deadline = Date().addingTimeInterval(2.0)
        while terminal.shownMessage == nil && Date() < deadline {
            try await Task.sleep(for: .milliseconds(10))
        }
        XCTAssertEqual(terminal.shownMessage, "Exported replay to session.cast")
        XCTAssertEqual(try String(contentsOf: destURL, encoding: .utf8), castContent)
    }

    func testLightboxPresentSaveImagePanelForwardsSaveOptionsAndIgnoresCancel() throws {
        let presenter = RecordingFilePanelPresenter()
        let keyWindow = MockSheetWindow(isVisible: true)
        let service = FilePanelService(presenter: presenter, keyWindowProvider: { keyWindow })
        let media = AgentMediaRef.path(
            id: "img-2",
            path: "/tmp/capture.png",
            cwd: nil,
            mime: "image/png",
            alt: "capture"
        )
        let writeCount = OSAllocatedUnfairLock(initialState: 0)
        let wroteDestination = OSAllocatedUnfairLock<URL?>(initialState: nil)
        let finished = DispatchSemaphore(value: 0)

        // 1. Cancel does not enqueue a write.
        AgentMacMediaLightboxView.presentSaveImagePanel(
            for: media,
            data: Data("img".utf8),
            using: service,
            writer: { _, url in
                writeCount.withLock { $0 += 1 }
                wroteDestination.withLock { $0 = url }
            }
        )
        XCTAssertEqual(presenter.saveCalls.count, 1)
        XCTAssertEqual(presenter.saveCalls[0].mode, .sheet(keyWindow))
        XCTAssertEqual(presenter.saveCalls[0].options, AgentMacMediaLightboxView.saveImageOptions(for: media))
        presenter.saveCalls[0].completion(nil)
        AgentMacMediaLightboxView.imageSaveQueue.sync {}
        XCTAssertEqual(writeCount.withLock { $0 }, 0)

        // 2. Confirm writes to the chosen destination on the serial save queue.
        let dest = URL(fileURLWithPath: "/tmp/capture-out.png")
        AgentMacMediaLightboxView.presentSaveImagePanel(
            for: media,
            data: Data("img".utf8),
            using: service,
            writer: { _, url in
                writeCount.withLock { $0 += 1 }
                wroteDestination.withLock { $0 = url }
                finished.signal()
            }
        )
        presenter.saveCalls[1].completion(dest)
        XCTAssertEqual(finished.wait(timeout: .now() + .seconds(2)), .success)
        XCTAssertEqual(writeCount.withLock { $0 }, 1)
        XCTAssertEqual(wroteDestination.withLock { $0 }, dest)
    }
}
