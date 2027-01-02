import AppKit
import Combine
import QuartzCore

/// Small colored dot shown in the native tab (window.tab.accessoryView) for agent status:
/// Working = blue, Idle = gray, NeedsInput = orange, Done (unseen) = green, Error (unseen) = red.
@MainActor
final class AgentDotView: NSView {
    var status: AgentStatus? {
        didSet {
            if status != oldValue { refresh() }
        }
    }

    override init(frame frameRect: NSRect) {
        super.init(frame: frameRect)
        wantsLayer = true
        layer?.cornerRadius = frameRect.width / 2
        translatesAutoresizingMaskIntoConstraints = false
        widthAnchor.constraint(equalToConstant: frameRect.width).isActive = true
        heightAnchor.constraint(equalToConstant: frameRect.height).isActive = true
    }

    required init?(coder: NSCoder) {
        fatalError("init(coder:) is not supported")
    }

    override var intrinsicContentSize: NSSize { frame.size }

    /// Repaints in the current theme's status colors, after a config reload.
    func applyTheme() {
        refresh()
    }

    private func refresh() {
        guard let layer = layer else { return }
        layer.backgroundColor = status?.color.cgColor ?? NSColor.clear.cgColor
        switch status {
        case .some(.working): toolTip = "Agent working"
        case .some(.needsInput): toolTip = "Agent needs input"
        case .some(.done): toolTip = "Agent finished"
        case .some(.error): toolTip = "Agent failed"
        case .some(.idle): toolTip = "Agent idle"
        case .none: toolTip = nil
        }
    }
}

/// One tab's split tree and metadata, independent of any NSWindow.
///
/// In sidebar mode (`config.sidebarTabs == true`), a single regular `TerminalWindowController`
/// hosts all tabs of the active workspace as `TabItem`s and swaps the selected tab's
/// `TabContentView` inside `TabSplitViewController` in place — eliminating per-tab `NSWindow`,
/// `NSToolbar`, and `TabSidebarViewController` churn on tab and workspace switches. Background
/// workspaces cache their live `[TabItem]`s as well.
///
/// In native-tab mode (`config.sidebarTabs == false`) and for the quick terminal (`isQuick`),
/// each `TerminalWindowController` hosts a single `TabItem`.
@MainActor
final class TabItem {
    private static var nextDragID: UInt64 = 1

    /// Stable process-local identifier used for sidebar drag-and-drop.
    let dragID: UInt64
    let content: TabContentView
    /// The window currently hosting this tab (nil while parked in a background workspace or closed).
    weak var windowController: TerminalWindowController?
    /// Set once this tab has closed and its views have been detached.
    var isClosed = false {
        didSet {
            if isClosed != oldValue {
                SessionManager.shared.invalidateLiveTabIndex()
            }
        }
    }
    /// `SessionManager.configGeneration` last applied to `content`.
    var appliedConfigGeneration: UInt64

    /// User-supplied title (layout `title`); nil follows the focused pane.
    var titleOverride: String? {
        didSet {
            guard titleOverride != oldValue else { return }
            if let c = windowController {
                if c.selectedTab === self {
                    c.updateTitle()
                } else {
                    SessionManager.shared.refreshSidebars()
                }
            }
        }
    }

    /// A handoff tab (a remote agent working on a local repository): the handoff's id.
    var handoffID: String? {
        didSet {
            if handoffID != oldValue { SessionManager.shared.refreshSidebars() }
        }
    }

    /// The agent wall (see AgentWall.swift): the tabs its agents came from.
    var wall: [WallOrigin]? {
        didSet { SessionManager.shared.refreshSidebars() }
    }

    /// Multi-agent Compare Arena group id (see CompareArenaView.swift).
    /// Kept separate from `wall` so AgentWall never gathers or tears down Arena tabs.
    var compareGroup: String? {
        didSet {
            if compareGroup != oldValue {
                SessionManager.shared.refreshSidebars()
                windowController?.syncArenaBar()
            }
        }
    }

    var pinned = false {
        didSet {
            if pinned != oldValue { SessionManager.shared.refreshSidebars() }
        }
    }

    var muted = false {
        didSet {
            if muted != oldValue {
                SessionManager.shared.updateDockBadge()
                SessionManager.shared.refreshSidebars()
            }
        }
    }

    var unread = false {
        didSet {
            if !unread { keepUnreadUntilFocusLeavesOrInteracted = false }
            if unread != oldValue {
                SessionManager.shared.updateDockBadge()
                SessionManager.shared.refreshSidebars()
            }
        }
    }

    /// True when the user explicitly marked this tab unread while it was already active/focused,
    /// keeping the unread indicator visible until focus leaves or the user interacts with a pane.
    var keepUnreadUntilFocusLeavesOrInteracted = false

    var inspector = TabInspectorState()

    func applyTodoInspectorCommand(open: Bool?, list: TodoListKey?, host: HostId?) {
        inspector.applyTodoCommand(open: open, list: list, host: host)
    }

    var focusedPane: PaneKey { content.focusedPane }
    var sessionLinkPane: PaneKey? { content.sessionLinkPane }
    var host: HostId { content.host }
    var workspaceID: UInt64 { windowController?.workspaceID ?? 0 }
    var isQuick: Bool { windowController?.isQuick ?? false }
    var isSelected: Bool { windowController?.selectedTab === self }

    init(content: TabContentView, title: String? = nil) {
        dragID = Self.nextDragID
        Self.nextDragID &+= 1
        self.content = content
        self.titleOverride = title
        self.appliedConfigGeneration = SessionManager.shared.configGeneration
        content.tab = self
    }

    convenience init(root: SplitNode, focused: PaneKey, zoomed: PaneKey?,
                     floating: [FloatingPane] = [], floatingBrowsers: [FloatingBrowser] = [],
                     floatingPluginBlocks: [FloatingPluginBlock] = [],
                     floatingOrder: [FloatingSurfaceRef]? = nil,
                     floatingHidden: Bool = false, focusedBrowser: String? = nil,
                     zoomedBrowser: String? = nil, focusedPluginBlock: String? = nil,
                     focusedPluginBlockHost: String? = nil,
                     zoomedPluginBlock: String? = nil, zoomedPluginBlockHost: String? = nil,
                     title: String? = nil) {
        let view = TabContentView(root: root, focused: focused, zoomed: zoomed,
                                  floating: floating, floatingBrowsers: floatingBrowsers,
                                  floatingPluginBlocks: floatingPluginBlocks,
                                  floatingOrder: floatingOrder,
                                  floatingHidden: floatingHidden, focusedBrowser: focusedBrowser,
                                  zoomedBrowser: zoomedBrowser,
                                  focusedPluginBlock: focusedPluginBlock,
                                  focusedPluginBlockHost: focusedPluginBlockHost,
                                  zoomedPluginBlock: zoomedPluginBlock,
                                  zoomedPluginBlockHost: zoomedPluginBlockHost)
        self.init(content: view, title: title)
    }

    convenience init(layout tab: TabLayout) {
        self.init(root: SplitNode(layout: tab.root), focused: tab.focusedKey, zoomed: tab.zoomedKey,
                  floating: tab.floating ?? [], floatingBrowsers: tab.floatingBrowsers ?? [],
                  floatingPluginBlocks: tab.floatingPluginBlocks ?? [],
                  floatingOrder: tab.floatingOrder,
                  floatingHidden: tab.floatingHidden ?? false, focusedBrowser: tab.focusedBrowser,
                  zoomedBrowser: tab.zoomedBrowser, focusedPluginBlock: tab.focusedPluginBlock,
                  focusedPluginBlockHost: tab.focusedPluginBlockHost,
                  zoomedPluginBlock: tab.zoomedPluginBlock,
                  zoomedPluginBlockHost: tab.zoomedPluginBlockHost,
                  title: tab.title)
        adopt(tab)
    }

    func adopt(_ tab: TabLayout, preserveLocalTabFlags: Bool = false) {
        handoffID = tab.handoff
        wall = tab.wall
        pinned = tab.pinned ?? false
        if !preserveLocalTabFlags || tab.muted != nil {
            muted = tab.muted ?? false
        }
        if !preserveLocalTabFlags || tab.unread != nil {
            unread = tab.unread ?? false
        }
        if let pendingInspector = SessionManager.shared.takePendingHiddenTabInspector(for: tab.panes) {
            inspector = pendingInspector
        }
    }

    func tabLayout() -> TabLayout {
        content.tabLayout(title: titleOverride, handoff: handoffID, wall: wall,
                          pinned: pinned, muted: muted, unread: unread)
    }

    func displayTitle(panes: [PaneKey: PaneInfo] = SessionManager.shared.panes) -> String {
        let base: String = {
            if let titleOverride { return titleOverride }
            if content.focusedSurface.isBrowser || content.focusedSurface.isPluginBlock {
                return MinimizedCardChip.title(for: content.focusedSurface)
            }
            return panes[focusedPane]?.displayTitle ?? "Thurm"
        }()
        return host == localHost ? base : "\(host) · \(base)"
    }

    /// Reapplies theme/font metrics if the config changed while this tab was parked or unselected.
    func applyConfigIfNeeded() {
        let gen = SessionManager.shared.configGeneration
        guard appliedConfigGeneration != gen else { return }
        appliedConfigGeneration = gen
        content.applyConfig()
        for view in content.views.values { view.metricsChanged() }
        content.needsDisplay = true
    }
}

/// Hosts one NSWindow (and one TabSplitViewController / TabSidebarViewController in sidebar mode).
///
/// - In sidebar mode (`config.sidebarTabs == true`, regular window): hosts 1..N `TabItem`s of the
///   active workspace and swaps `selectedTab.content` in place.
/// - In native mode (`config.sidebarTabs == false`) and the quick terminal: hosts 1 `TabItem`.
@MainActor
final class TerminalWindowController: NSWindowController, NSWindowDelegate {
    private static var nextAutomationID: UInt64 = 1

    /// Stable process-local identifier for AppleScript / automation (avoids leaking heap pointers).
    let automationID: UInt64

    /// The tabs hosted by this window, in tab order. Never empty while the window is alive.
    private(set) var tabs: [TabItem] {
        didSet { SessionManager.shared.invalidateLiveTabIndex() }
    }
    private(set) var selectedTabIndex: Int = 0

    var selectedTab: TabItem { tabs[selectedTabIndex] }
    var content: TabContentView { selectedTab.content }

    /// User supplied title (layout `title`) of the selected tab; nil follows the focused pane.
    var titleOverride: String? {
        get { selectedTab.titleOverride }
        set { selectedTab.titleOverride = newValue }
    }

    private let dot = AgentDotView(frame: NSRect(x: 0, y: 0, width: 8, height: 8))
    /// "⌘1" … "⌘9" in the native tab, like Ghostty.
    private let shortcutHint: NSTextField = {
        let label = NSTextField(labelWithString: "")
        label.font = .systemFont(ofSize: NSFont.smallSystemFontSize)
        label.textColor = .tertiaryLabelColor
        return label
    }()
    private lazy var tabAccessory: NSStackView = {
        let stack = NSStackView(views: [dot, shortcutHint])
        stack.orientation = .horizontal
        stack.spacing = 5
        stack.alignment = .centerY
        // Sized by its content: an autoresizing 0×0 frame conflicts with the dot's fixed size,
        // and AppKit then breaks the tab bar's constraints (the selected tab fills the bar).
        stack.translatesAutoresizingMaskIntoConstraints = false
        stack.setHuggingPriority(.required, for: .horizontal)
        stack.setContentCompressionResistancePriority(.required, for: .horizontal)
        return stack
    }()
    /// Set when the window is closed because its panes are gone (no confirmation, no ClosePane).
    var closingWithoutConfirmation = false
    /// Set when this window's tabs were transferred to another window (e.g. native -> sidebar)
    /// so `windowWillClose` leaves their `TabContentView`s alive and attached elsewhere.
    private var tabsTransferred = false
    var didTransferTabs: Bool { tabsTransferred }
    /// Block keys whose UI dismissal was explicitly layout-only (must not trigger `blocks.close`
    /// when the enclosing window closes).
    var suppressedCloseBlockKeys: Set<PluginBlockKey> = []
    /// Deferred sidebar match in native-tab mode: applied lazily if this hidden tab is later shown.
    weak var pendingSidebarMatch: TabSplitViewController?
    /// The workspace this window shows (every hosted tab belongs to it).
    var workspaceID: UInt64 = 0
    /// A handoff tab (a remote agent working on a local repository): the selected tab's handoff id.
    var handoffID: String? {
        get { selectedTab.handoffID }
        set { selectedTab.handoffID = newValue }
    }
    /// The agent wall (see AgentWall.swift): the selected tab's wall origins.
    var wall: [WallOrigin]? {
        get { selectedTab.wall }
        set { selectedTab.wall = newValue }
    }
    /// Multi-agent Compare Arena group id of the selected tab.
    var compareGroup: String? {
        get { selectedTab.compareGroup }
        set { selectedTab.compareGroup = newValue }
    }
    var pinned: Bool {
        get { selectedTab.pinned }
        set { selectedTab.pinned = newValue }
    }
    var muted: Bool {
        get { selectedTab.muted }
        set { selectedTab.muted = newValue }
    }
    var unread: Bool {
        get { selectedTab.unread }
        set { selectedTab.unread = newValue }
    }
    /// The daemon of the selected tab's panes.
    var host: HostId { selectedTab.host }
    /// Set once the window closed; the controller is about to be released.
    var isClosed = false {
        didSet {
            if isClosed != oldValue {
                SessionManager.shared.invalidateLiveTabIndex()
            }
        }
    }
    /// The quick terminal (see QuickTerminal.swift): one tab in a borderless panel, outside
    /// the tab groups, workspaces and saved windows.
    let isQuick: Bool

