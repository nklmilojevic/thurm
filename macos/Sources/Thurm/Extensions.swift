import AppKit

/// The extension API of this Mac's daemon and connected remote daemons: the actions and key
/// bindings that plugins, init.lua and `[[commands]]` provide (the Commands menu and the palette
/// show them for the active host), the app's own actions offered to this Mac's daemon, and what
/// plugins ask the user.
@MainActor
final class Extensions {
    static let shared = Extensions()

    struct Action: Equatable, Sendable {
        let name: String
        let title: String
        var description: String = ""
        let category: String
        let source: String
        let hidden: Bool
        var keywords: [String] = []
    }

    struct Binding: Equatable, Sendable {
        let key: String
        let action: String
        /// What the action gets on this key, as JSON; `nil` for none.
        var args: String? = nil
        /// Who bound it (`config`, `plugin:init`, ...).
        var source: String = ""
        /// Host that owns this binding (`nil` means local host).
        var host: HostId? = nil
    }

    struct ModalBinding: Equatable, Sendable {
        let key: String
        let action: String
        var args: String? = nil
        var title: String = ""
    }

    struct ModalMapInfo: Equatable, Sendable {
        let name: String
        let title: String
        let sticky: Bool
        let exclusive: Bool
        let timeoutMs: Int?
        let bindings: [ModalBinding]
        let source: String
    }

    private struct HostState {
        var available = false
        var actions: [Action] = []
        var bindings: [Binding] = []
        var modes: [ModalMapInfo] = []
        /// Bumped with every connection to this host's daemon: an answer to a question of an
        /// earlier one is not sent (its ids may name another plugin's question now).
        var connection = 0
        var refreshQueued = false
        /// Reads of the actions that failed in a row, for a bounded retry.
        var refreshFailures = 0
        var widgetsFetchInFlight = false
        var widgetsRefreshNeeded = false
        var blockTypesFetchInFlight = false
        var blockTypesRefreshNeeded = false
        var blocksFetchInFlight = false
        var blocksRefreshNeeded = false
        var blocksSnapshotLoaded = false
        var blocksEventSeq: [String: UInt64] = [:]
        var blocksClosedWithoutSeq: Set<String> = []
        var blocksReopenGeneration: [String: UInt64] = [:]
        var blocksUpdatedDuringFetch: Set<String> = []
        var blocksClosedDuringFetch: Set<String> = []
        var lastKeyErrorByBlock: [String: (message: String, uptime: TimeInterval)] = [:]
        var lensesClearWatermarkByPane: [UInt64: UInt64] = [:]
        var lensesClearWatermarkByBlock: [UInt64: [UInt64: UInt64]] = [:]
        var lensesRevisionByPane: [UInt64: UInt64] = [:]
        var lensesBlockRevisionByPane: [UInt64: [UInt64: UInt64]] = [:]
        var lensesFetchInFlightPanes: Set<UInt64> = []
        var lensesFetchPendingRefreshPanes: Set<UInt64> = []
        var lensesFetchWaitersByPane: [UInt64: [([CommandLensView]) -> Void]] = [:]
    }

    private struct DeferredTabClose {
        let connection: Int
        let reopenGeneration: UInt64
    }
    private var hosts: [HostId: HostState] = [:]
    private var pendingTabCloseCounts: [PluginBlockKey: Int] = [:]
    private var deferredClosedDuringTabClose: [PluginBlockKey: DeferredTabClose] = [:]
    /// Observes nonmodal block key delivery errors (tests).
    var onBlockKeyError: ((_ host: HostId, _ id: String, _ message: String) -> Void)?
    /// The host whose pane currently holds focus; drives which host's actions/bindings populate
    /// the Commands menu and palette.
    private(set) var activeHost: HostId = localHost
    /// Invoked when the daemon sends `keys.mode` (`thurm.enter_mode` / `thurm.exit_mode`).
    var onModeChange: ((String?) -> Void)?

    /// This Mac's daemon answers the extension API (an older one does not: the Commands menu
    /// then comes from `[[commands]]` in the config file).
    var available: Bool { hosts[localHost]?.available ?? false }
    var actions: [Action] { hosts[localHost]?.actions ?? [] }
    var bindings: [Binding] { hosts[localHost]?.bindings ?? [] }
    var modes: [ModalMapInfo] { hosts[localHost]?.modes ?? [] }

    func isAvailable(for host: HostId) -> Bool { hosts[host]?.available ?? false }
    func actions(for host: HostId) -> [Action] { hosts[host]?.actions ?? [] }
    func bindings(for host: HostId) -> [Binding] { hosts[host]?.bindings ?? [] }
    func modes(for host: HostId) -> [ModalMapInfo] { hosts[host]?.modes ?? [] }

    func hasAction(_ name: String, on host: HostId) -> Bool {
        hosts[host]?.actions.contains { $0.name == name && $0.source != "Thurm.app" } ?? false
    }

    /// Switches the active host whose plugin actions and bindings lead the menus.
    func setActiveHost(_ host: HostId) {
        guard host != activeHost else { return }
        activeHost = host
        if self === Extensions.shared {
            SessionManager.shared.applyKeys()
        }
    }

    /// The names of the app's own actions: menu items with a `[keybindings]` name, which the
    /// local daemon lists as the app's (a name the config or a plugin has is theirs).
    private(set) var appActions: Set<String> = []
    /// Every name the app could offer: those not offered because they were taken are offered
    /// once they are free again.
    private var menuActions: Set<String> = []
    /// An offer of the app's actions is under way (or being retried).
    private var registering = false
    /// The question a plugin asked that shows now: which host asked it, how to answer it
    /// (nothing, when it is taken down for another), and how to take it down; `pick` for the
    /// palette, which goes with the app's focus.
    private var shown: (host: HostId, id: UInt64, pick: Bool, cancel: () -> Void, dismiss: () -> Void)?
    private nonisolated(unsafe) var resignObserver: NSObjectProtocol?
    /// App actions that only a person at the Mac may take: never offered to plugins or the CLI.
    static let personalActions: Set<String> = ["secure_keyboard_entry"]
    /// A question that came while the app was in the background: it shows once the user
    /// brings the app forward (the Dock icon bounces for it), not before.
    private var pending: (host: HostId, req: [String: Any])?
    private nonisolated(unsafe) var activeObserver: NSObjectProtocol?
    /// Forwards being opened or closed for plugins, and who has which.
    private var forwardRequests = ForwardRequests()
    /// Pending `ui.open` OAuth callback-forward requests per host (suppresses stale replies after `ui.cancel`).
    private var pendingCallbackOpens: [HostId: Set<ForwardRequests.Key>] = [:]
    /// Abandoned forwards being closed: an open of their host waits for them.
    let forwardCloses = ForwardCloses()
    /// Remote hosts' port lists, passed on to plugins.
    private var remotePorts = RemotePorts()
    /// Declarative plugin badges and inspector panels indexed per host.
    let widgets = PluginWidgetStore()
    /// Registered plugin block types indexed per host.
    private(set) var blockTypesByHost: [HostId: [PluginBlockTypeInfo]] = [:]
    /// Live full-pane plugin block instances indexed by host and block id.
    private(set) var blocksByHost: [HostId: [String: PluginBlockInfo]] = [:]
    /// Cached declarative command lens views indexed by host -> pane number -> block id.
    private(set) var lensesByHost: [HostId: [UInt64: [UInt64: CommandLensView]]] = [:]

    static let lensesChangedNotification = Notification.Name("ThurmCommandLensesChanged")

    func lensView(for pane: PaneKey, blockId: UInt64) -> CommandLensView? {
        lensesByHost[pane.host]?[pane.id]?[blockId]
    }

    func lensViews(for pane: PaneKey) -> [UInt64: CommandLensView] {
        lensesByHost[pane.host]?[pane.id] ?? [:]
    }

    private func bumpLensRevision(host: HostId, pane: UInt64, blockId: UInt64?) -> UInt64 {
        var state = hosts[host] ?? HostState()
        let next = (state.lensesRevisionByPane[pane] ?? 0) &+ 1
        state.lensesRevisionByPane[pane] = next
        if let blockId {
            var blockRevs = state.lensesBlockRevisionByPane[pane] ?? [:]
            blockRevs[blockId] = next
            state.lensesBlockRevisionByPane[pane] = blockRevs
        }
        hosts[host] = state
        return next
    }

    private func isLensSupersededByWatermark(host: HostId, pane: UInt64, blockId: UInt64, seq: UInt64) -> Bool {
        if let paneWm = hosts[host]?.lensesClearWatermarkByPane[pane], seq <= paneWm {
            return true
        }
        if let blockWm = hosts[host]?.lensesClearWatermarkByBlock[pane]?[blockId], seq <= blockWm {
            return true
        }
        return false
    }

    func storeLensView(_ view: CommandLensView, host: HostId) {
        guard view.blockId > 0, !view.lensId.isEmpty else { return }
        if isLensSupersededByWatermark(host: host, pane: view.pane, blockId: view.blockId, seq: view.updatedSeq) {
            return
        }
        var paneMap = lensesByHost[host]?[view.pane] ?? [:]
        if let existing = paneMap[view.blockId], existing.updatedSeq > view.updatedSeq {
            return
        }
        if paneMap[view.blockId] == nil && paneMap.count >= CommandLensView.maxCachedPerPane,
           let oldest = paneMap.min(by: { $0.value.updatedSeq < $1.value.updatedSeq })?.key {
            paneMap.removeValue(forKey: oldest)
        }
        paneMap[view.blockId] = view
        lensesByHost[host, default: [:]][view.pane] = paneMap
        _ = bumpLensRevision(host: host, pane: view.pane, blockId: view.blockId)
        NotificationCenter.default.post(
            name: Self.lensesChangedNotification,
            object: self,
            userInfo: ["host": host, "pane": view.pane, "block_id": view.blockId]
        )
    }

    func clearLenses(for pane: PaneKey, blockId: UInt64? = nil, seq: UInt64? = nil) {
        if let seq {
            var state = hosts[pane.host] ?? HostState()
            if let blockId {
                var blockWms = state.lensesClearWatermarkByBlock[pane.id] ?? [:]
                blockWms[blockId] = max(blockWms[blockId] ?? 0, seq)
                state.lensesClearWatermarkByBlock[pane.id] = blockWms
            } else {
                state.lensesClearWatermarkByPane[pane.id] = max(state.lensesClearWatermarkByPane[pane.id] ?? 0, seq)
            }
            hosts[pane.host] = state
        }
        _ = bumpLensRevision(host: pane.host, pane: pane.id, blockId: blockId)
        if let blockId {
            guard lensesByHost[pane.host]?[pane.id]?.removeValue(forKey: blockId) != nil else { return }
        } else {
            guard lensesByHost[pane.host]?.removeValue(forKey: pane.id) != nil else { return }
        }
        NotificationCenter.default.post(
            name: Self.lensesChangedNotification,
            object: self,
            userInfo: ["host": pane.host, "pane": pane.id]
        )
    }

    func clearLenses(for host: HostId) {
        var waitersToDrain: [([CommandLensView]) -> Void] = []
        if var state = hosts[host] {
            state.lensesClearWatermarkByPane = [:]
            state.lensesClearWatermarkByBlock = [:]
            state.lensesRevisionByPane = [:]
            state.lensesBlockRevisionByPane = [:]
            state.lensesFetchInFlightPanes = []
            state.lensesFetchPendingRefreshPanes = []
            waitersToDrain = state.lensesFetchWaitersByPane.values.flatMap { $0 }
            state.lensesFetchWaitersByPane = [:]
            hosts[host] = state
        }
        for waiter in waitersToDrain {
            waiter([])
        }
        guard lensesByHost.removeValue(forKey: host) != nil else { return }
        NotificationCenter.default.post(
            name: Self.lensesChangedNotification,
            object: self,
            userInfo: ["host": host]
        )
    }

