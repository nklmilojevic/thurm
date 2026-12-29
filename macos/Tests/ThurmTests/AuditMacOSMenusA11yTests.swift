import AppKit
import SwiftUI
import XCTest
@testable import Thurm

@MainActor
final class AuditMacOSMenusA11yTests: XCTestCase {
    private var savedConfig: AppConfig?

    override func setUp() async throws {
        try await super.setUp()
        _ = NSApplication.shared
        savedConfig = SessionManager.shared.config
        SessionManager.shared.config = AppConfig()
        DisplayAccessibilityPreferences.overrideForTesting = nil
        TerminalWindowController.persistConfirmCloseForTesting = nil
        TerminalWindowController.onConfirmClosePersistFailureForTesting = nil
    }

    override func tearDown() async throws {
        DisplayAccessibilityPreferences.overrideForTesting = nil
        TerminalWindowController.persistConfirmCloseForTesting = nil
        TerminalWindowController.onConfirmClosePersistFailureForTesting = nil
        if let savedConfig {
            SessionManager.shared.config = savedConfig
            self.savedConfig = nil
        }
        try await super.tearDown()
    }

    // MARK: - 1. Edit Menu (Undo, Redo, Cut)

    private final class NonPasteboardTextView: NSTextView {
        var cutCallCount = 0

        override func cut(_ sender: Any?) {
            cutCallCount += 1
            let range = selectedRange()
            guard range.length > 0 else { return }
            replaceCharacters(in: range, with: "")
        }
    }

    func testEditMenuIncludesUndoRedoAndCutWithNilTargetAndResponderChainSupport() throws {
        let main = MainMenu.build()
        let editMenu = try XCTUnwrap(main.items.first(where: { $0.submenu?.title == "Edit" })?.submenu)

        let undoItem = try XCTUnwrap(editMenu.items.first(where: { $0.title == "Undo" }))
        let undoAction = try XCTUnwrap(undoItem.action)
        XCTAssertEqual(undoAction, NSSelectorFromString("undo:"))
        XCTAssertEqual(undoItem.keyEquivalent, "z")
        XCTAssertEqual(undoItem.keyEquivalentModifierMask, [.command])
        XCTAssertNil(undoItem.target)

        let redoItem = try XCTUnwrap(editMenu.items.first(where: { $0.title == "Redo" }))
        let redoAction = try XCTUnwrap(redoItem.action)
        XCTAssertEqual(redoAction, NSSelectorFromString("redo:"))
        XCTAssertEqual(redoItem.keyEquivalent, "z")
        XCTAssertEqual(redoItem.keyEquivalentModifierMask, [.command, .shift])
        XCTAssertNil(redoItem.target)

        let cutItem = try XCTUnwrap(editMenu.items.first(where: { $0.title == "Cut" }))
        let cutAction = try XCTUnwrap(cutItem.action)
        XCTAssertEqual(cutAction, #selector(NSText.cut(_:)))
        XCTAssertEqual(cutItem.keyEquivalent, "x")
        XCTAssertEqual(cutItem.keyEquivalentModifierMask, [.command])
        XCTAssertNil(cutItem.target)

        // Verify nil-target responder-chain dispatch on an NSTextView window without mutating the system clipboard.
        let win = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 320, height: 180),
                           styleMask: [.titled, .closable], backing: .buffered, defer: false)
        win.isReleasedWhenClosed = false
        defer { win.close() }
        let tv = NonPasteboardTextView(frame: NSRect(x: 0, y: 0, width: 300, height: 140))
        tv.allowsUndo = true
        win.contentView = tv
        win.makeKeyAndOrderFront(nil)
        win.makeFirstResponder(tv)
        tv.insertText("hello", replacementRange: NSRange(location: 0, length: 0))

        XCTAssertTrue(win.validateMenuItem(undoItem))
        if NSApp.keyWindow === win {
            XCTAssertTrue(NSApp.sendAction(undoAction, to: nil, from: undoItem))
            XCTAssertEqual(tv.string, "")
            XCTAssertTrue(win.validateMenuItem(redoItem))
            XCTAssertTrue(NSApp.sendAction(redoAction, to: nil, from: redoItem))
            XCTAssertEqual(tv.string, "hello")
            tv.setSelectedRange(NSRange(location: 2, length: 3))
            XCTAssertTrue(NSApp.sendAction(cutAction, to: nil, from: cutItem))
            XCTAssertEqual(tv.cutCallCount, 1)
            XCTAssertEqual(tv.string, "he")
        } else {
            // Headless XCTest without window server activation: walk the responder chain from firstResponder.
            XCTAssertTrue(tv.tryToPerform(undoAction, with: undoItem))
            XCTAssertEqual(tv.string, "")
            XCTAssertTrue(win.validateMenuItem(redoItem))
            XCTAssertTrue(tv.tryToPerform(redoAction, with: redoItem))
            XCTAssertEqual(tv.string, "hello")
            tv.setSelectedRange(NSRange(location: 2, length: 3))
            XCTAssertTrue(tv.tryToPerform(cutAction, with: cutItem))
            XCTAssertEqual(tv.cutCallCount, 1)
            XCTAssertEqual(tv.string, "he")
        }

