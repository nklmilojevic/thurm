import AppKit
import SwiftUI
import XCTest
@testable import Thurm

@MainActor
final class AuditMacOSSettingsA11yPerfTests: XCTestCase {

    // MARK: - Helpers

    private func makeAccessibilityFixtureDocument() throws -> SettingsDocument {
        let json = """
        {
          "config_path": "/tmp/config.toml",
          "overlay_path": "/tmp/settings.toml",
          "config_read_only": false,
          "overlay_exists": true,
          "sections": [
            {"id": "appearance", "label": "Appearance"},
            {"id": "terminal", "label": "Terminal"},
            {"id": "notifications", "label": "Notifications"},
            {"id": "ai", "label": "AI"}
          ],
          "settings": [
            {
              "key": "cursor.blink",
              "section": "appearance",
              "label": "Cursor Blink",
              "kind": "bool",
              "value": true,
              "default": false,
              "file_value": null,
              "overlay_value": true,
              "source": "overlay",
              "doc": "Blink the cursor.",
              "options": [],
              "min": null,
              "max": null,
              "row": null,
              "column": null,
              "warning": null
            },
            {
              "key": "window.opacity",
              "section": "appearance",
              "label": "Window Opacity",
              "kind": "float",
              "value": 0.9,
              "default": 1.0,
              "file_value": null,
              "overlay_value": 0.9,
              "source": "overlay",
              "doc": "Background opacity.",
              "options": [],
              "min": 0.5,
              "max": 1.0,
              "row": null,
              "column": null,
              "warning": null
            },
            {
              "key": "terminal.scrollback",
              "section": "terminal",
              "label": "Scrollback Lines",
              "kind": "int",
              "value": 10000,
              "default": 10000,
              "file_value": null,
              "overlay_value": null,
              "source": "default",
              "doc": "Scrollback buffer size.",
              "options": [],
              "min": 0,
              "max": 100000,
              "row": null,
              "column": null,
              "warning": null
            },
            {
              "key": "terminal.trusted_url_schemes",
              "section": "terminal",
              "label": "Trusted URL Schemes",
              "kind": "list",
              "value": ["vscode", "cursor"],
              "default": [],
              "file_value": null,
              "overlay_value": ["vscode", "cursor"],
              "source": "overlay",
              "doc": "Custom URL schemes allowed without prompting.",
              "options": [],
              "min": null,
              "max": null,
              "row": null,
              "column": null,
              "warning": null
            },
            {
              "key": "notifications.waiting.notify",
              "section": "notifications",
              "label": "Waiting: Notify",
              "kind": "bool",
              "value": true,
              "default": false,
              "file_value": null,
              "overlay_value": true,
              "source": "overlay",
              "doc": "Notify when waiting.",
              "options": [],
              "min": null,
              "max": null,
              "row": "waiting",
              "column": "notify",
              "warning": null
            },
            {
              "key": "notifications.waiting.sound",
              "section": "notifications",
              "label": "Waiting: Sound",
              "kind": "text",
              "value": "default",
              "default": "default",
              "file_value": null,
              "overlay_value": null,
              "source": "default",
              "doc": "Sound when waiting.",
              "options": [],
              "min": null,
              "max": null,
              "row": "waiting",
              "column": "sound",
              "warning": null
            },
            {
              "key": "ai.api_key",
              "section": "ai",
              "label": "API Key",
              "kind": "text",
              "value": "",
              "default": "",
              "file_value": null,
              "overlay_value": null,
              "source": "default",
              "doc": "API key for AI requests.",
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
        return try XCTUnwrap(SettingsDocument(json: json))
    }

    private func renderHostedView<V: View>(_ view: V, size: NSSize = NSSize(width: 900, height: 640)) -> (NSWindow, NSHostingView<V>) {
        let host = NSHostingView(rootView: view)
        host.frame = NSRect(origin: .zero, size: size)
        let window = NSWindow(
            contentRect: NSRect(origin: .zero, size: size),
            styleMask: [.titled, .closable, .resizable],
            backing: .buffered,
            defer: false
        )
        window.contentView = host
        host.layoutSubtreeIfNeeded()
        return (window, host)
    }

    // MARK: - 1. P0 Settings & NotificationMatrix & Diagnostics Accessibility Labels

    func testSettingsAccessibilityLabelsAreUniqueAndSpeakable() {
        XCTAssertEqual(SettingsAccessibility.searchSettingsLabel, "Search Settings")
        XCTAssertEqual(SettingsAccessibility.searchFontsLabel, "Search fonts")
        XCTAssertEqual(SettingsAccessibility.clearSearchLabel, "Clear search")
        XCTAssertEqual(SettingsAccessibility.resetLabel(for: "Cursor Blink"), "Reset Cursor Blink")
        XCTAssertEqual(SettingsAccessibility.resetNotificationStateLabel(for: "waiting"), "Reset waiting notifications")
        XCTAssertEqual(
            SettingsAccessibility.showInSectionLabel(itemLabel: "Cursor Blink", sectionLabel: "Appearance"),
            "Show Cursor Blink in Appearance"
        )
        XCTAssertEqual(SettingsAccessibility.removeSchemeLabel(for: "vscode"), "Remove vscode scheme")
        XCTAssertEqual(SettingsAccessibility.numericValueLabel(for: "Window Opacity"), "Window Opacity value")
        XCTAssertEqual(SettingsAccessibility.colorSourceLabel(for: "Cursor"), "Cursor source")

        // Every cell and reset button in a multi-state NotificationMatrix has a unique speakable label.
        let states = ["waiting", "finished", "error"]
        let columns = ["Tab", "Notify", "Badge", "Sound"]
        var matrixLabels: [String] = []
        for state in states {
            let stateTitle = state.prefix(1).uppercased() + state.dropFirst()
            for column in columns {
                matrixLabels.append(
                    SettingsAccessibility.notificationMatrixCellLabel(stateTitle: stateTitle, columnTitle: column)
                )
            }
            matrixLabels.append(SettingsAccessibility.resetNotificationStateLabel(for: state))
        }
        XCTAssertEqual(matrixLabels.count, states.count * (columns.count + 1))
        XCTAssertEqual(Set(matrixLabels).count, matrixLabels.count, "NotificationMatrix labels must be unique")
        XCTAssertTrue(matrixLabels.contains("Waiting Notify"))
        XCTAssertTrue(matrixLabels.contains("Waiting Sound"))
        XCTAssertTrue(matrixLabels.contains("Reset waiting notifications"))
    }

    func testHostedSettingsViewRendersAllLabeledSectionsAndSearchModeCleanly() throws {
        let doc = try makeAccessibilityFixtureDocument()
        let store = SettingsStore(isDaemonConnectedProvider: { true })
        store.loadForTesting(doc, initialSection: "appearance")

        let (window, host) = renderHostedView(SettingsView(store: store))
        defer { window.orderOut(nil) }

        for section in ["appearance", "notifications", "terminal", "ai"] {
            store.selectedSection = section
            host.layoutSubtreeIfNeeded()
            XCTAssertEqual(store.selectedSection, section)
        }

        store.query = "Cursor Blink"
        host.layoutSubtreeIfNeeded()
        XCTAssertEqual(store.query, "Cursor Blink")
        store.query = ""
        host.layoutSubtreeIfNeeded()
        XCTAssertEqual(store.selectedSection, "ai")
    }

    // MARK: - 2. P1 FontPickerPopover & ThemePickerPopover Cached Filtering

    func testFontPickerFilterCacheEvaluatesOncePerInputChange() {
        let faces = [
            FontCatalog.FaceEntry(name: "JetBrainsMono-Regular", style: "Regular", title: "JetBrains Mono Regular", isItalic: false),
            FontCatalog.FaceEntry(name: "JetBrainsMono-Bold", style: "Bold", title: "JetBrains Mono Bold", isItalic: false),
        ]
        let snapshot = FontCatalog.Snapshot(
            monospaced: ["JetBrains Mono", "Menlo", "SF Mono"],
            other: ["Helvetica Neue", "Inter"],
            facesByFamily: ["JetBrains Mono": faces],
            stylesByFamily: ["JetBrains Mono": ["Regular", "Bold"]],
            isLoaded: true
        )

        var cache = FontPickerFilterCache(
            currentValue: "Menlo",
            isNullable: true,
            sameAsFamilyLabel: "Same as family",
            faces: faces,
            snapshot: snapshot,
            query: ""
        )
        XCTAssertEqual(cache.evaluationCount, 1)
        XCTAssertEqual(cache.filteredMono, ["JetBrains Mono", "Menlo", "SF Mono"])
        XCTAssertTrue(cache.hasAnyMatch)

        // Repeated updates with identical key (e.g. pointer hover redraws) do zero work.
        let unchangedKey = FontPickerFilterCache.Key(
            currentValue: "Menlo",
            isNullable: true,
            sameAsFamilyLabel: "Same as family",
            faces: faces,
            snapshot: snapshot,
            query: ""
        )
        for _ in 0..<25 {
            cache.updateIfNeeded(unchangedKey)
        }
        XCTAssertEqual(cache.evaluationCount, 1)

        // Changing query recomputes exactly once.
        let monoQueryKey = FontPickerFilterCache.Key(
            currentValue: "Menlo",
            isNullable: true,
            sameAsFamilyLabel: "Same as family",
            faces: faces,
            snapshot: snapshot,
            query: "mono"
        )
        cache.updateIfNeeded(monoQueryKey)
        XCTAssertEqual(cache.evaluationCount, 2)
        XCTAssertEqual(cache.filteredMono, ["JetBrains Mono", "SF Mono"])
        XCTAssertEqual(cache.filteredFaces.map(\.name), ["JetBrainsMono-Regular", "JetBrainsMono-Bold"])
        XCTAssertTrue(cache.filteredOther.isEmpty)
        XCTAssertFalse(cache.showSameAsFamily)
    }

    func testThemePickerFilterCacheEvaluatesOncePerInputChange() {
        let choices = [
            ThemeChoice(name: "thurm", dark: true, own: true),
            ThemeChoice(name: "Tokyo Night", dark: true, own: false),
            ThemeChoice(name: "Catppuccin Latte", dark: false, own: false),
            ThemeChoice(name: "Solarized Dark", dark: true, own: false),
        ]

        var cache = ThemePickerFilterCache(choices: choices, current: "thurm", query: "")
        XCTAssertEqual(cache.evaluationCount, 1)
        XCTAssertEqual(cache.filtered.count, 4)

        // Identical inputs (e.g. swatch batches or hover transitions) never re-run filtering.
        for _ in 0..<25 {
            cache.updateIfNeeded(choices: choices, current: "thurm", query: "")
        }
        XCTAssertEqual(cache.evaluationCount, 1)

        // Query change evaluates exactly once.
        cache.updateIfNeeded(choices: choices, current: "thurm", query: "latte")
        XCTAssertEqual(cache.evaluationCount, 2)
        XCTAssertEqual(cache.filtered.map(\.name), ["Catppuccin Latte"])

        // Unchanged query stays cached.
        cache.updateIfNeeded(choices: choices, current: "thurm", query: "latte")
        XCTAssertEqual(cache.evaluationCount, 2)
    }

    // MARK: - 3. P1 PairPhoneSheet Init & QR Cache

    func testPairPhoneQRCacheReusesImageUntilPayloadOrRemoteCountChanges() {
        var cache = PairPhoneQRCache()
        var calls = 0

        let key1 = PairPhoneQRKey(payload: "thurm://pair?d=abc", remoteCount: 1)
        let first = cache.resolve(for: key1) { _ in
            calls += 1
            return NSImage(size: NSSize(width: 64, height: 64))
        }
        XCTAssertNotNil(first)
        XCTAssertEqual(calls, 1)
        XCTAssertEqual(cache.generationCount, 1)

        // Typing into deviceKey leaves qrPayloadKey identical -> cache hit, zero CoreImage regen.
        for _ in 0..<20 {
            let reused = cache.resolve(for: key1) { _ in
                calls += 1
                return NSImage(size: NSSize(width: 64, height: 64))
            }
            XCTAssertTrue(reused === first)
        }
        XCTAssertEqual(calls, 1)
        XCTAssertEqual(cache.generationCount, 1)

        // Changing payload invalidates and regenerates once.
        let key2 = PairPhoneQRKey(payload: "thurm://pair?d=xyz", remoteCount: 1)
        let second = cache.resolve(for: key2) { _ in
            calls += 1
            return NSImage(size: NSSize(width: 64, height: 64))
        }
        XCTAssertNotNil(second)
        XCTAssertFalse(second === first)
        XCTAssertEqual(calls, 2)

        // Changing remote count (affects QR error correction level) invalidates and regenerates once.
        let key3 = PairPhoneQRKey(payload: "thurm://pair?d=xyz", remoteCount: 7)
        _ = cache.resolve(for: key3) { _ in
            calls += 1
            return NSImage(size: NSSize(width: 64, height: 64))
        }
        XCTAssertEqual(calls, 3)

        // Clearing when canPair becomes false drops the cached image.
        XCTAssertNil(cache.resolve(for: nil) { _ in
            calls += 1
            return NSImage(size: NSSize(width: 64, height: 64))
        })
        XCTAssertNil(cache.image)
        XCTAssertNil(cache.key)
        XCTAssertEqual(calls, 3)
    }

    func testPairPhoneQRCGImageGeneratesValidRasterizedImage() {
        let cgImage = PhonePairing.qrCGImage("thurm://pair?d=test-payload", remotes: 0)
        XCTAssertNotNil(cgImage)
        XCTAssertGreaterThan(cgImage?.width ?? 0, 0)
        XCTAssertGreaterThan(cgImage?.height ?? 0, 0)
    }

    func testPairPhoneSheetInitDefersDiskIOAndQRGeneration() {
        final class Counter: @unchecked Sendable {
            private let lock = NSLock()
            private var _localDataCalls = 0
            private var _hostNameCalls = 0

            func recordLocalData() {
                lock.lock()
                _localDataCalls += 1
                lock.unlock()
            }

            func recordHostName() {
                lock.lock()
                _hostNameCalls += 1
                lock.unlock()
            }

            var localDataCalls: Int {
                lock.lock()
                defer { lock.unlock() }
                return _localDataCalls
            }

            var hostNameCalls: Int {
                lock.lock()
                defer { lock.unlock() }
                return _hostNameCalls
            }
        }

        let counter = Counter()
        let loader = PairPhoneLoader(
            loadLocalData: {
                counter.recordLocalData()
                return PairPhoneLoader.LocalData(
                    devices: [],
                    hostKeys: ["SHA256:test"],
                    localizedName: "Test Mac"
                )
            },
            loadDefaultHostName: {
                counter.recordHostName()
                return "test-mac.local"
            }
        )

        let _ = PairPhoneSheet(remotes: RemoteHosts(), loader: loader)
        XCTAssertEqual(counter.localDataCalls, 0, "PairPhoneSheet.init must not read authorized_keys or /etc/ssh synchronously")
        XCTAssertEqual(counter.hostNameCalls, 0, "PairPhoneSheet.init must not query defaultHostName synchronously")
    }

    // MARK: - 4. P1 SettingsCatalogs Weak Capture & SettingsTheme Increase Contrast / Bold Text

    func testSettingsCatalogsDeallocateCleanlyWithInFlightDetachedLoads() {
        weak var weakFontCatalog: FontCatalog?
        weak var weakThemeCatalog: ThemeCatalog?

        do {
            let fontCatalog = FontCatalog()
            weakFontCatalog = fontCatalog
            fontCatalog.loadIfNeeded()

            let themeCatalog = ThemeCatalog()
            weakThemeCatalog = themeCatalog
            themeCatalog.loadSwatches(for: ["thurm", "Tokyo Night", "Catppuccin Latte"])
        }

        XCTAssertNil(weakFontCatalog, "FontCatalog must not be retained strongly by Task.detached")
        XCTAssertNil(weakThemeCatalog, "ThemeCatalog must not be retained strongly by Task.detached")
    }

    func testSettingsThemeIncreaseContrastAndBoldTextAdaptation() {
        let themes = [
            Theme.fallback,
            Theme(
                name: "Light Test",
                foreground: 0x333333, background: 0xF5F6F8, cursor: 0x0066CC, cursorText: 0xFFFFFF,
                selectionForeground: 0x111111, selectionBackground: 0xCCE0FF,
                palette: [0x222222, 0xCC2222, 0x228822, 0xAA6600, 0x0066CC, 0x8822CC, 0x008899, 0xCCCCCC]
            ),
        ]

        for base in themes {
            let standard = SettingsTheme.from(theme: base, increaseContrast: false, boldText: false)
            let highContrast = SettingsTheme.from(theme: base, increaseContrast: true, boldText: true)

            XCTAssertFalse(standard.increaseContrast)
            XCTAssertFalse(standard.boldText)
            XCTAssertTrue(highContrast.increaseContrast)
            XCTAssertTrue(highContrast.boldText)

            XCTAssertGreaterThan(highContrast.cardBorderRGBA.alpha, standard.cardBorderRGBA.alpha, base.name)
            XCTAssertGreaterThan(highContrast.rowDividerRGBA.alpha, standard.rowDividerRGBA.alpha, base.name)
            XCTAssertGreaterThan(highContrast.inputBorderRGBA.alpha, standard.inputBorderRGBA.alpha, base.name)
            XCTAssertGreaterThan(highContrast.sidebarSelectionStrokeRGBA.alpha, standard.sidebarSelectionStrokeRGBA.alpha, base.name)
            XCTAssertGreaterThan(highContrast.segmentedSelectedStrokeRGBA.alpha, standard.segmentedSelectedStrokeRGBA.alpha, base.name)
            XCTAssertGreaterThan(highContrast.borderWidth, standard.borderWidth, base.name)

            let surfaces = [
                highContrast.windowBackgroundRGBA,
                highContrast.cardBackgroundRGBA,
                highContrast.sidebarBackgroundRGBA,
                highContrast.sidebarSelectionFillRGBA,
            ]
            for bg in surfaces {
                XCTAssertGreaterThanOrEqual(
                    SettingsTheme.contrastRatio(highContrast.tertiaryTextRGBA, bg),
                    4.5,
                    "\(base.name) tertiaryText must reach >= 4.5:1 under Increase Contrast"
                )
            }

            // Symmetric round-trip via adapted(increaseContrast:boldText:).
            let adaptedUp = standard.adapted(increaseContrast: true, boldText: true)
            XCTAssertEqual(adaptedUp, highContrast, "\(base.name) adapted(true, true) should match from(increaseContrast: true)")
            let adaptedBack = highContrast.adapted(increaseContrast: false, boldText: false)
            XCTAssertEqual(adaptedBack, standard, "\(base.name) adapted(false, false) should restore standard theme")

            // Bold Text font weight promotion.
            XCTAssertEqual(standard.fontWeight(.regular), .regular)
            XCTAssertEqual(standard.fontWeight(.medium), .medium)
            XCTAssertEqual(highContrast.fontWeight(.light), .regular)
            XCTAssertEqual(highContrast.fontWeight(.regular), .medium)
            XCTAssertEqual(highContrast.fontWeight(.medium), .semibold)
            XCTAssertEqual(highContrast.fontWeight(.semibold), .bold)
            XCTAssertEqual(highContrast.fontWeight(.bold), .heavy)
        }
    }

    // MARK: - 5. P2/P3 AppKit, SwiftUI & HIG Polish

    func testWindowDragAreaDispatchesDoubleClickActionOnSecondClickOnly() throws {
        let dragView = WindowDragArea.DragView(frame: NSRect(x: 0, y: 0, width: 200, height: 40))
        let window = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 300, height: 200),
            styleMask: [.titled, .closable, .resizable],
            backing: .buffered,
            defer: false
        )
        window.contentView = dragView
        defer { window.orderOut(nil) }

        var doubleClickedWindow: NSWindow?
        var doubleClickCount = 0
        dragView.doubleClickHandler = { win in
            doubleClickCount += 1
            doubleClickedWindow = win
        }

        let doubleClickEvent = try XCTUnwrap(NSEvent.mouseEvent(
            with: .leftMouseDown,
            location: NSPoint(x: 50, y: 20),
            modifierFlags: [],
            timestamp: 0,
            windowNumber: window.windowNumber,
            context: nil,
            eventNumber: 1,
            clickCount: 2,
            pressure: 1
        ))
        dragView.mouseDown(with: doubleClickEvent)

        XCTAssertEqual(doubleClickCount, 1)
        XCTAssertTrue(doubleClickedWindow === window)
    }

    func testSettingsCardAndThemedPopupPickerBuildContentEagerlyAtInit() {
        var cardBuildCount = 0
        let _ = SettingsCard(padding: 8) { () -> Text in
            cardBuildCount += 1
            return Text("Card")
        }
        XCTAssertEqual(cardBuildCount, 1, "SettingsCard should build and store Content in init")

        var pickerBuildCount = 0
        let _ = ThemedPopupPicker(title: "Choice", accessibilityLabel: "Setting") { () -> Button<Text> in
            pickerBuildCount += 1
            return Button("Option") {}
        }
        XCTAssertEqual(pickerBuildCount, 1, "ThemedPopupPicker should build and store MenuContent in init")
    }

    func testThemeTweakerWindowConfiguresFrameAutosaveName() {
        let controller = ThemeTweakerWindowController.shared
        controller.show()
        defer { controller.close() }

        XCTAssertEqual(controller.windowForTesting?.frameAutosaveName, ThemeTweakerWindowController.frameAutosaveName)
        XCTAssertEqual(ThemeTweakerWindowController.frameAutosaveName, "ThemeTweakerWindow")
    }

    func testStableCheckIdentityHandlesUniqueDuplicateAndUntitledChecks() {
        let checks: [[String: Any]] = [
            ["id": "ssh", "title": "SSH"],
            ["id": "thurm", "title": "Thurm"],
            ["id": "ssh", "title": "SSH Secondary"],
            ["title": "Daemon"],
            [:],
        ]
        let entries = StableCheckIdentity.entries(from: checks)
        XCTAssertEqual(entries.map(\.id), ["ssh", "thurm", "ssh#1", "Daemon", "check"])
    }
}