    func fetchLenses(for pane: PaneKey, completion: (([CommandLensView]) -> Void)? = nil) {
        let conn = hostConnection(pane.host)
        if var state = hosts[pane.host], state.lensesFetchInFlightPanes.contains(pane.id) {
            state.lensesFetchPendingRefreshPanes.insert(pane.id)
            if let completion {
                state.lensesFetchWaitersByPane[pane.id, default: []].append(completion)
            }
            hosts[pane.host] = state
            return
        }
        if var state = hosts[pane.host] {
            state.lensesFetchInFlightPanes.insert(pane.id)
            hosts[pane.host] = state
        } else {
            var state = HostState()
            state.lensesFetchInFlightPanes.insert(pane.id)
            hosts[pane.host] = state
        }
        let startRevision = hosts[pane.host]?.lensesRevisionByPane[pane.id] ?? 0
        let params: [String: Any] = ["pane": pane.number]
        call("lenses.get", params, host: pane.host, timeout: 10) { [weak self] result, _ in
            guard let self else {
                completion?([])
                return
            }
            guard self.hostConnection(pane.host) == conn else {
                completion?([])
                return
            }
            var needsRefresh = false
            var queuedWaiters: [([CommandLensView]) -> Void] = []
            if var state = self.hosts[pane.host] {
                state.lensesFetchInFlightPanes.remove(pane.id)
                needsRefresh = state.lensesFetchPendingRefreshPanes.remove(pane.id) != nil
                queuedWaiters = state.lensesFetchWaitersByPane.removeValue(forKey: pane.id) ?? []
                self.hosts[pane.host] = state
            }
            guard let raw = result,
                  let data = try? JSONSerialization.data(withJSONObject: raw),
                  let views = try? JSONDecoder().decode([CommandLensView].self, from: data) else {
                if needsRefresh {
                    self.fetchLenses(for: pane) { latest in
                        completion?(latest)
                        for w in queuedWaiters { w(latest) }
                    }
                    return
                }
                completion?([])
                for w in queuedWaiters { w([]) }
                return
            }
            let blockRevs = self.hosts[pane.host]?.lensesBlockRevisionByPane[pane.id] ?? [:]
            let paneWm = self.hosts[pane.host]?.lensesClearWatermarkByPane[pane.id] ?? 0
            let fetchedIds = Set(views.map(\.blockId))
            var paneMap = self.lensesByHost[pane.host]?[pane.id] ?? [:]
            var changed = false

            // Reconcile removals absent from the snapshot unless updated after the fetch started.
            for existingId in Array(paneMap.keys) where !fetchedIds.contains(existingId) {
                if (blockRevs[existingId] ?? 0) <= startRevision {
                    paneMap.removeValue(forKey: existingId)
                    changed = true
                }
            }
            // Merge snapshot entries, respecting clear watermarks and newer in-flight updates.
            for v in views {
                guard v.blockId > 0, !v.lensId.isEmpty else { continue }
                if v.updatedSeq <= paneWm
                    || self.isLensSupersededByWatermark(host: pane.host, pane: pane.id, blockId: v.blockId, seq: v.updatedSeq) {
                    continue
                }
                if let existing = paneMap[v.blockId], existing.updatedSeq > v.updatedSeq {
                    continue
                }
                if (blockRevs[v.blockId] ?? 0) > startRevision {
                    continue
                }
                if paneMap[v.blockId] == nil && paneMap.count >= CommandLensView.maxCachedPerPane,
                   let oldest = paneMap.min(by: { $0.value.updatedSeq < $1.value.updatedSeq })?.key {
                    paneMap.removeValue(forKey: oldest)
                }
                paneMap[v.blockId] = v
                changed = true
            }
            if paneMap.isEmpty {
                self.lensesByHost[pane.host]?.removeValue(forKey: pane.id)
            } else {
                self.lensesByHost[pane.host, default: [:]][pane.id] = paneMap
            }
            if changed {
                NotificationCenter.default.post(
                    name: Self.lensesChangedNotification,
                    object: self,
                    userInfo: ["host": pane.host, "pane": pane.id]
                )
            }
            if needsRefresh {
                self.fetchLenses(for: pane) { latest in
                    completion?(latest)
                    for w in queuedWaiters { w(latest) }
                }
                return
            }
            completion?(views)
            for w in queuedWaiters { w(views) }
        }
    }

    func pluginBlockTypes(for host: HostId = localHost) -> [PluginBlockTypeInfo] {
        blockTypesByHost[host] ?? []
    }

    func pluginBlock(id: String, host: HostId?) -> PluginBlockInfo? {
        guard let host else { return nil }
        return blocksByHost[host]?[id]
    }
    /// Optional `Ext` RPC override for isolated unit tests.
    var performExtCall: ((_ method: String, _ params: Any?, _ host: HostId, _ timeout: TimeInterval,
                          _ completion: ((Any?, String?) -> Void)?) -> Void)?
    /// The Rust core's `thurm_remote_call` taking encoded JSON and returning encoded JSON (a stand-in in tests).
    var remoteCall: @Sendable (_ json: String) -> String? = { Core.shared.remoteCallRaw($0) }

    private func callRemote(_ object: [String: Any]) -> Any? {
        remoteCall(JSON.encode(object)).flatMap(JSON.decode)
    }
    /// Opens a link in the browser or custom URL handler, returning whether macOS accepted it (a stand-in in tests).
    var browse: (URL) -> Bool = { NSWorkspace.shared.open($0) }
    /// Resolves the macOS application name handling `url` (a stand-in in tests).
    var resolveURLHandlerName: (URL) -> String = { TerminalURLRouter.shared.resolveHandlerAppName($0) }
    /// Persists `scheme` into `terminal.trusted_url_schemes` (a stand-in in tests).
    var persistTrustedScheme: (String) -> Void = { TerminalURLRouter.shared.persistTrustedScheme($0) }
    /// Reveals a local file in Finder (a stand-in in tests).
    var revealFile: (URL) -> Void = { NSWorkspace.shared.activateFileViewerSelecting([$0]) }
    /// Opens a remote host's localhost link via port forwarding (a stand-in in tests).
    var openForwardedURL: (_ host: HostId, _ url: String, _ view: TerminalView?) -> Void = { host, url, view in
        SessionManager.shared.openForwarded(host: host, url: url, from: view)
    }
    /// Opens an external OAuth URL after establishing an exact-port temporary callback forward on
    /// `host` (a stand-in in tests). Invokes `done` on the main actor with `(opened, error)`.
    var openCallbackForwardedURL: (
        _ host: HostId,
        _ port: Int,
        _ at: CallbackLoopback,
        _ url: URL,
        _ view: TerminalView?,
        _ isRequestLive: (@MainActor @Sendable () -> Bool)?,
        _ done: @escaping @MainActor @Sendable (Bool, String?) -> Void
    ) -> Void = { host, port, at, url, view, isRequestLive, done in
        SessionManager.shared.openWithCallbackForward(
            host: host,
            port: port,
            at: at,
            url: url,
            from: view,
            isRequestLive: isRequestLive,
            completion: done
        )
    }
    /// Runs a Leaf viewer action on `pane` (a stand-in in tests).
    var runLeafLinkAction: (_ action: LeafViewer.Action, _ pane: PaneKey) -> Void = { action, pane in
        SessionManager.shared.runLeafAction(action, on: pane)
    }
    /// Overrides `hasAction(_:on:)` for `ui.open` Leaf routing in tests.
    var hasHostAction: ((_ name: String, _ host: HostId) -> Bool)?
    /// Injectable notification observer registration/removal hooks (defaulting to NotificationCenter.default).
    var addNotificationObserver: (Notification.Name, @escaping @Sendable (Notification) -> Void) -> NSObjectProtocol = { name, handler in
        NotificationCenter.default.addObserver(forName: name, object: nil, queue: .main, using: handler)
    }
    nonisolated(unsafe) var removeNotificationObserver: (NSObjectProtocol) -> Void = {
        NotificationCenter.default.removeObserver($0)
    }

    deinit {
        if let resignObserver {
            removeNotificationObserver(resignObserver)
        }
        if let activeObserver {
            removeNotificationObserver(activeObserver)
        }
    }
    /// Whether file transfers are available on `host` (a stand-in in tests).
    var canTransferHost: (HostId) -> Bool = { Core.shared.canTransfer($0) }
    /// Copies a remote file path to the clipboard (a stand-in in tests).
    var copyRemotePath: (String) -> Void = { PasteboardCache.shared.writeString($0) }
    /// Takes the answers to plugins' forward requests in place of the daemon (tests).
    var forwardReplies: (([String: Any]) -> Void)?
    /// Told the id of each forward request once the app is done with it, answered or not (tests).
    var forwardRequestDone: ((UInt64) -> Void)?
    /// Takes `ui.reply` payloads in place of the daemon (tests).
    var uiReplies: (([String: Any]) -> Void)?
    /// Host-aware `ui.reply` sink for multi-host tests.
    var uiHostReplies: ((HostId, [String: Any]) -> Void)?
    /// Whether the app is treated as active when presenting plugin UI requests (tests).
    var isAppActive: () -> Bool = { NSApp.isActive }
    /// Overrides alert presentation (`beginSheetModal` / `runModal`) in tests.
    var presentAlert: ((_ alert: NSAlert, _ window: NSWindow?, _ done: @escaping (NSApplication.ModalResponse) -> Void) -> Void)?
    /// Current application modal window (tests).
    var modalWindow: () -> NSWindow? = { NSApp.modalWindow }
    /// Aborts the current application modal session (tests).
    var abortModal: () -> Void = { NSApp.abortModal() }

    private func hostConnection(_ host: HostId) -> Int {
        hosts[host]?.connection ?? 0
    }

    private func sendUiReply(_ host: HostId, _ payload: [String: Any]) {
        if let uiHostReplies {
            uiHostReplies(host, payload)
        } else if let uiReplies {
            uiReplies(payload)
        } else {
            call("ui.reply", payload, host: host)
        }
    }

    // MARK: Calling the daemon

    /// Calls `method` with `params` on `host`; `completion` gets the result, or the error.
    func call(_ method: String, _ params: Any? = nil, host: HostId = localHost,
              timeout: TimeInterval = 10, completion: ((Any?, String?) -> Void)? = nil) {
        if let performExtCall {
            performExtCall(method, params, host, timeout, completion)
            return
        }
        let text = params.map { JSON.encode($0) } ?? ""
        Core.shared.requestAsync(object: ["Ext": ["method": method, "params": text]],
                                 host: host, timeout: timeout) { resp in
            let dict = resp as? [String: Any]
            if let e = dict.flatMap({ jsonString($0["error"]) }) {
                completion?(nil, e)
            } else if let result = dict.flatMap({ jsonString($0["Text"]) }) {
                completion?(JSON.decode(result), nil)
            } else {
                let offline = host == localHost
                    ? "Thurm's daemon is not connected"
                    : "Thurm's daemon on \(host) is not connected"
                completion?(nil, resp == nil ? offline : "unexpected answer")
            }
        }
    }

    /// After (re)connecting to `host`'s daemon: read its actions (and, for this Mac's daemon,
    /// offer the app's actions and replay forwards/ports).
    func connected(host: HostId = localHost) {
        invalidateQuestions(for: host)
        if host == localHost {
            registering = false
            registerAppActions()
            refresh(host: localHost)
            refreshWidgets(host: localHost)
            refreshBlockTypes(host: localHost)
            refreshBlocks(host: localHost)
            // Only a list read: one that failed would say this app has no forwards.
            if let list = Extensions.forwardList(Core.shared.remoteCall(["op": "forward_list"])) {
                reportForwards(list, change: nil)
            }
            sendRemotePortsAgain()
        } else {
            refresh(host: host)
            refreshWidgets(host: host)
            refreshBlockTypes(host: host)
            refreshBlocks(host: host)
        }
        NotificationCenter.default.post(
            name: Self.lensesChangedNotification,
            object: self,
            userInfo: ["host": host, "reconnect": true]
        )
    }

    /// Sends every remote list kept to the daemon just connected to: one it had already as
    /// running already, one it never got (sent while it was away) as it came.
    func sendRemotePortsAgain() {
        for e in remotePorts.all {
            sendPorts(host: e.host, pane: e.pane, ports: e.ports, complete: e.complete,
                      initial: e.initialWhenSentAgain, seq: e.seq)
        }
    }

    /// The connection to `host`'s daemon is gone: its questions go, unanswered, and so do
    /// its actions and keys.
    func disconnected(host: HostId = localHost) {
        invalidateQuestions(for: host)
        let prev = hosts[host]
        let had = prev.map { $0.available || !$0.actions.isEmpty || !$0.bindings.isEmpty || !$0.modes.isEmpty } ?? false
        var state = prev ?? HostState()
        state.available = false
        state.actions = []
        state.bindings = []
        state.modes = []
        state.refreshQueued = false
        state.refreshFailures = 0
        state.widgetsFetchInFlight = false
        state.widgetsRefreshNeeded = false
        state.blockTypesFetchInFlight = false
        state.blockTypesRefreshNeeded = false
        state.blocksFetchInFlight = false
        state.blocksRefreshNeeded = false
        state.blocksSnapshotLoaded = false
        state.blocksEventSeq = [:]
        state.blocksClosedWithoutSeq = []
        state.blocksReopenGeneration = [:]
        state.blocksUpdatedDuringFetch = []
        state.blocksClosedDuringFetch = []
        state.lastKeyErrorByBlock = [:]
        hosts[host] = state
        let hadWidgets = widgets.clearHost(host)
        blockTypesByHost.removeValue(forKey: host)
        blocksByHost.removeValue(forKey: host)
        clearLenses(for: host)
        if self === Extensions.shared {
            let allTabs = SessionManager.shared.liveControllers.flatMap(\.tabs)
                + SessionManager.shared.workspaces.compactMap(\.cachedTabs).joined()
            for tab in allTabs {
                for ctrl in tab.content.blockControllers.values where ctrl.spec.effectiveHost == host {
                    ctrl.setDisconnected(true)
                }
            }
        }
        if host == localHost {
            appActions = []
        }
        if had && (host == localHost || host == activeHost) && self === Extensions.shared {
            SessionManager.shared.applyKeys()
        }
        if hadWidgets {
            notifyWidgetChrome()
        }
    }

