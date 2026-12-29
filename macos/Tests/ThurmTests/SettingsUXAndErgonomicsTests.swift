import AppKit
import CThurm
import Metal
import QuartzCore
import XCTest
@testable import Thurm

private final class AnchorTestDrawable: NSObject, CAMetalDrawable {
    let texture: MTLTexture
    unowned let layer: CAMetalLayer
    let drawableID: Int = 0
    var presentedTime: CFTimeInterval = 0

    init(texture: MTLTexture, layer: CAMetalLayer) {
        self.texture = texture
        self.layer = layer
    }

    func present() { presentedTime = CACurrentMediaTime() }
    func present(at presentationTime: CFTimeInterval) { self.presentedTime = presentationTime }
    func present(afterMinimumDuration duration: CFTimeInterval) { presentedTime = CACurrentMediaTime() }
    func addPresentedHandler(_ block: @escaping MTLDrawablePresentedHandler) {}
}

private final class AnchorTestMetalLayer: CAMetalLayer {
    override init() {
        super.init()
        presentsWithTransaction = true
    }

    required init?(coder: NSCoder) {
        fatalError("init(coder:) is not supported")
    }

    override func nextDrawable() -> (any CAMetalDrawable)? {
        let w = Int(drawableSize.width)
        let h = Int(drawableSize.height)
        guard let device, w > 0, h > 0 else { return nil }
        let desc = MTLTextureDescriptor.texture2DDescriptor(
            pixelFormat: .bgra8Unorm, width: w, height: h, mipmapped: false
        )
        desc.usage = [.renderTarget, .shaderRead]
        desc.storageMode = .shared
        guard let texture = device.makeTexture(descriptor: desc) else { return nil }
        return AnchorTestDrawable(texture: texture, layer: self)
    }
}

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

    func testConfigDecodesCommandBlockSettingsAndDefaults() {
        let defaults = AppConfig()
        XCTAssertEqual(defaults.commandBlocksGutter, .quiet)
        XCTAssertEqual(defaults.commandBlocksStickyHeader, .scrollback)
        XCTAssertTrue(defaults.commandBlocksBadges)

        let cfg = AppConfig()
        cfg.apply([
            "config": [
                "terminal": [
                    "command_blocks_gutter": "always",
                    "command_blocks_sticky_header": "off",
                    "command_blocks_badges": false,
                ],
            ],
        ])
        XCTAssertEqual(cfg.commandBlocksGutter, .always)
        XCTAssertEqual(cfg.commandBlocksStickyHeader, .off)
        XCTAssertFalse(cfg.commandBlocksBadges)

        cfg.apply([
            "config": [
                "terminal": [
                    "command_blocks_gutter": "off",
                    "command_blocks_sticky_header": "always",
                    "command_blocks_badges": true,
                ],
            ],
        ])
        XCTAssertEqual(cfg.commandBlocksGutter, .off)
        XCTAssertEqual(cfg.commandBlocksStickyHeader, .always)
        XCTAssertTrue(cfg.commandBlocksBadges)

        // Invalid enum values preserve prior setting instead of crashing or corrupting state.
        cfg.apply([
            "config": [
                "terminal": [
                    "command_blocks_gutter": "bogus",
                    "command_blocks_sticky_header": "bogus",
                ],
            ],
        ])
        XCTAssertEqual(cfg.commandBlocksGutter, .off)
        XCTAssertEqual(cfg.commandBlocksStickyHeader, .always)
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
        XCTAssertEqual(boolAction.operation, .setValue(key: "window.focus_follows_mouse", value: .bool(true)))

        let cycleAction = try XCTUnwrap(actions.first {
            $0.key == "window.pane_headers" && $0.title.contains("\u{2192}")
        })
        XCTAssertEqual(cycleAction.title, "Setting: Pane Headers (Always \u{2192} Hover)")
        XCTAssertEqual(cycleAction.operation, .setValue(key: "window.pane_headers", value: .string("hover")))

        let hoverChoice = try XCTUnwrap(actions.first {
            $0.key == "window.pane_headers" && $0.title == "Setting: Pane Headers: Hover"
        })
        XCTAssertEqual(hoverChoice.operation, .setValue(key: "window.pane_headers", value: .string("hover")))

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
        let firstGeneration = store.spotlightRequest?.generation

        store.highlight("terminal.terminal_anchor")
        XCTAssertNotEqual(store.spotlightRequest?.generation, firstGeneration)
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

        let t0 = Date(timeIntervalSince1970: 1_700_000_000)
        // Rapid consecutive color-picker ticks on the same slot coalesce into one undo snapshot.
        model.setRGB(0x10141A, for: .background, now: t0)
        model.setRGB(0x11151B, for: .background, now: t0.addingTimeInterval(0.1))
        model.setRGB(0x12161C, for: .background, now: t0.addingTimeInterval(0.2))
        XCTAssertEqual(model.undoStack.count, 1)
        // Editing a different slot or after >0.5s pushes a new snapshot.
        model.setRGB(0xFF5533, for: .ansi(1), now: t0.addingTimeInterval(0.25))
        XCTAssertEqual(model.undoStack.count, 2)
        XCTAssertTrue(model.canUndo)
        XCTAssertTrue(model.canReset)
        XCTAssertEqual(previews.last??.background, 0x12161C)
        XCTAssertEqual(previews.last??.palette[1], 0xFF5533)

        model.undo()
        XCTAssertEqual(model.draft.background, 0x12161C)
        XCTAssertEqual(model.draft.palette[1], 0x556677)
        // After undo(), editing the same slot again pushes a fresh snapshot instead of coalescing.
        model.setRGB(0x13171D, for: .background, now: t0.addingTimeInterval(0.3))
        XCTAssertEqual(model.undoStack.count, 2)
        model.undo()
        XCTAssertEqual(model.draft.background, 0x12161C)
        // Undoing the coalesced drag reverts straight back to base background.
        model.undo()
        XCTAssertEqual(model.draft.background, base.background)
        // Restore background edit for the rest of the test.
        model.setRGB(0x10141A, for: .background, now: t0.addingTimeInterval(2.0))

        // Switching base theme preserves previous draft + baseTheme across undo()
        let altBase = Theme(
            name: "gruvbox",
            foreground: 0xEBDBB2,
            background: 0x282828,
            cursor: 0xFE8019,
            cursorText: 0x282828,
            selectionForeground: 0xEBDBB2,
            selectionBackground: 0x504945,
            palette: Array(repeating: 0x928374, count: 16)
        )
        model.loadBaseTheme(altBase)
        XCTAssertEqual(model.baseTheme.name, "gruvbox")
        XCTAssertEqual(model.draft.background, 0x282828)
        model.undo()
        XCTAssertEqual(model.baseTheme.name, "nord")
        XCTAssertEqual(model.draft.background, 0x10141A)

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
            hasAttachedSheet: false,
            isTextInputFirstResponder: false,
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
            (\.hasAttachedSheet, true),
            (\.isTextInputFirstResponder, true),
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
            mode: .hidden, point: CGPoint(x: 50, y: 4), tiledFrames: tiled, occludingFrames: [], currentHovered: nil
        ))
        // Trigger requires entering the narrow top 8pt strip when closed
        XCTAssertNil(PaneHeaderHoverPolicy.hoveredPane(
            mode: .hover, point: CGPoint(x: 50, y: 20), tiledFrames: tiled, occludingFrames: [], currentHovered: nil
        ))
        XCTAssertEqual(PaneHeaderHoverPolicy.hoveredPane(
            mode: .hover, point: CGPoint(x: 50, y: 4), tiledFrames: tiled, occludingFrames: [], currentHovered: nil
        ), p1)
        // Once revealed, hysteresis keeps p1 open inside headerHeight + 4
        XCTAssertEqual(PaneHeaderHoverPolicy.hoveredPane(
            mode: .hover, point: CGPoint(x: 50, y: 24), tiledFrames: tiled, occludingFrames: [], currentHovered: p1
        ), p1)
        // Entering p2's narrow top strip switches hover cleanly
        XCTAssertEqual(PaneHeaderHoverPolicy.hoveredPane(
            mode: .hover, point: CGPoint(x: 450, y: 4), tiledFrames: tiled, occludingFrames: [], currentHovered: p1
        ), p2)
        // Suppressed when palette/menu open or single-pane rule disallows hover
        XCTAssertNil(PaneHeaderHoverPolicy.hoveredPane(
            mode: .hover, point: CGPoint(x: 50, y: 4), tiledFrames: tiled, occludingFrames: [], currentHovered: nil,
            isSuppressed: true
        ))
        XCTAssertNil(PaneHeaderHoverPolicy.hoveredPane(
            mode: .hover, point: CGPoint(x: 50, y: 4), tiledFrames: tiled, occludingFrames: [], currentHovered: nil,
            allowsHover: false
        ))
        // Below hysteresis height hides header
        XCTAssertNil(PaneHeaderHoverPolicy.hoveredPane(
            mode: .hover, point: CGPoint(x: 50, y: 120), tiledFrames: tiled, occludingFrames: [], currentHovered: p1
        ))
        // Occluded by floating card does not reveal tiled header beneath
        XCTAssertNil(PaneHeaderHoverPolicy.hoveredPane(
            mode: .hover,
            point: CGPoint(x: 50, y: 4),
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

            // Row 1 click/hover does NOT trigger reveal
            content.updateHeaderHover(at: CGPoint(x: 40, y: 20))
            XCTAssertNil(content.hoveredHeaderPane)

            // Narrow top-edge hover reveals overlay header without shrinking terminal grid
            content.updateHeaderHover(at: CGPoint(x: 40, y: 4))
            XCTAssertEqual(content.hoveredHeaderPane, p1)
            let header = try XCTUnwrap(content.headerForTesting(p1))
            XCTAssertTrue(header.isHoverOverlay)
            XCTAssertEqual(content.views[p1]?.frame.height, 600, "Hover header must not shrink terminal grid")

            // Zooming away from p1 without sidebar/tabStrip clears p1's hover header cleanly
            content.zoom(p2, true)
            XCTAssertNil(content.hoveredHeaderPane)
            XCTAssertNil(content.headerForTesting(p1))
            content.zoom(p2, false)

            // With sidebar tabs (`allowsHoverHeaders == true`), hovering a zoomed pane preserves its header across layout passes
            let prevSidebar = SessionManager.shared.config.sidebarTabs
            SessionManager.shared.config.sidebarTabs = true
            defer { SessionManager.shared.config.sidebarTabs = prevSidebar }
            let hostController = SessionManager.shared.makeController(
                root: .split(axis: .horizontal, ratio: 0.5, first: .leaf(p1), second: .leaf(p2)),
                focused: p1,
                zoomed: p1,
                title: nil,
                frame: NSRect(x: 100, y: 100, width: 800, height: 600)
            )
            defer {
                hostController.closingWithoutConfirmation = true
                hostController.window?.close()
            }
            hostController.content.layoutPanes()
            let zoomedRect = try XCTUnwrap(hostController.content.visibleFrames.first { $0.0 == p1 }?.1)
            hostController.content.updateHeaderHover(at: CGPoint(x: zoomedRect.minX + 40, y: zoomedRect.minY + 4))
            XCTAssertEqual(hostController.content.hoveredHeaderPane, p1)
            hostController.content.layoutPanes()
            XCTAssertEqual(hostController.content.hoveredHeaderPane, p1, "Zoomed pane in sidebar mode must keep hover header")
            XCTAssertNotNil(hostController.content.headerForTesting(p1))

            content.updateHeaderHover(at: CGPoint(x: 40, y: 4))
            XCTAssertEqual(content.hoveredHeaderPane, p1)
            content.updateHeaderHover(at: CGPoint(x: 40, y: 200))
            XCTAssertNil(content.hoveredHeaderPane)
            XCTAssertNil(content.headerForTesting(p1))
        }
    }

    // MARK: - 9. Auto-Hide Toolbar (`always` / `hover` / `hidden`)

    func testToolbarHoverStateMachineAndRevealBand() {
        _ = NSApplication.shared
        XCTAssertTrue(ToolbarHoverState(visibility: .always, pointerInRevealStrip: false, isDraggingTab: false, hasOpenMenu: false).shouldShowToolbar)
        XCTAssertFalse(ToolbarHoverState(visibility: .hidden, pointerInRevealStrip: true, isDraggingTab: true, hasOpenMenu: true).shouldShowToolbar)

        XCTAssertFalse(ToolbarHoverState(visibility: .hover, pointerInRevealStrip: false, isDraggingTab: false, hasOpenMenu: false).shouldShowToolbar)
        XCTAssertTrue(ToolbarHoverState(visibility: .hover, pointerInRevealStrip: true, isDraggingTab: false, hasOpenMenu: false).shouldShowToolbar)
        XCTAssertTrue(ToolbarHoverState(visibility: .hover, pointerInRevealStrip: false, isDraggingTab: true, hasOpenMenu: false).shouldShowToolbar)
        // Right-click context menu must NOT pop open a hidden hover toolbar, whereas an already-open
        // hover toolbar stays open while menu tracking runs.
        XCTAssertFalse(ToolbarHoverState(visibility: .hover, pointerInRevealStrip: false, isDraggingTab: false, hasOpenMenu: true, wasShown: false).shouldShowToolbar)
        XCTAssertTrue(ToolbarHoverState(visibility: .hover, pointerInRevealStrip: false, isDraggingTab: false, hasOpenMenu: true, wasShown: true).shouldShowToolbar)

        // AppKit window coordinates have y=windowHeight at the top edge
        XCTAssertTrue(ToolbarHoverPolicy.isPointInRevealStrip(windowPoint: CGPoint(x: 200, y: 585), windowHeight: 600, titlebarHeight: 38))
        XCTAssertFalse(ToolbarHoverPolicy.isPointInRevealStrip(windowPoint: CGPoint(x: 200, y: 400), windowHeight: 600, titlebarHeight: 38))
        // Auxiliary NSToolbarFullScreenWindow uses local coordinates [0, titlebarHeight + 8]
        XCTAssertTrue(ToolbarHoverPolicy.isPointInRevealStrip(windowPoint: CGPoint(x: 200, y: 20), windowHeight: 38, titlebarHeight: 38, inAuxiliaryTitlebarWindow: true))
        XCTAssertFalse(ToolbarHoverPolicy.isPointInRevealStrip(windowPoint: CGPoint(x: 200, y: 60), windowHeight: 38, titlebarHeight: 38, inAuxiliaryTitlebarWindow: true))

        // Tracking area installs when `.hover` and tears down on `.always` and `close()`
        let win = TerminalWindow(
            contentRect: NSRect(x: 100, y: 100, width: 640, height: 480),
            styleMask: [.titled, .closable, .miniaturizable, .resizable],
            backing: .buffered,
            defer: false
        )
        win.isReleasedWhenClosed = false
        win.toolbarVisibility = .hover
        if win.titlebarView != nil {
            XCTAssertTrue(win.hasTitlebarHoverTrackingAreaForTesting)
        }
        win.close()
        XCTAssertFalse(win.hasTitlebarHoverTrackingAreaForTesting)
    }

    // MARK: - 10. Terminal Bottom Anchor, Kitty Images, Padding & Pointer Hit-Testing

    func testTerminalAnchorBottomWithKittyImagesAndPaddingExtend() throws {
        guard let device = MTLCreateSystemDefaultDevice() else {
            throw XCTSkip("Metal unavailable")
        }
        let cfg = AppConfig()
        cfg.fontFamily = "Menlo"
        let shaper = try XCTUnwrap(FontShaper(config: cfg, fontSize: 16, scale: 2, device: device))
        let cols = 10
        let rows = 12
        let blankCell = thurm_cell(
            ch: 0x20,
            fg: 0xFFFFFF,
            bg: 0x000000,
            ul: kNoColor,
            flags: CellFlag.defaultBackground,
            link: 0
        )
        var cells = Array(repeating: blankCell, count: cols * rows)
        // Row 0 has a colored top bar and Row 1 (cursor row) has a colored bottom status bar
        for c in 0..<cols {
            cells[c].bg = 0x224466
            cells[c].flags &= ~CellFlag.defaultBackground
            cells[cols + c].bg = 0x335577
            cells[cols + c].flags &= ~CellFlag.defaultBackground
        }
        var imagePlacement = thurm_image_placement()
        imagePlacement.image = 1
        imagePlacement.row = 4
        imagePlacement.rows = 3
        imagePlacement.cols = 4

        let offsetWithImage = TerminalAnchorLayout.pixelOffsetY(
            anchorBottom: true,
            modes: 0,
            displayOffset: 0,
            scrollY: 0,
            cols: cols,
            rows: rows,
            cursorRow: 1,
            cellHeight: shaper.cellHeight,
            cells: cells,
            rowClusters: [],
            images: [imagePlacement]
        )
        // Last occupied row is image row 6 (0-indexed) -> 7 used rows -> 5 empty top rows
        XCTAssertEqual(offsetWithImage, 5 * shaper.cellHeight)

        // Negative placement.row: fully off-screen above viewport is ignored; partially clipped still contributes
        let emptyCells = Array(repeating: blankCell, count: cols * rows)
        var offscreenNeg = thurm_image_placement()
        offscreenNeg.image = 2
        offscreenNeg.row = -5
        offscreenNeg.rows = 3
        XCTAssertEqual(
            TerminalAnchorLayout.lastNonEmptyRow(
                cells: emptyCells, rowClusters: [], cols: cols, rows: rows,
                images: [offscreenNeg], cellHeight: shaper.cellHeight
            ),
            -1
        )
        var clippedNeg = thurm_image_placement()
        clippedNeg.image = 3
        clippedNeg.row = -2
        clippedNeg.rows = 5
        XCTAssertEqual(
            TerminalAnchorLayout.lastNonEmptyRow(
                cells: emptyCells, rowClusters: [], cols: cols, rows: rows,
                images: [clippedNeg], cellHeight: shaper.cellHeight
            ),
            2
        )

        // Verify Renderer padding extension under bottom anchor does NOT paint row 0 over empty top band
        let renderer = TerminalRenderer()
        var info = thurm_grid_info()
        info.cols = UInt16(cols)
        info.rows = UInt16(rows)
        info.foreground = 0xFFFFFF
        info.background = 0x111111
        info.cursor_row = 1
        info.cursor_col = 0
        renderer.snapshot.applyTestFrame(info: info, cells: cells)

        let layer = AnchorTestMetalLayer()
        layer.device = device
        let vh = rows * shaper.cellHeight + 40
        let vw = cols * shaper.cellWidth + 20
        layer.drawableSize = CGSize(width: vw, height: vh)
        let params = RenderParams(
            pane: .local(1),
            shaper: shaper,
            padX: 10,
            padY: 16,
            viewportWidth: vw,
            viewportHeight: vh,
            focused: true,
            cursorOn: true,
            cursorThickness: 2,
            dim: 0,
            dimFill: 0,
            flash: 0,
            opacity: 1,
            themeBackground: 0x111111,
            themeForeground: 0xFFFFFF,
            hoverLink: 0,
            hoverSpan: nil,
            scrollY: 0,
            colors: ColorAdjustments(),
            paddingExtend: .always,
            terminalAnchorBottom: true
        )
        XCTAssertTrue(renderer.draw(layer: layer, params: params))
        let padRects = renderer.paddingBackgroundRectsForTesting
        // Must NOT have any top-band quad starting at y == 0 covering row 0's colored prompt
        XCTAssertFalse(padRects.contains { $0.y == 0 && $0.z >= Float(cols * shaper.cellWidth) })
        // Bottom padding band below last visible row still extends to viewport height
        let expectedBottomY = Float(16 + rows * shaper.cellHeight)
        XCTAssertTrue(padRects.contains { abs($0.y - expectedBottomY) < 0.5 })
    }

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
