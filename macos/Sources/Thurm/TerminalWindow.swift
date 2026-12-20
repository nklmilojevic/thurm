import AppKit

/// Tracks active `NSMenu` sessions across the app using a balanced depth counter so
/// `focus_follows_mouse` and hover-reveal chrome never fire while any menu is open.
@MainActor
final class MenuTrackingMonitor {
    static let shared = MenuTrackingMonitor()
    static let didChangeNotification = Notification.Name("ThurmMenuTrackingChanged")

    private var depth = 0 {
        didSet {
            if (oldValue > 0) != (depth > 0) {
                NotificationCenter.default.post(name: Self.didChangeNotification, object: self)
            }
        }
    }
    var isTracking: Bool { depth > 0 }
    private nonisolated(unsafe) var observers: [NSObjectProtocol] = []

    private init() {
        let nc = NotificationCenter.default
        observers.append(nc.addObserver(forName: NSMenu.didBeginTrackingNotification, object: nil, queue: nil) { [weak self] _ in
            if Thread.isMainThread {
                MainActor.assumeIsolated { self?.depth += 1 }
            } else {
                Task { @MainActor [weak self] in self?.depth += 1 }
            }
        })
        observers.append(nc.addObserver(forName: NSMenu.didEndTrackingNotification, object: nil, queue: nil) { [weak self] _ in
            if Thread.isMainThread {
                MainActor.assumeIsolated {
                    guard let self else { return }
                    self.depth = max(0, self.depth - 1)
                }
            } else {
                Task { @MainActor [weak self] in
                    guard let self else { return }
                    self.depth = max(0, self.depth - 1)
                }
            }
        })
    }

    deinit {
        for o in observers { NotificationCenter.default.removeObserver(o) }
    }
}

/// Pure visibility state machine for `window.toolbar_visibility`.
struct ToolbarHoverState: Equatable {
    var visibility: ToolbarVisibility
    var pointerInRevealStrip: Bool
    var isDraggingTab: Bool
    var hasOpenMenu: Bool
    var wasShown: Bool = false

    var shouldShowToolbar: Bool {
        switch visibility {
        case .always:
            return true
        case .hidden:
            return false
        case .hover:
            // Keep an already-open toolbar visible during menu tracking, without opening a hidden
            // toolbar on right-click context menus inside a terminal pane.
            return pointerInRevealStrip || isDraggingTab || (hasOpenMenu && wasShown)
        }
    }
}

enum ToolbarHoverPolicy {
    static let revealStripHeight: CGFloat = 38

    static func isPointInRevealStrip(
        windowPoint: CGPoint,
        windowHeight: CGFloat,
        titlebarHeight: CGFloat?,
        inAuxiliaryTitlebarWindow: Bool = false
    ) -> Bool {
        if inAuxiliaryTitlebarWindow {
            return titlebarHeight.map { windowPoint.y >= 0 && windowPoint.y <= $0 + 8 } ?? true
        }
        guard windowHeight > 0 else { return false }
        let band = max(revealStripHeight, titlebarHeight ?? 0)
        return windowPoint.y >= windowHeight - band && windowPoint.y <= windowHeight
    }
}

/// Terminal window with macOS 26+ "tabs in the titlebar": the native tab bar is moved into the
/// unified-compact toolbar row next to the traffic lights (glass tab pills, round "+" button),
/// and the titlebar is tinted with the terminal background. Without tabs, a centered title
/// toolbar item is shown instead.
///
/// Private AppKit and QuartzCore lookups are isolated in `AppKitSPI`, which fails soft: if
/// AppKit's hierarchy changes, the stock tab bar below the titlebar remains.
///
/// On macOS 27 the tab strip also paints its own grey glass over the tinted titlebar; see
/// `syncTabBarBackground`.
@MainActor
final class TerminalWindow: NSWindow, NSToolbarDelegate {
    private static let tabBarIdentifier = NSUserInterfaceItemIdentifier("thurmTabBar")
    private static let titleItem = NSToolbarItem.Identifier("thurmTitle")
    private static let sidebarItem = NSToolbarItem.Identifier("thurmSidebar")
    private static let newTabItem = NSToolbarItem.Identifier("thurmNewTab")
    private static let activeOnlyItem = NSToolbarItem.Identifier("thurmActiveOnly")
    static let sidebarSeparatorItem = NSToolbarItem.Identifier("thurmSidebarSeparator")

    /// Split view whose divider index 0 the toolbar's `NSTrackingSeparatorToolbarItem` tracks.
    weak var sidebarSplitView: NSSplitView?

    /// A collapsed sidebar leaves just its toggle and New Tab beside the traffic lights.
    var sidebarCollapsed = false {
        didSet {
            guard sidebarCollapsed != oldValue else { return }
            syncSidebarItem()
        }
    }

    /// `window.sidebar_active_only`, which the button next to the sidebar button shows.
    var sidebarActiveOnly = false {
        didSet {
            guard sidebarActiveOnly != oldValue else { return }
            syncSidebarItem()
        }
    }

