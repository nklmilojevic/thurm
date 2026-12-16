import AppKit

// Vertical tabs (config `window.tab_style = "sidebar"`), after tty7's sidebar: tabs grouped by
// git repository (or by workspace, listing every workspace's tabs), each row showing the agent
// status, the title and the branch with its diff size. Tabs are still native window tabs
// underneath (one NSWindow per tab, with the native tab bar suppressed), so restore, Cmd+1…9
// and "Move Tab to New Workspace" keep working; every window of a tab group shows the same list.
// With only active tabs listed (`window.sidebar_active_only`), the list shows every agent that
// is not idle instead, in any window or workspace, one row per pane under its status, so an
// agent in an unfocused split is one click away.

/// One tab as the sidebar shows it.
struct SidebarTab {
    weak var controller: TerminalWindowController?
    var title: String
    var subtitle: String?
    var branch: String?
    var added: UInt32 = 0
    var removed: UInt32 = 0
    var status: AgentStatus?
    var shortcut: Int?
    var trailingDetail: String? = nil
    var selected: Bool
    var icon: PaneIcon = .shell
    /// The tab's other panes, stacked behind its icon.
    var behind: [PaneIcon] = []
    /// The bar under the title (OSC 9;4).
    var progress: ProgressReport?
    /// A tab of a workspace no window shows, which a click switches to.
    var hidden: HiddenTab?
    /// Something is going on in it (see `TabSidebarViewController.isActive`).
    var active = false
    /// Tab is muted (notifications/sound/badge suppressed).
    var muted = false
    /// Tab is marked unread.
    var unread = false
    /// The agent pane the row stands for, in the activity list; nil for a tab's row.
    var pane: PaneKey?
    /// The underlying `TabItem` when live or cached in a background workspace (keeps row identity
    /// stable across single-window workspace switches).
    weak var tab: TabItem?

    /// Whether the two differ in their progress only: the row then moves its bar and nothing else.
    func differsInProgressOnly(from other: SidebarTab) -> Bool {
        var same = other
        same.progress = progress
        return same == self && other.progress != progress
    }
}

extension SidebarTab: Equatable {
    static func == (a: SidebarTab, b: SidebarTab) -> Bool {
        a.controller === b.controller && a.tab === b.tab && a.title == b.title && a.subtitle == b.subtitle
            && a.branch == b.branch && a.added == b.added && a.removed == b.removed && a.status == b.status
            && a.shortcut == b.shortcut && a.trailingDetail == b.trailingDetail && a.selected == b.selected
            && a.icon == b.icon && a.behind == b.behind && a.progress == b.progress && a.hidden == b.hidden
            && a.active == b.active && a.muted == b.muted && a.unread == b.unread && a.pane == b.pane
    }
}

/// Tabs sharing a repository (or "Terminals" for the rest), or a workspace's tabs.
@MainActor
final class SidebarGroup {
    let name: String
    /// What its collapsed state is kept under: the name, or for a workspace its id.
    let key: String
    var elsewhere: Bool
    var workspace: UInt64?
    var tabs: [SidebarTab] = []
    /// Row objects, built once per reload (NSOutlineView tracks items by identity).
    var boxes: [TabBox] = []
    /// A host's header, in the list by host (`window.sidebar_by_host`): its workspaces' groups
    /// are under it, not tabs.
    let host: HostId?
    /// The host's connection state while it is not connected, after its name.
    var state: String?
    var subgroups: [SidebarGroup] = []
    /// A connected host without a workspace: the row that opens one.
    var newWorkspace: NewWorkspaceBox?
    init(name: String, key: String? = nil, elsewhere: Bool = false, workspace: UInt64? = nil, host: HostId? = nil) {
        self.name = name
        self.key = key ?? name
        self.elsewhere = elsewhere
        self.workspace = workspace
        self.host = host
    }

    /// Listed without its header: its rows stand in its parent's place. A host's only
    /// workspace, or the one host the list is narrowed to (the top of the sidebar names it).
    var headless = false

    /// What the outline lists under it.
    var children: [AnyObject] {
        host == nil ? boxes : subgroups.flatMap(\.shown) + (newWorkspace.map { [$0] } ?? [])
    }

    /// What stands for it in its parent: itself, or without a header what it lists.
    var shown: [AnyObject] { headless ? children : [self] }

    /// Itself and the groups under it, headers first.
    var flattened: [SidebarGroup] { [self] + subgroups.flatMap(\.flattened) }
}

/// "New Workspace on <host>", under a connected host that has none.
final class NewWorkspaceBox: Sendable {
    let host: HostId
    init(host: HostId) { self.host = host }

    var title: String { host == localHost ? "New Workspace" : "New Workspace on \(host)" }
}

@MainActor
final class TabBox {
    var tab: SidebarTab
    /// The group it is listed under, also when that group shows no header.
    weak var group: SidebarGroup?
    init(_ tab: SidebarTab, group: SidebarGroup? = nil) {
        self.tab = tab
        self.group = group
    }
}

@MainActor
final class TabSidebarViewController: NSViewController, NSOutlineViewDataSource, NSOutlineViewDelegate {
    weak var controller: TerminalWindowController?
    var preferredWidth: CGFloat?
    /// Set while the sidebar animates open or closed: a reload then would lay the rows out
    /// again on every frame of the animation, so it waits for the end.
    var holdReloads = false {
        didSet {
            guard oldValue, !holdReloads, reloadHeld else { return }
            reloadHeld = false
            reload()
        }
    }
    private var reloadHeld = false
    /// Counts full `reload()` passes (excluding `holdReloads`/unloaded early returns) for tests.
    private(set) var reloadCount = 0
    /// Test seam overriding `outline.clickedRow` when AppKit context-click hit testing is not
    /// running in headless unit tests.
    var clickedRowOverrideForTesting: Int?
    /// Test seam intercepting pasteboard writes from sidebar "Copy Session Link".
    var sessionLinkPasteboardWriterForTesting: ((String) -> Bool)?
    /// The rows as last shown: agents retitle their panes several times a second, which
    /// mostly changes nothing the sidebar shows.
    private var shown: (
        names: [[String]],
        tabs: [[SidebarTab]],
        theme: Theme,
        themeIcons: Bool,
        displayP3: Bool,
        compact: Bool,
        displayPrefs: DisplayAccessibilityPreferences
    )?