    /// True while this regular window hosts tabs in-process inside a single `TabSplitViewController`
    /// rather than using one `NSWindow` per tab in an `NSWindowTabGroup`.
    var usesSingleWindowTabs: Bool { !isQuick && tabSplit != nil }

    func adopt(_ tab: TabLayout) {
        selectedTab.adopt(tab)
        syncInspectorForSelectedTab(animated: false)
    }

    init(tabs initialTabs: [TabItem], selectedIndex: Int = 0, contentSize: NSSize, quick: Bool = false) {
        precondition(!initialTabs.isEmpty, "TerminalWindowController requires at least one TabItem")
        automationID = Self.nextAutomationID
        Self.nextAutomationID &+= 1
        tabs = initialTabs
        selectedTabIndex = min(max(0, selectedIndex), initialTabs.count - 1)
        isQuick = quick
        let rect = NSRect(origin: .zero, size: contentSize)
        // Tabs live in the titlebar, which is tinted with the theme (see TerminalWindow).
        let window: NSWindow = quick ? QuickTerminalWindow(contentRect: rect)
            : TerminalWindow(contentRect: rect, styleMask: [.titled, .closable, .miniaturizable, .resizable],
                             backing: .buffered, defer: false)
        super.init(window: window)
        shouldCascadeWindows = false

        for tab in tabs {
            tab.windowController = self
            tab.content.controller = self
            tab.isClosed = false
        }

        if quick {
            window.tabbingMode = .disallowed
        } else {
            window.tabbingMode = .preferred
            window.tabbingIdentifier = "Thurm"
            window.collectionBehavior.insert(.fullScreenPrimary)
        }
        window.isRestorable = false
        window.isReleasedWhenClosed = false
        window.minSize = NSSize(width: 240, height: 140)
        window.delegate = self
        content.frame = rect
        if quick { window.contentView = content }
        applyTabStyle()
        window.initialFirstResponder = content.activeResponder(for: content.focusedSurface) ?? content.focusedView
        // The safe area changes when the tab bar appears or on full screen.
        let controller = self
        layoutObservation = window.observe(\.contentLayoutRect) { [weak controller] _, _ in
            let target = controller
            DispatchQueue.main.async {
                MainActor.assumeIsolated {
                    target?.content.needsLayout = true
                    target?.layoutArenaBar()
                }
            }
        }
        responderObservation = window.observe(\.firstResponder, options: [.new]) { [weak controller] win, _ in
            MainActor.assumeIsolated {
                guard let controller,
                      let responderView = win.firstResponder as? NSView else { return }
                for (id, browserCtrl) in controller.content.browserControllers {
                    if responderView.isDescendant(of: browserCtrl.view) {
                        if controller.content.focusedSurface != .browser(id) {
                            controller.content.setFocusedSurface(.browser(id))
                        }
                        return
                    }
                }
                for (key, blockCtrl) in controller.content.blockControllers {
                    if responderView.isDescendant(of: blockCtrl.view) {
                        if controller.content.focusedSurface != .pluginBlock(key) {
                            controller.content.setFocusedSurface(.pluginBlock(key))
                        }
                        return
                    }
                }
            }
        }
        cursorEffectRouter.onPipelineAvailabilityChanged = { [weak self] in
            self?.syncCursorEffectOverlay()
        }
        arenaTasksCancellable = TasksStore.shared.$tasks
            .dropFirst()
            .receive(on: RunLoop.main)
            .sink { [weak self] _ in
                MainActor.assumeIsolated {
                    guard let self, !self.isClosed, self.selectedTab.compareGroup != nil else { return }
                    self.syncArenaBar()
                }
            }
        applyConfig()
        syncTabMetadata(selectedTab)
        updateTitle()
        syncArenaBar()
    }

    convenience init(root: SplitNode, focused: PaneKey, zoomed: PaneKey?, floating: [FloatingPane] = [],
                     floatingBrowsers: [FloatingBrowser] = [],
                     floatingPluginBlocks: [FloatingPluginBlock] = [],
                     floatingOrder: [FloatingSurfaceRef]? = nil,
                     floatingHidden: Bool = false,
                     focusedBrowser: String? = nil, zoomedBrowser: String? = nil,
                     focusedPluginBlock: String? = nil, focusedPluginBlockHost: String? = nil,
                     zoomedPluginBlock: String? = nil, zoomedPluginBlockHost: String? = nil,
                     title: String?, contentSize: NSSize, quick: Bool = false) {
        let tab = TabItem(root: root, focused: focused, zoomed: zoomed, floating: floating,
                          floatingBrowsers: floatingBrowsers,
                          floatingPluginBlocks: floatingPluginBlocks,
                          floatingOrder: floatingOrder,
                          floatingHidden: floatingHidden,
                          focusedBrowser: focusedBrowser, zoomedBrowser: zoomedBrowser,
                          focusedPluginBlock: focusedPluginBlock,
                          focusedPluginBlockHost: focusedPluginBlockHost,
                          zoomedPluginBlock: zoomedPluginBlock,
                          zoomedPluginBlockHost: zoomedPluginBlockHost,
                          title: title)
        self.init(tabs: [tab], selectedIndex: 0, contentSize: contentSize, quick: quick)
    }

    private var layoutObservation: NSKeyValueObservation?
    private var responderObservation: NSKeyValueObservation?
    private var arenaTasksCancellable: AnyCancellable?
    private var isPresentingCloseSheet = false
    var hasActiveWindowObservationsForTesting: Bool {
        layoutObservation != nil || responderObservation != nil
    }
    var hasBlurViewForTesting: Bool { blurView != nil }
    var hasChromeBackdropForTesting: Bool { chromeBackdrop != nil }
    var presentBusyCloseSheetForTesting: ((NSAlert, NSWindow, @escaping @MainActor (NSApplication.ModalResponse) -> Void) -> Void)?
    static var persistConfirmCloseForTesting: ((Bool, @escaping @MainActor (Bool) -> Void) -> Void)?
    static var onConfirmClosePersistFailureForTesting: ((TerminalView?) -> Void)?
    lazy var keySequenceController = KeySequenceController(windowController: self)
    let cursorEffectRouter = CursorEffectRouter()
    private var _cursorEffectOverlay: CursorEffectOverlayView?
    var cursorEffectOverlayIfLoaded: CursorEffectOverlayView? { _cursorEffectOverlay }
    private var _arenaBannerBar: ArenaBannerBar?
    var arenaBannerBarIfLoaded: ArenaBannerBar? { _arenaBannerBar }
    private var _waitingAgentOverlay: WaitingAgentOverlayHostView?
    var waitingAgentOverlayIfLoaded: WaitingAgentOverlayHostView? { _waitingAgentOverlay }

    func syncCursorEffectOverlay() {
        guard cursorEffectRouter.hasActivePipeline else {
            if let existing = _cursorEffectOverlay {
                existing.stopAndHide()
                existing.removeFromSuperview()
                cursorEffectRouter.overlayView = nil
                _cursorEffectOverlay = nil
            }
            return
        }
        let overlay: CursorEffectOverlayView
        if let existing = _cursorEffectOverlay {
            overlay = existing
        } else {
            overlay = CursorEffectOverlayView(router: cursorEffectRouter)
            _cursorEffectOverlay = overlay
            cursorEffectRouter.overlayView = overlay
        }
        let target = content
        if overlay.superview !== target {
            overlay.removeFromSuperview()
            target.addSubview(overlay, positioned: .above, relativeTo: nil)
            target.restack()
        }
        layoutCursorOverlay()
    }

    func syncArenaBar() {
        guard !isQuick,
              let group = selectedTab.compareGroup,
              !group.isEmpty else {
            if let existing = _arenaBannerBar {
                existing.removeFromSuperview()
                _arenaBannerBar = nil
            }
            return
        }
        let bar: ArenaBannerBar
        if let existing = _arenaBannerBar {
            bar = existing
        } else {
            bar = ArenaBannerBar()
            _arenaBannerBar = bar
        }
        let target = content
        if bar.superview !== target {
            bar.removeFromSuperview()
            target.addSubview(bar, positioned: .above, relativeTo: nil)
            target.restack()
        }

        let storeTasks = TasksStore.shared.tasks(inCompareGroup: group)
        let panes = SessionManager.shared.panes
        let candidates: [ArenaBannerBar.CandidatePill] = storeTasks.map { task in
            let info = task.paneKey.flatMap { panes[$0] }
            return ArenaBannerBar.CandidatePill(
                taskID: task.id,
                preset: (task.preset?.isEmpty == false) ? task.preset! : task.slug,
                paneKey: task.paneKey,
                agentStatus: info?.agent?.status,
                taskStatus: task.status
            )
        }
        let tabRef = selectedTab
        bar.onFocusCandidate = { pane in
            SessionManager.shared.focusPane(pane, activate: true)
        }
        bar.onCompareDiffs = { [weak tabRef] in
            SessionManager.shared.showCompareArena(for: tabRef, focusWinnerSelection: false)
        }
        bar.onSelectWinner = { [weak tabRef] in
            SessionManager.shared.showCompareArena(for: tabRef, focusWinnerSelection: true)
        }
        bar.onExitArena = { [weak tabRef] in
            guard let tabRef else { return }
            SessionManager.shared.exitCompareArena(tab: tabRef)
        }
        bar.update(group: group, candidates: candidates)
        bar.applyTheme()
        layoutArenaBar()
    }

    func layoutArenaBar() {
        guard let bar = _arenaBannerBar, bar.superview === content else { return }
        let area = content.paneArea
        guard area.width > 0 && area.height > 0 else { return }
        let fitting = bar.fittingSize
        let maxWidth = max(240, area.width - 24)
        let width = min(max(fitting.width, 280), maxWidth)
        let height = max(24, fitting.height)
        var topY = area.minY + (content.showsHeaders ? PaneHeader.height + 8 : 8)
        if let findBar = content.findBar, !findBar.isHidden, findBar.frame.maxY + 6 > topY {
            topY = findBar.frame.maxY + 6
        }
        let x = area.minX + max(12, (area.width - width) / 2)
        let maxY = max(area.minY + 4, area.maxY - height - 8)
        let y = min(max(area.minY + 4, topY), maxY)
        let frame = NSRect(x: round(x), y: round(y), width: round(width), height: round(height))
        if bar.frame != frame {
            bar.frame = frame
        }
    }

    func syncWaitingAgentOverlay(visible: Bool, coordinator: BringToMiddleCoordinator = .shared) {
        guard !isQuick else { return }
        if !visible {
            if let existing = _waitingAgentOverlay {
                existing.isHidden = true
                existing.removeFromSuperview()
            }
            return
        }
        let overlay: WaitingAgentOverlayHostView
        if let existing = _waitingAgentOverlay, existing.coordinator === coordinator {
            overlay = existing
        } else {
            _waitingAgentOverlay?.removeFromSuperview()
            overlay = WaitingAgentOverlayHostView(coordinator: coordinator)
            _waitingAgentOverlay = overlay
        }
        let target = content
        let wasHidden = overlay.isHidden
        let reparented = overlay.superview !== target
        overlay.isHidden = false
        if reparented {
            overlay.removeFromSuperview()
            target.addSubview(overlay, positioned: .above, relativeTo: nil)
            target.restack()
        }
        layoutWaitingAgentOverlay()
        if wasHidden || reparented {
            overlay.refreshLayout()
        }
    }

