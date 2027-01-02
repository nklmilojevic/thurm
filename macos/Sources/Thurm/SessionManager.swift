import AppKit
import Combine
import QuartzCore

/// Validates paths and working directories passed to `Request::NvimOpen` and Neovim spawn fallbacks,
/// matching `thurm_proto::validate_nvim_open_path` / `validate_nvim_open_cwd`.
enum NvimOpenPathValidator: Sendable {
    static let maxBytes = 4096

    static func isValidPath(_ path: String) -> Bool {
        guard !path.isEmpty, path.utf8.count <= maxBytes else { return false }
        for scalar in path.unicodeScalars {
            let v = scalar.value
            if v == 0 || v <= 0x1F || v == 0x7F || (0x80...0x9F).contains(v) {
                return false
            }
            if (0x0600...0x0605).contains(v)
                || v == 0x061C
                || (0x200B...0x200F).contains(v)
                || (0x2028...0x202E).contains(v)
                || (0x2060...0x206F).contains(v)
                || v == 0xFEFF {
                return false
            }
            switch scalar.properties.generalCategory {
            case .control, .format, .lineSeparator, .paragraphSeparator:
                return false
            default:
                break
            }
        }
        return true
    }

    static func isValidCwd(_ cwd: String) -> Bool {
        guard isValidPath(cwd) else { return false }
        return cwd.hasPrefix("/") || cwd == "~" || cwd.hasPrefix("~/")
    }
}

/// Owns the connection lifecycle, every window/tab/split, pane metadata and layout
/// persistence. All methods run on the main thread.
@MainActor
final class SessionManager: NSObject, CoreDelegate {
    static let shared = SessionManager()

    var config = AppConfig() {
        didSet { Motion.speed = config.animationSpeed }
    }
    /// Cmd+Plus / Cmd+Minus override of `config.fontSize` (not persisted).
    var fontSizeOverride: CGFloat?
    /// View > Tabs in Sidebar when config.toml cannot record it (read-only, e.g. managed by Nix
    /// or Home Manager): the choice holds for this session, over reloads.
    var sidebarTabsOverride: Bool?
    var activePaneBorderOverride: Bool?
    /// View > Group Tabs by Repository, Tabs from All Workspaces and Only Active Tabs, as
    /// `sidebarTabsOverride`.
    var sidebarListingOverride: [WritableKeyPath<AppConfig, Bool>: Bool] = [:]
    /// `window.sidebar_host` chosen when config.toml cannot record it ("" for every host).
    var sidebarHostOverride: String?
    var sidebarUsageOverride: [UsageProvider: Bool] = [:]
    /// A theme chosen when config.toml cannot record it is in use (see `setTheme`).
    var sessionTheme = false
    /// Snapshot of `config.theme` before entering a live Theme Picker / Theme Tweaker preview,
    /// used to restore colors cleanly on cancel even if the daemon is disconnected.
    var prePreviewTheme: Theme?
    var effectiveFontSize: CGFloat { fontSizeOverride ?? config.fontSize }

    private(set) var controllers: [TerminalWindowController] = [] {
        didSet { invalidateLiveTabIndex() }
    }
    private var liveTabByPane: [PaneKey: TabItem] = [:]
    private var liveTabByBrowser: [String: TabItem] = [:]
    private var liveTabIndexDirty = true
    /// Every workspace (see Workspaces.swift).
    var workspaces: [Workspace] = []
    var hiddenTabInspectorByPane: [PaneKey: TabInspectorState] = [:]

    func storePendingHiddenTabInspector(_ state: TabInspectorState, for panes: [PaneKey]) {
        guard state != TabInspectorState() else {
            for pane in panes {
                hiddenTabInspectorByPane.removeValue(forKey: pane)
            }
            return
        }
        for pane in panes {
            hiddenTabInspectorByPane[pane] = state
        }
    }

    func takePendingHiddenTabInspector(for panes: [PaneKey]) -> TabInspectorState? {
        var found: TabInspectorState?
        for pane in panes {
            if let existing = hiddenTabInspectorByPane.removeValue(forKey: pane), found == nil {
                found = existing
            }
        }
        return found
    }
    var tabHistory = TabHistory()
    let undoCloseManager = UndoCloseManager()
    var suppressedCloseUntilSeq: [PaneKey: UInt64] = [:]
    var undoCloseTransport = UndoCloseTransport.live
    var terminationTransport = TerminationTransport.live
    var inFlightUndoableCloses: [HostId: Int] = [:]
    var isUndoingClose = false
    var queuedUndoCloses: [(@MainActor @Sendable (Bool) -> Void)?] = []
    var undoCloseHostEpochs: [HostId: Int] = [:]
    var undoCloseGlobalEpoch = 0
    /// Every pane of every connected daemon (a disconnected host's keep their last state).
    var panes: [PaneKey: PaneInfo] = [:] {
        didSet { paneChanges.send() }
    }
    private let paneChanges = PassthroughSubject<Void, Never>()

    func chatSourceChanges(for pane: PaneKey) -> some Publisher<Void, Never> {
        paneChanges.prepend(())
            .map { [unowned self] in self.hasChatSource(for: pane) }
            .removeDuplicates()
            .map { _ in () }
    }
    /// Panes whose current agent state is on the Dock badge but the user has seen.
    var seenAlerts: Set<PaneKey> = []
    private weak var lastKeyController: TerminalWindowController?
    private weak var lastRegularKeyController: TerminalWindowController?

    var isTerminating = false
    /// Monotonically incremented whenever theme/font/config changes are applied to the UI, so
    /// cached background `TabItem`s can refresh lazily when mounted.
    var configGeneration: UInt64 = 0
    /// Cached settings descriptor document used by Command Palette (refreshed when `configGeneration` advances).
    var cachedSettingsDocument: SettingsDocument?
    var cachedSettingsDocGeneration: UInt64 = .max
    /// Re-entrant guard suppressing native `NSWindowTabGroup` KVO storms during batch switches.
    private var workspaceSwitchDepth = 0
    var isSwitchingWorkspace: Bool { workspaceSwitchDepth > 0 }

    /// Layout saving starts only after the initial restore, so a failed start never
    /// overwrites the stored layout with an empty one.
    var sessionReady = false
    /// Called after each successful restore, once the session is usable.
    var onSessionReady: (() -> Void)?
    /// Restores in a row whose ListPanes or GetLayout failed.
    var restoreFailures = 0
    var lastLayoutJSON: String?
    var layoutRevision: UInt64 = 0
    var layoutSaveInFlight = false
    var pendingLayoutSave = false
    var layoutFetchInFlight = false
    var pendingExternalLayoutSync = false
    var isReconcilingExternalLayout = false
    /// Per-remote-host layout sync state (`GetLayoutVersioned` / `SetLayoutIfMatch` / `LayoutChanged`).
    var remoteLayoutStates: [HostId: RemoteLayoutSyncState] = [:]
    /// Remote panes created on this Mac whose layout save has not yet been confirmed by their host,
    /// protecting them from being dropped by an intervening `Event::LayoutChanged` or CAS conflict.
    var pendingCreatedRemotePanes: [HostId: Set<PaneKey>] = [:]
    var lastReportedUiWindow: Bool?
    var onLayoutSaveForTesting: ((String, Bool, Bool) -> Void)?
    var onRemoteLayoutSaveForTesting: ((HostId, String, Bool) -> Void)?
    var onUiWindowReportedForTesting: ((Bool) -> Void)?
    var askArenaTabCloseHandlerForTesting: ((String, [TaskRecord]) -> TerminalWindowController.ArenaCloseChoice)?
    var askBusyCloseHandlerForTesting: (([PaneInfo]) -> Bool)?
    typealias NvimSplitRequester = @MainActor (_ pane: PaneKey, _ dir: SplitDirName, _ completion: @escaping @MainActor @Sendable (Any?) -> Void) -> Void
    typealias NvimOpenRequester = @MainActor (_ pane: PaneKey, _ path: String, _ line: Int?, _ dir: SplitDirName, _ cwd: String?, _ completion: @escaping @MainActor @Sendable (Any?) -> Void) -> Void
    var nvimSplitRequesterForTesting: NvimSplitRequester?
    var nativeSplitFallbackForTesting: (@MainActor (_ controller: TerminalWindowController, _ target: PaneKey, _ direction: SplitDirName) -> Void)?
    var nvimOpenRequesterForTesting: NvimOpenRequester?
    var nvimSpawnHandlerForTesting: (@MainActor (_ pane: PaneKey, _ command: [String], _ cwd: String?, _ mode: NeovimOpenMode) -> Void)?
    var isHostConnectedForTesting: (@MainActor (HostId) -> Bool)?
    var sessionLinkTransport = SessionLinkTransport.live
    var sessionLinkCopyToken: UInt64 = 0
    var sessionLinkOpenToken: UInt64 = 0
    var startupPendingRemoteHosts: Set<HostId> = []
    var reconcilingRemoteEpochs: [HostId: Int] = [:]
    var pendingRemoteSessionLinks: [HostId: [PendingRemoteSessionLink]] = [:]
    var sessionLinkReconciliationTimeout: TimeInterval = 15.0
    var bundledThurmNvimPathForTesting: (@MainActor () -> String?)?
    var exitedCompareGroups: Set<String> = []
    var periodicTimer: Timer?
    var reconnectAttempt = 0
    let systemObservers = SessionSystemObservers()
    var workspaceDisplayObservers: [NSObjectProtocol] = []
    /// The last Hello was refused because the daemon speaks another protocol version.
    var helloRefusedForVersion = false
    /// Tried once per launch: a daemon that did not upgrade won't on a second try.
    var daemonUpgradeTried = false
    /// Set while the daemon is replaced from `offerDaemonRestart`: the connection it drops is
    /// taken up again once that is done, not raced against the old daemon.
    var replacingDaemon = false
    var lastSentDark: Bool?
    private var sidebarRefreshPending = false
    lazy var remotePrewarmGate = RemotePrewarmGate(
        waiters: Core.shared.prewarmWaiters,
        isConnectionValid: { host, epoch in
            Core.shared.isConnected(host) && Core.shared.connectionEpoch(for: host) == epoch
        },
        planForHost: { [weak self] host in
            self?.plannedHiddenPanes(for: host) ?? []
        },
        prewarmPane: { pane in
            Core.shared.prewarm(pane)
        }
    )
    lazy var clipboardSpool = ClipboardSpoolCoordinator(
        isFocused: { [weak self] key in
            self?.isPaneFocused(key) ?? false
        },
        writeAllowed: { host in
            Remotes.shared.clipboardWriteAllowed(host)
        },
        currentEpoch: { host in
            Core.shared.connectionEpoch(for: host)
        },
        readChunk: { key, id, offset, maxBytes in
            try await Core.shared.clipboardReadChunk(
                host: key.host,
                pane: key.id,
                id: id,
                offset: offset,
                maxBytes: maxBytes
            )
        }
    )

    var agentStreamStore: AgentStreamStore { AgentStreamStore.shared }
    var agentStreamCapabilityChecker: @MainActor (HostId) -> Bool = { Core.shared.hasCapability($0, "agent-stream") }

    func supportsAgentChat(for pane: PaneKey) -> Bool {
        hasChatSource(for: pane) && agentStreamCapabilityChecker(pane.host)
    }

    func canOpenChat(for pane: PaneKey) -> Bool {
        guard agentStreamCapabilityChecker(pane.host) else { return false }
        if agentStreamStore.acpState(for: pane) != nil {
            return panes[pane]?.alive ?? true
        }
        guard let info = panes[pane], info.alive else { return false }
        if let agent = info.agent {
            return PaneAgentStream.isTranscriptCapable(agentKind: agent.kind)
        }
        return true
    }

    private func hasChatSource(for pane: PaneKey) -> Bool {
        if agentStreamStore.acpState(for: pane) != nil {
            return panes[pane]?.alive ?? true
        }
        guard let info = panes[pane], info.alive, let agent = info.agent else { return false }
        return PaneAgentStream.isTranscriptCapable(agentKind: agent.kind)
    }

    func acpStateDidChange(for pane: PaneKey) {
        guard let t = tab(for: pane) else { return }
        t.content.syncAgentChatMode(for: pane, info: panes[pane])
    }

    private override init() {
        super.init()
        wireBrowserManager()
        NewTaskSheetPresenter.shared.launchHandler = { request in
            switch request.mode {
            case .single:
                _ = try await SessionManager.shared.startAgentTask(request)
            case .compare:
                _ = try await SessionManager.shared.startCompareArena(request)
            }
        }
    }

    func withWorkspaceSwitchBatch<T>(_ body: @MainActor () -> T) -> T {
        workspaceSwitchDepth += 1
        defer { workspaceSwitchDepth -= 1 }
        return body()
    }

    /// Drops `id` from the Rust core's warm pane LRU cache when a pane closes.
    func evictWarmPane(_ id: PaneKey) {
        Core.shared.evictPane(id)
    }

    /// Prewarms background tabs' visible panes into the Rust core's warm LRU cache (bounded per
    /// host by `Core.warmPaneLimit`) so switching tabs paints on frame 0 without a daemon round-trip.
    func prewarmWorkspaceTabs(_ tabs: [TabItem], excluding selected: TabItem?) {
        let budget = Int(Core.warmPaneLimit)
        guard budget > 0 else { return }
        var remaining: [HostId: Int] = [:]
        for tab in tabs where tab !== selected && !tab.isClosed {
            for pane in tab.content.visiblePaneIds {
                guard Core.shared.isConnected(pane.host) else { continue }
                let left = remaining[pane.host] ?? budget
                guard left > 0 else { continue }
                Core.shared.prewarm(pane)
                remaining[pane.host] = left - 1
            }
        }
    }

    /// Prewarms hidden workspaces' tabs (selected tab of each workspace first, ordered by recency)
    /// for `host` (or all connected hosts when nil) so even the first switch to a local or remote
    /// workspace paints immediately with zero RTT.
    func prewarmHiddenWorkspaces(for host: HostId? = nil) {
        for pane in plannedHiddenPanes(for: host) {
            Core.shared.prewarm(pane)
        }
    }

    func plannedHiddenPanes(for host: HostId? = nil) -> [PaneKey] {
        let hidden = workspacesByRecency
            .filter { !isShown($0) && (host == nil || $0.host == host) }
            .map { (host: $0.host, selectedIndex: $0.hiddenSelectedTab, tabPanes: $0.hiddenTabs.map(\.panes)) }
        return SessionStringLogic.prewarmPlan(hiddenWorkspaces: hidden,
                                              filterHost: host,
                                              limitPerHost: Int(Core.warmPaneLimit),
                                              isConnected: { Core.shared.isConnected($0) })
    }

    func scheduleStaggeredPrewarm(for host: HostId, epoch: Int, waitingFor visiblePanes: Set<PaneKey>) {
        remotePrewarmGate.schedule(for: host, epoch: epoch, waitingFor: visiblePanes)
    }

    func notePaneFrameArrived(_ pane: PaneKey, epoch: Int) {
        remotePrewarmGate.notePaneFrameArrived(pane, epoch: epoch)
    }

    func cancelPrewarmScheduling(for host: HostId) {
        remotePrewarmGate.cancel(for: host)
    }

    func cancelAllPrewarmScheduling() {
        remotePrewarmGate.cancelAll()
    }

    // MARK: - Daemon queries