    let outline = SidebarOutlineView()
    let dropLine: NSView = {
        let line = NSView()
        line.wantsLayer = true
        line.isHidden = true
        return line
    }()
    var groups: [SidebarGroup] = []
    static let dragType = NSPasteboard.PasteboardType("com.thurm.sidebar-tab")
    /// Keys of the groups the user collapsed (kept across reloads and launches).
    static var collapsed: Set<String> {
        get { Set(UserDefaults.standard.stringArray(forKey: "SidebarCollapsedGroups") ?? []) }
        set { UserDefaults.standard.set(Array(newValue), forKey: "SidebarCollapsedGroups") }
    }
    /// Headers only when there is more than one group.
    var showHeaders = false
    /// What the outline lists at its top level.
    var rootItems: [AnyObject] = []
    /// Where the window's workspace runs ("This Mac" or the host); click for the workspace picker.
    private let workspaceButton = NSButton(title: "", target: nil, action: nil)
    private let hostIcon = NSImageView()
    /// Lists every host's tabs, or one host's (`window.sidebar_by_host`).
    private let hostsButton = NSButton(title: "", target: nil, action: nil)
    /// Set while expanding and collapsing the groups after a reload, which must not change
    /// what the user collapsed.
    var restoringExpansion = false
    private let usage = UsagePanel()
    /// Moves the agents' "updated 20s ago" on while the activity list shows.
    // Timer and NotificationCenter teardown handles cleaned up in `deinit`.
    private nonisolated(unsafe) var ageTimer: Timer?
    private nonisolated(unsafe) var windowObservers: [NSObjectProtocol] = []
    private var observedWindowIsClosing = false

    var isAgeTimerRunning: Bool { ageTimer != nil }

    /// Solid sidebar color from the theme (set by the window controller). The stock sidebar
    /// material is translucent, so its shade depended on whatever was behind the window.
    var backgroundColor: NSColor? {
        didSet { view.layer?.backgroundColor = backgroundColor?.cgColor }
    }

    override func loadView() {
        let scroll = NSScrollView()
        scroll.drawsBackground = false
        scroll.hasVerticalScroller = true
        scroll.autohidesScrollers = true

        let column = NSTableColumn(identifier: .init("tab"))
        outline.addTableColumn(column)
        outline.outlineTableColumn = column
        outline.headerView = nil
        outline.style = .sourceList
        // The row view draws the selection (see `SidebarRowView`): the source list draws its own
        // over any other.
        outline.selectionHighlightStyle = .none
        outline.rowSizeStyle = .custom
        outline.floatsGroupRows = false
        outline.indentationPerLevel = 0
        outline.backgroundColor = .clear
        outline.dataSource = self
        outline.delegate = self
        outline.target = self
        outline.action = #selector(rowClicked(_:))
        outline.activate = { [weak self] in
            guard let self, self.outline.selectedRow >= 0 else { return }
            self.activate(row: self.outline.selectedRow)
        }
        outline.onMouseDownFinished = { [weak self] in
            self?.restoreTerminalFocusAfterClick()
        }
        outline.menu = rowMenu()
        outline.registerForDraggedTypes([Self.dragType])
        outline.setDraggingSourceOperationMask(.move, forLocal: true)
        scroll.documentView = outline

        workspaceButton.target = self
        workspaceButton.action = #selector(showWorkspaceMenu(_:))
        workspaceButton.isBordered = false
        workspaceButton.image = NSImage(systemSymbolName: "chevron.up.chevron.down", accessibilityDescription: "Workspaces")
        workspaceButton.imagePosition = .imageTrailing
        workspaceButton.imageHugsTitle = true
        workspaceButton.symbolConfiguration = .init(pointSize: 9, weight: .semibold)
        workspaceButton.font = .systemFont(ofSize: NSFont.systemFontSize, weight: .semibold)
        workspaceButton.contentTintColor = .secondaryLabelColor
        workspaceButton.alignment = .left
        workspaceButton.lineBreakMode = .byTruncatingTail
        workspaceButton.toolTip = "Workspaces (⌘⇧O)"
        workspaceButton.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
        workspaceButton.translatesAutoresizingMaskIntoConstraints = false
        hostIcon.symbolConfiguration = .init(pointSize: 12, weight: .regular)
        hostIcon.contentTintColor = .secondaryLabelColor
        hostIcon.translatesAutoresizingMaskIntoConstraints = false
        hostsButton.target = self
        hostsButton.action = #selector(showHostsPopover(_:))
        hostsButton.isBordered = false
        hostsButton.symbolConfiguration = .init(pointSize: 12, weight: .regular)
        hostsButton.contentTintColor = .secondaryLabelColor
        hostsButton.toolTip = "Hosts"
        hostsButton.setAccessibilityLabel("Hosts")
        hostsButton.translatesAutoresizingMaskIntoConstraints = false

        let root = SidebarRootView()
        root.wantsLayer = true
        root.layer?.backgroundColor = backgroundColor?.cgColor
        root.onWindowChange = { [weak self] in
            self?.observeWindow()
        }
        root.onHierarchyOrVisibilityChange = { [weak self] in
            self?.syncAgeTimer()
        }
        scroll.translatesAutoresizingMaskIntoConstraints = false
        root.addSubview(hostIcon)
        root.addSubview(workspaceButton)
        root.addSubview(hostsButton)
        root.addSubview(scroll)
        root.addSubview(usage)
        usage.translatesAutoresizingMaskIntoConstraints = false
        NSLayoutConstraint.activate([
            workspaceButton.topAnchor.constraint(equalTo: root.safeAreaLayoutGuide.topAnchor, constant: 2),
            // The icon starts where the headings do, the name where a host's header names it.
            hostIcon.leadingAnchor.constraint(equalTo: root.leadingAnchor, constant: SidebarHeadingView.inset),
            hostIcon.widthAnchor.constraint(equalToConstant: SidebarHeadingView.hostLabelOffset - 5),
            hostIcon.centerYAnchor.constraint(equalTo: workspaceButton.centerYAnchor),
            workspaceButton.leadingAnchor.constraint(equalTo: hostIcon.trailingAnchor, constant: 5),
            workspaceButton.trailingAnchor.constraint(lessThanOrEqualTo: hostsButton.leadingAnchor, constant: -6),
            hostsButton.trailingAnchor.constraint(equalTo: root.trailingAnchor, constant: -12),
            hostsButton.centerYAnchor.constraint(equalTo: workspaceButton.centerYAnchor),
            scroll.topAnchor.constraint(equalTo: workspaceButton.bottomAnchor, constant: 4),
            scroll.leadingAnchor.constraint(equalTo: root.leadingAnchor),
            scroll.trailingAnchor.constraint(equalTo: root.trailingAnchor),
            scroll.bottomAnchor.constraint(equalTo: usage.topAnchor),
            usage.leadingAnchor.constraint(equalTo: root.leadingAnchor),
            usage.trailingAnchor.constraint(equalTo: root.trailingAnchor),
            usage.bottomAnchor.constraint(equalTo: root.bottomAnchor, constant: -8),
        ])
        view = root
        observeWindow()
        syncAgeTimer()
    }

    override func viewDidAppear() {
        super.viewDidAppear()
        syncAgeTimer()
    }