    func layoutWaitingAgentOverlay() {
        guard let overlay = _waitingAgentOverlay, overlay.superview === content, !overlay.isHidden else { return }
        let area = content.paneArea
        guard area.width > 0 && area.height > 0 else { return }
        if overlay.frame != area {
            overlay.frame = area
        }
    }

    func layoutCursorOverlay() {
        guard let overlay = _cursorEffectOverlay, overlay.superview === content else { return }
        let area = content.paneArea
        if overlay.frame != area {
            overlay.frame = area
        }
        overlay.updateScaleAndDrawableSize()
    }

    /// The sidebar split when `tab_style = "sidebar"`, else nil (content is the window's view).
    private(set) var tabSplit: TabSplitViewController?
    var sidebar: TabSidebarViewController? { tabSplit?.sidebar }

    /// Right-side unified inspector drawer (`Tasks | Diff`) for this window.
    private var _inspectorController: InspectorController?
    private var inspectorPreferredWidth: CGFloat = InspectorController.defaultWidth
    private var pendingDiffReviewDraft: DiffReviewDraftSnapshot?
    private var isSyncingInspector = false
    private(set) var inspectorController: InspectorController {
        get {
            if let existing = _inspectorController { return existing }
            let vc = InspectorController(focusedPane: focusedPane, mode: selectedTab.inspector.mode)
            vc.preferredWidth = inspectorPreferredWidth
            if let draft = pendingDiffReviewDraft, draft.focusedPane == focusedPane {
                vc.diffState.scope = draft.scope
                vc.diffState.reviewCoordinator.restoreDraftSnapshot(draft)
                pendingDiffReviewDraft = nil
            }
            vc.onClose = { [weak self] in
                self?.setInspector(open: false, mode: nil)
            }
            vc.onModeChange = { [weak self] mode in
                guard let self, !self.isSyncingInspector else { return }
                self.selectedTab.inspector.mode = mode
            }
            vc.onPinnedListChange = { [weak self] pinned in
                guard let self, !self.isSyncingInspector else { return }
                self.selectedTab.inspector.pinnedList = pinned
            }
            _inspectorController = vc
            return vc
        }
        set { _inspectorController = newValue }
    }

    /// Compatibility accessor for existing `TodoInspector` callers.
    var todoInspector: InspectorController { inspectorController }

    var inspectorMode: InspectorMode {
        get { selectedTab.inspector.mode }
        set {
            selectedTab.inspector.mode = newValue
            if let vc = _inspectorController {
                let wasSyncing = isSyncingInspector
                isSyncingInspector = true
                vc.mode = newValue
                isSyncingInspector = wasSyncing
            }
        }
    }

    /// Native-tab mode container split (left: `content`, right: `inspectorController`).
    private var nativeInspectorSplit: NSSplitView?
    private var nativeInspectorSplitDelegate: NativeInspectorSplitDelegate?
    private var nativeInspectorOpen = false

    var isInspectorOpen: Bool {
        guard !isQuick else { return false }
        return selectedTab.inspector.isOpen
    }

    var isTodoInspectorOpen: Bool {
        isInspectorOpen && inspectorMode == .tasks
    }

    @objc func toggleTodoInspector(_ sender: Any?) {
        if isInspectorOpen && inspectorMode == .tasks {
            setInspector(open: false, mode: nil)
        } else {
            setInspector(open: true, mode: .tasks)
        }
    }

    @objc func toggleDiffInspector(_ sender: Any?) {
        if isInspectorOpen && inspectorMode == .diff {
            setInspector(open: false, mode: nil)
        } else {
            setInspector(open: true, mode: .diff)
        }
    }

    func setTodoInspector(open: Bool?, list: TodoListKey?, host: HostId?, for tab: TabItem? = nil) {
        guard !isQuick else { return }
        let target = tab ?? selectedTab
        target.applyTodoInspectorCommand(open: open, list: list, host: host)
        guard target === selectedTab else { return }
        syncInspectorForSelectedTab(animated: true)
    }

    func setInspector(open: Bool, mode: InspectorMode?, for tab: TabItem? = nil, animated: Bool = true) {
        guard !isQuick else { return }
        let target = tab ?? selectedTab
        target.inspector.isOpen = open
        if let mode {
            target.inspector.mode = mode
        }
        guard target === selectedTab else { return }
        syncInspectorForSelectedTab(animated: animated)
    }

    func syncInspectorForSelectedTab(animated: Bool = false) {
        guard !isQuick else { return }
        let desired = selectedTab.inspector
        let wasSyncing = isSyncingInspector
        isSyncingInspector = true
        defer { isSyncingInspector = wasSyncing }

        if let vc = desired.isOpen ? inspectorController : _inspectorController {
            selectedTab.inspector.mode = vc.apply(
                focusedPane: focusedPane,
                mode: desired.mode,
                pinnedList: desired.pinnedList,
                visible: desired.isOpen
            )
        }
        applyInspectorOpen(desired.isOpen, animated: animated)
    }

    private func applyInspectorOpen(_ open: Bool, animated: Bool) {
        if let tabSplit {
            tabSplit.setInspectorOpen(open, animated: animated)
            return
        }
        guard let window else { return }
        nativeInspectorOpen = open
        if open {
            inspectorController.setVisible(true)
            if nativeInspectorSplit == nil {
                let split = NSSplitView(frame: window.contentLayoutRect)
                split.isVertical = true
                split.dividerStyle = .thin
                split.autoresizingMask = [.width, .height]
                let delegate = NativeInspectorSplitDelegate(inspector: inspectorController)
                delegate.isPlacingDivider = true
                split.delegate = delegate
                nativeInspectorSplitDelegate = delegate
                content.removeFromSuperview()
                split.addSubview(content)
                let inspView = inspectorController.view
                inspView.removeFromSuperview()
                split.addSubview(inspView)
                window.contentView = split
                split.adjustSubviews()
                let total = split.bounds.width
                let targetWidth = inspectorController.preferredWidth
                if total > targetWidth + 240 {
                    split.setPosition(total - targetWidth, ofDividerAt: 0)
                }
                delegate.isPlacingDivider = false
                nativeInspectorSplit = split
            }
        } else {
            _inspectorController?.setVisible(false)
            if let split = nativeInspectorSplit {
                split.delegate = nil
                nativeInspectorSplitDelegate = nil
                inspectorController.view.removeFromSuperview()
                content.removeFromSuperview()
                nativeInspectorSplit = nil
                content.frame = window.contentLayoutRect
                window.contentView = content
            }
        }
        content.needsLayout = true
        syncCursorEffectOverlay()
        syncArenaBar()
        syncWaitingAgentOverlay(visible: !BringToMiddleCoordinator.shared.state.stack.isEmpty
            && SessionManager.shared.currentRegularController === self)
    }

    func syncTodoInspectorFocus() {
        syncInspectorFocus()
    }

    func syncInspectorFocus() {
        _inspectorController?.updateFocus(focusedPane)
    }

    // MARK: Multi-tab hosting (single-window sidebar mode)

    /// Selects a hosted `TabItem` in place, swapping its `TabContentView` into `tabSplit`.
    func selectTab(_ tab: TabItem, focus: Bool = true) {
        guard let index = tabs.firstIndex(where: { $0 === tab }) else { return }
        let previous = selectedTab
        let changed = index != selectedTabIndex
        selectedTabIndex = index

        tab.applyConfigIfNeeded()
        syncRemoteOverlays(in: tab)
        syncTabMetadata(tab)
        syncInspectorForSelectedTab(animated: false)
        tabSplit?.setContent(tab.content)
        if changed { cursorEffectRouter.resetForTabSwitch() }
        syncCursorEffectOverlay()
        syncArenaBar()
        syncWaitingAgentOverlay(visible: !BringToMiddleCoordinator.shared.state.stack.isEmpty
            && SessionManager.shared.currentRegularController === self)

        if focus, let window, let responder = tab.content.activeResponder(for: tab.content.focusedPane),
           !((window.firstResponder as? NSView)?.isDescendant(of: tab.content) ?? false) {
            window.makeFirstResponder(responder)
        }
        if changed {
            previous.keepUnreadUntilFocusLeavesOrInteracted = false
            previous.content.focusedView?.reportFocus()
        }
        tab.content.focusedView?.reportFocus()
        updateTitle()
        if changed {
            SessionManager.shared.tabSelected(tab, in: self)
        }
        sidebar?.reload()
    }

    /// Cycles to the previous (`delta == -1`) or next (`delta == 1`) tab in display order.
    func selectAdjacentTab(delta: Int) {
        let ordered = orderedTabItems
        guard ordered.count > 1,
              let current = ordered.firstIndex(where: { $0 === selectedTab }) else { return }
        let next = (current + delta + ordered.count) % ordered.count
        selectTab(ordered[next], focus: true)
        window?.makeKeyAndOrderFront(nil)
    }

    /// Inserts a new `TabItem` into this window without creating any new `NSWindow`.
    func insertTab(_ tab: TabItem, at index: Int? = nil, select: Bool = true) {
        let pos = min(max(0, index ?? tabs.count), tabs.count)
        tab.windowController = self
        tab.content.controller = self
        tab.isClosed = false
        tab.applyConfigIfNeeded()
        tabs.insert(tab, at: pos)
        if pos <= selectedTabIndex { selectedTabIndex += 1 }
        if select {
            selectTab(tab, focus: true)
        } else {
            updateTitle()
            sidebar?.reload()
            SessionManager.shared.scheduleLayoutSave()
        }
    }

    /// Removes `tab` from this window. Returns `true` without mutating when `tab` is the sole
    /// tab left (the caller then switches to another workspace or closes the window).
    @discardableResult
    func removeTab(_ tab: TabItem, detach: Bool = true, notifySelection: Bool = true,
                   pruneBlocks: Bool = true,
                   excludingBlockKeys: Set<PluginBlockKey> = []) -> Bool {
        guard let index = tabs.firstIndex(where: { $0 === tab }) else { return false }
        if tabs.count == 1 { return true }
        let wasSelected = index == selectedTabIndex
        let removedBrowsers = detach ? tab.content.browserIds : []
        let removedBlocks = (detach && pruneBlocks)
            ? tab.content.pluginBlockKeys.filter { !excludingBlockKeys.contains($0) }
            : []
        tabs.remove(at: index)
        tab.windowController = nil
        tab.content.controller = nil
        tab.content.removeFromSuperview()
        if detach {
            tab.isClosed = true
            tab.content.detachAll()
            SessionManager.shared.pruneClosedBrowsers(removedBrowsers)
            if pruneBlocks {
                SessionManager.shared.pruneClosedPluginBlocks(removedBlocks)
            }
        }
        if index < selectedTabIndex {
            selectedTabIndex -= 1
            updateTitle()
            sidebar?.reload()
        } else if wasSelected {
            selectedTabIndex = min(index, tabs.count - 1)
            let next = selectedTab
            next.applyConfigIfNeeded()
            syncRemoteOverlays(in: next)
            syncTabMetadata(next)
            syncInspectorForSelectedTab(animated: false)
            tabSplit?.setContent(next.content)
            cursorEffectRouter.resetForTabSwitch()
            syncCursorEffectOverlay()
            syncArenaBar()
            if let window, let responder = next.content.activeResponder(for: next.content.focusedSurface),
               !((window.firstResponder as? NSView)?.isDescendant(of: next.content) ?? false) {
                window.makeFirstResponder(responder)
            }
            next.content.focusedView?.reportFocus()
            updateTitle()
            if notifySelection {
                SessionManager.shared.tabSelected(next, in: self)
            }
            sidebar?.reload()
        } else {
            updateTitle()
            sidebar?.reload()
        }
        SessionManager.shared.focusChanged()
        SessionManager.shared.scheduleLayoutSave()
        return false
    }