    /// Vertical tabs are on: AppKit's tab bar stays installed (so switching back is instant and
    /// AppKit's own bookkeeping is untouched) but hidden. The sidebar then runs up under a clear
    /// titlebar, and a toolbar button toggles it.
    var suppressTabBar = false {
        didSet {
            guard suppressTabBar != oldValue else { return }
            for vc in titlebarAccessoryViewControllers where isTabBar(vc) {
                vc.isHidden = hidesTabBar
            }
            applyTabBarVisibility()
            syncTitlebar()
            syncSidebarItem()
        }
    }

    /// Horizontal tabs: the strip takes AppKit's tab bar's place in the titlebar row.
    var tabStrip: TabStrip? {
        didSet {
            guard tabStrip !== oldValue else { return }
            oldValue?.onDragStateChanged = nil
            oldValue?.removeFromSuperview()
            tabStrip?.onDragStateChanged = { [weak self] _ in
                self?.syncToolbarVisibility()
            }
            for vc in titlebarAccessoryViewControllers where isTabBar(vc) {
                vc.isHidden = hidesTabBar
            }
            installTabStrip()
            applyTabBarVisibility()
            syncToolbarVisibility()
        }
    }

    /// Toolbar visibility policy (`window.toolbar_visibility`): `"always"`, `"hover"`, or `"hidden"`.
    var toolbarVisibility: ToolbarVisibility = .always {
        didSet {
            guard toolbarVisibility != oldValue else { return }
            if toolbarVisibility != .hover { pointerInToolbarRevealStrip = false }
            installTitlebarHoverTracking()
            syncToolbarVisibility()
        }
    }
    private(set) var pointerInToolbarRevealStrip = false
    private(set) var isToolbarChromeShown = true
    private nonisolated(unsafe) var titlebarHoverArea: NSTrackingArea?
    private nonisolated(unsafe) weak var titlebarHoverView: NSView?
    private nonisolated(unsafe) var menuTrackingObserver: NSObjectProtocol?

    var hasTitlebarHoverTrackingAreaForTesting: Bool {
        titlebarHoverArea != nil && titlebarHoverView != nil
    }

    /// AppKit's tab bar stays installed but hidden under vertical tabs or the strip.
    private var hidesTabBar: Bool { suppressTabBar || tabStrip != nil }

    /// The strip goes into the titlebar itself, after the traffic lights.
    private func installTabStrip() {
        guard let strip = tabStrip, let bar = titlebarView else { return }
        guard strip.superview !== bar else { return }
        strip.removeFromSuperview()
        strip.translatesAutoresizingMaskIntoConstraints = false
        bar.addSubview(strip)
        let lights = standardWindowButton(.zoomButton).map { $0.convert($0.bounds, to: bar).maxX } ?? 70
        let centerY = standardWindowButton(.closeButton).map { strip.centerYAnchor.constraint(equalTo: $0.centerYAnchor) }
            ?? strip.centerYAnchor.constraint(equalTo: bar.centerYAnchor)
        NSLayoutConstraint.activate([
            strip.leadingAnchor.constraint(equalTo: bar.leadingAnchor, constant: lights + 16),
            strip.trailingAnchor.constraint(equalTo: bar.trailingAnchor, constant: -10),
            strip.heightAnchor.constraint(equalToConstant: TabStrip.height),
            centerY,
        ])
        strip.reload()
    }

    /// Keep the leading pair in place. Its second button becomes New Tab when collapsed, and
    /// the separate New Tab at the sidebar's far edge is then unnecessary.
    private func syncSidebarItem() {
        guard let toolbar else { return }
        // These controls change once per toggle; they must not inherit the split view's
        // animation and briefly fade or move through an intermediate toolbar layout.
        NSAnimationContext.beginGrouping()
        NSAnimationContext.current.duration = 0
        NSAnimationContext.current.allowsImplicitAnimation = false
        CATransaction.begin()
        CATransaction.setDisableActions(true)
        defer {
            CATransaction.commit()
            NSAnimationContext.endGrouping()
        }
        for item in toolbar.items where item.itemIdentifier == Self.activeOnlyItem {
            styleActiveOnlyItem(item)
        }
        let separator = toolbar.items.firstIndex { $0.itemIdentifier == Self.sidebarSeparatorItem }
        let leading = [Self.sidebarItem, Self.activeOnlyItem]
        let hasLeading = toolbar.items.contains { $0.itemIdentifier == Self.sidebarItem }
        let expanded: [NSToolbarItem.Identifier] = [.flexibleSpace, Self.newTabItem, Self.sidebarSeparatorItem]
        var removedSeparator = false
        if !suppressTabBar {
            // Switching to native tabs removes the entire sidebar section. No forced layout:
            // AppKit updates the titlebar's section backgrounds lazily, and laying them out now
            // can index a window section that is already gone (NSRangeException).
            if let separator {
                for i in (0...separator).reversed() { toolbar.removeItem(at: i) }
            } else if hasLeading {
                for i in toolbar.items.indices.reversed() where leading.contains(toolbar.items[i].itemIdentifier) {
                    toolbar.removeItem(at: i)
                }
            }
            return
        } else if !hasLeading {
            let items = leading + (sidebarCollapsed ? [] : expanded)
            for (i, id) in items.enumerated() {
                toolbar.insertItem(withItemIdentifier: id, at: i)
            }
        } else if sidebarCollapsed {
            // Remove the tracking separator too while collapsed: a generic
            // `NSTrackingSeparatorToolbarItem` on a regular split item stays visible next to
            // the collapsed pill on macOS 26/27 and collides with the top-left pane header.
            if let separator, separator >= leading.count {
                for i in (leading.count...separator).reversed() { toolbar.removeItem(at: i) }
                removedSeparator = true
            }
        } else if separator == nil {
            for (offset, id) in expanded.enumerated() {
                toolbar.insertItem(withItemIdentifier: id, at: leading.count + offset)
            }
        }
        if !removedSeparator {
            titlebarView?.layoutSubtreeIfNeeded()
        }
        DispatchQueue.main.async { [weak self] in
            MainActor.assumeIsolated {
                (self?.windowController as? TerminalWindowController)?.content.layoutPanes()
            }
        }
    }