    override func viewDidDisappear() {
        super.viewDidDisappear()
        usage.dismissCard()
        syncAgeTimer()
    }

    deinit {
        ageTimer?.invalidate()
        for observer in windowObservers {
            NotificationCenter.default.removeObserver(observer)
        }
    }

    private func observeWindow() {
        for observer in windowObservers {
            NotificationCenter.default.removeObserver(observer)
        }
        windowObservers = []
        observedWindowIsClosing = false
        guard isViewLoaded, let window = view.window else { return }
        let center = NotificationCenter.default
        let names: [Notification.Name] = [
            NSWindow.didChangeOcclusionStateNotification,
            NSWindow.didMiniaturizeNotification,
            NSWindow.didDeminiaturizeNotification,
            NSWindow.didBecomeKeyNotification,
        ]
        for name in names {
            windowObservers.append(center.addObserver(forName: name, object: window, queue: .main) { [weak self] _ in
                MainActor.assumeIsolated { self?.syncAgeTimer() }
            })
        }
        windowObservers.append(center.addObserver(forName: NSWindow.willCloseNotification, object: window, queue: .main) { [weak self] _ in
            MainActor.assumeIsolated {
                self?.observedWindowIsClosing = true
                self?.syncAgeTimer()
            }
        })
    }

    func syncAgeTimer() {
        let hidden = !isViewLoaded || observedWindowIsClosing || view.window?.isVisible != true
            || view.isHiddenOrHasHiddenAncestor || (parent as? TabSplitViewController)?.sidebarCollapsed == true
        if hidden { usage.dismissCard() }
        let shouldRun = TabSidebarModel.shouldRunAgeTimer(
            viewLoaded: isViewLoaded,
            windowClosing: observedWindowIsClosing,
            activeOnly: SessionManager.shared.config.sidebarActiveOnly,
            windowVisible: view.window?.isVisible == true,
            viewHidden: view.isHiddenOrHasHiddenAncestor,
            sidebarCollapsed: (parent as? TabSplitViewController)?.sidebarCollapsed == true
        )
        if shouldRun {
            guard ageTimer == nil else { return }
            let timer = Timer(timeInterval: 1, repeats: true) { [weak self] _ in
                MainActor.assumeIsolated {
                    guard let self, TabSidebarModel.shouldRunAgeTimer(
                        viewLoaded: self.isViewLoaded,
                        windowClosing: self.observedWindowIsClosing,
                        activeOnly: SessionManager.shared.config.sidebarActiveOnly,
                        windowVisible: self.view.window?.isVisible == true,
                        viewHidden: self.view.isHiddenOrHasHiddenAncestor,
                        sidebarCollapsed: (self.parent as? TabSplitViewController)?.sidebarCollapsed == true
                    ) else {
                        self?.syncAgeTimer()
                        return
                    }
                    self.refreshAges()
                }
            }
            timer.tolerance = 0.25
            RunLoop.main.add(timer, forMode: .common)
            ageTimer = timer
        } else if let timer = ageTimer {
            timer.invalidate()
            ageTimer = nil
        }
    }

    /// Moves the agent rows' "updated 20s ago" on. Only the shown rows, and only their age:
    /// a status or membership change comes with a full reload.
    func refreshAges(now: Date = Date()) {
        let panes = SessionManager.shared.panes
        let compact = SessionManager.shared.config.sidebarCompact
        let visible = outline.rows(in: outline.visibleRect)
        for row in visible.location..<NSMaxRange(visible) {
            guard let box = outline.item(atRow: row) as? TabBox, let pane = box.tab.pane,
                  let info = panes[pane], let agent = info.agent else { continue }
            let age = AgentPane(pane: pane, info: info, agent: agent, controller: nil, hidden: nil).activityAge(now: now)
            guard age != box.tab.trailingDetail else { continue }
            box.tab.trailingDetail = age
            (outline.view(atColumn: 0, row: row, makeIfNecessary: false) as? TabRowView)?
                .configure(box.tab, compact: compact, truncateTail: true)
        }
    }

    // MARK: Model

    /// Opens the same picker as the native tab strip's workspace button.
    @objc private func showWorkspaceMenu(_ sender: NSButton) {
        WorkspacePicker.shared.toggle(relativeTo: sender)
    }

    @objc private func showHostsPopover(_ sender: NSButton) {
        SidebarHostsPopover.shared.toggle(relativeTo: sender)
    }

    /// The top row: where the window's workspace runs, and the hosts button (hidden while there
    /// is no other host to list and the list by host is off).
    /// Listed by host, it names what is listed (every host, or the one host and its state) and
    /// opens the hosts choice in place of the workspace picker, as every workspace is listed.
    private func syncTopRow(_ shown: Workspace?, config: AppConfig) {
        var title: String, symbol: String, tip: String, action: Selector
        if config.sidebarByHost {
            let sm = SessionManager.shared
            let hosts = SidebarHosts.hosts(remotes: config.remoteNames, workspaceHosts: sm.workspaces.map(\.host))
            let only = SidebarHosts.effectiveFilter(config.sidebarHost, hosts: hosts)
            title = only.map(SidebarHosts.title) ?? "All Hosts"
            if let state = only.flatMap(Self.hostState) { title += " · \(state)" }
            symbol = only.map { config.hostSymbol(for: $0) } ?? "square.stack.3d.up"
            tip = "Hosts"
            action = #selector(showHostsPopover(_:))
        } else {
            let host = shown?.host ?? controller?.host ?? localHost
            title = SidebarHosts.title(host)
            symbol = config.hostSymbol(for: host)
            tip = shown.map { "Workspace \($0.name) · Workspaces (⌘⇧O)" } ?? "Workspaces (⌘⇧O)"
            action = #selector(showWorkspaceMenu(_:))
        }
        if workspaceButton.title != title { workspaceButton.title = title }
        if workspaceButton.toolTip != tip { workspaceButton.toolTip = tip }
        workspaceButton.action = action
        if hostIcon.image?.accessibilityDescription != symbol {
            hostIcon.image = NSImage(systemSymbolName: symbol, accessibilityDescription: symbol)
        }
        hostsButton.isHidden = config.remoteNames.isEmpty || config.sidebarByHost
        if hostsButton.image == nil {
            hostsButton.image = NSImage(systemSymbolName: "square.stack.3d.up", accessibilityDescription: "Hosts")
        }
    }

    /// How far the tab list is scrolled.
    var scrollOffset: NSPoint {
        get { outline.enclosingScrollView?.contentView.bounds.origin ?? .zero }
        set {
            guard let scroll = outline.enclosingScrollView else { return }
            scroll.contentView.scroll(to: newValue)
            scroll.reflectScrolledClipView(scroll.contentView)
        }
    }