    /// Reorders `tab` within `tabs` (used by sidebar drag-to-reorder in single-window mode).
    func moveHostedTab(_ tab: TabItem, toIndex targetIndex: Int) {
        guard let from = tabs.firstIndex(where: { $0 === tab }) else { return }
        let selected = selectedTab
        tabs.remove(at: from)
        let clamped = min(max(0, targetIndex), tabs.count)
        tabs.insert(tab, at: clamped)
        selectedTabIndex = tabs.firstIndex(where: { $0 === selected }) ?? 0
    }

    /// Replaces the entire tab list in place for a single-window workspace switch.
    /// Does not create or close any `NSWindow`, `NSToolbar`, or `TabSidebarViewController`.
    func replaceTabs(_ newTabs: [TabItem], selectedIndex: Int, workspaceID newWorkspaceID: UInt64)
        -> (oldTabs: [TabItem], oldSelectedIndex: Int) {
        precondition(!newTabs.isEmpty, "replaceTabs requires at least one TabItem")
        let oldTabs = tabs
        let oldSelected = selectedTabIndex
        let oldActive = selectedTab

        // Remove the previously visible content from the window hierarchy before wiring the new
        // tabs so its TerminalViews transition cleanly through viewDidMoveToWindow() -> unsubscribe
        // (parking into the warm LRU cache rather than tearing down).
        oldActive.content.removeFromSuperview()
        oldActive.content.focusedView?.reportFocus()
        let newIDs = Set(newTabs.map(ObjectIdentifier.init))
        for tab in oldTabs where !newIDs.contains(ObjectIdentifier(tab)) {
            tab.windowController = nil
            tab.content.controller = nil
        }

        workspaceID = newWorkspaceID
        tabs = newTabs
        selectedTabIndex = min(max(0, selectedIndex), newTabs.count - 1)
        for tab in tabs {
            tab.windowController = self
            tab.content.controller = self
            tab.isClosed = false
        }

        let active = selectedTab
        active.applyConfigIfNeeded()
        syncRemoteOverlays(in: active)
        syncTabMetadata(active)
        syncInspectorForSelectedTab(animated: false)
        tabSplit?.setContent(active.content)
        cursorEffectRouter.resetForTabSwitch()
        syncCursorEffectOverlay()
        syncArenaBar()
        syncWaitingAgentOverlay(visible: !BringToMiddleCoordinator.shared.state.stack.isEmpty
            && SessionManager.shared.currentRegularController === self)
        if let window, let responder = active.content.activeResponder(for: active.content.focusedPane),
           !((window.firstResponder as? NSView)?.isDescendant(of: active.content) ?? false) {
            window.makeFirstResponder(responder)
        }
        active.content.focusedView?.reportFocus()
        updateTitle()
        return (oldTabs, oldSelected)
    }

    /// Adopts tabs folded from a native tab group when switching `native` → `sidebar`.
    func adoptHostedTabs(_ newTabs: [TabItem], selectedIndex: Int) {
        guard !newTabs.isEmpty else { return }
        tabs = newTabs
        selectedTabIndex = min(max(0, selectedIndex), newTabs.count - 1)
        for tab in tabs {
            tab.windowController = self
            tab.content.controller = self
            tab.isClosed = false
            if tab !== selectedTab {
                tab.content.removeFromSuperview()
            }
        }
        selectedTab.applyConfigIfNeeded()
        syncRemoteOverlays(in: selectedTab)
        syncTabMetadata(selectedTab)
        syncInspectorForSelectedTab(animated: false)
        tabSplit?.setContent(selectedTab.content)
        cursorEffectRouter.resetForTabSwitch()
        syncCursorEffectOverlay()
        syncArenaBar()
        syncWaitingAgentOverlay(visible: !BringToMiddleCoordinator.shared.state.stack.isEmpty
            && SessionManager.shared.currentRegularController === self)
        if let window, let responder = selectedTab.content.activeResponder(for: selectedTab.content.focusedPane),
           !((window.firstResponder as? NSView)?.isDescendant(of: selectedTab.content) ?? false) {
            window.makeFirstResponder(responder)
        }
        updateTitle()
        sidebar?.reload()
    }

    /// Detaches non-selected tabs when switching `sidebar` → `native`, returning the full ordered
    /// list and the selected index so the caller can wrap siblings in native windows.
    func keepOnlySelectedTab() -> (all: [TabItem], selectedIndex: Int) {
        let all = tabs
        let selIdx = selectedTabIndex
        let kept = selectedTab
        for tab in all where tab !== kept {
            tab.windowController = nil
            tab.content.controller = nil
            tab.content.removeFromSuperview()
        }
        tabs = [kept]
        selectedTabIndex = 0
        return (all, selIdx)
    }

    /// Marks this window as transferring its tabs elsewhere so closing it does not detach them.
    func markTabsTransferred() {
        tabsTransferred = true
        isClosed = true
        closingWithoutConfirmation = true
    }

    private func syncRemoteOverlays(in tab: TabItem) {
        for view in tab.content.views.values where view.pane.isRemote {
            view.setOffline(Remotes.shared.offlineMessage(view.pane.host))
        }
    }

    private func syncTabMetadata(_ tab: TabItem) {
        let windowVisible = window?.isVisible == true
        let visiblePanes = windowVisible ? Set(tab.content.visiblePaneIds) : []
        for key in tab.content.paneIds {
            tab.content.syncAgentChatMode(
                for: key,
                info: SessionManager.shared.panes[key],
                allowAutoActivate: windowVisible && visiblePanes.contains(key)
            )
        }
        tab.content.refreshHeaders()
        for (key, view) in tab.content.views {
            view.setProgress(TerminalView.shownProgress(SessionManager.shared.panes[key]))
        }
    }

    /// Native tab bar, or the vertical sidebar hosting `content`.
    func applyTabStyle() {
        guard let window = window as? TerminalWindow else { return }
        let cfg = SessionManager.shared.config
        if cfg.sidebarTabs {
            window.tabStrip = nil
            if let tabSplit {
                tabSplit.applyConfiguredWidth(cfg.sidebarWidth)
                tabSplit.setContent(content)
                syncCursorEffectOverlay()
                return
            }
            let frame = window.frame
            // The sidebar runs under the titlebar; the terminal keeps to the safe area.
            window.styleMask.insert(.fullSizeContentView)
            window.titlebarAppearsTransparent = true
            if let split = nativeInspectorSplit {
                split.delegate = nil
                nativeInspectorSplitDelegate = nil
                inspectorController.view.removeFromSuperview()
                content.removeFromSuperview()
                split.removeFromSuperview()
                nativeInspectorSplit = nil
                nativeInspectorOpen = false
            }
            content.removeFromSuperview()
            let split = TabSplitViewController(
                content: content,
                width: cfg.sidebarWidth,
                inspector: isQuick ? nil : inspectorController
            )
            split.sidebar.controller = self
            split.onInspectorCollapsedChanged = { [weak self] collapsed in
                guard let self, !self.isSyncingInspector else { return }
                self.selectedTab.inspector.isOpen = !collapsed
            }
            window.contentViewController = split
            window.sidebarSplitView = split.splitView
            window.suppressTabBar = true
            window.setFrame(frame, display: true)
            tabSplit = split
            syncInspectorForSelectedTab(animated: false)
            window.sidebarCollapsed = split.sidebarCollapsed
            split.sidebar.reload()
        } else {
            let hadSplit = tabSplit != nil
            let frame = window.frame
            // Drop the sidebar's toolbar section while its split view still backs it: the
            // titlebar must never have more sections than the window.
            window.suppressTabBar = false
            window.sidebarSplitView = nil
            if hadSplit {
                tabSplit?.onInspectorCollapsedChanged = nil
                tabSplit?.detachContent()
                if let oldInspector = _inspectorController {
                    inspectorPreferredWidth = oldInspector.preferredWidth
                    if let draft = oldInspector.diffState.reviewCoordinator.draftSnapshot(
                        for: oldInspector.diffState.focusedPane,
                        scope: oldInspector.diffState.scope
                    ) {
                        pendingDiffReviewDraft = draft
                    }
                    oldInspector.onClose = nil
                    oldInspector.onModeChange = nil
                    oldInspector.onPinnedListChange = nil
                    oldInspector.teardown()
                    _inspectorController = nil
                }
                window.contentViewController = nil
                content.removeFromSuperview()
                tabSplit = nil
                window.styleMask.remove(.fullSizeContentView)
                window.titlebarAppearsTransparent = false
            }
            if window.contentView !== content && nativeInspectorSplit == nil {
                content.frame = window.contentLayoutRect
                window.contentView = content
            }
            if hadSplit { window.setFrame(frame, display: true) }
            syncInspectorForSelectedTab(animated: false)
            if !isQuick, window.tabStrip == nil {
                let strip = TabStrip()
                strip.controller = self
                window.tabStrip = strip
            }
        }
        content.needsLayout = true
        syncCursorEffectOverlay()
        syncArenaBar()
        syncWaitingAgentOverlay(visible: !BringToMiddleCoordinator.shared.state.stack.isEmpty
            && SessionManager.shared.currentRegularController === self)
    }

    required init?(coder: NSCoder) {
        fatalError("init(coder:) is not supported")
    }

    var focusedPane: PaneKey { content.focusedPane }

    /// Background opacity: `window.opacity`, or the quick terminal's own.
    /// Forced to opaque (`1`) when macOS Reduce Transparency is enabled.
    var opacity: CGFloat {
        if DisplayAccessibilityPreferences.current.reduceTransparency { return 1 }
        let cfg = SessionManager.shared.config
        return isQuick ? cfg.quickOpacity ?? cfg.opacity : cfg.opacity
    }

    /// Window background / opacity from the config.
    func applyConfig() {
        guard let window = window else { return }
        let cfg = SessionManager.shared.config
        let effectiveOpacity = opacity
        let reduceTransparency = DisplayAccessibilityPreferences.current.reduceTransparency
        // Chrome follows the terminal theme, not the system, so glass over a dark theme is dark.
        window.appearance = NSAppearance(named: cfg.theme.isDark ? .darkAqua : .aqua)
        (window as? TerminalWindow)?.titlebarColor = colorFromRGB(cfg.theme.background, alpha: effectiveOpacity)
        (window as? TerminalWindow)?.applyTitleColor()
        dot.applyTheme()
        applyTabStyle()
        (window as? TerminalWindow)?.tabStrip?.reload()
        (window as? TerminalWindow)?.hidesTitle = cfg.sidebarTabs && cfg.paneHeaders == .always
        (window as? TerminalWindow)?.toolbarVisibility = cfg.toolbarVisibility
        (window as? TerminalWindow)?.syncToolbarVisibility()
        (window as? TerminalWindow)?.sidebarActiveOnly = cfg.sidebarActiveOnly
        sidebar?.backgroundColor = cfg.sidebarColor
        sidebar?.syncAgeTimer()
        // The quick terminal's rounded corners need a transparent window unless Reduce Transparency is active.
        if effectiveOpacity < 1 || (isQuick && !reduceTransparency) {
            window.isOpaque = false
            window.backgroundColor = colorFromRGB(cfg.theme.background, alpha: 0.001)
        } else {
            window.isOpaque = true
            window.backgroundColor = colorFromRGB(cfg.theme.background)
        }
        refreshBlur()
        let gen = SessionManager.shared.configGeneration
        for tab in tabs {
            tab.appliedConfigGeneration = gen
            tab.content.applyConfig()
            tab.content.needsDisplay = true
        }
        cursorEffectRouter.applyConfig(cfg)
        syncCursorEffectOverlay()
        syncArenaBar()
        syncWaitingAgentOverlay(visible: !BringToMiddleCoordinator.shared.state.stack.isEmpty
            && SessionManager.shared.currentRegularController === self)
    }

    /// Behind-window blur for translucent windows. With `window.blur` it is an untinted visual
    /// effect view at the back of the window's frame view, under the (translucent) terminal
    /// content. A `window.material` other than `theme` backs only the chrome (the sidebar, or the
    /// titlebar holding the tabs), so its tint never reaches the terminal's transparent cells.
    private var blurView: NSVisualEffectView?
    private var chromeBackdrop: NSVisualEffectView?