    private func invalidateQuestions(for host: HostId) {
        hosts[host, default: HostState()].connection += 1
        hosts[host]?.widgetsFetchInFlight = false
        hosts[host]?.widgetsRefreshNeeded = false
        if pending?.host == host {
            pending = nil
        }
        pendingCallbackOpens[host] = nil
        if host == localHost {
            forwardRequests.cancelAll()
        }
        BrowserManager.shared.cancelExtRequests(for: host)
        if let s = shown, s.host == host {
            shown = nil
            s.dismiss()
        }
    }

    /// Reads `host`'s actions and key bindings again, and applies them to the menus when relevant.
    func refresh(host: HostId = localHost) {
        let asked = hostConnection(host)
        call("actions.list", host: host) { value, error in
            // An answer from an earlier connection says nothing of the daemon there is now.
            guard self.hostConnection(host) == asked else { return }
            guard error == nil, let list = value as? [String: Any] else {
                // A daemon without the API: the Commands menu comes from the file. Any other
                // failure (a timeout, a reconnect) keeps what the menus have, and tries again.
                let unsupported = error.map {
                    $0.contains("no actions or plugins") || $0.contains("unknown")
                } ?? false
                if unsupported {
                    self.hosts[host, default: HostState()].refreshFailures = 0
                    if self.hosts[host]?.available == true {
                        self.hosts[host]?.available = false
                        if (host == localHost || host == self.activeHost) && self === Extensions.shared {
                            SessionManager.shared.applyKeys()
                        }
                    }
                } else {
                    let failures = (self.hosts[host]?.refreshFailures ?? 0) + 1
                    if failures <= 5 {
                        self.hosts[host, default: HostState()].refreshFailures = failures
                        DispatchQueue.main.asyncAfter(deadline: .now() + Double(failures)) {
                            MainActor.assumeIsolated {
                                guard self.hostConnection(host) == asked else { return }
                                self.refresh(host: host)
                            }
                        }
                    }
                }
                return
            }
            self.hosts[host, default: HostState()].refreshFailures = 0
            let actions = (list["actions"] as? [[String: Any]] ?? []).compactMap { a -> Action? in
                guard let name = jsonString(a["name"]) else { return nil }
                let keywords = (a["keywords"] as? [Any] ?? []).compactMap(jsonString)
                return Action(name: name, title: jsonString(a["title"]) ?? "",
                              description: jsonString(a["description"]) ?? "",
                              category: jsonString(a["category"]) ?? "",
                              source: jsonString(a["source"]) ?? "", hidden: jsonBool(a["hidden"]) ?? false,
                              keywords: keywords)
            }
            let bindings = (list["bindings"] as? [[String: Any]] ?? []).compactMap { b -> Binding? in
                guard let key = jsonString(b["key"]), let action = jsonString(b["action"]) else { return nil }
                let args = b["args"].flatMap { $0 is NSNull ? nil : JSON.encode($0) }
                let source = jsonString(b["source"]) ?? ""
                return Binding(key: key, action: action, args: args, source: source)
            }
            let modes = (list["modes"] as? [[String: Any]] ?? []).compactMap { m -> ModalMapInfo? in
                guard let name = jsonString(m["name"]) else { return nil }
                let modeBindings = (m["bindings"] as? [[String: Any]] ?? []).compactMap { mb -> ModalBinding? in
                    guard let key = jsonString(mb["key"]), let action = jsonString(mb["action"]) else { return nil }
                    let args = mb["args"].flatMap { $0 is NSNull ? nil : JSON.encode($0) }
                    return ModalBinding(key: key, action: action, args: args, title: jsonString(mb["title"]) ?? "")
                }
                let rawTimeout = jsonInt(m["timeout_ms"])
                let timeoutMs = rawTimeout.flatMap { $0 > 0 ? min($0, 600_000) : nil }
                return ModalMapInfo(
                    name: name,
                    title: jsonString(m["title"]) ?? "",
                    sticky: jsonBool(m["sticky"]) ?? true,
                    exclusive: jsonBool(m["exclusive"]) ?? true,
                    timeoutMs: timeoutMs,
                    bindings: modeBindings,
                    source: jsonString(m["source"]) ?? ""
                )
            }
            let prev = self.hosts[host] ?? HostState()
            if host == localHost {
                // The app's actions are those the local daemon lists as the app's: a config reload
                // or a plugin can take a name over, and where a key goes follows.
                let owned = Set(actions.filter { $0.source == "Thurm.app" }.map(\.name))
                let changed = !prev.available || actions != prev.actions || bindings != prev.bindings
                    || modes != prev.modes || owned != self.appActions
                self.load(host: localHost, actions: actions, bindings: bindings, modes: modes, appActions: owned)
                if changed && self === Extensions.shared { SessionManager.shared.applyKeys() }
                // Names of the app's that were taken and are free again (a plugin that had one
                // left): offer them now.
                let listed = Set(actions.map(\.name))
                if !self.registering, !self.menuActions.subtracting(listed).isEmpty {
                    self.registerAppActions()
                }
            } else {
                let changed = !prev.available || actions != prev.actions || bindings != prev.bindings
                    || modes != prev.modes
                self.load(host: host, actions: actions, bindings: bindings, modes: modes)
                if changed && host == self.activeHost && self === Extensions.shared {
                    SessionManager.shared.applyKeys()
                }
            }
        }
    }

    /// Takes a host daemon's actions, bindings, and modes (and, for tests, the local app's action names).
    func load(host: HostId = localHost, actions: [Action], bindings: [Binding],
              modes: [ModalMapInfo] = [], appActions: Set<String>? = nil) {
        var state = hosts[host] ?? HostState()
        state.available = true
        state.actions = actions
        state.bindings = bindings
        state.modes = modes
        hosts[host] = state
        if host == localHost, let appActions { self.appActions = appActions }
    }

    /// Fetches `host`'s declarative plugin badges and inspector panels via `ui.widgets.list`,
    /// coalescing burst updates while a fetch is already in flight.
    func refreshWidgets(host: HostId = localHost) {
        if hosts[host]?.widgetsFetchInFlight == true {
            hosts[host, default: HostState()].widgetsRefreshNeeded = true
            return
        }
        hosts[host, default: HostState()].widgetsFetchInFlight = true
        hosts[host, default: HostState()].widgetsRefreshNeeded = false
        let asked = hostConnection(host)
        call("ui.widgets.list", host: host) { [weak self] value, error in
            guard let self, self.hostConnection(host) == asked else { return }
            self.hosts[host, default: HostState()].widgetsFetchInFlight = false
            if error == nil, let snapshot = PluginWidgetStore.decodeSnapshot(from: value) {
                self.widgets.applySnapshot(snapshot, for: host)
                self.notifyWidgetChrome()
            } else if let error,
                      error.contains("unknown") || error.contains("not supported") || error.contains("no actions or plugins")
            {
                // Older daemons without plugin widget support: stay quiet without error banners.
                if self.widgets.clearHost(host) {
                    self.notifyWidgetChrome()
                }
            }
            if self.hosts[host]?.widgetsRefreshNeeded == true {
                self.hosts[host]?.widgetsRefreshNeeded = false
                self.refreshWidgets(host: host)
            }
        }
    }

    // MARK: - Full-Pane Plugin Blocks

    func refreshBlockTypes(host: HostId = localHost) {
        if hosts[host]?.blockTypesFetchInFlight == true {
            hosts[host, default: HostState()].blockTypesRefreshNeeded = true
            return
        }
        hosts[host, default: HostState()].blockTypesFetchInFlight = true
        hosts[host, default: HostState()].blockTypesRefreshNeeded = false
        let asked = hostConnection(host)
        call("blocks.types", host: host) { [weak self] value, error in
            guard let self, self.hostConnection(host) == asked else { return }
            self.hosts[host, default: HostState()].blockTypesFetchInFlight = false
            if error == nil, let value,
               let data = try? JSONSerialization.data(withJSONObject: value),
               let types = try? JSONDecoder().decode([PluginBlockTypeInfo].self, from: data) {
                self.blockTypesByHost[host] = types
            }
            if self.hosts[host]?.blockTypesRefreshNeeded == true {
                self.hosts[host]?.blockTypesRefreshNeeded = false
                self.refreshBlockTypes(host: host)
            }
        }
    }

    func refreshBlocks(host: HostId = localHost) {
        if hosts[host]?.blocksFetchInFlight == true {
            hosts[host, default: HostState()].blocksRefreshNeeded = true
            return
        }
        hosts[host, default: HostState()].blocksFetchInFlight = true
        hosts[host, default: HostState()].blocksRefreshNeeded = false
        hosts[host, default: HostState()].blocksUpdatedDuringFetch = []
        hosts[host, default: HostState()].blocksClosedDuringFetch = []
        let asked = hostConnection(host)
        call("blocks.list", host: host) { [weak self] value, error in
            guard let self, self.hostConnection(host) == asked else { return }
            var state = self.hosts[host] ?? HostState()
            let updatedDuringFetch = state.blocksUpdatedDuringFetch
            let closedDuringFetch = state.blocksClosedDuringFetch
            let eventSeq = state.blocksEventSeq
            state.blocksFetchInFlight = false
            state.blocksUpdatedDuringFetch = []
            state.blocksClosedDuringFetch = []
            let refreshAgain = state.blocksRefreshNeeded
            state.blocksRefreshNeeded = false
            self.hosts[host] = state

            if error == nil, let value,
               let data = try? JSONSerialization.data(withJSONObject: value),
               let list = try? JSONDecoder().decode([PluginBlockInfo].self, from: data) {
                let previous = self.blocksByHost[host] ?? [:]
                var map: [String: PluginBlockInfo] = [:]
                var toNotify: [PluginBlockInfo] = []
                for info in list where !info.id.isEmpty {
                    if closedDuringFetch.contains(info.id) { continue }
                    if let closedSeq = eventSeq[info.id], closedSeq > info.updatedSeq { continue }
                    if let existing = previous[info.id],
                       existing.updatedSeq > info.updatedSeq
                           || (existing.updatedSeq == info.updatedSeq && !existing.nodes.isEmpty && info.nodes.isEmpty) {
                        map[info.id] = existing
                        continue
                    }
                    map[info.id] = info
                    toNotify.append(info)
                }
                for id in updatedDuringFetch where map[id] == nil {
                    if let live = previous[id] {
                        map[id] = live
                    }
                }
                state.blocksSnapshotLoaded = true
                self.hosts[host] = state
                self.blocksByHost[host] = map
                for info in toNotify {
                    self.notifyBlockUpdated(info, host: host)
                }
                if self === Extensions.shared {
                    let allTabs = SessionManager.shared.liveControllers.flatMap(\.tabs)
                        + SessionManager.shared.workspaces.compactMap(\.cachedTabs).joined()
                    for tab in allTabs {
                        for ctrl in tab.content.blockControllers.values
                        where ctrl.spec.effectiveHost == host && map[ctrl.blockID] == nil {
                            ctrl.setUnavailable(true)
                        }
                    }
                }
            }
            if refreshAgain {
                self.refreshBlocks(host: host)
            }
        }
    }

