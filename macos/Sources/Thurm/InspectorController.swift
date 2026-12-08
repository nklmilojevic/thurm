import AppKit
import Combine
import Observation
import SwiftUI

enum InspectorMode: Hashable, Sendable {
    case tasks
    case diff
    case plugin(plugin: String, panelId: String)
}

struct PinnedTodoList: Equatable, Hashable, Sendable {
    let host: HostId
    let key: TodoListKey
}

struct TabInspectorState: Equatable, Sendable {
    var isOpen: Bool = false
    var mode: InspectorMode = .tasks
    var pinnedList: PinnedTodoList? = nil

    mutating func applyTodoCommand(open: Bool?, list: TodoListKey?, host: HostId?) {
        if let list, let host {
            pinnedList = PinnedTodoList(host: host, key: list)
        }
        let targetOpen: Bool
        if let open {
            targetOpen = open
        } else if list != nil {
            targetOpen = true
        } else {
            targetOpen = !(isOpen && mode == .tasks)
        }
        isOpen = targetOpen
        if targetOpen {
            mode = .tasks
        }
    }
}

/// Unified per-window state for the right-side inspector drawer (`Tasks | Diff | Plugin Panels`).
@MainActor
@Observable
final class InspectorState {
    var mode: InspectorMode {
        didSet {
            guard !batchingUpdates else { return }
            syncDiffActivity()
            if oldValue != mode {
                onModeChange?(mode)
            }
        }
    }
    @ObservationIgnored var onModeChange: ((InspectorMode) -> Void)?
    var focusedPane: PaneKey {
        didSet {
            guard !batchingUpdates, oldValue != focusedPane else { return }
            syncFocusedGitSummary()
            _ = reconcileMode()
        }
    }
    var isVisible: Bool = false {
        didSet {
            guard !batchingUpdates else { return }
            syncDiffActivity()
        }
    }
    var chrome: ChromePalette
    var focusedGitSummary: GitInfo?
    let todoState: TodoInspectorState
    let diffState: GitDiffInspectorState
    let widgetStore: PluginWidgetStore

    @ObservationIgnored private var syncedTheme: Theme
    @ObservationIgnored private var syncedDisplayP3: Bool
    @ObservationIgnored private var batchingUpdates = false

    var modeBarGitSummaryForTesting: GitInfo? {
        get { focusedGitSummary }
        set { focusedGitSummary = newValue }
    }

    init(
        focusedPane: PaneKey,
        mode: InspectorMode = .tasks,
        widgetStore: PluginWidgetStore = Extensions.shared.widgets
    ) {
        let config = SessionManager.shared.config
        self.mode = mode
        self.focusedPane = focusedPane
        self.chrome = config.chrome
        self.syncedTheme = config.theme
        self.syncedDisplayP3 = themeColorsAreDisplayP3
        self.focusedGitSummary = SessionManager.shared.panes[focusedPane]?.git
        self.todoState = TodoInspectorState(focusedPane: focusedPane)
        self.diffState = GitDiffInspectorState(focusedPane: focusedPane)
        self.widgetStore = widgetStore
        self.diffState.isActive = (isVisible && mode == .diff)
    }

    func refreshChromeIfNeeded() {
        let config = SessionManager.shared.config
        let nextTheme = config.theme
        let nextDisplayP3 = themeColorsAreDisplayP3
        guard nextTheme != syncedTheme || nextDisplayP3 != syncedDisplayP3 else { return }
        syncedTheme = nextTheme
        syncedDisplayP3 = nextDisplayP3
        chrome = config.chrome
    }

    func syncFocusedGitSummary() {
        let next = SessionManager.shared.panes[focusedPane]?.git
        if focusedGitSummary != next {
            focusedGitSummary = next
        }
    }

    func setVisible(_ visible: Bool) {
        if isVisible != visible {
            isVisible = visible
        }
    }

    private func syncDiffActivity() {
        let wasActive = diffState.isActive
        let nowActive = isVisible && mode == .diff
        diffState.isActive = nowActive
        if !wasActive && nowActive {
            diffState.reloadIfNeeded(
                paneInfo: SessionManager.shared.panes[focusedPane],
                force: false
            )
        }
    }

