import AppKit

/// The sidebar's hosts button: list this workspace's tabs as before, every host's tabs under
/// the host, or one host's (`window.sidebar_by_host`, `window.sidebar_host`).
@MainActor
final class SidebarHostsPopover: NSObject, NSPopoverDelegate {
    static let shared = SidebarHostsPopover()

    /// What a row sets: the list by host on or off, and the one host it lists (nil: every host).
    struct Choice: Equatable {
        let byHost: Bool
        let host: HostId?
    }

    struct Row: Equatable {
        let title: String
        let symbol: String
        var detail: String?
        let choice: Choice
        var checked: Bool
    }

    /// The list as it was first ("This Workspace", or "All Workspaces" with that setting on),
    /// then every host, then each host, This Mac first. The current choice is checked; a filter
    /// naming a host that is gone counts as every host.
    static func rows(byHost: Bool, filter: HostId?, allWorkspaces: Bool, hosts: [HostId],
                     symbol: (HostId) -> String = { $0 == localHost ? "laptopcomputer" : RemoteIcon.defaultSymbol },
                     state: (HostId) -> String?) -> [Row] {
        let current = SidebarHosts.effectiveFilter(filter, hosts: hosts)
        var rows = [Row(title: allWorkspaces ? "All Workspaces" : "This Workspace", symbol: "macwindow",
                        choice: Choice(byHost: false, host: filter), checked: !byHost),
                    Row(title: "All Hosts", symbol: "square.stack.3d.up", choice: Choice(byHost: true, host: nil),
                        checked: byHost && current == nil)]
        for h in hosts {
            rows.append(Row(title: SidebarHosts.title(h), symbol: symbol(h),
                            detail: state(h), choice: Choice(byHost: true, host: h), checked: byHost && current == h))
        }
        return rows
    }

    /// A host's state on its row: the sidebar header's ("connecting", "not configured", …), or
    /// "connected"; none for This Mac. Direct hosts carry a `direct ·` badge prefix.
    static func state(_ host: HostId) -> String? {
        guard host != localHost else { return nil }
        let phase = TabSidebarViewController.hostState(host) ?? "connected"
        if Core.shared.isDirectHost(host), phase != "not configured" {
            return "direct \u{00B7} \(phase)"
        }
        return phase
    }

    private var popover: NSPopover?

    func toggle(relativeTo view: NSView) {
        if let p = popover, p.isShown {
            p.performClose(nil)
            return
        }
        let sm = SessionManager.shared
        let config = sm.config
        let hosts = SidebarHosts.hosts(remotes: config.remoteNames, workspaceHosts: sm.workspaces.map(\.host))
        let rows = Self.rows(byHost: config.sidebarByHost, filter: config.sidebarHost,
                             allWorkspaces: config.sidebarAllWorkspaces, hosts: hosts,
                             symbol: { config.hostSymbol(for: $0) }, state: Self.state)
        let p = NSPopover()
        p.behavior = .transient
        p.animates = false
        p.delegate = self
        p.appearance = NSAppearance(named: config.chrome.isDark ? .darkAqua : .aqua)
        let controller = HostsListController(rows: rows, choose: { [weak p] choice in
            p?.performClose(nil)
            SessionManager.shared.setSidebarHosts(byHost: choice.byHost, host: choice.host)
        }, cancel: { [weak p] in
            p?.performClose(nil)
        })
        p.contentViewController = controller
        popover = p
        p.show(relativeTo: view.bounds, of: view, preferredEdge: .minY)
        controller.focusListView()
    }

    func popoverDidClose(_ notification: Notification) {
        popover = nil
    }

    func applyThemeIfOpen() {
        guard let popover, popover.isShown else { return }
        popover.appearance = NSAppearance(named: SessionManager.shared.config.chrome.isDark ? .darkAqua : .aqua)
        (popover.contentViewController as? HostsListController)?.applyTheme()
    }

    var activeListControllerForTesting: HostsListController? {
        popover?.contentViewController as? HostsListController
    }
}