    @discardableResult
    private func recordLiveBlock(_ info: PluginBlockInfo, host: HostId) -> (info: PluginBlockInfo, accepted: Bool, closed: Bool) {
        if hosts[host]?.blocksFetchInFlight == true {
            hosts[host, default: HostState()].blocksUpdatedDuringFetch.insert(info.id)
            hosts[host, default: HostState()].blocksClosedDuringFetch.remove(info.id)
        }
        if let closedSeq = hosts[host]?.blocksEventSeq[info.id], closedSeq > info.updatedSeq {
            return (info, false, true)
        }
        if let existing = blocksByHost[host]?[info.id],
           existing.updatedSeq > info.updatedSeq
               || (existing.updatedSeq == info.updatedSeq && !existing.nodes.isEmpty && info.nodes.isEmpty) {
            return (existing, false, false)
        }
        let wasClosed = hosts[host]?.blocksClosedWithoutSeq.contains(info.id) == true
            || (hosts[host]?.blocksEventSeq[info.id] != nil && blocksByHost[host]?[info.id] == nil)
        let key = PluginBlockKey(host: host, id: info.id)
        let hadDeferredClose = deferredClosedDuringTabClose.removeValue(forKey: key) != nil
        if wasClosed || hadDeferredClose {
            hosts[host, default: HostState()].blocksReopenGeneration[info.id, default: 0] &+= 1
        }
        hosts[host]?.blocksClosedWithoutSeq.remove(info.id)
        blocksByHost[host, default: [:]][info.id] = info
        return (info, true, false)
    }

    private func reportBlockError(_ message: String) {
        tlog("plugin block error: \(message)")
        guard self === Extensions.shared else { return }
        if let view = SessionManager.shared.currentController?.content.focusedView {
            view.showToast(message, duration: 4)
            return
        }
        let alert = NSAlert()
        alert.alertStyle = .warning
        alert.messageText = message
        alert.addButton(withTitle: "OK")
        present(alert, over: SessionManager.shared.currentController?.window) { _ in }
    }

    func openBlock(
        host: HostId = localHost,
        plugin: String? = nil,
        kind: String,
        title: String? = nil,
        pane: UInt64? = nil,
        split: SplitDirName? = nil
    ) {
        var params: [String: Any] = ["kind": kind]
        if let plugin { params["plugin"] = plugin }
        if let title { params["title"] = title }
        if let pane { params["pane"] = NSNumber(value: pane) }
        if let split { params["split"] = split.rawValue }
        let asked = hostConnection(host)
        call("blocks.open", params, host: host) { [weak self] value, error in
            guard let self, self.hostConnection(host) == asked else { return }
            if let error {
                self.reportBlockError("Could not open \(title ?? kind) block: \(error)")
                return
            }
            guard let value,
                  let data = try? JSONSerialization.data(withJSONObject: value),
                  let info = try? JSONDecoder().decode(PluginBlockInfo.self, from: data),
                  !info.id.isEmpty else {
                self.reportBlockError("Could not open \(title ?? kind) block: unexpected response")
                return
            }
            let recorded = self.recordLiveBlock(info, host: host)
            guard !recorded.closed else { return }
            self.mountPluginBlock(recorded.info, host: host, split: split, background: false)
        }
    }

    func mountPluginBlock(
        _ info: PluginBlockInfo,
        host: HostId,
        split: SplitDirName?,
        background: Bool
    ) {
        guard self === Extensions.shared else { return }
        let allTabs = SessionManager.shared.liveControllers.flatMap(\.tabs)
            + SessionManager.shared.workspaces.compactMap(\.cachedTabs).joined()
        let alreadyMounted = allTabs.contains { $0.content.containsPluginBlock(info.id, host: host) }
        if alreadyMounted {
            notifyBlockUpdated(info, host: host)
            return
        }
        let spec = info.toSpec(host: host)
        let key = spec.key
        guard let wc = SessionManager.shared.liveControllers.first(where: { $0.window?.isKeyWindow == true })
            ?? SessionManager.shared.liveControllers.first
        else {
            // Only reuse an empty parked workspace; never overwrite a hidden workspace's saved tabs.
            let ws = SessionManager.shared.workspacesByRecency.first(where: {
                $0.host == spec.effectiveHost
                    && !SessionManager.shared.isShown($0)
                    && $0.hiddenTabs.isEmpty
                    && ($0.cachedTabs?.isEmpty ?? true)
            }) ?? SessionManager.shared.makeWorkspace(host: spec.effectiveHost)
            let c = SessionManager.shared.makeController(
                root: .pluginBlock(spec),
                focused: .local(0),
                zoomed: nil,
                title: spec.title,
                frame: nil,
                focusedPluginBlock: spec.id,
                focusedPluginBlockHost: spec.host
            )
            c.workspaceID = ws.id
            ws.lastActive = Date()
            SessionManager.shared.showAsNewWindow(c, frame: nil)
            if !background {
                c.content.focusSurface(.pluginBlock(key))
            }
            SessionManager.shared.focusChanged()
            SessionManager.shared.scheduleLayoutSave()
            return
        }
        if let split {
            let target = wc.content.root.containsSurface(wc.content.focusedSurface)
                ? wc.content.focusedSurface
                : (wc.content.tiledSurfaceFocus ?? wc.content.root.surfaces.first ?? wc.content.focusedSurface)
            wc.content.setRoot(wc.content.root.insertingSurface(.pluginBlock(spec), at: target, direction: split))
            if !background {
                wc.content.focusSurface(.pluginBlock(key))
            }
        } else if wc.usesSingleWindowTabs {
            let item = TabItem(root: .pluginBlock(spec), focused: .local(0), zoomed: nil,
                               focusedPluginBlock: spec.id, focusedPluginBlockHost: spec.host,
                               title: spec.title)
            wc.insertTab(item, at: wc.selectedTabIndex + 1, select: !background)
            if !background {
                item.content.focusSurface(.pluginBlock(key))
            }
        } else {
            let next = SessionManager.shared.makeController(
                root: .pluginBlock(spec),
                focused: .local(0),
                zoomed: nil,
                title: spec.title,
                frame: nil,
                focusedPluginBlock: spec.id,
                focusedPluginBlockHost: spec.host
            )
            if background {
                let selected = wc.window?.tabGroup?.selectedWindow ?? wc.window
                SessionManager.shared.attachAsTab(next, to: wc, ordered: .above)
                if let selected { selected.tabGroup?.selectedWindow = selected }
            } else {
                SessionManager.shared.attachAsTab(next, to: wc, ordered: .above)
                next.window?.makeKeyAndOrderFront(nil)
                next.content.focusSurface(.pluginBlock(key))
            }
        }
        SessionManager.shared.focusChanged()
        SessionManager.shared.scheduleLayoutSave()
    }

    func hasLoadedBlocks(host: HostId = localHost) -> Bool {
        hosts[host]?.blocksSnapshotLoaded == true
    }

    func connectionGeneration(host: HostId = localHost) -> Int {
        hostConnection(host)
    }

    func reopenGeneration(host: HostId = localHost, id: String) -> UInt64 {
        hosts[host]?.blocksReopenGeneration[id] ?? 0
    }

    /// Returns whether `(host, id)` currently has a live replacement block on a different
    /// connection or with a newer reopen generation than when a close request started.
    func hasReopenedLiveBlock(
        host: HostId = localHost,
        id: String,
        sinceConnection: Int,
        sinceReopenGeneration: UInt64
    ) -> Bool {
        guard blocksByHost[host]?[id] != nil else { return false }
        return hostConnection(host) != sinceConnection
            || hosts[host]?.blocksReopenGeneration[id, default: 0] != sinceReopenGeneration
    }

    /// Returns whether a permanent `block_closed` notice (or connection change) has invalidated
    /// a block snapshot captured at `connection` with `updatedSeq == seq`.
    func isBlockInvalidatedByClose(host: HostId, id: String, connection: Int, seq: UInt64?) -> Bool {
        guard hostConnection(host) == connection else { return true }
        guard let state = hosts[host] else { return false }
        if state.blocksClosedWithoutSeq.contains(id) {
            return true
        }
        if let closedSeq = state.blocksEventSeq[id] {
            guard let seq else { return true }
            return closedSeq >= seq
        }
        return false
    }

    func beginPendingTabClose(_ keys: [PluginBlockKey]) {
        for key in Set(keys) {
            pendingTabCloseCounts[key, default: 0] += 1
        }
    }

    /// Finishes one pending tab-close RPC for `key`. Returns `true` if a permanent `block_closed`
    /// notice arrived while the close was pending and still needs UI removal after the caller
    /// decides whether to complete the tab close. A permanent close for a replacement block
    /// (newer reopen generation or connection than when the close started) is still flushed even
    /// if the original RPC was superseded or failed, as long as no live instance remains. On
    /// failure after a deferred notice for the original block, marks mounted placements unavailable
    /// so the user can retry or remove them explicitly.
    @discardableResult
    func finishPendingTabClose(
        key: PluginBlockKey,
        succeeded: Bool,
        superseded: Bool = false,
        sinceConnection: Int? = nil,
        sinceReopenGeneration: UInt64? = nil
    ) -> Bool {
        if let count = pendingTabCloseCounts[key] {
            if count <= 1 {
                pendingTabCloseCounts.removeValue(forKey: key)
            } else {
                pendingTabCloseCounts[key] = count - 1
            }
        }
        let stillPending = pendingTabCloseCounts[key, default: 0] > 0
        guard !stillPending else { return false }
        guard let deferred = deferredClosedDuringTabClose.removeValue(forKey: key) else {
            return false
        }
        let isReplacementClose: Bool
        if let sinceReopenGeneration {
            let connectionChanged = sinceConnection.map { deferred.connection != $0 } ?? false
            isReplacementClose = deferred.reopenGeneration > sinceReopenGeneration || connectionChanged
        } else {
            isReplacementClose = false
        }
        if isReplacementClose {
            return blocksByHost[key.effectiveHost]?[key.id] == nil
        }
        guard !superseded else { return false }
        if !succeeded {
            markBlockUnavailable(id: key.id, host: key.effectiveHost)
            return false
        }
        return true
    }

    func flushDeferredBlockCloses(_ keys: [PluginBlockKey]) {
        for key in Set(keys) {
            guard pendingTabCloseCounts[key, default: 0] == 0 else { continue }
            guard blocksByHost[key.effectiveHost]?[key.id] == nil else { continue }
            notifyBlockClosed(id: key.id, host: key.effectiveHost)
        }
    }

    enum BlockCloseResult: Equatable {
        case closed
        case superseded
        case failed(String)
    }

    func closeBlock(host: HostId = localHost, id: String, completion: ((BlockCloseResult) -> Void)? = nil) {
        let asked = hostConnection(host)
        let askedReopenGen = hosts[host]?.blocksReopenGeneration[id] ?? 0
        call("blocks.close", ["id": id], host: host) { [weak self] _, error in
            guard let self, self.hostConnection(host) == asked else {
                completion?(.failed("Connection changed before the close completed."))
                return
            }
            let reopenedAfterClose = self.hosts[host]?.blocksReopenGeneration[id, default: 0] != askedReopenGen
                && self.blocksByHost[host]?[id] != nil
            if reopenedAfterClose {
                completion?(.superseded)
                return
            }
            if let error {
                self.reportBlockError("Could not close block: \(error)")
                completion?(.failed(error))
                return
            }
            if self.hosts[host]?.blocksFetchInFlight == true {
                self.hosts[host, default: HostState()].blocksClosedDuringFetch.insert(id)
                self.hosts[host, default: HostState()].blocksUpdatedDuringFetch.remove(id)
            }
            self.blocksByHost[host]?.removeValue(forKey: id)
            completion?(.closed)
        }
    }

    func sendBlockEvent(
        host: HostId = localHost,
        id: String,
        kind: PluginBlockEventKind,
        controlId: String? = nil,
        value: String? = nil,
        rowId: String? = nil,
        tabId: String? = nil
    ) {
        var params: [String: Any] = ["id": id, "kind": kind.rawValue]
        if let controlId { params["control_id"] = controlId }
        if let value { params["value"] = value }
        if let rowId { params["row_id"] = rowId }
        if let tabId { params["tab_id"] = tabId }
        call("blocks.event", params, host: host) { [weak self] _, error in
            if let error {
                self?.reportBlockError("Could not send block event: \(error)")
            }
        }
    }

    func sendBlockKey(host: HostId = localHost, id: String, key: String, modifiers: [String] = []) {
        let asked = hostConnection(host)
        call("blocks.key", ["id": id, "key": key, "modifiers": modifiers], host: host) { [weak self] _, error in
            guard let self, self.hostConnection(host) == asked, let error else { return }
            self.reportBlockKeyError(error, host: host, id: id)
        }
    }