    @discardableResult
    func apply(
        focusedPane pane: PaneKey,
        mode nextMode: InspectorMode,
        pinnedList: PinnedTodoList?,
        visible: Bool
    ) -> InspectorMode {
        let wasActive = diffState.isActive
        let paneChanged = diffState.focusedPane != pane
        batchingUpdates = true
        if focusedPane != pane {
            focusedPane = pane
        }
        if todoState.focusedPane != pane {
            todoState.focusedPane = pane
        }
        todoState.pinnedList = pinnedList.map { ($0.host, $0.key) }
        if mode != nextMode {
            mode = nextMode
        }
        syncFocusedGitSummary()
        _ = reconcileMode()
        if isVisible != visible {
            isVisible = visible
        }
        batchingUpdates = false

        let nowActive = isVisible && mode == .diff
        diffState.isActive = nowActive
        let paneInfo = SessionManager.shared.panes[pane]
        if paneChanged {
            diffState.setFocusedPane(pane, paneInfo: paneInfo, reloadIfActive: nowActive)
        } else if !wasActive && nowActive {
            diffState.reloadIfNeeded(paneInfo: paneInfo, force: false)
        }
        return mode
    }

    func availableModes() -> [InspectorMode] {
        [.tasks, .diff] + widgetStore.panels(for: focusedPane).map {
            .plugin(plugin: $0.plugin, panelId: $0.id)
        }
    }

    @discardableResult
    func reconcileMode() -> Bool {
        guard case .plugin(let plugin, let panelId) = mode else { return false }
        if widgetStore.panel(plugin: plugin, id: panelId, for: focusedPane) == nil {
            mode = .tasks
            return true
        }
        return false
    }
}

/// Hosts the unified right-side inspector (`Tasks | Diff`) inside an `NSViewController` for
/// `NSSplitViewController` / `NSSplitView`.
@MainActor
final class InspectorController: NSViewController {
    static let minWidth: CGFloat = 280
    static let maxWidth: CGFloat = 560
    static let defaultWidth: CGFloat = 340

    let state: InspectorState
    var onClose: (() -> Void)?
    var onModeChange: ((InspectorMode) -> Void)? {
        get { state.onModeChange }
        set { state.onModeChange = newValue }
    }
    var onPinnedListChange: ((PinnedTodoList?) -> Void)? {
        didSet {
            let handler = onPinnedListChange
            state.todoState.onPinnedListChange = handler.map { cb in
                { pinned in cb(pinned.map { PinnedTodoList(host: $0.host, key: $0.key) }) }
            }
        }
    }
    /// Optional M3 provider supplying quick actions and inline review composer hooks.
    var diffHooksProvider: (@MainActor (GitDiffInspectorState) -> GitDiffInspectorHooks)?

    var preferredWidth: CGFloat = InspectorController.defaultWidth {
        didSet {
            let clamped = Self.clampWidth(preferredWidth)
            if preferredWidth != clamped {
                preferredWidth = clamped
            }
        }
    }

    var mode: InspectorMode {
        get { state.mode }
        set {
            if state.mode != newValue {
                state.mode = newValue
            }
        }
    }

    var todoState: TodoInspectorState { state.todoState }
    var diffState: GitDiffInspectorState { state.diffState }

    private var hosting: NSHostingController<InspectorContainerView>?
    private nonisolated(unsafe) var widgetObserver: NSObjectProtocol?
    private var cancellables: Set<AnyCancellable> = []
    private var lastObservedPaneInfoRevision: UInt64?

    var hostingControllerForTesting: NSHostingController<InspectorContainerView>? { hosting }

    init(
        focusedPane: PaneKey,
        mode: InspectorMode = .tasks,
        widgetStore: PluginWidgetStore = Extensions.shared.widgets
    ) {
        self.state = InspectorState(focusedPane: focusedPane, mode: mode, widgetStore: widgetStore)
        self.lastObservedPaneInfoRevision = AgentStreamStore.shared.paneInfoRevision[focusedPane]
        super.init(nibName: nil, bundle: nil)
        self.widgetObserver = NotificationCenter.default.addObserver(
            forName: PluginWidgetStore.didChangeNotification,
            object: state.widgetStore,
            queue: .main
        ) { [weak self] _ in
            MainActor.assumeIsolated {
                _ = self?.state.reconcileMode()
            }
        }
        NotificationCenter.default.publisher(for: TodoStore.themeDidChangeNotification, object: TodoStore.shared)
            .sink { [weak self] _ in
                self?.state.refreshChromeIfNeeded()
            }
            .store(in: &cancellables)
        AgentStreamStore.shared.$themeRevision
            .dropFirst()
            .removeDuplicates()
            .sink { [weak self] _ in
                self?.state.refreshChromeIfNeeded()
            }
            .store(in: &cancellables)
        AgentStreamStore.shared.$paneInfoRevision
            .dropFirst()
            .sink { [weak self] revisions in
                guard let self else { return }
                let pane = self.state.focusedPane
                let rev = revisions[pane]
                guard rev != self.lastObservedPaneInfoRevision else { return }
                self.lastObservedPaneInfoRevision = rev
                self.state.syncFocusedGitSummary()
            }
            .store(in: &cancellables)
    }