    /// `host`'s panes; nil when it did not answer.
    func fetchPanes(host: HostId = localHost) -> [PaneInfo]? {
        let start = CACurrentMediaTime()
        let resp = Core.shared.request("\"ListPanes\"", host: host)
        let elapsedMs = max(0, (CACurrentMediaTime() - start) * 1000)
        guard let v = JSON.variant(resp), PaneInfo.listVariantNames.contains(v.name),
              let list = v.payload as? [Any]
        else {
            DiagnosticsCollector.shared.recordRPC(host: host, method: "ListPanes", durationMs: elapsedMs,
                                                isError: true, summary: "failed")
            return nil
        }
        DiagnosticsCollector.shared.recordRPC(host: host, method: "ListPanes", durationMs: elapsedMs,
                                            isError: false, summary: "\(list.count) panes")
        DiagnosticsCollector.shared.recordNetworkSample(
            host: host, transport: host == localHost ? .unix : nil, state: .connected,
            rttMs: elapsedMs)
        return list.compactMap { PaneInfo(json: $0, host: host) }
    }

    func fetchPaneInfo(_ key: PaneKey) -> PaneInfo? {
        let start = CACurrentMediaTime()
        let resp = Core.shared.request(object: ["PaneInfo": ["pane": key.number]], host: key.host)
        let elapsedMs = max(0, (CACurrentMediaTime() - start) * 1000)
        guard let v = JSON.variant(resp), PaneInfo.singleVariantNames.contains(v.name) else {
            DiagnosticsCollector.shared.recordRPC(host: key.host, method: "PaneInfo", durationMs: elapsedMs,
                                                isError: true, summary: "pane \(key.number)")
            return nil
        }
        DiagnosticsCollector.shared.recordRPC(host: key.host, method: "PaneInfo", durationMs: elapsedMs,
                                            isError: false, summary: "pane \(key.number)")
        return PaneInfo(json: v.payload, host: key.host)
    }

    /// nil when the daemon did not answer (or its layout does not parse); an empty layout when
    /// it has none saved.
    func fetchLayout() -> Layout? {
        let start = CACurrentMediaTime()
        let resp = Core.shared.request("\"GetLayout\"")
        let elapsedMs = max(0, (CACurrentMediaTime() - start) * 1000)
        guard let v = JSON.variant(resp), v.name == "Layout" else {
            DiagnosticsCollector.shared.recordRPC(host: localHost, method: "GetLayout", durationMs: elapsedMs,
                                                isError: true, summary: "failed")
            return nil
        }
        DiagnosticsCollector.shared.recordRPC(host: localHost, method: "GetLayout", durationMs: elapsedMs,
                                            isError: false, summary: "ok")
        guard let json = v.payload as? String else { return v.payload is NSNull ? Layout(windows: []) : nil }
        return Layout.from(json: json)
    }

    func fetchLayoutVersioned() -> (layout: Layout, rev: UInt64)? {
        if Core.shared.hasCapability(localHost, "layout-sync") {
            let start = CACurrentMediaTime()
            let resp = Core.shared.request("\"GetLayoutVersioned\"")
            let elapsedMs = max(0, (CACurrentMediaTime() - start) * 1000)
            guard let v = JSON.variant(resp),
                  v.name == "LayoutVersioned",
                  let d = v.payload as? [String: Any]
            else {
                DiagnosticsCollector.shared.recordRPC(host: localHost, method: "GetLayoutVersioned",
                                                    durationMs: elapsedMs, isError: true, summary: "failed")
                return nil
            }
            let rev = jsonUInt64(d["rev"]) ?? 0
            DiagnosticsCollector.shared.recordRPC(host: localHost, method: "GetLayoutVersioned",
                                                durationMs: elapsedMs, isError: false, summary: "rev=\(rev)")
            if let json = jsonString(d["json"]) {
                guard let layout = Layout.from(json: json) else { return nil }
                return (layout, rev)
            }
            return (d["json"] == nil || d["json"] is NSNull) ? (Layout(windows: []), rev) : nil
        }
        guard let layout = fetchLayout() else { return nil }
        return (layout, 0)
    }

    func syncUiWindowState(force: Bool = false) {
        let hasOpenWindow = !regularControllers.isEmpty
        if let hook = onUiWindowReportedForTesting {
            if force || lastReportedUiWindow != hasOpenWindow {
                lastReportedUiWindow = hasOpenWindow
                hook(hasOpenWindow)
            }
            return
        }
        guard Core.shared.isConnected(localHost) else {
            lastReportedUiWindow = nil
            return
        }
        guard Core.shared.hasCapability(localHost, "ui-window") else { return }
        if !force && lastReportedUiWindow == hasOpenWindow { return }
        lastReportedUiWindow = hasOpenWindow
        Core.shared.send(object: ["SetUiWindow": ["open": hasOpenWindow]], host: localHost)
        DiagnosticsCollector.shared.recordEvent(direction: .request, host: localHost, kind: "SetUiWindow",
                                              summary: "open=\(hasOpenWindow)")
    }

    /// Creates a pane in `host`'s daemon (default: the host of the pane it inherits from).
    /// Returns its key.
    func createPane(cols: Int, rows: Int, inheritFrom: PaneKey?, preset: String? = nil,
                    forkFrom: PaneKey? = nil, host: HostId? = nil, cwd: String? = nil,
                    command: [String]? = nil, hold: Bool = false) -> PaneKey? {
        let host = host ?? forkFrom?.host ?? inheritFrom?.host ?? localHost
        guard Core.shared.isConnected(host) else {
            currentController?.content.focusedView?.showToast(
                "\(host) is not connected (\(Remotes.shared.phaseLabel(host)))", duration: 4)
            return nil
        }
        // Only a pane of the same daemon can pass on its directory or session.
        let request = createPanePayload(cols: cols, rows: rows, inheritFrom: inheritFrom, preset: preset,
                                        forkFrom: forkFrom, host: host, cwd: cwd, command: command, hold: hold)
        let start = CACurrentMediaTime()
        let resp = Core.shared.request(object: request, host: host)
        let elapsedMs = max(0, (CACurrentMediaTime() - start) * 1000)
        guard let v = JSON.variant(resp), v.name == "PaneCreated",
              let payload = v.payload as? [String: Any], let id = jsonUInt64(payload["pane"])
        else {
            DiagnosticsCollector.shared.recordRPC(host: host, method: "CreatePane", durationMs: elapsedMs,
                                                isError: true, summary: "failed")
            showError(forkFrom != nil ? "Could not fork the agent session" : "Could not start a new shell",
                      response: resp)
            return nil
        }
        DiagnosticsCollector.shared.recordRPC(host: host, method: "CreatePane", durationMs: elapsedMs,
                                            isError: false, summary: "pane \(id)")
        let key = PaneKey(host, id)
        if key.isRemote {
            pendingCreatedRemotePanes[host, default: []].insert(key)
        }
        if let info = fetchPaneInfo(key) { panes[key] = info }
        return key
    }

    enum CreatePaneError: LocalizedError, Sendable {
        case notConnected(HostId, String)
        case daemon(String)
        case invalidResponse

        var errorDescription: String? {
            switch self {
            case .notConnected(let host, let phase):
                return phase.isEmpty ? "\(host) is not connected." : "\(host) is not connected (\(phase))."
            case .daemon(let message):
                return message
            case .invalidResponse:
                return "Unexpected daemon response while creating pane."
            }
        }
    }

    private var earlyExitWatchers: [PaneKey: (task: Task<Void, Never>, onEarlyExit: @MainActor () -> Void)] = [:]

    /// Watches `pane` for an immediate unexpected exit within `timeout` seconds (e.g. missing command).
    func watchEarlyPaneExit(
        _ pane: PaneKey,
        timeout: TimeInterval = 1.5,
        onEarlyExit: @escaping @MainActor () -> Void
    ) {
        cancelEarlyPaneExitWatch(pane)
        let nanos = UInt64(max(0.1, timeout) * 1_000_000_000)
        let task = Task { @MainActor [weak self] in
            try? await Task.sleep(nanoseconds: nanos)
            guard !Task.isCancelled else { return }
            self?.earlyExitWatchers.removeValue(forKey: pane)
        }
        earlyExitWatchers[pane] = (task: task, onEarlyExit: onEarlyExit)
    }

    func cancelEarlyPaneExitWatch(_ pane: PaneKey) {
        if let existing = earlyExitWatchers.removeValue(forKey: pane) {
            existing.task.cancel()
        }
    }

    /// Handles `PaneExited` for early-exit watchers: clean exit (`code == 0`, e.g. `:q`) cancels
    /// the watch silently; non-zero or signal exit triggers the missing-command toast.
    func notePaneExited(_ pane: PaneKey, code: Int?) {
        if code == 0 {
            cancelEarlyPaneExitWatch(pane)
            return
        }
        if let watcher = earlyExitWatchers.removeValue(forKey: pane) {
            watcher.task.cancel()
            watcher.onEarlyExit()
        }
    }

    /// Asynchronously creates a pane in `host`'s daemon without blocking `@MainActor` on slow tunnels.
    func createPaneAsync(
        cols: Int,
        rows: Int,
        inheritFrom: PaneKey?,
        preset: String? = nil,
        forkFrom: PaneKey? = nil,
        host: HostId? = nil,
        cwd: String? = nil,
        command: [String]? = nil,
        hold: Bool = false,
        timeout: TimeInterval = Core.mainThreadTimeout,
        completion: @escaping @MainActor @Sendable (Result<PaneKey, Error>) -> Void
    ) {
        let targetHost = host ?? forkFrom?.host ?? inheritFrom?.host ?? localHost
        guard Core.shared.isConnected(targetHost) else {
            let phase = Remotes.shared.phaseLabel(targetHost)
            DispatchQueue.main.async {
                MainActor.assumeIsolated {
                    completion(.failure(CreatePaneError.notConnected(targetHost, phase)))
                }
            }
            return
        }
        let request = createPanePayload(
            cols: cols,
            rows: rows,
            inheritFrom: inheritFrom,
            preset: preset,
            forkFrom: forkFrom,
            host: targetHost,
            cwd: cwd,
            command: command,
            hold: hold
        )
        let startEpoch = Core.shared.connectionEpoch(for: targetHost)
        let start = CACurrentMediaTime()
        Core.shared.requestAsync(object: request, host: targetHost, timeout: timeout) { [weak self] resp in
            guard let self else { return }
            let elapsedMs = max(0, (CACurrentMediaTime() - start) * 1000)
            guard let v = JSON.variant(resp),
                  v.name == "PaneCreated",
                  let payload = v.payload as? [String: Any],
                  let id = jsonUInt64(payload["pane"]) else {
                DiagnosticsCollector.shared.recordRPC(
                    host: targetHost,
                    method: "CreatePane",
                    durationMs: elapsedMs,
                    isError: true,
                    summary: "failed"
                )
                if let d = resp as? [String: Any], let err = jsonString(d["error"]) {
                    completion(.failure(CreatePaneError.daemon(err)))
                } else if resp == nil {
                    completion(.failure(CreatePaneError.notConnected(targetHost, Remotes.shared.phaseLabel(targetHost))))
                } else {
                    completion(.failure(CreatePaneError.invalidResponse))
                }
                return
            }
            DiagnosticsCollector.shared.recordRPC(
                host: targetHost,
                method: "CreatePane",
                durationMs: elapsedMs,
                isError: false,
                summary: "pane \(id)"
            )
            let key = PaneKey(targetHost, id)
            let stillSameConnection = Core.shared.isConnected(targetHost)
                && Core.shared.connectionEpoch(for: targetHost) == startEpoch
            if key.isRemote, stillSameConnection {
                self.pendingCreatedRemotePanes[targetHost, default: []].insert(key)
            }
            if stillSameConnection {
                Core.shared.requestAsync(
                    object: ["PaneInfo": ["pane": key.number]],
                    host: targetHost,
                    timeout: Core.mainThreadTimeout
                ) { [weak self] infoResp in
                    guard let self,
                          Core.shared.isConnected(targetHost),
                          Core.shared.connectionEpoch(for: targetHost) == startEpoch,
                          let iv = JSON.variant(infoResp),
                          PaneInfo.singleVariantNames.contains(iv.name),
                          let info = PaneInfo(json: iv.payload, host: targetHost) else { return }
                    self.panes[key] = info
                }
            }
            completion(.success(key))
        }
    }

    /// Evaluates whether an asynchronously created pane on `host` may be inserted into `controller`
    /// (and optionally split/attached onto `requiredTargetPane`), cleaning up any orphaned pane via
    /// `ClosePane` when the connection epoch is still live.
    @discardableResult
    func validateOrCleanupAsyncPane(
        _ pane: PaneKey,
        expectedEpoch: Int,
        controller: TerminalWindowController?,
        requiresController: Bool,
        expectedWorkspaceID: UInt64? = nil,
        requiredTargetPane: PaneKey? = nil
    ) -> Bool {
        let decision = AsyncPaneCompletionPolicy.decide(
            isTerminating: isTerminating,
            isConnected: undoCloseTransport.isConnected(pane.host),
            expectedEpoch: expectedEpoch,
            currentEpoch: Core.shared.connectionEpoch(for: pane.host),
            requiresController: requiresController,
            controllerClosed: controller?.isClosed ?? true,
            hasWindow: controller?.window != nil,
            expectedWorkspaceID: expectedWorkspaceID,
            currentWorkspaceID: controller?.workspaceID,
            requiredTargetPane: requiredTargetPane,
            controllerPaneIDs: controller.map { Set($0.content.paneIds) }
        )
        switch decision {
        case .proceed:
            return true
        case .orphanClosePane:
            pendingCreatedRemotePanes[pane.host]?.remove(pane)
            sendClosePane(pane)
            return false
        case .dropWithoutClose:
            pendingCreatedRemotePanes[pane.host]?.remove(pane)
            panes.removeValue(forKey: pane)
            return false
        }
    }

    func createPanePayload(cols: Int, rows: Int, inheritFrom: PaneKey?, preset: String? = nil,
                           forkFrom: PaneKey? = nil, host: HostId, cwd: String? = nil,
                           command: [String]? = nil, hold: Bool = false) -> [String: Any] {
        let shaper = FontShaper.shared(scale: newPaneScale)
        return SessionStringLogic.createPanePayload(
            cols: cols,
            rows: rows,
            cellWidth: shaper?.cellWidth ?? 8,
            cellHeight: shaper?.cellHeight ?? 16,
            inheritFrom: inheritFrom,
            preset: preset,
            forkFrom: forkFrom,
            host: host,
            cwd: cwd,
            command: command,
            hold: hold
        )
    }

    /// The backing scale of the window new panes open in (not the main screen's: the window
    /// may be on another display).
    private var newPaneScale: CGFloat {
        currentController?.window?.backingScaleFactor ?? NSScreen.main?.backingScaleFactor ?? 2
    }

    /// Grid size that fits in `size` points.
    func gridSize(forPoints size: NSSize) -> (cols: Int, rows: Int) {
        let scale = newPaneScale
        guard let s = FontShaper.shared(scale: scale) else {
            return (config.columns, config.rows)
        }
        return SessionReconnectPolicy.clampedGridSize(
            points: size,
            scale: scale,
            paddingX: config.paddingX,
            paddingY: config.paddingY,
            cellWidth: s.cellWidth,
            cellHeight: s.cellHeight,
            fallbackCols: config.columns,
            fallbackRows: config.rows
        )
    }

    /// Content size of a new window: `columns`×`rows` cells plus padding.
    func defaultContentSize() -> NSSize {
        let scale = NSScreen.main?.backingScaleFactor ?? 2
        guard let s = FontShaper.shared(scale: scale) else { return NSSize(width: 900, height: 600) }
        let w = CGFloat(config.columns * s.cellWidth) / scale + 2 * config.paddingX + 1
        let h = CGFloat(config.rows * s.cellHeight) / scale + 2 * config.paddingY + 1
        return NSSize(width: ceil(w), height: ceil(h))
    }

    // MARK: - Windows and tabs