    private func reportBlockKeyError(_ rawError: String, host: HostId, id: String) {
        let message = PluginBlockPaneController.coalescedKeyErrorMessage(rawError)
        let now = ProcessInfo.processInfo.systemUptime
        let prev = hosts[host]?.lastKeyErrorByBlock[id]
        let shouldLog = prev.map { $0.message != message || (now - $0.uptime) >= 2.0 } ?? true
        if shouldLog {
            hosts[host, default: HostState()].lastKeyErrorByBlock[id] = (message, now)
            tlog("plugin block key error on \(host)/\(id): \(rawError)")
        }
        onBlockKeyError?(host, id, message)
        guard self === Extensions.shared else { return }
        let key = PluginBlockKey(host: host, id: id)
        let allTabs = SessionManager.shared.liveControllers.flatMap(\.tabs)
            + SessionManager.shared.workspaces.compactMap(\.cachedTabs).joined()
        for tab in allTabs {
            tab.content.blockControllers[key]?.showKeyError(message)
        }
    }

    private func notifyBlockUpdated(_ info: PluginBlockInfo, host: HostId) {
        guard self === Extensions.shared else { return }
        let key = PluginBlockKey(host: host, id: info.id)
        let allTabs = SessionManager.shared.liveControllers.flatMap(\.tabs)
            + SessionManager.shared.workspaces.compactMap(\.cachedTabs).joined()
        var anyMetaChanged = false
        for tab in allTabs {
            guard let ctrl = tab.content.blockControllers[key] else { continue }
            let oldTitle = ctrl.spec.title
            let oldIcon = ctrl.spec.icon
            ctrl.update(block: info)
            if oldTitle != info.title || oldIcon != info.icon {
                if tab.titleOverride == oldTitle {
                    tab.titleOverride = info.title
                }
                tab.content.refreshHeaders()
                if tab.isSelected {
                    tab.windowController?.updateTitle()
                }
                anyMetaChanged = true
            }
        }
        if anyMetaChanged {
            SessionManager.shared.refreshSidebars()
        }
    }

    private func markBlockDisconnected(id: String, host: HostId) {
        guard self === Extensions.shared else { return }
        let key = PluginBlockKey(host: host, id: id)
        let allTabs = SessionManager.shared.liveControllers.flatMap(\.tabs)
            + SessionManager.shared.workspaces.compactMap(\.cachedTabs).joined()
        for tab in allTabs {
            tab.content.blockControllers[key]?.setDisconnected(true)
        }
    }

    private func markBlockUnavailable(id: String, host: HostId) {
        guard self === Extensions.shared else { return }
        let key = PluginBlockKey(host: host, id: id)
        let allTabs = SessionManager.shared.liveControllers.flatMap(\.tabs)
            + SessionManager.shared.workspaces.compactMap(\.cachedTabs).joined()
        for tab in allTabs {
            tab.content.blockControllers[key]?.setUnavailable(true)
        }
    }

    private func notifyBlockClosed(id: String, host: HostId) {
        guard self === Extensions.shared else { return }
        SessionManager.shared.removePluginBlockFromUI(id: id, host: host)
    }

    /// Invokes a declarative plugin inspector button (`ui.panel.action`) on `host`.
    func triggerPanelButton(
        host: HostId,
        plugin: String,
        panelId: String,
        buttonId: String,
        pane: UInt64?,
        completion: ((String?) -> Void)? = nil
    ) {
        var params: [String: Any] = [
            "plugin": plugin,
            "panel_id": panelId,
            "button_id": buttonId,
        ]
        if let pane {
            params["pane"] = NSNumber(value: pane)
        }
        call("ui.panel.action", params, host: host, timeout: 30 * 60) { _, error in
            if let error {
                tlog("plugin panel action \(plugin)/\(panelId)#\(buttonId) failed: \(error)")
            }
            completion?(error)
        }
    }

    private func notifyWidgetChrome() {
        guard self === Extensions.shared else { return }
        for controller in SessionManager.shared.controllers {
            controller.content.refreshHeaders()
        }
        SessionManager.shared.refreshSidebars()
    }

    /// Offers the main menu's named items to this Mac's daemon, so plugins, scripts and
    /// `thurm action run` can use them (`split_down`, `new_tab`...).
    private func registerAppActions(attempt: Int = 0) {
        let (seen, list) = NSApp.mainMenu.map(Extensions.offers(in:)) ?? ([], [])
        menuActions = seen
        guard !list.isEmpty else {
            appActions = []
            return
        }
        registering = true
        // A name the config or a plugin uses already stays theirs: the others are offered
        // (the daemon refuses a whole list with a taken name in it).
        let asked = hostConnection(localHost)
        call("actions.list", host: localHost) { value, error in
            guard self.hostConnection(localHost) == asked else { return }
            // Without the list, which names are free is unknown: try again a little later.
            guard error == nil, value is [String: Any] else {
                if attempt < 5 {
                    DispatchQueue.main.asyncAfter(deadline: .now() + Double(attempt + 1)) {
                        MainActor.assumeIsolated {
                            guard self.hostConnection(localHost) == asked else { return }
                            self.registerAppActions(attempt: attempt + 1)
                        }
                    }
                } else {
                    self.registering = false
                    tlog("could not offer the app's actions: \(error ?? "no list")")
                }
                return
            }
            let taken = Set(((value as? [String: Any])?["actions"] as? [[String: Any]] ?? [])
                .compactMap { a -> String? in
                    jsonString(a["source"]) == "Thurm.app" ? nil : jsonString(a["name"])
                })
            let free = list.filter { !taken.contains(jsonString($0["name"]) ?? "") }
            for name in seen.intersection(taken).sorted() {
                tlog("app action \(name) not offered: the name is taken")
            }
            let offered = seen.subtracting(taken)
            self.call("actions.register", ["actions": free], host: localHost) { _, error in
                guard self.hostConnection(localHost) == asked else { return }
                // The app's names are those the daemon took: until then (or if it refused
                // them) a key bound to one is not routed to the app.
                let now: Set<String> = error == nil ? offered : []
                if now != self.appActions {
                    self.appActions = now
                    // Which names are the app's decides where a key goes: build the menus again.
                    if self.available && self === Extensions.shared { SessionManager.shared.applyKeys() }
                }
                guard let error else {
                    self.registering = false
                    return
                }
                if attempt < 5 {
                    DispatchQueue.main.asyncAfter(deadline: .now() + Double(attempt + 1)) {
                        MainActor.assumeIsolated {
                            guard self.hostConnection(localHost) == asked else { return }
                            self.registerAppActions(attempt: attempt + 1)
                        }
                    }
                } else {
                    self.registering = false
                    tlog("could not offer the app's actions: \(error)")
                }
            }
        }
    }

    /// The actions `main` (the main menu) offers: every item with a `[keybindings]` name, once,
    /// with its title and top menu as the category; never one only a person at the Mac may take.
    static func offers(in main: NSMenu) -> (names: Set<String>, list: [[String: Any]]) {
        var seen = Set<String>()
        var list: [[String: Any]] = []
        func walk(_ menu: NSMenu, top: String) {
            for item in menu.items {
                if let sub = item.submenu {
                    walk(sub, top: top.isEmpty ? item.title : top)
                    continue
                }
                guard let name = MainMenu.actionName(item.identifier),
                      !Extensions.personalActions.contains(name), seen.insert(name).inserted
                else { continue }
                list.append(["name": name, "title": item.title, "category": top])
            }
        }
        for top in main.items {
            if let sub = top.submenu { walk(sub, top: top.title.isEmpty ? "Thurm" : top.title) }
        }
        return (seen, list)
    }

    /// What the menus are built from: `[keybindings]` with this Mac's daemon bindings of the app's
    /// own actions added, and the Commands menu's entries with their keys for `host` (defaulting
    /// to `activeHost`). When `host` is a connected remote host that supports extensions, its
    /// actions and bindings lead, and non-shadowed local actions remain available as fallbacks.
    func menuInput(keybindings: [String: String], commands: [UserCommand],
                   host: HostId? = nil) -> ([String: String], [UserCommand]) {
        let targetHost = host ?? activeHost
        let (keys, localEntries) = localMenuInput(keybindings: keybindings, commands: commands)
        guard targetHost != localHost, let remote = hosts[targetHost], remote.available else {
            return (keys, localEntries)
        }
        let remoteActions = remote.actions.filter { $0.source != "Thurm.app" }
        let remoteKnown = Dictionary(remoteActions.map { ($0.name, $0) }, uniquingKeysWith: { a, _ in a })
        var remoteShownKey: [String: String] = [:]
        var remoteExtra: [UserCommand] = []
        for b in remote.bindings {
            if b.key.contains(">") || b.action.hasPrefix("mode:") { continue }
            guard let action = remoteKnown[b.action] else { continue }
            if b.args == nil, remoteShownKey[b.action] == nil, !action.hidden {
                remoteShownKey[b.action] = b.key
            } else {
                remoteExtra.append(UserCommand(name: b.action, key: b.key, title: action.title,
                                               hidden: true, args: b.args, host: targetHost))
            }
        }
        let remoteVisible = remoteActions
            .filter { !$0.hidden }
            .map { UserCommand(name: $0.name, key: remoteShownKey[$0.name] ?? "", title: $0.title,
                               description: $0.description, category: $0.category,
                               keywords: $0.keywords, host: targetHost) }
        let remoteEntries = remoteVisible + remoteExtra

        let remoteNames = Set(remoteActions.map(\.name))
        let remotePluginSources = Set(remoteActions.map(\.source).filter {
            $0.hasPrefix("plugin:") && $0 != "plugin:init"
        })
        let localSourceByName = Dictionary(
            (hosts[localHost]?.actions ?? []).map { ($0.name, $0.source) },
            uniquingKeysWith: { a, _ in a }
        )
        let remoteChords = Set(remoteEntries.compactMap { MainMenu.normalizedChord($0.key) })
        var keptLocal: [UserCommand] = []
        for var entry in localEntries {
            if remoteNames.contains(entry.name) { continue }
            if let src = localSourceByName[entry.name], remotePluginSources.contains(src) {
                continue
            }
            if let chord = MainMenu.normalizedChord(entry.key), remoteChords.contains(chord) {
                if entry.hidden { continue }
                entry = UserCommand(name: entry.name, key: "", title: entry.title,
                                    description: entry.description, category: entry.category,
                                    hidden: false, args: entry.args, keywords: entry.keywords,
                                    host: localHost)
            } else {
                entry.host = localHost
            }
            keptLocal.append(entry)
        }
        return (keys, remoteEntries + keptLocal)
    }

    private func localMenuInput(keybindings: [String: String],
                                commands: [UserCommand]) -> ([String: String], [UserCommand]) {
        guard available else { return (keybindings, commands) }
        var keys = keybindings
        // An action's visible entry takes its first key without arguments; every other key
        // (another chord, or one with arguments) gets a hidden entry of its own.
        var shownKey: [String: String] = [:]
        var extra: [UserCommand] = []
        let known = Dictionary(actions.map { ($0.name, $0) }, uniquingKeysWith: { a, _ in a })
        for b in bindings {
            let isSequenceOrMode = b.key.contains(">") || b.action.hasPrefix("mode:")
            if isSequenceOrMode {
                continue
            }
            if appActions.contains(b.action) {
                // The app's actions take no arguments: a key bound with some is not taken
                // as a plain one.
                if b.args != nil {
                    tlog("keys: \(b.key) binds \(b.action) with arguments, which app actions don't take; ignored")
                    continue
                }
                // The daemon's binding wins over the file's for the same chord, however
                // either spells it.
                if let chord = MainMenu.normalizedChord(b.key) {
                    for k in keys.keys where k != b.key && MainMenu.normalizedChord(k) == chord {
                        keys[k] = nil
                    }
                }
                keys[b.key] = b.action
            } else if b.args == nil, shownKey[b.action] == nil, known[b.action]?.hidden == false {
                shownKey[b.action] = b.key
            } else if known[b.action] != nil {
                extra.append(UserCommand(name: b.action, key: b.key, title: known[b.action]?.title ?? "",
                                         hidden: true, args: b.args))
            }
        }
        let entries = actions
            .filter { !appActions.contains($0.name) && !$0.hidden }
            .map { UserCommand(name: $0.name, key: shownKey[$0.name] ?? "", title: $0.title,
                               description: $0.description, category: $0.category, keywords: $0.keywords) }
        return (keys, entries + extra)
    }

    /// Runs action `name` on `host` for the focused pane, with `args` (JSON) when a key gives
    /// some; `completion` gets the error, if any.
    /// `noPane`: the focus is on no pane of `host`'s daemon, so the action gets none rather than
    /// the daemon's own focused one.
    /// `context`: what the action learns of where it runs (`remote`, `selection`, `file`).
    func run(_ name: String, args: String? = nil, pane: UInt64?, noPane: Bool = false,
             context: [String: Any] = [:], host: HostId = localHost,
             completion: @escaping (String?) -> Void) {
        var params: [String: Any] = ["name": name, "pane": pane.map { $0 as Any } ?? NSNull()]
        if noPane { params["no_pane"] = true }
        params.merge(context) { mine, _ in mine }
        if let args, let value = JSON.decode(args) { params["args"] = value }
        // An action may ask the user, or run a while: the answer can take long.
        call("actions.run", params, host: host, timeout: 30 * 60) { _, e in
            completion(e)
        }
    }