    /// The tab bar lives in the toolbar row (see `setupTabBar`), outside the accessory's
    /// visibility: hide its container directly, and show the title instead.
    private func applyTabBarVisibility() {
        let chromeShown = isToolbarChromeShown
        let updated = titlebarView.map { AppKitSPI.setTabBarHidden(hidesTabBar || !chromeShown, in: $0) } ?? false
        guard updated else {
            titleLabel.isHidden = !chromeShown || hidesTitle || tabStrip != nil
            return
        }
        titleLabel.isHidden = !chromeShown || !suppressTabBar || hidesTitle || tabStrip != nil
        if !hidesTabBar && chromeShown { scheduleTabBarBackgroundSync() }
    }

    /// Vertical tabs with pane headers: each header names its pane, so the title stays empty.
    var hidesTitle = false {
        didSet { if hidesTitle != oldValue { applyTabBarVisibility() } }
    }

    /// Evaluates `ToolbarHoverState` and fades/hides the toolbar, tab strip, and title label
    /// without altering window titlebar height or triggering terminal grid resizes.
    func syncToolbarVisibility() {
        let previousShown = isToolbarChromeShown
        let state = ToolbarHoverState(
            visibility: toolbarVisibility,
            pointerInRevealStrip: pointerInToolbarRevealStrip,
            isDraggingTab: tabStrip?.isDraggingTab ?? false,
            hasOpenMenu: MenuTrackingMonitor.shared.isTracking,
            wasShown: previousShown
        )
        let shown = state.shouldShowToolbar
        isToolbarChromeShown = shown
        let targetAlpha: CGFloat = shown ? 1 : 0
        tabStrip?.isHidden = !shown
        tabStrip?.alphaValue = targetAlpha
        if let bar = titlebarView, let toolbarView = AppKitSPI.toolbarView(in: bar) {
            toolbarView.isHidden = !shown
            toolbarView.alphaValue = targetAlpha
        }
        applyTabBarVisibility()
        if shown != previousShown {
            (windowController as? TerminalWindowController)?.content.layoutPanes()
        }
    }

    func updateToolbarHover(for event: NSEvent?) {
        guard toolbarVisibility == .hover else { return }
        guard let event, isKeyWindow else {
            updateToolbarHover(forWindowPoint: nil, windowHeight: frame.height, inAuxiliaryTitlebarWindow: false)
            return
        }
        let inAux = event.window != nil && event.window !== self && event.window === titlebarHoverView?.window
        let targetHeight = event.window?.frame.height ?? frame.height
        updateToolbarHover(forWindowPoint: event.locationInWindow, windowHeight: targetHeight, inAuxiliaryTitlebarWindow: inAux)
    }

    func updateToolbarHover(forWindowPoint point: NSPoint?, windowHeight: CGFloat? = nil, inAuxiliaryTitlebarWindow: Bool = false) {
        guard toolbarVisibility == .hover else { return }
        let inside = point.map {
            ToolbarHoverPolicy.isPointInRevealStrip(
                windowPoint: $0,
                windowHeight: windowHeight ?? frame.height,
                titlebarHeight: titlebarView?.frame.height,
                inAuxiliaryTitlebarWindow: inAuxiliaryTitlebarWindow
            )
        } ?? false
        guard inside != pointerInToolbarRevealStrip else { return }
        pointerInToolbarRevealStrip = inside
        syncToolbarVisibility()
    }

    private func removeTitlebarHoverTracking() {
        if let old = titlebarHoverArea {
            titlebarHoverView?.removeTrackingArea(old)
            titlebarHoverArea = nil
        }
        titlebarHoverView = nil
    }

    private func installTitlebarHoverTracking() {
        removeTitlebarHoverTracking()
        guard toolbarVisibility == .hover, let bar = titlebarView else { return }
        let area = NSTrackingArea(rect: bar.bounds,
                                  options: [.mouseEnteredAndExited, .mouseMoved, .activeInActiveApp, .inVisibleRect],
                                  owner: self, userInfo: nil)
        bar.addTrackingArea(area)
        titlebarHoverArea = area
        titlebarHoverView = bar
    }

