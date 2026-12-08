import AppKit
import CoreImage
import SwiftUI
import XCTest
@testable import Thurm

private final class RecordingDragWindow: NSWindow {
    var dragCallCount = 0

    override func performDrag(with event: NSEvent) {
        dragCallCount += 1
    }
}

private final class LockedFlagCounter: @unchecked Sendable {
    private let lock = NSLock()
    private var _count = 0
    private var _ranOffMain = true

    func record(isMainThread: Bool) {
        lock.lock()
        _count += 1
        if isMainThread { _ranOffMain = false }
        lock.unlock()
    }

    var count: Int {
        lock.lock()
        defer { lock.unlock() }
        return _count
    }

    var ranOffMain: Bool {
        lock.lock()
        defer { lock.unlock() }
        return _ranOffMain
    }
}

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

    private func allSubviews(of root: NSView) -> [NSView] {
        var result: [NSView] = [root]
        for subview in root.subviews {
            result.append(contentsOf: allSubviews(of: subview))
        }
        return result
    }

    private func flushHostedLayout(_ host: NSView) {
        RunLoop.main.run(until: Date().addingTimeInterval(0.03))
        host.layoutSubtreeIfNeeded()
    }

    // MARK: - 1. P0 Settings & NotificationMatrix & Diagnostics Accessibility Labels

    func testSettingsAccessibilityLabelsAreUniqueAndSpeakable() throws {
        XCTAssertEqual(SettingsAccessibility.searchSettingsLabel, "Search Settings")
        XCTAssertEqual(SettingsAccessibility.searchFontsLabel, "Search fonts")
        XCTAssertEqual(SettingsAccessibility.clearSearchLabel, "Clear search")
        XCTAssertEqual(SettingsAccessibility.resetLabel(for: "Cursor Blink"), "Reset Cursor Blink")
        XCTAssertEqual(
            SettingsAccessibility.resetLabel(for: "Opacity", sectionLabel: "Window"),
            "Reset Opacity in Window"
        )
        XCTAssertEqual(
            SettingsAccessibility.resetLabel(for: "Opacity", sectionLabel: "Quick Terminal"),
            "Reset Opacity in Quick Terminal"
        )
        XCTAssertEqual(
            SettingsAccessibility.controlLabel(
                itemLabel: "Size",
                sectionLabel: "Fonts",
                isSearching: false
            ),
            "Size"
        )
        XCTAssertEqual(
            SettingsAccessibility.controlLabel(
                itemLabel: "Size",
                sectionLabel: "Fonts",
                isSearching: true
            ),
            "Size in Fonts"
        )
        XCTAssertEqual(
            SettingsAccessibility.controlLabel(
                itemLabel: "Size",
                sectionLabel: "Quick Terminal",
                isSearching: true
            ),
            "Size in Quick Terminal"
        )
        XCTAssertEqual(
            SettingsAccessibility.controlLabel(
                itemLabel: "Waiting: Notify",
                sectionLabel: "Notifications",
                isSearching: true,
                override: "Waiting Notify"
            ),
            "Waiting Notify"
        )
        XCTAssertEqual(
            SettingsAccessibility.themeChoiceLabel(name: "thurm", own: true),
            "thurm, Thurm"
        )
        XCTAssertEqual(
            SettingsAccessibility.themeChoiceLabel(name: "Tokyo Night", own: false),
            "Tokyo Night"
        )
        XCTAssertEqual(
            SettingsAccessibility.movePolicyRuleUpLabel(ruleName: "allow-tests", orderLabel: "#1"),
            "Move allow-tests (#1) up"
        )
        XCTAssertEqual(
            SettingsAccessibility.movePolicyRuleDownLabel(ruleName: "allow-tests", orderLabel: "#1"),
            "Move allow-tests (#1) down"
        )
        XCTAssertEqual(
            SettingsAccessibility.editPolicyRuleLabel(ruleName: "allow-tests", orderLabel: "#1"),
            "Edit allow-tests (#1)"
        )
        XCTAssertEqual(
            SettingsAccessibility.deletePolicyRuleLabel(ruleName: "", orderLabel: "#2"),
            "Delete rule #2"
        )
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

        // Search mode disambiguates identically named controls and reset buttons across sections.
        let searchDoc = try makeCrossSectionSearchFixtureDocument()
        let searchStore = SettingsStore(isDaemonConnectedProvider: { true })
        searchStore.loadForTesting(searchDoc, initialSection: "window")
        let windowOpacity = try XCTUnwrap(searchStore.setting("window.opacity"))
        let quickOpacity = try XCTUnwrap(searchStore.setting("quick_terminal.opacity"))
        let fontSize = try XCTUnwrap(searchStore.setting("font.size"))
        let quickSize = try XCTUnwrap(searchStore.setting("quick_terminal.size"))

        XCTAssertEqual(ResetSlot(item: windowOpacity, store: searchStore).accessibilityLabelText, "Reset Opacity")
        XCTAssertEqual(SettingControl(item: fontSize, store: searchStore).controlLabel, "Size")

        searchStore.query = "Opacity"
        XCTAssertEqual(
            ResetSlot(item: windowOpacity, store: searchStore).accessibilityLabelText,
            "Reset Opacity in Window"
        )
        XCTAssertEqual(
            ResetSlot(item: quickOpacity, store: searchStore).accessibilityLabelText,
            "Reset Opacity in Quick Terminal"
        )

        searchStore.query = "Size"
        XCTAssertEqual(
            SettingControl(item: fontSize, store: searchStore).controlLabel,
            "Size in Fonts"
        )
        XCTAssertEqual(
            SettingControl(item: quickSize, store: searchStore).controlLabel,
            "Size in Quick Terminal"
        )
        XCTAssertEqual(
            SettingControl(item: fontSize, store: searchStore, accessibilityLabelOverride: "Custom Matrix Label").controlLabel,
            "Custom Matrix Label"
        )

        // Shared Settings control wrappers carry explicit accessible names independently of placeholder/value.
        var draft = ""
        let binding = Binding(get: { draft }, set: { draft = $0 })
        let labeledInput = ThemedInputField(
            placeholder: "e.g. vscode",
            text: binding,
            accessibilityLabel: "Trusted URL Schemes"
        )
        XCTAssertEqual(labeledInput.resolvedAccessibilityLabel, "Trusted URL Schemes")
        let fallbackInput = ThemedInputField(placeholder: "Filter actions…", text: binding)
        XCTAssertEqual(fallbackInput.resolvedAccessibilityLabel, "Filter actions…")

        let popup = ThemedPopupPicker(title: "System", accessibilityLabel: "SSH Agent") {
            Text("System")
        }
        XCTAssertEqual(popup.accessibilityLabel, "SSH Agent")
        XCTAssertEqual(popup.title, "System")

        let themeButton = ThemePickerButton(
            currentName: "thurm",
            choices: [ThemeChoice(name: "thurm", dark: true, own: true)],
            onSelect: { _ in },
            accessibilityLabel: "Dark Theme"
        )
        XCTAssertEqual(themeButton.accessibilityLabel, "Dark Theme")
    }

    private func makeCrossSectionSearchFixtureDocument() throws -> SettingsDocument {
        let json = """
        {
          "config_path": "/tmp/config.toml",
          "overlay_path": "/tmp/settings.toml",
          "config_read_only": false,
          "overlay_exists": true,
          "sections": [
            {"id": "window", "label": "Window"},
            {"id": "fonts", "label": "Fonts"},
            {"id": "quick_terminal", "label": "Quick Terminal"}
          ],
          "settings": [
            {
              "key": "window.opacity",
              "section": "window",
              "label": "Opacity",
              "kind": "float",
              "value": 0.9,
              "default": 1.0,
              "file_value": null,
              "overlay_value": 0.9,
              "source": "overlay",
              "doc": "Window opacity.",
              "options": [],
              "min": 0.5,
              "max": 1.0,
              "row": null,
              "column": null,
              "warning": null
            },
            {
              "key": "quick_terminal.opacity",
              "section": "quick_terminal",
              "label": "Opacity",
              "kind": "float",
              "value": 0.85,
              "default": 1.0,
              "file_value": null,
              "overlay_value": 0.85,
              "source": "overlay",
              "doc": "Quick terminal opacity.",
              "options": [],
              "min": 0.5,
              "max": 1.0,
              "row": null,
              "column": null,
              "warning": null
            },
            {
              "key": "font.size",
              "section": "fonts",
              "label": "Size",
              "kind": "float",
              "value": 13.0,
              "default": 13.0,
              "file_value": null,
              "overlay_value": null,
              "source": "default",
              "doc": "Font size.",
              "options": [],
              "min": 8.0,
              "max": 48.0,
              "row": null,
              "column": null,
              "warning": null
            },
            {
              "key": "quick_terminal.size",
              "section": "quick_terminal",
              "label": "Size",
              "kind": "int",
              "value": 45,
              "default": 40,
              "file_value": null,
              "overlay_value": 45,
              "source": "overlay",
              "doc": "Quick terminal height percent.",
              "options": [],
              "min": 10,
              "max": 100,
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

    func testHostedSettingsViewRendersSectionControlsAndSearchResults() throws {
        let doc = try makeAccessibilityFixtureDocument()
        let store = SettingsStore(isDaemonConnectedProvider: { true })
        store.loadForTesting(doc, initialSection: "appearance")

        let (window, host) = renderHostedView(SettingsView(store: store))
        defer { window.orderOut(nil) }
        flushHostedLayout(host)

        let fieldPromptText: (NSTextField) -> String? = { field in
            field.placeholderString ?? field.placeholderAttributedString?.string
        }

        // Verify each section mounts its actual AppKit controls and carries the expected labels.
        // Note: headless xctest without an active VoiceOver/XCUITest AX client leaves SwiftUI
        // AXDescription nodes unmaterialized on NSTextField, so we assert AppKit's accessibilityLabel
        // whenever populated and separately assert SettingControl's resolved accessible label plus
        // the mounted AppKit field's value and title-backed prompt.
        let appearanceFields = allSubviews(of: host).compactMap { $0 as? NSTextField }
        XCTAssertTrue(
            appearanceFields.contains { fieldPromptText($0) == "Search Settings" },
            "Hosted SettingsView must mount the Search Settings field"
        )
        let opacityField = try XCTUnwrap(
            appearanceFields.first { $0.stringValue == "0.9" },
            "Appearance detail pane must mount Window Opacity's numeric field"
        )
        if let axLabel = opacityField.accessibilityLabel(), !axLabel.isEmpty {
            XCTAssertEqual(axLabel, "Window Opacity value")
        }
        XCTAssertEqual(fieldPromptText(opacityField), "Window Opacity value")
        XCTAssertEqual(
            SettingControl(item: try XCTUnwrap(store.setting("window.opacity")), store: store).controlLabel,
            "Window Opacity"
        )

        store.selectedSection = "terminal"
        flushHostedLayout(host)
        let terminalFields = allSubviews(of: host).compactMap { $0 as? NSTextField }
        let scrollbackField = try XCTUnwrap(
            terminalFields.first { $0.stringValue == "10000" },
            "Terminal detail pane must mount Scrollback Lines's numeric field"
        )
        if let axLabel = scrollbackField.accessibilityLabel(), !axLabel.isEmpty {
            XCTAssertEqual(axLabel, "Scrollback Lines value")
        }
        XCTAssertEqual(fieldPromptText(scrollbackField), "Scrollback Lines value")
        XCTAssertTrue(
            terminalFields.contains { fieldPromptText($0) == "e.g. vscode" },
            "Terminal detail pane must mount the Trusted URL Schemes input"
        )

        store.selectedSection = "ai"
        flushHostedLayout(host)
        let aiSecureFields = allSubviews(of: host).compactMap { $0 as? NSSecureTextField }
        XCTAssertFalse(aiSecureFields.isEmpty, "AI detail pane must mount API Key's SecureField")

        store.query = "Window Opacity"
        flushHostedLayout(host)
        let searchSecureFields = allSubviews(of: host).compactMap { $0 as? NSSecureTextField }
        XCTAssertTrue(searchSecureFields.isEmpty, "Search for Window Opacity must not mount AI's SecureField")
        let searchFields = allSubviews(of: host).compactMap { $0 as? NSTextField }
        let matchedOpacityField = try XCTUnwrap(
            searchFields.first { $0.stringValue == "0.9" },
            "Search results must mount the matched Window Opacity numeric field"
        )
        if let axLabel = matchedOpacityField.accessibilityLabel(), !axLabel.isEmpty {
            XCTAssertEqual(axLabel, "Window Opacity in Appearance value")
        }
        XCTAssertEqual(fieldPromptText(matchedOpacityField), "Window Opacity in Appearance value")
        XCTAssertEqual(
            SettingControl(item: try XCTUnwrap(store.setting("window.opacity")), store: store).controlLabel,
            "Window Opacity in Appearance"
        )
    }

    // MARK: - 2. P1 FontPickerPopover & ThemePickerPopover First-Render Filtering

    func testFontPickerPopoverDisplaysLoadedCatalogImmediatelyOnFirstRender() {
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

        let initial = FontPickerFilterResult(
            currentValue: "Menlo",
            isNullable: true,
            sameAsFamilyLabel: "Same as family",
            faces: faces,
            snapshot: snapshot,
            query: ""
        )
        XCTAssertEqual(initial.filteredMono, ["JetBrains Mono", "Menlo", "SF Mono"])
        XCTAssertTrue(initial.hasAnyMatch)

        let monoQuery = FontPickerFilterResult(
            currentValue: "Menlo",
            isNullable: true,
            sameAsFamilyLabel: "Same as family",
            faces: faces,
            snapshot: snapshot,
            query: "mono"
        )
        XCTAssertEqual(monoQuery.filteredMono, ["JetBrains Mono", "SF Mono"])
        XCTAssertEqual(monoQuery.filteredFaces.map(\.name), ["JetBrainsMono-Regular", "JetBrainsMono-Bold"])
        XCTAssertTrue(monoQuery.filteredOther.isEmpty)
        XCTAssertFalse(monoQuery.showSameAsFamily)

        // Hosting FontPickerPopover with an already-loaded snapshot must render matches on the
        // very first layout pass (never flashing "No matching fonts").
        var searchText = ""
        let popover = FontPickerPopover(
            currentValue: "Menlo",
            isNullable: true,
            sameAsFamilyLabel: "Same as family",
            currentFamily: "JetBrains Mono",
            faces: faces,
            snapshot: snapshot,
            searchText: Binding(get: { searchText }, set: { searchText = $0 }),
            onSelect: { _ in }
        )
        let (window, host) = renderHostedView(popover, size: NSSize(width: 290, height: 350))
        defer { window.orderOut(nil) }
        flushHostedLayout(host)

        let renderedStrings = allSubviews(of: host).compactMap { ($0 as? NSTextField)?.stringValue }
        XCTAssertFalse(
            renderedStrings.contains("No matching fonts"),
            "Loaded FontPickerPopover must not render empty state on initial presentation"
        )
        let scrollViews = allSubviews(of: host).compactMap { $0 as? NSScrollView }
        XCTAssertFalse(scrollViews.isEmpty, "Loaded FontPickerPopover must render the scrollable font list immediately")
    }

    func testThemePickerPopoverDisplaysMatchesImmediatelyOnFirstRender() {
        let choices = [
            ThemeChoice(name: "thurm", dark: true, own: true),
            ThemeChoice(name: "Tokyo Night", dark: true, own: false),
            ThemeChoice(name: "Catppuccin Latte", dark: false, own: false),
            ThemeChoice(name: "Solarized Dark", dark: true, own: false),
        ]

        XCTAssertEqual(ThemeCatalog.filterChoices(choices, current: "thurm", query: "").count, 4)
        XCTAssertEqual(
            ThemeCatalog.filterChoices(choices, current: "thurm", query: "latte").map(\.name),
            ["Catppuccin Latte"]
        )

        var searchText = ""
        let popover = ThemePickerPopover(
            currentName: "thurm",
            choices: choices,
            searchText: Binding(get: { searchText }, set: { searchText = $0 }),
            onSelect: { _ in },
            onChooseFile: nil
        )
        let (window, host) = renderHostedView(popover, size: NSSize(width: 310, height: 360))
        defer { window.orderOut(nil) }
        flushHostedLayout(host)

        let renderedStrings = allSubviews(of: host).compactMap { ($0 as? NSTextField)?.stringValue }
        XCTAssertFalse(
            renderedStrings.contains("No matching themes"),
            "ThemePickerPopover must not render empty state on initial presentation"
        )
        let scrollViews = allSubviews(of: host).compactMap { $0 as? NSScrollView }
        XCTAssertFalse(scrollViews.isEmpty, "ThemePickerPopover must render the scrollable theme list immediately")
    }

    // MARK: - 3. P1 PairPhoneSheet Init, Gating & QR Cache

    func testPairPhoneQRCacheRefreshStepReusesImageAndDistinguishesFailureFromPending() async {
        var cache = PairPhoneQRCache()
        let renderCounter = LockedFlagCounter()

        let key1 = PairPhoneQRKey(payload: "thurm://pair?d=abc", remoteCount: 1)
        if case .pending = cache.displayState(for: key1) {
            // expected before first render
        } else {
            XCTFail("Unrendered key must report .pending")
        }

        let firstOutcome = await PairPhoneQRCache.refreshStep(current: cache, key: key1) { key in
            renderCounter.record(isMainThread: Thread.isMainThread)
            return PhonePairing.qrCGImage(key.payload, remotes: key.remoteCount)
        }
        cache.apply(firstOutcome)
        XCTAssertEqual(renderCounter.count, 1)
        XCTAssertTrue(renderCounter.ranOffMain, "QR rasterization must run off the main thread")
        let firstImage = cache.image
        XCTAssertNotNil(firstImage)
        if case .ready(let img) = cache.displayState(for: key1) {
            XCTAssertTrue(img === firstImage)
        } else {
            XCTFail("Generated key must report .ready")
        }

        // Unrelated edits keep qrPayloadKey equal -> refreshStep returns .unchanged with zero regen.
        for _ in 0..<10 {
            let outcome = await PairPhoneQRCache.refreshStep(current: cache, key: key1) { key in
                renderCounter.record(isMainThread: Thread.isMainThread)
                return PhonePairing.qrCGImage(key.payload, remotes: key.remoteCount)
            }
            if case .unchanged = outcome {
                // expected
            } else {
                XCTFail("Identical key must return .unchanged")
            }
            cache.apply(outcome)
            XCTAssertTrue(cache.image === firstImage)
        }
        XCTAssertEqual(renderCounter.count, 1)

        // Changing payload invalidates and regenerates once.
        let key2 = PairPhoneQRKey(payload: "thurm://pair?d=xyz", remoteCount: 1)
        if case .pending = cache.displayState(for: key2) {
            // expected while unmatched
        } else {
            XCTFail("New unmatched key must report .pending")
        }
        let secondOutcome = await PairPhoneQRCache.refreshStep(current: cache, key: key2) { key in
            renderCounter.record(isMainThread: Thread.isMainThread)
            return PhonePairing.qrCGImage(key.payload, remotes: key.remoteCount)
        }
        cache.apply(secondOutcome)
        XCTAssertEqual(renderCounter.count, 2)
        XCTAssertFalse(cache.image === firstImage)

        // Changing remote count invalidates and regenerates once.
        let key3 = PairPhoneQRKey(payload: "thurm://pair?d=xyz", remoteCount: 7)
        let thirdOutcome = await PairPhoneQRCache.refreshStep(current: cache, key: key3) { key in
            renderCounter.record(isMainThread: Thread.isMainThread)
            return PhonePairing.qrCGImage(key.payload, remotes: key.remoteCount)
        }
        cache.apply(thirdOutcome)
        XCTAssertEqual(renderCounter.count, 3)

        // Failed CoreImage render (nil) transitions to .failed (never stuck in .pending) and does not loop.
        let failedKey = PairPhoneQRKey(payload: "thurm://pair?d=oversized", remoteCount: 20)
        let failOutcome = await PairPhoneQRCache.refreshStep(current: cache, key: failedKey) { _ in
            renderCounter.record(isMainThread: Thread.isMainThread)
            return nil
        }
        cache.apply(failOutcome)
        XCTAssertEqual(renderCounter.count, 4)
        if case .failed = cache.displayState(for: failedKey) {
            // expected
        } else {
            XCTFail("Nil QR render for matching key must report .failed, not .pending")
        }
        let retrySameFail = await PairPhoneQRCache.refreshStep(current: cache, key: failedKey) { _ in
            renderCounter.record(isMainThread: Thread.isMainThread)
            return nil
        }
        if case .unchanged = retrySameFail {
            // expected: no infinite retry loop for the same failed key
        } else {
            XCTFail("Same failed key must not loop regeneration")
        }
        XCTAssertEqual(renderCounter.count, 4)

        // Clearing when pairing becomes unavailable resets cache.
        let clearOutcome = await PairPhoneQRCache.refreshStep(current: cache, key: nil) { _ in nil }
        cache.apply(clearOutcome)
        XCTAssertNil(cache.key)
        XCTAssertNil(cache.image)
    }

    func testPairPhoneQRCacheRefreshStepReturnsUnchangedWhenCancelled() async {
        var cache = PairPhoneQRCache()
        let keyA = PairPhoneQRKey(payload: "thurm://pair?d=a", remoteCount: 0)
        let seeded = await PairPhoneQRCache.refreshStep(current: cache, key: keyA) { key in
            PhonePairing.qrCGImage(key.payload, remotes: key.remoteCount)
        }
        cache.apply(seeded)
        let seededImage = cache.image
        XCTAssertNotNil(seededImage)

        // A cancelled refresh for a nil key must NOT clear the active cache entry.
        let snapshotCache = cache
        let cancelledClearTask = Task { @MainActor in
            await PairPhoneQRCache.refreshStep(current: snapshotCache, key: nil) { _ in nil }
        }
        cancelledClearTask.cancel()
        let clearOutcome = await cancelledClearTask.value
        if case .unchanged = clearOutcome {
            // expected
        } else {
            XCTFail("Cancelled nil-key refresh must return .unchanged")
        }

        // A cancelled refresh for a superseded key must return .unchanged without overwriting cache.
        let keyB = PairPhoneQRKey(payload: "thurm://pair?d=b", remoteCount: 0)
        let renderCalls = LockedFlagCounter()
        let cancelledRenderTask = Task { @MainActor in
            await PairPhoneQRCache.refreshStep(current: snapshotCache, key: keyB) { key in
                renderCalls.record(isMainThread: Thread.isMainThread)
                return PhonePairing.qrCGImage(key.payload, remotes: key.remoteCount)
            }
        }
        cancelledRenderTask.cancel()
        let renderOutcome = await cancelledRenderTask.value
        if case .unchanged = renderOutcome {
            // expected
        } else {
            XCTFail("Cancelled render refresh must return .unchanged")
        }
        cache.apply(renderOutcome)
        XCTAssertEqual(cache.key, keyA)
        XCTAssertTrue(cache.image === seededImage)
        XCTAssertEqual(renderCalls.count, 0)

        // Cancellation that happens AFTER off-main QR rendering has already started must still
        // discard the completed image and leave the seeded cache untouched.
        let renderEntered = expectation(description: "off-main QR render entered")
        let releaseRenderer = DispatchSemaphore(value: 0)
        let inFlightCalls = LockedFlagCounter()
        let inFlightTask = Task { @MainActor in
            await PairPhoneQRCache.refreshStep(current: snapshotCache, key: keyB) { key in
                inFlightCalls.record(isMainThread: Thread.isMainThread)
                renderEntered.fulfill()
                releaseRenderer.wait()
                return PhonePairing.qrCGImage(key.payload, remotes: key.remoteCount)
            }
        }
        await fulfillment(of: [renderEntered], timeout: 5.0)
        inFlightTask.cancel()
        releaseRenderer.signal()
        let inFlightOutcome = await inFlightTask.value
        if case .unchanged = inFlightOutcome {
            // expected
        } else {
            XCTFail("In-flight cancelled render must return .unchanged after renderer finishes")
        }
        cache.apply(inFlightOutcome)
        XCTAssertEqual(cache.key, keyA)
        XCTAssertTrue(cache.image === seededImage)
        XCTAssertEqual(inFlightCalls.count, 1)
        XCTAssertTrue(inFlightCalls.ranOffMain)
    }

    func testPairPhoneQRCGImageEncodesExactPairingPayload() throws {
        let payload = "thurm://pair?d=eyJob3N0IjoibWFjLmxvY2FsIiwicG9ydCI6MjJ9"
        let cgImage = try XCTUnwrap(PhonePairing.qrCGImage(payload, remotes: 0))
        XCTAssertGreaterThan(cgImage.width, 0)
        XCTAssertGreaterThan(cgImage.height, 0)

        let detector = try XCTUnwrap(
            CIDetector(
                ofType: CIDetectorTypeQRCode,
                context: nil,
                options: [CIDetectorAccuracy: CIDetectorAccuracyHigh]
            )
        )
        let features = detector.features(in: CIImage(cgImage: cgImage))
        let decoded = features.compactMap { ($0 as? CIQRCodeFeature)?.messageString }
        XCTAssertEqual(decoded, [payload], "Decoded QR message must match the input pairing payload")
    }

    func testPairPhoneSheetDefersLoadersUntilHostedAndRunsOffMainThread() {
        let localDataCounter = LockedFlagCounter()
        let hostNameCounter = LockedFlagCounter()
        let localDataLoaded = expectation(description: "loadLocalData runs when hosted")
        let hostNameLoaded = expectation(description: "loadDefaultHostName runs when hosted")

        let loader = PairPhoneLoader(
            loadLocalData: {
                localDataCounter.record(isMainThread: Thread.isMainThread)
                localDataLoaded.fulfill()
                return PairPhoneLoader.LocalData(
                    devices: [],
                    hostKeys: ["SHA256:testkey"],
                    localizedName: "Test Mac"
                )
            },
            loadDefaultHostName: {
                hostNameCounter.record(isMainThread: Thread.isMainThread)
                hostNameLoaded.fulfill()
                return "test-mac.local"
            }
        )

        let sheet = PairPhoneSheet(remotes: RemoteHosts(), loader: loader, runAppearanceTasks: false)
        XCTAssertEqual(localDataCounter.count, 0, "PairPhoneSheet.init must not read authorized_keys or /etc/ssh synchronously")
        XCTAssertEqual(hostNameCounter.count, 0, "PairPhoneSheet.init must not query defaultHostName synchronously")

        let (window, _) = renderHostedView(sheet, size: NSSize(width: 640, height: 500))
        defer { window.orderOut(nil) }

        wait(for: [localDataLoaded, hostNameLoaded], timeout: 5.0)
        XCTAssertEqual(localDataCounter.count, 1)
        XCTAssertEqual(hostNameCounter.count, 1)
        XCTAssertTrue(localDataCounter.ranOffMain, "loadLocalData must run off the main thread")
        XCTAssertTrue(hostNameCounter.ranOffMain, "loadDefaultHostName must run off the main thread")
    }

    func testPairPhoneGatingWithholdsPartialLinkAndSyncOnlyRevocationWhileLoadingLocalData() {
        // Cached Tailscale route must NOT enable pairing before local host-key discovery finishes.
        XCTAssertFalse(
            PhonePairing.sheetCanPair(
                loadingLocalData: true,
                loadingHost: false,
                host: "mac.local",
                port: 22,
                hostKeys: [],
                tailnet: "wss://mac.tail1234.ts.net/v1/connect",
                plain: []
            )
        )
        // Even after local keys finish, an unresolved blank host lookup must withhold the link so
        // SSH fallback host_keys are not omitted before defaultHostName resolves.
        XCTAssertFalse(
            PhonePairing.sheetCanPair(
                loadingLocalData: false,
                loadingHost: true,
                host: "",
                port: 22,
                hostKeys: ["SHA256:testkey"],
                tailnet: "wss://mac.tail1234.ts.net/v1/connect",
                plain: []
            )
        )
        // If the user explicitly typed a host while initial lookup is still running, pairing is allowed.
        XCTAssertTrue(
            PhonePairing.sheetCanPair(
                loadingLocalData: false,
                loadingHost: true,
                host: "custom-mac.local",
                port: 22,
                hostKeys: ["SHA256:testkey"],
                tailnet: "wss://mac.tail1234.ts.net/v1/connect",
                plain: []
            )
        )
        // Once host discovery completes, intentionally addressless Tailscale pairing is allowed.
        XCTAssertTrue(
            PhonePairing.sheetCanPair(
                loadingLocalData: false,
                loadingHost: false,
                host: "",
                port: 22,
                hostKeys: ["SHA256:testkey"],
                tailnet: "wss://mac.tail1234.ts.net/v1/connect",
                plain: []
            )
        )
        // Once local discovery completes with no host keys, Tailscale-only pairing is still allowed.
        XCTAssertTrue(
            PhonePairing.sheetCanPair(
                loadingLocalData: false,
                loadingHost: false,
                host: "mac.local",
                port: 22,
                hostKeys: [],
                tailnet: "wss://mac.tail1234.ts.net/v1/connect",
                plain: []
            )
        )
        // Once local discovery completes with host keys, SSH pairing is allowed.
        XCTAssertTrue(
            PhonePairing.sheetCanPair(
                loadingLocalData: false,
                host: "mac.local",
                port: 22,
                hostKeys: ["SHA256:abc"],
                tailnet: nil,
                plain: []
            )
        )

        // Trusted writer matching an SSH device must NOT be offered as sync-only while local devices load.
        let sshPhone = PhonePairing.Device(name: "iPhone", line: "ssh-ed25519 AAAA thurm-ios:iPhone")
        let writers = [
            PhonePairing.TrustedSyncWriter(name: "iPhone", pubkey: "pk-iphone"),
            PhonePairing.TrustedSyncWriter(name: "iPad", pubkey: "pk-ipad"),
        ]
        let whileLoading = PhonePairing.visibleLocalPairedDevices(
            loadingLocalData: true,
            devices: [],
            trustedSyncWriters: writers
        )
        XCTAssertTrue(whileLoading.sshDevices.isEmpty)
        XCTAssertTrue(whileLoading.syncOnlyWriters.isEmpty)

        let afterLoad = PhonePairing.visibleLocalPairedDevices(
            loadingLocalData: false,
            devices: [sshPhone],
            trustedSyncWriters: writers
        )
        XCTAssertEqual(afterLoad.sshDevices.map(\.name), ["iPhone"])
        XCTAssertEqual(afterLoad.syncOnlyWriters.map(\.name), ["iPad"])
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

    func testSettingsThemeIncreaseContrastAndBoldTextWorkIndependentlyAndRoundTrip() {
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
            let contrastOnly = SettingsTheme.from(theme: base, increaseContrast: true, boldText: false)
            let boldOnly = SettingsTheme.from(theme: base, increaseContrast: false, boldText: true)
            let both = SettingsTheme.from(theme: base, increaseContrast: true, boldText: true)

            // Contrast-only boosts borders/dividers/tertiary contrast without promoting font weights.
            XCTAssertTrue(contrastOnly.increaseContrast)
            XCTAssertFalse(contrastOnly.boldText)
            XCTAssertGreaterThan(contrastOnly.cardBorderRGBA.alpha, standard.cardBorderRGBA.alpha, base.name)
            XCTAssertGreaterThan(contrastOnly.rowDividerRGBA.alpha, standard.rowDividerRGBA.alpha, base.name)
            XCTAssertGreaterThan(contrastOnly.inputBorderRGBA.alpha, standard.inputBorderRGBA.alpha, base.name)
            XCTAssertGreaterThan(contrastOnly.sidebarSelectionStrokeRGBA.alpha, standard.sidebarSelectionStrokeRGBA.alpha, base.name)
            XCTAssertGreaterThan(contrastOnly.segmentedSelectedStrokeRGBA.alpha, standard.segmentedSelectedStrokeRGBA.alpha, base.name)
            XCTAssertGreaterThan(contrastOnly.borderWidth, standard.borderWidth, base.name)
            XCTAssertEqual(contrastOnly.fontWeight(.regular), .regular, "\(base.name) contrast-only must not promote weights")
            XCTAssertEqual(contrastOnly.fontWeight(.medium), .medium, "\(base.name) contrast-only must not promote weights")

            let surfaces = [
                contrastOnly.windowBackgroundRGBA,
                contrastOnly.cardBackgroundRGBA,
                contrastOnly.sidebarBackgroundRGBA,
                contrastOnly.sidebarSelectionFillRGBA,
            ]
            for bg in surfaces {
                XCTAssertGreaterThanOrEqual(
                    SettingsTheme.contrastRatio(contrastOnly.tertiaryTextRGBA, bg),
                    4.5,
                    "\(base.name) tertiaryText must reach >= 4.5:1 under Increase Contrast"
                )
            }

            // Bold-only promotes font weights without altering borders or contrast tokens.
            XCTAssertFalse(boldOnly.increaseContrast)
            XCTAssertTrue(boldOnly.boldText)
            XCTAssertEqual(boldOnly.cardBorderRGBA, standard.cardBorderRGBA, "\(base.name) bold-only must not alter cardBorder")
            XCTAssertEqual(boldOnly.rowDividerRGBA, standard.rowDividerRGBA, "\(base.name) bold-only must not alter rowDivider")
            XCTAssertEqual(boldOnly.tertiaryTextRGBA, standard.tertiaryTextRGBA, "\(base.name) bold-only must not alter tertiaryText")
            XCTAssertEqual(boldOnly.borderWidth, standard.borderWidth)
            XCTAssertEqual(boldOnly.fontWeight(.light), .regular)
            XCTAssertEqual(boldOnly.fontWeight(.regular), .medium)
            XCTAssertEqual(boldOnly.fontWeight(.medium), .semibold)
            XCTAssertEqual(boldOnly.fontWeight(.semibold), .bold)
            XCTAssertEqual(boldOnly.fontWeight(.bold), .heavy)

            // Symmetric round-trip via adapted(increaseContrast:boldText:).
            XCTAssertEqual(standard.adapted(increaseContrast: true, boldText: false), contrastOnly)
            XCTAssertEqual(standard.adapted(increaseContrast: false, boldText: true), boldOnly)
            XCTAssertEqual(standard.adapted(increaseContrast: true, boldText: true), both)
            XCTAssertEqual(both.adapted(increaseContrast: false, boldText: false), standard)

            // ThemeTweakerRootView leaves increased contrast when SwiftUI environment switches back to .standard.
            let tweakerLeftHighContrast = ThemeTweakerRootView.resolvedTheme(
                base: both,
                colorSchemeContrast: .standard,
                legibilityWeight: .regular
            )
            XCTAssertEqual(tweakerLeftHighContrast, standard, "\(base.name) ThemeTweakerRootView must leave increased contrast")
        }
    }

    // MARK: - 5. P2/P3 AppKit, SwiftUI & HIG Polish

    func testWindowDragAreaRoutesSingleClickToDragAndDoubleClickToTitlebarAction() throws {
        let dragView = WindowDragArea.DragView(frame: NSRect(x: 0, y: 0, width: 200, height: 40))
        let window = RecordingDragWindow(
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

        // Ordinary single click must drag the window and not fire doubleClickHandler.
        let singleClickEvent = try XCTUnwrap(NSEvent.mouseEvent(
            with: .leftMouseDown,
            location: NSPoint(x: 50, y: 20),
            modifierFlags: [],
            timestamp: 0,
            windowNumber: window.windowNumber,
            context: nil,
            eventNumber: 1,
            clickCount: 1,
            pressure: 1
        ))
        dragView.mouseDown(with: singleClickEvent)
        XCTAssertEqual(window.dragCallCount, 1)
        XCTAssertEqual(doubleClickCount, 0)

        // Second click must invoke doubleClickHandler and not start another drag.
        let doubleClickEvent = try XCTUnwrap(NSEvent.mouseEvent(
            with: .leftMouseDown,
            location: NSPoint(x: 50, y: 20),
            modifierFlags: [],
            timestamp: 0,
            windowNumber: window.windowNumber,
            context: nil,
            eventNumber: 2,
            clickCount: 2,
            pressure: 1
        ))
        dragView.mouseDown(with: doubleClickEvent)

        XCTAssertEqual(window.dragCallCount, 1)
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

    func testFontCatalogBuildSnapshotExitsEarlyOnCancellation() {
        XCTAssertNil(FontCatalog.buildSnapshot(isCancelled: { true }))

        var checks = 0
        let cancelledDuringEnumeration = FontCatalog.buildSnapshot(isCancelled: {
            checks += 1
            return checks >= 3
        })
        XCTAssertNil(cancelledDuringEnumeration, "FontCatalog.buildSnapshot must abort during descriptor enumeration when cancelled")
        XCTAssertEqual(checks, 3, "Enumeration must stop on the first cancelled descriptor check")
    }

    func testThemeTweakerWindowPreservesFrameAutosaveAcrossCloseAndReopen() throws {
        let autosaveKey = "NSWindow Frame \(ThemeTweakerWindowController.frameAutosaveName)"
        let previousSavedFrame = UserDefaults.standard.object(forKey: autosaveKey)
        defer {
            ThemeTweakerWindowController.shared.close()
            if let previousSavedFrame {
                UserDefaults.standard.set(previousSavedFrame, forKey: autosaveKey)
            } else {
                UserDefaults.standard.removeObject(forKey: autosaveKey)
            }
        }
        UserDefaults.standard.removeObject(forKey: autosaveKey)

        let controller = ThemeTweakerWindowController.shared
        controller.show()
        let firstWindow = try XCTUnwrap(controller.windowForTesting)
        XCTAssertEqual(firstWindow.frameAutosaveName, ThemeTweakerWindowController.frameAutosaveName)
        XCTAssertEqual(ThemeTweakerWindowController.frameAutosaveName, "ThemeTweakerWindow")

        let visible = NSScreen.main?.visibleFrame ?? NSRect(x: 0, y: 0, width: 1200, height: 900)
        let customFrame = NSRect(
            x: floor(visible.minX + 73),
            y: floor(visible.minY + 61),
            width: 640,
            height: 610
        )
        firstWindow.setFrame(customFrame, display: false)
        let appliedFirstFrame = firstWindow.frame
        RunLoop.main.run(until: Date().addingTimeInterval(0.05))

        controller.close()
        controller.show()

        let reopenedWindow = try XCTUnwrap(controller.windowForTesting)
        XCTAssertEqual(
            reopenedWindow.frameAutosaveName,
            ThemeTweakerWindowController.frameAutosaveName,
            "Reopened ThemeTweakerWindow must still own its frameAutosaveName"
        )
        XCTAssertEqual(reopenedWindow.frame.origin.x, appliedFirstFrame.origin.x, accuracy: 1.0)
        XCTAssertEqual(reopenedWindow.frame.origin.y, appliedFirstFrame.origin.y, accuracy: 1.0)
        XCTAssertEqual(reopenedWindow.frame.size.width, appliedFirstFrame.size.width, accuracy: 1.0)
        XCTAssertEqual(reopenedWindow.frame.size.height, appliedFirstFrame.size.height, accuracy: 1.0)
    }

    func testStableCheckIdentityPreventsCollisionsWithLiteralSuffixedIDs() {
        let checks: [[String: Any]] = [
            ["id": "ssh", "title": "SSH"],
            ["id": "thurm", "title": "Thurm"],
            ["id": "ssh", "title": "SSH Secondary"],
            ["id": "ssh#1", "title": "Literal Suffixed"],
            ["title": "Daemon"],
            [:],
        ]
        let entries = StableCheckIdentity.entries(from: checks)
        XCTAssertEqual(entries.count, checks.count)
        XCTAssertEqual(Set(entries.map(\.id)).count, entries.count, "All doctor check IDs must be unique")
        XCTAssertEqual(entries[0].id, StableCheckIdentity.Entry.ID(rawID: "ssh", occurrence: 0))
        XCTAssertEqual(entries[1].id, StableCheckIdentity.Entry.ID(rawID: "thurm", occurrence: 0))
        XCTAssertEqual(entries[2].id, StableCheckIdentity.Entry.ID(rawID: "ssh", occurrence: 1))
        XCTAssertEqual(entries[3].id, StableCheckIdentity.Entry.ID(rawID: "ssh#1", occurrence: 0))
        XCTAssertEqual(entries[4].id, StableCheckIdentity.Entry.ID(rawID: "Daemon", occurrence: 0))
        XCTAssertEqual(entries[5].id, StableCheckIdentity.Entry.ID(rawID: "check", occurrence: 0))
    }

    func testNewTaskSheetCommandEntriesRemainStableAcrossPrepend() {
        let before = NewTaskSheet.stableCommandEntries(from: ["cargo test", "cargo test"])
        let after = NewTaskSheet.stableCommandEntries(from: ["echo init", "cargo test", "cargo test"])
        XCTAssertEqual(Set(after.map(\.id)).count, after.count)
        XCTAssertEqual(after[1].id, before[0].id)
        XCTAssertEqual(after[2].id, before[1].id)
    }

    func testPolicySettingsViewModelPreservesRuleIdentityAcrossMoveAndEdit() {
        let vm = PolicySettingsViewModel(
            loadPolicyAsync: { $0(nil) },
            savePolicyAsync: { _, done in done(nil) }
        )
        let ruleA = AgentPolicyRule(name: "allow-tests", action: .allow, tools: ["Bash"])
        let ruleB = AgentPolicyRule(name: "deny-push", action: .deny, tools: ["Bash"])
        vm.applySnapshot(AgentPolicySnapshot(
            defaultAction: .ask,
            auditEnabled: true,
            auditMaxEntries: 1000,
            source: "overlay",
            lockedDefault: nil,
            fileDenyRules: [],
            rules: [ruleA, ruleB],
            error: nil
        ))

        let idA = vm.editableRuleEntries[0].id
        let idB = vm.editableRuleEntries[1].id
        XCTAssertNotEqual(idA, idB)

        // Moving ruleA from index 0 to index 1 keeps its UUID attached.
        let moveDone = expectation(description: "move completes")
        vm.moveRule(from: 0, to: 1) { err in
            XCTAssertNil(err)
            moveDone.fulfill()
        }
        wait(for: [moveDone], timeout: 2.0)
        XCTAssertEqual(vm.editableRuleEntries.map(\.id), [idB, idA])
        XCTAssertEqual(vm.editableRules, vm.editableRuleEntries.map(\.rule))

        // Editing ruleA in place (changing name and action) keeps its UUID attached.
        let editedA = AgentPolicyRule(name: "ask-tests", action: .ask, tools: ["Bash"])
        let editDone = expectation(description: "edit completes")
        vm.updateRule(at: 1, rule: editedA) { err in
            XCTAssertNil(err)
            editDone.fulfill()
        }
        wait(for: [editDone], timeout: 2.0)
        XCTAssertEqual(vm.editableRuleEntries.map(\.id), [idB, idA])
        XCTAssertEqual(vm.editableRules, vm.editableRuleEntries.map(\.rule))
        XCTAssertEqual(vm.editableRuleEntries[1].rule.name, "ask-tests")
        XCTAssertEqual(vm.editableRuleEntries[1].rule.action, .ask)
    }
}
