import AppKit
import CThurm
import XCTest
@testable import Thurm

@MainActor
final class SettingsUXAndErgonomicsTests: XCTestCase {
    private func savedConfigScope(_ body: () throws -> Void) rethrows {
        let saved = SessionManager.shared.config
        defer { SessionManager.shared.config = saved }
        try body()
    }

    // MARK: - 1. Config Decoding & Legacy Compatibility

    func testConfigDecodesErgonomicAndLegacyPaneHeaderValues() {
        let cfg = AppConfig()
        cfg.apply([
            "config": [
                "window": [
                    "option_as_alt": "automatic",
                    "pane_headers": "hover",
                    "toolbar_visibility": "hidden",
                    "focus_follows_mouse": true,
                    "pinch_to_zoom": false,
                ],
                "terminal": [
                    "terminal_anchor": "bottom",
                ],
            ],
        ])
        XCTAssertEqual(cfg.optionAsAlt, .automatic)
        XCTAssertEqual(cfg.paneHeaders, .hover)
        XCTAssertEqual(cfg.toolbarVisibility, .hidden)
        XCTAssertTrue(cfg.focusFollowsMouse)
        XCTAssertFalse(cfg.pinchToZoom)
        XCTAssertEqual(cfg.terminalAnchor, .bottom)

        // Legacy boolean compatibility
        cfg.apply(["config": ["window": ["pane_headers": false]]])
        XCTAssertEqual(cfg.paneHeaders, .hidden)
        cfg.apply(["config": ["window": ["pane_headers": true]]])
        XCTAssertEqual(cfg.paneHeaders, .always)
    }

    // MARK: - 2. Action-Unified Settings & Command Palette

    func testSettingsPaletteActionsGenerateLiveBoolEnumAndOpenOperations() throws {
        let json = """
        {
          "config_path": "/tmp/config.toml",
          "overlay_path": "/tmp/settings.toml",
          "config_read_only": false,
          "overlay_exists": false,
          "sections": [
            {"id": "window", "label": "Window"},
            {"id": "terminal", "label": "Terminal"}
          ],
          "settings": [
            {
              "key": "window.focus_follows_mouse",
              "section": "window",
              "label": "Focus Follows Mouse",
              "kind": "bool",
              "value": false,
              "default": false,
              "file_value": null,
              "overlay_value": null,
              "source": "default",
              "doc": "Focus panes on hover.",
              "options": [],
              "min": null,
              "max": null,
              "row": null,
              "column": null,
              "warning": null
            },
            {
              "key": "window.pane_headers",
              "section": "window",
              "label": "Pane Headers",
              "kind": "enum",
              "value": "always",
              "default": "always",
              "file_value": null,
              "overlay_value": null,
              "source": "default",
              "doc": "When pane headers show.",
              "options": ["always", "hover", "hidden"],
              "min": null,
              "max": null,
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
              "doc": "Lines kept in scrollback.",
              "options": [],
              "min": 0,
              "max": 100000,
              "row": null,
              "column": null,
              "warning": null
            }
          ],
          "warnings": [],
          "error": null
        }
        """
        let doc = try XCTUnwrap(SettingsDocument(json: json))
        let actions = SettingsPaletteActions.generate(from: doc)

        let boolAction = try XCTUnwrap(actions.first { $0.key == "window.focus_follows_mouse" })
        XCTAssertEqual(boolAction.title, "Setting: Focus Follows Mouse (Off \u{2192} On)")
        XCTAssertEqual(boolAction.operation, .setTOML(key: "window.focus_follows_mouse", tomlValue: "true"))

        let cycleAction = try XCTUnwrap(actions.first {
            $0.key == "window.pane_headers" && $0.title.contains("\u{2192}")
        })
        XCTAssertEqual(cycleAction.title, "Setting: Pane Headers (Always \u{2192} Hover)")
        XCTAssertEqual(cycleAction.operation, .setTOML(key: "window.pane_headers", tomlValue: "\"hover\""))

        let hoverChoice = try XCTUnwrap(actions.first {
            $0.key == "window.pane_headers" && $0.title == "Setting: Pane Headers: Hover"
        })
        XCTAssertEqual(hoverChoice.operation, .setTOML(key: "window.pane_headers", tomlValue: "\"hover\""))

        let openAction = try XCTUnwrap(actions.first { $0.key == "terminal.scrollback" })
        XCTAssertEqual(openAction.operation, .openInSettings(key: "terminal.scrollback"))
    }