    override func close() {
        removeTitlebarHoverTracking()
        tabGroupObservation?.invalidate()
        tabGroupObservation = nil
        tabSelectionObservation?.invalidate()
        tabSelectionObservation = nil
        appearanceObservation?.invalidate()
        appearanceObservation = nil
        super.close()
    }

    override func mouseMoved(with event: NSEvent) {
        updateToolbarHover(for: event)
        super.mouseMoved(with: event)
    }

    override func mouseExited(with event: NSEvent) {
        if toolbarVisibility == .hover {
            updateToolbarHover(for: nil)
        }
        super.mouseExited(with: event)
    }

    /// Right edge, in window coordinates, of the titlebar's leading controls: the traffic lights
    /// and, with vertical tabs, the sidebar and New Tab buttons (which follow the traffic lights
    /// when the sidebar is collapsed). Pane headers under the titlebar start past it.
    var leadingControlsMaxX: CGFloat {
        guard let bar = titlebarView else { return 0 }
        var maxX: CGFloat = 0
        func walk(_ view: NSView) {
            for sub in view.subviews where !sub.isHidden && sub.alphaValue > 0 {
                if sub is NSControl, sub !== titleLabel {
                    let frame = sub.convert(sub.bounds, to: nil)
                    if frame.minX < self.frame.width / 2 {
                        maxX = max(maxX, frame.maxX)
                        // On macOS 26/27 Liquid Glass, the enclosing NSToolbarItemViewer
                        // bounds the capsule slightly past the inner image/button control.
                        if let viewer = AppKitSPI.toolbarItemViewer(for: sub) {
                            let viewerFrame = viewer.convert(viewer.bounds, to: nil)
                            if viewerFrame.minX < self.frame.width / 2, viewerFrame.maxX < self.frame.width / 2 {
                                maxX = max(maxX, viewerFrame.maxX)
                            }
                        }
                    }
                } else {
                    walk(sub)
                }
            }
        }
        walk(bar)
        return maxX
    }

    /// The window's corner radius via `AppKitSPI.windowCornerRadius(for:)`: AppKit's own when
    /// available, else `AppKitSPI.defaultCornerRadius` (18 pt); square in full screen.
    var cornerRadius: CGFloat {
        AppKitSPI.windowCornerRadius(for: self)
    }

    /// Terminal background used to tint the titlebar.
    var titlebarColor: NSColor? {
        didSet { syncTitlebar() }
    }

    private let titleLabel: NSTextField = {
        let label = NSTextField(labelWithString: "")
        label.font = .titleBarFont(ofSize: NSFont.systemFontSize)
        label.alignment = .center
        label.lineBreakMode = .byTruncatingTail
        label.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
        label.translatesAutoresizingMaskIntoConstraints = false
        return label
    }()

    /// The title sits in the titlebar itself, centered on the window. As a toolbar item it
    /// would be centered in the toolbar's section beside the sidebar instead.
    private func installTitleLabel() {
        guard let bar = titlebarView, titleLabel.superview !== bar else { return }
        titleLabel.removeFromSuperview()
        bar.addSubview(titleLabel)
        let centerY = standardWindowButton(.closeButton).map { titleLabel.centerYAnchor.constraint(equalTo: $0.centerYAnchor) }
            ?? titleLabel.centerYAnchor.constraint(equalTo: bar.centerYAnchor)
        let center = titleLabel.centerXAnchor.constraint(equalTo: bar.centerXAnchor)
        center.priority = .defaultHigh
        NSLayoutConstraint.activate([
            center, centerY,
            // Clear of the traffic lights; truncates rather than overlapping them.
            titleLabel.leadingAnchor.constraint(greaterThanOrEqualTo: bar.leadingAnchor, constant: 84),
            titleLabel.trailingAnchor.constraint(lessThanOrEqualTo: bar.trailingAnchor, constant: -12),
        ])
    }

    // NotificationCenter observer token removed synchronously in `deinit`.
    private nonisolated(unsafe) var tabBarObserver: NSObjectProtocol? {
        didSet {
            if let old = oldValue { NotificationCenter.default.removeObserver(old) }
        }
    }
    private var tabGroupObservation: NSKeyValueObservation?
    private var tabSelectionObservation: NSKeyValueObservation?
    private var appearanceObservation: NSKeyValueObservation?
    private weak var observedTabGroup: NSWindowTabGroup?

    override init(contentRect: NSRect, styleMask style: NSWindow.StyleMask,
                  backing backingStoreType: NSWindow.BackingStoreType, defer flag: Bool) {
        super.init(contentRect: contentRect, styleMask: style, backing: backingStoreType, defer: flag)
        titleVisibility = .hidden
        // AppKit synchronizes toolbars with the same identifier, but tabs can have different
        // sidebar states (including a hidden tab or workspace that has yet to be shown).
        let toolbar = NSToolbar(identifier: "Thurm-\(UUID().uuidString)")
        toolbar.delegate = self
        self.toolbar = toolbar
        toolbarStyle = .unifiedCompact
        let nc = NotificationCenter.default
        nc.addObserver(self, selector: #selector(fullScreenChanged(_:)), name: NSWindow.didEnterFullScreenNotification,
                       object: self)
        nc.addObserver(self, selector: #selector(fullScreenChanged(_:)), name: NSWindow.didExitFullScreenNotification,
                       object: self)
        nc.addObserver(self, selector: #selector(windowKeyLostForHover(_:)), name: NSWindow.didResignKeyNotification,
                       object: self)
        menuTrackingObserver = nc.addObserver(
            forName: MenuTrackingMonitor.didChangeNotification,
            object: MenuTrackingMonitor.shared,
            queue: .main
        ) { [weak self] _ in
            MainActor.assumeIsolated { self?.syncToolbarVisibility() }
        }
        appearanceObservation = observe(\.effectiveAppearance, options: [.new]) { [weak self] _, _ in
            DispatchQueue.main.async { [weak self] in
                MainActor.assumeIsolated {
                    guard let self else { return }
                    self.requestTabBarSync()
                    self.scheduleTabBarBackgroundSync()
                }
            }
        }
    }