    private func applyBlur(_ on: Bool) {
        guard let window = window, let frameView = window.contentView?.superview else { return }
        let cfg = SessionManager.shared.config
        let allowBlur = on && !DisplayAccessibilityPreferences.current.reduceTransparency
        let full = allowBlur && cfg.blur > 0
        let chrome = allowBlur && cfg.material != .theme
        blurView = Self.backdrop(blurView, in: full ? frameView : nil, tint: 0,
                                 background: cfg.theme.background)
        let chromeHost = sidebar?.view ?? (window as? TerminalWindow)?.titlebarView
        chromeBackdrop = Self.backdrop(chromeBackdrop, in: chrome ? chromeHost : nil,
                                       tint: cfg.material.tint, background: cfg.theme.background)
    }

    /// AppKit swaps the titlebar into another window in full screen (and back).
    func refreshBlur() {
        if DisplayAccessibilityPreferences.current.reduceTransparency {
            applyBlur(false)
            return
        }
        let cfg = SessionManager.shared.config
        applyBlur(opacity < 1 && (cfg.blur > 0 || cfg.material != .theme))
    }

    /// The blur behind `host`'s content, with the terminal background laid over it at `tint`.
    /// A nil `host` removes it.
    private static func backdrop(_ existing: NSVisualEffectView?, in host: NSView?, tint alpha: CGFloat,
                                 background: UInt32) -> NSVisualEffectView? {
        guard let host else {
            existing?.removeFromSuperview()
            return nil
        }
        let v = existing ?? NSVisualEffectView()
        v.material = .underWindowBackground
        v.blendingMode = .behindWindow
        v.state = .active
        v.frame = host.bounds
        v.autoresizingMask = [.width, .height]
        if v.superview !== host {
            host.addSubview(v, positioned: .below, relativeTo: host.subviews.first)
        }
        let tintID = NSUserInterfaceItemIdentifier("thurmBlurTint")
        let tint: NSView
        if let existing = v.subviews.first(where: { $0.identifier == tintID }) {
            tint = existing
        } else {
            tint = NSView(frame: v.bounds)
            tint.identifier = tintID
            tint.wantsLayer = true
            tint.autoresizingMask = [.width, .height]
            v.addSubview(tint)
        }
        tint.isHidden = alpha == 0
        tint.layer?.backgroundColor = colorFromRGB(background, alpha: alpha).cgColor
        return v
    }

    // MARK: Title and agent status

    static func tabAgentSummary(panes paneIds: [PaneKey], info panes: [PaneKey: PaneInfo],
                                config: AppConfig) -> (status: AgentStatus?, agentName: String?, detail: String?) {
        // Most urgent agent status among the tab's panes whose state shows on the tab.
        var status: AgentStatus?
        var statusIsBlocked = false
        var agentName: String?
        var detail: String?
        for id in paneIds {
            guard let pane = panes[id], let agent = pane.agent, config.notice(for: pane).tabIndicator else { continue }
            let isBlocked = pane.noticeState == .blocked
            if status == nil || agent.status.urgency > status!.urgency
                || (agent.status.urgency == status!.urgency && isBlocked && !statusIsBlocked) {
                status = agent.status
                statusIsBlocked = isBlocked
                agentName = agent.name
                detail = agent.message
                if agent.status == .done, let ms = agent.turnMs {
                    detail = "finished in \(formatDuration(ms))"
                }
            }
        }
        return (status, agentName, detail)
    }

    func updateTitle() {
        guard let window = window else { return }
        syncTodoInspectorFocus()
        let panes = SessionManager.shared.panes
        let config = SessionManager.shared.config
        let info = panes[content.focusedPane]
        let base: String = {
            if let titleOverride { return titleOverride }
            if content.focusedSurface.isBrowser {
                return MinimizedCardChip.title(for: content.focusedSurface)
            }
            return info?.displayTitle ?? "Thurm"
        }()

        let (status, agentName, detail) = Self.tabAgentSummary(panes: content.paneIds, info: panes, config: config)
        var prefix = ""
        if let status = status {
            switch status {
            case .needsInput: prefix = "● "
            case .working: prefix = "◌ "
            case .done: prefix = "✓ "
            case .error: prefix = "✗ "
            case .idle: prefix = ""
            }
        }
        // Remote tabs say where they run.
        let hostPrefix = host == localHost ? "" : "\(host) · "
        window.title = prefix + hostPrefix + base
        if let name = agentName, let status = status {
            window.tab.toolTip = "\(name): \(detail ?? status.rawValue)"
        } else {
            window.tab.toolTip = nil
        }
        dot.status = status
        dot.isHidden = status == nil
        var hint = ""
        if !usesSingleWindowTabs {
            let tabs = orderedTabs
            if tabs.count > 1, let i = tabs.firstIndex(of: window), let n = tabShortcut(index: i, count: tabs.count) {
                hint = "⌘\(n)"
            }
        }
        shortcutHint.stringValue = hint
        shortcutHint.isHidden = hint.isEmpty
        let accessory = (status == nil && hint.isEmpty) ? nil : tabAccessory
        if window.tab.accessoryView !== accessory { window.tab.accessoryView = accessory }
        if !SessionManager.shared.isSwitchingWorkspace {
            SessionManager.shared.refreshSidebars()
        }
        syncArenaBar()
    }

    /// Called by a hosted content view when its focused pane changes.
    func focusedPaneChanged(in view: TabContentView) {
        if view === content {
            updateTitle()
            SessionManager.shared.focusChanged()
        } else {
            SessionManager.shared.refreshSidebars()
        }
        SessionManager.shared.scheduleLayoutSave()
    }

    /// Called by the active content view when the focused pane changes.
    func focusedPaneChanged() {
        focusedPaneChanged(in: content)
    }

    // MARK: Tab close confirmation

    enum ArenaCloseChoice: Equatable, Sendable {
        case keepWorktrees
        case removeCleanWorktrees
        case cancel
    }

    static func makeBusyCloseAlert(busy: [PaneInfo]) -> NSAlert {
        let names = busy.compactMap { $0.foregroundName }.joined(separator: ", ")
        let alert = NSAlert()
        alert.messageText = "Close this tab?"
        alert.informativeText = "Processes are still running: \(names). Closing the tab terminates them."
        alert.alertStyle = .warning
        alert.addButton(withTitle: "Close")
        alert.addButton(withTitle: "Cancel")
        alert.showsSuppressionButton = true
        alert.suppressionButton?.title = "Do not ask again"
        return alert
    }

    static func didConfirmClosePersist(response: Any?) -> Bool {
        JSON.variant(response)?.name == "Text"
    }

    static func visibleToastHost(
        current: TerminalWindowController? = SessionManager.shared.currentController,
        live: [TerminalWindowController] = SessionManager.shared.liveControllers
    ) -> TerminalView? {
        func visibleFocusedView(in controller: TerminalWindowController?) -> TerminalView? {
            guard let controller,
                  !controller.isClosed,
                  let view = controller.content.focusedView,
                  let window = view.window,
                  window.isVisible,
                  !window.isMiniaturized,
                  !view.isHiddenOrHasHiddenAncestor else {
                return nil
            }
            return view
        }
        if let view = visibleFocusedView(in: current) {
            return view
        }
        for controller in live {
            if let view = visibleFocusedView(in: controller) {
                return view
            }
        }
        return nil
    }

    static func makePersistFailureAlert() -> NSAlert {
        let failure = NSAlert()
        failure.alertStyle = .warning
        failure.messageText = "Could Not Save Preference"
        failure.informativeText = "Close confirmation remains enabled because the preference could not be saved."
        failure.addButton(withTitle: "OK")
        return failure
    }

    static func applyBusyCloseSuppressionIfNeeded(
        _ alert: NSAlert,
        response: NSApplication.ModalResponse
    ) {
        guard response == .alertFirstButtonReturn, alert.suppressionButton?.state == .on else { return }
        let finish: @MainActor (Bool) -> Void = { saved in
            if saved {
                SessionManager.shared.config.confirmClose = false
            } else {
                tlog("window.confirm_close persistence failed; keeping confirm_close enabled")
                let host = visibleToastHost()
                if let hook = onConfirmClosePersistFailureForTesting {
                    hook(host)
                    return
                }
                if let host {
                    host.showToast("Could not save close-confirmation preference", duration: 3.5)
                } else {
                    makePersistFailureAlert().runModal()
                }
            }
        }
        if let hook = persistConfirmCloseForTesting {
            hook(false, finish)
        } else {
            Core.shared.requestAsync(object: ["SetSetting": ["key": "window.confirm_close", "value": "false"]],
                                     timeout: 5) { resp in
                finish(didConfirmClosePersist(response: resp))
            }
        }
    }

    private func presentBusyCloseSheet(for target: TabItem, busy: [PaneInfo], on sheetWindow: NSWindow) {
        guard !isPresentingCloseSheet else { return }
        let alert = Self.makeBusyCloseAlert(busy: busy)
        let presentedPanes = Set(target.content.paneIds)
        isPresentingCloseSheet = true
        let handleResponse: @MainActor (NSApplication.ModalResponse) -> Void = { [weak self, weak sheetWindow] response in
            guard let self else { return }
            self.isPresentingCloseSheet = false
            guard response == .alertFirstButtonReturn else { return }
            let stillPresent = !self.isClosed && self.tabs.contains(where: { $0 === target })
            if stillPresent {
                let addedPanes = Set(target.content.paneIds).subtracting(presentedPanes)
                if !addedPanes.isEmpty {
                    let (confirmed, handoffRemove, arenaRemoveGroup) = self.confirmClose(tab: target)
                    guard confirmed else { return }
                    let shouldCloseWindow = self.closeTabAwaitingBlocksIfNeeded(
                        target,
                        handoffRemove: handoffRemove,
                        arenaRemoveGroup: arenaRemoveGroup,
                        closeWindowIfNeeded: sheetWindow ?? self.window
                    )
                    if shouldCloseWindow, let win = sheetWindow ?? self.window {
                        self.closingWithoutConfirmation = true
                        win.close()
                    }
                    Self.applyBusyCloseSuppressionIfNeeded(alert, response: response)
                    return
                }
                let shouldCloseWindow = self.closeTabAwaitingBlocksIfNeeded(
                    target,
                    handoffRemove: nil,
                    arenaRemoveGroup: nil,
                    closeWindowIfNeeded: sheetWindow ?? self.window
                )
                if shouldCloseWindow, let win = sheetWindow ?? self.window {
                    self.closingWithoutConfirmation = true
                    win.close()
                }
            }
            Self.applyBusyCloseSuppressionIfNeeded(alert, response: response)
        }
        if let presentSheet = presentBusyCloseSheetForTesting {
            presentSheet(alert, sheetWindow, handleResponse)
        } else {
            alert.beginSheetModal(for: sheetWindow) { response in
                MainActor.assumeIsolated { handleResponse(response) }
            }
        }
    }

    /// Runs the handoff, compare-arena, or busy-process confirmation for closing `tab`.
    /// When a live window is attached and busy-process confirmation is needed, presents a
    /// sheet-modal alert on the window and completes the tab close asynchronously in its handler
    /// (returning `confirmed: false` so synchronous callers like `windowShouldClose` and
    /// `SessionManager.closeTab` wait without blocking on `runModal()`).
    func confirmClose(tab: TabItem) -> (confirmed: Bool, handoffRemove: String?, arenaRemoveGroup: String?) {
        let manager = SessionManager.shared
        if manager.isTerminating || closingWithoutConfirmation { return (true, nil, nil) }
        if isPresentingCloseSheet { return (false, nil, nil) }
        let busy = tab.content.paneIds.compactMap { manager.panes[$0] }.filter { $0.hasRunningProcess }
        var handoffChoice = SessionManager.HandoffClose.keepWorktree
        var askedHandoff = false
        if let handoff = tab.handoffID, Remotes.shared.handoffs[handoff] != nil {
            // Before any pane is closed: that stops the agent.
            askedHandoff = true
            handoffChoice = manager.askHandoffTabClose(handoff)
            if handoffChoice == .cancel { return (false, nil, nil) }
        } else if let group = tab.compareGroup, !group.isEmpty {
            let candidates = TasksStore.shared.tasks(inCompareGroup: group)
            if !candidates.isEmpty {
                switch manager.askArenaTabClose(group, candidates: candidates) {
                case .cancel:
                    return (false, nil, nil)
                case .keepWorktrees:
                    return (true, nil, nil)
                case .removeCleanWorktrees:
                    return (true, nil, group)
                }
            }
        }
        if !askedHandoff && manager.config.confirmClose && !busy.isEmpty {
            if let handler = manager.askBusyCloseHandlerForTesting {
                guard handler(busy) else { return (false, nil, nil) }
            } else if let sheetWindow = window {
                presentBusyCloseSheet(for: tab, busy: busy, on: sheetWindow)
                return (false, nil, nil)
            } else {
                let alert = Self.makeBusyCloseAlert(busy: busy)
                let response = alert.runModal()
                Self.applyBusyCloseSuppressionIfNeeded(alert, response: response)
                guard response == .alertFirstButtonReturn else { return (false, nil, nil) }
            }
        }
        return (true, askedHandoff && handoffChoice == .removeWorktree ? tab.handoffID : nil, nil)
    }