    var liveControllers: [TerminalWindowController] {
        controllers.filter { !$0.isClosed }
    }

    /// Every live controller but the quick terminal's.
    var regularControllers: [TerminalWindowController] {
        liveControllers.filter { !$0.isQuick }
    }

    /// Every live tab across all open windows (including hosted tabs in single-window sidebar mode).
    var liveTabs: [TabItem] {
        liveControllers.flatMap(\.tabs).filter { !$0.isClosed }
    }

    /// Every live regular tab (excluding the quick terminal).
    var regularTabs: [TabItem] {
        regularControllers.flatMap(\.tabs).filter { !$0.isClosed }
    }

    /// The controller of the key window, else the last key one (the quick terminal only while
    /// it is on screen).
    var currentController: TerminalWindowController? {
        if let c = NSApp?.keyWindow?.windowController as? TerminalWindowController, !c.isClosed { return c }
        if let c = NSApp?.mainWindow?.windowController as? TerminalWindowController, !c.isClosed { return c }
        if let c = lastKeyController, !c.isClosed, !c.isQuick || QuickTerminal.shared.isShown { return c }
        return currentRegularController
    }

    /// `currentController`, or the last regular window's when that is the quick terminal: where
    /// new tabs and workspaces go.
    var currentRegularController: TerminalWindowController? {
        if let c = NSApp?.keyWindow?.windowController as? TerminalWindowController, !c.isClosed, !c.isQuick {
            return c
        }
        if let c = lastRegularKeyController, !c.isClosed { return c }
        return regularControllers.last
    }

    func invalidateLiveTabIndex() {
        liveTabIndexDirty = true
        liveTabByPane.removeAll(keepingCapacity: true)
        liveTabByBrowser.removeAll(keepingCapacity: true)
    }

    private func ensureLiveTabIndex() -> [PaneKey: TabItem] {
        if liveTabIndexDirty {
            liveTabByPane.removeAll(keepingCapacity: true)
            liveTabByBrowser.removeAll(keepingCapacity: true)
            for tab in liveTabs {
                for pane in tab.content.paneIds where liveTabByPane[pane] == nil {
                    liveTabByPane[pane] = tab
                }
                for bid in tab.content.browserIds where liveTabByBrowser[bid] == nil {
                    liveTabByBrowser[bid] = tab
                }
            }
            liveTabIndexDirty = false
        }
        return liveTabByPane
    }

    func tab(for pane: PaneKey) -> TabItem? {
        ensureLiveTabIndex()[pane]
    }

    func refreshParkedChips(for panes: Set<PaneKey>) {
        var seenTabs = Set<ObjectIdentifier>()
        for pane in panes {
            guard let t = tab(for: pane), seenTabs.insert(ObjectIdentifier(t)).inserted else { continue }
            t.content.refreshHeaders()
        }
    }

    func tab(forBrowser id: String) -> TabItem? {
        _ = ensureLiveTabIndex()
        return liveTabByBrowser[id]
    }

    func controller(for pane: PaneKey) -> TerminalWindowController? {
        tab(for: pane)?.windowController
    }

    func view(for pane: PaneKey) -> TerminalView? {
        tab(for: pane)?.content.views[pane]
    }

    /// Every view of `host`'s panes (including cached background workspace tabs).
    func views(of host: HostId) -> [TerminalView] {
        let live = liveTabs.flatMap { $0.content.views.values.filter { $0.pane.host == host } }
        let cached = workspaces.compactMap(\.cachedTabs).joined()
            .flatMap { $0.content.views.values.filter { $0.pane.host == host } }
        return live + cached
    }

    func makeController(tabs: [TabItem], selectedIndex: Int = 0, frame: NSRect?,
                        quick: Bool = false) -> TerminalWindowController {
        let c = TerminalWindowController(tabs: tabs, selectedIndex: selectedIndex,
                                         contentSize: defaultContentSize(), quick: quick)
        if let frame = frame {
            c.window?.setFrame(frame, display: false)
        }
        controllers.append(c)
        if !quick { syncUiWindowState() }
        return c
    }

    func makeController(root: SplitNode, focused: PaneKey, zoomed: PaneKey?, title: String?,
                        frame: NSRect?, quick: Bool = false, floating: [FloatingPane]? = nil,
                        floatingBrowsers: [FloatingBrowser]? = nil,
                        floatingPluginBlocks: [FloatingPluginBlock]? = nil,
                        floatingOrder: [FloatingSurfaceRef]? = nil,
                        floatingHidden: Bool? = nil,
                        focusedBrowser: String? = nil, zoomedBrowser: String? = nil,
                        focusedPluginBlock: String? = nil, focusedPluginBlockHost: String? = nil,
                        zoomedPluginBlock: String? = nil, zoomedPluginBlockHost: String? = nil) -> TerminalWindowController {
        let c = TerminalWindowController(root: root, focused: focused, zoomed: zoomed, floating: floating ?? [],
                                         floatingBrowsers: floatingBrowsers ?? [],
                                         floatingPluginBlocks: floatingPluginBlocks ?? [],
                                         floatingOrder: floatingOrder,
                                         floatingHidden: floatingHidden ?? false,
                                         focusedBrowser: focusedBrowser,
                                         zoomedBrowser: zoomedBrowser,
                                         focusedPluginBlock: focusedPluginBlock,
                                         focusedPluginBlockHost: focusedPluginBlockHost,
                                         zoomedPluginBlock: zoomedPluginBlock,
                                         zoomedPluginBlockHost: zoomedPluginBlockHost,
                                         title: title, contentSize: defaultContentSize(), quick: quick)
        if let frame = frame {
            c.window?.setFrame(frame, display: false)
        }
        controllers.append(c)
        if !quick { syncUiWindowState() }
        return c
    }

    func attachAsTab(_ c: TerminalWindowController, to host: TerminalWindowController,
                     ordered: NSWindow.OrderingMode = .above) {
        c.workspaceID = host.workspaceID
        guard let hostWindow = host.window, let w = c.window else { return }
        w.setFrame(hostWindow.frame, display: false)
        hostWindow.addTabbedWindow(w, ordered: ordered)
        // Its sidebar lists the whole tab group from its first frame, not just itself until the
        // next refresh.
        c.tabSplit?.match(host.tabSplit)
    }

    /// Shows a window as its own window (never auto-tabbed into another one).
    func showAsNewWindow(_ c: TerminalWindowController, frame: NSRect?) {
        guard let w = c.window else { return }
        if let frame = frame {
            w.setFrame(frame, display: false)
        } else if let key = currentController?.window, key !== w, key.isVisible {
            w.setFrameTopLeftPoint(NSPoint(x: key.frame.minX + 26, y: key.frame.maxY - 26))
        } else {
            w.center()
        }
        w.tabbingMode = .disallowed
        w.makeKeyAndOrderFront(nil)
        w.tabbingMode = .preferred
    }

    /// A new shell (or an existing pane) in a new workspace (or `ws`). Thurm has one window: it
    /// switches to that workspace, or with `background` keeps showing its own; the window is
    /// made here when there is none.
    func newWindow(pane existing: PaneKey? = nil, preset: String? = nil, workspace ws: Workspace? = nil,
                   background: Bool = false) {
        let host = existing?.host ?? ws?.host ?? localHost
        let window = currentRegularController.flatMap { $0.window == nil ? nil : $0 }
        if existing == nil && Core.shared.isDirectHost(host) {
            guard Core.shared.isConnected(host) else {
                currentController?.content.focusedView?.showToast(
                    "\(host) is not connected (\(Remotes.shared.phaseLabel(host)))", duration: 4)
                return
            }
            let size = gridSize(forPoints: window?.content.bounds.size ?? defaultContentSize())
            let epoch = Core.shared.connectionEpoch(for: host)
            let targetWSID = ws?.id
            let hadWindow = window != nil
            (window ?? currentController)?.content.focusedView?.showToast("Opening shell on \(host)…", duration: 4)
            createPaneAsync(cols: size.cols, rows: size.rows, inheritFrom: nil, preset: preset,
                            host: host, timeout: SessionManager.directCreatePaneTimeout) { [weak self] result in
                guard let self else { return }
                switch result {
                case .failure(let error):
                    if let targetWSID,
                       let orphanWS = self.workspace(targetWSID),
                       !self.isShown(orphanWS),
                       orphanWS.hiddenTabs.isEmpty,
                       (orphanWS.cachedTabs?.isEmpty ?? true) {
                        self.workspaces.removeAll { $0 === orphanWS }
                        self.refreshSidebars()
                    }
                    (window ?? self.currentController)?.content.focusedView?.showToast(
                        error.localizedDescription, duration: 5)
                case .success(let pane):
                    guard self.validateOrCleanupAsyncPane(
                        pane,
                        expectedEpoch: epoch,
                        controller: window,
                        requiresController: hadWindow
                    ) else {
                        if let targetWSID,
                           let orphanWS = self.workspace(targetWSID),
                           !self.isShown(orphanWS),
                           orphanWS.hiddenTabs.isEmpty,
                           (orphanWS.cachedTabs?.isEmpty ?? true) {
                            self.workspaces.removeAll { $0 === orphanWS }
                            self.refreshSidebars()
                        }
                        return
                    }
                    let resolvedWS = targetWSID.flatMap { self.workspace($0) }
                    if targetWSID != nil && resolvedWS == nil {
                        self.sendClosePane(pane)
                        return
                    }
                    self.newWindow(pane: pane, preset: preset, workspace: resolvedWS, background: background)
                }
            }
            return
        }
        var id = existing
        if id == nil {
            let size = gridSize(forPoints: window?.content.bounds.size ?? defaultContentSize())
            id = createPane(cols: size.cols, rows: size.rows, inheritFrom: nil, preset: preset, host: host)
        }
        guard let pane = id else { return }
        if let window {
            let target = ws ?? makeWorkspace(host: host)
            addHiddenTab(pane, handoff: nil, to: target, in: window, reveal: !background)
            return
        }
        let c = makeController(root: .leaf(pane), focused: pane, zoomed: nil, title: nil, frame: nil)
        c.workspaceID = (ws ?? makeWorkspace(host: host)).id
        showAsNewWindow(c, frame: nil)
        scheduleLayoutSave()
    }

    /// Always opens a dedicated regular window with a new workspace and shell (even when another
    /// window is already open), used by the Dock / Menu Bar "New Window" action.
    func openNewRegularWindow(host: HostId = localHost) {
        if Core.shared.isDirectHost(host) {
            guard Core.shared.isConnected(host) else {
                currentController?.content.focusedView?.showToast(
                    "\(host) is not connected (\(Remotes.shared.phaseLabel(host)))", duration: 4)
                return
            }
            let size = gridSize(forPoints: defaultContentSize())
            let epoch = Core.shared.connectionEpoch(for: host)
            currentController?.content.focusedView?.showToast("Opening shell on \(host)…", duration: 4)
            createPaneAsync(cols: size.cols, rows: size.rows, inheritFrom: nil,
                            host: host, timeout: SessionManager.directCreatePaneTimeout) { [weak self] result in
                guard let self else { return }
                switch result {
                case .failure(let error):
                    self.currentController?.content.focusedView?.showToast(error.localizedDescription, duration: 5)
                case .success(let pane):
                    guard self.validateOrCleanupAsyncPane(
                        pane,
                        expectedEpoch: epoch,
                        controller: nil,
                        requiresController: false
                    ) else { return }
                    let ws = self.makeWorkspace(host: host)
                    let c = self.makeController(root: .leaf(pane), focused: pane, zoomed: nil, title: nil, frame: nil)
                    c.workspaceID = ws.id
                    self.showAsNewWindow(c, frame: nil)
                    self.scheduleLayoutSave()
                }
            }
            return
        }
        let size = gridSize(forPoints: defaultContentSize())
        guard let pane = createPane(cols: size.cols, rows: size.rows, inheritFrom: nil, host: host) else { return }
        let ws = makeWorkspace(host: host)
        let c = makeController(root: .leaf(pane), focused: pane, zoomed: nil, title: nil, frame: nil)
        c.workspaceID = ws.id
        showAsNewWindow(c, frame: nil)
        scheduleLayoutSave()
    }

    /// Cmd+T: a new tab next to `host`, inheriting the focused pane's cwd. The pane runs on
    /// the daemon of `host`'s workspace (a remote workspace's tabs are that host's panes). A pane
    /// of another host goes to a workspace of that host: the window switches to it with
    /// `reveal`, else it waits in the background. Returns the pane.
    @discardableResult
    func newTab(from hostIn: TerminalWindowController?, pane existing: PaneKey? = nil, preset: String? = nil,
                cwd: String? = nil, host daemonIn: HostId? = nil, handoff: String? = nil,
                reveal: Bool = false, background: Bool = false, append: Bool = false,
                ordered: NSWindow.OrderingMode = .above) -> PaneKey? {
        // The quick terminal has one tab: new ones go to the last regular window.
        var host = hostIn ?? currentController
        if host?.isQuick ?? false { host = currentRegularController }
        let daemon = daemonIn ?? existing?.host ?? host.flatMap { workspace($0.workspaceID)?.host } ?? host?.host
            ?? localHost
        if existing == nil && Core.shared.isDirectHost(daemon) {
            guard Core.shared.isConnected(daemon) else {
                (host ?? currentController)?.content.focusedView?.showToast(
                    "\(daemon) is not connected (\(Remotes.shared.phaseLabel(daemon)))", duration: 4)
                return nil
            }
            let capturedHost = host
            let epoch = Core.shared.connectionEpoch(for: daemon)
            let size = gridSize(forPoints: capturedHost?.content.bounds.size ?? defaultContentSize())
            capturedHost?.content.focusedView?.showToast("Opening shell on \(daemon)…", duration: 4)
            createPaneAsync(cols: size.cols, rows: size.rows, inheritFrom: capturedHost?.focusedPane,
                            preset: preset, host: daemon, cwd: cwd,
                            timeout: SessionManager.directCreatePaneTimeout) { [weak self] result in
                guard let self else { return }
                switch result {
                case .failure(let error):
                    let toastView = (capturedHost?.isClosed == false ? capturedHost : self.currentController)?
                        .content.focusedView
                    toastView?.showToast(error.localizedDescription, duration: 5)
                case .success(let pane):
                    guard self.validateOrCleanupAsyncPane(
                        pane,
                        expectedEpoch: epoch,
                        controller: capturedHost,
                        requiresController: capturedHost != nil
                    ) else { return }
                    self.newTab(from: capturedHost, pane: pane, preset: preset, cwd: cwd, host: daemon,
                                handoff: handoff, reveal: reveal, background: background, append: append,
                                ordered: ordered)
                }
            }
            return nil
        }
        var id = existing
        if id == nil {
            let size = gridSize(forPoints: host?.content.bounds.size ?? defaultContentSize())
            id = createPane(cols: size.cols, rows: size.rows, inheritFrom: host?.focusedPane, preset: preset,
                            host: daemon, cwd: cwd)
        }
        guard let pane = id else { return nil }
        if let host, host.window != nil {
            if (workspace(host.workspaceID)?.host ?? host.host) == pane.host {
                if host.usesSingleWindowTabs && group(of: host).count == 1 {
                    let tab = TabItem(root: .leaf(pane), focused: pane, zoomed: nil)
                    tab.handoffID = handoff
                    let insertIndex: Int
                    if append || background {
                        insertIndex = host.tabs.count
                    } else {
                        insertIndex = ordered == .below ? host.selectedTabIndex : host.selectedTabIndex + 1
                    }
                    host.insertTab(tab, at: insertIndex, select: !background)
                    if !background { host.window?.makeKeyAndOrderFront(nil) }
                } else {
                    let c = makeController(root: .leaf(pane), focused: pane, zoomed: nil, title: nil, frame: nil)
                    c.handoffID = handoff
                    let anchor = append || background ? group(of: host).last ?? host : host
                    if background {
                        // Append in creation order and keep the selected tab.
                        let selected = host.window?.tabGroup?.selectedWindow ?? host.window
                        attachAsTab(c, to: anchor)
                        if let selected { selected.tabGroup?.selectedWindow = selected }
                    } else {
                        attachAsTab(c, to: anchor, ordered: ordered)
                        c.window?.makeKeyAndOrderFront(nil)
                    }
                }
            } else {
                let ws = workspacesByRecency.first { $0.host == pane.host && !isShown($0) }
                    ?? makeWorkspace(host: pane.host)
                addHiddenTab(pane, handoff: handoff, to: ws, in: host, reveal: reveal)
            }
        } else {
            // No window yet: this tab's workspace opens in the one window.
            let ws = workspacesByRecency.first { $0.host == pane.host && !isShown($0) }
                ?? makeWorkspace(host: pane.host)
            if config.sidebarTabs {
                let firstTab = TabItem(root: .leaf(pane), focused: pane, zoomed: nil)
                firstTab.handoffID = handoff
                let rest: [TabItem]
                if let cached = ws.takeCachedTabs() {
                    rest = cached.tabs
                } else {
                    rest = ws.hiddenTabs.map { TabItem(layout: $0) }
                    ws.hiddenTabs = []
                    ws.hiddenSelectedTab = 0
                }
                let frame = rest.isEmpty ? nil : currentRegularController?.window?.frame
                let c = makeController(tabs: [firstTab] + rest, selectedIndex: 0, frame: frame)
                c.workspaceID = ws.id
                ws.lastActive = Date()
                showAsNewWindow(c, frame: frame)
            } else {
                let c = makeController(root: .leaf(pane), focused: pane, zoomed: nil, title: nil, frame: nil)
                c.handoffID = handoff
                c.workspaceID = ws.id
                if !ws.hiddenTabs.isEmpty {
                    // Its hidden tabs come along.
                    let frame = currentRegularController?.window?.frame
                    withWorkspaceSwitchBatch {
                        showAsNewWindow(c, frame: frame)
                        var previous = c
                        for tab in ws.hiddenTabs {
                            let t = makeController(root: SplitNode(layout: tab.root), focused: tab.focusedKey,
                                                   zoomed: tab.zoomedKey, title: tab.title, frame: nil,
                                                   floating: tab.floating, floatingBrowsers: tab.floatingBrowsers,
                                                   floatingPluginBlocks: tab.floatingPluginBlocks,
                                                   floatingOrder: tab.floatingOrder,
                                                   floatingHidden: tab.floatingHidden,
                                                   focusedBrowser: tab.focusedBrowser,
                                                   zoomedBrowser: tab.zoomedBrowser,
                                                   focusedPluginBlock: tab.focusedPluginBlock,
                                                   focusedPluginBlockHost: tab.focusedPluginBlockHost,
                                                   zoomedPluginBlock: tab.zoomedPluginBlock,
                                                   zoomedPluginBlockHost: tab.zoomedPluginBlockHost)
                            t.adopt(tab)
                            attachAsTab(t, to: previous)
                            previous = t
                        }
                        ws.hiddenTabs = []
                        c.window?.makeKeyAndOrderFront(nil)
                    }
                    (c.window as? TerminalWindow)?.finishWorkspaceSwitchSync()
                    refreshSidebars()
                } else {
                    showAsNewWindow(c, frame: nil)
                }
            }
        }
        scheduleLayoutSave()
        return pane
    }