/// The popover's list: as tall as its rows, but no taller than `maxHeight`, past which it
/// scrolls, so every host stays within reach however many there are.
@MainActor
final class HostsListController: NSViewController {
    private let rows: [SidebarHostsPopover.Row]
    private let choose: (SidebarHostsPopover.Choice) -> Void
    private let cancel: (() -> Void)?
    private let maxHeight: CGFloat
    private var rowViews: [HostChoiceRow] = []
    private(set) var focusedIndex: Int = -1

    /// Most of the screen's height, leaving room for the window's top above the popover.
    static var screenMaxHeight: CGFloat {
        ((NSScreen.main?.visibleFrame.height ?? 800) * 0.6).rounded(.down)
    }

    init(rows: [SidebarHostsPopover.Row], maxHeight: CGFloat = HostsListController.screenMaxHeight,
         choose: @escaping (SidebarHostsPopover.Choice) -> Void,
         cancel: (() -> Void)? = nil) {
        self.rows = rows
        self.choose = choose
        self.cancel = cancel
        self.maxHeight = maxHeight
        super.init(nibName: nil, bundle: nil)
    }

    required init?(coder: NSCoder) {
        fatalError("init(coder:) is not supported")
    }

    var focusedRowIsHighlightedForTesting: Bool {
        rowViews.indices.contains(focusedIndex) && rowViews[focusedIndex].isFocused
    }

    var focusedRowViewForTesting: NSView? {
        rowViews.indices.contains(focusedIndex) ? rowViews[focusedIndex] : nil
    }

    func scrollFocusedRowToVisible() {
        guard rowViews.indices.contains(focusedIndex) else { return }
        view.layoutSubtreeIfNeeded()
        let target = rowViews[focusedIndex]
        target.scrollToVisible(target.bounds)
    }

    func focusListView() {
        scrollFocusedRowToVisible()
        view.window?.makeFirstResponder(view)
    }

    var firstRowTitleFontForTesting: NSFont? {
        rowViews.first?.titleLabel.font
    }

    func applyTheme() {
        for row in rowViews { row.applyTheme() }
    }

    override func viewDidAppear() {
        super.viewDidAppear()
        focusListView()
    }

    override func loadView() {
        let stack = NSStackView()
        stack.orientation = .vertical
        stack.alignment = .leading
        stack.spacing = 0
        stack.edgeInsets = NSEdgeInsets(top: 6, left: 6, bottom: 6, right: 6)
        rowViews = []
        for (i, row) in rows.enumerated() {
            let v = HostChoiceRow(row, action: { [weak self] in
                self?.choose(row.choice)
            }, onHover: { [weak self] hovering in
                guard hovering else { return }
                self?.setFocusedIndex(i, announce: false)
            })
            rowViews.append(v)
            stack.addArrangedSubview(v)
            v.widthAnchor.constraint(equalToConstant: 236).isActive = true
            if i == 0 {
                let line = NSBox()
                line.boxType = .separator
                stack.addArrangedSubview(line)
                stack.setCustomSpacing(4, after: v)
                stack.setCustomSpacing(4, after: line)
                line.widthAnchor.constraint(equalToConstant: 236).isActive = true
            }
        }
        let size = stack.fittingSize
        let scroll = HostsListScrollView(frame: NSRect(x: 0, y: 0, width: size.width, height: min(size.height, maxHeight)))
        scroll.drawsBackground = false
        scroll.hasVerticalScroller = true
        scroll.autohidesScrollers = true
        scroll.onKeyDown = { [weak self] event in
            self?.handleKeyEvent(event) ?? false
        }
        scroll.onCancel = { [weak self] in
            self?.performCancel()
        }
        scroll.focusedAccessibilityRow = { [weak self] in
            guard let self, self.rowViews.indices.contains(self.focusedIndex) else { return nil }
            return self.rowViews[self.focusedIndex]
        }
        // Flipped, so the list opens at its first row.
        let list = TopDownView(frame: NSRect(origin: .zero, size: size))
        stack.frame = list.bounds
        stack.autoresizingMask = [.width, .height]
        list.addSubview(stack)
        scroll.documentView = list
        view = scroll
        preferredContentSize = scroll.frame.size
        if !rows.isEmpty {
            let initial = rows.firstIndex(where: \.checked) ?? 0
            setFocusedIndex(initial, announce: false, scrollToRow: false)
        }
    }

