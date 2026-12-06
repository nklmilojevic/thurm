import AppKit
import XCTest
@testable import Thurm

@MainActor
final class SidebarToolbarTests: XCTestCase {
    private var manager: SessionManager { SessionManager.shared }
    private var savedConfig: AppConfig?
    private var controllers: [TerminalWindowController] = []

    override func setUp() async throws {
        try await super.setUp()
        _ = NSApplication.shared
        savedConfig = manager.config
        manager.config = AppConfig()
    }

    override func tearDown() async throws {
        for c in controllers {
            c.closingWithoutConfirmation = true
            c.window?.close()
        }
        controllers = []
        if let savedConfig {
            manager.config = savedConfig
            self.savedConfig = nil
        }
        try await super.tearDown()
    }

    private func controller() throws -> (TerminalWindowController, TerminalWindow, TabSplitViewController) {
        let pane = PaneKey(localHost, UInt64(controllers.count + 1))
        let c = manager.makeController(root: .leaf(pane), focused: pane, zoomed: nil, title: nil, frame: nil)
        controllers.append(c)
        return (c, try XCTUnwrap(c.window as? TerminalWindow), try XCTUnwrap(c.tabSplit))
    }

    private func filter(_ window: TerminalWindow) -> NSToolbarItem? {
        window.toolbar?.items.first { $0.action == #selector(AppDelegate.toggleSidebarActiveOnly(_:)) }
    }

    /// Collapsing hides the filter, keeps New Tab directly accessible, and remembers filtering.
    func testCollapsedToolbarKeepsNewTabAndRestoresFilter() throws {
        manager.config.sidebarActiveOnly = true
        let (_, window, split) = try controller()
        XCTAssertEqual(filter(window)?.toolTip, "Show All Tabs")
        let secondButton = try XCTUnwrap(filter(window))
        XCTAssertNotNil(window.toolbar?.items.first { $0.itemIdentifier == TerminalWindow.sidebarSeparatorItem })

        split.splitViewItems[0].isCollapsed = true
        XCTAssertNil(filter(window))
        XCTAssertTrue(manager.config.sidebarActiveOnly)
        XCTAssertTrue(window.toolbar?.items[1] === secondButton)
        XCTAssertNil(window.toolbar?.items.first { $0.itemIdentifier == TerminalWindow.sidebarSeparatorItem },
                     "Collapsed sidebar must remove the tracking separator so no stray divider paints over the pane header")
        XCTAssertEqual(secondButton.toolTip, "New Tab (⌘T)")
        let actions = try XCTUnwrap(window.toolbar).items.compactMap(\.action)
        XCTAssertEqual(actions, [#selector(AppDelegate.toggleTabSidebar(_:)), #selector(AppDelegate.newTab(_:))])

        split.splitViewItems[0].isCollapsed = false
        XCTAssertTrue(filter(window) === secondButton)
        let restored = try XCTUnwrap(
            window.toolbar?.items.first { $0.itemIdentifier == TerminalWindow.sidebarSeparatorItem }
                as? NSTrackingSeparatorToolbarItem
        )
        XCTAssertTrue(restored.splitView === split.splitView)
        XCTAssertEqual(restored.dividerIndex, 0)
        XCTAssertEqual(filter(window)?.toolTip, "Show All Tabs")
    }

    /// Animated transitions keep the leading pill and trailing space, hiding the tracking
    /// separator while collapsed and restoring it when expanded.
    func testAnimatedTogglesKeepToolbarSection() throws {
        let (_, window, split) = try controller()
        let toolbar = try XCTUnwrap(window.toolbar)
        let leading = Array(toolbar.items.prefix(2))
        let trailingSpace = try XCTUnwrap(toolbar.items.last)

        for _ in 0..<2 {
            for collapsed in [true, false] {
                split.toggleSidebarAnimated()
                let settled = XCTNSPredicateExpectation(predicate: NSPredicate { _, _ in !split.sidebar.holdReloads },
                                                        object: nil)
                wait(for: [settled], timeout: 3)
                XCTAssertEqual(split.sidebarCollapsed, collapsed)
                XCTAssertEqual(toolbar.items.prefix(2).map(ObjectIdentifier.init), leading.map(ObjectIdentifier.init))
                let sep = toolbar.items.first { $0.itemIdentifier == TerminalWindow.sidebarSeparatorItem }
                if collapsed {
                    XCTAssertNil(sep)
                } else {
                    let tracking = try XCTUnwrap(sep as? NSTrackingSeparatorToolbarItem)
                    XCTAssertTrue(tracking.splitView === split.splitView)
                    XCTAssertEqual(tracking.dividerIndex, 0)
                }
                XCTAssertTrue(toolbar.items.last === trailingSpace)
                XCTAssertEqual(toolbar.items.filter { $0.action == #selector(AppDelegate.newTab(_:)) }.count, 1)
                XCTAssertEqual(filter(window) == nil, collapsed)
            }
        }
    }

    /// Leaving sidebar mode removes its section; re-entering restores the last toggled state.
    func testNativeTabsRemoveSidebarSection() throws {
        manager.config.sidebarActiveOnly = true
        let (c, window, initialSplit) = try controller()
        let toolbar = try XCTUnwrap(window.toolbar)
        let trailingSpace = try XCTUnwrap(toolbar.items.last)
        let initiallyCollapsed = initialSplit.sidebarCollapsed

        func toggle(_ split: TabSplitViewController) {
            split.toggleSidebarAnimated()
            let settled = XCTNSPredicateExpectation(predicate: NSPredicate { _, _ in !split.sidebar.holdReloads },
                                                    object: nil)
            wait(for: [settled], timeout: 3)
        }
        defer {
            if let split = c.tabSplit, split.sidebarCollapsed != initiallyCollapsed {
                toggle(split)
            }
        }

        for collapsed in [false, true] {
            let split = try XCTUnwrap(c.tabSplit)
            // Only the user toggle updates the default used when sidebar mode is recreated.
            if split.sidebarCollapsed != collapsed { toggle(split) }
            XCTAssertEqual(split.sidebarCollapsed, collapsed)
            manager.config.sidebarTabs = false
            c.applyTabStyle()
            XCTAssertEqual(toolbar.items.map(\.itemIdentifier), [.flexibleSpace])
            XCTAssertTrue(toolbar.items.last === trailingSpace)

            manager.config.sidebarTabs = true
            c.applyTabStyle()
            XCTAssertEqual(try XCTUnwrap(c.tabSplit).sidebarCollapsed, collapsed)
            XCTAssertEqual(window.sidebarCollapsed, collapsed)
            XCTAssertEqual(toolbar.items.filter { $0.itemIdentifier == TerminalWindow.sidebarSeparatorItem }.count,
                           collapsed ? 0 : 1)
            XCTAssertEqual(toolbar.items.filter { $0.action == #selector(AppDelegate.newTab(_:)) }.count, 1)
            if collapsed {
                XCTAssertNil(filter(window))
                XCTAssertEqual(toolbar.items[1].action, #selector(AppDelegate.newTab(_:)))
                XCTAssertEqual(toolbar.items[1].toolTip, "New Tab (⌘T)")
            } else {
                XCTAssertEqual(filter(window)?.toolTip, "Show All Tabs")
            }
            XCTAssertTrue(manager.config.sidebarActiveOnly)
            XCTAssertTrue(toolbar.items.last === trailingSpace)
        }
    }

    /// A shown window switches to native tabs and back without AppKit throwing while it lays
    /// out the titlebar's sidebar section.
    func testShownWindowSwitchesToNativeTabs() throws {
        func toggle(_ split: TabSplitViewController) {
            split.toggleSidebarAnimated()
            let settled = XCTNSPredicateExpectation(predicate: NSPredicate { _, _ in !split.sidebar.holdReloads },
                                                    object: nil)
            wait(for: [settled], timeout: 3)
        }
        for collapsed in [false, true] {
            let (c, window, split) = try controller()
            let (tab, tabWindow, _) = try controller()
            let (hidden, _, _) = try controller()
            let initiallyCollapsed = split.sidebarCollapsed
            // Only the user toggle updates the default new sidebars start from: put it back.
            defer {
                manager.config.sidebarTabs = true
                for c in [c, tab, hidden] { c.applyConfig() }
                if let split = c.tabSplit, split.sidebarCollapsed != initiallyCollapsed { toggle(split) }
            }
            manager.attachAsTab(tab, to: c)
            window.makeKeyAndOrderFront(nil)
            hidden.window?.orderFront(nil)
            RunLoop.current.run(until: Date(timeIntervalSinceNow: 0.2))
            hidden.window?.orderOut(nil)
            if split.sidebarCollapsed != collapsed { toggle(split) }
            XCTAssertEqual(split.sidebarCollapsed, collapsed)
            tabWindow.makeKeyAndOrderFront(nil)
            RunLoop.current.run(until: Date(timeIntervalSinceNow: 0.2))
            for sidebar in [false, true, false] {
                manager.config.sidebarTabs = sidebar
                for c in [c, tab, hidden] { c.applyConfig() }
                RunLoop.current.run(until: Date(timeIntervalSinceNow: 0.3))
                XCTAssertEqual(c.tabSplit != nil, sidebar)
            }
        }
    }

    /// Both controls fit directly in the toolbar even at the window's minimum width.
    func testCollapsedControlsStayOutOfOverflow() throws {
        let (_, window, split) = try controller()
        window.makeKeyAndOrderFront(nil)
        RunLoop.current.run(until: Date(timeIntervalSinceNow: 0.2))
        split.toggleSidebarAnimated()
        RunLoop.current.run(until: Date(timeIntervalSinceNow: 0.3))
        defer {
            split.toggleSidebarAnimated()
            RunLoop.current.run(until: Date(timeIntervalSinceNow: 0.3))
        }
        for width in [window.minSize.width, 800] {
            window.setFrame(NSRect(x: 0, y: 0, width: width, height: 300), display: false)
            window.contentView?.superview?.layoutSubtreeIfNeeded()
            RunLoop.current.run(until: Date(timeIntervalSinceNow: 0.2))
            let visible = try XCTUnwrap(window.toolbar?.visibleItems).compactMap(\.action)
            XCTAssertEqual(visible, [#selector(AppDelegate.toggleTabSidebar(_:)), #selector(AppDelegate.newTab(_:))],
                           "width: \(width)")
        }
    }

    /// A background tab's toolbar must not change the front tab's controls.
    func testWindowsKeepIndependentToolbarStates() throws {
        let (_, expanded, _) = try controller()
        let (c, collapsed, split) = try controller()
        split.splitViewItems[0].isCollapsed = true
        XCTAssertNotNil(filter(expanded))
        XCTAssertNil(filter(collapsed))

        manager.config.sidebarTabs = false
        c.applyTabStyle()
        XCTAssertTrue(try XCTUnwrap(collapsed.toolbar).items.compactMap(\.action).isEmpty)
        XCTAssertNotNil(filter(expanded))
    }

    /// Tab and workspace switches copy the sidebar state before the destination is shown.
    func testMatchingSidebarUpdatesToolbarBeforeShowingWindow() throws {
        let (_, _, source) = try controller()
        let (_, window, destination) = try controller()
        source.splitViewItems[0].isCollapsed = true
        destination.match(source)
        XCTAssertNil(filter(window))

        source.splitViewItems[0].isCollapsed = false
        destination.match(source)
        XCTAssertNotNil(filter(window))
    }

    /// The button/shortcut path also supplies the initial state of newly created tabs.
    func testNewTabInheritsCollapsedToolbar() throws {
        let (_, window, split) = try controller()
        func toggle() {
            split.toggleSidebarAnimated()
            let settled = XCTNSPredicateExpectation(predicate: NSPredicate { _, _ in !split.sidebar.holdReloads },
                                                    object: nil)
            wait(for: [settled], timeout: 3)
        }
        toggle()
        defer { toggle() }
        XCTAssertTrue(split.sidebarCollapsed)
        XCTAssertNil(filter(window))
        let (_, newWindow, newSplit) = try controller()
        XCTAssertTrue(newSplit.sidebarCollapsed)
        XCTAssertNil(filter(newWindow))
    }

    /// Sidebar split view draws no vertical divider hairline while still tracking its divider in the toolbar.
    func testSidebarSplitHasNoDrawnDividerAndTracksToolbarSeparator() throws {
        let (_, window, split) = try controller()
        XCTAssertEqual(split.splitView.dividerThickness, 0)
        XCTAssertEqual(split.splitView.dividerColor, .clear)
        XCTAssertTrue(split.splitViewItems[0].allowsFullHeightLayout)
        let separator = try XCTUnwrap(
            window.toolbar?.items.first { $0.itemIdentifier == TerminalWindow.sidebarSeparatorItem }
                as? NSTrackingSeparatorToolbarItem
        )
        XCTAssertTrue(separator.splitView === split.splitView)
        XCTAssertEqual(separator.dividerIndex, 0)
    }

    /// Regression test: collapsing the sidebar must not leave a visible separator view in the
    /// titlebar overlapping the leading pane header icon.
    func testCollapsedSidebarHasNoTitlebarSeparatorView() throws {
        let (_, window, split) = try controller()
        window.makeKeyAndOrderFront(nil)
        RunLoop.current.run(until: Date(timeIntervalSinceNow: 0.15))

        split.splitViewItems[0].isCollapsed = true
        RunLoop.current.run(until: Date(timeIntervalSinceNow: 0.15))
        window.layoutIfNeeded()

        func hasVisibleSeparator(in view: NSView) -> Bool {
            let name = NSStringFromClass(type(of: view))
            if name.contains("SeparatorToolbarItemView"), !view.isHidden, view.alphaValue > 0 {
                return true
            }
            return view.subviews.contains(where: hasVisibleSeparator)
        }
        if let bar = window.titlebarView {
            XCTAssertFalse(hasVisibleSeparator(in: bar),
                           "Collapsed sidebar titlebar must not render a visible toolbar separator view")
        }
        XCTAssertGreaterThan(window.leadingControlsMaxX, 0)
    }
}