    deinit {
        if let widgetObserver {
            NotificationCenter.default.removeObserver(widgetObserver)
        }
    }

    required init?(coder: NSCoder) {
        fatalError("init(coder:) is not supported")
    }

    static func clampWidth(_ width: CGFloat) -> CGFloat {
        min(maxWidth, max(minWidth, width))
    }

    override func loadView() {
        let root = InspectorContainerView(
            state: state,
            todoStore: TodoStore.shared,
            widgetStore: state.widgetStore,
            diffHooksProvider: { [weak self] diffState in
                self?.diffHooksProvider?(diffState) ?? GitDiffInspectorHooks()
            },
            onClose: { [weak self] in self?.onClose?() }
        )
        let host = NSHostingController(rootView: root)
        host.sizingOptions = []
        addChild(host)
        self.hosting = host
        self.view = host.view
    }

    func setVisible(_ visible: Bool) {
        state.setVisible(visible)
    }

    func teardown() {
        cancellables.removeAll()
        if let widgetObserver {
            NotificationCenter.default.removeObserver(widgetObserver)
            self.widgetObserver = nil
        }
        state.setVisible(false)
        state.diffState.cancelScheduledReload()
        state.diffState.reviewCoordinator.teardown()
    }

    @discardableResult
    func apply(
        focusedPane pane: PaneKey,
        mode: InspectorMode,
        pinnedList: PinnedTodoList?,
        visible: Bool
    ) -> InspectorMode {
        lastObservedPaneInfoRevision = AgentStreamStore.shared.paneInfoRevision[pane]
        return state.apply(focusedPane: pane, mode: mode, pinnedList: pinnedList, visible: visible)
    }

    func updateFocus(_ pane: PaneKey) {
        lastObservedPaneInfoRevision = AgentStreamStore.shared.paneInfoRevision[pane]
        if state.focusedPane != pane {
            state.focusedPane = pane
        } else {
            state.syncFocusedGitSummary()
            _ = state.reconcileMode()
        }
        if state.todoState.focusedPane != pane {
            state.todoState.focusedPane = pane
        }
        state.diffState.setFocusedPane(
            pane,
            paneInfo: SessionManager.shared.panes[pane],
            reloadIfActive: state.isVisible && state.mode == .diff
        )
    }

    func selectList(host: HostId, key: TodoListKey?) {
        if let key {
            state.todoState.pinnedList = (host, key)
        } else {
            state.todoState.pinnedList = nil
        }
        state.mode = .tasks
    }
}

// MARK: - Unified Inspector Container View

struct InspectorContainerView: View {
    let state: InspectorState
    let todoStore: TodoStore
    let widgetStore: PluginWidgetStore
    let diffHooksProvider: @MainActor (GitDiffInspectorState) -> GitDiffInspectorHooks
    let onClose: () -> Void
    var onTriggerPluginButton: @MainActor (_ panel: PluginPanelInfo, _ buttonId: String, _ host: HostId) -> Void = {
        panel, buttonId, host in
        Extensions.shared.triggerPanelButton(
            host: host,
            plugin: panel.plugin,
            panelId: panel.id,
            buttonId: buttonId,
            pane: panel.pane
        )
    }

    private var chrome: ChromePalette {
        state.chrome
    }

    var body: some View {
        Group {
            if !state.isVisible {
                Color.clear
                    .frame(minWidth: InspectorController.minWidth, maxWidth: .infinity, maxHeight: .infinity)
            } else {
                VStack(spacing: 0) {
                    InspectorModeBar(
                        state: state,
                        todoStore: todoStore,
                        widgetStore: widgetStore,
                        chrome: chrome,
                        onClose: onClose
                    )
                    Divider().overlay { Color(nsColor: chrome.divider) }
                    contentBody
                }
                .background(Color(nsColor: chrome.surface))
                .foregroundStyle(Color(nsColor: chrome.contentPrimary))
                .frame(minWidth: InspectorController.minWidth, maxWidth: .infinity, maxHeight: .infinity)
            }
        }
    }

