import AppKit

/// Injectable Core/Remotes boundary for session deep links (UID verification and remote
/// startup reconciliation state).
struct SessionLinkTransport: Sendable {
    var isConnected: @MainActor @Sendable (HostId) -> Bool
    var isConnecting: @MainActor @Sendable (HostId) -> Bool
    var hasPendingRetry: @MainActor @Sendable (HostId) -> Bool
    var supportsPaneUID: @MainActor @Sendable (HostId) -> Bool
    var connectionEpoch: @MainActor @Sendable (HostId) -> Int
    var remoteStatus: @MainActor @Sendable (HostId) -> RemoteStatus?
    var fetchPaneInfoAsync: @MainActor @Sendable (
        PaneKey,
        @escaping @MainActor @Sendable (PaneInfo?) -> Void
    ) -> Void

    init(
        isConnected: @escaping @MainActor @Sendable (HostId) -> Bool,
        isConnecting: @escaping @MainActor @Sendable (HostId) -> Bool,
        hasPendingRetry: @escaping @MainActor @Sendable (HostId) -> Bool = { _ in false },
        supportsPaneUID: @escaping @MainActor @Sendable (HostId) -> Bool,
        connectionEpoch: @escaping @MainActor @Sendable (HostId) -> Int,
        remoteStatus: @escaping @MainActor @Sendable (HostId) -> RemoteStatus?,
        fetchPaneInfoAsync: @escaping @MainActor @Sendable (
            PaneKey,
            @escaping @MainActor @Sendable (PaneInfo?) -> Void
        ) -> Void
    ) {
        self.isConnected = isConnected
        self.isConnecting = isConnecting
        self.hasPendingRetry = hasPendingRetry
        self.supportsPaneUID = supportsPaneUID
        self.connectionEpoch = connectionEpoch
        self.remoteStatus = remoteStatus
        self.fetchPaneInfoAsync = fetchPaneInfoAsync
    }

    static let live = SessionLinkTransport(
        isConnected: { Core.shared.isConnected($0) },
        isConnecting: { Core.shared.isConnecting($0) },
        hasPendingRetry: { Remotes.shared.connectRetries[$0] != nil },
        supportsPaneUID: { Core.shared.supportsPaneUID(host: $0) },
        connectionEpoch: { Core.shared.connectionEpoch(for: $0) },
        remoteStatus: { Remotes.shared.statuses[$0] },
        fetchPaneInfoAsync: { pane, completion in
            Core.shared.fetchPaneInfoAsync(pane, completion: completion)
        }
    )
}

/// Monotonic request token and initial pasteboard `changeCount` captured when Copy Session Link
/// starts so a delayed async `PaneInfo` reply never overwrites a newer copy.
struct SessionLinkCopyToken: Equatable, Sendable {
    let id: UInt64
    let initialChangeCount: Int
}

/// A UID-pinned remote `thurm://session` request held while its host finishes normal automatic
/// startup connection and initial pane reconciliation (`finishRemoteConnected`).
@MainActor
final class PendingRemoteSessionLink {
    let id = UUID()
    let target: SessionLinkTarget
    weak var toastTarget: TerminalView?
    let toastHandler: (@MainActor (TerminalView, String) -> Void)?
    let alertPresenter: (@MainActor (NSAlert) -> Void)?
    let onResolved: (@MainActor (ExternalRoute.SessionLinkResolution) -> Void)?
    var timeoutWorkItem: DispatchWorkItem?

    init(
        target: SessionLinkTarget,
        toastTarget: TerminalView?,
        toastHandler: (@MainActor (TerminalView, String) -> Void)?,
        alertPresenter: (@MainActor (NSAlert) -> Void)?,
        onResolved: (@MainActor (ExternalRoute.SessionLinkResolution) -> Void)?
    ) {
        self.target = target
        self.toastTarget = toastTarget
        self.toastHandler = toastHandler
        self.alertPresenter = alertPresenter
        self.onResolved = onResolved
    }
}

