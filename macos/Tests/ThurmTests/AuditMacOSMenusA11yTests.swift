import AppKit
import SwiftUI
import XCTest
@testable import Thurm

@MainActor
final class AuditMacOSMenusA11yTests: XCTestCase {
    private var savedConfig: AppConfig?
    private var savedConfirmClose: Bool?

    override func setUp() async throws {
        try await super.setUp()
        _ = NSApplication.shared
        savedConfig = SessionManager.shared.config
        savedConfirmClose = SessionManager.shared.config.confirmClose
        DisplayAccessibilityPreferences.overrideForTesting = nil
        TerminalWindowController.persistConfirmCloseForTesting = nil
    }

    override func tearDown() async throws {
        DisplayAccessibilityPreferences.overrideForTesting = nil
        TerminalWindowController.persistConfirmCloseForTesting = nil
        if let savedConfig {
            SessionManager.shared.config = savedConfig
            self.savedConfig = nil
        }
        if let savedConfirmClose {
            SessionManager.shared.config.confirmClose = savedConfirmClose
            self.savedConfirmClose = nil
        }
        try await super.tearDown()
    }

    // MARK: - 1. Edit Menu (Undo, Redo, Cut)

    func testEditMenuIncludesUndoRedoAndCutWithNilTargetAndResponderChainSupport() throws {
        let main = MainMenu.build()
        let editMenu = try XCTUnwrap(main.items.first(where: { $0.submenu?.title == "Edit" })?.submenu)

        let undoItem = try XCTUnwrap(editMenu.items.first(where: { $0.title == "Undo" }))
        XCTAssertEqual(undoItem.action, NSSelectorFromString("undo:"))
        XCTAssertEqual(undoItem.keyEquivalent, "z")
        XCTAssertEqual(undoItem.keyEquivalentModifierMask, [.command])
        XCTAssertNil(undoItem.target)

        let redoItem = try XCTUnwrap(editMenu.items.first(where: { $0.title == "Redo" }))
        XCTAssertEqual(redoItem.action, NSSelectorFromString("redo:"))
        XCTAssertEqual(redoItem.keyEquivalent, "z")
        XCTAssertEqual(redoItem.keyEquivalentModifierMask, [.command, .shift])
        XCTAssertNil(redoItem.target)

        let cutItem = try XCTUnwrap(editMenu.items.first(where: { $0.title == "Cut" }))
        XCTAssertEqual(cutItem.action, #selector(NSText.cut(_:)))
        XCTAssertEqual(cutItem.keyEquivalent, "x")
        XCTAssertEqual(cutItem.keyEquivalentModifierMask, [.command])
        XCTAssertNil(cutItem.target)

        // Verify AppKit text views handle Undo / Redo / Cut through the responder chain.
        let win = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 320, height: 180),
                           styleMask: [.titled, .closable], backing: .buffered, defer: false)
        let tv = NSTextView(frame: NSRect(x: 0, y: 0, width: 300, height: 140))
        tv.allowsUndo = true
        win.contentView = tv
        win.makeFirstResponder(tv)
        tv.insertText("hello", replacementRange: NSRange(location: 0, length: 0))

        XCTAssertTrue(win.validateMenuItem(undoItem))
        _ = win.perform(undoItem.action, with: undoItem)
        XCTAssertEqual(tv.string, "")
        XCTAssertTrue(win.validateMenuItem(redoItem))
        _ = win.perform(redoItem.action, with: redoItem)
        XCTAssertEqual(tv.string, "hello")
        XCTAssertTrue(tv.responds(to: cutItem.action))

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

        // TabTrack exposes .tabGroup and TabPills expose .radioButton, selected state, descriptive label,
        // press action, and "Close Tab" custom action without requiring hover.
        let track = strip.tabTrackForTesting
        XCTAssertEqual(track.accessibilityRole(), .tabGroup)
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
        XCTAssertFalse(delegate.validateCloseCurrent(closeItem, for: nonClosable))
        XCTAssertEqual(closeItem.title, "Close Window")
        delegate.closeWindowOrPane(nonClosable)
        XCTAssertEqual(nonClosable.performCloseCalls, 0)

        // Terminal window
        let key = PaneKey.local(9002)
        let controller = TerminalWindowController(root: .leaf(key), focused: key, zoomed: nil,
                                                  title: "Main", contentSize: NSSize(width: 400, height: 300))
        defer { controller.window?.close() }
        XCTAssertTrue(delegate.validateCloseCurrent(closeItem, for: controller.window))
        XCTAssertEqual(closeItem.title, "Close Pane")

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

