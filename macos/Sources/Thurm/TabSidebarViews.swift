import AppKit
import QuartzCore

/// Stable host container inside `TabSplitViewController`'s main pane so switching tabs or
/// workspaces swaps one `TabContentView` subview in place without rebuilding the split view.
@MainActor
private final class TabContentHostView: NSView {
    override func setFrameSize(_ newSize: NSSize) {
        super.setFrameSize(newSize)
        guard bounds.width > 0 && bounds.height > 0 else { return }
        for sub in subviews where sub.frame != bounds {
            sub.frame = bounds
        }
    }

    override func layout() {
        super.layout()
        guard bounds.width > 0 && bounds.height > 0 else { return }
        for sub in subviews where sub.frame != bounds {
            sub.frame = bounds
        }
    }
}

/// Split view without a drawn divider hairline; AppKit still keeps a 5 pt drag strip along the
/// split edge for resizing the sidebar.
@MainActor
private final class BorderlessSidebarSplitView: NSSplitView {
    override var dividerThickness: CGFloat { 0 }
    override var dividerColor: NSColor { .clear }
    override func drawDivider(in rect: NSRect) {}
}

/// Split view hosting the sidebar next to the active tab's split tree.
@MainActor
final class TabSplitViewController: NSSplitViewController {
    /// New windows open with the sidebar the way it was last toggled (Cmd+B).
    private static var collapsedByDefault = false

    let sidebar = TabSidebarViewController()
    let inspector: InspectorController?
    var onInspectorCollapsedChanged: ((Bool) -> Void)?
    private let inspectorItem: NSSplitViewItem?
    private let host = NSViewController()
    private let contentHost: TabContentHostView
    private(set) weak var mountedContent: TabContentView?
    /// `window.sidebar_width` as last applied, so a reload moves the divider only when it changed.
    private var configuredWidth: CGFloat
    /// Preferred right-side inspector width (preserved across open/close).
    private var inspectorWidth: CGFloat
    private var togglingInspector = false
    private var inspectorToggleGeneration: UInt64 = 0
    private var inspectorToggleFallback: DispatchWorkItem?
    private var pendingInspectorToggle: (generation: UInt64, collapse: Bool)?
    // KVO tokens invalidated synchronously in `deinit`.
    private nonisolated(unsafe) var collapseObservation: NSKeyValueObservation?
    private nonisolated(unsafe) var inspectorCollapseObservation: NSKeyValueObservation?

    init(content: TabContentView, width: CGFloat, inspector: InspectorController? = nil) {
        configuredWidth = width
        self.inspector = inspector
        self.inspectorWidth = inspector?.preferredWidth ?? InspectorController.defaultWidth
        contentHost = TabContentHostView(frame: content.bounds)
        if let inspector {
            let item = NSSplitViewItem(viewController: inspector)
            item.allowsFullHeightLayout = true
            item.minimumThickness = InspectorController.minWidth
            item.maximumThickness = InspectorController.maxWidth
            item.canCollapse = true
            item.holdingPriority = .defaultLow + 10
            item.isCollapsed = true
            self.inspectorItem = item
        } else {
            self.inspectorItem = nil
        }
        super.init(nibName: nil, bundle: nil)
        let borderless = BorderlessSidebarSplitView()
        borderless.isVertical = true
        borderless.dividerStyle = .thin
        splitView = borderless
        host.view = contentHost
        // A regular split item avoids AppKit's sidebar glass/divider edge while keeping full-height
        // layout under the titlebar, collapse animation, and toolbar tracking via `NSTrackingSeparatorToolbarItem`.
        let side = NSSplitViewItem(viewController: sidebar)
        side.allowsFullHeightLayout = true
        side.minimumThickness = 180
        side.maximumThickness = 480
        side.canCollapse = true
        side.holdingPriority = .defaultLow + 10
        sidebar.preferredWidth = width
        side.isCollapsed = Self.collapsedByDefault
        let main = NSSplitViewItem(viewController: host)
        addSplitViewItem(side)
        addSplitViewItem(main)
        if let inspectorItem {
            addSplitViewItem(inspectorItem)
            inspector?.setVisible(false)
            inspectorCollapseObservation = inspectorItem.observe(\.isCollapsed) { [weak self] _, _ in
                MainActor.assumeIsolated {
                    guard let self, !self.togglingInspector, let item = self.inspectorItem else { return }
                    self.inspector?.setVisible(!item.isCollapsed)
                    self.onInspectorCollapsedChanged?(item.isCollapsed)
                }
            }
        }
        setContent(content)
        // Also follows divider gestures and the state copied when switching tabs/workspaces.
        collapseObservation = side.observe(\.isCollapsed) { [weak self] _, _ in
            MainActor.assumeIsolated {
                self?.syncSidebarToolbar()
                self?.sidebar.syncAgeTimer()
            }
        }
    }

    deinit {
        collapseObservation?.invalidate()
        inspectorCollapseObservation?.invalidate()
    }

    /// Mounts `newContent` into the main split pane, replacing the previous tab's content in place.
    /// Removing the outgoing content from the window hierarchy lets `TerminalView.viewDidMoveToWindow()`
    /// unsubscribe (parking panes in the warm cache), while pre-sizing `newContent` to the settled
    /// host bounds ensures `TerminalView` computes the exact grid size immediately on attach.
    func setContent(_ newContent: TabContentView) {
        let oldContent = mountedContent
        let settled = contentHost.bounds.width > 0 && contentHost.bounds.height > 0
        if oldContent === newContent, newContent.superview === contentHost {
            newContent.isHidden = false
            if settled {
                if newContent.frame != contentHost.bounds {
                    newContent.frame = contentHost.bounds
                }
                newContent.layoutSubtreeIfNeeded()
            } else {
                newContent.needsLayout = true
            }
            return
        }
        if let old = oldContent, old !== newContent {
            old.removeFromSuperview()
        }
        for sub in contentHost.subviews where sub !== newContent {
            sub.removeFromSuperview()
        }
        mountedContent = newContent
        newContent.isHidden = false
        newContent.autoresizingMask = [.width, .height]
        if settled {
            newContent.preMountSafeAreaInsets = contentHost.safeAreaInsets
            newContent.frame = contentHost.bounds
        }
        contentHost.addSubview(newContent)
        newContent.preMountSafeAreaInsets = nil
        newContent.setNotices(Notices.shared.current)
        if settled {
            if newContent.frame != contentHost.bounds {
                newContent.frame = contentHost.bounds
            }
            newContent.layoutSubtreeIfNeeded()
        } else {
            newContent.needsLayout = true
        }
    }

    /// Removes the mounted `TabContentView` from `contentHost` (used when leaving sidebar mode).
    func detachContent() {
        mountedContent?.removeFromSuperview()
        mountedContent = nil
    }

    required init?(coder: NSCoder) {
        fatalError("init(coder:) is not supported")
    }

    override func viewDidAppear() {
        super.viewDidAppear()
        syncSidebarToolbar()
        // NSSplitViewItem has no initial-thickness API; place the divider once.
        if !sidebarCollapsed { placeDivider() }
    }

    private func placeDivider() {
        if let w = sidebar.preferredWidth {
            splitView.setPosition(w, ofDividerAt: 0)
            sidebar.preferredWidth = nil
        }
    }