    @objc private func windowKeyLostForHover(_ note: Notification) {
        if toolbarVisibility == .hover {
            updateToolbarHover(for: nil)
        }
        (windowController as? TerminalWindowController)?.content.updateHeaderHover(at: nil)
    }

    deinit {
        if let area = titlebarHoverArea, let view = titlebarHoverView, Thread.isMainThread {
            MainActor.assumeIsolated { view.removeTrackingArea(area) }
        }
        if let tabBarObserver { NotificationCenter.default.removeObserver(tabBarObserver) }
        if let menuTrackingObserver { NotificationCenter.default.removeObserver(menuTrackingObserver) }
        NotificationCenter.default.removeObserver(self)
    }

    /// Full screen swaps the titlebar into another window (and back): redo tint and tabs.
    @objc private func fullScreenChanged(_ note: Notification) {
        tabBarObserver = nil
        DispatchQueue.main.asyncAfter(deadline: .now() + .milliseconds(60)) { [weak self] in
            MainActor.assumeIsolated {
                self?.requestTabBarSync()
                self?.syncTitlebar()
                self?.installTitleLabel()
                self?.installTabStrip()
                self?.setupTabBar()
                self?.installTitlebarHoverTracking()
                self?.syncToolbarVisibility()
                self?.scheduleTabBarBackgroundSync()
            }
        }
    }

    override var title: String {
        didSet { titleLabel.stringValue = title.isEmpty ? " " : title }
    }

    /// Tears the active tab off into its own standalone window and workspace.
    override func moveTabToNewWindow(_ sender: Any?) {
        guard let c = windowController as? TerminalWindowController else { return }
        SessionManager.shared.tearOffTabToNewWindow(c.selectedTab)
    }

    override func selectNextTab(_ sender: Any?) {
        if let c = windowController as? TerminalWindowController, c.usesSingleWindowTabs,
           SessionManager.shared.group(of: c).count == 1 {
            c.selectAdjacentTab(delta: 1)
            return
        }
        super.selectNextTab(sender)
    }

    override func selectPreviousTab(_ sender: Any?) {
        if let c = windowController as? TerminalWindowController, c.usesSingleWindowTabs,
           SessionManager.shared.group(of: c).count == 1 {
            c.selectAdjacentTab(delta: -1)
            return
        }
        super.selectPreviousTab(sender)
    }