    /// CLI tabs follow the source pane's workspace and keep creation order.
    func newCommandTab(_ pane: PaneKey, target: PaneKey?, background: Bool) {
        if let target, let ws = workspace(containing: target), !isShown(ws) {
            addHiddenTab(pane, handoff: nil, to: ws, in: currentRegularController, reveal: !background)
            return
        }
        newTab(from: target.flatMap { controller(for: $0) } ?? currentController,
               pane: pane, background: background, append: true)
    }

    /// Cmd+D / Cmd+Shift+D.
    func splitFocused(in c: TerminalWindowController, direction: SplitDirName, preset: String? = nil,
                      fork: Bool = false, cwd: String? = nil) {
        let target = c.focusedPane
        if preset == nil,
           !fork,
           cwd == nil,
           config.nvimSplitDelegation,
           !c.content.isFloating(target),
           !c.content.isChatActive(target),
           c.content.views[target]?.isInCopyMode != true,
           isThurmNvimPane(target) {
            let sendNvimSplit: (@escaping @MainActor @Sendable (Any?) -> Void) -> Void = { completion in
                if let hook = self.nvimSplitRequesterForTesting {
                    hook(target, direction, completion)
                } else {
                    Core.shared.requestAsync(
                        object: ["NvimSplit": ["pane": target.number, "dir": direction.rawValue]],
                        host: target.host,
                        timeout: 1.5,
                        completion: completion
                    )
                }
            }
            sendNvimSplit { [weak self, weak c] resp in
                guard let self else { return }
                if JSON.variant(resp)?.name == "Ok" {
                    return
                }
                guard !self.isTerminating,
                      let c, !c.isClosed,
                      let currentTab = self.tab(for: target),
                      currentTab.windowController === c,
                      currentTab.content.contains(target) else {
                    return
                }
                self.performNativeSplit(in: c, tab: currentTab, target: target, direction: direction,
                                        preset: nil, fork: false, cwd: nil)
            }
            return
        }
        performNativeSplit(in: c, tab: c.selectedTab, target: target, direction: direction,
                           preset: preset, fork: fork, cwd: cwd)
    }

    private func performNativeSplit(
        in c: TerminalWindowController,
        tab: TabItem,
        target: PaneKey,
        direction: SplitDirName,
        preset: String?,
        fork: Bool,
        cwd: String?
    ) {
        if let hook = nativeSplitFallbackForTesting {
            hook(c, target, direction)
            return
        }
        let base = gridSize(forPoints: tab.content.views[target]?.frame.size ?? tab.content.bounds.size)
        let size = SessionReconnectPolicy.splitChildGridSize(cols: base.cols, rows: base.rows, direction: direction)
        if Core.shared.isDirectHost(target.host) {
            let host = target.host
            guard Core.shared.isConnected(host) else {
                tab.content.focusedView?.showToast(
                    "\(host) is not connected (\(Remotes.shared.phaseLabel(host)))", duration: 4)
                return
            }
            let epoch = Core.shared.connectionEpoch(for: host)
            let workspaceID = c.workspaceID
            tab.content.focusedView?.showToast("Opening split on \(host)…", duration: 4)
            createPaneAsync(cols: size.cols, rows: size.rows, inheritFrom: target, preset: preset,
                            forkFrom: fork ? target : nil, cwd: cwd,
                            timeout: SessionManager.directCreatePaneTimeout) { [weak self, weak c] result in
                guard let self else { return }
                switch result {
                case .failure(let error):
                    let toastView = (c?.isClosed == false ? c : self.currentController)?.content.focusedView
                    toastView?.showToast(error.localizedDescription, duration: 5)
                case .success(let id):
                    guard self.validateOrCleanupAsyncPane(
                              id,
                              expectedEpoch: epoch,
                              controller: c,
                              requiresController: true,
                              expectedWorkspaceID: workspaceID,
                              requiredTargetPane: target
                          ),
                          let c,
                          let currentTab = self.tab(for: target),
                          currentTab.windowController === c else { return }
                    currentTab.content.split(target: target, newPane: id, direction: direction)
                    self.scheduleLayoutSave()
                }
            }
            return
        }
        guard let id = createPane(cols: size.cols, rows: size.rows, inheritFrom: target, preset: preset,
                                  forkFrom: fork ? target : nil, cwd: cwd) else { return }
        tab.content.split(target: target, newPane: id, direction: direction)
        scheduleLayoutSave()
    }

    // MARK: - thurm-nvim Integration

    func isThurmNvimPane(_ pane: PaneKey) -> Bool {
        guard let info = panes[pane], info.alive else { return false }
        if info.program?.id == "thurm-nvim" { return true }
        return PaneInfo.normalizedExecutableName(info.foregroundName) == "thurm-nvim"
    }

    func activeThurmNvimPane(inTabOf pane: PaneKey) -> PaneKey? {
        guard let tab = tab(for: pane) else { return nil }
        if !tab.content.isFloating(pane),
           tab.content.root.contains(pane),
           isThurmNvimPane(pane) {
            return pane
        }
        return tab.content.root.panes.first { candidate in
            candidate.host == pane.host && isThurmNvimPane(candidate)
        }
    }

    private func bundledThurmNvimPath() -> String? {
        if let hook = bundledThurmNvimPathForTesting {
            return hook()
        }
        let path = Bundle.main.bundleURL.appendingPathComponent("Contents/Helpers/thurm-nvim").path
        return FileManager.default.isExecutableFile(atPath: path) ? path : nil
    }

    func resolvedNeovimSpawnCommand(path: String, line: Int?, isRemote: Bool) -> [String]? {
        guard NvimOpenPathValidator.isValidPath(path) else { return nil }
        let executable: String
        if isRemote {
            executable = "nvim"
        } else if let bundled = bundledThurmNvimPath() {
            executable = bundled
        } else {
            executable = "nvim"
        }
        if let line, line > 0 {
            return [executable, "+\(line)", "--", path]
        }
        return [executable, "--", path]
    }

    func openInNeovimSplit(
        path: String,
        line: Int?,
        relativeTo cwd: String?,
        pane: PaneKey,
        mode: NeovimOpenMode? = nil,
        onError: @escaping @MainActor (String) -> Void
    ) {
        guard NvimOpenPathValidator.isValidPath(path) else {
            onError("File path contains forbidden control or invisible characters.")
            return
        }
        let connected = isHostConnectedForTesting?(pane.host) ?? Core.shared.isConnected(pane.host)
        guard connected else {
            onError("\(pane.host) is not connected.")
            return
        }
        let validLine: Int? = line.flatMap { ($0 > 0 && $0 <= Int(UInt32.max)) ? $0 : nil }
        let rawCwd = cwd.flatMap { $0.isEmpty ? nil : $0 }
        if let rawCwd, !NvimOpenPathValidator.isValidPath(rawCwd) {
            onError("Working directory contains forbidden control or invisible characters.")
            return
        }
        let validNvimCwd = rawCwd.flatMap { NvimOpenPathValidator.isValidCwd($0) ? $0 : nil }

        let originTab = tab(for: pane)
        let originController = originTab?.windowController
        let hadOriginTab = originTab != nil
        let hadOriginWindow = originController != nil

        let spawnFallback: @MainActor () -> Void = { [weak self, weak originController] in
            guard let self, !self.isTerminating else { return }
            if hadOriginWindow {
                guard let oc = originController, !oc.isClosed else { return }
            }
            let stillConnected = self.isHostConnectedForTesting?(pane.host) ?? Core.shared.isConnected(pane.host)
            guard stillConnected else {
                onError("\(pane.host) is not connected.")
                return
            }
            guard let command = self.resolvedNeovimSpawnCommand(path: path, line: validLine, isRemote: pane.isRemote) else {
                onError("File path contains forbidden control or invisible characters.")
                return
            }
            let owningTab = self.tab(for: pane)
            if (hadOriginWindow || hadOriginTab), mode == nil, owningTab == nil {
                return
            }
            let owningContent = owningTab?.content
            let resolvedMode = mode ?? GitDiffQuickActions.neovimOpenMode(for: pane, in: owningContent)
            if resolvedMode == .split {
                guard let content = owningContent, !content.isFloating(pane), content.root.contains(pane) else {
                    if mode == .split {
                        onError("Target pane is no longer available for split.")
                        return
                    }
                    if let spawnHook = self.nvimSpawnHandlerForTesting {
                        spawnHook(pane, command, validNvimCwd ?? rawCwd, .tab)
                    } else {
                        self.spawnNeovimPane(
                            pane: pane,
                            command: command,
                            cwd: validNvimCwd ?? rawCwd,
                            mode: .tab,
                            originController: originController,
                            hadOriginWindow: hadOriginWindow,
                            onError: onError
                        )
                    }
                    return
                }
            }
            if let spawnHook = self.nvimSpawnHandlerForTesting {
                spawnHook(pane, command, validNvimCwd ?? rawCwd, resolvedMode)
                return
            }
            self.spawnNeovimPane(
                pane: pane,
                command: command,
                cwd: validNvimCwd ?? rawCwd,
                mode: resolvedMode,
                originController: originController,
                hadOriginWindow: hadOriginWindow,
                onError: onError
            )
        }

        if let targetNvim = activeThurmNvimPane(inTabOf: pane) {
            let sendNvimOpen: (@escaping @MainActor @Sendable (Any?) -> Void) -> Void = { completion in
                if let hook = self.nvimOpenRequesterForTesting {
                    hook(targetNvim, path, validLine, .right, validNvimCwd, completion)
                } else {
                    var payload: [String: Any] = [
                        "pane": targetNvim.number,
                        "path": path,
                        "dir": SplitDirName.right.rawValue,
                    ]
                    payload["line"] = validLine.map { NSNumber(value: $0) } ?? NSNull()
                    payload["cwd"] = validNvimCwd ?? NSNull()
                    Core.shared.requestAsync(
                        object: ["NvimOpen": payload],
                        host: targetNvim.host,
                        timeout: 1.5,
                        completion: completion
                    )
                }
            }
            sendNvimOpen { resp in
                if JSON.variant(resp)?.name == "Ok" {
                    return
                }
                spawnFallback()
            }
            return
        }

        spawnFallback()
    }

    private func spawnNeovimPane(
        pane: PaneKey,
        command: [String],
        cwd: String?,
        mode: NeovimOpenMode,
        originController: TerminalWindowController?,
        hadOriginWindow: Bool,
        onError: @escaping @MainActor (String) -> Void
    ) {
        let owningTab = tab(for: pane)
        let owningContent = owningTab?.content
        let basePoints: NSSize
        switch mode {
        case .split:
            basePoints = view(for: pane)?.frame.size ?? owningContent?.bounds.size ?? defaultContentSize()
        case .tab:
            basePoints = owningContent?.bounds.size ?? currentController?.content.bounds.size ?? defaultContentSize()
        }
        let baseGrid = gridSize(forPoints: basePoints)
        let targetGrid = mode == .split
            ? SessionReconnectPolicy.splitChildGridSize(cols: baseGrid.cols, rows: baseGrid.rows, direction: .right)
            : baseGrid

        let expectedEpoch = Core.shared.connectionEpoch(for: pane.host)
        createPaneAsync(
            cols: targetGrid.cols,
            rows: targetGrid.rows,
            inheritFrom: pane,
            cwd: cwd,
            command: command,
            hold: false
        ) { [weak self, weak originController] result in
            guard let self else { return }
            switch result {
            case .failure(let error):
                guard !self.isTerminating else { return }
                onError(error.localizedDescription)
            case .success(let newId):
                guard !self.isTerminating,
                      (!hadOriginWindow || originController?.isClosed == false) else {
                    self.sendClosePane(newId)
                    return
                }
                guard Core.shared.isConnected(pane.host),
                      Core.shared.connectionEpoch(for: pane.host) == expectedEpoch else {
                    self.sendClosePane(newId)
                    onError("\(pane.host) disconnected.")
                    return
                }
                let currentTab = self.tab(for: pane)
                let currentContent = currentTab?.content
                if mode == .split {
                    guard let content = currentContent,
                          !content.isFloating(pane),
                          content.root.contains(pane),
                          (!hadOriginWindow || currentTab?.windowController === originController) else {
                        self.sendClosePane(newId)
                        onError("Target pane is no longer available for split.")
                        return
                    }
                    content.split(target: pane, newPane: newId, direction: .right)
                    self.scheduleLayoutSave()
                } else {
                    let hostController = currentTab?.windowController ?? originController ?? self.currentController
                    self.newTab(from: hostController, pane: newId, reveal: true)
                }

                self.watchEarlyPaneExit(newId, timeout: 1.5) {
                    let message = "Could not launch nvim on \(pane.host) — verify nvim is installed"
                    if let toastTarget = self.view(for: pane) ?? self.currentController?.content.focusedView {
                        toastTarget.showToast(message, duration: 5)
                    } else {
                        onError(message)
                    }
                }
            }
        }
    }