    /// Tabs in the order the sidebar lists them: grouped by repository, the groups in the order
    /// of their first tab, then the rest ("Terminals"); ungrouped, in tab order. Numbers follow
    /// it, so they can change when a tab closes or moves to another repository.
    static func displayOrder(_ windows: [NSWindow]) -> [NSWindow] {
        let live = windows.filter { ($0.windowController as? TerminalWindowController)?.isClosed == false }
        let (pinned, rest) = pinnedFirst(live) { ($0.windowController as! TerminalWindowController).pinned }
        guard groupsByRepo(SessionManager.shared.config) else { return pinned + rest }
        return pinned + listingOrder(rest) { group(for: $0.windowController as! TerminalWindowController)?.key }
    }

    static func displayOrder(_ tabs: [TabItem]) -> [TabItem] {
        let live = tabs.filter { !$0.isClosed && $0.windowController?.isClosed == false }
        let (pinned, rest) = pinnedFirst(live) { $0.pinned }
        guard groupsByRepo(SessionManager.shared.config) else { return pinned + rest }
        return pinned + listingOrder(rest) { group(for: $0)?.key }
    }

    static func pinnedFirst<T>(_ items: [T], isPinned: (T) -> Bool) -> (pinned: [T], rest: [T]) {
        TabSidebarModel.pinnedFirst(items, isPinned: isPinned)
    }

    static let pinnedKey = TabSidebarModel.pinnedKey

    /// The activity list's statuses, most urgent first, with their headings.
    static let activityStatuses: [(AgentStatus, String)] = TabSidebarModel.activityStatuses

    /// The activity list's groups after the pinned tabs: the agents' rows under their status, in
    /// the order given (so a status change moves only that row), then the tabs' rows. Empty
    /// groups are left for the caller to drop.
    static func activityGroups(agents: [SidebarTab], tabs: [SidebarTab]) -> [SidebarGroup] {
        var groups = activityStatuses.map { status, name -> SidebarGroup in
            let g = SidebarGroup(name: name, key: "activity:\(status.rawValue)")
            g.tabs = agents.filter { $0.status == status }
            return g
        }
        let rest = SidebarGroup(name: "Tabs", key: "activity:tabs")
        rest.tabs = tabs
        groups.append(rest)
        return groups
    }

    /// An agent's row in the activity list: what it is doing before where it runs, so that stays
    /// visible in a narrow sidebar. `workspace` names a workspace other than this window's.
    static func agentRow(_ a: AgentPane, selected: Bool, workspace: String?) -> SidebarTab {
        var row = SidebarTab(controller: a.controller,
                             title: a.title,
                             subtitle: [a.statusDetail, a.hostLabel, a.place, workspace].compactMap { $0 }
                                 .joined(separator: " · "),
                             status: a.agent.status,
                             shortcut: nil,
                             trailingDetail: a.activityAge(),
                             selected: selected,
                             icon: PaneIcon(a.info))
        row.progress = TerminalView.shownProgress(a.info)
        row.active = true
        row.pane = a.pane
        return row
    }

    /// A tab's own row in the activity list, besides its agents' rows: when a pane without an
    /// agent row reports progress (the bar then is that pane's), or when it is the selected tab
    /// and its focused pane has no agent row. Nil when it has no row.
    static func activityTabRow(_ tab: SidebarTab, panes: [PaneKey], focused: PaneKey, listed: Set<PaneKey>,
                               info: [PaneKey: PaneInfo]) -> SidebarTab? {
        var row = tab
        row.progress = TabSidebarModel.activityTabProgress(focused: focused, panes: panes,
                                                             listedAgentPanes: listed, info: info)
        guard row.progress != nil || (tab.selected && !listed.contains(focused)) else { return nil }
        return row
    }

    /// The panes of the tab a row shows, and its focused one.
    private static func panes(of tab: SidebarTab) -> (ids: [PaneKey], focused: PaneKey)? {
        if let t = tab.tab { return (t.content.paneIds, t.focusedPane) }
        if let c = tab.controller { return (c.content.paneIds, c.focusedPane) }
        guard let h = tab.hidden, let ws = SessionManager.shared.workspace(h.workspace),
              ws.hiddenTabs.indices.contains(h.index) else { return nil }
        let t = ws.hiddenTabs[h.index]
        return (t.panes, t.focusedKey)
    }

    /// `window.sidebar_active_only`: what needs a look. Every agent that isn't idle, in any
    /// window or workspace, one row per pane under its status; then the tabs of `listed` that
    /// `activityTabRow` keeps.
    private func activityGroups(listed: [SidebarGroup], shown: Workspace?, host only: HostId?,
                                panes info: [PaneKey: PaneInfo]) -> [SidebarGroup] {
        let sm = SessionManager.shared
        var agents = sm.agentPanes(first: controller).filter { $0.agent.status != .idle }
        if let only { agents = agents.filter { $0.pane.host == only } }
        if sm.config.sidebarByHost {
            // As in the list by host: a host that is not connected lists nothing but the
            // workspace this window shows, as what it last reported is stale.
            agents = agents.filter { a in
                Self.hostState(a.pane.host) == nil || (a.hidden?.id ?? a.controller?.workspaceID) == shown?.id
            }
        }
        if sm.config.sidebarAllWorkspaces || sm.config.sidebarByHost {
            // By host when listed by host, then by workspace in the tab list's order, so a
            // switch moves none.
            let hosts = sm.config.sidebarByHost
                ? SidebarHosts.hosts(remotes: sm.config.remoteNames, workspaceHosts: sm.workspaces.map(\.host)) : []
            agents = TabSidebarModel.sortActivityAgents(
                agents,
                byHost: sm.config.sidebarByHost,
                hostOrder: hosts,
                workspaceOrder: sm.workspaces.map(\.id),
                hostOf: \.pane.host,
                workspaceOf: { $0.hidden?.id ?? $0.controller?.workspaceID }
            )
        }
        let rows = agents.map { a -> SidebarTab in
            let ws = a.hidden ?? a.controller.flatMap { sm.workspace($0.workspaceID) }
            let isSelected = (a.tab != nil ? a.tab === controller?.selectedTab : (a.controller != nil && a.controller === controller))
                && controller?.focusedPane == a.pane
            return Self.agentRow(a, selected: isSelected,
                                 workspace: ws.flatMap { $0.id == shown?.id ? nil : $0.name })
        }
        let listedPanes = Set(rows.compactMap(\.pane))
        var tabs: [SidebarTab] = []
        for g in listed {
            for tab in g.tabs {
                guard let (ids, focused) = Self.panes(of: tab),
                      var row = Self.activityTabRow(tab, panes: ids, focused: focused, listed: listedPanes, info: info)
                else { continue }
                if g.elsewhere {
                    let name = g.workspace.flatMap { sm.workspace($0) }.map(Self.heading) ?? g.name
                    row.subtitle = [row.subtitle, name].compactMap { $0 }.joined(separator: " · ")
                }
                tabs.append(row)
            }
        }
        return Self.activityGroups(agents: rows, tabs: tabs)
    }