    // MARK: What the daemon says

    /// An `Ext` event from `host`'s daemon: `{name, payload}` with the payload as JSON text.
    func handle(_ event: [String: Any], host: HostId = localHost) {
        guard let name = jsonString(event["name"]) else { return }
        let payload = jsonString(event["payload"]).flatMap { JSON.decode($0) } as? [String: Any] ?? [:]
        switch name {
        case "actions.changed":
            // They come in bursts, one per action a plugin adds.
            guard hosts[host]?.refreshQueued != true else { return }
            hosts[host, default: HostState()].refreshQueued = true
            let asked = hostConnection(host)
            DispatchQueue.main.asyncAfter(deadline: .now() + 0.05) {
                MainActor.assumeIsolated {
                    guard self.hostConnection(host) == asked else { return }
                    self.hosts[host]?.refreshQueued = false
                    self.refresh(host: host)
                }
            }
        case "action.invoke":
            // Only this Mac's daemon holds the app's own menu actions.
            guard host == localHost else { return }
            invoke(payload)
        case "ui.widgets_changed":
            refreshWidgets(host: host)
        case "block_types_changed":
            refreshBlockTypes(host: host)
        case "block_updated":
            guard let data = try? JSONSerialization.data(withJSONObject: payload),
                  let info = try? JSONDecoder().decode(PluginBlockInfo.self, from: data),
                  !info.id.isEmpty else { break }
            let recorded = recordLiveBlock(info, host: host)
            guard !recorded.closed else { break }
            if payload["open"] as? Bool == true {
                let splitDir = jsonString(payload["split"]).flatMap(SplitDirName.init(rawValue:))
                let background = payload["background"] as? Bool ?? false
                mountPluginBlock(recorded.info, host: host, split: splitDir, background: background)
            } else if recorded.accepted {
                notifyBlockUpdated(recorded.info, host: host)
            }
        case "block_closed":
            if let id = jsonString(payload["id"]) {
                let reloading = payload["reloading"] as? Bool == true
                let closeSeq = jsonUInt64(payload["seq"])
                if !reloading,
                   let closeSeq,
                   let existing = blocksByHost[host]?[id],
                   existing.updatedSeq > closeSeq {
                    break
                }
                if hosts[host]?.blocksFetchInFlight == true {
                    hosts[host, default: HostState()].blocksClosedDuringFetch.insert(id)
                    hosts[host, default: HostState()].blocksUpdatedDuringFetch.remove(id)
                }
                if !reloading {
                    if let closeSeq {
                        let prev = hosts[host, default: HostState()].blocksEventSeq[id] ?? 0
                        hosts[host, default: HostState()].blocksEventSeq[id] = max(prev, closeSeq)
                        hosts[host, default: HostState()].blocksClosedWithoutSeq.remove(id)
                    } else {
                        hosts[host, default: HostState()].blocksClosedWithoutSeq.insert(id)
                    }
                }
                blocksByHost[host]?.removeValue(forKey: id)
                if reloading {
                    markBlockDisconnected(id: id, host: host)
                } else {
                    let key = PluginBlockKey(host: host, id: id)
                    if pendingTabCloseCounts[key, default: 0] > 0 {
                        deferredClosedDuringTabClose[key] = DeferredTabClose(
                            connection: hostConnection(host),
                            reopenGeneration: hosts[host]?.blocksReopenGeneration[id] ?? 0
                        )
                    } else {
                        notifyBlockClosed(id: id, host: host)
                    }
                }
            }
        case "acp.state_changed":
            AgentStreamStore.shared.recordAcpState(host: host, payload: payload)
        case "lens_updated":
            guard let data = try? JSONSerialization.data(withJSONObject: payload),
                  let view = try? JSONDecoder().decode(CommandLensView.self, from: data) else { break }
            storeLensView(view, host: host)
        case "lens_cleared":
            guard let paneNum = jsonUInt64(payload["pane"]) else { break }
            let blockId = jsonUInt64(payload["block_id"])
            let seq = jsonUInt64(payload["seq"])
            clearLenses(for: PaneKey(host, paneNum), blockId: blockId, seq: seq)
        case "keys.mode":
            guard host == localHost else { return }
            onModeChange?(jsonString(payload["mode"]))
        case "ui.request":
            let kind = jsonString(payload["kind"])
            if kind?.hasPrefix("forward_") == true {
                guard host == localHost else { return }
                forwardRequest(payload)
            } else if kind?.hasPrefix("browser_") == true {
                let id = jsonUInt64(payload["id"])
                let conn = hostConnection(host)
                BrowserManager.shared.handleExtRequest(payload, sourceHost: host, connection: conn) { [weak self] result, error in
                    guard let self, self.hostConnection(host) == conn, let id else { return }
                    var reply: [String: Any] = ["id": id, "result": result ?? NSNull()]
                    if let error { reply["error"] = error }
                    self.sendUiReply(host, reply)
                }
            } else {
                show(payload, host: host)
            }
        case "ui.cancel":
            if let id = jsonUInt64(payload["id"]), let s = shown, s.host == host, s.id == id {
                shown = nil
                s.dismiss()
            }
            if let id = jsonUInt64(payload["id"]), let p = pending, p.host == host,
               jsonUInt64(p.req["id"]) == id {
                pending = nil
            }
            if let id = jsonUInt64(payload["id"]) {
                let conn = hostConnection(host)
                pendingCallbackOpens[host]?.remove(.init(host: host, connection: conn, id: id))
                if host == localHost {
                    forwardRequests.cancel(.init(host: localHost, connection: conn, id: id))
                }
                BrowserManager.shared.cancelExtRequest(key: .init(host: host, connection: conn, id: id))
            }
        default:
            break
        }
    }

    /// Carries out one of the app's actions for a plugin: its menu item, on the pane it names.
    private func invoke(_ payload: [String: Any]) {
        guard let id = jsonUInt64(payload["id"]) else { return }
        let name = jsonString(payload["name"]) ?? ""
        func answer(_ error: String?) {
            var reply: [String: Any] = ["id": id, "result": NSNull()]
            if let error { reply["error"] = error }
            call("actions.result", reply)
        }
        guard !Extensions.personalActions.contains(name) else {
            answer("\"\(name)\" is only for the person at this Mac")
            return
        }
        guard let item = MainMenu.item(forAction: name), let action = item.action else {
            answer("the app has no action \"\(name)\"")
            return
        }
        if let ctx = payload["ctx"] as? [String: Any], let pane = jsonUInt64(ctx["pane"]) {
            // Never on another pane than the one named: not this app's, or gone.
            let key = PaneKey(localHost, pane)
            guard let view = SessionManager.shared.view(for: key) else {
                answer("pane \(pane) is not in this app's windows")
                return
            }
            SessionManager.shared.focusPane(key, activate: false)
            // The action goes to that pane's window, whichever window is key: the first in its
            // responder chain that takes it, else the app's own (one of no window).
            guard let (target, ofWindow) = Extensions.target(for: action, item: item, in: view.window) else {
                answer("\"\(name)\" does not apply to pane \(pane)'s window")
                return
            }
            // The app's own handlers act on the window in front (the current one): only when
            // that is the pane's.
            if !ofWindow, SessionManager.shared.currentController?.window !== view.window {
                answer("\"\(name)\" acts on the window in front, which is not pane \(pane)'s")
                return
            }
            guard MainMenu.enabled(item, target: target) else {
                answer("\"\(name)\" is not available now")
                return
            }
            NSApp.sendAction(action, to: target, from: item)
            answer(nil)
            return
        }
        item.menu?.update()
        guard item.isEnabled else {
            answer("\"\(name)\" is not available now (is a Thurm window in front?)")
            return
        }
        guard NSApp.sendAction(action, to: item.target, from: item) else {
            answer("nothing in the app's front window takes \"\(name)\" now")
            return
        }
        answer(nil)
    }

    // MARK: Forwards for plugins

    /// Tells this Mac's daemon every open forward, and what changed: its plugins hear of them.
    /// A daemon from before forwards for plugins refuses it, which changes nothing.
    func reportForwards(_ list: [Any], change: [String: Any]?) {
        var params: [String: Any] = ["forwards": list]
        if let change { params["change"] = change }
        call("forwards.report", params)
    }

    /// A remote host's pane listed its ports: this Mac's plugins hear of it (with the host).
    /// `initial`: the host's daemon marked it as a list it sends a client joining its watch
    /// (running already), not a change. Kept, for a daemon the app connects to later: sent while
    /// it is not connected, it is lost.
    func reportPorts(host: HostId, pane: UInt64, ports: Any, complete: Any, initial: Bool) {
        let seq = remotePorts.listed(host, pane: pane, ports: ports, complete: complete, initial: initial)
        sendPorts(host: host, pane: pane, ports: ports, complete: complete, initial: initial, seq: seq)
    }

    private func sendPorts(host: HostId, pane: UInt64, ports: Any, complete: Any, initial: Bool, seq: Int) {
        var params: [String: Any] = ["host": host, "pane": NSNumber(value: pane), "ports": ports,
                                     "complete": complete]
        if initial { params["initial"] = true }
        if let portsReported {
            if portsReported(params) { remotePorts.delivered(host, pane: pane, seq: seq) }
            return
        }
        call("ports.report", params) { [weak self] value, error in
            // Heard by plugins, not only taken: the daemon keeps a second app's lists unheard.
            if error == nil, jsonBool((value as? [String: Any])?["heard"]) == true {
                self?.remotePorts.delivered(host, pane: pane, seq: seq)
            }
        }
    }

    /// The core's `forward_list` answer, if it is a list (an error answers an object).
    static func forwardList(_ answer: Any?) -> [Any]? { answer as? [Any] }

    /// Takes the `ports.report`s in place of the daemon (tests): whether plugins heard it.
    var portsReported: (([String: Any]) -> Bool)?

    /// The connection to `host` is gone: what it listed is no longer known, and its remote
    /// actions and open UI prompts go too.
    func remoteHostDisconnected(_ host: HostId) {
        remotePorts.disconnected(host)
        call("ports.report", ["host": host, "gone": true])
        disconnected(host: host)
    }

    /// The user opens a forward of `host` (a link, Forward Port…).
    func userOpensForward(_ host: HostId) { forwardRequests.userOpens(host) }

    /// The user's open finished: they have that forward now.
    func userOpenedForward(_ host: HostId, result: [String: Any]?) {
        closeAbandoned(forwardRequests.userOpened(host, result: result), of: host)
    }

    /// An open was abandoned (cancelled or browser failed to launch): release any newly created
    /// forward once no other open on `host` adopts it.
    func userAbandonedForward(_ host: HostId, result: [String: Any]?) {
        closeAbandoned(forwardRequests.userAbandoned(host, result: result), of: host)
    }

    /// The forwards open now (the status callback's report).
    func forwardsNow(_ ids: Set<UInt64>) { forwardRequests.forwardsNow(ids) }

    /// Closes forwards of `host` opened for plugins' requests nobody waits for and nobody else
    /// has. Off the main thread: a close waits for the forward's listeners to let go (up to two
    /// seconds). An open of `host` asked for meanwhile starts once they are closed
    /// (`forwardCloses`): it would be handed one of them, and then lose it.
    private func closeAbandoned(_ ids: [UInt64], of host: HostId) {
        let call = remoteCall
        let closes = forwardCloses
        for id in ids {
            tlog("closing forward \(id): the plugin that asked for it no longer waits")
            closes.begin(host)
            let requestJSON = JSON.encode(["op": "forward_close", "id": NSNumber(value: id)])
            DispatchQueue.global(qos: .utility).async {
                _ = call(requestJSON)
                closes.end(host)
            }
        }
    }