    private func completeTabClose(_ target: TabItem, handoffRemove: String?, arenaRemoveGroup: String?,
                                  blocksAlreadyClosed: Bool = false) -> Bool {
        let manager = SessionManager.shared
        if let arenaRemoveGroup {
            for id in target.content.paneIds { manager.sendClosePane(id) }
            Task { @MainActor in
                await manager.cleanupCleanArenaCandidates(group: arenaRemoveGroup)
            }
        } else {
            manager.closeTabPanes(target, in: self, handoffRemove: handoffRemove)
            if let handoffRemove {
                DispatchQueue.main.async {
                    MainActor.assumeIsolated { manager.removeHandoffWorktree(handoffRemove) }
                }
            }
        }
        // In single-window sidebar mode, closing one of several tabs switches to a neighbor tab
        // in place without closing the window.
        if usesSingleWindowTabs && tabs.count > 1 {
            _ = removeTab(target, detach: true, pruneBlocks: !blocksAlreadyClosed)
            return false
        }
        // Capture closing tab's blocks before switching workspaces: in sidebar mode tabs are
        // replaced without calling `removeTab`, and in native mode `withWorkspaceSwitchBatch`
        // suppresses `controllerDidClose` cleanup.
        let closingBlocks = blocksAlreadyClosed ? [] : target.content.pluginBlockKeys
        if manager.showNextWorkspace(closing: self) {
            if !closingBlocks.isEmpty {
                manager.pruneClosedPluginBlocks(closingBlocks)
            }
            return false
        }
        return true
    }

    /// Awaits daemon close acknowledgments for any last-placement plugin blocks in `target`
    /// before completing the tab or window close, keeping placements reachable on failure.
    private func closeTabAwaitingBlocksIfNeeded(
        _ target: TabItem,
        handoffRemove: String?,
        arenaRemoveGroup: String?,
        closeWindowIfNeeded: NSWindow?,
        alreadyClosedBlocks: Set<PluginBlockKey> = []
    ) -> Bool {
        let manager = SessionManager.shared
        let lastBlocks = manager.lastPlacementPluginBlocks(in: target).filter { !alreadyClosedBlocks.contains($0) }
        guard !lastBlocks.isEmpty else {
            return completeTabClose(
                target,
                handoffRemove: handoffRemove,
                arenaRemoveGroup: arenaRemoveGroup,
                blocksAlreadyClosed: !alreadyClosedBlocks.isEmpty
            )
        }
        let expectedWorkspace = self.workspaceID
        let confirmedPaneIds = Set(target.content.paneIds)
        let closedAfterThisBatch = alreadyClosedBlocks.union(lastBlocks)
        manager.closePluginBlocksForTabClose(lastBlocks) { [weak self, weak target, weak closeWindowIfNeeded] ok in
            guard let self, let target, ok, !self.isClosed, !target.isClosed,
                  self.workspaceID == expectedWorkspace,
                  target.windowController === self,
                  self.tabs.contains(where: { $0 === target }) else { return }
            let addedPanes = Set(target.content.paneIds).subtracting(confirmedPaneIds)
            if !addedPanes.isEmpty {
                let (reconfirmed, newHandoffRemove, newArenaRemoveGroup) = self.confirmClose(tab: target)
                guard reconfirmed else { return }
                let shouldCloseWindow = self.closeTabAwaitingBlocksIfNeeded(
                    target,
                    handoffRemove: newHandoffRemove,
                    arenaRemoveGroup: newArenaRemoveGroup,
                    closeWindowIfNeeded: closeWindowIfNeeded,
                    alreadyClosedBlocks: closedAfterThisBatch
                )
                if shouldCloseWindow, let win = closeWindowIfNeeded ?? self.window {
                    self.closingWithoutConfirmation = true
                    win.close()
                }
                return
            }
            let shouldCloseWindow = self.completeTabClose(
                target,
                handoffRemove: handoffRemove,
                arenaRemoveGroup: arenaRemoveGroup,
                blocksAlreadyClosed: true
            )
            if shouldCloseWindow, let win = closeWindowIfNeeded ?? self.window {
                self.closingWithoutConfirmation = true
                win.close()
            }
        }
        return false
    }

    // MARK: NSWindowDelegate

    func windowShouldClose(_ sender: NSWindow) -> Bool {
        let manager = SessionManager.shared
        if manager.isTerminating || closingWithoutConfirmation { return true }
        if isPresentingCloseSheet { return false }
        let target = selectedTab
        let (confirmed, handoffRemove, arenaRemoveGroup) = confirmClose(tab: target)
        guard confirmed else { return false }
        return closeTabAwaitingBlocksIfNeeded(
            target,
            handoffRemove: handoffRemove,
            arenaRemoveGroup: arenaRemoveGroup,
            closeWindowIfNeeded: sender
        )
    }

    func windowDidEndLiveResize(_ notification: Notification) {
        if isQuick { QuickTerminal.shared.userResized() }
    }

    func windowWillClose(_ notification: Notification) {
        isPresentingCloseSheet = false
        layoutObservation?.invalidate()
        layoutObservation = nil
        responderObservation?.invalidate()
        responderObservation = nil
        keySequenceController.teardown()
        pendingDiffReviewDraft = nil
        _inspectorController?.teardown()
        arenaTasksCancellable?.cancel()
        arenaTasksCancellable = nil
        if let bar = _arenaBannerBar {
            bar.removeFromSuperview()
            _arenaBannerBar = nil
        }
        if let waiting = _waitingAgentOverlay {
            waiting.removeFromSuperview()
            _waitingAgentOverlay = nil
        }
        if let overlay = _cursorEffectOverlay {
            overlay.stopAndHide()
            overlay.removeFromSuperview()
            cursorEffectRouter.overlayView = nil
            _cursorEffectOverlay = nil
        }
        if !tabsTransferred {
            for tab in tabs {
                tab.isClosed = true
                tab.content.detachAll()
            }
        }
        SessionManager.shared.controllerDidClose(self)
    }

    func windowDidBecomeKey(_ notification: Notification) {
        if let pending = pendingSidebarMatch {
            pendingSidebarMatch = nil
            tabSplit?.match(pending)
        }
        content.reconcileVisibleAgentChatModes()
        // A tab AppKit brings forward (the neighbour of one that closed) keeps the responder
        // it was left with: its sidebar, clicked to switch away, or none if never shown.
        // The terminal takes it back; the find bar's field, inside `content`, keeps it.
        if let window, let responder = content.activeResponder(for: content.focusedSurface),
           !((window.firstResponder as? NSView)?.isDescendant(of: content) ?? false) {
            window.makeFirstResponder(responder)
        }
        SessionManager.shared.controllerBecameKey(self)
        KeySequenceRegistry.shared.activeController = keySequenceController
        content.focusedView?.reportFocus()
    }

    func windowDidResignKey(_ notification: Notification) {
        keySequenceController.focusLost()
        if !tabsTransferred {
            content.focusedView?.reportFocus()
        }
        SessionManager.shared.focusChanged()
        if isQuick { QuickTerminal.shared.didResignKey() }
    }

    func windowDidMove(_ notification: Notification) {
        SessionManager.shared.scheduleLayoutSave()
    }

    func windowDidResize(_ notification: Notification) {
        layoutArenaBar()
        layoutWaitingAgentOverlay()
        SessionManager.shared.scheduleLayoutSave()
    }

    func windowDidEnterFullScreen(_ notification: Notification) {
        SessionManager.shared.scheduleLayoutSave()
    }

    func windowDidExitFullScreen(_ notification: Notification) {
        SessionManager.shared.scheduleLayoutSave()
    }

    func windowDidChangeBackingProperties(_ notification: Notification) {
        for tab in tabs {
            for view in tab.content.views.values { view.metricsChanged() }
        }
    }

    // MARK: Actions (reached through the responder chain)

    @objc func splitRight(_ sender: Any?) {
        SessionManager.shared.splitFocused(in: self, direction: .right)
    }

    @objc func splitDown(_ sender: Any?) {
        SessionManager.shared.splitFocused(in: self, direction: .down)
    }

    @objc func closePane(_ sender: Any?) {
        switch content.focusedSurface {
        case .pane(let pane):
            SessionManager.shared.userClosePane(pane)
        case .browser(let id):
            SessionManager.shared.userCloseBrowser(id)
        case .pluginBlock(let key):
            SessionManager.shared.userClosePluginBlock(id: key.id, host: key.effectiveHost)
        }
    }

    @objc func copyPaneID(_ sender: Any?) {
        switch content.focusedSurface {
        case .browser(let id):
            PasteboardCache.shared.writeString(id)
        case .pluginBlock(let key):
            PasteboardCache.shared.writeString(key.id)
        case .pane:
            PasteboardCache.shared.writeString(focusedPane.copyText)
        }
    }

    @objc func copySessionLink(_ sender: Any?) {
        guard let pane = sessionLinkPane else { return }
        SessionManager.shared.copySessionLink(for: pane, toastIn: content.focusedView)
    }

    var sessionLinkPane: PaneKey? {
        isClosed ? nil : selectedTab.sessionLinkPane
    }

    @objc func toggleZoom(_ sender: Any?) {
        content.toggleZoom()
    }

    /// Floats the focused surface above the splits, or docks it back.
    @objc func toggleFloat(_ sender: Any?) {
        let surface = content.focusedSurface
        if !content.setFloatingSurface(surface, nil) {
            content.focusedView?.showToast("The only pane of the splits can't float")
        }
    }

    /// Opens a shell floating above the splits when the tab has none, else hides the floating
    /// panes or shows them again.
    @objc func toggleFloatingPanes(_ sender: Any?) {
        if content.floating.isEmpty {
            SessionManager.shared.newFloatingPane(in: self)
        } else {
            content.setFloatingHidden(!content.floatingHidden)
        }
    }

    static let edgeMoves: [(edge: SplitDirName, title: String, name: String)] = [
        (.left, "Left Edge", "move_pane_to_left_edge"), (.right, "Right Edge", "move_pane_to_right_edge"),
        (.up, "Top Edge", "move_pane_to_top_edge"), (.down, "Bottom Edge", "move_pane_to_bottom_edge"),
    ]

    @objc func movePaneToEdge(_ sender: Any?) {
        guard let tag = (sender as? NSMenuItem)?.tag, Self.edgeMoves.indices.contains(tag) else { return }
        let surface = content.focusedSurface
        content.moveSurfaceToEdge(surface, Self.edgeMoves[tag].edge)
        content.focusSurface(surface)
    }

    @objc func minimizeFloatingPane(_ sender: Any?) {
        content.setMinimizedSurface(content.focusedSurface, true)
    }

    @objc func newFloatingPane(_ sender: Any?) {
        SessionManager.shared.newFloatingPane(in: self)
    }

    @objc func moveFloatingPaneToNewTab(_ sender: Any?) {
        SessionManager.shared.moveSurfaceCardToNewTab(content.focusedSurface, from: selectedTab)
    }

    var pickTargetBrowser: BrowserPaneController? {
        content.focusedBrowserController ?? content.browserIds.lazy.compactMap { self.content.browserControllers[$0] }.first
    }

    @objc func pickBrowserElement(_ sender: Any?) {
        guard let ctrl = pickTargetBrowser else { return }
        ctrl.setPickElementMode(!ctrl.isPickingElement)
    }

    @objc func toggleBrowserAddressBar(_ sender: Any?) {
        guard let ctrl = pickTargetBrowser else { return }
        ctrl.setAddressBarHidden(!ctrl.isAddressBarHidden)
    }

    @objc func toggleAgentWall(_ sender: Any?) {
        SessionManager.shared.toggleAgentWall(in: self)
    }