    private static func pinnedElsewhere(_ tab: SidebarTab, of ws: Workspace) -> SidebarTab {
        var tab = tab
        tab.subtitle = [tab.subtitle, heading(ws)].compactMap { $0 }.joined(separator: " · ")
        return tab
    }

    /// Whether the window's tabs are listed under their repository: every workspace's tabs are
    /// listed under the workspace instead.
    static func groupsByRepo(_ config: AppConfig) -> Bool {
        TabSidebarModel.groupsByRepo(
            groupByRepo: config.sidebarGroupByRepo,
            allWorkspaces: config.sidebarAllWorkspaces,
            byHost: config.sidebarByHost
        )
    }

    /// `items` grouped by `key`: the groups in the order of their first item, then the items
    /// without one.
    static func listingOrder<T>(_ items: [T], key: (T) -> String?) -> [T] {
        TabSidebarModel.listingOrder(items, key: key)
    }

    /// Whether a tab with these panes has something going on: an agent that isn't idle, or a
    /// program reporting progress. `window.sidebar_active_only` lists only these (and the
    /// selected tab).
    static func isActive(_ panes: [PaneKey], info: [PaneKey: PaneInfo], progress: ProgressReport?) -> Bool {
        TabSidebarModel.isActive(panes, info: info, progress: progress)
    }

    /// The status a tab shows: the most urgent of its panes' agents, among the states that
    /// mark tabs.
    static func status(_ panes: [PaneKey], info: [PaneKey: PaneInfo], config: AppConfig) -> AgentStatus? {
        TabSidebarModel.status(panes, info: info, showsPaneIndicator: { config.notice(for: $0).tabIndicator })
    }

    private static func makeTabRow(
        controller: TerminalWindowController?,
        tabItem: TabItem?,
        host: HostId,
        title: String,
        focused: PaneKey,
        paneIds: [PaneKey],
        shortcut: Int?,
        selected: Bool,
        muted: Bool = false,
        unread: Bool = false,
        handoffID: String?,
        hidden: HiddenTab? = nil,
        info panes: [PaneKey: PaneInfo],
        config: AppConfig
    ) -> SidebarTab {
        let info = panes[focused]
        // Remote paths are the host's, not abbreviated against this Mac's home.
        let dir = info?.cwd.map { host == localHost ? abbreviatePath($0) : "\(host):\($0)" }
        let behind: [PaneIcon] = paneIds.lazy.filter { $0 != focused }.prefix(PaneIcon.maxBehind)
            .map { PaneIcon(panes[$0]) }
        var tab = SidebarTab(controller: controller,
                             title: title,
                             subtitle: dir,
                             status: status(paneIds, info: panes, config: config),
                             shortcut: shortcut,
                             selected: selected,
                             icon: PaneIcon(info),
                             behind: behind,
                             hidden: hidden,
                             muted: muted,
                             unread: unread,
                             tab: tabItem)
        tab.progress = progress(focused: focused, panes: paneIds, info: panes)
        tab.active = isActive(paneIds, info: panes, progress: tab.progress)
        if let g = info?.git {
            tab.branch = host == localHost ? g.branch : "\(host) · \(g.branch)"
            tab.added = g.added
            tab.removed = g.removed
        }
        if let branch = handoffBranch(handoffID) { tab.branch = branch }
        return tab
    }

    /// The row of a window's tab.
    private static func row(_ t: TabItem, shortcut: Int?, selected: Bool,
                            info panes: [PaneKey: PaneInfo], config: AppConfig) -> SidebarTab {
        makeTabRow(controller: t.windowController,
                   tabItem: t,
                   host: t.host,
                   title: t.titleOverride ?? panes[t.focusedPane]?.displayTitle ?? "Thurm",
                   focused: t.focusedPane,
                   paneIds: t.content.paneIds,
                   shortcut: shortcut,
                   selected: selected,
                   muted: t.muted,
                   unread: t.unread,
                   handoffID: t.handoffID,
                   info: panes,
                   config: config)
    }

    /// A handoff tab's branch line: where it runs, and whether its work came back.
    private static func handoffBranch(_ id: String?) -> String? {
        guard let h = id.flatMap({ Remotes.shared.handoffs[$0] }) else { return nil }
        return "\(h.host) · \(h.branch)" + (Remotes.shared.handoffErrors[h.id] != nil ? " · fetch failed" : "")
    }

    /// The row of `ws`'s `index`th tab, which no window shows: as its window would show it, so
    /// switching to the workspace changes nothing in it.
    private static func hiddenRow(_ t: TabLayout, index: Int, of ws: Workspace, cachedTab: TabItem? = nil,
                                  info panes: [PaneKey: PaneInfo], config: AppConfig) -> SidebarTab {
        let focused = t.focusedKey
        return makeTabRow(controller: nil,
                          tabItem: cachedTab,
                          host: ws.host,
                          title: t.title ?? panes[focused]?.displayTitle ?? "Thurm",
                          focused: focused,
                          paneIds: t.panes,
                          shortcut: nil,
                          selected: false,
                          muted: cachedTab?.muted ?? (t.muted == true),
                          unread: cachedTab?.unread ?? (t.unread == true),
                          handoffID: t.handoff,
                          hidden: HiddenTab(workspace: ws.id, index: index),
                          info: panes,
                          config: config)
    }

    /// A workspace's header, the same whether this window shows it or not: its name, and a
    /// remote workspace's host.
    static func heading(_ ws: Workspace) -> String {
        TabSidebarModel.workspaceHeading(name: ws.name, host: ws.host, isRemote: ws.isRemote)
    }

    /// What a workspace's group keeps its collapsed state under.
    private static func collapseKey(_ ws: Workspace) -> String { "workspace:\(ws.id)" }

    /// The group of a workspace this window does not show, under `name`: its tabs as the window
    /// showing it lists them, or its hidden tabs; pinned tabs are under Pinned.
    private static func workspaceGroup(_ ws: Workspace, name: String, info panes: [PaneKey: PaneInfo],
                                       config: AppConfig) -> SidebarGroup {
        let sm = SessionManager.shared
        let g = SidebarGroup(name: name, key: collapseKey(ws), elsewhere: true, workspace: ws.id)
        if let shownIn = sm.controllerShowing(ws) {
            g.tabs = sm.windowTabs(of: shownIn).filter { !$0.pinned }.map {
                row($0, shortcut: nil, selected: false, info: panes, config: config)
            }
        } else {
            let cached = ws.cachedTabs
            g.tabs = ws.hiddenTabs.enumerated().filter { $0.element.pinned != true }.map {
                let cachedItem = (cached?.indices.contains($0.offset) == true) ? cached?[$0.offset] : nil
                return hiddenRow($0.element, index: $0.offset, of: ws, cachedTab: cachedItem,
                                 info: panes, config: config)
            }
        }
        return g
    }