extension SessionManager {
    /// Remote supervisor phases that will not automatically finish connecting without user action.
    static let terminalRemoteReconciliationPhases: Set<String> = [
        "needs_attention",
        "not_installed",
        "upgrade_needed",
        "disabled",
        "stopped",
    ]

    /// Remote supervisor phases during which a non-direct supervisor (`ssh`, `tailnet`,
    /// `wireguard`, `iroh`) is actively connecting or running its own automatic retry timer.
    static let supervisorPendingRemoteReconciliationPhases: Set<String> = [
        "connecting",
        "reconnecting",
    ]

    /// Maximum queued cold-launch remote session links retained per host.
    static let maxPendingRemoteSessionLinksPerHost = 16

    /// Whether `pane` currently exists in any open tab or background workspace.
    func hasSessionPane(_ pane: PaneKey) -> Bool {
        if tab(for: pane) != nil { return true }
        return workspaces.contains { ws in
            !isShown(ws) && ws.hiddenTabs.contains { $0.panes.contains(pane) }
        }
    }

    private func isSessionHostConnected(_ host: HostId) -> Bool {
        isHostConnectedForTesting?(host) ?? sessionLinkTransport.isConnected(host)
    }

    /// Warning alert shown when a `thurm://session` link cannot be resolved and no visible,
    /// non-minimized terminal window exists to host a toast.
    static func makeSessionLinkNotFoundAlert(message: String) -> NSAlert {
        let alert = NSAlert()
        alert.alertStyle = .warning
        alert.messageText = message
        alert.informativeText = "The link points to a session that is not open in Thurm."
        alert.addButton(withTitle: "OK")
        return alert
    }

    /// Returns a visible, non-minimized terminal view suitable for showing a toast: prefers
    /// `preferred` when visible, then falls back to `TerminalWindowController.visibleToastHost()`.
    static func visibleToastView(preferred: TerminalView? = nil) -> TerminalView? {
        if let preferred,
           let window = preferred.window,
           window.isVisible,
           !window.isMiniaturized,
           !preferred.isHiddenOrHasHiddenAncestor {
            return preferred
        }
        return TerminalWindowController.visibleToastHost()
    }

    private func presentCopySessionLinkToast(
        _ message: String,
        in view: TerminalView?,
        duration: TimeInterval = 2.0,
        toastHandler: ((String) -> Void)?
    ) {
        if let toastHandler {
            toastHandler(message)
        } else {
            Self.visibleToastView(preferred: view)?.showToast(message, duration: duration)
        }
    }

    /// Whether a configured remote host is currently in automatic startup connection or initial
    /// `ListPanes` reconciliation (never initiated by opening a link).
    func isAwaitingRemoteReconciliation(for host: HostId) -> Bool {
        guard host != localHost, config.remoteNames.contains(host) else { return false }
        let status = sessionLinkTransport.remoteStatus(host)
        if let phase = status?.phase, Self.terminalRemoteReconciliationPhases.contains(phase) {
            return false
        }
        if reconcilingRemoteEpochs[host] != nil {
            return true
        }
        if startupPendingRemoteHosts.contains(host) {
            return true
        }
        if let status,
           status.transport != "direct",
           Self.supervisorPendingRemoteReconciliationPhases.contains(status.phase) {
            return true
        }
        return sessionLinkTransport.isConnecting(host) || sessionLinkTransport.hasPendingRetry(host)
    }