    // MARK: - 3. Settings Search Spotlight & Visual Pictograms

    func testSettingsSpotlightAndSearchResultNavigation() throws {
        let json = """
        {
          "config_path": "/tmp/config.toml",
          "overlay_path": "/tmp/settings.toml",
          "config_read_only": false,
          "overlay_exists": false,
          "sections": [
            {"id": "appearance", "label": "Appearance"},
            {"id": "terminal", "label": "Terminal"}
          ],
          "settings": [
            {
              "key": "colors.theme",
              "section": "appearance",
              "label": "Theme",
              "kind": "theme",
              "value": "thurm",
              "default": "thurm",
              "source": "default",
              "doc": "Theme",
              "options": []
            },
            {
              "key": "terminal.terminal_anchor",
              "section": "terminal",
              "label": "Terminal Anchor",
              "kind": "enum",
              "value": "top",
              "default": "top",
              "source": "default",
              "doc": "Anchor content to top or bottom.",
              "options": ["top", "bottom"]
            }
          ],
          "warnings": [],
          "error": null
        }
        """
        let doc = try XCTUnwrap(SettingsDocument(json: json))
        let store = SettingsStore()
        store.loadForTesting(doc)
        XCTAssertEqual(store.selectedSection, "appearance")

        store.query = "anchor"
        XCTAssertNil(store.selectedSection)

        let anchorItem = try XCTUnwrap(store.setting("terminal.terminal_anchor"))
        store.selectSearchResult(anchorItem)
        XCTAssertEqual(store.query, "")
        XCTAssertEqual(store.selectedSection, "terminal")
        XCTAssertEqual(store.spotlightKey, "terminal.terminal_anchor")
    }

    func testSettingsPictogramsCoverAllLayoutAndErgonomicKeys() throws {
        for key in ["window.tab_style", "window.pane_headers", "window.toolbar_visibility", "terminal.terminal_anchor"] {
            let options = try XCTUnwrap(SettingsPictogramCatalog.options(for: key), "Missing pictograms for \(key)")
            XCTAssertGreaterThanOrEqual(options.count, 2)
            XCTAssertEqual(Set(options.map(\.value)).count, options.count)
            XCTAssertEqual(Set(options.map(\.kind)).count, options.count)
        }
        XCTAssertNil(SettingsPictogramCatalog.options(for: "font.size"))
    }

    // MARK: - 4. In-App Live Theme Tweaker

    func testThemeTweakerEditsPreviewUndoResetSaveAndCancel() {
        let base = Theme(
            name: "nord",
            foreground: 0xD8DEE9,
            background: 0x2E3440,
            cursor: 0x88C0D0,
            cursorText: 0x2E3440,
            selectionForeground: 0xD8DEE9,
            selectionBackground: 0x434C5E,
            palette: Array(repeating: 0x556677, count: 16)
        )
        var previews: [Theme?] = []
        var savedThemes: [Theme] = []

        let model = ThemeTweakerModel(
            baseTheme: base,
            onPreview: { previews.append($0) },
            onSave: { theme in
                savedThemes.append(theme)
                return nil
            }
        )

        model.setRGB(0x10141A, for: .background)
        model.setRGB(0xFF5533, for: .ansi(1))
        XCTAssertTrue(model.canUndo)
        XCTAssertTrue(model.canReset)
        XCTAssertEqual(previews.last??.background, 0x10141A)
        XCTAssertEqual(previews.last??.palette[1], 0xFF5533)

        model.undo()
        XCTAssertEqual(model.draft.background, 0x10141A)
        XCTAssertEqual(model.draft.palette[1], 0x556677)

        model.resetToBase()
        XCTAssertEqual(model.draft.background, base.background)

        // Invalid names are rejected cleanly without calling onSave
        model.customName = "../escape"
        XCTAssertFalse(model.saveCustomTheme())
        XCTAssertNotNil(model.errorMessage)
        XCTAssertTrue(savedThemes.isEmpty)

        model.customName = ".hidden"
        XCTAssertFalse(model.saveCustomTheme())

        model.customName = String(repeating: "a", count: 65)
        XCTAssertFalse(model.saveCustomTheme())

        // Valid name saves and suppresses cancel revert
        model.customName = "Nord Midnight 1.0"
        XCTAssertTrue(model.saveCustomTheme())
        XCTAssertNil(model.errorMessage)
        XCTAssertEqual(savedThemes.map(\.name), ["Nord Midnight 1.0"])

        let previewCountAfterSave = previews.count
        model.cancelIfNeeded()
        XCTAssertEqual(previews.count, previewCountAfterSave)

        // Unsaved close reverts live preview cleanly
        var cancelPreviews: [Theme?] = []
        let unsavedModel = ThemeTweakerModel(
            baseTheme: base,
            onPreview: { cancelPreviews.append($0) },
            onSave: { _ in nil }
        )
        unsavedModel.setRGB(0x010203, for: .cursor)
        unsavedModel.cancelIfNeeded()
        XCTAssertNil(cancelPreviews.last ?? Theme.fallback)
    }