    /// A workspace's name under its host's header: without the host's name in front, which
    /// names the workspaces made on a remote host after its first ("devbox-quiet-otter").
    static func nameUnderHost(_ ws: Workspace) -> String {
        TabSidebarModel.workspaceNameUnderHost(name: ws.name, host: ws.host, isRemote: ws.isRemote)
    }

    /// Whether the daemon is connected to a remote host (replaced in tests).
    static var isConnected: (HostId) -> Bool = { Core.shared.isConnected($0) }

    /// A host's state on its header in the list by host: nil while it is connected.
    static func hostState(_ host: HostId) -> String? {
        guard host != localHost, !isConnected(host) else { return nil }
        guard SessionManager.shared.config.remoteNames.contains(host) else { return "not configured" }
        return Remotes.shared.phaseLabel(host)
    }

    /// The group a tab is listed under: its repository ("devbox · repo" on a remote host), or
    /// for a handoff tab the local repository it came from.
    static func group(for tab: TabItem) -> (key: String, name: String)? {
        if let h = tab.handoffID.flatMap({ Remotes.shared.handoffs[$0] }) {
            return (h.repo, (h.repo as NSString).lastPathComponent)
        }
        return group(for: tab.focusedPane)
    }

    static func group(for c: TerminalWindowController) -> (key: String, name: String)? {
        group(for: c.selectedTab)
    }

    static func group(for pane: PaneKey) -> (key: String, name: String)? {
        TabSidebarModel.repoGroup(for: pane, gitRoot: SessionManager.shared.panes[pane]?.git?.root)
    }

    /// One tab addressable by `Cmd+1…9` when the sidebar lists multiple workspaces or hosts.
    enum ShortcutTarget: Equatable {
        case live(TabItem)
        case hidden(HiddenTab)

        static func == (a: Self, b: Self) -> Bool {
            switch (a, b) {
            case (.live(let x), .live(let y)): return x === y
            case (.hidden(let x), .hidden(let y)): return x == y
            default: return false
            }
        }
    }

    /// Tabs in the order `Cmd+1…9` selects them while `window.sidebar_by_host` or
    /// `window.sidebar_all_workspaces` is enabled (matching the top-to-bottom sidebar listing,
    /// before `window.sidebar_active_only` filtering).
    static func shortcutTargets(for controller: TerminalWindowController) -> [ShortcutTarget] {
        let sm = SessionManager.shared
        let (order, _, _) = buildGroups(for: controller, config: sm.config, panes: sm.panes)
        return order.flatMap(\.flattened)
            .filter { $0.host == nil }
            .flatMap(\.tabs)
            .compactMap { row in
                if let hidden = row.hidden { return .hidden(hidden) }
                if let tab = row.tab ?? row.controller?.selectedTab { return .live(tab) }
                return nil
            }
    }

    /// Builds the ordered sidebar groups (before `sidebarActiveOnly` filtering) and stamps
    /// `⌘1…9` shortcuts onto the rows. Shared by `reload()` and `shortcutTargets(for:)` so the
    /// displayed shortcut badges always match `Cmd+1…9`.
    private static func buildGroups(for controller: TerminalWindowController, config: AppConfig,
                                    panes: [PaneKey: PaneInfo])
        -> (order: [SidebarGroup], shownWorkspace: Workspace?, hostFilter: HostId?)
    {
        let sm = SessionManager.shared
        let shownWorkspace = sm.workspace(controller.workspaceID)
        let tabItems = controller.orderedTabItems
        let byRepo = Self.groupsByRepo(config)
        let crossWorkspaceShortcuts = config.sidebarByHost || config.sidebarAllWorkspaces
        var byRoot: [String: SidebarGroup] = [:]
        var order: [SidebarGroup] = []
        let pinned = SidebarGroup(name: "Pinned", key: Self.pinnedKey)
        // Every workspace listed: this window's tabs under its workspace (under its host, the
        // workspace's name is enough).
        let other = config.sidebarByHost
            ? SidebarGroup(name: shownWorkspace.map(Self.nameUnderHost) ?? "Tabs", key: shownWorkspace.map(Self.collapseKey))
            : config.sidebarAllWorkspaces
            ? SidebarGroup(name: shownWorkspace.map(Self.heading) ?? "Tabs", key: shownWorkspace.map(Self.collapseKey))
            : SidebarGroup(name: "Terminals")
        for (index, t) in tabItems.enumerated() where !t.isClosed {
            let shortcut = crossWorkspaceShortcuts ? nil : tabShortcut(index: index, count: tabItems.count)
            let tab = Self.row(t, shortcut: shortcut,
                               selected: t === controller.selectedTab, info: panes, config: config)
            if t.pinned {
                pinned.tabs.append(tab)
            } else if byRepo, let (key, name) = Self.group(for: t) {
                let group = byRoot[key] ?? {
                    let n = SidebarGroup(name: name)
                    byRoot[key] = n
                    order.append(n)
                    return n
                }()
                group.tabs.append(tab)
            } else {
                other.tabs.append(tab)
            }
        }
        for ws in sm.workspaces where ws.id != shownWorkspace?.id {
            if let shownIn = sm.controllerShowing(ws) {
                pinned.tabs += sm.windowTabs(of: shownIn).filter(\.pinned).map {
                    Self.pinnedElsewhere(Self.row($0, shortcut: nil, selected: false, info: panes, config: config), of: ws)
                }
            } else {
                let cached = ws.cachedTabs
                pinned.tabs += ws.hiddenTabs.enumerated().filter { $0.element.pinned == true }.map {
                    let cachedItem = (cached?.indices.contains($0.offset) == true) ? cached?[$0.offset] : nil
                    return Self.pinnedElsewhere(
                        Self.hiddenRow($0.element, index: $0.offset, of: ws, cachedTab: cachedItem,
                                       info: panes, config: config),
                        of: ws)
                }
            }
        }
        var hostFilter: HostId?
        if config.sidebarByHost {
            let sections = SidebarHosts.sections(remotes: config.remoteNames,
                                                 workspaces: sm.workspaces.map { ($0.id, $0.host) },
                                                 shown: shownWorkspace?.id, filter: config.sidebarHost,
                                                 state: Self.hostState)
            // The one host listed, as the top of the sidebar names it: none for a host that is gone,
            // also when This Mac is the only host left.
            hostFilter = SidebarHosts.effectiveFilter(config.sidebarHost,
                                                      hosts: SidebarHosts.hosts(remotes: config.remoteNames,
                                                                                workspaceHosts: sm.workspaces.map(\.host)))
            if shownWorkspace == nil { order.append(other) }
            for section in sections {
                let g = SidebarGroup(name: SidebarHosts.title(section.host), key: "host:\(section.host)",
                                     host: section.host)
                g.state = section.state
                g.subgroups = section.workspaces.compactMap { id -> SidebarGroup? in
                    if id == shownWorkspace?.id { return other }
                    return sm.workspace(id).map {
                        Self.workspaceGroup($0, name: Self.nameUnderHost($0), info: panes, config: config)
                    }
                }.filter { !$0.tabs.isEmpty }
                if section.offersNewWorkspace { g.newWorkspace = NewWorkspaceBox(host: section.host) }
                // A host's only workspace needs no name of its own, nor its first one named after
                // it (a remote host's first workspace is); nor the one host listed, unless nothing
                // is under it: its header then is its only row, with its state.
                if let first = g.subgroups.first, g.subgroups.count == 1 || first.name == section.host {
                    first.headless = true
                }
                g.headless = hostFilter != nil && (!g.subgroups.isEmpty || g.newWorkspace != nil)
                order.append(g)
            }
        } else if config.sidebarAllWorkspaces {
            // The workspaces in the order they were made, so switching to one moves nothing.
            if !sm.workspaces.contains(where: { $0.id == shownWorkspace?.id }) { order.append(other) }
            for ws in sm.workspaces {
                guard ws.id != shownWorkspace?.id else {
                    order.append(other)
                    continue
                }
                order.append(Self.workspaceGroup(ws, name: Self.heading(ws), info: panes, config: config))
            }
        } else if !other.tabs.isEmpty {
            order.append(other)
        }
        order.insert(pinned, at: 0)
        if crossWorkspaceShortcuts {
            let leaves = order.flatMap(\.flattened).filter { $0.host == nil }
            let total = leaves.reduce(0) { $0 + $1.tabs.count }
            var pos = 0
            for g in leaves {
                for i in g.tabs.indices {
                    g.tabs[i].shortcut = tabShortcut(index: pos, count: total)
                    pos += 1
                }
            }
        }
        return (order, shownWorkspace, hostFilter)
    }