    /// Readiness-aware entry point for `thurm://session` links (used by `AppDelegate.openExternal`).
    /// Holds UID-pinned remote links while their configured host's normal automatic startup
    /// connection and initial pane reconciliation are still pending, verifies placed panes with
    /// missing cached UIDs against `PaneInfo` on a connected UID-capable host without mutating the
    /// live `panes` cache, and never initiates a connection from the link.
    @discardableResult
    func openSessionLinkWhenReady(
        _ target: SessionLinkTarget,
        toastTarget: TerminalView? = nil,
        toastHandler: (@MainActor (TerminalView, String) -> Void)? = nil,
        alertPresenter: (@MainActor (NSAlert) -> Void)? = nil,
        onResolved: (@MainActor (ExternalRoute.SessionLinkResolution) -> Void)? = nil
    ) -> ExternalRoute.SessionLinkResolution? {
        sessionLinkOpenToken &+= 1
        let openToken = sessionLinkOpenToken
        let pane = target.pane
        if pane.isRemote,
           let expectedUID = target.uid,
           !(hasSessionPane(pane) && panes[pane]?.uid == expectedUID),
           isAwaitingRemoteReconciliation(for: pane.host) {
            enqueuePendingRemoteSessionLink(
                target: target,
                toastTarget: toastTarget,
                toastHandler: toastHandler,
                alertPresenter: alertPresenter,
                onResolved: onResolved
            )
            return nil
        }
        if let expectedUID = target.uid,
           ExternalRoute.isValidSessionUID(expectedUID),
           hasSessionPane(pane),
           panes[pane]?.uid == nil,
           (!pane.isRemote || config.remoteNames.contains(pane.host)),
           isSessionHostConnected(pane.host),
           sessionLinkTransport.supportsPaneUID(pane.host) {
            let host = pane.host
            let epoch = sessionLinkTransport.connectionEpoch(host)
            sessionLinkTransport.fetchPaneInfoAsync(pane) { [weak self, weak toastTarget] info in
                guard let self else {
                    onResolved?(.notFound(message: "Session not found"))
                    return
                }
                guard self.sessionLinkOpenToken == openToken else {
                    return
                }
                let verifiedLiveUID: String?
                if let cachedUID = self.panes[pane]?.uid {
                    verifiedLiveUID = cachedUID
                } else if self.sessionLinkTransport.connectionEpoch(host) == epoch,
                          self.isSessionHostConnected(host),
                          (!pane.isRemote || self.config.remoteNames.contains(host)),
                          self.hasSessionPane(pane),
                          let info,
                          info.key == pane,
                          let fetchedUID = info.uid,
                          ExternalRoute.isValidSessionUID(fetchedUID),
                          fetchedUID == expectedUID {
                    verifiedLiveUID = fetchedUID
                } else {
                    verifiedLiveUID = nil
                }
                let resolution = self.resolveAndApplySessionLink(
                    target,
                    liveUID: verifiedLiveUID,
                    toastTarget: toastTarget,
                    toastHandler: toastHandler,
                    alertPresenter: alertPresenter
                )
                onResolved?(resolution)
            }
            return nil
        }
        let resolution = openSessionLink(
            target,
            toastTarget: toastTarget,
            toastHandler: toastHandler,
            alertPresenter: alertPresenter
        )
        onResolved?(resolution)
        return resolution
    }

    private func enqueuePendingRemoteSessionLink(
        target: SessionLinkTarget,
        toastTarget: TerminalView?,
        toastHandler: (@MainActor (TerminalView, String) -> Void)?,
        alertPresenter: (@MainActor (NSAlert) -> Void)?,
        onResolved: (@MainActor (ExternalRoute.SessionLinkResolution) -> Void)?
    ) {
        let host = target.pane.host
        let entry = PendingRemoteSessionLink(
            target: target,
            toastTarget: toastTarget,
            toastHandler: toastHandler,
            alertPresenter: alertPresenter,
            onResolved: onResolved
        )
        let entryID = entry.id
        let timeout = max(0.01, sessionLinkReconciliationTimeout)
        let work = DispatchWorkItem { [weak self] in
            MainActor.assumeIsolated {
                self?.expirePendingRemoteSessionLink(host: host, id: entryID)
            }
        }
        entry.timeoutWorkItem = work
        var queue = pendingRemoteSessionLinks[host] ?? []
        if queue.count >= Self.maxPendingRemoteSessionLinksPerHost {
            let dropped = queue.removeFirst()
            dropped.timeoutWorkItem?.cancel()
        }
        queue.append(entry)
        pendingRemoteSessionLinks[host] = queue
        DispatchQueue.main.asyncAfter(deadline: .now() + timeout, execute: work)
    }