    // MARK: - 5. Smart Option Key (`option_as_alt = "automatic"`)

    func testOptionAsAltAutomaticDistinguishesEmacsVsInternationalSymbolsAndDeadKeys() throws {
        func keyEvent(keyCode: UInt16, chars: String, unmodified: String, flags: NSEvent.ModifierFlags) throws -> NSEvent {
            try XCTUnwrap(NSEvent.keyEvent(
                with: .keyDown,
                location: .zero,
                modifierFlags: flags,
                timestamp: 0,
                windowNumber: 0,
                context: nil,
                characters: chars,
                charactersIgnoringModifiers: unmodified,
                isARepeat: false,
                keyCode: keyCode
            ))
        }

        // US Option+b ("∫") acts as Alt-b
        let optB = try keyEvent(keyCode: 0x0B, chars: "∫", unmodified: "b", flags: .option)
        XCTAssertTrue(KeyMapping.optionActsAsAlt(optB, setting: .automatic))

        // US Option+f ("ƒ") and Option+d ("∂") act as Alt-f / Alt-d
        let optF = try keyEvent(keyCode: 0x03, chars: "ƒ", unmodified: "f", flags: .option)
        XCTAssertTrue(KeyMapping.optionActsAsAlt(optF, setting: .automatic))

        // Named navigation key (Option+Left Arrow) acts as Alt+Left
        let leftChar = String(UnicodeScalar(NSLeftArrowFunctionKey)!)
        let optLeft = try keyEvent(keyCode: 0x7B, chars: leftChar, unmodified: leftChar, flags: [.option, .function])
        XCTAssertTrue(KeyMapping.optionActsAsAlt(optLeft, setting: .automatic))

        // German Option+5 -> "[", Option+l -> "@", Option+7 -> "|" preserve composed symbol
        let deBracket = try keyEvent(keyCode: 0x17, chars: "[", unmodified: "5", flags: .option)
        XCTAssertFalse(KeyMapping.optionActsAsAlt(deBracket, setting: .automatic))
        let deAt = try keyEvent(keyCode: 0x25, chars: "@", unmodified: "l", flags: .option)
        XCTAssertFalse(KeyMapping.optionActsAsAlt(deAt, setting: .automatic))
        let dePipe = try keyEvent(keyCode: 0x1A, chars: "|", unmodified: "7", flags: .option)
        XCTAssertFalse(KeyMapping.optionActsAsAlt(dePipe, setting: .automatic))

        // Dead key (e.g. Option+e producing empty `characters`) preserves dead-key composition
        let deadKey = try keyEvent(keyCode: 0x0E, chars: "", unmodified: "e", flags: .option)
        XCTAssertFalse(KeyMapping.optionActsAsAlt(deadKey, setting: .automatic))
    }

    // MARK: - 6. Pinch-to-Zoom Accumulator

    func testPinchZoomAccumulatorHysteresisAndReset() {
        var acc = PinchZoomAccumulator(threshold: 0.12)
        XCTAssertEqual(acc.consume(magnification: 0.05), 0)
        XCTAssertEqual(acc.consume(magnification: 0.05), 0)
        XCTAssertEqual(acc.consume(magnification: 0.03), 1) // total 0.13 -> +1 step, rem 0.01
        XCTAssertEqual(acc.consume(magnification: -0.25), -2) // total -0.24 -> -2 steps, rem ~0
        acc.reset()
        XCTAssertEqual(acc.accumulated, 0)
        XCTAssertEqual(acc.consume(magnification: .nan), 0)
    }

    // MARK: - 7. Focus Follows Mouse Gate