    func setFocusedIndex(_ index: Int, announce: Bool, scrollToRow: Bool = true) {
        guard !rowViews.isEmpty else {
            focusedIndex = -1
            return
        }
        let clamped = max(0, min(rowViews.count - 1, index))
        let changed = clamped != focusedIndex
        focusedIndex = clamped
        for (i, rowView) in rowViews.enumerated() {
            rowView.isFocused = (i == clamped)
        }
        let target = rowViews[clamped]
        if scrollToRow {
            target.scrollToVisible(target.bounds)
        }
        if announce && changed {
            NSAccessibility.post(element: target, notification: .focusedUIElementChanged)
        }
    }

    func moveSelection(delta: Int) {
        guard !rowViews.isEmpty else { return }
        let base = focusedIndex >= 0 ? focusedIndex : 0
        setFocusedIndex(base + delta, announce: true)
    }

    func activateFocusedRow() {
        guard rows.indices.contains(focusedIndex) else { return }
        choose(rows[focusedIndex].choice)
    }

    private func performCancel() {
        if let cancel {
            cancel()
        } else {
            view.window?.performClose(nil)
        }
    }

    @discardableResult
    func handleKeyEvent(_ event: NSEvent) -> Bool {
        guard event.modifierFlags.intersection([.command, .control, .option]).isEmpty else {
            return false
        }
        switch event.keyCode {
        case 125: // Down Arrow
            moveSelection(delta: 1)
            return true
        case 126: // Up Arrow
            moveSelection(delta: -1)
            return true
        case 115: // Home
            setFocusedIndex(0, announce: true)
            return true
        case 119: // End
            setFocusedIndex(rowViews.count - 1, announce: true)
            return true
        case 36, 76, 49: // Return, Keypad Enter, Space
            activateFocusedRow()
            return true
        case 53: // Escape
            performCancel()
            return true
        default:
            return false
        }
    }
}

@MainActor
private final class HostsListScrollView: NSScrollView {
    var onKeyDown: ((NSEvent) -> Bool)?
    var onCancel: (() -> Void)?
    var focusedAccessibilityRow: (() -> NSView?)?

    override var acceptsFirstResponder: Bool { true }

    override func keyDown(with event: NSEvent) {
        if onKeyDown?(event) == true { return }
        super.keyDown(with: event)
    }

    override func cancelOperation(_ sender: Any?) {
        onCancel?()
    }

    override func accessibilityPerformCancel() -> Bool {
        onCancel?()
        return true
    }

    override var accessibilityFocusedUIElement: Any? {
        if Thread.isMainThread, let row: NSView = MainActor.assumeIsolated({ focusedAccessibilityRow?() }) {
            return row
        }
        return super.accessibilityFocusedUIElement
    }
}

@MainActor
private final class TopDownView: NSView {
    override var isFlipped: Bool { true }
}

/// One choice: icon, title, the host's state, and a checkmark on the current one.
@MainActor
private final class HostChoiceRow: NSView {
    static let height: CGFloat = 26
    private let action: () -> Void
    private let onHover: (Bool) -> Void
    private let row: SidebarHostsPopover.Row
    private let checkView: NSImageView
    private let iconView: NSImageView
    let titleLabel: NSTextField
    let detailLabel: NSTextField
    private var hovered = false {
        didSet { if hovered != oldValue { needsDisplay = true } }
    }
    var isFocused = false {
        didSet { if isFocused != oldValue { needsDisplay = true } }
    }