    private func expirePendingRemoteSessionLink(host: HostId, id: UUID) {
        guard var queue = pendingRemoteSessionLinks[host],
              let idx = queue.firstIndex(where: { $0.id == id })
        else { return }
        let entry = queue.remove(at: idx)
        if queue.isEmpty {
            pendingRemoteSessionLinks.removeValue(forKey: host)
            startupPendingRemoteHosts.remove(host)
        } else {
            pendingRemoteSessionLinks[host] = queue
        }
        resolvePendingRemoteSessionLink(entry)
    }

    /// Applies an initial remote pane snapshot to `panes` and marks remote reconciliation complete
    /// for `host`, draining any queued UID-pinned cold-launch links for `host`.
    func applyRemotePaneSnapshotForSessionLinks(_ infos: [PaneInfo], host: HostId, epoch: Int? = nil) {
        for info in infos {
            if panes[info.key] == nil { panes[info.key] = info }
            paneInfoUpdated(info)
        }
        noteRemoteReconciliationCompleted(host, epoch: epoch)
    }

    /// Marks initial pane reconciliation complete for `host` and drains any queued session links.
    func noteRemoteReconciliationCompleted(_ host: HostId, epoch: Int? = nil) {
        startupPendingRemoteHosts.remove(host)
        if let epoch {
            if reconcilingRemoteEpochs[host] == epoch {
                reconcilingRemoteEpochs.removeValue(forKey: host)
            }
        } else {
            reconcilingRemoteEpochs.removeValue(forKey: host)
        }
        drainPendingRemoteSessionLinks(for: host)
    }

    /// Marks automatic reconciliation failed/terminated for `host` and drains any queued session
    /// links immediately so the user gets failure feedback without waiting for the timeout.
    func noteRemoteReconciliationFailed(_ host: HostId) {
        startupPendingRemoteHosts.remove(host)
        reconcilingRemoteEpochs.removeValue(forKey: host)
        drainPendingRemoteSessionLinks(for: host)
    }

    /// Cancels all pending remote session link timers and clears the queue (used in tests/teardown).
    func clearPendingRemoteSessionLinks() {
        for queue in pendingRemoteSessionLinks.values {
            for entry in queue {
                entry.timeoutWorkItem?.cancel()
            }
        }
        pendingRemoteSessionLinks.removeAll()
        startupPendingRemoteHosts.removeAll()
        reconcilingRemoteEpochs.removeAll()
    }

    private func drainPendingRemoteSessionLinks(for host: HostId) {
        guard let queue = pendingRemoteSessionLinks.removeValue(forKey: host) else { return }
        for entry in queue {
            entry.timeoutWorkItem?.cancel()
            resolvePendingRemoteSessionLink(entry)
        }
    }

    private func resolvePendingRemoteSessionLink(_ entry: PendingRemoteSessionLink) {
        let resolution = openSessionLink(
            entry.target,
            toastTarget: entry.toastTarget,
            toastHandler: entry.toastHandler,
            alertPresenter: entry.alertPresenter
        )
        entry.onResolved?(resolution)
    }

    /// Focuses an existing session pane from a `thurm://session` URL, or shows a concise notice
    /// without auto-connecting or opening a shell when the pane is missing, its identity does not
    /// match, or its remote host is offline/unconfigured.
    @discardableResult
    func openSessionLink(
        _ target: SessionLinkTarget,
        toastTarget: TerminalView? = nil,
        toastHandler: (@MainActor (TerminalView, String) -> Void)? = nil,
        alertPresenter: (@MainActor (NSAlert) -> Void)? = nil
    ) -> ExternalRoute.SessionLinkResolution {
        resolveAndApplySessionLink(
            target,
            liveUID: panes[target.pane]?.uid,
            toastTarget: toastTarget,
            toastHandler: toastHandler,
            alertPresenter: alertPresenter
        )
    }