    /// A new shell floating above the splits of `c`'s tab, where its focused pane is.
    func newFloatingPane(in c: TerminalWindowController) {
        guard !c.isQuick else { return }
        let target = c.focusedPane
        let size = gridSize(forPoints: c.content.newCardRect.size)
        if Core.shared.isDirectHost(target.host) {
            let host = target.host
            guard Core.shared.isConnected(host) else {
                c.content.focusedView?.showToast(
                    "\(host) is not connected (\(Remotes.shared.phaseLabel(host)))", duration: 4)
                return
            }
            let epoch = Core.shared.connectionEpoch(for: host)
            let workspaceID = c.workspaceID
            c.content.focusedView?.showToast("Opening floating pane on \(host)…", duration: 4)
            createPaneAsync(cols: size.cols, rows: size.rows, inheritFrom: target,
                            timeout: SessionManager.directCreatePaneTimeout) { [weak self, weak c] result in
                guard let self else { return }
                switch result {
                case .failure(let error):
                    let toastView = (c?.isClosed == false ? c : self.currentController)?.content.focusedView
                    toastView?.showToast(error.localizedDescription, duration: 5)
                case .success(let id):
                    guard self.validateOrCleanupAsyncPane(
                              id,
                              expectedEpoch: epoch,
                              controller: c,
                              requiresController: true,
                              expectedWorkspaceID: workspaceID,
                              requiredTargetPane: target
                          ),
                          let c else { return }
                    c.content.addNewFloating(id)
                    self.scheduleLayoutSave()
                }
            }
            return
        }
        guard let id = createPane(cols: size.cols, rows: size.rows, inheritFrom: target) else { return }
        c.content.addNewFloating(id)
    }

    /// Closes a specific tab (selected or background hosted tab), confirming when needed.
    func closeTab(_ tab: TabItem) {
        guard let c = tab.windowController, !c.isClosed, !tab.isClosed else { return }
        if c.usesSingleWindowTabs && group(of: c).count == 1 {
            if tab === c.selectedTab {
                c.window?.performClose(nil)
                return
            }
            let (confirmed, handoffRemove, arenaRemoveGroup) = c.confirmClose(tab: tab)
            guard confirmed else { return }
            let lastBlocks = lastPlacementPluginBlocks(in: tab)
            let expectedWorkspace = c.workspaceID
            let confirmedPaneIds = Set(tab.content.paneIds)
            let finishClose: (_ handoff: String?, _ arena: String?) -> Void = { [weak self, weak c, weak tab] handoff, arena in
                guard let self, let c, let tab, !c.isClosed, !tab.isClosed,
                      c.workspaceID == expectedWorkspace,
                      tab.windowController === c,
                      c.tabs.contains(where: { $0 === tab }) else { return }
                if let arena {
                    for id in tab.content.paneIds { self.sendClosePane(id) }
                    Task { @MainActor in
                        await self.cleanupCleanArenaCandidates(group: arena)
                    }
                } else {
                    self.closeTabPanes(tab, in: c, handoffRemove: handoff)
                    if let handoff {
                        DispatchQueue.main.async { self.removeHandoffWorktree(handoff) }
                    }
                }
                _ = c.removeTab(tab, detach: true, pruneBlocks: false)
            }
            if !lastBlocks.isEmpty {
                closePluginBlocksForTabClose(lastBlocks) { [weak c, weak tab] ok in
                    guard ok, let c, let tab, !c.isClosed, !tab.isClosed,
                          c.workspaceID == expectedWorkspace,
                          tab.windowController === c,
                          c.tabs.contains(where: { $0 === tab }) else { return }
                    let addedPanes = Set(tab.content.paneIds).subtracting(confirmedPaneIds)
                    if !addedPanes.isEmpty {
                        let (reconfirmed, newHandoff, newArena) = c.confirmClose(tab: tab)
                        guard reconfirmed else { return }
                        finishClose(newHandoff, newArena)
                        return
                    }
                    finishClose(handoffRemove, arenaRemoveGroup)
                }
                return
            }
            finishClose(handoffRemove, arenaRemoveGroup)
            return
        }
        c.window?.performClose(nil)
    }

    /// Cmd+W: close the focused pane (confirming when a program is running).
    func userClosePane(_ id: PaneKey) {
        cancelEarlyPaneExitWatch(id)
        // A handoff or Compare Arena tab's last pane: close the tab, which asks about worktree cleanup.
        if let t = tab(for: id), (t.handoffID != nil || t.compareGroup != nil), t.content.paneIds == [id] {
            closeTab(t)
            return
        }
        if config.confirmClose, let info = panes[id], info.hasRunningProcess {
            let alert = NSAlert()
            alert.messageText = "Close this pane?"
            alert.informativeText = "\(info.foregroundName ?? "A process") is still running and will be terminated."
            alert.alertStyle = .warning
            alert.addButton(withTitle: "Close")
            alert.addButton(withTitle: "Cancel")
            guard alert.runModal() == .alertFirstButtonReturn else { return }
        }
        closePaneFromUser(id)
        removePaneFromUI(id)
    }

    func sendClosePane(_ id: PaneKey) {
        evictWarmPane(id)
        if undoCloseTransport.isConnected(id.host) {
            undoCloseTransport.sendClosePane(id)
        } else if !Core.shared.isDirectHost(id.host) {
            // Its host is offline: close it there once it is back (only thurmd hosts persist panes).
            Remotes.shared.pendingCloses[id.host, default: [:]][id.id] = panes[id]?.pid ?? 0
            DiagnosticsCollector.shared.recordEvent(direction: .event, host: id.host, kind: "ClosePaneQueued",
                                                  summary: "pane \(id.number) offline")
        }
        panes.removeValue(forKey: id)
    }

    /// Removes a pane's view; closes the tab when it was the last pane.
    func removePaneFromUI(_ id: PaneKey) {
        cancelEarlyPaneExitWatch(id)
        guard let t = tab(for: id), let c = t.windowController else {
            removePaneFromBackgroundWorkspaces(id)
            return
        }
        let empty = t.content.remove(pane: id)
        if empty {
            if c.usesSingleWindowTabs && c.tabs.count > 1 {
                _ = c.removeTab(t, detach: true)
            } else {
                guard !showNextWorkspace(closing: c) else { return }
                c.closingWithoutConfirmation = true
                c.window?.close()
            }
        } else if t.isSelected {
            c.updateTitle()
        } else {
            refreshSidebars()
        }
        focusChanged()
        scheduleLayoutSave()
    }

    private func removePaneFromBackgroundWorkspaces(_ id: PaneKey) {
        var changed = false
        for ws in workspaces where !isShown(ws) {
            let before = ws.hiddenTabs
            ws.retainHiddenPanes { $0 != id }
            if ws.hiddenTabs != before { changed = true }
        }
        if changed {
            workspaces.removeAll { !isShown($0) && $0.hiddenTabs.isEmpty }
            refreshSidebars()
            scheduleLayoutSave()
        }
    }

    func controllerDidClose(_ c: TerminalWindowController) {
        c.isClosed = true
        pruneClosedBrowsers(c.tabs.flatMap(\.content.browserIds))
        if !isTerminating && !isSwitchingWorkspace && !c.didTransferTabs {
            let candidates = c.tabs.flatMap(\.content.pluginBlockKeys)
                .filter { !c.suppressedCloseBlockKeys.contains($0) }
            pruneClosedPluginBlocks(candidates)
        }
        if c.isQuick { QuickTerminal.shared.controllerClosed(c) }
        if !isTerminating && !isSwitchingWorkspace && !c.isQuick && !regularControllers.isEmpty,
           c.workspaceID != 0,
           let ws = workspace(c.workspaceID),
           !isShown(ws),
           ws.hiddenTabs.isEmpty,
           (ws.cachedTabs?.isEmpty ?? true) {
            workspaces.removeAll { $0 === ws }
        }
        if !isTerminating { syncUiWindowState() }
        refreshSidebars()
        if lastKeyController === c { lastKeyController = nil }
        if lastRegularKeyController === c { lastRegularKeyController = nil }
        // Drop our reference after AppKit is done with the window delegate callbacks.
        DispatchQueue.main.async {
            SessionManager.shared.controllers.removeAll { $0 === c }
        }
        if !isTerminating && !isSwitchingWorkspace {
            scheduleLayoutSave()
            focusChanged()
        }
    }

    func isTabCurrentlyActive(_ tab: TabItem) -> Bool {
        guard let c = tab.windowController, !c.isClosed, !tab.isClosed, tab.isSelected,
              let w = c.window else { return false }
        let selectedWin = w.tabGroup?.selectedWindow ?? w
        guard selectedWin === w else { return false }
        let app: NSApplication? = NSApp
        if let keyWindow = app?.keyWindow, keyWindow is TerminalWindow {
            return w === keyWindow
        }
        if let mainWindow = app?.mainWindow, mainWindow is TerminalWindow {
            return w === mainWindow
        }
        return c === currentRegularController
    }

    func nativeTabSelected(_ c: TerminalWindowController) {
        guard !c.isQuick, !c.isClosed else { return }
        for other in group(of: c) where other !== c {
            other.selectedTab.keepUnreadUntilFocusLeavesOrInteracted = false
        }
        if !c.selectedTab.keepUnreadUntilFocusLeavesOrInteracted && c.selectedTab.unread {
            c.selectedTab.unread = false
        }
        workspace(c.workspaceID)?.lastActive = Date()
        recordTabVisit(c.selectedTab)
        focusChanged()
        scheduleLayoutSave()
    }

    func controllerBecameKey(_ c: TerminalWindowController) {
        Updater.shared.recordUserInteraction()
        lastKeyController = c
        if !c.isQuick {
            lastRegularKeyController = c
            for other in regularControllers where other !== c {
                other.selectedTab.keepUnreadUntilFocusLeavesOrInteracted = false
            }
            if !c.selectedTab.keepUnreadUntilFocusLeavesOrInteracted && c.selectedTab.unread {
                c.selectedTab.unread = false
            }
        }
        workspace(c.workspaceID)?.lastActive = Date()
        recordTabVisit(c.selectedTab)
        focusChanged()
        scheduleLayoutSave()
        // A tab dragged out into its own window: after AppKit is done with the drag.
        if !c.isQuick { DispatchQueue.main.async { SessionManager.shared.foldExtraWindows() } }
    }

    /// Called when a hosted tab becomes active inside a single-window controller.
    func tabSelected(_ tab: TabItem, in c: TerminalWindowController) {
        Updater.shared.recordUserInteraction()
        lastKeyController = c
        if !c.isQuick { lastRegularKeyController = c }
        if !tab.keepUnreadUntilFocusLeavesOrInteracted && tab.unread {
            tab.unread = false
        }
        workspace(c.workspaceID)?.lastActive = Date()
        recordTabVisit(tab)
        focusChanged()
        scheduleLayoutSave()
    }

    /// Clears a tab's unread flag (including a sticky unread flag on the active tab) when the
    /// user types or clicks inside one of its panes.
    func paneDidReceiveUserInteraction(_ pane: PaneKey) {
        Updater.shared.recordUserInteraction()
        guard let t = tab(for: pane), t.unread else { return }
        t.keepUnreadUntilFocusLeavesOrInteracted = false
        t.unread = false
        scheduleLayoutSave()
    }

    /// Whether any split/card drag or file transfer is currently in progress.
    var hasActiveTransferOrDrag: Bool {
        if liveControllers.contains(where: { $0.content.isInteractivelyResizing }) {
            return true
        }
        if liveTabs.contains(where: { $0.content.views.values.contains { !$0.transfers.isEmpty } }) {
            return true
        }
        return workspaces.compactMap(\.cachedTabs).joined().contains { tab in
            tab.content.views.values.contains { !$0.transfers.isEmpty }
        }
    }

    /// Focuses a pane, bringing its workspace and tab to the front.
    func focusPane(_ id: PaneKey, activate: Bool, from host: TerminalWindowController? = nil) {
        if tab(for: id) == nil,
           let ws = workspaces.first(where: { !isShown($0) && $0.hiddenTabs.contains { $0.panes.contains(id) } }),
           let idx = ws.hiddenTabs.firstIndex(where: { $0.panes.contains(id) }) {
            ws.hiddenSelectedTab = idx
            if let target = host.flatMap({ $0.isClosed ? nil : $0 }) ?? currentRegularController {
                switchWorkspace(in: target, to: ws)
            } else {
                openWorkspaceInNewWindow(ws)
            }
        }
        guard let t = tab(for: id), let c = t.windowController else { return }
        if c.isQuick {
            QuickTerminal.shared.show()
        } else {
            if c.usesSingleWindowTabs && !t.isSelected {
                c.selectTab(t, focus: false)
            } else if let w = c.window, w.tabGroup?.selectedWindow !== w {
                w.tabGroup?.selectedWindow = w
            }
            if c.window?.isMiniaturized == true { c.window?.deminiaturize(nil) }
            c.window?.makeKeyAndOrderFront(nil)
        }
        t.content.focus(id)
        if activate {
            for paneId in t.content.visiblePaneIds {
                t.content.views[paneId]?.invalidatePresentedFrame()
            }
        }
        c.sidebar?.reload()
        if activate { NSApp?.activate() }
    }

    func isPaneFocused(_ id: PaneKey) -> Bool {
        guard NSApp?.isActive == true,
              let c = NSApp?.keyWindow?.windowController as? TerminalWindowController else {
            return false
        }
        return c.content.focusedPane == id
    }

    // MARK: - Focus side effects (secure input, badges)

    func focusChanged() {
        clipboardSpool.cancel()
        updateSecureInput()
        withdrawNotificationsOnScreen()
        updateDockBadge()
        currentController?.syncTodoInspectorFocus()
        refreshSidebars()
        let activeHost: HostId = {
            if let focusedBrowser = currentController?.content.focusedSurface.browserID,
               let spec = BrowserManager.shared.specs[focusedBrowser] {
                return spec.effectiveHost
            }
            return currentController?.focusedPane.host ?? currentController?.host ?? localHost
        }()
        Extensions.shared.setActiveHost(activeHost)
        HandoffCoordinator.shared.refreshFromSession()
        BringToMiddleCoordinator.shared.handleFocusChanged()
    }

    // MARK: - Browser Surface Integration