    /// Opens or closes a forward a plugin asked for, and answers with it; an open one goes to the
    /// browser too when the plugin said `browse`.
    private func forwardRequest(_ req: [String: Any]) {
        guard let id = jsonUInt64(req["id"]) else { return }
        let asked = hostConnection(localHost)
        let key = ForwardRequests.Key(connection: asked, id: id)
        let answer: @MainActor @Sendable (Any, String?) -> Void = { [weak self] result, error in
            guard let self, self.hostConnection(localHost) == asked else { return }
            var reply: [String: Any] = ["id": id, "result": result]
            if let error { reply["error"] = error }
            if let replies = self.forwardReplies {
                replies(reply)
                return
            }
            self.call("ui.reply", reply)
        }
        let op: [String: Any]
        let opening: HostId?
        switch jsonString(req["kind"]) {
        case "forward_open":
            guard let host = jsonString(req["host"]), let port = jsonInt(req["port"]) else {
                answer(NSNull(), "a host and a port to forward")
                return
            }
            op = ["op": "forward_open", "host": host, "port": port]
            opening = host
        case "forward_close":
            guard let forward = jsonUInt64(req["forward"]) else {
                answer(NSNull(), "a forward to close")
                return
            }
            op = ["op": "forward_close", "id": NSNumber(value: forward)]
            opening = nil
        default:
            answer(NSNull(), "the app cannot do \(jsonString(req["kind"]) ?? "that")")
            return
        }
        let browse = jsonBool(req["browse"]) == true
        forwardRequests.begin(key, opening: opening)
        let done: @MainActor @Sendable ([String: Any]?) -> Void = { [weak self] v in
            guard let self else { return }
            defer { self.forwardRequestDone?(id) }
            // The daemon gave up on it meanwhile: it changes nothing. A forward it opened is
            // closed again once nobody else has it (and both are reported, as every change is).
            let (finish, close) = self.forwardRequests.finish(key, opening: opening, result: v)
            if let opening { self.closeAbandoned(close, of: opening) }
            guard finish == .answer else { return }
            if let e = jsonString(v?["error"]) {
                answer(NSNull(), e)
                return
            }
            guard let v else {
                answer(NSNull(), "the app did not answer")
                return
            }
            guard opening != nil else {
                answer(v, nil)
                return
            }
            // Closed meanwhile (the port went away, a move): its local port may be another
            // program's now. Nothing is shown or opened for it, and the plugin hears so.
            guard let f = ForwardInfo(json: v),
                  let link = ForwardInfo.requestedLink(
                      f, answer: self.callRemote(["op": "forward_get", "id": NSNumber(value: f.id)]))
            else {
                answer(NSNull(), "the forward closed, or moved to another local port, before it could be used")
                return
            }
            if jsonBool(v["new"]) == true {
                SessionManager.shared.currentController?.content.focusedView?.showToast(
                    ForwardText.toast(host: f.host, remotePort: f.remotePort, localPort: f.localPort),
                    duration: 4)
            }
            if browse, let url = URL(string: link) {
                _ = self.browse(url)
            }
            answer(v, nil)
        }
        // A close starts as soon as it is asked (a cancel that comes later is too late to stop
        // it, and only keeps it from being answered); off the main thread, as it waits for the
        // forward's listeners to let go.
        let call = remoteCall
        let requestJSON = JSON.encode(op)
        guard opening != nil else {
            DispatchQueue.global(qos: .userInitiated).async {
                let responseJSON = call(requestJSON)
                DispatchQueue.main.async {
                    MainActor.assumeIsolated {
                        done(responseJSON.flatMap(JSON.decode) as? [String: Any])
                    }
                }
            }
            return
        }
        // Opening connects to the host's daemon first: not on the main thread, and only if the
        // daemon has not given up on it before it starts. A cancel that comes after that check
        // (the call cannot be held back without holding up the main thread) is undone in `done`:
        // the forward the call opened is closed again.
        let closes = forwardCloses
        DispatchQueue.global(qos: .userInitiated).async {
            if let opening { closes.wait(opening) }
            let live = DispatchQueue.main.sync {
                MainActor.assumeIsolated { self.forwardRequests.isLive(key) }
            }
            let responseJSON = live ? call(requestJSON) : nil
            DispatchQueue.main.async {
                MainActor.assumeIsolated {
                    done(responseJSON.flatMap(JSON.decode) as? [String: Any])
                }
            }
        }
    }

    /// Who takes `action` of `item` for `window`, and whether it is of that window: the first
    /// of the window's responder chain (from its focused view), its controller or delegate are;
    /// the item's own target, the app or its delegate are not (they act on the window in
    /// front). `nil` when only something of another window would.
    static func target(for action: Selector, item: NSMenuItem,
                       in window: NSWindow?) -> (target: AnyObject, ofWindow: Bool)? {
        if let t = item.target { return (t as AnyObject, false) }
        guard let window else { return nil }
        var r: NSResponder? = window.firstResponder
        while let x = r {
            if x.responds(to: action) { return (x, true) }
            r = x.nextResponder
        }
        if window.responds(to: action) { return (window, true) }
        if let c = window.windowController, c.responds(to: action) { return (c, true) }
        if let d = window.delegate as? NSObject, d.responds(to: action) { return (d, true) }
        if NSApp.responds(to: action) { return (NSApp, false) }
        if let d = NSApp.delegate as? NSObject, d.responds(to: action) { return (d, false) }
        return nil
    }

    private enum CustomURLDisposition {
        case handled
        case prompt
    }

    /// Evaluates `url` against `TerminalURLPolicy`; opens immediately on `.allow` (unless
    /// `forcePrompt` requires interactive confirmation) or replies with an error on `.deny`,
    /// returning `.prompt` when interactive confirmation is required.
    private func evaluateCustomURL(
        _ url: URL,
        target: String,
        app: String?,
        host: HostId,
        question: UIQuestion,
        forcePrompt: Bool = false
    ) -> CustomURLDisposition {
        let policy = SessionManager.shared.config.customURLSchemes
        switch TerminalURLPolicy.evaluate(
            url,
            policy: policy,
            trustedSchemes: SessionManager.shared.config.trustedURLSchemes
        ) {
        case .allow:
            if forcePrompt {
                if policy == .never {
                    sendUiReply(host, question.replyError("custom URL schemes are disabled"))
                    return .handled
                }
                return .prompt
            }
            let opened = browse(url)
            sendUiReply(host, question.reply(["opened": opened]))
            return .handled
        case .deny(let reason):
            let message: String
            switch reason {
            case .policyNever:
                message = "custom URL schemes are disabled"
            case .invalidURL, .unsafeScalars, .blockedScheme:
                if let app {
                    message = "cannot open \"\(target)\" in \(app)"
                } else {
                    message = "cannot open \"\(target)\""
                }
            }
            sendUiReply(host, question.replyError(message))
            return .handled
        case .prompt:
            return .prompt
        }
    }