    @ViewBuilder
    private var contentBody: some View {
        switch state.mode {
        case .tasks:
            TodoInspectorView(
                store: todoStore,
                state: state.todoState,
                showCloseButton: false,
                onClose: onClose
            )
        case .diff:
            GitDiffInspectorView(
                state: state.diffState,
                hooks: diffHooksProvider(state.diffState)
            )
        case .plugin(let plugin, let panelId):
            InspectorPluginPanelHost(
                widgetStore: widgetStore,
                todoStore: todoStore,
                state: state,
                plugin: plugin,
                panelId: panelId,
                chrome: chrome,
                onClose: onClose,
                onTriggerPluginButton: onTriggerPluginButton
            )
        }
    }
}

private struct InspectorPluginPanelHost: View {
    let widgetStore: PluginWidgetStore
    let todoStore: TodoStore
    let state: InspectorState
    let plugin: String
    let panelId: String
    let chrome: ChromePalette
    let onClose: () -> Void
    let onTriggerPluginButton: @MainActor (_ panel: PluginPanelInfo, _ buttonId: String, _ host: HostId) -> Void

    var body: some View {
        if let panel = widgetStore.panel(plugin: plugin, id: panelId, for: state.focusedPane) {
            PluginPanelView(
                panel: panel,
                pane: state.focusedPane,
                chrome: chrome,
                onTriggerButton: { p, buttonId in
                    onTriggerPluginButton(p, buttonId, state.focusedPane.host)
                }
            )
        } else {
            TodoInspectorView(
                store: todoStore,
                state: state.todoState,
                showCloseButton: false,
                onClose: onClose
            )
        }
    }
}

struct InspectorModeBar: View {
    let state: InspectorState
    let todoStore: TodoStore
    let widgetStore: PluginWidgetStore
    let chrome: ChromePalette
    let onClose: () -> Void

    private var todoSummary: TodoSummary? {
        let host = state.todoState.activeHost
        let key = state.todoState.activeListKey
        return todoStore.list(host: host, key: key)?.summary
    }

    private var matchingPanels: [PluginPanelInfo] {
        widgetStore.panels(for: state.focusedPane)
    }

    private var availableModes: [InspectorMode] {
        [.tasks, .diff] + matchingPanels.map { .plugin(plugin: $0.plugin, panelId: $0.id) }
    }

    var closeButton: InspectorCloseButton {
        InspectorCloseButton(chrome: chrome, onClose: onClose)
    }

    var body: some View {
        HStack(spacing: 8) {
            modeBarContent
                .padding(2)
                .background(
                    RoundedRectangle(cornerRadius: 8, style: .continuous)
                        .fill(Color(nsColor: chrome.control))
                )

            Spacer(minLength: 0)

            closeButton
        }
        .padding(.horizontal, 8)
        .padding(.vertical, 8)
        .background(Color(nsColor: chrome.surface))
    }

    @ViewBuilder
    private var modeBarContent: some View {
        if availableModes.count <= 3 {
            HStack(spacing: 2) {
                ForEach(availableModes, id: \.self) { mode in
                    modeSegment(mode, allowTruncation: true)
                }
            }
            .fixedSize(horizontal: false, vertical: true)
        } else {
            ScrollView(.horizontal) {
                HStack(spacing: 2) {
                    ForEach(availableModes, id: \.self) { mode in
                        modeSegment(mode, allowTruncation: false)
                    }
                }
            }
            .scrollIndicators(.hidden)
        }
    }

    func modeSegment(_ mode: InspectorMode, allowTruncation: Bool) -> InspectorModeSegmentButton {
        let selected = state.mode == mode
        let isCoreMode: Bool = {
            switch mode {
            case .tasks, .diff: return true
            case .plugin: return false
            }
        }()
        let panelMeta: PluginPanelInfo? = {
            if case .plugin(let plugin, let panelId) = mode {
                return widgetStore.panel(plugin: plugin, id: panelId, for: state.focusedPane)
            }
            return nil
        }()
        let iconName: String = {
            switch mode {
            case .tasks: return "checklist"
            case .diff: return "doc.text.magnifyingglass"
            case .plugin: return PluginWidgetIcons.resolveSFSymbol(panelMeta?.icon)
            }
        }()
        let labelText: String = {
            switch mode {
            case .tasks: return "Tasks"
            case .diff: return "Diff"
            case .plugin(_, let panelId):
                return panelMeta.map {
                    PluginWidgetSanitizer.sanitizeText($0.title, maxBytes: PluginWidgetBounds.maxTitleBytes)
                } ?? panelId
            }
        }()
        let hasDirtyDiff = mode == .diff && state.focusedGitSummary.map { $0.added > 0 || $0.removed > 0 } == true
        return InspectorModeSegmentButton(
            iconName: iconName,
            labelText: labelText,
            selected: selected,
            isCoreMode: isCoreMode,
            allowTruncation: allowTruncation,
            todoSummary: mode == .tasks ? todoSummary : nil,
            hasDirtyDiff: hasDirtyDiff,
            chrome: chrome,
            action: { state.mode = mode }
        )
    }
}