    private func wireBrowserManager() {
        let bm = BrowserManager.shared
        bm.canOpenSurface = { [weak self] spec, previousHost in
            self?.canOpenBrowserSurface(spec, replacingHost: previousHost) ?? true
        }
        bm.onOpenSurface = { [weak self] spec, placement in
            self?.openBrowserSurface(spec, placement: placement) ?? false
        }
        bm.onRetargetSurface = { [weak self] spec, previousHost in
            self?.retargetBrowserSpecInUI(spec, fromHost: previousHost)
        }
        bm.onCloseSurface = { [weak self] id in
            self?.removeBrowserFromUI(id)
        }
        bm.onFocusSurface = { [weak self] id in
            self?.focusBrowserSurface(id)
        }
        bm.onSurfaceUpdated = { [weak self] spec in
            self?.updateBrowserSpecInUI(spec)
        }
        bm.isSurfaceMinimized = { [weak self] id in
            self?.tab(forBrowser: id)?.content.isMinimizedSurface(.browser(id)) ?? false
        }
        bm.setSurfaceMinimized = { [weak self] id, on in
            self?.tab(forBrowser: id)?.content.setMinimizedSurface(.browser(id), on)
        }
        bm.resolvePaneHost = { [weak self] rawID in
            guard let self else { return nil }
            let matchingHosts = Set(self.panes.keys.filter { $0.id == rawID }.map(\.host))
            if let focused = self.currentController?.focusedPane,
               focused.id == rawID,
               matchingHosts.contains(focused.host) {
                return focused.host
            }
            if matchingHosts.count == 1 {
                return matchingHosts.first
            }
            return nil
        }
        bm.listAvailablePanes = { [weak self] in
            guard let self else { return [] }
            return self.panes.values
                .sorted { a, b in
                    if a.key.id != b.key.id { return a.key.id < b.key.id }
                    return a.key.host < b.key.host
                }
                .map { (key: $0.key, title: $0.displayTitle, isAgent: $0.agent != nil) }
        }
    }

    func updateBrowserSpecInUI(_ spec: BrowserSurfaceSpec) {
        for liveTab in liveTabs where liveTab.content.containsBrowser(spec.id, host: spec.effectiveHost) {
            liveTab.content.updateBrowserSpec(spec)
        }
        for ws in workspaces where !isShown(ws) {
            _ = ws.updateParkedBrowserSpec(spec)
        }
        refreshSidebars()
        scheduleLayoutSave()
    }

    func retargetBrowserSpecInUI(_ spec: BrowserSurfaceSpec, fromHost previousHost: HostId) {
        for liveTab in liveTabs where liveTab.content.containsBrowser(spec.id, host: previousHost) {
            liveTab.content.updateBrowserSpec(spec, matchingHost: previousHost)
        }
        for ws in workspaces where !isShown(ws) {
            _ = ws.updateParkedBrowserSpec(spec, matchingHost: previousHost)
        }
        refreshSidebars()
        scheduleLayoutSave()
    }

    func canOpenBrowserSurface(_ spec: BrowserSurfaceSpec, replacingHost previousHost: HostId?) -> Bool {
        let allowedHost = previousHost ?? spec.effectiveHost
        if liveTabs.contains(where: {
            $0.content.containsBrowser(spec.id, host: spec.effectiveHost)
                || $0.content.containsBrowser(spec.id, host: allowedHost)
        }) {
            return true
        }
        return tab(forBrowser: spec.id) == nil
    }

    @discardableResult
    func openBrowserSurface(_ spec: BrowserSurfaceSpec, placement: BrowserPlacement) -> Bool {
        if let existingTab = liveTabs.first(where: { $0.content.containsBrowser(spec.id, host: spec.effectiveHost) }) {
            existingTab.content.updateBrowserSpec(spec)
            if !placement.background && !placement.minimized {
                focusBrowserSurface(spec.id)
            }
            scheduleLayoutSave()
            return true
        }
        if tab(forBrowser: spec.id) != nil {
            return false
        }
        let targetPaneKey: PaneKey? = spec.pane.flatMap { pid in
            let preferred = PaneKey(spec.effectiveHost, pid)
            if tab(for: preferred) != nil { return preferred }
            return liveTabs.flatMap(\.content.paneIds).first(where: { $0.id == pid })
        }
        let anchorTab = targetPaneKey.flatMap { tab(for: $0) }
            ?? currentRegularController?.selectedTab
            ?? controllers.first(where: { !$0.isQuick })?.selectedTab
        let anchorController = anchorTab?.windowController
            ?? currentRegularController
            ?? controllers.first(where: { !$0.isQuick })

        if placement.tab || anchorTab == nil || anchorController == nil {
            if let c = anchorController {
                if c.usesSingleWindowTabs && group(of: c).count == 1 {
                    let tabItem = TabItem(root: .browser(spec), focused: .local(0), zoomed: nil, focusedBrowser: spec.id)
                    let anchorIdx = anchorTab.flatMap { t in c.tabs.firstIndex { $0 === t } } ?? c.selectedTabIndex
                    c.insertTab(tabItem, at: anchorIdx + 1, select: !placement.background)
                    if !placement.background {
                        c.window?.makeKeyAndOrderFront(nil)
                        tabItem.content.focusSurface(.browser(spec.id))
                    }
                } else {
                    let next = makeController(root: .browser(spec), focused: .local(0), zoomed: nil,
                                              title: nil, frame: nil, focusedBrowser: spec.id)
                    if placement.background {
                        let selected = c.window?.tabGroup?.selectedWindow ?? c.window
                        attachAsTab(next, to: c, ordered: .above)
                        if let selected { selected.tabGroup?.selectedWindow = selected }
                    } else {
                        attachAsTab(next, to: c, ordered: .above)
                        next.window?.makeKeyAndOrderFront(nil)
                        next.content.focusSurface(.browser(spec.id))
                    }
                }
            } else {
                let ws = workspacesByRecency.first(where: { $0.host == spec.effectiveHost && !isShown($0) })
                    ?? makeWorkspace(host: spec.effectiveHost)
                let c = makeController(root: .browser(spec), focused: .local(0), zoomed: nil,
                                       title: nil, frame: nil, focusedBrowser: spec.id)
                c.workspaceID = ws.id
                ws.lastActive = Date()
                showAsNewWindow(c, frame: nil)
                c.content.focusSurface(.browser(spec.id))
            }
            scheduleLayoutSave()
            return true
        }

        guard let tab = anchorTab else { return false }
        if placement.float || placement.frame != nil || placement.minimized {
            let place: FloatPlace? = placement.frame.flatMap { f in
                guard f.count == 4 else { return nil }
                return .fraction(CGRect(x: f[0], y: f[1], width: f[2], height: f[3]))
            }
            tab.content.addNewFloatingBrowser(spec, place: place,
                                              takeFocus: !placement.background && !placement.minimized,
                                              minimized: placement.minimized)
            if !placement.background && !placement.minimized {
                focusBrowserSurface(spec.id)
            }
            scheduleLayoutSave()
            return true
        }

        let targetSurface: SurfaceKey? = targetPaneKey.flatMap { pk in
            tab.content.root.contains(pk) ? .pane(pk) : nil
        } ?? tab.content.tiledSurfaceFocus
        tab.content.splitSurface(target: targetSurface, newNode: .browser(spec),
                                 direction: placement.split ?? .right,
                                 takeFocus: !placement.background)
        if !placement.background {
            focusBrowserSurface(spec.id)
        }
        scheduleLayoutSave()
        return true
    }

    func focusBrowserSurface(_ id: String) {
        guard let t = tab(forBrowser: id), let c = t.windowController else { return }
        if c.isQuick {
            QuickTerminal.shared.show()
        } else {
            if c.usesSingleWindowTabs && !t.isSelected {
                c.selectTab(t, focus: false)
            } else if let w = c.window, w.tabGroup?.selectedWindow !== w {
                w.tabGroup?.selectedWindow = w
            }
            if c.window?.isMiniaturized == true { c.window?.deminiaturize(nil) }
            c.window?.makeKeyAndOrderFront(nil)
        }
        t.content.focusSurface(.browser(id))
        c.updateTitle()
        c.sidebar?.reload()
    }

    func userCloseBrowser(_ id: String) {
        BrowserManager.shared.closeSurface(id: id)
        removeBrowserFromUI(id)
    }

    func removeBrowserFromUI(_ id: String) {
        let matchingTabs = liveTabs.filter { $0.content.containsBrowser(id) }
        for t in matchingTabs {
            guard let c = t.windowController else { continue }
            let empty = t.content.removeSurface(.browser(id), teardownBrowser: false)
            if empty {
                if c.usesSingleWindowTabs && c.tabs.count > 1 {
                    _ = c.removeTab(t, detach: true)
                } else {
                    guard !showNextWorkspace(closing: c) else { continue }
                    c.closingWithoutConfirmation = true
                    c.window?.close()
                }
            } else if t.isSelected {
                c.updateTitle()
            } else {
                refreshSidebars()
            }
        }
        var hiddenChanged = false
        for ws in workspaces where !isShown(ws) {
            let next = retainTabs(ws.hiddenTabs, retainingBrowsers: { $0 != id }) { _ in true }
            if next != ws.hiddenTabs {
                ws.hiddenTabs = next
                hiddenChanged = true
            }
        }
        if hiddenChanged {
            workspaces.removeAll { !isShown($0) && $0.hiddenTabs.isEmpty }
            refreshSidebars()
        }
        if !matchingTabs.isEmpty || hiddenChanged {
            focusChanged()
            scheduleLayoutSave()
        }
    }

    func userClosePluginBlock(id: String, host: HostId) {
        Extensions.shared.closeBlock(host: host, id: id) { [weak self] result in
            guard let self else { return }
            switch result {
            case .closed:
                self.removePluginBlockFromUI(id: id, host: host)
            case .superseded:
                return
            case .failed(let error):
                tlog("failed to close plugin block \(id) on \(host): \(error)")
            }
        }
    }

    /// Removes an unavailable block's UI placement without sending `blocks.close` so any
    /// persisted state on the daemon remains intact for future plugin reloads.
    func dismissUnavailablePluginBlock(id: String, host: HostId) {
        removePluginBlockFromUI(id: id, host: host, pruneBlocks: false)
    }

    func removePluginBlockFromUI(id: String, host: HostId, pruneBlocks: Bool = true) {
        let key = PluginBlockKey(host: host, id: id)
        let excluded: Set<PluginBlockKey> = pruneBlocks ? [] : [key]
        let matchingTabs = liveTabs.filter { $0.content.containsPluginBlock(id, host: host) }
        for t in matchingTabs {
            guard let c = t.windowController else { continue }
            let empty = t.content.removeSurface(.pluginBlock(key), teardownBrowser: false)
            if empty {
                if c.usesSingleWindowTabs && c.tabs.count > 1 {
                    _ = c.removeTab(t, detach: true, excludingBlockKeys: excluded)
                } else {
                    if !pruneBlocks {
                        c.suppressedCloseBlockKeys.insert(key)
                    }
                    guard !showNextWorkspace(closing: c) else { continue }
                    c.closingWithoutConfirmation = true
                    c.window?.close()
                }
            } else if t.isSelected {
                c.updateTitle()
            } else {
                refreshSidebars()
            }
        }
        var hiddenChanged = false
        let keepBlock: (PluginBlockSpec) -> Bool = { !($0.id == id && $0.effectiveHost == host) }
        for ws in workspaces where !isShown(ws) {
            let removedBeforeSelected = ws.hiddenTabs.prefix(ws.hiddenSelectedTab).filter {
                retainTabs([$0], retainingPluginBlocks: keepBlock) { _ in true }.isEmpty
            }.count
            let next = retainTabs(ws.hiddenTabs, retainingPluginBlocks: keepBlock) { _ in true }
            if next != ws.hiddenTabs {
                ws.hiddenTabs = next
                ws.hiddenSelectedTab = next.isEmpty
                    ? 0
                    : min(max(0, ws.hiddenSelectedTab - removedBeforeSelected), next.count - 1)
                hiddenChanged = true
            }
        }
        if hiddenChanged {
            workspaces.removeAll { !isShown($0) && $0.hiddenTabs.isEmpty }
            refreshSidebars()
        }
        if !matchingTabs.isEmpty || hiddenChanged {
            focusChanged()
            scheduleLayoutSave()
        }
    }

    func lastPlacementPluginBlocks(in tab: TabItem) -> [PluginBlockKey] {
        let candidates = Set(tab.content.pluginBlockKeys)
        guard !candidates.isEmpty else { return [] }
        let live = Set(liveTabs.filter { $0 !== tab }.flatMap(\.content.pluginBlockKeys))
        let cached = Set(workspaces.compactMap(\.cachedTabs).joined().filter { $0 !== tab }.flatMap(\.content.pluginBlockKeys))
        let hidden = Set(workspaces.flatMap(\.hiddenTabs).flatMap { $0.allPluginBlocks.map(\.key) })
        let kept = live.union(cached).union(hidden)
        return candidates.filter { !kept.contains($0) }
    }

    func closePluginBlocksForTabClose(_ keys: [PluginBlockKey], completion: @escaping (Bool) -> Void) {
        let uniqueKeys = Array(Set(keys))
        guard !uniqueKeys.isEmpty else {
            completion(true)
            return
        }
        struct BlockCloseOutcome {
            let key: PluginBlockKey
            let connection: Int
            let reopenGeneration: UInt64
            let succeeded: Bool
            let superseded: Bool
        }
        Extensions.shared.beginPendingTabClose(uniqueKeys)
        var remaining = uniqueKeys.count
        var canCloseTab = true
        var outcomes: [BlockCloseOutcome] = []
        outcomes.reserveCapacity(uniqueKeys.count)
        for key in uniqueKeys {
            let host = key.effectiveHost
            let connection = Extensions.shared.connectionGeneration(host: host)
            let reopenGeneration = Extensions.shared.reopenGeneration(host: host, id: key.id)
            Extensions.shared.closeBlock(host: host, id: key.id) { result in
                let succeeded: Bool
                let superseded: Bool
                switch result {
                case .closed:
                    succeeded = true
                    superseded = false
                case .superseded:
                    succeeded = false
                    superseded = true
                    canCloseTab = false
                case .failed:
                    succeeded = false
                    superseded = false
                    canCloseTab = false
                }
                outcomes.append(BlockCloseOutcome(
                    key: key,
                    connection: connection,
                    reopenGeneration: reopenGeneration,
                    succeeded: succeeded,
                    superseded: superseded
                ))
                remaining -= 1
                guard remaining == 0 else { return }

                var deferredSucceededKeys: [PluginBlockKey] = []
                for outcome in outcomes {
                    let reopened = !outcome.superseded && Extensions.shared.hasReopenedLiveBlock(
                        host: outcome.key.effectiveHost,
                        id: outcome.key.id,
                        sinceConnection: outcome.connection,
                        sinceReopenGeneration: outcome.reopenGeneration
                    )
                    let finalSucceeded = outcome.succeeded && !reopened
                    let finalSuperseded = outcome.superseded || reopened
                    if finalSuperseded {
                        canCloseTab = false
                    }
                    if Extensions.shared.finishPendingTabClose(
                        key: outcome.key,
                        succeeded: finalSucceeded,
                        superseded: finalSuperseded,
                        sinceConnection: outcome.connection,
                        sinceReopenGeneration: outcome.reopenGeneration
                    ) {
                        deferredSucceededKeys.append(outcome.key)
                    }
                }
                completion(canCloseTab)
                if !deferredSucceededKeys.isEmpty {
                    Extensions.shared.flushDeferredBlockCloses(deferredSucceededKeys)
                }
            }
        }
    }