    func testFocusFollowsMousePolicyGuardsEveryUnsafeCondition() {
        let valid = FocusFollowsMouseInput(
            enabled: true,
            appIsActive: true,
            windowIsKey: true,
            hasModalWindow: false,
            isMenuTracking: false,
            hasPressedMouseButtons: false,
            isInteractivelyResizing: false,
            isPaletteVisible: false,
            isCompletionVisible: false,
            targetIsHitView: true,
            isAlreadyFocused: false
        )
        XCTAssertTrue(FocusFollowsMousePolicy.shouldFocus(valid))

        let checks: [(WritableKeyPath<FocusFollowsMouseInput, Bool>, Bool)] = [
            (\.enabled, false),
            (\.appIsActive, false),
            (\.windowIsKey, false),
            (\.hasModalWindow, true),
            (\.isMenuTracking, true),
            (\.hasPressedMouseButtons, true),
            (\.isInteractivelyResizing, true),
            (\.isPaletteVisible, true),
            (\.isCompletionVisible, true),
            (\.targetIsHitView, false),
            (\.isAlreadyFocused, true),
        ]
        for (path, badValue) in checks {
            var input = valid
            input[keyPath: path] = badValue
            XCTAssertFalse(FocusFollowsMousePolicy.shouldFocus(input))
        }
    }

    // MARK: - 8. Auto-Hide Pane Headers (`always` / `hover` / `hidden`)

    func testPaneHeaderHoverPolicyAndTabContentOverlay() throws {
        _ = NSApplication.shared
        let p1 = PaneKey.local(1)
        let p2 = PaneKey.local(2)
        let tiled: [(PaneKey, CGRect)] = [
            (p1, CGRect(x: 0, y: 0, width: 400, height: 600)),
            (p2, CGRect(x: 401, y: 0, width: 399, height: 600)),
        ]
        XCTAssertNil(PaneHeaderHoverPolicy.hoveredPane(
            mode: .hidden, point: CGPoint(x: 50, y: 10), tiledFrames: tiled, occludingFrames: [], currentHovered: nil
        ))
        XCTAssertEqual(PaneHeaderHoverPolicy.hoveredPane(
            mode: .hover, point: CGPoint(x: 50, y: 10), tiledFrames: tiled, occludingFrames: [], currentHovered: nil
        ), p1)
        XCTAssertEqual(PaneHeaderHoverPolicy.hoveredPane(
            mode: .hover, point: CGPoint(x: 450, y: 10), tiledFrames: tiled, occludingFrames: [], currentHovered: p1
        ), p2)
        // Below top reveal strip hides header
        XCTAssertNil(PaneHeaderHoverPolicy.hoveredPane(
            mode: .hover, point: CGPoint(x: 50, y: 120), tiledFrames: tiled, occludingFrames: [], currentHovered: p1
        ))
        // Occluded by floating card does not reveal tiled header beneath
        XCTAssertNil(PaneHeaderHoverPolicy.hoveredPane(
            mode: .hover,
            point: CGPoint(x: 50, y: 10),
            tiledFrames: tiled,
            occludingFrames: [CGRect(x: 0, y: 0, width: 300, height: 300)],
            currentHovered: nil
        ))

        try savedConfigScope {
            SessionManager.shared.config.paneHeaders = .hover
            let content = TabContentView(
                root: .split(axis: .horizontal, ratio: 0.5, first: .leaf(p1), second: .leaf(p2)),
                focused: p1,
                zoomed: nil
            )
            content.frame = CGRect(x: 0, y: 0, width: 800, height: 600)
            content.layoutPanes()
            defer { content.detachAll() }

            XCTAssertFalse(content.showsHeaders)
            XCTAssertEqual(content.views[p1]?.frame.height, 600)
            XCTAssertNil(content.headerForTesting(p1))

            content.updateHeaderHover(at: CGPoint(x: 40, y: 12))
            XCTAssertEqual(content.hoveredHeaderPane, p1)
            let header = try XCTUnwrap(content.headerForTesting(p1))
            XCTAssertTrue(header.isHoverOverlay)
            XCTAssertEqual(content.views[p1]?.frame.height, 600, "Hover header must not shrink terminal grid")

            content.updateHeaderHover(at: CGPoint(x: 40, y: 200))
            XCTAssertNil(content.hoveredHeaderPane)
            XCTAssertNil(content.headerForTesting(p1))
        }
    }

    // MARK: - 9. Auto-Hide Toolbar (`always` / `hover` / `hidden`)