        // Verify TerminalView does not claim Cut and TerminalWindow auto-disables empty Undo/Redo.
        let key = PaneKey.local(9001)
        let termController = TerminalWindowController(root: .leaf(key), focused: key, zoomed: nil,
                                                      title: "Term", contentSize: NSSize(width: 400, height: 300))
        defer { termController.window?.close() }
        let termWindow = try XCTUnwrap(termController.window)
        let termView = try XCTUnwrap(termController.content.focusedView)
        XCTAssertFalse(termView.responds(to: #selector(NSText.cut(_:))))
        XCTAssertFalse(termWindow.validateMenuItem(undoItem))
        XCTAssertFalse(termWindow.validateMenuItem(redoItem))
    }

    // MARK: - 2. Horizontal TabStrip Accessibility & Hover

    func testTabStripWorkspaceBlockAndTabPillAccessibilityAndHover() throws {
        let strip = TabStrip()
        strip.frame = NSRect(x: 0, y: 0, width: 640, height: TabStrip.height)

        // Icon buttons expose speakable labels and track hover.
        XCTAssertEqual(strip.paletteButtonForTesting.accessibilityLabel(), "Command Palette")
        XCTAssertEqual(strip.newTabButtonForTesting.accessibilityLabel(), "New Tab")
        XCTAssertNotEqual(strip.newTabButtonForTesting.image?.accessibilityDescription, "plus")

        let dummyEvent = try XCTUnwrap(NSEvent.enterExitEvent(
            with: .mouseEntered,
            location: .zero,
            modifierFlags: [],
            timestamp: 0,
            windowNumber: 0,
            context: nil,
            eventNumber: 1,
            trackingNumber: 1,
            userData: nil
        ))
        XCTAssertFalse(strip.paletteButtonForTesting.isHovered)
        strip.paletteButtonForTesting.mouseEntered(with: dummyEvent)
        XCTAssertTrue(strip.paletteButtonForTesting.isHovered)
        strip.paletteButtonForTesting.mouseExited(with: dummyEvent)
        XCTAssertFalse(strip.paletteButtonForTesting.isHovered)

        // WorkspaceBlock exposes popUpButton role, speakable label, keyboard focus, hover, and no raw symbol desc.
        let ws = strip.workspaceBlockForTesting
        ws.update(name: "core", host: localHost, fg: .white)
        XCTAssertTrue(ws.isAccessibilityElement())
        XCTAssertEqual(ws.accessibilityRole(), .popUpButton)
        XCTAssertEqual(ws.accessibilityLabel(), "Workspace: core, This Mac")
        XCTAssertFalse(ws.iconViewForTesting.isAccessibilityElement())
        XCTAssertNotEqual(ws.iconImageForTesting?.accessibilityDescription, "laptopcomputer")
        XCTAssertTrue(ws.acceptsFirstResponder)

        ws.update(name: "remote-api", host: "devbox", fg: .white)
        XCTAssertEqual(ws.accessibilityLabel(), "Workspace: remote-api, devbox")
        XCTAssertNotEqual(ws.iconImageForTesting?.accessibilityDescription, RemoteIcon.defaultSymbol)

        var wsPressed = 0
        ws.onPressForTesting = { wsPressed += 1 }
        XCTAssertTrue(ws.accessibilityPerformPress())
        XCTAssertEqual(wsPressed, 1)

        let returnEvent = try XCTUnwrap(NSEvent.keyEvent(
            with: .keyDown, location: .zero, modifierFlags: [], timestamp: 0, windowNumber: 0,
            context: nil, characters: "\r", charactersIgnoringModifiers: "\r", isARepeat: false, keyCode: 36
        ))
        ws.keyDown(with: returnEvent)
        XCTAssertEqual(wsPressed, 2)

        ws.mouseEntered(with: dummyEvent)
        XCTAssertTrue(ws.isHovered)
        ws.mouseExited(with: dummyEvent)
        XCTAssertFalse(ws.isHovered)

        // TabTrack exposes itself as an unignored .tabGroup and TabPills expose .radioButton, selected state,
        // descriptive label, press action, and "Close Tab" custom action without requiring hover.
        let track = strip.tabTrackForTesting
        XCTAssertTrue(track.isAccessibilityElement())
        XCTAssertEqual(track.accessibilityRole(), .tabGroup)
        let unignored = NSAccessibility.unignoredChildren(from: [track])
        XCTAssertTrue(unignored.contains { ($0 as AnyObject) === track })
        track.tabs = [
            TabTrack.Tab(window: nil, title: "zsh", icon: PaneIcon(nil), behind: [], status: .needsInput,
                         selected: true, muted: false, unread: true),
            TabTrack.Tab(window: nil, title: "server", icon: PaneIcon(nil), behind: [], status: .working,
                         selected: false, muted: true, unread: false),
        ]
        strip.layoutSubtreeIfNeeded()

        XCTAssertEqual(track.pills.count, 2)
        let first = track.pills[0]
        let second = track.pills[1]
        XCTAssertEqual((track.accessibilityTabs() as? [TabPill])?.count, 2)
        XCTAssertEqual((track.accessibilitySelectedChildren() as? [TabPill])?.count, 1)
        // AXContents must not mirror tab selector buttons.
        let contents = track.accessibilityContents() as? [TabPill] ?? []
        XCTAssertTrue(contents.isEmpty)

        XCTAssertTrue(first.isAccessibilityElement())
        XCTAssertEqual(first.accessibilityRole(), .radioButton)
        XCTAssertEqual(first.accessibilitySubrole()?.rawValue, "AXTabButton")
        XCTAssertTrue(first.isAccessibilitySelected())
        XCTAssertEqual(first.accessibilityValue() as? NSNumber, NSNumber(value: 1))
        XCTAssertEqual(first.accessibilityLabel(), "zsh, Agent needs input, Unread")

        XCTAssertFalse(second.isAccessibilitySelected())
        XCTAssertEqual(second.accessibilityValue() as? NSNumber, NSNumber(value: 0))
        XCTAssertEqual(second.accessibilityLabel(), "server, Agent working, Muted")

        var selectedSecond = 0
        var closedSecond = 0
        second.onSelectForTesting = { selectedSecond += 1 }
        second.onCloseForTesting = { closedSecond += 1 }
        XCTAssertTrue(second.accessibilityPerformPress())
        XCTAssertEqual(selectedSecond, 1)

        let actions = try XCTUnwrap(second.accessibilityCustomActions())
        let closeAction = try XCTUnwrap(actions.first(where: { $0.name == "Close Tab" }))
        let target = try XCTUnwrap(closeAction.target as? NSObject)
        let selector = try XCTUnwrap(closeAction.selector)
        _ = target.perform(selector)
        XCTAssertEqual(closedSecond, 1)

        // Keyboard selection on a tab pill whose focused surface is a browser restores the browser responder.
        let browserKey = PaneKey.local(9006)
        let browserID = "browser-tab-a11y"
        let browserSpec = BrowserSurfaceSpec(id: browserID, url: "http://localhost:5173/")
        let browserTab = TerminalWindowController(
            root: .split(axis: .horizontal, ratio: 0.5, first: .leaf(browserKey), second: .browser(browserSpec)),
            focused: browserKey,
            zoomed: nil,
            title: "Browser",
            contentSize: NSSize(width: 480, height: 320)
        )
        defer { browserTab.window?.close() }
        let browserWin = try XCTUnwrap(browserTab.window)
        browserTab.content.focusSurface(.browser(browserID))
        let browserResponder = try XCTUnwrap(browserTab.content.activeResponder(for: .browser(browserID)))
        XCTAssertNil(browserTab.content.focusedView)
        let browserStrip = TabStrip()
        browserStrip.frame = NSRect(x: 0, y: 0, width: 480, height: TabStrip.height)
        browserWin.contentView?.addSubview(browserStrip)
        let browserTrack = browserStrip.tabTrackForTesting
        browserTrack.tabs = [
            TabTrack.Tab(window: browserWin, title: "Browser", icon: PaneIcon(nil), behind: [], status: .none,
                         selected: true, muted: false, unread: false),
        ]
        browserStrip.layoutSubtreeIfNeeded()
        let browserPill = try XCTUnwrap(browserTrack.pills.first)
        browserWin.makeFirstResponder(browserPill)
        let spaceEvent = try XCTUnwrap(NSEvent.keyEvent(
            with: .keyDown, location: .zero, modifierFlags: [], timestamp: 0, windowNumber: 0,
            context: nil, characters: " ", charactersIgnoringModifiers: " ", isARepeat: false, keyCode: 49
        ))
        browserPill.keyDown(with: spaceEvent)
        let activeView = try XCTUnwrap(browserWin.firstResponder as? NSView)
        XCTAssertTrue(activeView.isDescendant(of: browserResponder))
    }

    // MARK: - 3. Cmd+W Routing on Terminal & Non-Terminal Windows

    private final class ClosableSecondaryWindow: NSWindow {
        var performCloseCalls = 0
        override func performClose(_ sender: Any?) {
            performCloseCalls += 1
        }
    }

    func testCmdWRoutingAndDynamicTitleAcrossWindowTypes() throws {
        let main = MainMenu.build()
        let closeItem = try XCTUnwrap(MainMenu.item(forAction: "close_pane", in: main))
        XCTAssertEqual(closeItem.action, #selector(AppDelegate.closeCurrent(_:)))
        XCTAssertEqual(closeItem.keyEquivalent, "w")

        let delegate = AppDelegate()

        // Non-terminal closable window (Settings, Diagnostics, ThemeTweaker, ProcessPanel, RemoteHosts)
        let secondary = ClosableSecondaryWindow(
            contentRect: NSRect(x: 0, y: 0, width: 320, height: 220),
            styleMask: [.titled, .closable, .resizable],
            backing: .buffered,
            defer: false
        )
        secondary.isReleasedWhenClosed = false
        XCTAssertTrue(delegate.validateCloseCurrent(closeItem, for: secondary))
        XCTAssertEqual(closeItem.title, "Close Window")
        delegate.closeWindowOrPane(secondary)
        XCTAssertEqual(secondary.performCloseCalls, 1)

        // Non-closable borderless panel
        let nonClosable = ClosableSecondaryWindow(
            contentRect: NSRect(x: 0, y: 0, width: 320, height: 220),
            styleMask: [.borderless],
            backing: .buffered,
            defer: false
        )
        nonClosable.isReleasedWhenClosed = false
        XCTAssertFalse(delegate.validateCloseCurrent(closeItem, for: nonClosable))
        XCTAssertEqual(closeItem.title, "Close Window")
        delegate.closeWindowOrPane(nonClosable)
        XCTAssertEqual(nonClosable.performCloseCalls, 0)

        // Terminal window: routes through closePane and closes the window when its last pane closes.
        let manager = SessionManager.shared
        let savedTransport = manager.undoCloseTransport
        let savedWorkspaces = manager.workspaces
        var closedPanes: [PaneKey] = []
        manager.undoCloseTransport = UndoCloseTransport(
            isConnected: { _ in true },
            supportsUndoClose: { _ in false },
            closePaneUndoableAsync: { _, _, completion in completion(false) },
            closePanesUndoableAsync: { _, _, _, completion in completion(false) },
            undoCloseAsync: { _, completion in completion(nil) },
            sendClosePane: { closedPanes.append($0) },
            currentEventSeq: { _ in 0 }
        )
        manager.workspaces = []
        manager.config.confirmClose = false
        let key = PaneKey.local(9002)
        let ws = manager.makeWorkspace(name: "cmdw-test")
        let controller = manager.makeController(root: .leaf(key), focused: key, zoomed: nil, title: "Main", frame: nil)
        controller.workspaceID = ws.id
        defer {
            if !controller.isClosed {
                controller.closingWithoutConfirmation = true
                controller.window?.close()
            }
            manager.undoCloseTransport = savedTransport
            manager.workspaces = savedWorkspaces
        }
        XCTAssertTrue(delegate.validateCloseCurrent(closeItem, for: controller.window))
        XCTAssertEqual(closeItem.title, "Close Pane")
        delegate.closeWindowOrPane(controller.window)
        XCTAssertEqual(closedPanes, [key])
        XCTAssertTrue(controller.isClosed)
        XCTAssertFalse(delegate.validateCloseCurrent(closeItem, for: controller.window))

        // No window
        XCTAssertFalse(delegate.validateCloseCurrent(closeItem, for: nil))
        XCTAssertEqual(closeItem.title, "Close Window")
    }

    // MARK: - 4. Reduce Transparency, Increase Contrast, and Bold Text

    func testDisplayAccessibilityPreferencesApplyToWindowsChromeAndSwiftUI() throws {
        let cfg = AppConfig()
        cfg.opacity = 0.65
        cfg.blur = 20
        cfg.material = .blend
        SessionManager.shared.config = cfg

        let key = PaneKey.local(9003)
        DisplayAccessibilityPreferences.overrideForTesting = DisplayAccessibilityPreferences(
            reduceTransparency: false, increaseContrast: false, boldText: false
        )
        let controller = TerminalWindowController(root: .leaf(key), focused: key, zoomed: nil,
                                                  title: "Blur", contentSize: NSSize(width: 480, height: 320))
        defer { controller.window?.close() }
        let win = try XCTUnwrap(controller.window)

        XCTAssertEqual(controller.opacity, 0.65, accuracy: 0.001)
        XCTAssertFalse(win.isOpaque)
        XCTAssertTrue(controller.hasBlurViewForTesting)

        // Turn on Reduce Transparency: window becomes opaque and NSVisualEffectView backdrops are removed.
        DisplayAccessibilityPreferences.overrideForTesting = DisplayAccessibilityPreferences(
            reduceTransparency: true, increaseContrast: false, boldText: false
        )
        controller.applyConfig()
        XCTAssertEqual(controller.opacity, 1.0, accuracy: 0.001)
        XCTAssertTrue(win.isOpaque)
        XCTAssertFalse(controller.hasBlurViewForTesting)
        XCTAssertFalse(controller.hasChromeBackdropForTesting)

        // Increase Contrast raises stroke, divider, and secondary text contrast in ChromePalette.
        let normal = ChromePalette(
            theme: cfg.theme,
            preferences: DisplayAccessibilityPreferences(reduceTransparency: false, increaseContrast: false, boldText: false)
        )
        let high = ChromePalette(
            theme: cfg.theme,
            preferences: DisplayAccessibilityPreferences(reduceTransparency: false, increaseContrast: true, boldText: false)
        )
        XCTAssertGreaterThan(high.stroke.alphaComponent, normal.stroke.alphaComponent)
        XCTAssertGreaterThan(high.strokeStrong.alphaComponent, normal.strokeStrong.alphaComponent)
        XCTAssertGreaterThan(high.contentSecondary.alphaComponent, normal.contentSecondary.alphaComponent)
        XCTAssertGreaterThan(high.strokeWidth, normal.strokeWidth)

        // Bold Text steps up system font weight.
        let regularPrefs = DisplayAccessibilityPreferences(reduceTransparency: false, increaseContrast: false, boldText: false)
        let boldPrefs = DisplayAccessibilityPreferences(reduceTransparency: false, increaseContrast: false, boldText: true)
        let regularFont = regularPrefs.systemFont(ofSize: 13, weight: .regular)
        let boldFont = boldPrefs.systemFont(ofSize: 13, weight: .regular)
        XCTAssertNotEqual(regularFont.fontName, boldFont.fontName)

        // readableColor boosts contrast under Increase Contrast (used by SyntaxHighlighter).
        let colors = ChromeColors(background: cfg.theme.background, foreground: cfg.theme.foreground,
                                  cursor: cfg.theme.cursor, palette: cfg.theme.palette, isDark: cfg.theme.isDark)
        let midGray = ChromeRGBA(0x6E7681)
        let standardReadable = colors.readableColor(midGray, on: colors.canvas, minimumContrast: 3.2, increasedContrast: false)
        let highContrastReadable = colors.readableColor(midGray, on: colors.canvas, minimumContrast: 3.2, increasedContrast: true)
        XCTAssertNotEqual(standardReadable, highContrastReadable)

        // AppKit SyntaxHighlighter.NSColorPalette and VirtualizedDiffView apply the same contrast target
        // and invalidate cached rendering when Increase Contrast toggles without changing the theme.
        let standardAppKit = SyntaxHighlighter.NSColorPalette(chrome: colors, background: colors.canvas, increasedContrast: false)
        let highAppKit = SyntaxHighlighter.NSColorPalette(chrome: colors, background: colors.canvas, increasedContrast: true)
        XCTAssertNotEqual(standardAppKit.keyword, highAppKit.keyword)

        let diffView = DiffContentView(frame: NSRect(x: 0, y: 0, width: 420, height: 180))
        let patch = "@@ -1,1 +1,1 @@\n-let oldVal = 1\n+let newVal = 2\n"
        let parsed = ParsedDiffDocument.parse(patch)
        diffView.configure(
            document: parsed,
            filePath: "sample.swift",
            chrome: normal,
            chromeColors: colors,
            increaseContrast: false
        )
        let normalDiffKeyword = try XCTUnwrap(diffView.syntaxPaletteForTesting?.keyword)
        diffView.resetInvalidatedRectForTesting()
        diffView.configure(
            document: parsed,
            filePath: "sample.swift",
            chrome: high,
            chromeColors: colors,
            increaseContrast: true
        )
        let highDiffKeyword = try XCTUnwrap(diffView.syntaxPaletteForTesting?.keyword)
        XCTAssertNotEqual(normalDiffKeyword, highDiffKeyword)
        XCTAssertFalse(diffView.lastInvalidatedRectForTesting.isEmpty)
    }

    func testDisplayAccessibilityObserverRefreshesTerminalFindBarPaletteAndPopover() throws {
        let cfg = AppConfig()
        cfg.opacity = 0.65
        cfg.blur = 16
        SessionManager.shared.config = cfg

        DisplayAccessibilityPreferences.overrideForTesting = DisplayAccessibilityPreferences(
            reduceTransparency: false, increaseContrast: false, boldText: false
        )

        let manager = SessionManager.shared
        let savedWorkspaces = manager.workspaces
        manager.workspaces = []
        let key = PaneKey.local(9004)
        let ws = manager.makeWorkspace(name: "a11y-observer")
        let controller = manager.makeController(root: .leaf(key), focused: key, zoomed: nil, title: "A11y", frame: nil)
        controller.workspaceID = ws.id
        let win = try XCTUnwrap(controller.window)
        win.orderBack(nil)
        defer {
            CommandPalette.shared.close()
            if SidebarHostsPopover.shared.activeListControllerForTesting != nil {
                SidebarHostsPopover.shared.toggle(relativeTo: controller.content)
            }
            if !controller.isClosed {
                controller.closingWithoutConfirmation = true
                win.close()
            }
            manager.workspaces = savedWorkspaces
        }

        // Open FindBar, CommandPalette, and SidebarHostsPopover before toggling display preferences.
        controller.content.showFindBar()
        let findBar = try XCTUnwrap(controller.content.findBar)
        let initialFindBorderWidth = findBar.layer?.borderWidth ?? 0

        CommandPalette.shared.show(
            items: [CommandPalette.Item(title: "Split Right", detail: "View", action: {})],
            over: win,
            placeholder: "Search…",
            footer: "1 command"
        )
        let paletteBg = try XCTUnwrap(CommandPalette.shared.backgroundViewForTesting)
        let initialPaletteBorderWidth = paletteBg.layer?.borderWidth ?? 0

        let anchor = NSView(frame: NSRect(x: 10, y: 10, width: 24, height: 24))
        controller.content.addSubview(anchor)
        SidebarHostsPopover.shared.toggle(relativeTo: anchor)
        let hostsController = try XCTUnwrap(SidebarHostsPopover.shared.activeListControllerForTesting)
        let initialPopoverFontName = hostsController.firstRowTitleFontForTesting?.fontName

        let sidebar = try XCTUnwrap(controller.sidebar)
        sidebar.reload()
        let initialSidebarReloads = sidebar.reloadCount

        // Flip Reduce Transparency, Increase Contrast, and Bold Text and trigger the observer.
        DisplayAccessibilityPreferences.overrideForTesting = DisplayAccessibilityPreferences(
            reduceTransparency: true, increaseContrast: true, boldText: true
        )
        DisplayAccessibilityObserver.shared.handleDisplayOptionsChanged()

        // Terminal window, sidebar rows, and FindBar refreshed.
        XCTAssertTrue(win.isOpaque)
        XCTAssertFalse(controller.hasBlurViewForTesting)
        XCTAssertGreaterThan(sidebar.reloadCount, initialSidebarReloads)
        XCTAssertGreaterThan(findBar.layer?.borderWidth ?? 0, initialFindBorderWidth)
        XCTAssertEqual(findBar.layer?.backgroundColor?.alpha ?? 0, 1.0, accuracy: 0.001)

        // Open CommandPalette refreshed.
        XCTAssertGreaterThan(paletteBg.layer?.borderWidth ?? 0, initialPaletteBorderWidth)
        XCTAssertEqual(paletteBg.layer?.backgroundColor?.alpha ?? 0, 1.0, accuracy: 0.001)

        // Open SidebarHostsPopover refreshed.
        let updatedPopoverFontName = hostsController.firstRowTitleFontForTesting?.fontName
        XCTAssertNotEqual(updatedPopoverFontName, initialPopoverFontName)
    }

    // MARK: - 5. SidebarHostsPopover, CommandPalette & FindBar A11y

    func testSidebarHostsPopoverKeyboardNavigationFocusAndLongListScroll() throws {
        let rows = [
            SidebarHostsPopover.Row(title: "This Workspace", symbol: "macwindow", detail: nil,
                                    choice: .init(byHost: false, host: nil), checked: false),
            SidebarHostsPopover.Row(title: "All Hosts", symbol: "square.stack.3d.up", detail: nil,
                                    choice: .init(byHost: true, host: nil), checked: true),
            SidebarHostsPopover.Row(title: "devbox", symbol: "server.rack", detail: "connected",
                                    choice: .init(byHost: true, host: "devbox"), checked: false),
        ]
        var chosen: [SidebarHostsPopover.Choice] = []
        var cancelled = 0
        let controller = HostsListController(rows: rows, choose: { chosen.append($0) }, cancel: { cancelled += 1 })
        let scroll = try XCTUnwrap(controller.view as? NSScrollView)

        // Initial focus lands on the checked row with visible highlight and AX focused element.
        XCTAssertEqual(controller.focusedIndex, 1)
        XCTAssertTrue(controller.focusedRowIsHighlightedForTesting)
        XCTAssertTrue((scroll.accessibilityFocusedUIElement as? NSView) === controller.focusedRowViewForTesting)

        func key(_ code: UInt16, chars: String = "") throws -> NSEvent {
            try XCTUnwrap(NSEvent.keyEvent(
                with: .keyDown, location: .zero, modifierFlags: [], timestamp: 0, windowNumber: 0,
                context: nil, characters: chars, charactersIgnoringModifiers: chars, isARepeat: false, keyCode: code
            ))
        }

        XCTAssertTrue(controller.handleKeyEvent(try key(125))) // Down
        XCTAssertEqual(controller.focusedIndex, 2)
        XCTAssertTrue(controller.focusedRowIsHighlightedForTesting)
        XCTAssertTrue((scroll.accessibilityFocusedUIElement as? NSView) === controller.focusedRowViewForTesting)

        // Pointer hover over another row must remain visual-only and must not redirect Return.
        let dummyHover = try XCTUnwrap(NSEvent.enterExitEvent(
            with: .mouseEntered, location: .zero, modifierFlags: [], timestamp: 0, windowNumber: 0,
            context: nil, eventNumber: 0, trackingNumber: 0, userData: nil
        ))
        if let stack = scroll.documentView?.subviews.first as? NSStackView,
           let firstRow = stack.arrangedSubviews.first {
            firstRow.mouseEntered(with: dummyHover)
        }
        XCTAssertEqual(controller.focusedIndex, 2)

        XCTAssertTrue(controller.handleKeyEvent(try key(36, chars: "\r"))) // Return
        XCTAssertEqual(chosen, [.init(byHost: true, host: "devbox")])

        XCTAssertTrue(controller.handleKeyEvent(try key(126))) // Up
        XCTAssertTrue(controller.handleKeyEvent(try key(126))) // Up
        XCTAssertEqual(controller.focusedIndex, 0)
        XCTAssertTrue((scroll.accessibilityFocusedUIElement as? NSView) === controller.focusedRowViewForTesting)
        XCTAssertTrue(controller.handleKeyEvent(try key(49, chars: " "))) // Space
        XCTAssertEqual(chosen.last, .init(byHost: false, host: nil))

        XCTAssertTrue(controller.handleKeyEvent(try key(53, chars: "\u{1b}"))) // Escape
        XCTAssertEqual(cancelled, 1)

        // Long list with an offscreen checked host scrolls the focused row into view on appearance.
        let hosts = [localHost] + (1...40).map { "host\($0)" }
        let longRows = SidebarHostsPopover.rows(byHost: true, filter: "host35", allWorkspaces: false, hosts: hosts) { _ in nil }
        let longController = HostsListController(rows: longRows, maxHeight: 240) { _ in }
        let longScroll = try XCTUnwrap(longController.view as? NSScrollView)
        longController.focusListView()
        let focusedRow = try XCTUnwrap(longController.focusedRowViewForTesting)
        let rowFrame = focusedRow.convert(focusedRow.bounds, to: longScroll.contentView)
        XCTAssertTrue(longScroll.contentView.bounds.intersects(rowFrame))
    }

    func testCommandPaletteAnnouncementsAsyncHintsAndAccessibilityCancel() throws {
        let palette = CommandPalette()
        defer { palette.close() }
        var announcements: [String] = []
        palette.announcementHandlerForTesting = { announcements.append($0) }

        var cancelled = 0
        let previous = Set(NSApp.windows.map(ObjectIdentifier.init))
        palette.show(items: [
            CommandPalette.Item(title: "Split Right", detail: "Shell") {},
            CommandPalette.Item(title: "Split Down", detail: "Shell") {},
        ], over: nil, onCancel: { cancelled += 1 })

        let panel = try XCTUnwrap(NSApp.windows.first {
            $0 is NSPanel && !previous.contains(ObjectIdentifier($0))
        } as? NSPanel)
        let content = try XCTUnwrap(panel.contentView)
        func findField(in view: NSView) -> NSTextField? {
            if let f = view as? NSTextField, f.isEditable { return f }
            return view.subviews.lazy.compactMap { findField(in: $0) }.first
        }
        let field = try XCTUnwrap(findField(in: content))
        let editor = try XCTUnwrap(panel.firstResponder as? NSTextView)

        XCTAssertTrue(palette.control(field, textView: editor, doCommandBy: #selector(NSResponder.moveDown(_:))))
        XCTAssertTrue(announcements.last?.contains("Split Down") == true)

        field.stringValue = "zzzz-no-such-command"
        palette.controlTextDidChange(Notification(name: NSControl.textDidChangeNotification, object: field))
        XCTAssertEqual(announcements.last, "No matching commands")

        field.stringValue = "Split Right"
        palette.controlTextDidChange(Notification(name: NSControl.textDidChangeNotification, object: field))
        XCTAssertTrue(announcements.last?.contains("1 match") == true)
        XCTAssertTrue(announcements.last?.contains("Split Right") == true)

        XCTAssertTrue(panel.accessibilityPerformCancel())
        XCTAssertFalse(palette.isVisible)
        XCTAssertEqual(cancelled, 1)

        // Asynchronous query mode distinguishes explicit empty-result statuses from instructional footers.
        announcements.removeAll()
        palette.show(items: [], over: nil, placeholder: "Insert path…", footer: "Type to search", onQuery: { _ in })
        palette.updateSearch(items: [], hint: "Searching…", emptyStatus: "Searching…")
        XCTAssertEqual(announcements.last, "Searching…")
        palette.updateSearch(items: [CommandPalette.Item(title: "README.md", detail: "docs") {}], hint: "1 file")
        XCTAssertEqual(announcements.last, "1 match, README.md")

        // Unmatched forward-port query with instructional footer announces "No matches", not the footer.
        announcements.removeAll()
        palette.updateSearch(items: [], hint: "↩ forward and open")
        XCTAssertEqual(announcements.last, "No matches")
        let activeEditor = try XCTUnwrap(panel.firstResponder as? NSTextView)
        XCTAssertTrue(palette.control(field, textView: activeEditor, doCommandBy: #selector(NSResponder.moveDown(_:))))
        XCTAssertEqual(announcements.last, "No matches")
    }

    func testFindBarAccessibilityLabelsOutcomeAnnouncementsAndDismissal() throws {
        let key = PaneKey.local(9009)
        let content = TabContentView(root: .leaf(key), focused: key, zoomed: nil)
        content.frame = NSRect(x: 0, y: 0, width: 520, height: 320)
        defer { content.detachAll() }

        content.showFindBar()
        let bar = try XCTUnwrap(content.findBar)
        XCTAssertFalse(bar.isHidden)
        XCTAssertNotNil(bar.superview)

        XCTAssertEqual(bar.searchFieldForTesting.accessibilityLabel(), "Find in terminal")
        XCTAssertEqual(bar.previousButtonForTesting.accessibilityLabel(), "Find Previous")
        XCTAssertEqual(bar.nextButtonForTesting.accessibilityLabel(), "Find Next")
        XCTAssertEqual(bar.closeButtonForTesting.accessibilityLabel(), "Close Find Bar")

        var announcements: [String] = []
        bar.announcementHandlerForTesting = { announcements.append($0) }
        bar.handleSearchOutcome(found: false)
        bar.handleSearchOutcome(found: true)
        XCTAssertEqual(announcements, ["No matches", "Match found"])

        XCTAssertTrue(bar.accessibilityPerformCancel())
        XCTAssertTrue(bar.isHidden || bar.superview == nil)
    }

    // MARK: - 6. P2 Validation, Sheet Close, KVO Cleanup, AppKitSPI, TerminalWindow & ProcessPanel

    func testSplitFloatingAndTabMenuValidationInTerminalAndQuickWindows() throws {
        SessionManager.shared.config.sidebarTabs = true
        let p1 = PaneKey.local(9010)
        let p2 = PaneKey.local(9011)
        let p3 = PaneKey.local(9012)

        // Single-pane, single-tab regular window
        let single = TerminalWindowController(root: .leaf(p1), focused: p1, zoomed: nil,
                                              title: "One", contentSize: NSSize(width: 480, height: 320))
        defer { single.window?.close() }

        let zoomItem = NSMenuItem(title: "Zoom Split", action: #selector(TerminalWindowController.toggleZoom(_:)), keyEquivalent: "")
        let eqItem = NSMenuItem(title: "Equalize Splits", action: #selector(TerminalWindowController.equalizeSplits(_:)), keyEquivalent: "")
        let focusLeft = NSMenuItem(title: "Select Split Left", action: #selector(TerminalWindowController.focusLeft(_:)), keyEquivalent: "")
        let focusRight = NSMenuItem(title: "Select Split Right", action: #selector(TerminalWindowController.focusRight(_:)), keyEquivalent: "")
        let resizeLeft = NSMenuItem(title: "Move Divider Left", action: #selector(TerminalWindowController.resizeLeft(_:)), keyEquivalent: "")
        let resizeRight = NSMenuItem(title: "Move Divider Right", action: #selector(TerminalWindowController.resizeRight(_:)), keyEquivalent: "")
        let resizeUp = NSMenuItem(title: "Move Divider Up", action: #selector(TerminalWindowController.resizeUp(_:)), keyEquivalent: "")
        let resizeDown = NSMenuItem(title: "Move Divider Down", action: #selector(TerminalWindowController.resizeDown(_:)), keyEquivalent: "")
        let moveLeft = NSMenuItem(title: "Move Pane Left", action: #selector(TerminalWindowController.movePaneLeft(_:)), keyEquivalent: "")
        let moveRight = NSMenuItem(title: "Move Pane Right", action: #selector(TerminalWindowController.movePaneRight(_:)), keyEquivalent: "")
        let moveUp = NSMenuItem(title: "Move Pane Up", action: #selector(TerminalWindowController.movePaneUp(_:)), keyEquivalent: "")

        XCTAssertFalse(single.validateMenuItem(zoomItem))
        XCTAssertEqual(zoomItem.title, "Zoom Split")
        XCTAssertFalse(single.validateMenuItem(eqItem))
        XCTAssertFalse(single.validateMenuItem(focusLeft))
        XCTAssertFalse(single.validateMenuItem(focusRight))
        XCTAssertFalse(single.validateMenuItem(resizeLeft))
        XCTAssertFalse(single.validateMenuItem(resizeRight))
        XCTAssertFalse(single.validateMenuItem(resizeUp))
        XCTAssertFalse(single.validateMenuItem(resizeDown))
        XCTAssertFalse(single.validateMenuItem(moveLeft))
        XCTAssertFalse(single.validateMenuItem(moveRight))
        XCTAssertFalse(single.validateMenuItem(moveUp))

        let tab1 = NSMenuItem(title: "Select Tab 1", action: #selector(TerminalWindowController.selectTabByNumber(_:)), keyEquivalent: "1")
        tab1.tag = 1
        let tab2 = NSMenuItem(title: "Select Tab 2", action: #selector(TerminalWindowController.selectTabByNumber(_:)), keyEquivalent: "2")
        tab2.tag = 2
        let tab3 = NSMenuItem(title: "Select Tab 3", action: #selector(TerminalWindowController.selectTabByNumber(_:)), keyEquivalent: "3")
        tab3.tag = 3
        let tab9 = NSMenuItem(title: "Select Last Tab", action: #selector(TerminalWindowController.selectTabByNumber(_:)), keyEquivalent: "9")
        tab9.tag = 9
        // A single selectable target still enables ⌘1 and ⌘9 (e.g. restoring focus or switching to a filtered host tab).
        XCTAssertTrue(single.validateMenuItem(tab1))
        XCTAssertFalse(single.validateMenuItem(tab2))
        XCTAssertTrue(single.validateMenuItem(tab9))

        // Add a second tab with a horizontal split (p1 left, p2 right)
        let secondTab = TabItem(root: .split(axis: .horizontal, ratio: 0.5, first: .leaf(p1), second: .leaf(p2)),
                                focused: p1, zoomed: nil, title: "Split")
        single.insertTab(secondTab, select: true)
        single.content.layoutPanes()
        XCTAssertTrue(single.validateMenuItem(zoomItem))
        XCTAssertTrue(single.validateMenuItem(eqItem))
        XCTAssertFalse(single.validateMenuItem(focusLeft))
        XCTAssertTrue(single.validateMenuItem(focusRight))
        // Horizontal-only split enables horizontal resize and disables vertical resize.
        XCTAssertTrue(single.validateMenuItem(resizeLeft))
        XCTAssertTrue(single.validateMenuItem(resizeRight))
        XCTAssertFalse(single.validateMenuItem(resizeUp))
        XCTAssertFalse(single.validateMenuItem(resizeDown))
        // Left pane focused: Move Right is valid, Move Left/Up are disabled.
        XCTAssertFalse(single.validateMenuItem(moveLeft))
        XCTAssertTrue(single.validateMenuItem(moveRight))
        XCTAssertFalse(single.validateMenuItem(moveUp))
        XCTAssertTrue(single.validateMenuItem(tab1))
        XCTAssertTrue(single.validateMenuItem(tab2))
        XCTAssertFalse(single.validateMenuItem(tab3))
        XCTAssertTrue(single.validateMenuItem(tab9))

        // Zoomed split updates title to "Unzoom Split" and disables directional focus and pane movement.
        single.content.toggleZoom()
        XCTAssertTrue(single.validateMenuItem(zoomItem))
        XCTAssertEqual(zoomItem.title, "Unzoom Split")
        XCTAssertFalse(single.validateMenuItem(focusRight))
        XCTAssertFalse(single.validateMenuItem(moveRight))

        // Single tiled pane + visible floating card: Zoom works on focused floating card,
        // directional focus finds the floating neighbor, and resize/move stay disabled on floating focus.
        let floatCard = FloatingPane(pane: p3, frame: [0.55, 0.1, 0.4, 0.8], zoomed: false)
        let floatTab = TabItem(root: .leaf(p1), focused: p1, zoomed: nil, floating: [floatCard], title: "Float")
        single.insertTab(floatTab, select: true)
        single.content.layoutPanes()
        XCTAssertTrue(single.validateMenuItem(focusRight))
        XCTAssertFalse(single.validateMenuItem(focusLeft))

        single.content.focusSurface(.pane(p3))
        XCTAssertFalse(single.validateMenuItem(resizeLeft))
        XCTAssertFalse(single.validateMenuItem(resizeRight))
        XCTAssertFalse(single.validateMenuItem(moveLeft))
        XCTAssertFalse(single.validateMenuItem(moveRight))
        XCTAssertTrue(single.validateMenuItem(zoomItem))
        XCTAssertEqual(zoomItem.title, "Zoom Split")
        single.content.toggleZoom()
        XCTAssertTrue(single.validateMenuItem(zoomItem))
        XCTAssertEqual(zoomItem.title, "Unzoom Split")
        single.content.toggleZoom()
        XCTAssertTrue(single.validateMenuItem(zoomItem))
        XCTAssertEqual(zoomItem.title, "Zoom Split")

        // QuickTerminalWindow disables fullscreen, merge, tear-off, miniaturize, and selectTabByNumber.
        let quick = TerminalWindowController(root: .leaf(p2), focused: p2, zoomed: nil,
                                             title: "Quick", contentSize: NSSize(width: 480, height: 280), quick: true)
        defer { quick.window?.close() }
        let quickWindow = try XCTUnwrap(quick.window as? QuickTerminalWindow)
        XCTAssertFalse(quick.validateMenuItem(tab1))
        for action in [
            #selector(NSWindow.toggleFullScreen(_:)),
            #selector(NSWindow.mergeAllWindows(_:)),
            #selector(NSWindow.moveTabToNewWindow(_:)),
            #selector(NSWindow.performMiniaturize(_:)),
        ] {
            let item = NSMenuItem(title: "", action: action, keyEquivalent: "")
            XCTAssertFalse(quickWindow.validateUserInterfaceItem(item), "Expected \(action) disabled on QuickTerminalWindow")
        }
    }

    func testBusyCloseUsesSheetModalForSelectedAndBackgroundTabsAndHandlesPersistFailure() throws {
        let manager = SessionManager.shared
        let savedTransport = manager.undoCloseTransport
        var closedPanes: [PaneKey] = []
        manager.undoCloseTransport = UndoCloseTransport(
            isConnected: { _ in true },
            supportsUndoClose: { _ in false },
            closePaneUndoableAsync: { _, _, completion in completion(false) },
            closePanesUndoableAsync: { _, _, _, completion in completion(false) },
            undoCloseAsync: { _, completion in completion(nil) },
            sendClosePane: { closedPanes.append($0) },
            currentEventSeq: { _ in 0 }
        )
        defer { manager.undoCloseTransport = savedTransport }

        let pSelected = PaneKey.local(9020)
        let pBackground = PaneKey.local(9021)
        manager.panes[pSelected] = PaneInfo(json: [
            "id": 9020, "title": "vim", "alive": true, "foreground": ["name": "vim"],
        ], host: localHost)
        manager.panes[pBackground] = PaneInfo(json: [
            "id": 9021, "title": "cargo", "alive": true, "foreground": ["name": "cargo"],
        ], host: localHost)
        defer {
            manager.panes.removeValue(forKey: pSelected)
            manager.panes.removeValue(forKey: pBackground)
        }
        manager.config.sidebarTabs = true
        manager.config.confirmClose = true
        manager.askBusyCloseHandlerForTesting = nil

        let selectedTab = TabItem(root: .leaf(pSelected), focused: pSelected, zoomed: nil, title: "Selected")
        let backgroundTab = TabItem(root: .leaf(pBackground), focused: pBackground, zoomed: nil, title: "Background")
        let controller = TerminalWindowController(tabs: [selectedTab, backgroundTab], selectedIndex: 0,
                                                  contentSize: NSSize(width: 400, height: 300))
        defer { controller.window?.close() }
        let win = try XCTUnwrap(controller.window)

        var presentedAlert: NSAlert?
        var presentedWindow: NSWindow?
        var persistedValues: [Bool] = []
        var failureHosts: [TerminalView?] = []
        TerminalWindowController.onConfirmClosePersistFailureForTesting = { failureHosts.append($0) }

        // 1. Cancel on selected tab keeps confirmClose enabled and sends no ClosePane.
        controller.presentBusyCloseSheetForTesting = { alert, sheetWindow, completion in
            presentedAlert = alert
            presentedWindow = sheetWindow
            alert.suppressionButton?.state = .on
            completion(.alertSecondButtonReturn)
        }
        XCTAssertFalse(controller.windowShouldClose(win))
        XCTAssertTrue(presentedWindow === win)
        XCTAssertEqual(presentedAlert?.showsSuppressionButton, true)
        XCTAssertEqual(presentedAlert?.suppressionButton?.title, "Do not ask again")
        XCTAssertTrue(manager.config.confirmClose)
        XCTAssertEqual(closedPanes, [])

        // 2. Background hosted tab close also uses the window sheet (no runModal) and handles failed persist cleanly.
        TerminalWindowController.persistConfirmCloseForTesting = { value, finish in
            persistedValues.append(value)
            finish(false)
        }
        controller.presentBusyCloseSheetForTesting = { alert, sheetWindow, completion in
            presentedWindow = sheetWindow
            alert.suppressionButton?.state = .on
            completion(.alertFirstButtonReturn)
        }
        manager.closeTab(backgroundTab)
        XCTAssertTrue(presentedWindow === win)
        XCTAssertEqual(closedPanes, [pBackground])
        XCTAssertEqual(controller.tabs.count, 1)
        XCTAssertTrue(controller.selectedTab === selectedTab)
        // Failed persistence leaves confirmClose enabled, skips hidden/ordered-out windows, and uses a cause-neutral fallback alert.
        XCTAssertTrue(manager.config.confirmClose)
        XCTAssertEqual(failureHosts.count, 1)
        XCTAssertFalse(failureHosts[0] === backgroundTab.content.focusedView)
        XCTAssertNil(TerminalWindowController.visibleToastHost(current: controller, live: [controller]))
        let fallbackAlert = TerminalWindowController.makePersistFailureAlert()
        XCTAssertEqual(fallbackAlert.informativeText,
                       "Close confirmation remains enabled because the preference could not be saved.")

        // 3. Successful persistence updates confirmClose = false and closes selected tab.
        XCTAssertTrue(TerminalWindowController.didConfirmClosePersist(response: ["Text": "ok"]))
        XCTAssertFalse(TerminalWindowController.didConfirmClosePersist(response: nil))
        XCTAssertFalse(TerminalWindowController.didConfirmClosePersist(response: ["Error": "disconnected"]))

        TerminalWindowController.persistConfirmCloseForTesting = { value, finish in
            persistedValues.append(value)
            finish(true)
        }
        XCTAssertFalse(controller.windowShouldClose(win))
        XCTAssertFalse(manager.config.confirmClose)
        XCTAssertEqual(persistedValues, [false, false])
        XCTAssertEqual(closedPanes, [pBackground, pSelected])
        XCTAssertTrue(controller.isClosed)
        XCTAssertFalse(controller.hasActiveWindowObservationsForTesting)

        // 4. Re-entrancy guard prevents stacking sheets, and removing a tab before sheet completion is a safe no-op.
        manager.config.confirmClose = true
        let pStay = PaneKey.local(9022)
        let pRace = PaneKey.local(9023)
        manager.panes[pStay] = PaneInfo(json: ["id": 9022, "title": "zsh", "alive": true, "foreground": ["name": "vim"]], host: localHost)
        manager.panes[pRace] = PaneInfo(json: ["id": 9023, "title": "make", "alive": true, "foreground": ["name": "make"]], host: localHost)
        defer {
            manager.panes.removeValue(forKey: pStay)
            manager.panes.removeValue(forKey: pRace)
        }
        let stayTab = TabItem(root: .leaf(pStay), focused: pStay, zoomed: nil, title: "Stay")
        let raceTab = TabItem(root: .leaf(pRace), focused: pRace, zoomed: nil, title: "Race")
        let raceController = TerminalWindowController(tabs: [stayTab, raceTab], selectedIndex: 0,
                                                      contentSize: NSSize(width: 400, height: 300))
        defer { raceController.window?.close() }
        var sheetPresentCount = 0
        var deferredCompletion: (@MainActor (NSApplication.ModalResponse) -> Void)?
        raceController.presentBusyCloseSheetForTesting = { _, _, completion in
            sheetPresentCount += 1
            deferredCompletion = completion
        }
        manager.closeTab(raceTab)
        XCTAssertEqual(sheetPresentCount, 1)
        // A second close request while the sheet is already open must not stack another sheet.
        XCTAssertFalse(raceController.windowShouldClose(try XCTUnwrap(raceController.window)))
        XCTAssertEqual(sheetPresentCount, 1)

        // Remove raceTab before the sheet completes; confirming afterwards must not double-close or close stayTab.
        let countBeforeConfirm = closedPanes.count
        _ = raceController.removeTab(raceTab, detach: true)
        deferredCompletion?(.alertFirstButtonReturn)
        XCTAssertEqual(closedPanes.count, countBeforeConfirm)
        XCTAssertFalse(raceController.isClosed)
        XCTAssertEqual(raceController.tabs.count, 1)
        XCTAssertTrue(raceController.selectedTab === stayTab)

        // 5. Adding a new pane while the busy-close sheet is open restarts confirmation instead of closing on the stale response.
        let pAdded = PaneKey.local(9024)
        manager.panes[pAdded] = PaneInfo(json: ["id": 9024, "title": "python", "alive": true, "foreground": ["name": "python"]], host: localHost)
        defer { manager.panes.removeValue(forKey: pAdded) }
        var staleSheetAlerts: [NSAlert] = []
        var staleCompletion: (@MainActor (NSApplication.ModalResponse) -> Void)?
        raceController.presentBusyCloseSheetForTesting = { alert, _, completion in
            staleSheetAlerts.append(alert)
            staleCompletion = completion
        }
        let raceWin = try XCTUnwrap(raceController.window)
        XCTAssertFalse(raceController.windowShouldClose(raceWin))
        XCTAssertEqual(staleSheetAlerts.count, 1)
        // Simulate a daemon Split event adding a busy pane while the first sheet is open.
        stayTab.content.split(target: pStay, newPane: pAdded, direction: .right)
        let countBeforeStaleConfirm = closedPanes.count
        let firstCompletion = staleCompletion
        staleCompletion = nil
        firstCompletion?(.alertFirstButtonReturn)
        // Must NOT close either pane on the stale sheet; must present a fresh confirmation covering the new pane.
        XCTAssertEqual(closedPanes.count, countBeforeStaleConfirm)
        XCTAssertFalse(raceController.isClosed)
        XCTAssertEqual(staleSheetAlerts.count, 2)
        XCTAssertTrue(staleSheetAlerts[1].informativeText.contains("python"))
        // Confirming the updated sheet closes both panes cleanly.
        staleCompletion?(.alertFirstButtonReturn)
        XCTAssertTrue(closedPanes.contains(pStay))
        XCTAssertTrue(closedPanes.contains(pAdded))
        XCTAssertTrue(raceController.isClosed)
    }

    func testWindowWillCloseInvalidatesKVOObservations() throws {
        let p = PaneKey.local(9030)
        let controller = TerminalWindowController(root: .leaf(p), focused: p, zoomed: nil,
                                                  title: "KVO", contentSize: NSSize(width: 400, height: 300))
        let win = try XCTUnwrap(controller.window)
        XCTAssertTrue(controller.hasActiveWindowObservationsForTesting)
        controller.closingWithoutConfirmation = true
        win.close()
        XCTAssertFalse(controller.hasActiveWindowObservationsForTesting)
    }

    private final class NSToolbarItemViewer: NSView {}

    func testAppKitSPIToolbarItemViewerLookupAndEventDrivenTerminalWindowUpdate() async throws {
        let viewer = NSToolbarItemViewer(frame: NSRect(x: 0, y: 0, width: 44, height: 28))
        let button = NSButton(frame: NSRect(x: 4, y: 2, width: 32, height: 24))
        viewer.addSubview(button)
        XCTAssertTrue(AppKitSPI.toolbarItemViewer(for: button) === viewer)

        let plainParent = NSView(frame: NSRect(x: 0, y: 0, width: 44, height: 28))
        let plainButton = NSButton(frame: NSRect(x: 4, y: 2, width: 32, height: 24))
        plainParent.addSubview(plainButton)
        XCTAssertNil(AppKitSPI.toolbarItemViewer(for: plainButton))

        // TerminalWindow.update() settles after 3 passes and does not poll even after >0.5s idle.
        let win = TerminalWindow(contentRect: NSRect(x: 0, y: 0, width: 480, height: 320),
                                 styleMask: [.titled, .closable, .resizable],
                                 backing: .buffered, defer: false)
        win.isReleasedWhenClosed = false
        defer { win.close() }
        win.titlebarColor = .black
        for _ in 0..<10 {
            win.update()
        }
        let settledCount = win.tabBarSyncUpdatePassCountForTesting
        XCTAssertEqual(settledCount, 3)

        // Wait longer than the removed 0.5-second poll interval before invoking unchanged updates.
        try await Task.sleep(for: .milliseconds(600))
        for _ in 0..<5 {
            win.update()
        }
        XCTAssertEqual(win.tabBarSyncUpdatePassCountForTesting, settledCount)

        // Changing titlebarColor triggers new event-driven sync passes.
        win.titlebarColor = .darkGray
        win.update()
        XCTAssertEqual(win.tabBarSyncUpdatePassCountForTesting, settledCount + 1)
    }

    func testProcessPanelSetsContentMinSizeAndFrameAutosaveName() {
        let panel = ProcessPanel.shared.ensurePanelForTesting()
        XCTAssertGreaterThanOrEqual(panel.contentMinSize.width, 400)
        XCTAssertGreaterThanOrEqual(panel.contentMinSize.height, 200)
        XCTAssertEqual(panel.frameAutosaveName, "ProcessPanel")
    }
}
