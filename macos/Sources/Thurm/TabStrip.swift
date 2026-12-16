import AppKit

/// Horizontal tabs (`window.tab_style = "native"`): a strip in the titlebar row in place of
/// AppKit's tab bar. The workspace on the left, then the window's tabs as pills in a track (icon
/// tile, title, close on hover), the command palette and New Tab on the right. The tabs are
/// still the window's native tab group, so Cmd+1…9, the Window menu and restoring work as before.
@MainActor
final class TabStrip: NSView {
    weak var controller: TerminalWindowController?

    private let workspace = WorkspaceBlock()
    private let track = TabTrack()
    private let palette = TabStrip.button("command", label: "Command Palette", tip: "Command Palette (⇧⌘P)",
                                          #selector(AppDelegate.showCommandPalette(_:)))
    private let newTab = TabStrip.button("plus", label: "New Tab", tip: "New Tab (⌘T)",
                                         #selector(AppDelegate.newTab(_:)))

    var workspaceBlockForTesting: WorkspaceBlock { workspace }
    var tabTrackForTesting: TabTrack { track }
    var paletteButtonForTesting: TabStripIconButton { palette }
    var newTabButtonForTesting: TabStripIconButton { newTab }

    var isDraggingTab: Bool { track.isDragging }
    var onDragStateChanged: ((Bool) -> Void)?

    static let height: CGFloat = 32

    init() {
        super.init(frame: .zero)
        track.onDragStateChanged = { [weak self] dragging in
            self?.onDragStateChanged?(dragging)
        }
        for v in [workspace, track, palette, newTab] as [NSView] {
            addSubview(v)
        }
    }

    required init?(coder: NSCoder) {
        fatalError("init(coder:) is not supported")
    }

    override var isFlipped: Bool { true }
    /// Empty space drags the window, and a double-click there zooms it, as in a titlebar.
    override var mouseDownCanMoveWindow: Bool { true }

    private static func button(_ symbol: String, label: String, tip: String, _ action: Selector) -> TabStripIconButton {
        let b = TabStripIconButton(symbol: symbol, accessibilityLabel: label, toolTip: tip, target: nil, action: action)
        return b
    }

    override func layout() {
        super.layout()
        let h = bounds.height
        let button: CGFloat = 28
        newTab.frame = NSRect(x: bounds.maxX - button, y: (h - button) / 2, width: button, height: button)
        palette.frame = newTab.frame.offsetBy(dx: -button - 4, dy: 0)
        // The buttons keep their room; the workspace takes at most a third of the rest, shows
        // just its icon when that is tight, and gives way to the tabs when there is no room.
        let room = max(0, palette.frame.minX - 12)
        workspace.compact = room < 360
        let ws = workspace.fittingSize
        let width = room < 160 ? 0 : workspace.compact ? 28 : min(ws.width, 180, room / 3)
        workspace.isHidden = width == 0
        workspace.frame = NSRect(x: 0, y: (h - ws.height) / 2, width: width, height: ws.height)
        let left = width > 0 ? width + 14 : 0
        track.frame = NSRect(x: left, y: 0, width: max(0, room - left), height: h)
    }

    /// Re-reads the window's tabs, the workspace and the theme.
    func reload() {
        guard let controller, let window = controller.window else { return }
        let sm = SessionManager.shared
        let fg = colorFromRGB(sm.config.theme.foreground)
        let iconAlpha: CGFloat = DisplayAccessibilityPreferences.current.increaseContrast ? 0.85 : 0.6
        for b in [palette, newTab] { b.contentTintColor = fg.withAlphaComponent(iconAlpha) }
        workspace.update(name: sm.workspace(controller.workspaceID)?.name ?? "Workspace",
                         host: controller.host, fg: fg)
        let selected = window.tabGroup?.selectedWindow ?? window
        let panes = sm.panes
        track.tabs = controller.orderedTabs.compactMap { w in
            guard let c = w.windowController as? TerminalWindowController, !c.isClosed else { return nil }
            let info = panes[c.focusedPane]
            let status = Self.status(c.content.paneIds, info: panes, config: sm.config)
            let base = c.titleOverride ?? info?.displayTitle ?? "Thurm"
            return TabTrack.Tab(window: w,
                                title: c.host == localHost ? base : "\(c.host) · \(base)",
                                icon: PaneIcon(info),
                                behind: PaneIcon.behind(c),
                                status: status,
                                selected: w === selected,
                                muted: c.muted,
                                unread: c.unread)
        }
        needsLayout = true
    }

    /// The status a tab pill shows: the most urgent of its panes' agents whose notification state
    /// enables `tabIndicator`.
    static func status(_ panes: [PaneKey], info: [PaneKey: PaneInfo], config: AppConfig) -> AgentStatus? {
        var status: AgentStatus?
        for id in panes {
            if let pane = info[id], let a = pane.agent, config.notice(for: pane).tabIndicator,
               status == nil || a.status.urgency > status!.urgency {
                status = a.status
            }
        }
        return status
    }
}

/// Borderless icon button in `TabStrip` with a subtle rounded hover/press highlight and
/// explicit accessibility label.
@MainActor
final class TabStripIconButton: NSButton {
    private(set) var isHovered = false {
        didSet { if isHovered != oldValue { needsDisplay = true } }
    }

    init(symbol: String, accessibilityLabel: String, toolTip: String,
         pointSize: CGFloat = 14, weight: NSFont.Weight = .regular,
         target: AnyObject?, action: Selector?) {
        super.init(frame: .zero)
        image = NSImage(systemSymbolName: symbol, accessibilityDescription: nil)
        isBordered = false
        symbolConfiguration = .init(pointSize: pointSize, weight: weight)
        self.toolTip = toolTip
        self.target = target
        self.action = action
        setAccessibilityLabel(accessibilityLabel)
        addTrackingArea(NSTrackingArea(rect: .zero, options: [.mouseEnteredAndExited, .activeAlways, .inVisibleRect],
                                       owner: self))
    }

    required init?(coder: NSCoder) {
        fatalError("init(coder:) is not supported")
    }

    override var mouseDownCanMoveWindow: Bool { false }

    override func draw(_ dirtyRect: NSRect) {
        let chrome = SessionManager.shared.config.chrome
        if isHighlighted {
            chrome.controlPressed.setFill()
            NSBezierPath(roundedRect: bounds.insetBy(dx: 1, dy: 1), xRadius: 6, yRadius: 6).fill()
        } else if isHovered {
            chrome.controlHover.setFill()
            let rect = bounds.insetBy(dx: 1, dy: 1)
            let path = NSBezierPath(roundedRect: rect, xRadius: 6, yRadius: 6)
            path.fill()
            if DisplayAccessibilityPreferences.current.increaseContrast {
                chrome.stroke.setStroke()
                path.lineWidth = chrome.strokeWidth
                path.stroke()
            }
        }
        super.draw(dirtyRect)
    }

    override func mouseEntered(with event: NSEvent) {
        isHovered = true
    }

    override func mouseExited(with event: NSEvent) {
        isHovered = false
    }
}

/// The workspace, as Rex shows the session: an icon over its name and where it runs. Opens the
/// workspace picker.
@MainActor
final class WorkspaceBlock: NSView {
    private let icon = NSImageView()
    private let name = NSTextField(labelWithString: "")
    private let detail = NSTextField(labelWithString: "")
    private var currentSymbol: String?
    private var workspaceTitle = "Workspace"
    private var hostTitle = "This Mac"
    private(set) var isHovered = false {
        didSet { if isHovered != oldValue { needsDisplay = true } }
    }
    var onPressForTesting: (() -> Void)?
    var iconImageForTesting: NSImage? { icon.image }
    var iconViewForTesting: NSImageView { icon }

    init() {
        super.init(frame: .zero)
        icon.symbolConfiguration = .init(pointSize: 15, weight: .regular)
        icon.setAccessibilityElement(false)
        name.setAccessibilityElement(false)
        detail.setAccessibilityElement(false)
        for f in [name, detail] {
            f.lineBreakMode = .byTruncatingTail
            f.maximumNumberOfLines = 1
            f.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
        }
        for v in [icon, name, detail] as [NSView] {
            v.translatesAutoresizingMaskIntoConstraints = false
            addSubview(v)
        }
        NSLayoutConstraint.activate([
            icon.leadingAnchor.constraint(equalTo: leadingAnchor, constant: 4),
            icon.centerYAnchor.constraint(equalTo: centerYAnchor),
            icon.widthAnchor.constraint(equalToConstant: 20),
            name.leadingAnchor.constraint(equalTo: icon.trailingAnchor, constant: 8),
            name.topAnchor.constraint(equalTo: topAnchor),
            name.trailingAnchor.constraint(lessThanOrEqualTo: trailingAnchor, constant: -4),
            detail.leadingAnchor.constraint(equalTo: name.leadingAnchor),
            detail.topAnchor.constraint(equalTo: name.bottomAnchor, constant: -1),
            detail.trailingAnchor.constraint(lessThanOrEqualTo: trailingAnchor, constant: -4),
            detail.bottomAnchor.constraint(equalTo: bottomAnchor),
        ])
        addTrackingArea(NSTrackingArea(rect: .zero, options: [.mouseEnteredAndExited, .activeAlways, .inVisibleRect],
                                       owner: self))
        toolTip = "Workspaces"
        applyTypography()
        syncAccessibilityLabel()
    }

    required init?(coder: NSCoder) {
        fatalError("init(coder:) is not supported")
    }

    /// Just the icon, when the strip is short of room.
    var compact = false {
        didSet {
            name.isHidden = compact
            detail.isHidden = compact
        }
    }

    private func applyTypography() {
        let prefs = DisplayAccessibilityPreferences.current
        name.font = prefs.systemFont(ofSize: 13, weight: .semibold)
        detail.font = prefs.systemFont(ofSize: 11, weight: .regular)
    }

    private func syncAccessibilityLabel() {
        let label = hostTitle.isEmpty ? "Workspace: \(workspaceTitle)" : "Workspace: \(workspaceTitle), \(hostTitle)"
        setAccessibilityLabel(label)
    }

    func update(name text: String, host: HostId, fg: NSColor) {
        let remote = host != localHost
        let symbol = SessionManager.shared.config.hostSymbol(for: host)
        if currentSymbol != symbol {
            currentSymbol = symbol
            icon.image = NSImage(systemSymbolName: symbol, accessibilityDescription: nil)
        }
        icon.contentTintColor = fg.withAlphaComponent(DisplayAccessibilityPreferences.current.increaseContrast ? 0.85 : 0.55)
        workspaceTitle = text
        if name.stringValue != text { name.stringValue = text }
        let where_ = remote ? host : "This Mac"
        hostTitle = where_
        if detail.stringValue != where_ { detail.stringValue = where_ }
        applyTypography()
        name.textColor = fg.withAlphaComponent(0.92)
        detail.textColor = fg.withAlphaComponent(DisplayAccessibilityPreferences.current.increaseContrast ? 0.78 : 0.5)
        syncAccessibilityLabel()
    }

    private func performPress() {
        if let onPressForTesting {
            onPressForTesting()
            return
        }
        WorkspacePicker.shared.toggle(relativeTo: self)
    }

    override var mouseDownCanMoveWindow: Bool { false }
    override var acceptsFirstResponder: Bool { true }
    override var focusRingMaskBounds: NSRect { bounds }

    override func drawFocusRingMask() {
        NSBezierPath(roundedRect: bounds, xRadius: 6, yRadius: 6).fill()
    }

    override func becomeFirstResponder() -> Bool {
        needsDisplay = true
        return true
    }

    override func resignFirstResponder() -> Bool {
        needsDisplay = true
        return true
    }

    override func draw(_ dirtyRect: NSRect) {
        guard isHovered else { return }
        let chrome = SessionManager.shared.config.chrome
        let path = NSBezierPath(roundedRect: bounds, xRadius: 6, yRadius: 6)
        chrome.controlHover.setFill()
        path.fill()
        if DisplayAccessibilityPreferences.current.increaseContrast {
            chrome.stroke.setStroke()
            path.lineWidth = chrome.strokeWidth
            path.stroke()
        }
    }

    override func mouseEntered(with event: NSEvent) {
        isHovered = true
    }

    override func mouseExited(with event: NSEvent) {
        isHovered = false
    }

    override func mouseDown(with event: NSEvent) {
        performPress()
    }

    override func keyDown(with event: NSEvent) {
        if event.modifierFlags.intersection([.command, .control, .option]).isEmpty,
           event.keyCode == 36 || event.keyCode == 76 || event.keyCode == 49 {
            performPress()
            return
        }
        super.keyDown(with: event)
    }

    override func isAccessibilityElement() -> Bool { true }
    override func accessibilityRole() -> NSAccessibility.Role? { .popUpButton }
    override func accessibilityLabel() -> String? {
        hostTitle.isEmpty ? "Workspace: \(workspaceTitle)" : "Workspace: \(workspaceTitle), \(hostTitle)"
    }
    override func accessibilityChildren() -> [Any]? { [] }

    override func accessibilityPerformPress() -> Bool {
        performPress()
        return true
    }
}

extension Notification.Name {
    /// A tab's window needs attention (a bell or a finished agent in one of its panes). The
    /// window is the object.
    static let tabAttention = Notification.Name("ThurmTabAttention")
}

/// Pure geometry policy for tab tear-off drags in `TabStrip`.
enum TabTearOffPolicy {
    /// Minimum vertical distance (pt) outside the tab bar bounds required to detach a tab into
    /// a new standalone window.
    static let threshold: CGFloat = 40

    static func verticalDistanceOutsideBounds(y: CGFloat, bounds: CGRect) -> CGFloat {
        if y < bounds.minY { return bounds.minY - y }
        if y > bounds.maxY { return y - bounds.maxY }
        return 0
    }

    static func shouldTearOff(y: CGFloat, bounds: CGRect, tabCount: Int,
                              threshold: CGFloat = TabTearOffPolicy.threshold) -> Bool {
        guard tabCount > 1 else { return false }
        return verticalDistanceOutsideBounds(y: y, bounds: bounds) >= threshold
    }
}

/// Floating ghost badge shown under the pointer when a dragged tab crosses the tear-off threshold.
@MainActor
private final class TabTearOffGhostPanel {
    private let panel: NSPanel
    private let iconView = NSImageView()
    private let titleLabel = NSTextField(labelWithString: "")
    private let hintLabel = NSTextField(labelWithString: "New Window")
    private let container = NSView()

    init() {
        let size = NSSize(width: 220, height: 34)
        panel = NSPanel(contentRect: NSRect(origin: .zero, size: size),
                        styleMask: [.borderless, .nonactivatingPanel],
                        backing: .buffered, defer: true)
        panel.isFloatingPanel = true
        panel.level = .floating
        panel.isOpaque = false
        panel.backgroundColor = .clear
        panel.hasShadow = true
        panel.ignoresMouseEvents = true
        panel.hidesOnDeactivate = true

        container.frame = NSRect(origin: .zero, size: size)
        container.wantsLayer = true
        container.layer?.cornerRadius = 17
        container.layer?.borderWidth = 1
        container.autoresizingMask = [.width, .height]
        panel.contentView = container

        iconView.imageScaling = .scaleNone
        titleLabel.font = .systemFont(ofSize: 13, weight: .medium)
        titleLabel.lineBreakMode = .byTruncatingTail
        titleLabel.maximumNumberOfLines = 1
        hintLabel.font = .systemFont(ofSize: 10, weight: .semibold)
        for v in [iconView, titleLabel, hintLabel] as [NSView] {
            v.translatesAutoresizingMaskIntoConstraints = false
            container.addSubview(v)
        }
        titleLabel.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
        hintLabel.setContentHuggingPriority(.required, for: .horizontal)
        NSLayoutConstraint.activate([
            iconView.leadingAnchor.constraint(equalTo: container.leadingAnchor, constant: 10),
            iconView.centerYAnchor.constraint(equalTo: container.centerYAnchor),
            iconView.widthAnchor.constraint(equalToConstant: 20),
            iconView.heightAnchor.constraint(equalToConstant: 20),
            titleLabel.leadingAnchor.constraint(equalTo: iconView.trailingAnchor, constant: 6),
            titleLabel.centerYAnchor.constraint(equalTo: container.centerYAnchor),
            titleLabel.trailingAnchor.constraint(lessThanOrEqualTo: hintLabel.leadingAnchor, constant: -6),
            hintLabel.trailingAnchor.constraint(equalTo: container.trailingAnchor, constant: -10),
            hintLabel.centerYAnchor.constraint(equalTo: container.centerYAnchor),
        ])
    }

    func update(tab: TabTrack.Tab, at screenPoint: NSPoint) {
        let chrome = SessionManager.shared.config.chrome
        let prefs = DisplayAccessibilityPreferences.current
        panel.appearance = NSAppearance(named: chrome.isDark ? .darkAqua : .aqua)
        let alpha: CGFloat = prefs.reduceTransparency ? 1 : 0.95
        container.layer?.backgroundColor = chrome.surfaceRaised.withAlphaComponent(alpha).cgColor
        container.layer?.borderColor = chrome.accent.withAlphaComponent(prefs.increaseContrast ? 1 : 0.75).cgColor
        container.layer?.borderWidth = prefs.increaseContrast ? chrome.strokeWidth : 1
        iconView.image = tab.icon.tile(size: 18, behind: tab.behind, badge: tab.status == .idle ? nil : tab.status)
        titleLabel.font = prefs.systemFont(ofSize: 13, weight: .medium)
        titleLabel.stringValue = tab.title
        titleLabel.textColor = chrome.contentPrimary
        hintLabel.font = prefs.systemFont(ofSize: 10, weight: .semibold)
        hintLabel.textColor = chrome.accent
        let size = panel.frame.size
        panel.setFrameOrigin(NSPoint(x: screenPoint.x - size.width / 2, y: screenPoint.y - size.height / 2))
        if !panel.isVisible { panel.orderFront(nil) }
    }

    func hide() {
        if panel.isVisible { panel.orderOut(nil) }
    }

    func close() {
        panel.orderOut(nil)
        panel.close()
    }

    deinit {
        let panel = self.panel
        if Thread.isMainThread {
            MainActor.assumeIsolated {
                panel.orderOut(nil)
                panel.close()
            }
        } else {
            DispatchQueue.main.async {
                MainActor.assumeIsolated {
                    panel.orderOut(nil)
                    panel.close()
                }
            }
        }
    }
}

/// The tabs: equal-width pills in a faint rounded track, the selected one raised, thin
/// separators between the others. A pill dragged sideways moves its tab, and dragged far
/// enough outside the bar tears it off into a new window. Pills shrink to fit (to just the
/// icon when narrow); tabs that still do not fit go into an overflow menu, the selected one
/// always staying in view.
@MainActor
final class TabTrack: NSView {
    struct Tab {
        weak var window: NSWindow?
        var title: String
        var icon: PaneIcon
        var behind: [PaneIcon]
        var status: AgentStatus?
        var selected: Bool
        var muted: Bool = false
        var unread: Bool = false
    }

    var tabs: [Tab] = [] {
        didSet { sync() }
    }
    private(set) var pills: [TabPill] = []
    /// Indices into `tabs` of the pills in view, in order; the rest are in the overflow menu.
    private var shown: [Int] = []
    private let overflow = TabStripIconButton(symbol: "chevron.down", accessibilityLabel: "More Tabs",
                                              toolTip: "More Tabs", pointSize: 10, weight: .semibold,
                                              target: nil, action: nil)
    private let overflowMenu = NSMenu()
    private nonisolated(unsafe) var tearOffGhost: TabTearOffGhostPanel?
    private nonisolated(unsafe) var dragEscMonitor: Any?
    private nonisolated(unsafe) var dragWindowObservers: [NSObjectProtocol] = []

    static let minPill: CGFloat = 40
    static let maxPill: CGFloat = 260
    static let overflowWidth: CGFloat = 28

    override var isFlipped: Bool { true }
    override var mouseDownCanMoveWindow: Bool { true }

    /// The pill being dragged, its slot among the shown pills, where the pointer holds it, the
    /// slot it would drop into, and whether it is currently past the vertical tear-off threshold.
    private var drag: (pill: TabPill, from: Int, grabX: CGFloat, to: Int, tornOff: Bool, screenPoint: NSPoint)? {
        didSet {
            let wasDragging = oldValue != nil
            let isNowDragging = drag != nil
            if wasDragging != isNowDragging {
                onDragStateChanged?(isNowDragging)
            }
        }
    }
    var isDragging: Bool { drag != nil }
    var onDragStateChanged: ((Bool) -> Void)?

    init() {
        super.init(frame: .zero)
        overflow.target = self
        overflow.action = #selector(showOverflow(_:))
        overflow.isHidden = true
        addSubview(overflow)
    }

    override func isAccessibilityElement() -> Bool { true }
    override func accessibilityRole() -> NSAccessibility.Role? { .tabGroup }
    override func accessibilityLabel() -> String? { "Tabs" }

    override func accessibilityTabs() -> [Any]? {
        if !shown.isEmpty {
            return shown.compactMap { pills.indices.contains($0) ? pills[$0] : nil }
        }
        return pills.filter { !$0.isHidden }
    }

    override func accessibilitySelectedChildren() -> [Any]? {
        let visible = (accessibilityTabs() as? [TabPill]) ?? []
        return visible.filter { $0.isAccessibilitySelected() }
    }

    override func accessibilityChildren() -> [Any]? {
        var children: [Any] = accessibilityTabs() ?? []
        if !overflow.isHidden {
            children.append(overflow)
        }
        return children
    }

    required init?(coder: NSCoder) {
        fatalError("init(coder:) is not supported")
    }

    deinit {
        if let monitor = dragEscMonitor { NSEvent.removeMonitor(monitor) }
        for observer in dragWindowObservers {
            NotificationCenter.default.removeObserver(observer)
        }
    }

    override func viewWillMove(toWindow newWindow: NSWindow?) {
        if newWindow == nil || newWindow !== window {
            cancelDrag()
        }
        super.viewWillMove(toWindow: newWindow)
    }

    private func cleanupDragMonitors() {
        if let monitor = dragEscMonitor {
            NSEvent.removeMonitor(monitor)
            dragEscMonitor = nil
        }
        for observer in dragWindowObservers {
            NotificationCenter.default.removeObserver(observer)
        }
        dragWindowObservers = []
    }

    private func installDragMonitors() {
        cleanupDragMonitors()
        dragEscMonitor = NSEvent.addLocalMonitorForEvents(matching: .keyDown) { [weak self] event in
            guard event.keyCode == 53 else { return event }
            MainActor.assumeIsolated { self?.cancelDrag() }
            return nil
        }
        let nc = NotificationCenter.default
        dragWindowObservers.append(nc.addObserver(
            forName: NSApplication.didResignActiveNotification, object: nil, queue: .main
        ) { [weak self] _ in
            MainActor.assumeIsolated { self?.cancelDrag() }
        })
        if let window {
            for name in [NSWindow.didResignKeyNotification, NSWindow.willCloseNotification] {
                dragWindowObservers.append(nc.addObserver(forName: name, object: window, queue: .main) { [weak self] _ in
                    MainActor.assumeIsolated { self?.cancelDrag() }
                })
            }
        }
    }

    func cancelDrag() {
        cleanupDragMonitors()
        tearOffGhost?.hide()
        for p in pills { p.cancelDragTracking() }
        if drag != nil {
            drag = nil
            needsDisplay = true
            needsLayout = true
            layoutSubtreeIfNeeded()
        }
    }

    private func sync() {
        let draggedWindow = drag?.pill.tab?.window
        while pills.count > tabs.count { pills.removeLast().removeFromSuperview() }
        while pills.count < tabs.count {
            let p = TabPill()
            addSubview(p, positioned: .below, relativeTo: overflow)
            pills.append(p)
        }
        for (p, t) in zip(pills, tabs) { p.tab = t }
        if let d = drag {
            let stillValid = tabs.count > 1
                && pills.contains(where: { $0 === d.pill })
                && draggedWindow != nil
                && d.pill.tab?.window === draggedWindow
            if !stillValid {
                cancelDrag()
                return
            }
        }
        needsLayout = true
        needsDisplay = true
    }

    /// Which tabs are in view at this width, and the width of their pills.
    private func fit() -> (shown: [Int], width: CGFloat, overflows: Bool) {
        let avail = bounds.width - 6
        guard !tabs.isEmpty, avail > 0 else { return ([], 0, false) }
        let all = Array(tabs.indices)
        if CGFloat(tabs.count) * Self.minPill <= avail {
            return (all, min(Self.maxPill, avail / CGFloat(tabs.count)), false)
        }
        let count = max(1, Int((avail - Self.overflowWidth) / Self.minPill))
        var picked = Array(all.prefix(count))
        if let sel = tabs.firstIndex(where: \.selected), !picked.contains(sel) {
            picked[picked.count - 1] = sel
        }
        return (picked, max(1, (avail - Self.overflowWidth) / CGFloat(picked.count)), true)
    }

    private var pillWidth: CGFloat = 0

    override func layout() {
        super.layout()
        let (picked, w, overflows) = fit()
        shown = picked
        pillWidth = w
        let h = max(0, bounds.height - 6)
        for (i, p) in pills.enumerated() where !picked.contains(i) {
            p.isHidden = true
        }
        let order = shown.map { pills[$0] }
        if let d = drag {
            // The others close up around the slot the dragged pill would drop into (or close the
            // gap completely while torn off outside the strip).
            d.pill.isHidden = d.tornOff
            var slot = 0
            for p in order where p !== d.pill {
                if !d.tornOff && slot == d.to { slot += 1 }
                p.isHidden = false
                p.frame = NSRect(x: 3 + CGFloat(slot) * w, y: 3, width: w, height: h)
                slot += 1
            }
        } else {
            for (slot, p) in order.enumerated() {
                p.isHidden = false
                p.frame = NSRect(x: 3 + CGFloat(slot) * w, y: 3, width: w, height: h)
            }
        }
        overflow.isHidden = !overflows
        overflow.frame = NSRect(x: 3 + CGFloat(order.count) * w, y: 3, width: Self.overflowWidth, height: h)
        let fg = colorFromRGB(SessionManager.shared.config.theme.foreground)
        overflow.contentTintColor = fg.withAlphaComponent(DisplayAccessibilityPreferences.current.increaseContrast ? 0.85 : 0.6)
    }

    @objc private func showOverflow(_ sender: NSButton) {
        overflowMenu.removeAllItems()
        for (i, t) in tabs.enumerated() where !shown.contains(i) {
            let item = NSMenuItem(title: t.title, action: #selector(selectFromMenu(_:)), keyEquivalent: "")
            item.target = self
            item.representedObject = t.window
            item.image = t.icon.tile(size: 16, behind: t.behind, badge: t.status == .idle ? nil : t.status)
            overflowMenu.addItem(item)
        }
        overflowMenu.popUp(positioning: nil, at: NSPoint(x: 0, y: sender.bounds.maxY + 6), in: sender)
    }

    @objc private func selectFromMenu(_ item: NSMenuItem) {
        guard let target = item.representedObject as? NSWindow else { return }
        target.makeKeyAndOrderFront(nil)
        if let c = target.windowController as? TerminalWindowController,
           let view = c.content.activeResponder(for: c.content.focusedSurface) {
            target.makeFirstResponder(view)
        }
    }

    // MARK: Dragging a tab

    /// Mouse moved with the button down on `pill`: past a few points, it follows the pointer,
    /// and dragging vertically past `TabTearOffPolicy.threshold` prepares to tear the tab off.
    func dragged(_ pill: TabPill, event: NSEvent, downAt start: NSPoint) {
        let p = convert(event.locationInWindow, from: nil)
        let screenPoint = window?.convertPoint(toScreen: event.locationInWindow) ?? NSEvent.mouseLocation
        if drag == nil {
            guard abs(p.x - start.x) > 4 || abs(p.y - start.y) > 4,
                  let from = shown.firstIndex(where: { $0 < pills.count && pills[$0] === pill }) else { return }
            drag = (pill, from, start.x - pill.frame.minX, from, false, screenPoint)
            addSubview(pill, positioned: .below, relativeTo: overflow)
            installDragMonitors()
            needsDisplay = true
        }
        guard var d = drag, pillWidth > 0 else { return }
        let tornOff = TabTearOffPolicy.shouldTearOff(y: p.y, bounds: bounds, tabCount: tabs.count)
        d.screenPoint = screenPoint
        let tornChanged = tornOff != d.tornOff
        d.tornOff = tornOff
        if tornOff {
            drag = d
            pill.isHidden = true
            if let tab = pill.tab {
                let ghost = tearOffGhost ?? {
                    let g = TabTearOffGhostPanel()
                    tearOffGhost = g
                    return g
                }()
                ghost.update(tab: tab, at: screenPoint)
            }
            if tornChanged {
                NSAnimationContext.runAnimationGroup { ctx in
                    ctx.duration = Motion.duration(Motion.fast)
                    ctx.timingFunction = Motion.timingFunction
                    ctx.allowsImplicitAnimation = true
                    needsLayout = true
                    layoutSubtreeIfNeeded()
                }
            }
            return
        }
        tearOffGhost?.hide()
        pill.isHidden = false
        let w = pillWidth
        let x = min(max(p.x - d.grabX, 3), 3 + CGFloat(shown.count - 1) * w)
        pill.frame.origin.x = x
        let to = min(max(Int(((x - 3) / w).rounded()), 0), shown.count - 1)
        if to != d.to || tornChanged {
            d.to = to
            drag = d
            NSAnimationContext.runAnimationGroup { ctx in
                ctx.duration = Motion.duration(Motion.fast)
                ctx.timingFunction = Motion.timingFunction
                ctx.allowsImplicitAnimation = true
                layoutSubtreeIfNeeded()
                needsLayout = true
                layoutSubtreeIfNeeded()
            }
        } else {
            drag = d
        }
    }

    /// Button released: either tears the tab off into a new standalone window or moves it to the
    /// target slot in the tab group. Returns `true` if torn off.
    @discardableResult
    func dropped(_ pill: TabPill) -> Bool {
        cleanupDragMonitors()
        tearOffGhost?.hide()
        guard let d = drag, d.pill === pill else { return false }
        drag = nil
        pill.isHidden = false
        needsDisplay = true
        if d.tornOff, let c = pill.tab?.window?.windowController as? TerminalWindowController {
            SessionManager.shared.tearOffTabToNewWindow(c.selectedTab, at: d.screenPoint)
            return true
        }
        if d.to != d.from, d.to < shown.count, let w = pill.tab?.window, let group = w.tabGroup {
            group.insertWindow(w, at: shown[d.to])
        }
        NSAnimationContext.runAnimationGroup { ctx in
            ctx.duration = Motion.duration(Motion.fast)
            ctx.timingFunction = Motion.timingFunction
            ctx.allowsImplicitAnimation = true
            needsLayout = true
            layoutSubtreeIfNeeded()
        }
        return false
    }

    override func draw(_ dirtyRect: NSRect) {
        let chrome = SessionManager.shared.config.chrome
        // The track.
        let r = bounds.height / 2
        chrome.control.setFill()
        NSBezierPath(roundedRect: bounds, xRadius: r, yRadius: r).fill()
        // Separators between neighbours that are both unselected (none while dragging, nor
        // between a change of tabs and the layout that follows it).
        guard drag == nil, shown.allSatisfy({ $0 < tabs.count && $0 < pills.count }) else { return }
        chrome.strokeStrong.setFill()
        for slot in 1..<max(1, shown.count) where !tabs[shown[slot]].selected && !tabs[shown[slot - 1]].selected {
            let x = pills[shown[slot]].frame.minX
            NSRect(x: x - 0.5, y: bounds.midY - 8, width: 1, height: 16).fill()
        }
    }
}

/// One tab: icon tile (a split tab's other panes stacked behind it, the agent status as a badge),
/// title, and a close button on hover. Click selects it, a middle click closes it.
@MainActor
final class TabPill: NSView {
    var tab: TabTrack.Tab? {
        didSet { update() }
    }
    var onSelectForTesting: (() -> Void)?
    var onCloseForTesting: (() -> Void)?

    private let icon = NSImageView()
    private let title = NSTextField(labelWithString: "")
    private let unreadDot = NSView()
    private let muteIcon = NSImageView()
    private let close = NSButton()
    private let trailingStack = NSStackView()
    private lazy var iconLeading = icon.leadingAnchor.constraint(equalTo: leadingAnchor, constant: 10)
    /// Too narrow for a title: just the icon, centered.
    private var compact: Bool { bounds.width < 80 }
    private var hovering = false {
        didSet { if hovering != oldValue { update() } }
    }
    /// The selected surface eases in and out, so a selection that changes mid-flight retargets.
    private var selection = Tween(0)
    private let selectionMotion = MotionDriver()
    /// The one-shot attention ring: 0 when it starts, 1 when it has faded out.
    private var ring = Tween(1)
    private let ringMotion = MotionDriver()
    // NotificationCenter observer token removed synchronously in `deinit`.
    private nonisolated(unsafe) var attention: NSObjectProtocol?

    static func accessibilityLabel(for tab: TabTrack.Tab) -> String {
        var parts = [tab.title]
        if let status = tab.status {
            switch status {
            case .working: parts.append("Agent working")
            case .needsInput: parts.append("Agent needs input")
            case .done: parts.append("Agent finished")
            case .error: parts.append("Agent failed")
            case .idle: break
            }
        }
        if tab.unread { parts.append("Unread") }
        if tab.muted { parts.append("Muted") }
        return parts.joined(separator: ", ")
    }

    init() {
        super.init(frame: .zero)
        icon.imageScaling = .scaleNone
        icon.imageAlignment = .alignBottom
        icon.setAccessibilityElement(false)
        title.font = DisplayAccessibilityPreferences.current.systemFont(ofSize: 13)
        title.lineBreakMode = .byTruncatingTail
        title.maximumNumberOfLines = 1
        title.setAccessibilityElement(false)
        unreadDot.wantsLayer = true
        unreadDot.layer?.cornerRadius = 3
        unreadDot.isHidden = true
        unreadDot.translatesAutoresizingMaskIntoConstraints = false
        unreadDot.setAccessibilityElement(false)
        muteIcon.image = NSImage(systemSymbolName: "speaker.slash", accessibilityDescription: nil)
        muteIcon.symbolConfiguration = .init(pointSize: 10, weight: .regular)
        muteIcon.isHidden = true
        muteIcon.translatesAutoresizingMaskIntoConstraints = false
        muteIcon.setAccessibilityElement(false)
        close.image = NSImage(systemSymbolName: "xmark", accessibilityDescription: "Close Tab")
        close.setAccessibilityLabel("Close Tab")
        close.isBordered = false
        close.symbolConfiguration = .init(pointSize: 9, weight: .semibold)
        close.target = self
        close.action = #selector(closeTab)
        close.toolTip = "Close Tab"
        close.translatesAutoresizingMaskIntoConstraints = false
        trailingStack.orientation = .horizontal
        trailingStack.alignment = .centerY
        trailingStack.spacing = 4
        trailingStack.setHuggingPriority(.required, for: .horizontal)
        trailingStack.setContentCompressionResistancePriority(.required, for: .horizontal)
        for badge in [unreadDot, muteIcon, close] as [NSView] {
            trailingStack.addArrangedSubview(badge)
        }
        for v in [icon, title, trailingStack] as [NSView] {
            v.translatesAutoresizingMaskIntoConstraints = false
            addSubview(v)
        }
        title.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
        let titleTrailing = title.trailingAnchor.constraint(lessThanOrEqualTo: trailingStack.leadingAnchor, constant: -4)
        titleTrailing.priority = .defaultHigh
        NSLayoutConstraint.activate([
            iconLeading,
            // The tile's bottom stays put; the panes stacked behind it rise above.
            icon.bottomAnchor.constraint(equalTo: centerYAnchor, constant: 11),
            icon.widthAnchor.constraint(equalToConstant: 26),
            icon.heightAnchor.constraint(equalToConstant: 26),
            title.leadingAnchor.constraint(equalTo: icon.trailingAnchor, constant: 6),
            title.centerYAnchor.constraint(equalTo: centerYAnchor),
            titleTrailing,
            unreadDot.widthAnchor.constraint(equalToConstant: 6),
            unreadDot.heightAnchor.constraint(equalToConstant: 6),
            muteIcon.widthAnchor.constraint(equalToConstant: 12),
            muteIcon.heightAnchor.constraint(equalToConstant: 12),
            close.widthAnchor.constraint(equalToConstant: 16),
            trailingStack.trailingAnchor.constraint(equalTo: trailingAnchor, constant: -8),
            trailingStack.centerYAnchor.constraint(equalTo: centerYAnchor),
        ])
        addTrackingArea(NSTrackingArea(rect: .zero, options: [.mouseEnteredAndExited, .activeAlways, .inVisibleRect],
                                       owner: self))
        attention = NotificationCenter.default.addObserver(forName: .tabAttention, object: nil, queue: .main) { [weak self] note in
            let window = note.object as? NSWindow
            MainActor.assumeIsolated {
                guard let self, let window, window === self.tab?.window else { return }
                self.pulse()
            }
        }
    }

    required init?(coder: NSCoder) {
        fatalError("init(coder:) is not supported")
    }

    deinit {
        if let attention { NotificationCenter.default.removeObserver(attention) }
    }

    override var isFlipped: Bool { true }

    private let keyRedraw = KeyWindowRedraw()

    override func viewDidMoveToWindow() {
        super.viewDidMoveToWindow()
        keyRedraw.track(self) { [weak self] in self?.tab?.selected == true }
    }

    override func setFrameSize(_ newSize: NSSize) {
        let was = compact
        super.setFrameSize(newSize)
        if compact != was || compact { update() }
    }

    private func update() {
        guard let tab else { return }
        let chrome = SessionManager.shared.config.chrome
        let tile = tab.icon.tile(size: 20, behind: tab.behind, badge: tab.status == .idle ? nil : tab.status)
        tile.accessibilityDescription = nil
        icon.image = tile
        title.font = DisplayAccessibilityPreferences.current.systemFont(ofSize: 13)
        if title.stringValue != tab.title { title.stringValue = tab.title }
        title.textColor = tab.selected ? chrome.contentPrimary : chrome.contentSecondary
        close.contentTintColor = chrome.contentSecondary
        muteIcon.contentTintColor = tab.selected ? chrome.contentSecondary : chrome.contentTertiary
        unreadDot.layer?.backgroundColor = chrome.accent.cgColor
        title.isHidden = compact
        muteIcon.isHidden = !tab.muted || compact
        unreadDot.isHidden = !tab.unread || compact
        close.isHidden = !hovering || compact
        iconLeading.constant = compact ? max(0, (bounds.width - 26) / 2) : 10
        // The other tabs have their hover card instead.
        toolTip = tab.selected ? tab.title : nil
        setAccessibilityLabel(Self.accessibilityLabel(for: tab))
        let target: Double = tab.selected ? 1 : 0
        if selection.to != target {
            let now = CACurrentMediaTime()
            selection.move(to: target, duration: Motion.fast, at: now)
            if !selection.isFinished(at: now) {
                selectionMotion.run(on: self, for: Motion.fast) { [weak self] _ in self?.needsDisplay = true }
            }
        }
        needsDisplay = true
    }

    /// A one-shot ring around the tab: the window wants attention from a background pane.
    func pulse() {
        guard let tab, !tab.selected, Motion.duration(Motion.pulse) > 0 else { return }
        let now = CACurrentMediaTime()
        ring = Tween(0)
        ring.move(to: 1, duration: Motion.pulse, at: now)
        ringMotion.run(on: self, for: Motion.pulse) { [weak self] _ in self?.needsDisplay = true }
    }

    override func draw(_ dirtyRect: NSRect) {
        guard let tab else { return }
        let chrome = SessionManager.shared.config.chrome
        let now = CACurrentMediaTime()
        let selected = CGFloat(selection.value(at: now))
        let r = bounds.height / 2
        let path = NSBezierPath(roundedRect: bounds.insetBy(dx: 0.5, dy: 0.5), xRadius: r - 0.5, yRadius: r - 0.5)
        if hovering && !tab.selected {
            chrome.controlHover.setFill()
            path.fill()
        }
        if selected > 0.001 {
            chrome.drawSelectionPill(in: bounds, key: window?.isKeyWindow == true, opacity: selected)
        }
        let p = min(1, max(0, CGFloat(ring.value(at: now))))
        if p < 1 {
            let grow = 3 * p
            let ringPath = NSBezierPath(roundedRect: bounds.insetBy(dx: -grow + 0.5, dy: -grow + 0.5),
                                        xRadius: r + grow - 0.5, yRadius: r + grow - 0.5)
            chrome.contentPrimary.withAlphaComponent(0.4 * (1 - p)).setStroke()
            ringPath.lineWidth = 1.5
            ringPath.stroke()
        }
    }

    override func mouseEntered(with event: NSEvent) {
        hovering = true
        TabHoverCard.shared.enter(self, controller: tab?.window?.windowController as? TerminalWindowController,
                                  edge: .below)
    }

    override func mouseExited(with event: NSEvent) {
        hovering = false
        TabHoverCard.shared.exit(self)
    }

    override func scrollWheel(with event: NSEvent) {
        TabHoverCard.shared.dismiss()
        super.scrollWheel(with: event)
    }

    /// Where the button went down, in the track: the start of a possible drag.
    private var downAt: NSPoint?

    func cancelDragTracking() {
        downAt = nil
        isHidden = false
    }

    /// The pill handles its own drags (moving the tab), not the window's.
    override var mouseDownCanMoveWindow: Bool { false }
    override var acceptsFirstResponder: Bool { true }
    override var focusRingMaskBounds: NSRect { bounds }

    override func drawFocusRingMask() {
        let r = bounds.height / 2
        NSBezierPath(roundedRect: bounds.insetBy(dx: 0.5, dy: 0.5), xRadius: r - 0.5, yRadius: r - 0.5).fill()
    }

    private func selectTab() {
        if let onSelectForTesting {
            onSelectForTesting()
            return
        }
        guard let target = tab?.window else { return }
        target.makeKeyAndOrderFront(nil)
        if let c = target.windowController as? TerminalWindowController,
           let view = c.content.activeResponder(for: c.content.focusedSurface) {
            target.makeFirstResponder(view)
        }
    }

    // Each tab is its own window with its own strip, so selecting one hides this strip: select
    // on release, after any drag, or the drag would lose its strip halfway.
    override func mouseDown(with event: NSEvent) {
        TabHoverCard.shared.dismiss()
        downAt = superview?.convert(event.locationInWindow, from: nil)
    }

    override func mouseDragged(with event: NSEvent) {
        guard let downAt, let track = superview as? TabTrack else { return }
        track.dragged(self, event: event, downAt: downAt)
    }

    override func mouseUp(with event: NSEvent) {
        guard downAt != nil else { return }
        downAt = nil
        let tornOff = (superview as? TabTrack)?.dropped(self) ?? false
        guard !tornOff else { return }
        selectTab()
    }

    override func keyDown(with event: NSEvent) {
        if event.modifierFlags.intersection([.command, .control, .option]).isEmpty,
           event.keyCode == 36 || event.keyCode == 76 || event.keyCode == 49 {
            selectTab()
            return
        }
        super.keyDown(with: event)
    }

    override func menu(for event: NSEvent) -> NSMenu? {
        TabHoverCard.shared.dismiss()
        (superview as? TabTrack)?.cancelDrag()
        guard let tabItem = (tab?.window?.windowController as? TerminalWindowController)?.selectedTab else {
            return nil
        }
        return TabPillContextMenu.build(for: tabItem)
    }

    override func otherMouseDown(with event: NSEvent) {
        TabHoverCard.shared.dismiss()
        (superview as? TabTrack)?.cancelDrag()
        if event.buttonNumber == 2 { closeTab() }
    }

    @objc private func closeTab() {
        TabHoverCard.shared.dismiss()
        if let onCloseForTesting {
            onCloseForTesting()
            return
        }
        tab?.window?.performClose(nil)
    }

    // MARK: Accessibility

    override func isAccessibilityElement() -> Bool { true }
    override func accessibilityRole() -> NSAccessibility.Role? { .radioButton }
    override func accessibilitySubrole() -> NSAccessibility.Subrole? {
        NSAccessibility.Subrole(rawValue: "AXTabButton")
    }
    override func isAccessibilitySelected() -> Bool { tab?.selected == true }
    override func accessibilityTitle() -> String? { tab?.title }
    override func accessibilityLabel() -> String? { tab.map(Self.accessibilityLabel(for:)) }
    override func accessibilityValue() -> Any? { NSNumber(value: (tab?.selected == true) ? 1 : 0) }
    override func accessibilityChildren() -> [Any]? { [] }

    override func accessibilityPerformPress() -> Bool {
        guard onSelectForTesting != nil || tab?.window != nil else { return false }
        selectTab()
        return true
    }

    override func accessibilityCustomActions() -> [NSAccessibilityCustomAction]? {
        [NSAccessibilityCustomAction(name: "Close Tab", target: self, selector: #selector(accessibilityCloseTab))]
    }

    @objc private func accessibilityCloseTab() -> Bool {
        guard onCloseForTesting != nil || tab?.window != nil else { return false }
        closeTab()
        return true
    }
}

@MainActor
private enum TabPillContextMenu {
    static func build(for tab: TabItem) -> NSMenu {
        let sm = SessionManager.shared
        let menu = NSMenu()
        menu.autoenablesItems = false

        let closeItem = BlockMenuItem("Close Tab") { [weak tab] in
            guard let tab else { return }
            SessionManager.shared.closeTab(tab)
        }
        menu.addItem(closeItem)
        menu.addItem(.separator())

        let canTearOff = sm.canTearOffTab(tab)
        let newWindowItem = BlockMenuItem("Move Tab to New Window") { [weak tab] in
            guard let tab else { return }
            SessionManager.shared.tearOffTabToNewWindow(tab)
        }
        newWindowItem.isEnabled = canTearOff
        menu.addItem(newWindowItem)

        let newWorkspaceItem = BlockMenuItem("Move Tab to New Workspace") { [weak tab] in
            guard let tab else { return }
            SessionManager.shared.moveTabToNewWorkspace(tab)
        }
        newWorkspaceItem.isEnabled = canTearOff
        menu.addItem(newWorkspaceItem)

        let moveTo = NSMenuItem(title: "Move Tab to Workspace", action: nil, keyEquivalent: "")
        let moveMenu = NSMenu(title: "Move Tab to Workspace")
        sm.fillMoveTabMenu(moveMenu, forTab: tab)
        moveTo.submenu = moveMenu
        menu.addItem(moveTo)

        let windowTargets = sm.openWindowMoveTargets(for: tab)
        if !windowTargets.isEmpty {
            let moveToWin = NSMenuItem(title: "Move Tab to Window", action: nil, keyEquivalent: "")
            let winMenu = NSMenu(title: "Move Tab to Window")
            sm.fillMoveToWindowMenu(winMenu, forTab: tab)
            moveToWin.submenu = winMenu
            menu.addItem(moveToWin)
        }

        menu.addItem(.separator())
        menu.addItem(BlockMenuItem(tab.muted ? "Unmute Tab" : "Mute Tab") { [weak tab] in
            guard let tab else { return }
            SessionManager.shared.toggleMute(tab)
        })
        menu.addItem(BlockMenuItem(tab.unread ? "Mark Tab as Read" : "Mark Tab as Unread") { [weak tab] in
            guard let tab else { return }
            SessionManager.shared.toggleUnread(tab)
        })
        menu.addItem(.separator())
        let targetPane = tab.sessionLinkPane
        let copyLink = BlockMenuItem("Copy Session Link") { [weak tab] in
            guard let tab, let pane = tab.sessionLinkPane else { return }
            let toastView = SessionManager.shared.currentController?.content.focusedView
                ?? tab.windowController?.content.focusedView
            SessionManager.shared.copySessionLink(for: pane, toastIn: toastView)
        }
        copyLink.isEnabled = targetPane != nil
        menu.addItem(copyLink)
        return menu
    }
}