    func pruneClosedPluginBlocks(_ candidates: [PluginBlockKey]) {
        guard !candidates.isEmpty else { return }
        let live = Set(liveTabs.flatMap(\.content.pluginBlockKeys))
        let cached = Set(workspaces.compactMap(\.cachedTabs).joined().flatMap(\.content.pluginBlockKeys))
        let hidden = Set(workspaces.flatMap(\.hiddenTabs).flatMap { $0.allPluginBlocks.map(\.key) })
        let kept = live.union(cached).union(hidden)
        for key in Set(candidates) where !kept.contains(key) {
            let askedConnection = Extensions.shared.connectionGeneration(host: key.effectiveHost)
            let fallbackInfo = Extensions.shared.blocksByHost[key.effectiveHost]?[key.id]
            let fallbackSeq = fallbackInfo?.updatedSeq
            Extensions.shared.closeBlock(host: key.effectiveHost, id: key.id) { [weak self] result in
                guard case .failed(let error) = result, let self, !self.isTerminating else { return }
                let stillLive = Set(self.liveTabs.flatMap(\.content.pluginBlockKeys))
                let stillCached = Set(self.workspaces.compactMap(\.cachedTabs).joined().flatMap(\.content.pluginBlockKeys))
                let stillHidden = Set(self.workspaces.flatMap(\.hiddenTabs).flatMap { $0.allPluginBlocks.map(\.key) })
                guard !stillLive.union(stillCached).union(stillHidden).contains(key) else { return }
                // Keep the last placement reachable if daemon close failed after window/tab teardown.
                // Do not resurrect pre-close fallback info if a permanent block_closed notice on the
                // same connection has already invalidated it.
                let liveInfo = Extensions.shared.blocksByHost[key.effectiveHost]?[key.id]
                let fallbackValid = fallbackInfo != nil
                    && !Extensions.shared.isBlockInvalidatedByClose(
                        host: key.effectiveHost,
                        id: key.id,
                        connection: askedConnection,
                        seq: fallbackSeq
                    )
                if let info = liveInfo ?? (fallbackValid ? fallbackInfo : nil) {
                    Extensions.shared.mountPluginBlock(info, host: key.effectiveHost, split: nil, background: true)
                }
                tlog("plugin block close failed during tab cleanup: \(key.effectiveHost)/\(key.id): \(error)")
            }
        }
    }

    func pruneClosedBrowsers(_ candidates: [String]) {
        guard !candidates.isEmpty else { return }
        let live = Set(liveTabs.flatMap(\.content.browserIds))
        let cached = Set(workspaces.compactMap(\.cachedTabs).joined().flatMap(\.content.browserIds))
        let hidden = Set(workspaces.flatMap(\.hiddenTabs).flatMap { $0.allBrowsers.map(\.id) })
        let kept = live.union(cached).union(hidden)
        for id in Set(candidates) where !kept.contains(id) {
            BrowserManager.shared.closeSurface(id: id)
        }
    }

    func showNewBrowserPreviewPicker(in controller: TerminalWindowController? = nil) {
        let targetController = (controller?.isQuick == true ? nil : controller)
            ?? currentRegularController
            ?? controllers.first(where: { !$0.isQuick })
        let alert = NSAlert()
        alert.messageText = "New Browser Preview"
        alert.informativeText = "Enter an http:// or https:// URL to open inside Thurm."
        alert.addButton(withTitle: "Open")
        alert.addButton(withTitle: "Cancel")

        let stack = NSStackView()
        stack.orientation = .vertical
        stack.alignment = .leading
        stack.spacing = 8
        stack.frame = NSRect(x: 0, y: 0, width: 320, height: 80)

        let urlField = NSTextField(string: "http://localhost:3000")
        urlField.placeholderString = "http://localhost:3000"
        urlField.translatesAutoresizingMaskIntoConstraints = false
        urlField.widthAnchor.constraint(equalToConstant: 320).isActive = true

        let placementPopup = NSPopUpButton(frame: .zero, pullsDown: false)
        placementPopup.addItems(withTitles: ["Split Right", "Split Down", "Floating Card", "New Tab"])
        placementPopup.translatesAutoresizingMaskIntoConstraints = false
        placementPopup.widthAnchor.constraint(equalToConstant: 180).isActive = true

        let hideAddressBarCheck = NSButton(checkboxWithTitle: "Hide address bar", target: nil, action: nil)
        hideAddressBarCheck.state = .off

        stack.addArrangedSubview(urlField)
        stack.addArrangedSubview(placementPopup)
        stack.addArrangedSubview(hideAddressBarCheck)
        alert.accessoryView = stack
        alert.window.initialFirstResponder = urlField

        guard alert.runModal() == .alertFirstButtonReturn else { return }
        let rawURL = urlField.stringValue.trimmingCharacters(in: .whitespacesAndNewlines)
        guard let validURL = BrowserURLPolicy.validateWebURLString(rawURL) else {
            targetController?.content.focusedView?.showToast("Enter a valid http:// or https:// URL")
            return
        }
        let placement: BrowserPlacement
        switch placementPopup.indexOfSelectedItem {
        case 1: placement = BrowserPlacement(split: .down)
        case 2: placement = BrowserPlacement(float: true)
        case 3: placement = BrowserPlacement(tab: true)
        default: placement = BrowserPlacement(split: .right)
        }
        let focused = targetController?.focusedPane
        let host = focused?.host ?? targetController?.host ?? localHost
        BrowserManager.shared.openPreview(
            url: validURL,
            host: host,
            pane: focused?.id,
            placement: placement,
            hideAddressBar: hideAddressBarCheck.state == .on
        )
    }

    /// On screen in the active window's tab counts as read, as for the Dock badge: those
    /// panes' notifications leave Notification Center. Here and not in `updateDockBadge`,
    /// which runs on every pane update: a notification of a pane that is on screen without
    /// the keyboard focus stays until the user next moves the focus. Also runs when a zoom
    /// changes which panes are on screen.
    func withdrawNotificationsOnScreen() {
        guard NSApp?.isActive == true,
              let c = NSApp?.keyWindow?.windowController as? TerminalWindowController else {
            return
        }
        Notifications.shared.withdraw(panes: Set(c.content.visiblePaneIds))
    }

    /// Reload every vertical tab sidebar and horizontal tab strip on the next main-loop turn
    /// (coalesced).
    func refreshSidebars() {
        guard !isSwitchingWorkspace, !sidebarRefreshPending else { return }
        sidebarRefreshPending = true
        DispatchQueue.main.async {
            self.sidebarRefreshPending = false
            guard !self.isSwitchingWorkspace else { return }
            for c in self.liveControllers {
                c.sidebar?.reload()
                (c.window as? TerminalWindow)?.tabStrip?.reload()
            }
            TabHoverCard.shared.refresh()
        }
    }

    func updateSecureInput() {
        var requested = false
        if config.autoSecureInput, let c = currentController, let info = panes[c.focusedPane] {
            requested = info.passwordInput
        }
        SecureInput.shared.setScoped(requested)
        refreshLockBadges()
    }

    @objc func secureInputChanged(_ note: Notification) {
        refreshLockBadges()
    }

    func refreshLockBadges() {
        let show = SecureInput.shared.isActive && config.secureInputIndicator
        let key = NSApp?.keyWindow?.windowController as? TerminalWindowController
        for t in liveTabs {
            for (id, view) in t.content.views {
                view.setLockBadgeVisible(show && t.windowController === key && t.isSelected
                                         && id == t.content.focusedPane)
            }
        }
    }

    /// Whether the pane's agent state would qualify for the Dock badge ignoring mute state.
    private func hasBadgeableAlert(_ id: PaneKey) -> Bool {
        // An older daemon keeps an exited held pane's agent: nothing is left there to answer.
        guard let info = panes[id], info.alive, info.agent != nil else { return false }
        return config.notice(for: info).badge
    }

    /// Whether the pane's agent state currently counts on the Dock badge.
    private func countsOnBadge(_ id: PaneKey) -> Bool {
        !isPaneMuted(id) && hasBadgeableAlert(id)
    }

    func updateDockBadge() {
        // On screen in the active window's tab counts as read.
        if NSApp?.isActive == true, let c = NSApp?.keyWindow?.windowController as? TerminalWindowController {
            for id in c.content.visiblePaneIds where hasBadgeableAlert(id) {
                seenAlerts.insert(id)
            }
        }
        // Alerts suppressed while muted stay seen so unmuting later never resurrects stale badges.
        for info in panes.values where hasBadgeableAlert(info.key) && isPaneMuted(info.key) {
            seenAlerts.insert(info.key)
        }
        seenAlerts = seenAlerts.filter { hasBadgeableAlert($0) }
        let unseenAlertPanes = panes.values.filter { info in
            countsOnBadge(info.key) && !seenAlerts.contains(info.key)
        }.map(\.key)
        let extraUnreadTabs = unreadTabsNotCoveredBy(Set(unseenAlertPanes))
        let count = unseenAlertPanes.count + extraUnreadTabs
        NSApp?.dockTile.badgeLabel = count > 0 ? "\(count)" : nil
    }

    func invalidateVisiblePresentedFrames() {
        for c in liveControllers {
            for paneId in c.content.visiblePaneIds {
                c.content.views[paneId]?.invalidatePresentedFrame()
            }
        }
    }

    func appDidBecomeActive() {
        Updater.shared.recordAppDidBecomeActive()
        SecureInput.shared.setAppActive(true)
        let active: TerminalWindowController? = if let keyWin = NSApp?.keyWindow {
            keyWin.windowController as? TerminalWindowController
        } else {
            currentRegularController
        }
        if let active, !active.isQuick, !active.isClosed,
           !active.selectedTab.keepUnreadUntilFocusLeavesOrInteracted && active.selectedTab.unread {
            active.selectedTab.unread = false
            scheduleLayoutSave()
        }
        for c in liveControllers {
            c.content.focusedView?.reportFocus()
        }
        invalidateVisiblePresentedFrames()
        focusChanged()
    }

    func appDidResignActive() {
        Updater.shared.recordAppDidResignActive()
        clipboardSpool.cancel()
        SecureInput.shared.setAppActive(false)
        for tab in regularTabs {
            tab.keepUnreadUntilFocusLeavesOrInteracted = false
        }
        for c in liveControllers {
            c.content.focusedView?.reportFocus()
            c.content.focusedView?.needsRender = true
        }
        refreshLockBadges()
    }
}

/// Gates and paces hidden workspace prewarming behind visible pane `Event::Attach` arrivals
/// (with a bounded fallback timer) so hidden panes never compete with visible panes on reconnect.
@MainActor
final class RemotePrewarmGate {
    private struct PendingVisible {
        let epoch: Int
        var remaining: Set<PaneKey>
        let fallback: DispatchWorkItem
    }

    private struct StaggerState {
        let epoch: Int
        var work: DispatchWorkItem?
    }

    private let waiters: ActivePrewarmWaiters
    private let isConnectionValid: @MainActor (HostId, Int) -> Bool
    private let planForHost: @MainActor (HostId) -> [PaneKey]
    private let prewarmPane: @MainActor (PaneKey) -> Void
    private let fallbackDelayMs: Int
    private let batchSize: Int
    private let batchIntervalMs: Int

    private var pendingVisible: [HostId: PendingVisible] = [:]
    private var staggered: [HostId: StaggerState] = [:]

    init(
        waiters: ActivePrewarmWaiters = ActivePrewarmWaiters(),
        isConnectionValid: @escaping @MainActor (HostId, Int) -> Bool,
        planForHost: @escaping @MainActor (HostId) -> [PaneKey],
        prewarmPane: @escaping @MainActor (PaneKey) -> Void,
        fallbackDelayMs: Int = 750,
        batchSize: Int = 2,
        batchIntervalMs: Int = 25
    ) {
        self.waiters = waiters
        self.isConnectionValid = isConnectionValid
        self.planForHost = planForHost
        self.prewarmPane = prewarmPane
        self.fallbackDelayMs = fallbackDelayMs
        self.batchSize = max(1, batchSize)
        self.batchIntervalMs = max(0, batchIntervalMs)
    }

    var hasPendingVisible: Bool { !pendingVisible.isEmpty }
    var isStaggering: Bool { !staggered.isEmpty }

    func schedule(for host: HostId, epoch: Int, waitingFor visiblePanes: Set<PaneKey>) {
        cancel(for: host)
        guard isConnectionValid(host, epoch) else { return }
        if visiblePanes.isEmpty {
            startStaggered(for: host, epoch: epoch)
            return
        }
        waiters.setWaiting(for: host, epoch: epoch, panes: visiblePanes)
        let work = DispatchWorkItem { [weak self] in
            MainActor.assumeIsolated {
                guard let self,
                      let entry = self.pendingVisible[host],
                      entry.epoch == epoch,
                      self.isConnectionValid(host, epoch)
                else { return }
                self.pendingVisible.removeValue(forKey: host)
                self.waiters.clear(for: host)
                self.startStaggered(for: host, epoch: epoch)
            }
        }
        pendingVisible[host] = PendingVisible(epoch: epoch, remaining: visiblePanes, fallback: work)
        DispatchQueue.main.asyncAfter(deadline: .now() + .milliseconds(fallbackDelayMs), execute: work)
    }

    func notePaneFrameArrived(_ pane: PaneKey, epoch: Int) {
        guard var entry = pendingVisible[pane.host],
              entry.epoch == epoch,
              isConnectionValid(pane.host, epoch),
              entry.remaining.remove(pane) != nil
        else { return }
        if entry.remaining.isEmpty {
            entry.fallback.cancel()
            pendingVisible.removeValue(forKey: pane.host)
            waiters.clear(for: pane.host)
            startStaggered(for: pane.host, epoch: epoch)
        } else {
            waiters.remove(pane, epoch: epoch)
            pendingVisible[pane.host] = entry
        }
    }

    func cancel(for host: HostId) {
        waiters.clear(for: host)
        pendingVisible.removeValue(forKey: host)?.fallback.cancel()
        staggered.removeValue(forKey: host)?.work?.cancel()
    }

    func cancelAll() {
        waiters.clearAll()
        for entry in pendingVisible.values { entry.fallback.cancel() }
        pendingVisible.removeAll()
        for entry in staggered.values { entry.work?.cancel() }
        staggered.removeAll()
    }

    private func startStaggered(for host: HostId, epoch: Int) {
        let plan = planForHost(host)
        guard !plan.isEmpty else { return }
        staggered[host] = StaggerState(epoch: epoch, work: nil)
        runBatch(host: host, epoch: epoch, plan: plan, index: 0)
    }

    private func runBatch(host: HostId, epoch: Int, plan: [PaneKey], index: Int) {
        guard let state = staggered[host],
              state.epoch == epoch,
              isConnectionValid(host, epoch)
        else { return }
        let end = min(index + batchSize, plan.count)
        for i in index..<end {
            prewarmPane(plan[i])
        }
        if end >= plan.count {
            staggered.removeValue(forKey: host)
            return
        }
        let next = DispatchWorkItem { [weak self] in
            MainActor.assumeIsolated {
                self?.runBatch(host: host, epoch: epoch, plan: plan, index: end)
            }
        }
        staggered[host] = StaggerState(epoch: epoch, work: next)
        DispatchQueue.main.asyncAfter(deadline: .now() + .milliseconds(batchIntervalMs), execute: next)
    }
}

// MARK: - Tasks & Compare Arena

extension SessionManager {
    struct ArenaLaunchTransport: Sendable {
        var setProjectTrusted: @MainActor @Sendable (_ path: String, _ sha256: String) async throws -> Void
        var prepareTask: @MainActor @Sendable (
            _ host: HostId,
            _ path: String,
            _ branch: String?,
            _ base: String?,
            _ backend: TaskBackendPreference?,
            _ preset: String?,
            _ prompt: String?,
            _ compareGroup: String?,
            _ trust: Bool,
            _ noSetup: Bool
        ) async throws -> TaskRecord
        var cleanupTask: @MainActor @Sendable (_ id: String, _ force: Bool, _ runTeardown: Bool) async throws -> Void
        var setTaskPane: @MainActor @Sendable (_ id: String, _ pane: UInt64?) async throws -> Void
        var createPane: @MainActor @Sendable (
            _ cols: Int,
            _ rows: Int,
            _ preset: String?,
            _ host: HostId,
            _ cwd: String
        ) async throws -> PaneKey
        var dispatchPrompt: @MainActor @Sendable (_ pane: PaneKey, _ prompt: String) async throws -> Void