    @discardableResult
    private func resolveAndApplySessionLink(
        _ target: SessionLinkTarget,
        liveUID: String?,
        toastTarget: TerminalView?,
        toastHandler: (@MainActor (TerminalView, String) -> Void)?,
        alertPresenter: (@MainActor (NSAlert) -> Void)?
    ) -> ExternalRoute.SessionLinkResolution {
        let pane = target.pane
        let hasPane = hasSessionPane(pane)
        let isConfigured = !pane.isRemote || config.remoteNames.contains(pane.host)
        let isConnected = isSessionHostConnected(pane.host)
        let resolution = ExternalRoute.resolveSession(
            target,
            hasPane: hasPane,
            liveUID: liveUID,
            isHostConfigured: isConfigured,
            isHostConnected: isConnected
        )
        switch resolution {
        case .focus(let resolved):
            focusPane(resolved, activate: true)
        case .notFound(let message):
            if let host = Self.visibleToastView(preferred: toastTarget) {
                if let toastHandler {
                    toastHandler(host, message)
                } else {
                    host.showToast(message, duration: 3.5)
                }
            } else {
                tlog("session link not found (\(pane)): \(message)")
                let alert = Self.makeSessionLinkNotFoundAlert(message: message)
                if let alertPresenter {
                    alertPresenter(alert)
                } else {
                    NSApp.activate(ignoringOtherApps: true)
                    alert.runModal()
                }
            }
        }
        return resolution
    }

    /// Convenience overload for opening a `PaneKey` directly without a `uid` pin.
    @discardableResult
    func openSessionLink(
        _ pane: PaneKey,
        uid: String? = nil,
        toastTarget: TerminalView? = nil,
        toastHandler: (@MainActor (TerminalView, String) -> Void)? = nil,
        alertPresenter: (@MainActor (NSAlert) -> Void)? = nil
    ) -> ExternalRoute.SessionLinkResolution {
        openSessionLink(
            SessionLinkTarget(pane, uid: uid),
            toastTarget: toastTarget,
            toastHandler: toastHandler,
            alertPresenter: alertPresenter
        )
    }

    func beginSessionLinkCopy(changeCount: Int) -> SessionLinkCopyToken {
        sessionLinkCopyToken &+= 1
        return SessionLinkCopyToken(id: sessionLinkCopyToken, initialChangeCount: changeCount)
    }

    func isSessionLinkCopyCurrent(_ token: SessionLinkCopyToken, currentChangeCount: Int) -> Bool {
        sessionLinkCopyToken == token.id && currentChangeCount == token.initialChangeCount
    }