    init(_ row: SidebarHostsPopover.Row, action: @escaping () -> Void, onHover: @escaping (Bool) -> Void = { _ in }) {
        self.row = row
        self.action = action
        self.onHover = onHover
        let check = NSImageView(image: NSImage(systemSymbolName: "checkmark", accessibilityDescription: nil) ?? NSImage())
        let icon = NSImageView(image: NSImage(systemSymbolName: row.symbol, accessibilityDescription: nil) ?? NSImage())
        let title = NSTextField(labelWithString: row.title)
        let detail = NSTextField(labelWithString: row.detail ?? "")
        self.checkView = check
        self.iconView = icon
        self.titleLabel = title
        self.detailLabel = detail
        super.init(frame: .zero)
        translatesAutoresizingMaskIntoConstraints = false
        heightAnchor.constraint(equalToConstant: Self.height).isActive = true
        check.symbolConfiguration = .init(pointSize: 11, weight: .semibold)
        check.isHidden = !row.checked
        check.setAccessibilityElement(false)
        icon.symbolConfiguration = .init(pointSize: 13, weight: .regular)
        icon.setAccessibilityElement(false)
        title.lineBreakMode = .byTruncatingTail
        title.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
        title.setAccessibilityElement(false)
        detail.lineBreakMode = .byTruncatingTail
        detail.setAccessibilityElement(false)
        applyTheme()
        for v in [check, icon, title, detail] as [NSView] {
            v.translatesAutoresizingMaskIntoConstraints = false
            addSubview(v)
        }
        NSLayoutConstraint.activate([
            check.leadingAnchor.constraint(equalTo: leadingAnchor, constant: 8),
            check.centerYAnchor.constraint(equalTo: centerYAnchor),
            check.widthAnchor.constraint(equalToConstant: 14),
            icon.leadingAnchor.constraint(equalTo: check.trailingAnchor, constant: 6),
            icon.centerYAnchor.constraint(equalTo: centerYAnchor),
            icon.widthAnchor.constraint(equalToConstant: 20),
            title.leadingAnchor.constraint(equalTo: icon.trailingAnchor, constant: 6),
            title.centerYAnchor.constraint(equalTo: centerYAnchor),
            detail.leadingAnchor.constraint(greaterThanOrEqualTo: title.trailingAnchor, constant: 8),
            detail.trailingAnchor.constraint(equalTo: trailingAnchor, constant: -10),
            detail.centerYAnchor.constraint(equalTo: centerYAnchor),
        ])
        addTrackingArea(NSTrackingArea(rect: .zero, options: [.mouseEnteredAndExited, .activeAlways, .inVisibleRect],
                                       owner: self, userInfo: nil))
        setAccessibilityElement(true)
        setAccessibilityRole(.button)
        setAccessibilityLabel([row.title, row.detail].compactMap { $0 }.joined(separator: ", "))
        setAccessibilitySelected(row.checked)
    }

    required init?(coder: NSCoder) {
        fatalError("init(coder:) is not supported")
    }

    func applyTheme() {
        let chrome = SessionManager.shared.config.chrome
        let prefs = DisplayAccessibilityPreferences.current
        checkView.contentTintColor = chrome.contentPrimary
        iconView.contentTintColor = chrome.contentSecondary
        titleLabel.font = prefs.systemFont(ofSize: NSFont.systemFontSize)
        titleLabel.textColor = chrome.contentPrimary
        detailLabel.font = prefs.systemFont(ofSize: NSFont.smallSystemFontSize)
        detailLabel.textColor = chrome.contentSecondary
        needsDisplay = true
    }

    override func draw(_ dirtyRect: NSRect) {
        guard hovered || isFocused else { return }
        let chrome = SessionManager.shared.config.chrome
        let path = NSBezierPath(roundedRect: bounds, xRadius: 6, yRadius: 6)
        chrome.controlSelected.setFill()
        path.fill()
        if isFocused {
            let ring = NSBezierPath(roundedRect: bounds.insetBy(dx: 0.75, dy: 0.75), xRadius: 5.5, yRadius: 5.5)
            chrome.accentRing.setStroke()
            ring.lineWidth = DisplayAccessibilityPreferences.current.increaseContrast ? 1.5 : 1.0
            ring.stroke()
        }
    }

    override func mouseDown(with event: NSEvent) {}
    override func mouseEntered(with event: NSEvent) {
        hovered = true
        onHover(true)
    }
    override func mouseExited(with event: NSEvent) {
        hovered = false
        onHover(false)
    }
    override func mouseUp(with event: NSEvent) {
        if bounds.contains(convert(event.locationInWindow, from: nil)) { action() }
    }

    override func accessibilityPerformPress() -> Bool {
        action()
        return true
    }
}