        init(
            setProjectTrusted: @escaping @MainActor @Sendable (_ path: String, _ sha256: String) async throws -> Void = { path, sha256 in
                try await TasksStore.shared.setTrusted(path: path, sha256: sha256)
            },
            prepareTask: @escaping @MainActor @Sendable (
                _ host: HostId,
                _ path: String,
                _ branch: String?,
                _ base: String?,
                _ backend: TaskBackendPreference?,
                _ preset: String?,
                _ prompt: String?,
                _ compareGroup: String?,
                _ trust: Bool,
                _ noSetup: Bool
            ) async throws -> TaskRecord,
            cleanupTask: @escaping @MainActor @Sendable (_ id: String, _ force: Bool, _ runTeardown: Bool) async throws -> Void,
            setTaskPane: @escaping @MainActor @Sendable (_ id: String, _ pane: UInt64?) async throws -> Void,
            createPane: @escaping @MainActor @Sendable (
                _ cols: Int,
                _ rows: Int,
                _ preset: String?,
                _ host: HostId,
                _ cwd: String
            ) async throws -> PaneKey,
            dispatchPrompt: @escaping @MainActor @Sendable (_ pane: PaneKey, _ prompt: String) async throws -> Void
        ) {
            self.setProjectTrusted = setProjectTrusted
            self.prepareTask = prepareTask
            self.cleanupTask = cleanupTask
            self.setTaskPane = setTaskPane
            self.createPane = createPane
            self.dispatchPrompt = dispatchPrompt
        }

        static let live = ArenaLaunchTransport(
            setProjectTrusted: { path, sha256 in
                try await TasksStore.shared.setTrusted(path: path, sha256: sha256)
            },
            prepareTask: { host, path, branch, base, backend, preset, prompt, compareGroup, trust, noSetup in
                try await TasksStore.shared.prepare(
                    host: host,
                    path: path,
                    branch: branch,
                    base: base,
                    backend: backend,
                    preset: preset,
                    prompt: prompt,
                    compareGroup: compareGroup,
                    trust: trust,
                    noSetup: noSetup
                )
            },
            cleanupTask: { id, force, runTeardown in
                _ = try await TasksStore.shared.cleanup(id: id, force: force, runTeardown: runTeardown)
            },
            setTaskPane: { id, pane in
                _ = try await TasksStore.shared.setPane(id: id, pane: pane)
            },
            createPane: { cols, rows, preset, host, cwd in
                try await withCheckedThrowingContinuation { continuation in
                    SessionManager.shared.createPaneAsync(
                        cols: cols,
                        rows: rows,
                        inheritFrom: nil,
                        preset: preset,
                        host: host,
                        cwd: cwd
                    ) { result in
                        continuation.resume(with: result)
                    }
                }
            },
            dispatchPrompt: { pane, prompt in
                try await TaskPromptDispatcher.sendWhenReady(pane: pane, text: prompt)
            }
        )
    }

    static func buildCompareArenaGrid(panes: [PaneKey], area: CGSize) -> SplitNode? {
        guard !panes.isEmpty else { return nil }
        let rows = AgentWall.rows(count: panes.count, in: area)
        return AgentWall.grid(panes, rows: rows)
    }

    private static func arenaTabTitle(presets: [String]) -> String {
        let joined = presets.joined(separator: " vs ")
        return joined.isEmpty ? "Compare Arena" : "Arena · \(joined)"
    }

    @discardableResult
    func startAgentTask(
        _ request: TaskLaunchRequest,
        transport: ArenaLaunchTransport = .live
    ) async throws -> TaskRecord {
        let preset = request.presets.first
        if request.trustProject,
           !request.noSetup,
           let sha = request.projectBootstrap.sha256?.trimmingCharacters(in: .whitespacesAndNewlines),
           !sha.isEmpty {
            try await transport.setProjectTrusted(request.repoPath, sha)
        }
        let record = try await transport.prepareTask(
            request.host,
            request.repoPath,
            request.branch,
            request.base,
            request.isRemoteHost ? nil : request.backend,
            preset,
            request.prompt,
            nil,
            false,
            request.noSetup
        )

        let hostWindowCtrl = currentRegularController ?? currentController
        let size = gridSize(forPoints: hostWindowCtrl?.content.bounds.size ?? defaultContentSize())
        let pane: PaneKey
        do {
            pane = try await transport.createPane(size.cols, size.rows, preset, request.host, record.worktree)
        } catch {
            throw TaskStoreError.remoteError(
                "Task \(record.id) was prepared at \(record.worktree), but pane creation failed: \(error.localizedDescription)"
            )
        }

        try? await transport.setTaskPane(record.id, pane.id)
        _ = newTab(from: hostWindowCtrl, pane: pane, reveal: true)

        if let prompt = request.prompt {
            let dispatcher = transport.dispatchPrompt
            Task { @MainActor in
                do {
                    try await dispatcher(pane, prompt)
                } catch {
                    self.view(for: pane)?.showToast(
                        "Prompt dispatch failed: \(error.localizedDescription)",
                        duration: 6
                    )
                }
            }
        }
        return record
    }

    @discardableResult
    func startCompareArena(
        _ request: TaskLaunchRequest,
        transport: ArenaLaunchTransport = .live
    ) async throws -> [TaskRecord] {
        guard (2...3).contains(request.presets.count) else {
            throw TaskStoreError.remoteError("Compare Arena requires 2 or 3 presets.")
        }

        if request.trustProject,
           !request.noSetup,
           let sha = request.projectBootstrap.sha256?.trimmingCharacters(in: .whitespacesAndNewlines),
           !sha.isEmpty {
            try await transport.setProjectTrusted(request.repoPath, sha)
        }

        let group = "arena-" + String(UUID().uuidString.prefix(8)).lowercased()
        var createdRecords: [TaskRecord] = []
        do {
            for preset in request.presets {
                let rec = try await transport.prepareTask(
                    request.host,
                    request.repoPath,
                    nil,
                    request.base,
                    request.isRemoteHost ? nil : request.backend,
                    preset,
                    request.prompt,
                    group,
                    false,
                    request.noSetup
                )
                createdRecords.append(rec)
            }
        } catch {
            for rec in createdRecords {
                try? await transport.cleanupTask(rec.id, true, false)
            }
            throw error
        }

        let hostWindowCtrl = currentRegularController ?? currentController
        let area = hostWindowCtrl?.content.bounds.size ?? defaultContentSize()
        let size = gridSize(forPoints: area)

        var panes: [PaneKey] = []
        do {
            for rec in createdRecords {
                let pane = try await transport.createPane(
                    size.cols,
                    size.rows,
                    rec.preset,
                    request.host,
                    rec.worktree
                )
                try? await transport.setTaskPane(rec.id, pane.id)
                panes.append(pane)
            }
        } catch {
            for pane in panes {
                sendClosePane(pane)
            }
            let ids = createdRecords.map(\.id).joined(separator: ", ")
            throw TaskStoreError.remoteError(
                "Prepared tasks [\(ids)], but failed to launch candidate pane: \(error.localizedDescription)"
            )
        }

        guard let first = panes.first,
              let root = Self.buildCompareArenaGrid(panes: panes, area: area) else {
            return createdRecords
        }

        let arenaTitle = Self.arenaTabTitle(presets: request.presets)
        let tab = TabItem(root: root, focused: first, zoomed: nil, title: arenaTitle)
        tab.wall = nil
        tab.compareGroup = group

        if let host = hostWindowCtrl, host.window != nil {
            if (workspace(host.workspaceID)?.host ?? host.host) == first.host {
                if host.usesSingleWindowTabs && self.group(of: host).count == 1 {
                    host.insertTab(tab, at: host.selectedTabIndex + 1, select: true)
                    host.window?.makeKeyAndOrderFront(nil)
                    host.syncArenaBar()
                } else {
                    let c = makeController(tabs: [tab], selectedIndex: 0, frame: nil)
                    attachAsTab(c, to: host, ordered: .above)
                    c.window?.makeKeyAndOrderFront(nil)
                    c.syncArenaBar()
                }
            } else {
                let ws = workspacesByRecency.first { $0.host == first.host && !isShown($0) }
                    ?? makeWorkspace(host: first.host)
                ws.hiddenTabs.append(tab.tabLayout())
                ws.hiddenSelectedTab = ws.hiddenTabs.count - 1
                switchWorkspace(in: host, to: ws)
                reconcileCompareGroups()
            }
        } else {
            let ws = workspacesByRecency.first { $0.host == first.host && !isShown($0) }
                ?? makeWorkspace(host: first.host)
            let c = makeController(tabs: [tab], selectedIndex: 0, frame: nil)
            c.workspaceID = ws.id
            showAsNewWindow(c, frame: nil)
            c.syncArenaBar()
        }
        scheduleLayoutSave()

        if let prompt = request.prompt {
            let dispatcher = transport.dispatchPrompt
            for pane in panes {
                Task { @MainActor in
                    do {
                        try await dispatcher(pane, prompt)
                    } catch {
                        self.view(for: pane)?.showToast(
                            "Prompt dispatch failed: \(error.localizedDescription)",
                            duration: 6
                        )
                    }
                }
            }
        }

        return createdRecords
    }

    /// Drops exited Compare Arena group markers that no live task in `store` references anymore.
    func pruneExitedCompareGroups(using store: TasksStore = .shared) {
        guard !exitedCompareGroups.isEmpty else { return }
        let referenced = Set(store.tasks.compactMap(\.compareGroup).filter { !$0.isEmpty })
        exitedCompareGroups.formIntersection(referenced)
    }

    /// Reconciles `TabItem.compareGroup` from `TasksStore` after session restore or external layout sync
    /// without altering the `TabLayout` postcard wire format.
    func reconcileCompareGroups(using store: TasksStore = .shared) {
        pruneExitedCompareGroups(using: store)
        for tab in regularTabs {
            if tab.compareGroup == nil,
               let group = store.compareGroup(for: tab.content.paneIds),
               !exitedCompareGroups.contains(group) {
                tab.compareGroup = group
            } else if tab.compareGroup != nil {
                tab.windowController?.syncArenaBar()
            }
        }
    }

    func activeCompareGroupForCurrentTab(using store: TasksStore = .shared) -> (tab: TabItem?, group: String)? {
        pruneExitedCompareGroups(using: store)
        if let tab = currentController?.selectedTab {
            if let g = tab.compareGroup, !g.isEmpty {
                return (tab, g)
            }
            if let g = store.compareGroup(for: tab.content.paneIds),
               !exitedCompareGroups.contains(g) {
                return (tab, g)
            }
        }
        if let anyGroup = store.tasks.compactMap(\.compareGroup).last(where: {
            !$0.isEmpty && !exitedCompareGroups.contains($0)
        }) {
            return (nil, anyGroup)
        }
        return nil
    }

    func showCompareArena(for tab: TabItem? = nil, focusWinnerSelection: Bool = false) {
        let resolved: (tab: TabItem?, group: String)?
        if let tab, let g = tab.compareGroup, !g.isEmpty {
            resolved = (tab, g)
        } else {
            resolved = activeCompareGroupForCurrentTab()
        }
        guard let target = resolved else {
            currentController?.content.focusedView?.showToast("No active Compare Arena in this window", duration: 4)
            return
        }
        let window = target.tab?.windowController?.window ?? currentController?.window
        CompareArenaPresenter.shared.present(
            group: target.group,
            focusWinnerSelection: focusWinnerSelection,
            over: window
        )
    }

    func exitCompareArena(tab: TabItem) {
        if let group = tab.compareGroup, !group.isEmpty {
            exitedCompareGroups.insert(group)
        }
        tab.compareGroup = nil
        tab.windowController?.syncArenaBar()
    }

    func askArenaTabClose(_ group: String, candidates: [TaskRecord]) -> TerminalWindowController.ArenaCloseChoice {
        if let handler = askArenaTabCloseHandlerForTesting {
            return handler(group, candidates)
        }
        let alert = NSAlert()
        alert.messageText = "Close Compare Arena tab?"
        alert.informativeText = "Closing this tab stops the \(candidates.count) candidate agent(s). "
            + "You can keep their worktrees or remove clean/merged candidate worktrees."
        alert.addButton(withTitle: "Keep Candidate Worktrees")
        alert.addButton(withTitle: "Remove Clean Candidates")
        alert.addButton(withTitle: "Cancel")
        switch alert.runModal() {
        case .alertFirstButtonReturn:
            return .keepWorktrees
        case .alertSecondButtonReturn:
            return .removeCleanWorktrees
        default:
            return .cancel
        }
    }

    func cleanupCleanArenaCandidates(group: String) async {
        let candidates = TasksStore.shared.tasks(inCompareGroup: group)
        guard !candidates.isEmpty else { return }
        var removed = 0
        var kept = 0
        for rec in candidates {
            do {
                _ = try await TasksStore.shared.cleanup(
                    id: rec.id,
                    force: false,
                    runTeardown: true,
                    deferOnOffline: rec.host != localHost
                )
                removed += 1
            } catch {
                kept += 1
            }
        }
        pruneExitedCompareGroups()
        for c in liveControllers {
            c.syncArenaBar()
        }
        if removed > 0 || kept > 0 {
            let msg = kept == 0
                ? "Removed \(removed) clean Compare Arena worktree(s)"
                : "Removed \(removed) clean worktree(s); kept \(kept) with uncommitted/unmerged changes"
            currentController?.content.focusedView?.showToast(msg, duration: 5)
        }
    }

    func taskAndHandoffPaletteItems(
        focusedPane explicitPane: PaneKey? = nil,
        activeCompareGroup explicitGroup: String? = nil,
        tasksStore: TasksStore? = nil
    ) -> [CommandPalette.Item] {
        var items: [CommandPalette.Item] = []
        let store = tasksStore ?? TasksStore.shared
        let resolvedGroup = explicitGroup ?? activeCompareGroupForCurrentTab(using: store)?.group
        if let group = resolvedGroup, !group.isEmpty {
            items.append(CommandPalette.Item(
                title: "Compare Arena Diffs\u{2026}",
                detail: "Compare Arena \u{00B7} \(group)",
                searchText: "Compare Arena Diffs Side by Side \(group)"
            ) { [weak self] in
                self?.showCompareArena(focusWinnerSelection: false)
            })
            items.append(CommandPalette.Item(
                title: "Select Winner & Merge\u{2026}",
                detail: "Compare Arena \u{00B7} \(group)",
                searchText: "Select Winner Merge Cleanup Compare Arena \(group)"
            ) { [weak self] in
                self?.showCompareArena(focusWinnerSelection: true)
            })
        }

        if let pane = explicitPane ?? currentController?.focusedPane {
            let hostWindow = controller(for: pane)?.window ?? currentController?.window
            items.append(CommandPalette.Item(
                title: "Review with Codex",
                detail: "Cross-Agent Handoff",
                searchText: "Review with Codex Handoff"
            ) {
                CrossAgentHandoffCoordinator.shared.reviewWithCodex(from: pane)
            })
            items.append(CommandPalette.Item(
                title: "Continue in Claude",
                detail: "Cross-Agent Handoff",
                searchText: "Continue in Claude Handoff"
            ) {
                CrossAgentHandoffCoordinator.shared.continueInClaude(from: pane)
            })
            items.append(CommandPalette.Item(
                title: "Hand Off to Agent\u{2026}",
                detail: "Cross-Agent Handoff",
                searchText: "Hand Off to Agent Handoff Bundle"
            ) {
                CrossAgentHandoffCoordinator.shared.showHandOffSheet(from: pane, over: hostWindow)
            })
        }

        return items
    }
}