    func reload() {
        defer { syncAgeTimer() }
        guard isViewLoaded, let controller, controller.window != nil else { return }
        if holdReloads {
            reloadHeld = true
            return
        }
        reloadCount += 1
        let sm = SessionManager.shared
        let config = sm.config
        let panes = sm.panes
        var (order, shownWorkspace, hostFilter) = Self.buildGroups(for: controller, config: config, panes: panes)
        syncTopRow(shownWorkspace, config: config)
        usage.reload()
        if config.sidebarActiveOnly, let pinned = order.first {
            let listed = order.flatMap(\.flattened).filter { $0 !== pinned && $0.host == nil }
            order = [pinned] + activityGroups(listed: listed, shown: shownWorkspace, host: hostFilter, panes: panes)
        }
        // A host's header stays without rows: it shows the host's state, or offers a workspace.
        order.removeAll { $0.host == nil && $0.tabs.isEmpty }
        let all = order.flatMap(\.flattened), leaves = all.filter { $0.host == nil }
        let names = all.map {
            [$0.key, $0.name, $0.host.map { config.hostSymbol(for: $0) } ?? "",
             $0.state ?? "", $0.newWorkspace?.host ?? "", $0.headless ? "-" : ""]
        }
        let tabs = leaves.map(\.tabs)
        let theme = config.theme
        let themeIcons = config.themeIcons
        let displayP3 = config.displayP3
        let compact = config.sidebarCompact
        let displayPrefs = DisplayAccessibilityPreferences.current
        let plan = TabSidebarModel.reloadPlan(
            previousNames: shown?.names,
            newNames: names,
            sameTheme: shown?.theme == theme
                && shown?.themeIcons == themeIcons
                && shown?.displayP3 == displayP3
                && shown?.displayPrefs == displayPrefs,
            sameCompact: shown?.compact == compact,
            previousIDs: shown?.tabs.map(Self.identities),
            newIDs: tabs.map(Self.identities),
            previousTabs: shown?.tabs,
            newTabs: tabs
        )
        switch plan {
        case .noChange, .inPlaceUpdate:
            for (g, newGroup) in zip(groups.flatMap(\.flattened), all) {
                g.elsewhere = newGroup.elsewhere
                g.workspace = newGroup.workspace
            }
            // The same tabs in the same places, so only a title, status or branch changed:
            // reconfigure those rows. reloadData would rebuild every row view, and a working
            // agent retitles its tab several times a second.
            if plan == .inPlaceUpdate {
                shown = (names, tabs, theme, themeIcons, displayP3, compact, displayPrefs)
                for (g, new) in zip(groups.flatMap(\.flattened).filter { $0.host == nil }, tabs) {
                    g.tabs = new
                    for (box, tab) in zip(g.boxes, new) where box.tab != tab {
                        // A program reports progress many times a second: move only the bar.
                        let progressOnly = tab.differsInProgressOnly(from: box.tab)
                        box.tab = tab
                        let row = outline.row(forItem: box)
                        guard row >= 0,
                              let view = outline.view(atColumn: 0, row: row, makeIfNecessary: false) as? TabRowView
                        else { continue }
                        if progressOnly {
                            view.setProgress(tab.progress)
                        } else {
                            view.showsHoverCard = tab.pane == nil && tab.controller != nil
                            view.configure(tab, compact: compact, truncateTail: tab.pane != nil)
                        }
                    }
                }
            }
        case .fullReload:
            let savedScroll = scrollOffset
            shown = (names, tabs, theme, themeIcons, displayP3, compact, displayPrefs)
            for g in leaves { g.boxes = g.tabs.map { TabBox($0, group: g) } }
            groups = order
            // Every workspace listed: each under its name, also when the others have no tabs to
            // show. The activity list: each status under its name, also when it is the only one.
            showHeaders = TabSidebarModel.shouldShowHeaders(
                activeOnly: config.sidebarActiveOnly,
                allWorkspaces: config.sidebarAllWorkspaces,
                byHost: config.sidebarByHost,
                groupCount: groups.count,
                firstGroupKey: groups.first?.key
            )
            rootItems = showHeaders ? groups.flatMap(\.shown) : groups.first?.boxes ?? []
            outline.reloadData()
            // Every group open first, so a workspace under a collapsed host keeps its own state.
            let collapsed = Self.collapsed, headed = all.filter { !$0.headless }
            restoringExpansion = true
            for g in headed { outline.expandItem(g) }
            for g in headed.reversed() where collapsed.contains(g.key) { outline.collapseItem(g) }
            restoringExpansion = false
            if savedScroll != .zero, let scroll = outline.enclosingScrollView {
                outline.layoutSubtreeIfNeeded()
                let constrained = scroll.contentView.constrainBoundsRect(
                    NSRect(origin: savedScroll, size: scroll.contentView.bounds.size)
                ).origin
                scrollOffset = constrained
            }
        }
        // Select the row of this window's tab, also when the rows are unchanged: a click on
        // another tab's row selected that row here, and this window's tab is the one shown again.
        // An agent row goes before its tab's row (a pinned tab's, say): it is the pane in focus.
        let selected = (0..<outline.numberOfRows).filter { (outline.item(atRow: $0) as? TabBox)?.tab.selected == true }
        let current = selected.first { (outline.item(atRow: $0) as? TabBox)?.tab.pane != nil } ?? selected.first
        // Not while the keyboard is on the new-workspace row, which Return then opens.
        let onNewWorkspace = outline.window?.firstResponder === outline
            && outline.selectedRow >= 0 && outline.item(atRow: outline.selectedRow) is NewWorkspaceBox
        if let row = current, outline.selectedRow != row, !onNewWorkspace {
            outline.selectRowIndexes([row], byExtendingSelection: false)
        }
    }