        // Shared SwiftUI helpers adapt opacity, stroke width, and legibility weight cleanly.
        let colors = ChromeColors(background: cfg.theme.background, foreground: cfg.theme.foreground,
                                  cursor: cfg.theme.cursor, palette: cfg.theme.palette, isDark: cfg.theme.isDark)
        XCTAssertEqual(ChromeColors.strokeWidth(increasedContrast: false), 0.75)
        XCTAssertEqual(ChromeColors.strokeWidth(increasedContrast: true), 1.25)
        XCTAssertNotEqual(colors.strokeColor(increasedContrast: false), colors.strokeColor(increasedContrast: true))
        XCTAssertNotEqual(colors.dividerColor(increasedContrast: false), colors.dividerColor(increasedContrast: true))
        XCTAssertNotEqual(colors.surfaceColor(reduceTransparency: false), colors.surfaceColor(reduceTransparency: true))
        XCTAssertEqual(Font.Weight.regular.adapted(for: .regular), .regular)
        XCTAssertEqual(Font.Weight.regular.adapted(for: .bold), .semibold)
        XCTAssertEqual(Font.Weight.semibold.adapted(for: .bold), .bold)
    }

    // MARK: - 5. SidebarHostsPopover, CommandPalette & FindBar A11y

    func testSidebarHostsPopoverKeyboardNavigation() throws {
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
        _ = controller.view

        // Initial focus lands on the checked row with visible highlight.
        XCTAssertEqual(controller.focusedIndex, 1)
        XCTAssertTrue(controller.focusedRowIsHighlightedForTesting)

        func key(_ code: UInt16, chars: String = "") throws -> NSEvent {
            try XCTUnwrap(NSEvent.keyEvent(
                with: .keyDown, location: .zero, modifierFlags: [], timestamp: 0, windowNumber: 0,
                context: nil, characters: chars, charactersIgnoringModifiers: chars, isARepeat: false, keyCode: code
            ))
        }

        XCTAssertTrue(controller.handleKeyEvent(try key(125))) // Down
        XCTAssertEqual(controller.focusedIndex, 2)
        XCTAssertTrue(controller.focusedRowIsHighlightedForTesting)

        XCTAssertTrue(controller.handleKeyEvent(try key(36, chars: "\r"))) // Return
        XCTAssertEqual(chosen, [.init(byHost: true, host: "devbox")])

        XCTAssertTrue(controller.handleKeyEvent(try key(126))) // Up
        XCTAssertTrue(controller.handleKeyEvent(try key(126))) // Up
        XCTAssertEqual(controller.focusedIndex, 0)
        XCTAssertTrue(controller.handleKeyEvent(try key(49, chars: " "))) // Space
        XCTAssertEqual(chosen.last, .init(byHost: false, host: nil))

        XCTAssertTrue(controller.handleKeyEvent(try key(53, chars: "\u{1b}"))) // Escape
        XCTAssertEqual(cancelled, 1)
    }

    func testCommandPaletteAnnouncementsAndAccessibilityCancel() throws {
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
    }

    func testFindBarAccessibilityLabelsAndOutcomeAnnouncements() {
        let bar = FindBar()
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
    }

    // MARK: - 6. P2 Validation, Sheet Close, KVO Cleanup, AppKitSPI, TerminalWindow & ProcessPanel

    func testSplitAndTabMenuValidationInTerminalAndQuickWindows() throws {
        SessionManager.shared.config.sidebarTabs = true
        let p1 = PaneKey.local(9010)
        let p2 = PaneKey.local(9011)

        // Single-pane, single-tab regular window
        let single = TerminalWindowController(root: .leaf(p1), focused: p1, zoomed: nil,
                                              title: "One", contentSize: NSSize(width: 480, height: 320))
        defer { single.window?.close() }

        let zoomItem = NSMenuItem(title: "Zoom Split", action: #selector(TerminalWindowController.toggleZoom(_:)), keyEquivalent: "")
        let eqItem = NSMenuItem(title: "Equalize Splits", action: #selector(TerminalWindowController.equalizeSplits(_:)), keyEquivalent: "")
        let focusLeft = NSMenuItem(title: "Select Split Left", action: #selector(TerminalWindowController.focusLeft(_:)), keyEquivalent: "")
        let resizeRight = NSMenuItem(title: "Move Divider Right", action: #selector(TerminalWindowController.resizeRight(_:)), keyEquivalent: "")
        let moveUp = NSMenuItem(title: "Move Pane Up", action: #selector(TerminalWindowController.movePaneUp(_:)), keyEquivalent: "")

        XCTAssertFalse(single.validateMenuItem(zoomItem))
        XCTAssertEqual(zoomItem.title, "Zoom Split")
        XCTAssertFalse(single.validateMenuItem(eqItem))
        XCTAssertFalse(single.validateMenuItem(focusLeft))
        XCTAssertFalse(single.validateMenuItem(resizeRight))
        XCTAssertFalse(single.validateMenuItem(moveUp))

        let tab1 = NSMenuItem(title: "Select Tab 1", action: #selector(TerminalWindowController.selectTabByNumber(_:)), keyEquivalent: "1")
        tab1.tag = 1
        let tab2 = NSMenuItem(title: "Select Tab 2", action: #selector(TerminalWindowController.selectTabByNumber(_:)), keyEquivalent: "2")
        tab2.tag = 2
        let tab3 = NSMenuItem(title: "Select Tab 3", action: #selector(TerminalWindowController.selectTabByNumber(_:)), keyEquivalent: "3")
        tab3.tag = 3
        let tab9 = NSMenuItem(title: "Select Last Tab", action: #selector(TerminalWindowController.selectTabByNumber(_:)), keyEquivalent: "9")
        tab9.tag = 9
        XCTAssertFalse(single.validateMenuItem(tab1))
        XCTAssertFalse(single.validateMenuItem(tab9))

        // Add a second tab to single-window controller
        let secondTab = TabItem(root: .split(axis: .horizontal, ratio: 0.5, first: .leaf(p1), second: .leaf(p2)),
                                focused: p1, zoomed: nil, title: "Split")
        single.insertTab(secondTab, select: true)
        XCTAssertTrue(single.validateMenuItem(zoomItem))
        XCTAssertTrue(single.validateMenuItem(eqItem))
        XCTAssertTrue(single.validateMenuItem(focusLeft))
        XCTAssertTrue(single.validateMenuItem(resizeRight))
        XCTAssertTrue(single.validateMenuItem(moveUp))
        XCTAssertTrue(single.validateMenuItem(tab1))
        XCTAssertTrue(single.validateMenuItem(tab2))
        XCTAssertFalse(single.validateMenuItem(tab3))
        XCTAssertTrue(single.validateMenuItem(tab9))

        // Zoomed split updates title to "Unzoom Split" and remains enabled.
        single.content.toggleZoom()
        XCTAssertTrue(single.validateMenuItem(zoomItem))
        XCTAssertEqual(zoomItem.title, "Unzoom Split")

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

    func testBusyCloseUsesSheetModalWithSuppressionButtonAndPersistsConfirmClose() throws {
        let manager = SessionManager.shared
        let p = PaneKey.local(9020)
        manager.panes[p] = PaneInfo(json: [
            "id": 9020,
            "title": "vim",
            "alive": true,
            "foreground": ["name": "vim"],
        ], host: localHost)
        defer { manager.panes.removeValue(forKey: p) }
        manager.config.confirmClose = true
        manager.askBusyCloseHandlerForTesting = nil

        let controller = TerminalWindowController(root: .leaf(p), focused: p, zoomed: nil,
                                                  title: "Busy", contentSize: NSSize(width: 400, height: 300))
        defer { controller.window?.close() }
        let win = try XCTUnwrap(controller.window)

        var presentedAlert: NSAlert?
        var presentedWindow: NSWindow?
        var persistedValues: [Bool] = []
        TerminalWindowController.persistConfirmCloseForTesting = { persistedValues.append($0) }

        // First: cancel keeps confirmClose enabled and window open.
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
        XCTAssertEqual(persistedValues, [])

        // Second: confirm with suppression checked persists confirm_close = false.
        controller.presentBusyCloseSheetForTesting = { alert, _, completion in
            alert.suppressionButton?.state = .on
            completion(.alertFirstButtonReturn)
        }
        XCTAssertFalse(controller.windowShouldClose(win))
        XCTAssertFalse(manager.config.confirmClose)
        XCTAssertEqual(persistedValues, [false])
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

    func testAppKitSPIToolbarItemViewerLookupAndEventDrivenTerminalWindowUpdate() {
        let viewer = NSToolbarItemViewer(frame: NSRect(x: 0, y: 0, width: 44, height: 28))
        let button = NSButton(frame: NSRect(x: 4, y: 2, width: 32, height: 24))
        viewer.addSubview(button)
        XCTAssertTrue(AppKitSPI.toolbarItemViewer(for: button) === viewer)

        let plainParent = NSView(frame: NSRect(x: 0, y: 0, width: 44, height: 28))
        let plainButton = NSButton(frame: NSRect(x: 4, y: 2, width: 32, height: 24))
        plainParent.addSubview(plainButton)
        XCTAssertNil(AppKitSPI.toolbarItemViewer(for: plainButton))

        // TerminalWindow.update() settles after 3 passes and does not poll unconditionally.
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

        // Calling update() again without state changes runs zero extra passes.
        for _ in 0..<20 {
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