struct InspectorCloseButton: View {
    static let accessibilityLabelText = "Hide Inspector"

    let chrome: ChromePalette
    let onClose: () -> Void

    @State private var isHovered: Bool = false

    var body: some View {
        renderBody(isHovered: isHovered)
            .onHover { hovering in
                if isHovered != hovering {
                    isHovered = hovering
                }
            }
    }

    func renderBody(isHovered: Bool) -> some View {
        Button(action: onClose) {
            Image(systemName: "xmark")
                .font(.system(size: 11, weight: .medium))
                .foregroundStyle(Color(nsColor: isHovered ? chrome.contentPrimary : chrome.contentSecondary))
                .frame(width: 22, height: 22)
                .background(
                    RoundedRectangle(cornerRadius: 6, style: .continuous)
                        .fill(Color(nsColor: isHovered ? chrome.controlHover : .clear))
                )
                .contentShape(RoundedRectangle(cornerRadius: 6, style: .continuous))
        }
        .buttonStyle(.plain)
        .fixedSize()
        .layoutPriority(2)
        .help(Self.accessibilityLabelText)
        .accessibilityLabel(Self.accessibilityLabelText)
    }
}

struct InspectorModeSegmentButton: View {
    static let closeButtonAccessibilityLabel = InspectorCloseButton.accessibilityLabelText

    static func accessibilityTraits(selected: Bool) -> AccessibilityTraits {
        selected ? .isSelected : []
    }

    static func accessibilityLabel(labelText: String, todoSummary: TodoSummary?, hasDirtyDiff: Bool) -> String {
        if let summary = todoSummary, summary.total > 0 {
            return "\(labelText), \(summary.done) of \(summary.total) done"
        }
        if hasDirtyDiff {
            return "\(labelText), uncommitted changes"
        }
        return labelText
    }

    let iconName: String
    let labelText: String
    let selected: Bool
    let isCoreMode: Bool
    let allowTruncation: Bool
    let todoSummary: TodoSummary?
    let hasDirtyDiff: Bool
    let chrome: ChromePalette
    let action: () -> Void

    @State private var isHovered: Bool = false

    var body: some View {
        renderBody(isHovered: isHovered)
            .onHover { hovering in
                if isHovered != hovering {
                    isHovered = hovering
                }
            }
    }

    func renderBody(isHovered: Bool) -> some View {
        Button(action: action) {
            HStack(spacing: 4) {
                Image(systemName: iconName)
                    .font(.system(size: 10.5, weight: .semibold))
                Text(labelText)
                    .font(.system(size: 11.5, weight: selected ? .semibold : .medium))
                    .lineLimit(1)
                    .truncationMode(.tail)
                    .frame(maxWidth: (!allowTruncation && !isCoreMode) ? 140 : nil, alignment: .leading)
                if let summary = todoSummary, summary.total > 0 {
                    Text("\(summary.done)/\(summary.total)")
                        .font(.system(size: 10, weight: .semibold).monospacedDigit())
                        .foregroundStyle(
                            Color(nsColor: summary.isAllDone ? chrome.success : chrome.info)
                        )
                } else if hasDirtyDiff {
                    Circle()
                        .fill(Color(nsColor: chrome.warning))
                        .frame(width: 5, height: 5)
                }
            }
            .fixedSize(horizontal: isCoreMode || !allowTruncation, vertical: false)
            .foregroundStyle(
                Color(nsColor: (selected || isHovered) ? chrome.contentPrimary : chrome.contentSecondary)
            )
            .padding(.horizontal, 7.5)
            .padding(.vertical, 4)
            .background(
                RoundedRectangle(cornerRadius: 6, style: .continuous)
                    .fill(Color(nsColor: selected ? chrome.selected : (isHovered ? chrome.controlHover : .clear)))
            )
            .overlay {
                RoundedRectangle(cornerRadius: 6, style: .continuous)
                    .strokeBorder(Color(nsColor: selected ? chrome.selectedStroke : .clear), lineWidth: 0.75)
            }
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .layoutPriority(isCoreMode ? 1 : 0)
        .accessibilityLabel(Self.accessibilityLabel(labelText: labelText, todoSummary: todoSummary, hasDirtyDiff: hasDirtyDiff))
        .accessibilityAddTraits(Self.accessibilityTraits(selected: selected))
    }
}