    /// Updates only the progress bar (and cached `progress`/`active` model state) for rows
    /// containing `key` without rebuilding sidebar groups or running a full `reload()`.
    /// Returns `false` when the sidebar is not ready or row membership may have changed
    /// (e.g. under `sidebarActiveOnly`), signalling the caller to run `refreshSidebars()`.
    func updateProgress(for key: PaneKey) -> Bool {
        guard isViewLoaded, !holdReloads, let s = shown else { return false }
        let sm = SessionManager.shared
        let config = sm.config
        let panes = sm.panes
        let leafGroups = groups.flatMap(\.flattened).filter { $0.host == nil }
        guard leafGroups.count == s.tabs.count else { return false }
        let listedAgentPanes = config.sidebarActiveOnly
            ? Set(leafGroups.flatMap(\.boxes).compactMap(\.tab.pane))
            : []
        var updatedTabs = s.tabs
        var matchedAny = false
        for (leafIdx, group) in leafGroups.enumerated() {
            guard group.boxes.count == group.tabs.count,
                  group.boxes.count == updatedTabs[leafIdx].count
            else { return false }
            for rowIdx in group.boxes.indices {
                let box = group.boxes[rowIdx]
                let newProgress: ProgressReport?
                let newActive: Bool
                if let pane = box.tab.pane {
                    guard pane == key else { continue }
                    matchedAny = true
                    newProgress = TerminalView.shownProgress(panes[key])
                    newActive = box.tab.active
                } else {
                    let targetTab: (focused: PaneKey, panes: [PaneKey])
                    if let tabItem = box.tab.tab {
                        guard !tabItem.isClosed else { return false }
                        targetTab = (tabItem.focusedPane, tabItem.content.paneIds)
                    } else if let hidden = box.tab.hidden {
                        guard let ws = sm.workspace(hidden.workspace),
                              ws.hiddenTabs.indices.contains(hidden.index)
                        else { return false }
                        let layout = ws.hiddenTabs[hidden.index]
                        targetTab = (layout.focusedKey, layout.panes)
                    } else {
                        return false
                    }
                    guard targetTab.panes.contains(key) else { continue }
                    if config.sidebarActiveOnly && group.key == "activity:tabs" {
                        guard !listedAgentPanes.contains(key) else { continue }
                        newProgress = TabSidebarModel.activityTabProgress(
                            focused: targetTab.focused,
                            panes: targetTab.panes,
                            listedAgentPanes: listedAgentPanes,
                            info: panes
                        )
                    } else {
                        newProgress = Self.progress(focused: targetTab.focused, panes: targetTab.panes, info: panes)
                    }
                    matchedAny = true
                    newActive = Self.isActive(targetTab.panes, info: panes, progress: newProgress)
                }
                if TabSidebarModel.shouldRebuildForProgressUpdate(
                    activeOnly: config.sidebarActiveOnly,
                    oldProgress: box.tab.progress,
                    newProgress: newProgress,
                    oldActive: box.tab.active,
                    newActive: newActive
                ) {
                    return false
                }
                if box.tab.progress != newProgress || box.tab.active != newActive {
                    box.tab.progress = newProgress
                    box.tab.active = newActive
                    group.tabs[rowIdx].progress = newProgress
                    group.tabs[rowIdx].active = newActive
                    updatedTabs[leafIdx][rowIdx].progress = newProgress
                    updatedTabs[leafIdx][rowIdx].active = newActive
                    let row = outline.row(forItem: box)
                    if row >= 0 {
                        (outline.view(atColumn: 0, row: row, makeIfNecessary: false) as? TabRowView)?
                            .setProgress(newProgress)
                    }
                }
            }
        }
        if !matchedAny && config.sidebarActiveOnly && TerminalView.shownProgress(panes[key]) != nil {
            return false
        }
        shown = (s.names, updatedTabs, s.theme, s.themeIcons, s.displayP3, s.compact, s.displayPrefs)
        return true
    }

    /// The progress a tab's row shows. One bar for the whole tab: the focused pane's, as that is
    /// the pane the tab is named after; else the first other pane (in split order) that reports
    /// one, so a build left running in a split still shows.
    static func progress(focused: PaneKey, panes: [PaneKey], info: [PaneKey: PaneInfo]) -> ProgressReport? {
        TabSidebarModel.progress(focused: focused, panes: panes, info: info)
    }

    /// What a row stands for: the tab object (stable across active/cached workspace transitions),
    /// the agent pane, or the hidden tab layout.
    private struct RowID: Equatable {
        let tab: ObjectIdentifier?
        let pane: PaneKey?
        let hidden: HiddenTab?
    }

    /// The identity of each row in a group.
    private static func identities(_ group: [SidebarTab]) -> [RowID] {
        group.map {
            if let t = $0.tab {
                return RowID(tab: ObjectIdentifier(t), pane: $0.pane, hidden: nil)
            }
            return RowID(tab: $0.controller.map(ObjectIdentifier.init), pane: $0.pane, hidden: $0.hidden)
        }
    }

    /// Whether two listings hold the same tabs in the same groups and order, whatever they show.
    static func sameRows<ID: Equatable>(_ a: [[ID]], _ b: [[ID]]) -> Bool {
        TabSidebarModel.sameRows(a, b)
    }
}

extension TabSidebarModel {
    /// The status a tab shows: the most urgent of its panes' agents, among the panes whose
    /// notification state shows a tab indicator.
    static func status(_ panes: [PaneKey], info: [PaneKey: PaneInfo],
                       showsPaneIndicator: (PaneInfo) -> Bool) -> AgentStatus? {
        var status: AgentStatus?
        for id in panes {
            if let pane = info[id], let a = pane.agent, showsPaneIndicator(pane),
               status == nil || a.status.urgency > status!.urgency {
                status = a.status
            }
        }
        return status
    }
}