    override func validateUserInterfaceItem(_ item: any NSValidatedUserInterfaceItem) -> Bool {
        if let c = windowController as? TerminalWindowController {
            if item.action == #selector(moveTabToNewWindow(_:)) {
                return SessionManager.shared.canTearOffTab(c.selectedTab)
            }
            if item.action == #selector(mergeAllWindows(_:)) {
                return SessionManager.shared.canMergeWindows(into: c)
            }
            if c.usesSingleWindowTabs, SessionManager.shared.group(of: c).count == 1 {
                switch item.action {
                case #selector(selectNextTab(_:)), #selector(selectPreviousTab(_:)):
                    return c.tabs.count > 1
                default:
                    break
                }
            }
        }
        return super.validateUserInterfaceItem(item)
    }

    override func mergeAllWindows(_ sender: Any?) {
        SessionManager.shared.mergeAllWindows(into: windowController as? TerminalWindowController)
    }

    /// The title's color follows the theme, and whether the window is the main one.
    func applyTitleColor() {
        let chrome = SessionManager.shared.config.chrome
        titleLabel.textColor = isMainWindow ? chrome.contentPrimary : chrome.contentSecondary
    }

    override func sendEvent(_ event: NSEvent) {
        // Before super: the click must not make this window key first.
        if CommandPalette.shared.dismissOnClick(event) {
            makeKeyAndOrderFront(nil)
            return
        }
        if toolbarVisibility == .hover, event.type == .mouseMoved {
            updateToolbarHover(for: event)
        }
        if [.otherMouseDown, .otherMouseUp, .otherMouseDragged].contains(event.type),
           event.buttonNumber == 3 || event.buttonNumber == 4,
           SessionManager.shared.config.mouseNavigationButtons {
            if event.type == .otherMouseDown {
                if event.buttonNumber == 3 {
                    SessionManager.shared.goBackInTabHistory()
                } else {
                    SessionManager.shared.goForwardInTabHistory()
                }
            }
            return
        }
        if event.type == .leftMouseDown, event.clickCount == 2, isEmptyTitlebar(at: event.locationInWindow) {
            TitlebarDoubleClick.current.perform(on: self)
            return
        }
        if event.type == .leftMouseDown,
           let root = contentView?.superview,
           let hit = root.hitTest(event.locationInWindow),
           let chatHost = AgentChatHostView.enclosingHost(for: hit),
           !chatHost.isHiddenOrHasHiddenAncestor {
            chatHost.claimFocusIfNeeded(in: self)
        }
        if event.type == .keyDown {
            if (windowController as? TerminalWindowController)?.keySequenceController.handleKeyEvent(event, phase: .sendEvent) == true {
                return
            }
            if event.keyCode == 53,
               event.modifierFlags.intersection([.command, .control, .option, .shift]).isEmpty,
               (firstResponder as? TerminalView)?.isInCopyMode != true,
               BringToMiddleCoordinator.shared.handleEscapeKey(in: self) {
                return
            }
            if BringToMiddleCoordinator.shared.shouldRecordTyping(for: event, in: self) {
                BringToMiddleCoordinator.shared.recordUserTyping()
            }
        }
        super.sendEvent(event)
    }

    private func isEmptyTitlebar(at point: NSPoint) -> Bool {
        guard !styleMask.contains(.fullScreen), point.y >= contentLayoutRect.maxY,
              let frame = contentView?.superview, var view = frame.hitTest(point) else { return false }
        while view !== frame {
            guard view.mouseDownCanMoveWindow, let parent = view.superview else { return false }
            view = parent
        }
        return true
    }

    override func performKeyEquivalent(with event: NSEvent) -> Bool {
        if (windowController as? TerminalWindowController)?.keySequenceController.handleKeyEvent(event, phase: .performKeyEquivalent) == true {
            return true
        }
        return super.performKeyEquivalent(with: event) || MainMenu.physicalFallback(event)
    }

    override func keyDown(with event: NSEvent) {
        if event.modifierFlags.contains(.command),
           !(firstResponder is NSText || firstResponder is NSTextField || firstResponder is NSTextView),
           MainMenu.commandKeyFallback(event) {
            return
        }
        super.keyDown(with: event)
    }

    override func becomeMain() {
        super.becomeMain()
        applyTitleColor()
        installTitleLabel()
        observeTabGroup()
        syncTitlebar()
        setupTabBar()
        if toolbarVisibility == .hover, titlebarHoverArea == nil {
            installTitlebarHoverTracking()
        }
        syncToolbarVisibility()
        scheduleTabBarBackgroundSync()
    }

    override func resignMain() {
        super.resignMain()
        applyTitleColor()
        scheduleTabBarBackgroundSync()
    }

    override func becomeKey() {
        super.becomeKey()
        scheduleTabBarBackgroundSync()
    }

    override func resignKey() {
        super.resignKey()
        scheduleTabBarBackgroundSync()
    }

    override func update() {
        super.update()
        // Adding a tab rebuilds the bar lazily, after the KVO callbacks ran. This runs once per
        // event loop pass before display, strictly event-driven: walk the bar only for a few
        // passes after the tabs, selection, size, appearance, or tint actually changed.
        let key = TabBarSyncKey(tabs: tabGroup?.windows.count ?? 1,
                                selected: tabGroup?.selectedWindow.map(ObjectIdentifier.init),
                                fullScreen: styleMask.contains(.fullScreen),
                                width: frame.width,
                                color: titlebarColor,
                                appearance: effectiveAppearance.name,
                                suppressed: hidesTabBar)
        if key != tabBarSyncKey {
            tabBarSyncKey = key
            tabBarSyncPasses = 3
        }
        guard tabBarSyncPasses > 0 else { return }
        tabBarSyncPasses -= 1
        tabBarSyncUpdatePassCountForTesting += 1
        syncTabBarBackground()
        if hidesTabBar { applyTabBarVisibility() }
    }

    private func requestTabBarSync(passes: Int = 3) {
        tabBarSyncPasses = max(tabBarSyncPasses, passes)
    }

    /// What decides whether `update()` walks the tab bar.
    private struct TabBarSyncKey: Equatable {
        var tabs: Int
        var selected: ObjectIdentifier?
        var fullScreen: Bool
        var width: CGFloat
        var color: NSColor?
        var appearance: NSAppearance.Name
        var suppressed: Bool
    }

    private var tabBarSyncKey: TabBarSyncKey?
    private var tabBarSyncPasses = 0
    private(set) var tabBarSyncUpdatePassCountForTesting = 0

    // MARK: Tab bar

    override func addTitlebarAccessoryViewController(_ vc: NSTitlebarAccessoryViewController) {
        guard isTabBar(vc) else {
            super.addTitlebarAccessoryViewController(vc)
            return
        }
        vc.identifier = Self.tabBarIdentifier
        tabBarObserver = nil
        // Must be set before adding, or AppKit asserts during layout.
        vc.layoutAttribute = .right
        vc.isHidden = hidesTabBar
        super.addTitlebarAccessoryViewController(vc)
        // Wait a tick: with several restored tabs the bar is not fully populated yet.
        DispatchQueue.main.async { [weak self] in
            MainActor.assumeIsolated { self?.setupTabBar() }
        }
    }

    override func removeTitlebarAccessoryViewController(at index: Int) {
        let isBar = titlebarAccessoryViewControllers.indices.contains(index)
            && isTabBar(titlebarAccessoryViewControllers[index])
        super.removeTitlebarAccessoryViewController(at: index)
        if isBar {
            tabBarObserver = nil
            titleLabel.isHidden = false
        }
    }

    private func isTabBar(_ vc: NSTitlebarAccessoryViewController) -> Bool {
        AppKitSPI.isTabBarAccessory(vc, identifier: Self.tabBarIdentifier)
    }

    /// Idempotent: only the main window of a tab group owns the tab bar, so this runs again
    /// whenever the window becomes main or the bar is re-laid out.
    private func setupTabBar() {
        guard tabBarObserver == nil,
              let titlebarView,
              let tabBar = AppKitSPI.reparentTabBarIntoToolbar(in: titlebarView)
        else { return }

        applyTabBarVisibility()
        // AppKit may have rebuilt the accessory container with its own material.
        syncTabBarBackground()

        // Appearance changes and tab moves resize the bar and drop our constraints; redo them.
        tabBar.postsFrameChangedNotifications = true
        tabBarObserver = NotificationCenter.default.addObserver(
            forName: NSView.frameDidChangeNotification, object: tabBar, queue: .main
        ) { [weak self] _ in
            MainActor.assumeIsolated {
                self?.tabBarObserver = nil
                DispatchQueue.main.async { [weak self] in
                    MainActor.assumeIsolated { self?.setupTabBar() }
                }
            }
        }
    }

    /// macOS rebuilds the tab bar and titlebar when tabs are added, removed or moved.
    private func observeTabGroup() {
        guard let group = tabGroup, group !== observedTabGroup else { return }
        observedTabGroup = group
        tabGroupObservation = group.observe(\.windows) { [weak self] _, _ in
            DispatchQueue.main.async { [weak self] in
                MainActor.assumeIsolated {
                    guard let self, !SessionManager.shared.isSwitchingWorkspace else { return }
                    self.requestTabBarSync()
                    self.syncTitlebar()
                    self.setupTabBar()
                    // Tabs were added, closed or reordered: save the layout now (was a 3 s poll)
                    // and refresh the Cmd+N hints and sidebars.
                    SessionManager.shared.scheduleLayoutSave()
                    SessionManager.shared.refreshSidebars()
                    if let currentGroup = self.tabGroup {
                        for c in SessionManager.shared.liveControllers where c.window?.tabGroup === currentGroup {
                            c.updateTitle()
                        }
                    }
                }
            }
        }
        // Selecting a tab restyles the buttons over a short animation, recreating the glass
        // layers we neutralised; re-apply across it.
        tabSelectionObservation = group.observe(\.selectedWindow) { [weak self] _, _ in
            if Thread.isMainThread {
                MainActor.assumeIsolated {
                    guard let self, !SessionManager.shared.isSwitchingWorkspace,
                          self.tabGroup?.selectedWindow === self,
                          let c = self.windowController as? TerminalWindowController else { return }
                    SessionManager.shared.nativeTabSelected(c)
                }
            } else {
                DispatchQueue.main.async { [weak self] in
                    MainActor.assumeIsolated {
                        guard let self, !SessionManager.shared.isSwitchingWorkspace,
                              self.tabGroup?.selectedWindow === self,
                              let c = self.windowController as? TerminalWindowController else { return }
                        SessionManager.shared.nativeTabSelected(c)
                    }
                }
            }
            DispatchQueue.main.async { [weak self] in
                MainActor.assumeIsolated {
                    guard let self, !SessionManager.shared.isSwitchingWorkspace else { return }
                    SessionManager.shared.refreshSidebars()
                    guard !self.hidesTabBar else { return }
                    self.requestTabBarSync()
                    self.syncTabBarBackground()
                    for ms in [50, 150, 300, 600] {
                        DispatchQueue.main.asyncAfter(deadline: .now() + .milliseconds(ms)) { [weak self] in
                            MainActor.assumeIsolated {
                                guard let self, !SessionManager.shared.isSwitchingWorkspace, !self.hidesTabBar else { return }
                                self.syncTabBarBackground()
                            }
                        }
                    }
                }
            }
        }
    }

    /// Runs a single titlebar/tab-bar synchronization pass after a batch native-tab switch.
    func finishWorkspaceSwitchSync() {
        observeTabGroup()
        syncTitlebar()
        setupTabBar()
        scheduleTabBarBackgroundSync()
    }

    // MARK: Titlebar tint

    /// In full screen the titlebar lives in a separate auxiliary window whose parent is this
    /// window; resolved via `AppKitSPI`.
    var titlebarView: NSView? {
        AppKitSPI.titlebarView(for: self)
    }

    private func syncTitlebar() {
        guard let titlebarView else { return }
        titlebarView.wantsLayer = true
        // With vertical tabs the titlebar stays clear: the sidebar's material shows through on
        // its side, the window background (the terminal color) on the other.
        titlebarView.layer?.backgroundColor = suppressTabBar ? nil : titlebarColor?.cgColor
        // Its subviews paint the stock titlebar material over our color.
        AppKitSPI.hideTitlebarBackground(in: titlebarView)
        (windowController as? TerminalWindowController)?.refreshBlur()
        syncTabBarBackground()
    }

    // MARK: macOS 27 tab strip

    /// AppKit restyles the tab bar after key/main transitions; re-apply on the next turns.
    private func scheduleTabBarBackgroundSync() {
        guard !hidesTabBar, !SessionManager.shared.isSwitchingWorkspace else { return }
        syncTabBarBackground()
        DispatchQueue.main.async { [weak self] in
            MainActor.assumeIsolated {
                guard let self, !self.hidesTabBar, !SessionManager.shared.isSwitchingWorkspace else { return }
                self.syncTabBarBackground()
            }
        }
        DispatchQueue.main.asyncAfter(deadline: .now() + .milliseconds(100)) { [weak self] in
            MainActor.assumeIsolated {
                guard let self, !self.hidesTabBar, !SessionManager.shared.isSwitchingWorkspace else { return }
                self.syncTabBarBackground()
            }
        }
    }

    /// On macOS 27+ the native tab strip renders grey glass material over the tinted titlebar;
    /// delegate suppression and selection highlight tinting to `AppKitSPI.syncTabBarGlass`.
    private func syncTabBarBackground() {
        guard !hidesTabBar,
              let base = titlebarColor,
              let titlebarView
        else { return }
        let selectedIndex = tabGroup.flatMap { g in g.selectedWindow.flatMap { g.windows.firstIndex(of: $0) } }
        AppKitSPI.syncTabBarGlass(in: titlebarView, baseColor: base, selectedIndex: selectedIndex)
    }

    // MARK: NSToolbarDelegate

    func toolbarAllowedItemIdentifiers(_ toolbar: NSToolbar) -> [NSToolbarItem.Identifier] {
        [Self.titleItem, Self.sidebarItem, Self.activeOnlyItem, Self.newTabItem, Self.sidebarSeparatorItem,
         .flexibleSpace]
    }

    func toolbarDefaultItemIdentifiers(_ toolbar: NSToolbar) -> [NSToolbarItem.Identifier] {
        [.flexibleSpace]
    }

    func toolbar(_ toolbar: NSToolbar, itemForItemIdentifier id: NSToolbarItem.Identifier,
                 willBeInsertedIntoToolbar flag: Bool) -> NSToolbarItem? {
        if id == Self.sidebarSeparatorItem, let splitView = sidebarSplitView {
            return NSTrackingSeparatorToolbarItem(identifier: id, splitView: splitView, dividerIndex: 0)
        }
        let item = NSToolbarItem(itemIdentifier: id)
        if id == Self.sidebarItem {
            item.image = NSImage(systemSymbolName: "sidebar.left", accessibilityDescription: "Toggle Sidebar")
            item.label = "Sidebar"
            item.toolTip = "Show or Hide Sidebar (⌘B)"
            item.action = #selector(AppDelegate.toggleTabSidebar(_:))
            item.visibilityPriority = .high
        }
        if id == Self.activeOnlyItem {
            item.visibilityPriority = .high
            styleActiveOnlyItem(item)
        }
        if id == Self.newTabItem {
            item.image = NSImage(systemSymbolName: "plus", accessibilityDescription: "New Tab")
            item.label = "New Tab"
            item.toolTip = "New Tab (⌘T)"
            item.action = #selector(AppDelegate.newTab(_:))
            item.visibilityPriority = .high
        }
        if id == Self.titleItem {
            item.view = titleLabel
            item.visibilityPriority = .user
            item.isEnabled = false
            // No glass capsule behind the title.
            item.isBordered = false
        }
        return item
    }

    /// The second button keeps its place, swapping the filter for New Tab while collapsed.
    private func styleActiveOnlyItem(_ item: NSToolbarItem) {
        if sidebarCollapsed {
            item.image = NSImage(systemSymbolName: "plus", accessibilityDescription: "New Tab")
            item.label = "New Tab"
            item.toolTip = "New Tab (⌘T)"
            item.action = #selector(AppDelegate.newTab(_:))
            return
        }
        item.label = "Only Active Tabs"
        item.action = #selector(AppDelegate.toggleSidebarActiveOnly(_:))
        let name = sidebarActiveOnly ? "line.3.horizontal.decrease.circle.fill" : "line.3.horizontal.decrease.circle"
        item.image = NSImage(systemSymbolName: name, accessibilityDescription: "Only Active Tabs")
        item.toolTip = sidebarActiveOnly ? "Show All Tabs" : "Show Only Active Tabs"
    }
}

extension NSColor {
    /// 0xRRGGBB of this color in sRGB.
    var rgb: UInt32 {
        guard let c = usingColorSpace(.sRGB) else { return 0 }
        let v = { (x: CGFloat) in UInt32(max(0, min(255, (x * 255).rounded()))) }
        return v(c.redComponent) << 16 | v(c.greenComponent) << 8 | v(c.blueComponent)
    }
}