    @objc func togglePaneChat(_ sender: Any?) {
        guard !isQuick else { return }
        content.togglePaneChat(content.focusedPane)
    }

    @objc func toggleChatTerminalDrawer(_ sender: Any?) {
        guard !isQuick, !content.focusedSurface.isBrowser else { return }
        content.toggleChatTerminalDrawer(content.focusedPane)
    }

    @objc func equalizeSplits(_ sender: Any?) {
        content.equalize()
    }

    @objc func focusLeft(_ sender: Any?) { content.moveFocus(.left) }
    @objc func focusRight(_ sender: Any?) { content.moveFocus(.right) }
    @objc func focusUp(_ sender: Any?) { content.moveFocus(.up) }
    @objc func focusDown(_ sender: Any?) { content.moveFocus(.down) }

    @objc func resizeLeft(_ sender: Any?) { content.resizeFocused(axis: .horizontal, delta: -0.05) }
    @objc func resizeRight(_ sender: Any?) { content.resizeFocused(axis: .horizontal, delta: 0.05) }
    @objc func resizeUp(_ sender: Any?) { content.resizeFocused(axis: .vertical, delta: -0.05) }
    @objc func resizeDown(_ sender: Any?) { content.resizeFocused(axis: .vertical, delta: 0.05) }

    @objc func movePaneLeft(_ sender: Any?) { content.movePane(.left) }
    @objc func movePaneRight(_ sender: Any?) { content.movePane(.right) }
    @objc func movePaneUp(_ sender: Any?) { content.movePane(.up) }
    @objc func movePaneDown(_ sender: Any?) { content.movePane(.down) }

    private func isTerminalDrawerResponderActive(for pane: PaneKey) -> Bool {
        guard content.isChatDrawerOpen(pane), let tv = content.views[pane] else { return false }
        return window?.firstResponder === tv
    }

    private func shouldRouteFindToTerminal(for pane: PaneKey) -> Bool {
        guard content.isChatActive(pane) else { return true }
        return isTerminalDrawerResponderActive(for: pane)
            || (content.isChatDrawerOpen(pane) && content.isTerminalFindBarFocused(for: pane))
    }

    @objc func enterCopyMode(_ sender: Any?) {
        let pane = content.focusedPane
        guard (!content.isChatActive(pane) || isTerminalDrawerResponderActive(for: pane)),
              let tv = content.focusedView, !tv.isDetached, !tv.isOffline else { return }
        if window?.firstResponder !== tv {
            window?.makeFirstResponder(tv)
        }
        tv.enterCopyMode(sender)
    }

    @objc func showFind(_ sender: Any?) {
        let pane = content.focusedPane
        if !shouldRouteFindToTerminal(for: pane),
           let chat = content.chatController(for: pane) {
            chat.showFind()
            return
        }
        if let tv = content.focusedView, tv.isInCopyMode {
            tv.beginCopyModeSearch(forward: true)
            return
        }
        content.showFindBar()
    }

    @objc func findNext(_ sender: Any?) {
        let pane = content.focusedPane
        if !shouldRouteFindToTerminal(for: pane),
           let chat = content.chatController(for: pane) {
            chat.findNext()
            return
        }
        if let tv = content.focusedView, tv.isInCopyMode {
            tv.stepCopyModeSearch(forward: true)
            return
        }
        content.showFindBar()
        content.findBar?.findNext(sender)
    }

    @objc func findPrevious(_ sender: Any?) {
        let pane = content.focusedPane
        if !shouldRouteFindToTerminal(for: pane),
           let chat = content.chatController(for: pane) {
            chat.findPrevious()
            return
        }
        if let tv = content.focusedView, tv.isInCopyMode {
            tv.stepCopyModeSearch(forward: false)
            return
        }
        content.showFindBar()
        content.findBar?.findPrevious(sender)
    }

    /// This window's tabs in the order they're shown, which Cmd+1…9 follow: the sidebar's (by
    /// repository, see `TabSidebarViewController.displayOrder`) or the native tab bar's.
    var orderedTabs: [NSWindow] {
        guard let window else { return [] }
        let native = window.tabGroup?.windows ?? [window]
        return SessionManager.shared.config.sidebarTabs ? TabSidebarViewController.displayOrder(native) : native
    }

    /// All tabs of this window (hosted in sidebar mode, or across its native tab group), in
    /// display order.
    var orderedTabItems: [TabItem] {
        let all = SessionManager.shared.windowTabs(of: self)
        return SessionManager.shared.config.sidebarTabs ? TabSidebarViewController.displayOrder(all) : all
    }

    private var selectableTabCount: Int {
        let config = SessionManager.shared.config
        if !isQuick, config.sidebarTabs, config.sidebarByHost || config.sidebarAllWorkspaces {
            return TabSidebarViewController.shortcutTargets(for: self).count
        }
        if usesSingleWindowTabs && SessionManager.shared.group(of: self).count == 1 {
            return orderedTabItems.count
        }
        return orderedTabs.count
    }

    /// Cmd+1...9 (tag = number; 9 selects the last tab).
    @objc func selectTabByNumber(_ sender: Any?) {
        guard let item = sender as? NSMenuItem, window != nil else { return }
        let config = SessionManager.shared.config
        if !isQuick, config.sidebarTabs, config.sidebarByHost || config.sidebarAllWorkspaces {
            let targets = TabSidebarViewController.shortcutTargets(for: self)
            guard !targets.isEmpty else { return }
            let index = item.tag >= 9 ? targets.count - 1 : item.tag - 1
            guard index >= 0, index < targets.count else { return }
            switch targets[index] {
            case .hidden(let hidden):
                SessionManager.shared.showHiddenTab(hidden, from: self)
            case .live(let target):
                if let host = target.windowController {
                    if host.usesSingleWindowTabs && SessionManager.shared.group(of: host).count == 1 {
                        host.selectTab(target, focus: true)
                        host.window?.makeKeyAndOrderFront(nil)
                    } else if let w = host.window {
                        w.makeKeyAndOrderFront(nil)
                        if let view = target.content.focusedView {
                            w.makeFirstResponder(view)
                        }
                    }
                }
            }
            return
        }
        if usesSingleWindowTabs && SessionManager.shared.group(of: self).count == 1 {
            let ordered = orderedTabItems
            guard !ordered.isEmpty else { return }
            let index = item.tag >= 9 ? ordered.count - 1 : item.tag - 1
            guard index >= 0, index < ordered.count else { return }
            selectTab(ordered[index], focus: true)
            window?.makeKeyAndOrderFront(nil)
            return
        }
        let windows = orderedTabs
        guard !windows.isEmpty else { return }
        let index = item.tag >= 9 ? windows.count - 1 : item.tag - 1
        guard index >= 0, index < windows.count else { return }
        let target = windows[index]
        target.makeKeyAndOrderFront(nil)
        // Restore terminal focus if a sidebar or search field kept it.
        if let controller = target.windowController as? TerminalWindowController,
           let responder = controller.content.activeResponder(for: controller.content.focusedPane) {
            target.makeFirstResponder(responder)
        }
    }

    @objc func togglePinTab(_ sender: Any?) {
        SessionManager.shared.togglePin(selectedTab)
    }

    @objc func toggleMuteTab(_ sender: Any?) {
        SessionManager.shared.toggleMute(selectedTab)
    }

    @objc func toggleUnreadTab(_ sender: Any?) {
        SessionManager.shared.toggleUnread(selectedTab)
    }

    @objc func moveTabToNewWindow(_ sender: Any?) {
        SessionManager.shared.tearOffTabToNewWindow(selectedTab)
    }

    @objc func moveTabToNewWorkspace(_ sender: Any?) {
        SessionManager.shared.moveTabToNewWorkspace(selectedTab)
    }

    /// The "+" button of the native tab bar.
    @objc override func newWindowForTab(_ sender: Any?) {
        SessionManager.shared.newTab(from: self)
    }
}

extension TerminalWindowController: NSMenuItemValidation {
    private func canMoveFocus(_ direction: FocusDirection) -> Bool {
        guard content.zoomedSurface == nil else { return false }
        let focused = content.focusedSurface
        guard let currentFrame = content.surfaceLayoutFrame(for: focused) else { return false }
        let candidates = content.surfaceIds.compactMap { surface -> (SurfaceKey, CGRect)? in
            guard surface != focused,
                  content.root.containsSurface(surface) || !content.isCardHiddenSurface(surface),
                  let frame = content.surfaceLayoutFrame(for: surface) else {
                return nil
            }
            return (surface, frame)
        }
        return SplitLayoutGeometry.neighbor(of: currentFrame, among: candidates, direction) != nil
    }

    /// Float Pane reads Dock Pane while the focused pane floats, and Show Floating Panes reads
    /// Hide Floating Panes while they show. The quick terminal floats none.
    func validateMenuItem(_ menuItem: NSMenuItem) -> Bool {
        switch menuItem.action {
        case #selector(enterCopyMode(_:)):
            let pane = content.focusedPane
            guard (!content.isChatActive(pane) || isTerminalDrawerResponderActive(for: pane)),
                  let tv = content.focusedView else {
                menuItem.title = "Enter Copy Mode"
                return false
            }
            menuItem.title = tv.isInCopyMode ? "Exit Copy Mode" : "Enter Copy Mode"
            return !tv.isDetached && !tv.isOffline
        case #selector(togglePaneChat(_:)):
            guard !content.focusedSurface.isBrowser else {
                menuItem.title = "Show Agent Chat"
                return false
            }
            let pane = content.focusedPane
            menuItem.title = content.isChatActive(pane) ? "Show Terminal" : "Show Agent Chat"
            return !isQuick && content.canToggleChat(pane)
        case #selector(toggleChatTerminalDrawer(_:)):
            guard !isQuick, !content.focusedSurface.isBrowser else {
                menuItem.title = "Show Terminal Drawer"
                return false
            }
            let pane = content.focusedPane
            guard content.isChatActive(pane) else {
                menuItem.title = "Show Terminal Drawer"
                return false
            }
            menuItem.title = content.isChatDrawerOpen(pane) ? "Hide Terminal Drawer" : "Show Terminal Drawer"
            return true
        case #selector(toggleFloat(_:)):
            let floats = content.isFloatingSurface(content.focusedSurface)
            menuItem.title = floats ? "Dock Pane" : "Float Pane"
            return floats || !isQuick
        case #selector(toggleFloatingPanes(_:)):
            let shown = !content.floating.isEmpty && !content.floatingHidden
            menuItem.title = shown ? "Hide Floating Panes" : "Show Floating Panes"
            return !isQuick
        case #selector(newFloatingPane(_:)):
            return !isQuick
        case #selector(togglePinTab(_:)):
            menuItem.title = pinned ? "Unpin Tab" : "Pin Tab"
            return !isQuick && SessionManager.shared.config.sidebarTabs
        case #selector(toggleMuteTab(_:)):
            menuItem.title = muted ? "Unmute Tab" : "Mute Tab"
            return !isQuick
        case #selector(toggleUnreadTab(_:)):
            menuItem.title = unread ? "Mark Tab as Read" : "Mark Tab as Unread"
            return !isQuick
        case #selector(moveTabToNewWindow(_:)), #selector(moveTabToNewWorkspace(_:)):
            return !isQuick && SessionManager.shared.canTearOffTab(selectedTab)
        case #selector(movePaneToEdge(_:)):
            return content.isFloatingSurface(content.focusedSurface) || content.canMoveSplitSurface(content.focusedSurface)
        case #selector(minimizeFloatingPane(_:)):
            return content.isFloatingSurface(content.focusedSurface)
        case #selector(moveFloatingPaneToNewTab(_:)):
            return SessionManager.shared.canMoveCards(selectedTab) && content.isFloatingSurface(content.focusedSurface)
        case #selector(copySessionLink(_:)):
            return sessionLinkPane != nil
        case #selector(toggleZoom(_:)):
            if let card = content.floating.first(where: { $0.surfaceKey == content.focusedSurface }) {
                menuItem.title = card.zoomed ? "Unzoom Split" : "Zoom Split"
                return true
            }
            let zoomed = content.zoomedSurface != nil
            menuItem.title = zoomed ? "Unzoom Split" : "Zoom Split"
            return content.root.surfaces.count > 1 || zoomed
        case #selector(focusLeft(_:)):
            return canMoveFocus(.left)
        case #selector(focusRight(_:)):
            return canMoveFocus(.right)
        case #selector(focusUp(_:)):
            return canMoveFocus(.up)
        case #selector(focusDown(_:)):
            return canMoveFocus(.down)
        case #selector(equalizeSplits(_:)):
            return content.root.surfaces.count > 1
        case #selector(resizeLeft(_:)):
            return content.root.resizingSurface(content.focusedSurface, axis: .horizontal, delta: -0.05).1
        case #selector(resizeRight(_:)):
            return content.root.resizingSurface(content.focusedSurface, axis: .horizontal, delta: 0.05).1
        case #selector(resizeUp(_:)):
            return content.root.resizingSurface(content.focusedSurface, axis: .vertical, delta: -0.05).1
        case #selector(resizeDown(_:)):
            return content.root.resizingSurface(content.focusedSurface, axis: .vertical, delta: 0.05).1
        case #selector(movePaneLeft(_:)):
            return content.movePaneTarget(.left) != nil
        case #selector(movePaneRight(_:)):
            return content.movePaneTarget(.right) != nil
        case #selector(movePaneUp(_:)):
            return content.movePaneTarget(.up) != nil
        case #selector(movePaneDown(_:)):
            return content.movePaneTarget(.down) != nil
        case #selector(selectTabByNumber(_:)):
            guard !isQuick, window != nil else { return false }
            let count = selectableTabCount
            guard count > 0 else { return false }
            return menuItem.tag >= 9 ? true : (menuItem.tag >= 1 && menuItem.tag <= count)
        case #selector(pickBrowserElement(_:)):
            let ctrl = pickTargetBrowser
            menuItem.title = (ctrl?.isPickingElement == true) ? "Stop Picking Element" : "Pick Browser Element"
            return !isQuick && ctrl != nil
        case #selector(toggleBrowserAddressBar(_:)):
            let ctrl = pickTargetBrowser
            menuItem.title = (ctrl?.isAddressBarHidden == true) ? "Show Browser Address Bar" : "Hide Browser Address Bar"
            return !isQuick && ctrl != nil
        default:
            return true
        }
    }
}