    /// Copies the canonical UID-pinned `thurm://session?...` URL for `pane` and shows a brief
    /// confirmation toast. Never silently falls back to an unpinned URL: if the pane's non-reused
    /// `uid` is not yet cached, fetches current `PaneInfo` asynchronously on an identity-capable
    /// connection (guarded by connection epoch, copy request token, and pasteboard changeCount)
    /// or shows an explicit unavailable notice when the daemon does not support `CAP_PANE_UID`
    /// or identity cannot be verified.
    @discardableResult
    func copySessionLink(
        for pane: PaneKey,
        uid: String? = nil,
        toastIn view: TerminalView? = nil,
        pasteboard: NSPasteboard = .general,
        pasteboardChangeCount: (@MainActor () -> Int)? = nil,
        pasteboardWriter: (@MainActor (String) -> Bool)? = nil,
        toastHandler: (@MainActor (String) -> Void)? = nil,
        completion: (@MainActor (String?) -> Void)? = nil
    ) -> String? {
        guard pane.id > 0, ExternalRoute.isValidSessionHost(pane.host) else {
            completion?(nil)
            return nil
        }

        let pasteboardName = pasteboard.name
        let readChangeCount: @MainActor () -> Int = pasteboardChangeCount ?? {
            NSPasteboard(name: pasteboardName).changeCount
        }
        let writePasteboard: @MainActor (String) -> Bool = pasteboardWriter ?? { text in
            PasteboardCache.shared.writeString(text, to: NSPasteboard(name: pasteboardName))
        }
        let copyToken = beginSessionLinkCopy(changeCount: readChangeCount())

        if let explicitUID = uid {
            guard ExternalRoute.isValidSessionUID(explicitUID),
                  let url = ExternalRoute.sessionURL(for: pane, uid: explicitUID)
            else {
                presentCopySessionLinkToast(
                    "Session link unavailable — could not verify session identity",
                    in: view,
                    duration: 3.5,
                    toastHandler: toastHandler
                )
                completion?(nil)
                return nil
            }
            return publishVerifiedSessionLink(
                url.absoluteString,
                in: view,
                pasteboardWriter: writePasteboard,
                toastHandler: toastHandler,
                completion: completion
            )
        }

        if let cachedUID = panes[pane]?.uid,
           ExternalRoute.isValidSessionUID(cachedUID),
           let url = ExternalRoute.sessionURL(for: pane, uid: cachedUID) {
            return publishVerifiedSessionLink(
                url.absoluteString,
                in: view,
                pasteboardWriter: writePasteboard,
                toastHandler: toastHandler,
                completion: completion
            )
        }

        let host = pane.host
        guard isSessionHostConnected(host) else {
            presentCopySessionLinkToast(
                "Session link unavailable — host is not connected",
                in: view,
                duration: 3.5,
                toastHandler: toastHandler
            )
            completion?(nil)
            return nil
        }

        guard sessionLinkTransport.supportsPaneUID(host) else {
            presentCopySessionLinkToast(
                "Session link unavailable — update daemon to copy verified links",
                in: view,
                duration: 3.5,
                toastHandler: toastHandler
            )
            completion?(nil)
            return nil
        }

        let epoch = sessionLinkTransport.connectionEpoch(host)
        sessionLinkTransport.fetchPaneInfoAsync(pane) { [weak self, weak view] info in
            guard let self else {
                completion?(nil)
                return
            }
            guard self.isSessionLinkCopyCurrent(copyToken, currentChangeCount: readChangeCount()) else {
                completion?(nil)
                return
            }
            guard self.sessionLinkTransport.connectionEpoch(host) == epoch,
                  self.isSessionHostConnected(host),
                  let info,
                  info.key == pane,
                  let verifiedUID = info.uid,
                  ExternalRoute.isValidSessionUID(verifiedUID),
                  let url = ExternalRoute.sessionURL(for: pane, uid: verifiedUID)
            else {
                self.presentCopySessionLinkToast(
                    "Session link unavailable — could not verify session identity",
                    in: view,
                    duration: 3.5,
                    toastHandler: toastHandler
                )
                completion?(nil)
                return
            }
            _ = self.publishVerifiedSessionLink(
                url.absoluteString,
                in: view,
                pasteboardWriter: writePasteboard,
                toastHandler: toastHandler,
                completion: completion
            )
        }
        return nil
    }

    @discardableResult
    private func publishVerifiedSessionLink(
        _ text: String,
        in view: TerminalView?,
        pasteboardWriter: @MainActor (String) -> Bool,
        toastHandler: (@MainActor (String) -> Void)?,
        completion: (@MainActor (String?) -> Void)?
    ) -> String? {
        guard pasteboardWriter(text) else {
            completion?(nil)
            return nil
        }
        presentCopySessionLinkToast("Copied session link", in: view, duration: 2.0, toastHandler: toastHandler)
        completion?(text)
        return text
    }
}