    func testToolbarHoverStateMachineAndRevealBand() {
        XCTAssertTrue(ToolbarHoverState(visibility: .always, pointerInRevealStrip: false, isDraggingTab: false, hasOpenMenu: false).shouldShowToolbar)
        XCTAssertFalse(ToolbarHoverState(visibility: .hidden, pointerInRevealStrip: true, isDraggingTab: true, hasOpenMenu: true).shouldShowToolbar)

        XCTAssertFalse(ToolbarHoverState(visibility: .hover, pointerInRevealStrip: false, isDraggingTab: false, hasOpenMenu: false).shouldShowToolbar)
        XCTAssertTrue(ToolbarHoverState(visibility: .hover, pointerInRevealStrip: true, isDraggingTab: false, hasOpenMenu: false).shouldShowToolbar)
        XCTAssertTrue(ToolbarHoverState(visibility: .hover, pointerInRevealStrip: false, isDraggingTab: true, hasOpenMenu: false).shouldShowToolbar)
        XCTAssertTrue(ToolbarHoverState(visibility: .hover, pointerInRevealStrip: false, isDraggingTab: false, hasOpenMenu: true).shouldShowToolbar)

        // AppKit window coordinates have y=windowHeight at the top edge
        XCTAssertTrue(ToolbarHoverPolicy.isPointInRevealStrip(windowPoint: CGPoint(x: 200, y: 585), windowHeight: 600, titlebarHeight: 38))
        XCTAssertFalse(ToolbarHoverPolicy.isPointInRevealStrip(windowPoint: CGPoint(x: 200, y: 400), windowHeight: 600, titlebarHeight: 38))
    }

    // MARK: - 10. Terminal Bottom Anchor & Pointer Hit-Testing

    func testTerminalAnchorBottomOffsetAndCellPositionHitTesting() {
        let cols = 10
        let rows = 24
        let blankCell = thurm_cell(
            ch: 0x20,
            fg: 0xFFFFFF,
            bg: 0x000000,
            ul: kNoColor,
            flags: CellFlag.defaultBackground,
            link: 0
        )
        var cells = Array(repeating: blankCell, count: cols * rows)
        // Put visible output at row 5 (col 2), plus concealed hidden text at row 12 (should be ignored)
        cells[5 * cols + 2].ch = UInt32(Character("x").asciiValue!)
        cells[12 * cols + 2].ch = UInt32(Character("s").asciiValue!)
        cells[12 * cols + 2].flags |= CellFlag.hidden

        let offset = TerminalAnchorLayout.pixelOffsetY(
            anchorBottom: true,
            modes: 0,
            displayOffset: 0,
            scrollY: 0,
            cols: cols,
            rows: rows,
            cursorRow: 3,
            cellHeight: 20,
            cells: cells,
            rowClusters: []
        )
        // Row 5 is last non-empty visible row -> 18 empty rows -> 360px offset
        XCTAssertEqual(offset, 18 * 20)

        // Alt screen and scrolled back disable bottom anchoring
        XCTAssertEqual(TerminalAnchorLayout.pixelOffsetY(
            anchorBottom: true, modes: TermMode.altScreen, displayOffset: 0, scrollY: 0,
            cols: cols, rows: rows, cursorRow: 3, cellHeight: 20, cells: cells, rowClusters: []
        ), 0)
        XCTAssertEqual(TerminalAnchorLayout.pixelOffsetY(
            anchorBottom: true, modes: 0, displayOffset: 2, scrollY: 0,
            cols: cols, rows: rows, cursorRow: 3, cellHeight: 20, cells: cells, rowClusters: []
        ), 0)

        // Pointer over shifted visual row 0 (point.y * scale == 360 + 5) maps back to logical row 0
        let hit = TerminalInputLogic.cellPosition(
            point: CGPoint(x: 15, y: (360 + 5) / 2.0),
            scale: 2.0,
            padXPixels: 0,
            padYPixels: 0,
            smoothScrollY: 0,
            cellWidth: 10,
            cellHeight: 20,
            gridCols: 80,
            gridRows: 24,
            anchorYOffsetPixels: offset
        )
        XCTAssertEqual(hit.row, 0)
        XCTAssertTrue(hit.inGrid)

        // Pointer in the empty space above the anchored content is out of grid
        let above = TerminalInputLogic.cellPosition(
            point: CGPoint(x: 15, y: 20),
            scale: 2.0,
            padXPixels: 0,
            padYPixels: 0,
            smoothScrollY: 0,
            cellWidth: 10,
            cellHeight: 20,
            gridCols: 80,
            gridRows: 24,
            anchorYOffsetPixels: offset
        )
        XCTAssertFalse(above.inGrid)
    }
}