    /// After a config reload: a new `window.sidebar_width` moves the divider (or, while the
    /// sidebar is collapsed, is where it opens).
    func applyConfiguredWidth(_ width: CGFloat) {
        guard abs(width - configuredWidth) >= 1 else { return }
        configuredWidth = width
        NSObject.cancelPreviousPerformRequests(withTarget: self, selector: #selector(saveWidth), object: nil)
        sidebar.preferredWidth = width
        if !sidebarCollapsed && !togglingSidebar { placeDivider() }
    }

    var sidebarCollapsed: Bool {
        splitViewItems.first?.isCollapsed ?? false
    }

    var isInspectorOpen: Bool {
        guard let inspectorItem else { return false }
        if let pending = pendingInspectorToggle {
            return !pending.collapse
        }
        return !inspectorItem.isCollapsed
    }

    func setInspectorOpen(_ open: Bool, animated: Bool = true) {
        guard let inspectorItem else { return }
        let collapse = !open
        let hadPending = pendingInspectorToggle != nil
        if inspectorItem.isCollapsed == collapse && !hadPending {
            inspector?.setVisible(open)
            return
        }
        inspectorToggleGeneration &+= 1
        let generation = inspectorToggleGeneration
        inspectorToggleFallback?.cancel()
        inspectorToggleFallback = nil
        pendingInspectorToggle = (generation: generation, collapse: collapse)
        togglingInspector = true

        // Sync visibility immediately so opening mounts & loads right away, and closing
        // pauses diff fetches/renders immediately.
        inspector?.setVisible(open)

        let duration = animated ? Motion.duration(Motion.standard) : 0
        if duration == 0 {
            if hadPending {
                inspectorItem.isCollapsed = !collapse
            }
            inspectorItem.isCollapsed = collapse
            completeInspectorToggle(generation: generation, stalled: false)
            return
        }
        let fallback = DispatchWorkItem { [weak self] in
            MainActor.assumeIsolated {
                self?.completeInspectorToggle(generation: generation, stalled: true)
            }
        }
        inspectorToggleFallback = fallback
        DispatchQueue.main.asyncAfter(deadline: .now() + duration + 0.15, execute: fallback)
        NSAnimationContext.runAnimationGroup({ ctx in
            ctx.duration = duration
            ctx.timingFunction = Motion.timingFunction
            inspectorItem.animator().isCollapsed = collapse
        }, completionHandler: { [weak self] in
            MainActor.assumeIsolated {
                self?.completeInspectorToggle(generation: generation, stalled: false)
            }
        })
    }

    private func completeInspectorToggle(generation: UInt64, stalled: Bool) {
        guard let pending = pendingInspectorToggle, pending.generation == generation else { return }
        pendingInspectorToggle = nil
        inspectorToggleFallback?.cancel()
        inspectorToggleFallback = nil
        if stalled, let inspectorItem {
            inspectorItem.isCollapsed = !pending.collapse
            inspectorItem.isCollapsed = pending.collapse
        }
        if !pending.collapse { placeInspectorDivider() }
        togglingInspector = false
        if let inspectorItem {
            inspector?.setVisible(!inspectorItem.isCollapsed)
        }
        view.layoutSubtreeIfNeeded()
    }

    func toggleInspectorAnimated() {
        setInspectorOpen(!isInspectorOpen, animated: true)
    }

    private func placeInspectorDivider() {
        guard splitViewItems.count >= 3 else { return }
        let targetWidth = InspectorController.clampWidth(inspector?.preferredWidth ?? inspectorWidth)
        inspectorWidth = targetWidth
        let total = splitView.bounds.width
        guard total > targetWidth + 240 else { return }
        splitView.setPosition(total - targetWidth, ofDividerAt: 1)
    }

    private func syncSidebarToolbar() {
        guard !togglingSidebar else { return }
        (view.window as? TerminalWindow)?.sidebarCollapsed = sidebarCollapsed
    }

    /// Before this window is shown in place of `other`'s (a new tab, a workspace switch): the
    /// sidebar as open, as wide and as far scrolled as there, its rows built, so the swap changes
    /// nothing in it but the selection.
    func match(_ other: TabSplitViewController?) {
        if let other {
            splitViewItems.first?.isCollapsed = other.sidebarCollapsed
            view.layoutSubtreeIfNeeded()
            // A sidebar not laid out yet (a window restored a moment ago) has no width to copy.
            let width = other.sidebar.view.frame.width
            if !other.sidebarCollapsed, width >= splitViewItems[0].minimumThickness {
                splitView.setPosition(width, ofDividerAt: 0)
                sidebar.preferredWidth = nil
            }
        }
        sidebar.reload()
        view.layoutSubtreeIfNeeded()
        if let other { sidebar.scrollOffset = other.sidebar.scrollOffset }
    }

    func toggleSidebarAnimated() {
        guard !togglingSidebar, let side = splitViewItems.first else { return }
        let collapse = !side.isCollapsed
        Self.collapsedByDefault = collapse
        let panes = mountedContent?.holdGridsForSidebar() ?? []
        sidebar.holdReloads = true
        togglingSidebar = true
        toggleGeneration &+= 1
        let generation = toggleGeneration
        toggleFallback?.cancel()
        toggleFallback = nil
        pendingToggle = (generation: generation, collapse: collapse, panes: panes)
        NSObject.cancelPreviousPerformRequests(withTarget: self, selector: #selector(saveWidth), object: nil)
        // Remove the far-edge button before closing. When opening, restore it only once the
        // sidebar has room for it, so it never flashes into the overflow menu mid-animation.
        if collapse { (view.window as? TerminalWindow)?.sidebarCollapsed = true }
        let duration = Motion.duration(Motion.standard)
        if duration == 0 {
            side.isCollapsed = collapse
            completeSidebarToggle(generation: generation, stalled: false)
            return
        }
        // Guard against AppKit's split-collapse NSAnimation stalling without invoking its
        // completionHandler when no display refresh ticks (display sleep, headless/virtual
        // display, or offscreen window), which would otherwise leave `togglingSidebar`,
        // `sidebar.holdReloads`, and every pane's `holdGridSize` stuck indefinitely.
        let fallback = DispatchWorkItem { [weak self] in
            MainActor.assumeIsolated {
                self?.completeSidebarToggle(generation: generation, stalled: true)
            }
        }
        toggleFallback = fallback
        DispatchQueue.main.asyncAfter(deadline: .now() + duration + 0.15, execute: fallback)
        NSAnimationContext.runAnimationGroup({ ctx in
            ctx.duration = duration
            ctx.timingFunction = Motion.timingFunction
            side.animator().isCollapsed = collapse
        }, completionHandler: { [weak self] in
            MainActor.assumeIsolated {
                self?.completeSidebarToggle(generation: generation, stalled: false)
            }
        })
    }

    private func completeSidebarToggle(generation: UInt64, stalled: Bool) {
        guard let pending = pendingToggle, pending.generation == generation else { return }
        pendingToggle = nil
        toggleFallback?.cancel()
        toggleFallback = nil
        if stalled, let side = splitViewItems.first {
            // Toggling while `togglingSidebar` is still true cancels AppKit's stalled
            // split animation and snaps the divider without intermediate toolbar flicker.
            side.isCollapsed = !pending.collapse
            side.isCollapsed = pending.collapse
        }
        if !pending.collapse { placeDivider() }
        togglingSidebar = false
        syncSidebarToolbar()
        view.layoutSubtreeIfNeeded()
        sidebar.holdReloads = false
        sidebar.syncAgeTimer()
        pending.panes.forEach { $0.holdGridSize = false }
    }

    /// Do not save intermediate widths while the sidebar changes state.
    private var togglingSidebar = false
    private var toggleGeneration: UInt64 = 0
    private var toggleFallback: DispatchWorkItem?
    private var pendingToggle: (generation: UInt64, collapse: Bool, panes: [TerminalView])?

    /// Remember the width the user dragged the sidebar to (in config.toml, debounced).
    override func splitViewDidResizeSubviews(_ notification: Notification) {
        super.splitViewDidResizeSubviews(notification)
        if let inspectorItem,
           !togglingInspector,
           !inspectorItem.isCollapsed,
           view.window?.inLiveResize != true {
            let iw = inspectorItem.viewController.view.frame.width
            if iw >= InspectorController.minWidth && iw <= InspectorController.maxWidth {
                inspectorWidth = iw
                inspector?.preferredWidth = iw
            }
        }
        guard sidebar.preferredWidth == nil, !togglingSidebar, !sidebarCollapsed, view.window?.inLiveResize == false,
              let w = splitViewItems.first?.viewController.view.frame.width, w >= 180 else { return }
        NSObject.cancelPreviousPerformRequests(withTarget: self, selector: #selector(saveWidth), object: nil)
        pendingWidth = w
        perform(#selector(saveWidth), with: nil, afterDelay: 1.0)
    }

    private var pendingWidth: CGFloat = 0

    @objc private func saveWidth() {
        let w = (pendingWidth).rounded()
        guard abs(w - SessionManager.shared.config.sidebarWidth) >= 1 else { return }
        configuredWidth = w
        _ = Core.shared.request(object: ["SetSetting": ["key": "window.sidebar_width", "value": String(format: "%.1f", w)]])
    }
}

/// A group's heading in the tab list. Its label starts where the workspace title above it does,
/// wherever the outline places the row.
@MainActor
final class SidebarHeadingView: NSView {
    static let height: CGFloat = 22
    /// A host's header, in the list by host.
    static let hostHeight: CGFloat = 28
    static let inset: CGFloat = 16
    /// Where a host's name starts after its icon.
    static let hostLabelOffset: CGFloat = 22
    let label: NSTextField
    private var icon: NSImageView?
    /// A host's state while it is not connected.
    private var detail: NSTextField?
    private let globalBadgeStack = PluginBadgeStripView(pillHeight: 15, fontSize: 9.5, maxPillWidth: 80, spacing: 3)
    private let resolvedHost: HostId?
    var widgetStore: PluginWidgetStore {
        didSet {
            observeWidgetStore()
            refreshGlobalBadges()
        }
    }
    private nonisolated(unsafe) var widgetObserver: NSObjectProtocol?

    init(_ title: String, symbol: String? = nil, detail state: String? = nil,
         host: HostId? = nil, widgetStore: PluginWidgetStore = Extensions.shared.widgets) {
        label = NSTextField(labelWithString: title)
        self.widgetStore = widgetStore
        self.resolvedHost = host.flatMap { $0.isEmpty ? nil : $0 }
        super.init(frame: .zero)
        let chrome = SessionManager.shared.config.chrome
        label.lineBreakMode = .byTruncatingTail
        if let symbol {
            label.font = .systemFont(ofSize: NSFont.systemFontSize, weight: .semibold)
            label.textColor = chrome.contentPrimary
            let icon = NSImageView(image: NSImage(systemSymbolName: symbol, accessibilityDescription: nil) ?? NSImage())
            icon.symbolConfiguration = .init(pointSize: 12, weight: .regular)
            icon.contentTintColor = chrome.contentSecondary
            addSubview(icon)
            self.icon = icon
        } else {
            label.font = .systemFont(ofSize: NSFont.smallSystemFontSize, weight: .semibold)
            label.textColor = chrome.contentSecondary
        }
        addSubview(label)
        if let state {
            let d = NSTextField(labelWithString: state)
            d.font = .systemFont(ofSize: NSFont.smallSystemFontSize)
            d.textColor = chrome.contentSecondary
            d.lineBreakMode = .byTruncatingTail
            addSubview(d)
            detail = d
        }
        if resolvedHost != nil {
            addSubview(globalBadgeStack)
            observeWidgetStore()
            refreshGlobalBadges()
        }
        setAccessibilityElement(true)
        setAccessibilityRole(.staticText)
        setAccessibilityLabel([title, state].compactMap { $0 }.joined(separator: ", "))
    }

    deinit {
        if let widgetObserver {
            NotificationCenter.default.removeObserver(widgetObserver)
        }
    }

    private func observeWidgetStore() {
        if let widgetObserver {
            NotificationCenter.default.removeObserver(widgetObserver)
            self.widgetObserver = nil
        }
        guard resolvedHost != nil else { return }
        widgetObserver = NotificationCenter.default.addObserver(
            forName: PluginWidgetStore.didChangeNotification,
            object: widgetStore,
            queue: .main
        ) { [weak self] _ in
            MainActor.assumeIsolated {
                self?.refreshGlobalBadges()
            }
        }
    }

    var globalBadgeTextsForTesting: [String] {
        globalBadgeStack.badgeTexts
    }

    func refreshGlobalBadges() {
        guard let host = resolvedHost else {
            globalBadgeStack.update(badges: [], chrome: SessionManager.shared.config.chrome)
            globalBadgeStack.frame = .zero
            return
        }
        let badges = widgetStore.globalBadges(for: host, target: .sidebar)
        globalBadgeStack.update(badges: badges, chrome: SessionManager.shared.config.chrome)
        if !globalBadgeStack.isHidden {
            globalBadgeStack.frame.size = globalBadgeStack.fittingSize
        } else {
            globalBadgeStack.frame = .zero
        }
        needsLayout = true
    }

    required init?(coder: NSCoder) {
        fatalError("init(coder:) is not supported")
    }

    override func viewDidMoveToSuperview() {
        super.viewDidMoveToSuperview()
        needsLayout = true
    }

    override func viewDidMoveToWindow() {
        super.viewDidMoveToWindow()
        needsLayout = true
    }

    override func setFrameOrigin(_ newOrigin: NSPoint) {
        let changed = newOrigin != frame.origin
        super.setFrameOrigin(newOrigin)
        if changed { needsLayout = true }
    }

    override func layout() {
        var table = superview
        while let v = table, !(v is NSTableView) { table = v.superview }
        let x = table.map { convert(NSPoint.zero, to: $0).x } ?? 0
        var left = max(0, Self.inset - x)
        if let icon {
            let s = icon.intrinsicContentSize
            let width = Self.hostLabelOffset - 5
            icon.frame = NSRect(x: left, y: ((bounds.height - s.height) / 2).rounded(), width: width, height: s.height)
            left += Self.hostLabelOffset
        }
        let size = label.intrinsicContentSize
        var right = bounds.width - 8
        if let detail {
            // The host's state whole when it fits beside the name; else it keeps up to half the
            // row and the name is cut short, so a long name never hides the state.
            let d = detail.cell?.cellSize ?? detail.intrinsicContentSize
            let room = max(0, right - left - 8)
            let w = min(ceil(d.width) + 1, max(room - ceil(size.width), (room / 2).rounded(.down)))
            detail.frame = NSRect(x: right - w, y: ((bounds.height - d.height) / 2).rounded(), width: w, height: d.height)
            right -= w + 8
        }
        if resolvedHost != nil && !globalBadgeStack.isHidden {
            let maxBadgeRoom = max(0, right - left - 44)
            let fitSize = globalBadgeStack.fitWithin(maxWidth: maxBadgeRoom)
            if fitSize.width >= 14 {
                globalBadgeStack.frame = NSRect(
                    x: right - fitSize.width,
                    y: ((bounds.height - fitSize.height) / 2).rounded(),
                    width: fitSize.width,
                    height: fitSize.height
                )
                right -= fitSize.width + 6
            } else {
                globalBadgeStack.frame = .zero
            }
        } else {
            globalBadgeStack.frame = .zero
        }
        label.frame = NSRect(x: left, y: ((bounds.height - size.height) / 2).rounded(),
                             width: max(0, right - left), height: size.height)
        super.layout()
    }
}

/// "New Workspace on <host>" under a connected host without one: a plus and the title, quieter
/// than a tab.
@MainActor
final class NewWorkspaceRowView: NSView {
    static let height: CGFloat = 28
    private let icon = NSImageView()
    private let label: NSTextField
    /// Opens the workspace: VoiceOver's press, as the row is a button to it.
    var press: (() -> Void)?

    init(_ title: String) {
        label = NSTextField(labelWithString: title)
        super.init(frame: .zero)
        let chrome = SessionManager.shared.config.chrome
        icon.image = NSImage(systemSymbolName: "plus", accessibilityDescription: nil)
        icon.symbolConfiguration = .init(pointSize: 11, weight: .medium)
        icon.contentTintColor = chrome.contentSecondary
        label.font = .systemFont(ofSize: NSFont.systemFontSize)
        label.textColor = chrome.contentSecondary
        label.lineBreakMode = .byTruncatingTail
        addSubview(icon)
        addSubview(label)
        setAccessibilityElement(true)
        setAccessibilityRole(.button)
        setAccessibilityLabel(title)
    }

    required init?(coder: NSCoder) {
        fatalError("init(coder:) is not supported")
    }

    override func accessibilityPerformPress() -> Bool {
        guard let press else { return false }
        press()
        return true
    }

    override func viewDidMoveToSuperview() {
        super.viewDidMoveToSuperview()
        needsLayout = true
    }

    override func viewDidMoveToWindow() {
        super.viewDidMoveToWindow()
        needsLayout = true
    }

    override func setFrameOrigin(_ newOrigin: NSPoint) {
        let changed = newOrigin != frame.origin
        super.setFrameOrigin(newOrigin)
        if changed { needsLayout = true }
    }

    override func layout() {
        super.layout()
        var table = superview
        while let v = table, !(v is NSTableView) { table = v.superview }
        let x = table.map { convert(NSPoint.zero, to: $0).x } ?? 0
        let left = max(0, SidebarHeadingView.inset - x)
        let s = icon.intrinsicContentSize
        icon.frame = NSRect(x: left + 2, y: ((bounds.height - s.height) / 2).rounded(), width: s.width, height: s.height)
        let size = label.intrinsicContentSize
        label.frame = NSRect(x: left + 22, y: ((bounds.height - size.height) / 2).rounded(),
                             width: max(0, bounds.width - left - 34), height: size.height)
    }
}

/// The sidebar's outline: Return, Enter or Space opens the selected row, as a click does.
@MainActor
final class SidebarOutlineView: NSOutlineView {
    var activate: (() -> Void)?
    /// Runs right after `super.mouseDown(with:)` completes so post-click responder updates in
    /// `NSTableView` cannot leave focus stranded on the sidebar instead of the active terminal.
    var onMouseDownFinished: (() -> Void)?

    override func mouseDown(with event: NSEvent) {
        super.mouseDown(with: event)
        onMouseDownFinished?()
    }

    override func keyDown(with event: NSEvent) {
        if event.modifierFlags.contains(.command) {
            nextResponder?.keyDown(with: event)
            return
        }
        let keys: Set<UInt16> = [36, 76, 49] // Return, keypad Enter, Space
        if keys.contains(event.keyCode), event.modifierFlags.intersection(.deviceIndependentFlagsMask)
            .subtracting([.numericPad, .function]).isEmpty, selectedRow >= 0, let activate {
            activate()
            return
        }
        super.keyDown(with: event)
    }
}

/// A sidebar row whose selection is a capsule in the chrome's colors, like the tab strip's
/// selected tab. Its table highlights nothing itself (`selectionHighlightStyle = .none`).
@MainActor
final class SidebarRowView: NSTableRowView {
    override var isSelected: Bool {
        didSet { if isSelected != oldValue { needsDisplay = true } }
    }

    private let keyRedraw = KeyWindowRedraw()

    override init(frame frameRect: NSRect) {
        super.init(frame: frameRect)
        // The light themes' shadow falls below the row.
        clipsToBounds = false
    }

    required init?(coder: NSCoder) {
        fatalError("init(coder:) is not supported")
    }

    override func viewDidMoveToWindow() {
        super.viewDidMoveToWindow()
        keyRedraw.track(self) { [weak self] in self?.isSelected == true }
    }

    override func drawBackground(in dirtyRect: NSRect) {
        super.drawBackground(in: dirtyRect)
        guard isSelected else { return }
        SessionManager.shared.config.chrome.drawSelectionPill(in: bounds.insetBy(dx: 10, dy: 1),
                                                              key: window?.isKeyWindow == true)
    }

    override var interiorBackgroundStyle: NSView.BackgroundStyle { .normal }
}

/// Single-line label that optionally fades its trailing edge instead of truncating with an
/// ellipsis when its text overflows the available width.
@MainActor
final class FadingLabelView: NSView {
    static let fadeWidth: CGFloat = 22

    let label = NSTextField(labelWithString: "")
    private let fadeMask: CAGradientLayer = {
        let layer = CAGradientLayer()
        let opaque = CGColor(gray: 0, alpha: 1)
        let clear = CGColor(gray: 0, alpha: 0)
        layer.colors = [opaque, opaque, clear]
        return layer
    }()

    var fadesOverflow = false {
        didSet {
            guard fadesOverflow != oldValue else { return }
            label.lineBreakMode = fadesOverflow ? .byClipping : .byTruncatingTail
            label.cell?.usesSingleLineMode = fadesOverflow
            label.cell?.wraps = false
            label.cell?.isScrollable = false
            updateMask()
        }
    }

    var isFading: Bool { layer?.mask != nil }

    override init(frame frameRect: NSRect) {
        super.init(frame: frameRect)
        wantsLayer = true
        clipsToBounds = true
        label.maximumNumberOfLines = 1
        label.lineBreakMode = .byTruncatingTail
        label.cell?.wraps = false
        label.cell?.isScrollable = false
        label.translatesAutoresizingMaskIntoConstraints = false
        label.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
        setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
        addSubview(label)
        NSLayoutConstraint.activate([
            label.leadingAnchor.constraint(equalTo: leadingAnchor),
            label.trailingAnchor.constraint(equalTo: trailingAnchor),
            label.topAnchor.constraint(equalTo: topAnchor),
            label.bottomAnchor.constraint(equalTo: bottomAnchor),
        ])
    }

    required init?(coder: NSCoder) {
        fatalError("init(coder:) is not supported")
    }

    override func layout() {
        super.layout()
        updateMask()
    }

    func updateMask() {
        guard fadesOverflow, bounds.width > 0 else {
            if layer?.mask != nil { layer?.mask = nil }
            return
        }
        guard label.intrinsicContentSize.width > bounds.width + 0.5 else {
            if layer?.mask != nil { layer?.mask = nil }
            return
        }
        let fade = min(Self.fadeWidth, bounds.width * 0.4)
        let stop = max(0, 1 - fade / bounds.width)
        let rtl = userInterfaceLayoutDirection == .rightToLeft
        CATransaction.begin()
        CATransaction.setDisableActions(true)
        fadeMask.frame = bounds
        fadeMask.startPoint = CGPoint(x: rtl ? 1 : 0, y: 0.5)
        fadeMask.endPoint = CGPoint(x: rtl ? 0 : 1, y: 0.5)
        fadeMask.locations = [0, NSNumber(value: Double(stop)), 1]
        if layer?.mask !== fadeMask { layer?.mask = fadeMask }
        CATransaction.commit()
    }
}

/// One sidebar row: icon tile with a status dot, title over branch/diff (or directory) and the
/// progress bar, working dots and the Cmd+N hint (shown while Command is held). In compact mode
/// (`window.sidebar_compact`), it collapses to a single line with just the icon and fading title.
@MainActor
final class TabRowView: NSTableCellView {
    static let identifier = NSUserInterfaceItemIdentifier("TabRow")
    static let normalHeight: CGFloat = 40
    static let compactHeight: CGFloat = 32
    static let normalIconSize: CGFloat = 20
    static let compactIconSize: CGFloat = 18
    static let normalIconLeading: CGFloat = 6
    static let compactIconLeading: CGFloat = 4
    static let normalTitleSpacing: CGFloat = 8
    static let compactTitleSpacing: CGFloat = 6

    private let icon = NSImageView()
    private let dot = NSView()
    private let muteIcon = NSImageView()
    private let unreadDot = NSView()
    private let working = WorkingDots()
    let titleBox = FadingLabelView()
    private var title: NSTextField { titleBox.label }
    private let subtitle = NSTextField(labelWithString: "")
    private let pluginBadgeStack = PluginBadgeStripView(pillHeight: 15, fontSize: 9.5, maxPillWidth: 72, spacing: 3)
    private let shortcut = NSTextField(labelWithString: "")
    private var trailingDetail: String?
    private var shortcutHint = ""
    private let hold: CommandHold
    var widgetStore: PluginWidgetStore = Extensions.shared.widgets {
        didSet {
            observeWidgetStore()
            refreshPluginBadges()
        }
    }
    private var currentPaneKeys: [PaneKey] = []
    private nonisolated(unsafe) var widgetObserver: NSObjectProtocol?
    private var iconLeading: NSLayoutConstraint!
    private var iconWidth: NSLayoutConstraint!
    private var iconHeight: NSLayoutConstraint!
    private var iconBottom: NSLayoutConstraint!
    private var dotCenterY: NSLayoutConstraint!
    private var muteWidth: NSLayoutConstraint!
    private var muteTrailing: NSLayoutConstraint!
    private var unreadWidth: NSLayoutConstraint!
    private var unreadTrailing: NSLayoutConstraint!
    private var titleLeading: NSLayoutConstraint!
    private var titleEnd: NSLayoutConstraint!
    private var subtitleEnd: NSLayoutConstraint!
    private var pluginBadgeEnd: NSLayoutConstraint!
    private var pluginBadgeZeroWidth: NSLayoutConstraint!
    private var compactWorkingTrailing: NSLayoutConstraint!
    private var normalConstraints: [NSLayoutConstraint] = []
    private var compactConstraints: [NSLayoutConstraint] = []
    private(set) var isCompact = false
    private let progress = ProgressBarView()
    private var a11yTitle = ""
    private var a11ySecondary: String?
    private var a11yStatus: AgentStatus?
    private var a11yUnread = false
    private var a11yMuted = false
    private var a11yProgress: ProgressReport?
    /// Tab rows show the tab's hover card; agent rows (one pane each) don't.
    var showsHoverCard = false
    private weak var controller: TerminalWindowController?
    private weak var tab: TabItem?

    init(hold: CommandHold = .shared) {
        self.hold = hold
        super.init(frame: .zero)
        identifier = Self.identifier
        addTrackingArea(NSTrackingArea(rect: .zero, options: [.mouseEnteredAndExited, .activeInActiveApp, .inVisibleRect],
                                       owner: self))
        icon.imageScaling = .scaleNone
        icon.imageAlignment = .alignBottom
        dot.wantsLayer = true
        dot.layer?.cornerRadius = 4
        dot.layer?.borderWidth = 1.5
        muteIcon.image = NSImage(systemSymbolName: "speaker.slash", accessibilityDescription: "Muted")
        muteIcon.symbolConfiguration = .init(pointSize: 10, weight: .regular)
        muteIcon.isHidden = true
        unreadDot.wantsLayer = true
        unreadDot.layer?.cornerRadius = 3
        unreadDot.isHidden = true
        unreadDot.setAccessibilityIdentifier("TabRowUnreadDot")
        title.font = .systemFont(ofSize: 13)
        subtitle.font = .monospacedDigitSystemFont(ofSize: 11, weight: .regular)
        subtitle.textColor = SessionManager.shared.config.chrome.contentSecondary
        subtitle.lineBreakMode = .byTruncatingMiddle
        subtitle.maximumNumberOfLines = 1
        shortcut.font = .systemFont(ofSize: 11)
        shortcut.textColor = SessionManager.shared.config.chrome.contentTertiary
        progress.isHidden = true
        for v in [icon, dot, titleBox, subtitle, pluginBadgeStack, unreadDot, muteIcon, working, shortcut, progress] {
            v.translatesAutoresizingMaskIntoConstraints = false
            addSubview(v)
        }
        subtitle.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
        pluginBadgeStack.setContentCompressionResistancePriority(.defaultLow + 1, for: .horizontal)
        shortcut.setContentHuggingPriority(.required, for: .horizontal)
        // An empty hint has no width, and the gap goes with it: the branch gets the row back.
        iconLeading = icon.leadingAnchor.constraint(equalTo: leadingAnchor, constant: Self.normalIconLeading)
        iconWidth = icon.widthAnchor.constraint(equalToConstant: Self.normalIconSize)
        iconHeight = icon.heightAnchor.constraint(equalToConstant: 26)
        iconBottom = icon.bottomAnchor.constraint(equalTo: centerYAnchor, constant: 10)
        dotCenterY = dot.centerYAnchor.constraint(equalTo: icon.bottomAnchor, constant: -19)
        muteWidth = muteIcon.widthAnchor.constraint(equalToConstant: 0)
        muteTrailing = muteIcon.trailingAnchor.constraint(equalTo: working.leadingAnchor, constant: 0)
        unreadWidth = unreadDot.widthAnchor.constraint(equalToConstant: 0)
        unreadTrailing = unreadDot.trailingAnchor.constraint(equalTo: muteIcon.leadingAnchor, constant: 0)
        titleLeading = titleBox.leadingAnchor.constraint(equalTo: icon.trailingAnchor, constant: Self.normalTitleSpacing)
        titleEnd = titleBox.trailingAnchor.constraint(lessThanOrEqualTo: unreadDot.leadingAnchor, constant: -6)
        subtitleEnd = subtitle.trailingAnchor.constraint(lessThanOrEqualTo: pluginBadgeStack.leadingAnchor)
        pluginBadgeEnd = pluginBadgeStack.trailingAnchor.constraint(equalTo: shortcut.leadingAnchor)
        pluginBadgeZeroWidth = pluginBadgeStack.widthAnchor.constraint(equalToConstant: 0)
        normalConstraints = [
            titleBox.topAnchor.constraint(equalTo: topAnchor, constant: 4),
            working.trailingAnchor.constraint(equalTo: trailingAnchor, constant: -8),
            working.centerYAnchor.constraint(equalTo: titleBox.centerYAnchor),
            subtitle.leadingAnchor.constraint(equalTo: titleBox.leadingAnchor),
            subtitle.topAnchor.constraint(equalTo: titleBox.bottomAnchor, constant: 1),
            subtitleEnd,
            pluginBadgeStack.centerYAnchor.constraint(equalTo: subtitle.centerYAnchor),
            pluginBadgeEnd,
            pluginBadgeZeroWidth,
            shortcut.firstBaselineAnchor.constraint(equalTo: subtitle.firstBaselineAnchor),
        ]
        compactWorkingTrailing = working.trailingAnchor.constraint(equalTo: shortcut.leadingAnchor)
        compactConstraints = [
            titleBox.centerYAnchor.constraint(equalTo: centerYAnchor),
            compactWorkingTrailing,
            working.centerYAnchor.constraint(equalTo: centerYAnchor),
            shortcut.firstBaselineAnchor.constraint(equalTo: title.firstBaselineAnchor),
        ]
        NSLayoutConstraint.activate([
            iconLeading,
            // Centered on the row, not the title: the status dot on its corner stays inside
            // the selection.
            // The tile's bottom stays put; the panes stacked behind it rise above.
            iconBottom,
            iconWidth,
            iconHeight,
            dot.centerXAnchor.constraint(equalTo: icon.trailingAnchor, constant: -1),
            dotCenterY,
            dot.widthAnchor.constraint(equalToConstant: 8),
            dot.heightAnchor.constraint(equalToConstant: 8),
            muteWidth,
            muteTrailing,
            muteIcon.heightAnchor.constraint(equalToConstant: 12),
            muteIcon.centerYAnchor.constraint(equalTo: working.centerYAnchor),
            unreadWidth,
            unreadTrailing,
            unreadDot.heightAnchor.constraint(equalToConstant: 6),
            unreadDot.centerYAnchor.constraint(equalTo: working.centerYAnchor),
            titleLeading,
            titleEnd,
            shortcut.trailingAnchor.constraint(equalTo: trailingAnchor, constant: -8),
            // Under the title and branch, in the row's bottom padding: the row keeps its height.
            progress.leadingAnchor.constraint(equalTo: titleBox.leadingAnchor),
            progress.trailingAnchor.constraint(equalTo: trailingAnchor, constant: -8),
            progress.bottomAnchor.constraint(equalTo: bottomAnchor, constant: -2),
            progress.heightAnchor.constraint(equalToConstant: ProgressBarView.height),
        ] + normalConstraints)
        NotificationCenter.default.addObserver(self, selector: #selector(commandHeldChanged),
                                               name: CommandHold.changed, object: hold)
        observeWidgetStore()
        setAccessibilityElement(true)
    }

    private func observeWidgetStore() {
        if let widgetObserver {
            NotificationCenter.default.removeObserver(widgetObserver)
            self.widgetObserver = nil
        }
        widgetObserver = NotificationCenter.default.addObserver(
            forName: PluginWidgetStore.didChangeNotification,
            object: widgetStore,
            queue: .main
        ) { [weak self] _ in
            MainActor.assumeIsolated {
                self?.refreshPluginBadges()
            }
        }
    }

    deinit {
        NotificationCenter.default.removeObserver(self)
        if let widgetObserver {
            NotificationCenter.default.removeObserver(widgetObserver)
        }
    }

    private func setCompact(_ compact: Bool) {
        guard compact != isCompact else { return }
        isCompact = compact
        subtitle.isHidden = compact
        titleBox.fadesOverflow = compact
        iconLeading.constant = compact ? Self.compactIconLeading : Self.normalIconLeading
        iconWidth.constant = compact ? Self.compactIconSize : Self.normalIconSize
        iconHeight.constant = compact ? 23 : 26
        iconBottom.constant = compact ? 9 : 10
        dotCenterY.constant = compact ? -17 : -19
        titleLeading.constant = compact ? Self.compactTitleSpacing : Self.normalTitleSpacing
        if compact {
            NSLayoutConstraint.deactivate(normalConstraints)
            NSLayoutConstraint.activate(compactConstraints)
        } else {
            NSLayoutConstraint.deactivate(compactConstraints)
            NSLayoutConstraint.activate(normalConstraints)
            pluginBadgeZeroWidth.isActive = pluginBadgeStack.isHidden
        }
        updateTrailingSpacing()
    }

    private func updateTrailingSpacing() {
        let hasBadge = !muteIcon.isHidden || !unreadDot.isHidden || working.isShown
        muteTrailing.constant = (!muteIcon.isHidden && working.isShown) ? -4 : 0
        unreadTrailing.constant = (!unreadDot.isHidden && (!muteIcon.isHidden || working.isShown)) ? -4 : 0
        if isCompact {
            compactWorkingTrailing.constant = (!working.isShown && (!muteIcon.isHidden || !unreadDot.isHidden)
                && !shortcut.stringValue.isEmpty) ? -4 : 0
            titleEnd.constant = (hasBadge || !shortcut.stringValue.isEmpty) ? -6 : 0
        } else {
            titleEnd.constant = -6
            let hidden = pluginBadgeStack.isHidden
            pluginBadgeZeroWidth.isActive = hidden
            subtitleEnd.constant = (!hidden || !shortcut.stringValue.isEmpty) ? -4 : 0
            pluginBadgeEnd.constant = (!hidden && !shortcut.stringValue.isEmpty) ? -4 : 0
        }
    }

    @objc private func commandHeldChanged() {
        shortcut.stringValue = trailingDetail ?? (hold.held ? shortcutHint : "")
        updateTrailingSpacing()
    }

    /// The Cmd+N hint as shown, empty while hidden.
    var shownShortcut: String { shortcut.stringValue }

    /// Whether the subtitle line is currently hidden (compact mode).
    var isSubtitleHidden: Bool { subtitle.isHidden }

    var pluginBadgeTextsForTesting: [String] { pluginBadgeStack.badgeTexts }
    var isPluginBadgesHiddenForTesting: Bool { pluginBadgeStack.isHidden }
    var subtitleTrailingSpacingForTesting: CGFloat { subtitleEnd.constant }

    required init?(coder: NSCoder) {
        fatalError("init(coder:) is not supported")
    }

    func configure(_ tab: SidebarTab, compact: Bool = false, truncateTail: Bool = false) {
        setCompact(compact)
        controller = tab.controller
        self.tab = tab.tab ?? tab.controller?.selectedTab
        currentPaneKeys = Self.paneKeys(for: tab)
        let chrome = SessionManager.shared.config.chrome
        title.stringValue = tab.title
        // Keep a steady regular weight across selection changes so the raised pill carries the
        // selection cue without shifting title width or truncation.
        title.font = .systemFont(ofSize: 13, weight: .regular)
        title.textColor = chrome.contentPrimary
        shortcut.textColor = chrome.contentTertiary
        if !compact {
            subtitle.lineBreakMode = truncateTail ? .byTruncatingTail : .byTruncatingMiddle
            let todo = (tab.tab ?? tab.controller?.selectedTab).flatMap {
                TodoStore.shared.summary(for: $0.content.paneIds)
            }
            if let branch = tab.branch {
                // Attributed strings don't inherit the field's line break mode: keep one line, and
                // shorten the branch rather than the diff counts.
                let para = NSMutableParagraphStyle()
                para.lineBreakMode = .byTruncatingMiddle
                let base: [NSAttributedString.Key: Any] = [.foregroundColor: chrome.contentSecondary,
                                                          .font: subtitle.font!, .paragraphStyle: para]
                let s = NSMutableAttributedString(string: branch, attributes: base)
                if tab.added > 0 {
                    s.append(NSAttributedString(string: "  +\(tab.added)",
                                                attributes: base.merging([.foregroundColor: chrome.success]) { $1 }))
                }
                if tab.removed > 0 {
                    s.append(NSAttributedString(string: " −\(tab.removed)",
                                                attributes: base.merging([.foregroundColor: chrome.danger]) { $1 }))
                }
                if let todo, todo.total > 0 {
                    let todoColor = todo.isAllDone ? chrome.success : chrome.info
                    s.append(NSAttributedString(string: "  ✓ \(todo.done)/\(todo.total)",
                                                attributes: base.merging([.foregroundColor: todoColor]) { $1 }))
                }
                subtitle.attributedStringValue = s
            } else {
                // The directory, unless the title already says the same.
                let dir = tab.subtitle ?? ""
                let baseText = dir == tab.title || tab.title.hasSuffix(dir) ? "" : dir
                if let todo, todo.total > 0 {
                    let para = NSMutableParagraphStyle()
                    para.lineBreakMode = truncateTail ? .byTruncatingTail : .byTruncatingMiddle
                    let base: [NSAttributedString.Key: Any] = [.foregroundColor: chrome.contentSecondary,
                                                              .font: subtitle.font!, .paragraphStyle: para]
                    let s = NSMutableAttributedString(string: baseText, attributes: base)
                    let todoColor = todo.isAllDone ? chrome.success : chrome.info
                    let prefix = baseText.isEmpty ? "✓ \(todo.done)/\(todo.total)" : "  ✓ \(todo.done)/\(todo.total)"
                    s.append(NSAttributedString(string: prefix,
                                                attributes: base.merging([.foregroundColor: todoColor]) { $1 }))
                    subtitle.attributedStringValue = s
                } else {
                    subtitle.textColor = chrome.contentSecondary
                    subtitle.stringValue = baseText
                }
            }
        }
        let iconSize = compact ? Self.compactIconSize : Self.normalIconSize
        icon.image = tab.icon.tile(size: iconSize, behind: tab.behind, badge: nil)
        // A working agent shows the moving dots; the badge on the tile is for the states that
        // want attention. Idle agents show neither.
        working.isShown = tab.status == .working
        working.color = chrome.contentSecondary
        muteIcon.isHidden = !tab.muted
        muteWidth.constant = tab.muted ? 12 : 0
        muteIcon.contentTintColor = chrome.contentTertiary
        unreadDot.isHidden = !tab.unread
        unreadWidth.constant = tab.unread ? 6 : 0
        unreadDot.layer?.backgroundColor = chrome.accent.cgColor
        trailingDetail = tab.trailingDetail
        shortcutHint = tab.shortcut.map { "⌘\($0)" } ?? ""
        commandHeldChanged()
        dot.isHidden = tab.status == nil || tab.status == .idle || tab.status == .working
        dot.layer?.backgroundColor = tab.status?.color.cgColor
        dot.layer?.borderColor = SessionManager.shared.config.sidebarColor.cgColor
        progress.track = chrome.control
        a11yTitle = tab.title
        if let branch = tab.branch, !branch.isEmpty {
            a11ySecondary = branch
        } else if let sub = tab.subtitle, !sub.isEmpty, sub != tab.title, !tab.title.hasSuffix(sub) {
            a11ySecondary = sub
        } else {
            a11ySecondary = nil
        }
        a11yStatus = tab.status
        a11yUnread = tab.unread
        a11yMuted = tab.muted
        setProgress(tab.progress)
        refreshPluginBadges()
        titleBox.updateMask()
        // The other tabs have their hover card instead.
        if showsHoverCard && !tab.selected {
            toolTip = nil
        } else if compact {
            var lines: [String] = []
            for part in [tab.title, tab.branch, tab.subtitle].compactMap({ $0 }) where !part.isEmpty && !lines.contains(part) {
                lines.append(part)
            }
            toolTip = lines.joined(separator: "\n")
        } else {
            toolTip = [tab.title, tab.subtitle].compactMap { $0 }.joined(separator: "\n")
        }
    }

    /// Sets the bar alone: its fill layer moves, the rest of the row stays as it is. Like the
    /// pane's bar, indeterminate is a still, dimmed full bar.
    func setProgress(_ report: ProgressReport?) {
        progress.report = report
        if progress.isHidden != (report == nil) { progress.isHidden = report == nil }
        a11yProgress = report
        updateAccessibility()
    }

    private func updateAccessibility() {
        var labelParts: [String] = []
        if !a11yTitle.isEmpty {
            labelParts.append(a11yTitle)
        }
        if let secondary = a11ySecondary, !secondary.isEmpty {
            labelParts.append(secondary)
        }
        setAccessibilityLabel(labelParts.isEmpty ? nil : labelParts.joined(separator: ", "))

        var valueParts: [String] = []
        if let status = a11yStatus {
            switch status {
            case .working: valueParts.append("Working")
            case .needsInput: valueParts.append("Needs input")
            case .done: valueParts.append("Done")
            case .error: valueParts.append("Error")
            case .idle: break
            }
        }
        if a11yUnread { valueParts.append("Unread") }
        if a11yMuted { valueParts.append("Muted") }
        if let report = a11yProgress {
            switch report.state {
            case .normal:
                if let percent = report.percent {
                    valueParts.append("Progress \(percent)%")
                } else {
                    valueParts.append("In progress")
                }
            case .indeterminate:
                valueParts.append("In progress")
            case .paused:
                if let percent = report.percent {
                    valueParts.append("Paused \(percent)%")
                } else {
                    valueParts.append("Paused")
                }
            case .error:
                if let percent = report.percent {
                    valueParts.append("Progress error \(percent)%")
                } else {
                    valueParts.append("Progress error")
                }
            }
        }
        setAccessibilityValue(valueParts.isEmpty ? nil : valueParts.joined(separator: ", "))
    }

    func refreshPluginBadges() {
        let chrome = SessionManager.shared.config.chrome
        let badges = isCompact ? [] : widgetStore.sidebarBadges(for: currentPaneKeys)
        pluginBadgeStack.update(badges: badges, chrome: chrome)
        updateTrailingSpacing()
    }

    private static func paneKeys(for tab: SidebarTab) -> [PaneKey] {
        if let pane = tab.pane {
            return [pane]
        }
        if let item = tab.tab ?? tab.controller?.selectedTab {
            var ids = item.content.paneIds
            let focused = item.focusedPane
            if let idx = ids.firstIndex(of: focused), idx != 0 {
                ids.remove(at: idx)
                ids.insert(focused, at: 0)
            }
            return ids
        }
        if let hidden = tab.hidden,
           let ws = SessionManager.shared.workspace(hidden.workspace),
           ws.hiddenTabs.indices.contains(hidden.index)
        {
            let layout = ws.hiddenTabs[hidden.index]
            var ids = layout.panes
            let focused = layout.focusedKey
            if let idx = ids.firstIndex(of: focused), idx != 0 {
                ids.remove(at: idx)
                ids.insert(focused, at: 0)
            }
            return ids
        }
        return []
    }

    override func mouseEntered(with event: NSEvent) {
        if showsHoverCard {
            TabHoverCard.shared.enter(self, tab: tab ?? controller?.selectedTab, edge: .right)
        }
    }

    override func mouseExited(with event: NSEvent) {
        if showsHoverCard { TabHoverCard.shared.exit(self) }
    }

    override func scrollWheel(with event: NSEvent) {
        TabHoverCard.shared.dismiss()
        super.scrollWheel(with: event)
    }
}

/// Whether Command alone has been held a moment, for the sidebar's Cmd+N hints. The delay keeps
/// them from flashing on every Command shortcut.
@MainActor
final class CommandHold {
    static let shared = CommandHold()
    nonisolated static let changed = Notification.Name("ThurmCommandHoldChanged")
    private(set) var held = false {
        didSet { if held != oldValue { NotificationCenter.default.post(name: Self.changed, object: self) } }
    }
    private nonisolated(unsafe) var pending: DispatchWorkItem?
    private nonisolated(unsafe) var eventMonitor: Any?
    private nonisolated(unsafe) var resignObserver: NSObjectProtocol?
    private nonisolated(unsafe) let removeMonitor: (Any) -> Void
    private nonisolated(unsafe) let removeObserver: (NSObjectProtocol) -> Void
    /// Runs the reveal after the delay; tests run it themselves.
    private let schedule: (DispatchWorkItem) -> Void

    private convenience init() {
        self.init(installEventMonitor: true) { DispatchQueue.main.asyncAfter(deadline: .now() + 0.4, execute: $0) }
    }

    init(
        installEventMonitor: Bool = false,
        addMonitor: (NSEvent.EventTypeMask, @escaping (NSEvent) -> NSEvent?) -> Any? = {
            NSEvent.addLocalMonitorForEvents(matching: $0, handler: $1)
        },
        removeMonitor: @escaping (Any) -> Void = { NSEvent.removeMonitor($0) },
        addObserver: (Notification.Name, @escaping @Sendable (Notification) -> Void) -> NSObjectProtocol = { name, handler in
            NotificationCenter.default.addObserver(forName: name, object: nil, queue: nil, using: handler)
        },
        removeObserver: @escaping (NSObjectProtocol) -> Void = { NotificationCenter.default.removeObserver($0) },
        schedule: @escaping (DispatchWorkItem) -> Void
    ) {
        self.removeMonitor = removeMonitor
        self.removeObserver = removeObserver
        self.schedule = schedule
        if installEventMonitor {
            eventMonitor = addMonitor([.flagsChanged, .keyDown]) { [weak self] event in
                MainActor.assumeIsolated { self?.update(event.type, event.modifierFlags) }
                return event
            }
        }
        // Posted on the main thread, so the reset runs there without a hop.
        resignObserver = addObserver(NSApplication.didResignActiveNotification) { [weak self] _ in
            MainActor.assumeIsolated { self?.reset() }
        }
    }

    deinit {
        pending?.cancel()
        if let eventMonitor {
            removeMonitor(eventMonitor)
        }
        if let resignObserver {
            removeObserver(resignObserver)
        }
    }

    func update(_ type: NSEvent.EventType, _ flags: NSEvent.ModifierFlags) {
        let mods = flags.intersection([.command, .option, .control, .shift, .function])
        guard type == .flagsChanged, mods == .command else { return reset() }
        guard pending == nil, !held else { return }
        let work = DispatchWorkItem { [weak self] in
            self?.pending = nil
            self?.held = true
        }
        pending = work
        schedule(work)
    }

    private func reset() {
        pending?.cancel()
        pending = nil
        held = false
    }
}

/// Three dots that pulse in turn while an agent works. The pulse is a Core Animation keyframe on
/// each dot's opacity, so the render server runs it: no timer, no redraw, nothing per frame on
/// the main thread. It runs only while shown in a window, at a capped frame rate, and stands
/// still under reduce motion. Hidden, it takes no width.
@MainActor
final class WorkingDots: NSView {
    static let size: CGFloat = 3.5
    static let gap: CGFloat = 2.5
    /// Space after the last dot, before whatever follows the view.
    static let trailing: CGFloat = 6
    static let period: CFTimeInterval = 1.2
    static let key = "working"

    let dots = (0..<3).map { _ in CALayer() }
    /// Whether to stand still; tests swap in their own answer.
    var reduced: () -> Bool = { Motion.reduced }

    var isShown = false {
        didSet {
            guard isShown != oldValue else { return }
            isHidden = !isShown
            invalidateIntrinsicContentSize()
            update()
        }
    }

    var color: NSColor = .secondaryLabelColor {
        didSet {
            guard color != oldValue else { return }
            CATransaction.begin()
            CATransaction.setDisableActions(true)
            for d in dots { d.backgroundColor = color.cgColor }
            CATransaction.commit()
        }
    }

    init() {
        super.init(frame: .zero)
        wantsLayer = true
        isHidden = true
        for d in dots {
            d.cornerRadius = Self.size / 2
            d.backgroundColor = color.cgColor
            layer?.addSublayer(d)
        }
        setContentHuggingPriority(.required, for: .horizontal)
        setContentCompressionResistancePriority(.required, for: .horizontal)
        // Reduce motion switched on or off while a row stays up starts or stops its pulse.
        NSWorkspace.shared.notificationCenter.addObserver(
            self, selector: #selector(displayOptionsChanged),
            name: NSWorkspace.accessibilityDisplayOptionsDidChangeNotification, object: nil)
    }

    deinit {
        NSWorkspace.shared.notificationCenter.removeObserver(self)
    }

    @objc func displayOptionsChanged() {
        update()
    }

    required init?(coder: NSCoder) {
        fatalError("init(coder:) is not supported")
    }

    override var intrinsicContentSize: NSSize {
        guard isShown else { return NSSize(width: 0, height: Self.size) }
        return NSSize(width: 3 * Self.size + 2 * Self.gap + Self.trailing, height: Self.size)
    }

    override func layout() {
        super.layout()
        CATransaction.begin()
        CATransaction.setDisableActions(true)
        let y = (bounds.height - Self.size) / 2
        for (i, d) in dots.enumerated() {
            d.frame = CGRect(x: CGFloat(i) * (Self.size + Self.gap), y: y, width: Self.size, height: Self.size)
        }
        CATransaction.commit()
    }

    override func viewDidMoveToWindow() {
        super.viewDidMoveToWindow()
        update()
    }

    override func viewDidChangeBackingProperties() {
        super.viewDidChangeBackingProperties()
        let scale = window?.backingScaleFactor ?? 2
        for d in dots { d.contentsScale = scale }
    }

    /// Starts the pulse when it should run and isn't, stops it when it shouldn't. A row
    /// reconfigured while its agent works (every retitle) leaves a running pulse alone.
    private func update() {
        let reduced = reduced()
        let run = isShown && window != nil && !reduced
        let running = dots[0].animation(forKey: Self.key) != nil
        guard !(run && running) else { return }
        CATransaction.begin()
        CATransaction.setDisableActions(true)
        defer { CATransaction.commit() }
        guard run else {
            // Still: plainly visible under reduce motion, dim otherwise (hidden or offscreen).
            for d in dots {
                d.removeAnimation(forKey: Self.key)
                d.opacity = reduced ? 0.85 : 0.3
            }
            return
        }
        // One phase for every row, so two working tabs pulse together.
        let now = CACurrentMediaTime()
        let start = now - now.truncatingRemainder(dividingBy: Self.period)
        for (i, d) in dots.enumerated() {
            d.opacity = 0.3
            let pulse = CAKeyframeAnimation(keyPath: "opacity")
            pulse.values = [0.3, 0.85, 0.3, 0.3]
            pulse.keyTimes = [0, 0.25, 0.5, 1]
            pulse.timingFunctions = Array(repeating: CAMediaTimingFunction(name: .easeInEaseOut), count: 3)
            pulse.duration = Self.period
            pulse.repeatCount = .infinity
            pulse.beginTime = d.convertTime(start + Double(i) * Self.period / 6, from: nil)
            pulse.fillMode = .backwards
            pulse.isRemovedOnCompletion = false
            pulse.preferredFrameRateRange = CAFrameRateRange(minimum: 10, maximum: 30, preferred: 30)
            d.add(pulse, forKey: Self.key)
        }
    }
}

@MainActor
final class SidebarRootView: NSView {
    var onWindowChange: (() -> Void)?
    var onHierarchyOrVisibilityChange: (() -> Void)?

    override func viewDidMoveToWindow() {
        super.viewDidMoveToWindow()
        onWindowChange?()
        onHierarchyOrVisibilityChange?()
    }

    override func viewDidHide() {
        super.viewDidHide()
        onHierarchyOrVisibilityChange?()
    }

    override func viewDidUnhide() {
        super.viewDidUnhide()
        onHierarchyOrVisibilityChange?()
    }
}