/// Constrains and persists the right-side inspector width in native-tab mode (`sidebarTabs == false`).
@MainActor
private final class NativeInspectorSplitDelegate: NSObject, NSSplitViewDelegate {
    weak var inspector: InspectorController?
    var isPlacingDivider = false

    init(inspector: InspectorController) {
        self.inspector = inspector
    }

    func splitView(_ splitView: NSSplitView, constrainMinCoordinate proposedMinimumPosition: CGFloat, ofSubviewAt dividerIndex: Int) -> CGFloat {
        guard dividerIndex == 0 else { return proposedMinimumPosition }
        let total = splitView.bounds.width
        return max(240, total - InspectorController.maxWidth)
    }

    func splitView(_ splitView: NSSplitView, constrainMaxCoordinate proposedMaximumPosition: CGFloat, ofSubviewAt dividerIndex: Int) -> CGFloat {
        guard dividerIndex == 0 else { return proposedMaximumPosition }
        let total = splitView.bounds.width
        return max(240, total - InspectorController.minWidth)
    }

    func splitView(_ splitView: NSSplitView, resizeSubviewsWithOldSize oldSize: NSSize) {
        guard splitView.subviews.count == 2 else {
            splitView.adjustSubviews()
            return
        }
        let bounds = splitView.bounds
        let divider = splitView.dividerThickness
        let available = max(0, bounds.width - divider)
        let preferred = inspector?.preferredWidth ?? InspectorController.defaultWidth
        let rightWidth = min(InspectorController.maxWidth, max(InspectorController.minWidth, preferred))
        let clampedRight = available > 240 + InspectorController.minWidth
            ? min(rightWidth, available - 240)
            : min(rightWidth, available / 2)
        let leftWidth = max(0, available - clampedRight)
        splitView.subviews[0].frame = NSRect(x: 0, y: 0, width: leftWidth, height: bounds.height)
        splitView.subviews[1].frame = NSRect(x: leftWidth + divider, y: 0, width: clampedRight, height: bounds.height)
    }

    func splitViewDidResizeSubviews(_ notification: Notification) {
        guard !isPlacingDivider,
              let splitView = notification.object as? NSSplitView,
              splitView.subviews.count == 2,
              splitView.window?.inLiveResize != true else { return }
        let width = splitView.subviews[1].frame.width
        if width >= InspectorController.minWidth && width <= InspectorController.maxWidth {
            inspector?.preferredWidth = width
        }
    }
}

// MARK: - Compare Arena Floating HUD

/// Compact floating HUD mounted inside `TabContentView` when `selectedTab.compareGroup != nil`,
/// working identically in both sidebar (`tabSplit`) and native (`nativeInspectorSplit`) modes.
@MainActor
final class ArenaBannerBar: NSView {
    struct CandidatePill: Equatable, Sendable {
        let taskID: String
        let preset: String
        let paneKey: PaneKey?
        let agentStatus: AgentStatus?
        let taskStatus: TaskStatus
    }

    var onFocusCandidate: ((PaneKey) -> Void)?
    var onCompareDiffs: (() -> Void)?
    var onSelectWinner: (() -> Void)?
    var onExitArena: (() -> Void)?

    private let stack = NSStackView()
    private let titleLabel = NSTextField(labelWithString: "Arena")
    private let pillsStack = NSStackView()
    private let divider = NSView()
    private let compareButton: NSButton
    private let winnerButton: NSButton
    private let exitButton: NSButton
    private var pillPaneByTag: [Int: PaneKey] = [:]
    private(set) var currentGroup: String = ""
    private(set) var currentCandidates: [CandidatePill] = []

    override init(frame frameRect: NSRect) {
        compareButton = NSButton(title: "Compare Diffs…", target: nil, action: nil)
        winnerButton = NSButton(title: "Select Winner…", target: nil, action: nil)
        exitButton = NSButton(title: "Exit Arena", target: nil, action: nil)
        let initialFrame = frameRect.width > 0 && frameRect.height > 0
            ? frameRect
            : NSRect(x: 0, y: 0, width: 460, height: 34)
        super.init(frame: initialFrame)

        wantsLayer = true
        layer?.cornerRadius = ChromeRadius.control
        layer?.borderWidth = ChromeStroke.width
        shadow = NSShadow()
        layer?.shadowOpacity = 0.25
        layer?.shadowRadius = 6
        layer?.shadowOffset = CGSize(width: 0, height: -2)

        titleLabel.font = NSFont.systemFont(ofSize: 11, weight: .semibold)
        titleLabel.setContentHuggingPriority(.required, for: .horizontal)

        pillsStack.orientation = .horizontal
        pillsStack.spacing = 4
        pillsStack.alignment = .centerY

        divider.wantsLayer = true
        divider.translatesAutoresizingMaskIntoConstraints = false
        divider.widthAnchor.constraint(equalToConstant: 1).isActive = true
        let dividerHeight = divider.heightAnchor.constraint(equalToConstant: 14)
        dividerHeight.priority = .defaultHigh
        dividerHeight.isActive = true

        compareButton.target = self
        compareButton.action = #selector(compareClicked(_:))
        compareButton.bezelStyle = .recessed
        compareButton.isBordered = true
        compareButton.font = NSFont.systemFont(ofSize: 11, weight: .medium)
        compareButton.controlSize = .small

        winnerButton.target = self
        winnerButton.action = #selector(winnerClicked(_:))
        winnerButton.bezelStyle = .recessed
        winnerButton.isBordered = true
        winnerButton.font = NSFont.systemFont(ofSize: 11, weight: .semibold)
        winnerButton.controlSize = .small

        exitButton.target = self
        exitButton.action = #selector(exitClicked(_:))
        exitButton.bezelStyle = .recessed
        exitButton.isBordered = true
        exitButton.font = NSFont.systemFont(ofSize: 11, weight: .regular)
        exitButton.controlSize = .small

        stack.orientation = .horizontal
        stack.spacing = 6
        stack.alignment = .centerY
        stack.edgeInsets = NSEdgeInsets(top: 5, left: 10, bottom: 5, right: 10)
        stack.translatesAutoresizingMaskIntoConstraints = false
        stack.addArrangedSubview(titleLabel)
        stack.addArrangedSubview(pillsStack)
        stack.addArrangedSubview(divider)
        stack.addArrangedSubview(compareButton)
        stack.addArrangedSubview(winnerButton)
        stack.addArrangedSubview(exitButton)

        addSubview(stack)
        let trailing = stack.trailingAnchor.constraint(equalTo: trailingAnchor)
        trailing.priority = .defaultHigh
        let bottom = stack.bottomAnchor.constraint(equalTo: bottomAnchor)
        bottom.priority = .defaultHigh
        NSLayoutConstraint.activate([
            stack.leadingAnchor.constraint(equalTo: leadingAnchor),
            trailing,
            stack.topAnchor.constraint(equalTo: topAnchor),
            bottom,
        ])
        applyTheme()
    }

    required init?(coder: NSCoder) {
        fatalError("init(coder:) is not supported")
    }

    override var fittingSize: NSSize {
        stack.fittingSize
    }

    var candidatePillTitlesForTesting: [String] {
        pillsStack.arrangedSubviews.compactMap { ($0 as? NSButton)?.title }
    }

    var buttonTitlesForTesting: [String] {
        [compareButton.title, winnerButton.title, exitButton.title]
    }

    func clickCompareDiffsForTesting() { compareClicked(nil) }
    func clickSelectWinnerForTesting() { winnerClicked(nil) }
    func clickExitArenaForTesting() { exitClicked(nil) }

    func update(group: String, candidates: [CandidatePill]) {
        currentGroup = group
        currentCandidates = candidates
        titleLabel.stringValue = "Arena"

        for sub in pillsStack.arrangedSubviews {
            pillsStack.removeArrangedSubview(sub)
            sub.removeFromSuperview()
        }
        pillPaneByTag.removeAll()

        let chrome = SessionManager.shared.config.chrome
        for (idx, candidate) in candidates.enumerated() {
            let dotGlyph: String
            switch candidate.agentStatus {
            case .working: dotGlyph = "◌"
            case .needsInput: dotGlyph = "●"
            case .done: dotGlyph = "✓"
            case .error: dotGlyph = "✗"
            case .idle, .none:
                dotGlyph = candidate.taskStatus == .merged ? "✓" : "•"
            }
            let btn = NSButton(
                title: "\(dotGlyph) \(candidate.preset)",
                target: self,
                action: #selector(candidatePillClicked(_:))
            )
            btn.tag = idx
            btn.bezelStyle = .recessed
            btn.isBordered = false
            btn.font = NSFont.systemFont(ofSize: 11, weight: .medium)
            btn.wantsLayer = true
            btn.layer?.cornerRadius = 4
            btn.layer?.backgroundColor = chrome.control.cgColor
            btn.contentTintColor = color(for: candidate, chrome: chrome)
            btn.isEnabled = candidate.paneKey != nil
            if let pane = candidate.paneKey {
                pillPaneByTag[idx] = pane
            }
            pillsStack.addArrangedSubview(btn)
        }
    }

    func applyTheme() {
        let chrome = SessionManager.shared.config.chrome
        layer?.backgroundColor = chrome.surfaceRaised.withAlphaComponent(0.96).cgColor
        layer?.borderColor = chrome.stroke.cgColor
        titleLabel.textColor = chrome.contentPrimary
        divider.layer?.backgroundColor = chrome.stroke.cgColor
        compareButton.contentTintColor = chrome.contentPrimary
        winnerButton.contentTintColor = chrome.accent
        exitButton.contentTintColor = chrome.contentSecondary
    }

    private func color(for candidate: CandidatePill, chrome: ChromePalette) -> NSColor {
        if candidate.taskStatus == .merged { return chrome.success }
        if candidate.taskStatus == .failed { return chrome.danger }
        if let status = candidate.agentStatus { return status.color }
        return chrome.contentSecondary
    }

    @objc private func candidatePillClicked(_ sender: NSButton) {
        guard let pane = pillPaneByTag[sender.tag] else { return }
        onFocusCandidate?(pane)
    }

    @objc private func compareClicked(_ sender: Any?) {
        onCompareDiffs?()
    }

    @objc private func winnerClicked(_ sender: Any?) {
        onSelectWinner?()
    }

    @objc private func exitClicked(_ sender: Any?) {
        onExitArena?()
    }
}
