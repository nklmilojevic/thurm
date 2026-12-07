import AppKit
import SwiftUI

enum InspectorMode: Hashable, Sendable {
    case tasks
    case diff
    case plugin(plugin: String, panelId: String)
}

/// Unified per-window state for the right-side inspector drawer (`Tasks | Diff | Plugin Panels`).
@MainActor
final class InspectorState: ObservableObject {
    @Published var mode: InspectorMode {
        didSet {
            syncDiffActivity()
        }
    }
    @Published var focusedPane: PaneKey
    @Published var isVisible: Bool = false {
        didSet {
            syncDiffActivity()
        }
    }
    let todoState: TodoInspectorState
    let diffState: GitDiffInspectorState
    let widgetStore: PluginWidgetStore
    var modeBarGitSummaryForTesting: GitInfo? = nil

    init(
        focusedPane: PaneKey,
        mode: InspectorMode = .tasks,
        widgetStore: PluginWidgetStore = Extensions.shared.widgets
    ) {
        self.mode = mode
        self.focusedPane = focusedPane
        self.todoState = TodoInspectorState(focusedPane: focusedPane)
        self.diffState = GitDiffInspectorState(focusedPane: focusedPane)
        self.widgetStore = widgetStore
        self.diffState.isActive = (isVisible && mode == .diff)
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

    init(
        focusedPane: PaneKey,
        mode: InspectorMode = .tasks,
        widgetStore: PluginWidgetStore = Extensions.shared.widgets
    ) {
        self.state = InspectorState(focusedPane: focusedPane, mode: mode, widgetStore: widgetStore)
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
        addChild(host)
        self.hosting = host
        self.view = host.view
    }

    func setVisible(_ visible: Bool) {
        state.setVisible(visible)
    }

    func teardown() {
        state.setVisible(false)
        state.diffState.cancelScheduledReload()
        state.diffState.reviewCoordinator.teardown()
    }

    func updateFocus(_ pane: PaneKey) {
        if state.focusedPane != pane {
            state.focusedPane = pane
        }
        if state.todoState.focusedPane != pane {
            state.todoState.focusedPane = pane
        }
        state.diffState.setFocusedPane(
            pane,
            paneInfo: SessionManager.shared.panes[pane],
            reloadIfActive: state.isVisible && state.mode == .diff
        )
        state.reconcileMode()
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
    @ObservedObject var state: InspectorState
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

    @State private var themeRevision: UInt64 = 0

    private var chrome: ChromePalette {
        _ = themeRevision
        return SessionManager.shared.config.chrome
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
                    Divider().overlay(Color(nsColor: chrome.divider))
                    contentBody
                }
                .background(Color(nsColor: chrome.surface))
                .foregroundStyle(Color(nsColor: chrome.contentPrimary))
                .frame(minWidth: InspectorController.minWidth, maxWidth: .infinity, maxHeight: .infinity)
            }
        }
        .onReceive(todoStore.$themeRevision.dropFirst().removeDuplicates()) { _ in
            themeRevision &+= 1
        }
        .onReceive(AgentStreamStore.shared.$themeRevision.dropFirst().removeDuplicates()) { _ in
            themeRevision &+= 1
        }
        .onReceive(widgetStore.$panelsByHost.dropFirst()) { _ in
            state.reconcileMode()
        }
        .onChange(of: state.focusedPane) { _, _ in
            state.reconcileMode()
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
    @ObservedObject var widgetStore: PluginWidgetStore
    let todoStore: TodoStore
    @ObservedObject var state: InspectorState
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

private struct InspectorModeBar: View {
    @ObservedObject var state: InspectorState
    @ObservedObject var todoStore: TodoStore
    @ObservedObject var widgetStore: PluginWidgetStore
    let chrome: ChromePalette
    let onClose: () -> Void

    @State private var focusedGitSummary: GitInfo? = nil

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

    var body: some View {
        HStack(spacing: 8) {
            modeBarContent
                .padding(2)
                .background(
                    RoundedRectangle(cornerRadius: 8, style: .continuous)
                        .fill(Color(nsColor: chrome.control))
                )

            Spacer(minLength: 0)

            Button(action: onClose) {
                Image(systemName: "xmark")
                    .font(.system(size: 11, weight: .medium))
                    .foregroundStyle(Color(nsColor: chrome.contentSecondary))
                    .frame(width: 22, height: 22)
            }
            .buttonStyle(.plain)
            .fixedSize()
            .layoutPriority(2)
            .help("Hide Inspector")
        }
        .padding(.horizontal, 8)
        .padding(.vertical, 8)
        .background(Color(nsColor: chrome.surface))
        .onAppear {
            let next = SessionManager.shared.panes[state.focusedPane]?.git
            state.modeBarGitSummaryForTesting = next
            if focusedGitSummary != next {
                focusedGitSummary = next
            }
        }
        .onChange(of: state.focusedPane) { _, newPane in
            let next = SessionManager.shared.panes[newPane]?.git
            state.modeBarGitSummaryForTesting = next
            if focusedGitSummary != next {
                focusedGitSummary = next
            }
        }
        .onReceive(AgentStreamStore.shared.$paneInfoRevision) { _ in
            let next = SessionManager.shared.panes[state.focusedPane]?.git
            state.modeBarGitSummaryForTesting = next
            if focusedGitSummary != next {
                focusedGitSummary = next
            }
        }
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
            ScrollView(.horizontal, showsIndicators: false) {
                HStack(spacing: 2) {
                    ForEach(availableModes, id: \.self) { mode in
                        modeSegment(mode, allowTruncation: false)
                    }
                }
            }
        }
    }

    private func modeSegment(_ mode: InspectorMode, allowTruncation: Bool) -> some View {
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
        return Button {
            state.mode = mode
        } label: {
            HStack(spacing: 4) {
                Image(systemName: iconName)
                    .font(.system(size: 10.5, weight: .semibold))
                Text(labelText)
                    .font(.system(size: 11.5, weight: selected ? .semibold : .medium))
                    .lineLimit(1)
                    .truncationMode(.tail)
                    .frame(maxWidth: (!allowTruncation && !isCoreMode) ? 140 : nil, alignment: .leading)
                if mode == .tasks, let summary = todoSummary, summary.total > 0 {
                    Text("\(summary.done)/\(summary.total)")
                        .font(.system(size: 10, weight: .semibold).monospacedDigit())
                        .foregroundStyle(
                            Color(nsColor: summary.isAllDone ? chrome.success : chrome.info)
                        )
                } else if mode == .diff, let git = focusedGitSummary, (git.added > 0 || git.removed > 0) {
                    Circle()
                        .fill(Color(nsColor: chrome.warning))
                        .frame(width: 5, height: 5)
                }
            }
            .fixedSize(horizontal: isCoreMode || !allowTruncation, vertical: false)
            .foregroundStyle(Color(nsColor: selected ? chrome.contentPrimary : chrome.contentSecondary))
            .padding(.horizontal, 7.5)
            .padding(.vertical, 4)
            .background(
                RoundedRectangle(cornerRadius: 6, style: .continuous)
                    .fill(Color(nsColor: selected ? chrome.selected : .clear))
            )
            .overlay(
                RoundedRectangle(cornerRadius: 6, style: .continuous)
                    .strokeBorder(Color(nsColor: selected ? chrome.selectedStroke : .clear), lineWidth: 0.75)
            )
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .layoutPriority(isCoreMode ? 1 : 0)
    }
}