    /// Shows what a plugin on `host` asks for: a toast, a list to pick from, a line to type, or a yes/no.
    private func show(_ req: [String: Any], host: HostId = localHost) {
        guard let q = UIQuestion(req) else { return }
        let id = q.id
        let kind = q.kind
        let pane = q.pane.map { PaneKey(host, $0) }
        if kind == "toast" {
            // Over the pane it names, if the app shows it; over the focused one when it names
            // none. Never over another pane than the one named.
            let view: TerminalView?
            if let pane {
                view = SessionManager.shared.view(for: pane)
                if view == nil { tlog("toast for pane \(pane.host)#\(pane.id), which this app doesn't show") }
            } else {
                view = SessionManager.shared.currentController?.content.focusedView
            }
            view?.showToast(q.text, duration: 4)
            return
        }
        var openPlan: (url: URL, paneKey: PaneKey, action: LinkAction, allowAlwaysAllow: Bool)?
        if kind == "open" {
            let resolvedPaneId = q.pane
                ?? (SessionManager.shared.currentController?.host == host
                    ? SessionManager.shared.currentController?.focusedPane.id
                    : nil)
                ?? 0
            let paneKey = PaneKey(host, resolvedPaneId)
            let hasLeaf: (String) -> Bool = { [weak self] name in
                guard let self else { return false }
                if let override = self.hasHostAction { return override(name, host) }
                return self.hasAction(name, on: host)
            }
            if let app = q.app {
                var appCall: [String: Any] = ["op": "open_app", "app": app, "url": q.target]
                if host != localHost { appCall["host"] = host }
                let resp = callRemote(appCall) as? [String: Any]
                guard let resolvedURL = resp.flatMap({ jsonString($0["url"]) }), !resolvedURL.isEmpty else {
                    let err = resp.flatMap({ jsonString($0["error"]) })
                        ?? "cannot open \"\(q.target)\" in \(app)"
                    sendUiReply(host, q.replyError(err))
                    return
                }
                guard let url = URL(string: resolvedURL), !TerminalURLPolicy.hasUnsafeURLScalars(url) else {
                    sendUiReply(host, q.replyError("invalid URL: \(resolvedURL)"))
                    return
                }
                switch evaluateCustomURL(url, target: q.target, app: app, host: host, question: q) {
                case .handled:
                    return
                case .prompt:
                    openPlan = (url, paneKey, .ask, allowAlwaysAllow: true)
                }
            } else {
                guard let url = URL(string: q.target), !TerminalURLPolicy.hasUnsafeURLScalars(url) else {
                    sendUiReply(host, q.replyError("invalid URL: \(q.target)"))
                    return
                }
                var linkCall: [String: Any] = ["op": "link", "url": url.absoluteString]
                if host != localHost { linkCall["host"] = host }
                let linkAction = LinkAction(json: callRemote(linkCall))
                switch linkAction {
                case .ignore:
                    sendUiReply(host, q.replyError("cannot open \"\(q.target)\""))
                    return
                case .open:
                    guard let scheme = TerminalURLPolicy.normalizedScheme(of: url),
                          !TerminalURLPolicy.blockedSchemes.contains(scheme) else {
                        sendUiReply(host, q.replyError("cannot open \"\(q.target)\""))
                        return
                    }
                    if scheme == "http" || scheme == "https" {
                        guard TerminalURLPolicy.isAllowedWebURL(url) else {
                            sendUiReply(host, q.replyError("cannot open \"\(q.target)\""))
                            return
                        }
                        let opened: Bool
                        if q.leaf, let action = LeafViewer.webLinkAction(url: url, hasAction: hasLeaf) {
                            runLeafLinkAction(action, paneKey)
                            opened = true
                        } else {
                            opened = browse(url)
                        }
                        sendUiReply(host, q.reply(["opened": opened]))
                        return
                    }
                    guard scheme == "mailto" && host == localHost else {
                        sendUiReply(host, q.replyError("cannot open \"\(q.target)\""))
                        return
                    }
                    switch evaluateCustomURL(url, target: q.target, app: nil, host: host, question: q) {
                    case .handled:
                        return
                    case .prompt:
                        openPlan = (url, paneKey, .ask, allowAlwaysAllow: true)
                    }
                case .forward:
                    if q.leaf, let action = LeafViewer.browserAction(url: url, hasAction: hasLeaf) {
                        runLeafLinkAction(action, paneKey)
                    } else {
                        openForwardedURL(host, url.absoluteString, SessionManager.shared.view(for: paneKey))
                    }
                    sendUiReply(host, q.reply(["opened": true]))
                    return
                case .forwardCallback(let port, let at):
                    guard TerminalURLPolicy.isAllowedWebURL(url) else {
                        sendUiReply(host, q.replyError("cannot open \"\(q.target)\""))
                        return
                    }
                    if q.leaf, let action = LeafViewer.webLinkAction(url: url, hasAction: hasLeaf) {
                        runLeafLinkAction(action, paneKey)
                        sendUiReply(host, q.reply(["opened": true]))
                        return
                    }
                    let asked = hostConnection(host)
                    let reqKey = ForwardRequests.Key(host: host, connection: asked, id: id)
                    pendingCallbackOpens[host, default: []].insert(reqKey)
                    let isLive: @MainActor @Sendable () -> Bool = { [weak self] in
                        guard let self else { return false }
                        return self.hostConnection(host) == asked
                            && (self.pendingCallbackOpens[host]?.contains(reqKey) == true)
                    }
                    openCallbackForwardedURL(host, port, at, url, SessionManager.shared.view(for: paneKey), isLive) { [weak self] opened, error in
                        guard let self,
                              self.hostConnection(host) == asked,
                              self.pendingCallbackOpens[host]?.remove(reqKey) != nil else { return }
                        if let error {
                            self.sendUiReply(host, UIQuestion.replyError(id: id, error))
                        } else {
                            self.sendUiReply(host, UIQuestion.reply(id: id, ["opened": opened]))
                        }
                    }
                    return
                case .reveal(let path):
                    let filePath = path ?? url.path
                    let fileURL = URL(fileURLWithPath: filePath)
                    let isRegularFile = (try? fileURL.resolvingSymlinksInPath()
                        .resourceValues(forKeys: [.isRegularFileKey]).isRegularFile) == true
                    if q.leaf, isRegularFile,
                       let action = LeafViewer.fileAction(path: filePath, hasAction: hasLeaf) {
                        runLeafLinkAction(action, paneKey)
                    } else {
                        revealFile(fileURL)
                    }
                    sendUiReply(host, q.reply(["opened": true]))
                    return
                case .copyPath(let path) where q.leaf && !url.hasDirectoryPath:
                    let filePath = path ?? url.path
                    if let action = LeafViewer.fileAction(path: filePath, hasAction: hasLeaf) {
                        runLeafLinkAction(action, paneKey)
                        sendUiReply(host, q.reply(["opened": true]))
                        return
                    }
                    openPlan = (url, paneKey, linkAction, allowAlwaysAllow: true)
                case .ask:
                    let isRawRemoteZed = host != localHost
                        && TerminalURLPolicy.normalizedScheme(of: url) == "zed"
                    switch evaluateCustomURL(
                        url,
                        target: q.target,
                        app: nil,
                        host: host,
                        question: q,
                        forcePrompt: isRawRemoteZed
                    ) {
                    case .handled:
                        return
                    case .prompt:
                        openPlan = (url, paneKey, .ask, allowAlwaysAllow: !isRawRemoteZed)
                    }
                case .copyPath:
                    openPlan = (url, paneKey, linkAction, allowAlwaysAllow: true)
                }
            }
        }
        // The app in the background: the question waits until the user comes, rather than
        // taking the focus from what they are doing. One waits at a time.
        if !isAppActive() {
            if let oldPending = pending, let old = UIQuestion(oldPending.req) {
                let fallback: Any = old.kind == "open" ? ["opened": false] : NSNull()
                sendUiReply(oldPending.host, old.reply(fallback))
            }
            pending = (host, req)
            NSApp.requestUserAttention(.informationalRequest)
            if activeObserver == nil {
                activeObserver = addNotificationObserver(NSApplication.didBecomeActiveNotification) { [weak self] _ in
                    MainActor.assumeIsolated {
                        guard let self, let p = self.pending else { return }
                        self.pending = nil
                        self.show(p.req, host: p.host)
                    }
                }
            }
            return
        }
        // One question at a time: the one showing is answered with nothing, and goes.
        if let s = shown {
            shown = nil
            s.cancel()
            s.dismiss()
        }
        var answered = false
        var cancelled = false
        let asked = hostConnection(host)
        let reply: (Any) -> Void = { [weak self] value in
            guard !answered && !cancelled else { return }
            answered = true
            if let s = self?.shown, s.host == host, s.id == id { self?.shown = nil }
            // Not to a daemon that came since: the id may be another plugin's question there.
            guard let self, self.hostConnection(host) == asked else { return }
            self.sendUiReply(host, q.reply(value))
        }
        let window = Extensions.questionWindow()
        let title = q.title
        switch kind {
        case "pick":
            let items = q.items.enumerated().map { index, item in
                CommandPalette.Item(title: item.title, detail: item.detail, searchText: item.combinedSearchText) {
                    reply(q.picked(index))
                }
            }
            let placeholder = q.placeholder.isEmpty ? (title.isEmpty ? "Pick one…" : title) : q.placeholder
            shown = (host, id, true, { reply(NSNull()) }, {
                cancelled = true
                CommandPalette.shared.close()
            })
            // The palette hides when the app loses the focus: the question is answered with
            // nothing then, rather than left waiting behind it.
            if resignObserver == nil {
                resignObserver = addNotificationObserver(NSApplication.didResignActiveNotification) { [weak self] _ in
                    MainActor.assumeIsolated {
                        guard let self, let s = self.shown, s.pick else { return }
                        self.shown = nil
                        s.cancel()
                        s.dismiss()
                    }
                }
            }
            let onSubmitText: ((String) -> Void)? = q.allowOther ? { text in
                reply(q.typed(text))
            } : nil
            CommandPalette.shared.show(items: items, over: window, placeholder: placeholder,
                                       footer: title.isEmpty || placeholder == title ? nil : title,
                                       onSubmitText: onSubmitText,
                                       onCancel: { reply(NSNull()) })
        case "input", "confirm":
            let alert = NSAlert()
            alert.messageText = title
            // Before it shows: a modal alert answers before `present` returns.
            shown = (host, id, false, { reply(NSNull()) }, { [weak self, weak alert] in
                cancelled = true
                guard let self, let alert else { return }
                if let parent = alert.window.sheetParent {
                    parent.endSheet(alert.window, returnCode: .cancel)
                } else if self.modalWindow() === alert.window {
                    self.abortModal()
                }
            })
            if kind == "input" {
                let field = NSTextField(string: q.value)
                field.placeholderString = q.placeholder
                field.frame = NSRect(x: 0, y: 0, width: 300, height: 24)
                alert.accessoryView = field
                alert.addButton(withTitle: "OK")
                alert.addButton(withTitle: "Cancel")
                alert.window.initialFirstResponder = field
                present(alert, over: window) { response in
                    reply(response == .alertFirstButtonReturn ? field.stringValue : NSNull())
                }
            } else {
                alert.informativeText = q.body
                alert.addButton(withTitle: q.ok)
                alert.addButton(withTitle: q.cancel)
                present(alert, over: window) { response in
                    reply(response == .alertFirstButtonReturn)
                }
            }
        case "open":
            guard let plan = openPlan else {
                reply(["opened": false])
                return
            }
            switch plan.action {
            case .ask:
                guard let scheme = TerminalURLPolicy.normalizedScheme(of: plan.url),
                      !TerminalURLPolicy.blockedSchemes.contains(scheme) else {
                    reply(["opened": false])
                    return
                }
                if SessionManager.shared.config.customURLSchemes == .never {
                    reply(["opened": false])
                    return
                }
                let handlerName = resolveURLHandlerName(plan.url)
                let (alert, includesAlwaysAllow) = TerminalURLRouter.makePromptAlert(
                    url: plan.url,
                    scheme: scheme,
                    handlerAppName: handlerName,
                    sourceHost: host == localHost ? nil : host,
                    allowAlwaysAllow: plan.allowAlwaysAllow
                )
                shown = (host, id, false, { reply(["opened": false]) }, { [weak self, weak alert] in
                    cancelled = true
                    guard let self, let alert else { return }
                    if let parent = alert.window.sheetParent {
                        parent.endSheet(alert.window, returnCode: .cancel)
                    } else if self.modalWindow() === alert.window {
                        self.abortModal()
                    }
                })
                present(alert, over: window) { response in
                    guard !cancelled else { return }
                    let isAlwaysAllow = response == .alertThirdButtonReturn && includesAlwaysAllow
                    guard response == .alertSecondButtonReturn || isAlwaysAllow else {
                        reply(["opened": false])
                        return
                    }
                    let opened = self.browse(plan.url)
                    if opened,
                       isAlwaysAllow,
                       plan.allowAlwaysAllow,
                       !TerminalURLPolicy.promptOnlySchemes.contains(scheme),
                       handlerName != TerminalURLRouter.unknownHandlerName {
                        self.persistTrustedScheme(scheme)
                    }
                    reply(["opened": opened])
                }
            case .copyPath(let path):
                let alert = NSAlert()
                shown = (host, id, false, { reply(["opened": false]) }, { [weak self, weak alert] in
                    cancelled = true
                    guard let self, let alert else { return }
                    if let parent = alert.window.sheetParent {
                        parent.endSheet(alert.window, returnCode: .cancel)
                    } else if self.modalWindow() === alert.window {
                        self.abortModal()
                    }
                })
                let filePath = path ?? plan.url.path
                let view = SessionManager.shared.view(for: plan.paneKey)
                let transfers = canTransferHost(host) && view != nil
                alert.messageText = "This is a file on \(host)"
                alert.informativeText = transfers
                    ? "\(filePath)\n\nPreview it or download a copy to this Mac."
                    : "\(filePath)\n\nFiles on a remote host are not opened on this Mac."
                alert.addButton(withTitle: "Copy Path")
                if transfers {
                    alert.addButton(withTitle: "Quick Look")
                    alert.addButton(withTitle: "Download")
                }
                alert.addButton(withTitle: "Cancel")
                present(alert, over: window) { response in
                    guard !cancelled else { return }
                    switch response {
                    case .alertFirstButtonReturn:
                        self.copyRemotePath(filePath)
                        reply(["opened": true])
                    case .alertSecondButtonReturn where transfers:
                        view?.previewRemote(.path(filePath), cwd: SessionManager.shared.panes[plan.paneKey]?.cwd)
                        reply(["opened": true])
                    case .alertThirdButtonReturn where transfers:
                        SessionManager.shared.downloadRemoteFile(filePath, from: plan.paneKey)
                        reply(["opened": true])
                    default:
                        reply(["opened": false])
                    }
                }
            default:
                reply(["opened": false])
            }
        default:
            reply(NSNull())
        }
    }

    /// The terminal window a question goes over: the key one when it is a terminal window (not
    /// the palette or another panel), else the current one; none when no terminal window is open.
    static func questionWindow(key: NSWindow? = NSApp.keyWindow,
                               current: NSWindow? = SessionManager.shared.currentController?.window) -> NSWindow? {
        if let key, key.windowController is TerminalWindowController { return key }
        if let current, current !== key, !(current is NSPanel) { return current }
        return nil
    }

    /// Shows `alert` as a sheet on `window`, or on its own without one.
    private func present(_ alert: NSAlert, over window: NSWindow?, done: @escaping (NSApplication.ModalResponse) -> Void) {
        if let presentAlert {
            presentAlert(alert, window, done)
            return
        }
        if let window, window.attachedSheet == nil {
            alert.beginSheetModal(for: window, completionHandler: done)
        } else {
            done(alert.runModal())
        }
    }
}

/// A plugin's question as the daemon's `ui.request` carries it (`UiRequest` in thurm-proto),
/// and the `ui.reply` that answers it.
struct UIQuestion {
    struct Item {
        let title: String
        let detail: String
        /// The plugin's own id for it, any JSON value.
        let id: Any
        /// Extra searchable text for filtering (not shown in the row).
        let searchText: String

        var combinedSearchText: String {
            [title, detail, searchText].filter { !$0.isEmpty }.joined(separator: " ")
        }
    }

    let id: UInt64
    /// toast, pick, input, confirm or open.
    let kind: String
    let title: String
    let pane: UInt64?
    let text: String
    let target: String
    let leaf: Bool
    let app: String?
    let placeholder: String
    let value: String
    let body: String
    let ok: String
    let cancel: String
    let items: [Item]
    let allowOther: Bool

    init?(_ req: [String: Any]) {
        guard let id = jsonUInt64(req["id"]) else { return nil }
        self.id = id
        kind = jsonString(req["kind"]) ?? ""
        title = jsonString(req["title"]) ?? ""
        pane = jsonUInt64(req["pane"])
        text = jsonString(req["text"]) ?? ""
        target = jsonString(req["target"]) ?? ""
        leaf = jsonBool(req["leaf"]) == true
        app = jsonString(req["app"]).flatMap { $0.isEmpty ? nil : $0 }
        placeholder = jsonString(req["placeholder"]) ?? ""
        value = jsonString(req["value"]) ?? ""
        body = jsonString(req["body"]) ?? ""
        ok = jsonString(req["ok"]).flatMap { $0.isEmpty ? nil : $0 } ?? "OK"
        cancel = jsonString(req["cancel"]).flatMap { $0.isEmpty ? nil : $0 } ?? "Cancel"
        allowOther = jsonBool(req["allow_other"]) == true
        items = (req["items"] as? [[String: Any]] ?? []).map {
            Item(title: jsonString($0["title"]) ?? "", detail: jsonString($0["detail"]) ?? "",
                 id: $0["id"] ?? NSNull(), searchText: jsonString($0["search_text"]) ?? "")
        }
    }

    static func reply(id: UInt64, _ result: Any) -> [String: Any] {
        ["id": id, "result": result]
    }

    static func replyError(id: UInt64, _ message: String) -> [String: Any] {
        ["id": id, "result": NSNull(), "error": message]
    }

    /// The `ui.reply` parameters answering with `result`: what `picked` gives, the text typed,
    /// true or false, or NSNull for no answer.
    func reply(_ result: Any) -> [String: Any] {
        Self.reply(id: id, result)
    }

    /// The `ui.reply` parameters answering with an error message.
    func replyError(_ message: String) -> [String: Any] {
        Self.replyError(id: id, message)
    }

    /// The answer for item `index` picked: its place and the plugin's id for it.
    func picked(_ index: Int) -> [String: Any] {
        ["index": index, "id": items[index].id]
    }

    /// The answer when `allow_other` is set and the user submitted typed text.
    func typed(_ text: String) -> [String: Any] {
        ["text": text]
    }
}
