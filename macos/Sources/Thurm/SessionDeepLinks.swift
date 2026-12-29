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
    let openToken: UInt64
    let target: SessionLinkTarget
    weak var toastTarget: TerminalView?
    let toastHandler: (@MainActor (TerminalView, String) -> Void)?
    let alertPresenter: (@MainActor (NSAlert) -> Void)?
    let onResolved: (@MainActor (ExternalRoute.SessionLinkResolution) -> Void)?
    var timeoutWorkItem: DispatchWorkItem?

    init(
        openToken: UInt64,
        target: SessionLinkTarget,
        toastTarget: TerminalView?,
        toastHandler: (@MainActor (TerminalView, String) -> Void)?,
        alertPresenter: (@MainActor (NSAlert) -> Void)?,
        onResolved: (@MainActor (ExternalRoute.SessionLinkResolution) -> Void)?
    ) {
        self.openToken = openToken
        self.target = target
        self.toastTarget = toastTarget
        self.toastHandler = toastHandler
        self.alertPresenter = alertPresenter
        self.onResolved = onResolved
    }
}

extension SessionManager {
    /// Seeds initial startup reconciliation readiness from enabled `[[remote]]` entries only,
    /// leaving disabled Direct hosts out of the wait set while keeping them in `config.remoteNames`.
    func seedStartupPendingRemoteHosts(from cfg: AppConfig) {
        startupPendingRemoteHosts = Set(cfg.enabledRemoteNames)
    }

    /// Whether `status` represents a supervisor state that will NOT automatically finish
    /// connecting on its own. Non-direct supervisors (`ssh`, `tailnet`, `wireguard`, `iroh`)
    /// schedule automatic retries after `not_installed` and `upgrade_needed` (setting `retry_at`
    /// in a follow-up status update), so those phases are retryable rather than terminal.
    static func isTerminalRemoteReconciliationStatus(_ status: RemoteStatus) -> Bool {
        switch status.phase {
        case "disabled", "stopped", "needs_attention":
            return true
        case "not_installed", "upgrade_needed":
            return status.transport == "direct"
        default:
            return false
        }
    }

    /// Whether `status` represents a non-direct supervisor actively connecting or retrying on its
    /// own timer (`connecting`, `reconnecting`, `not_installed`, `upgrade_needed`).
    static func isPendingSupervisorReconciliationStatus(_ status: RemoteStatus) -> Bool {
        guard status.transport != "direct" else { return false }
        switch status.phase {
        case "connecting", "reconnecting", "not_installed", "upgrade_needed":
            return true
        default:
            return false
        }
    }

    /// Maximum queued cold-launch remote session links retained per host.
    static let maxPendingRemoteSessionLinksPerHost = 16

    /// Whether `pane` currently exists in any open tab or background workspace.
    func hasSessionPane(_ pane: PaneKey) -> Bool {
        if tab(for: pane) != nil { return true }
        return workspaces.contains { ws in
            !isShown(ws) && ws.hiddenTabs.contains { $0.panes.contains(pane) }
        }
    }

    func isSessionHostConnected(_ host: HostId) -> Bool {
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

    /// Warning alert shown when Copy Session Link fails and no visible terminal view can host a
    /// toast (e.g. a chat-only window with its terminal drawer closed).
    static func makeCopySessionLinkFailureAlert(message: String) -> NSAlert {
        let alert = NSAlert()
        alert.alertStyle = .warning
        alert.messageText = "Could not copy session link"
        alert.informativeText = message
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

    private func visibleCopyNoticeWindow(preferred: TerminalView? = nil) -> NSWindow? {
        if let window = preferred?.window, window.isVisible, !window.isMiniaturized {
            return window
        }
        if let window = currentController?.window, window.isVisible, !window.isMiniaturized {
            return window
        }
        if let window = NSApp.keyWindow, window.isVisible, !window.isMiniaturized {
            return window
        }
        if let window = NSApp.mainWindow, window.isVisible, !window.isMiniaturized {
            return window
        }
        return liveControllers.compactMap(\.window).first { $0.isVisible && !$0.isMiniaturized }
    }

    static let windowToastAccessibilityIdentifier = "thurm.sessionLinkWindowToast"

    /// Displays a transient, nonmodal toast pill inside `window.contentView` when a copy succeeds
    /// without a visible `TerminalView` host (for example a chat-only window with its terminal
    /// drawer closed).
    @MainActor
    static func showTransientWindowToast(
        _ message: String,
        in window: NSWindow,
        duration: TimeInterval = 2.0
    ) {
        guard let contentView = window.contentView else { return }
        for existing in contentView.subviews where existing.identifier?.rawValue == windowToastAccessibilityIdentifier {
            existing.removeFromSuperview()
        }
        let label = NSTextField(labelWithString: message)
        label.font = NSFont.systemFont(ofSize: 11, weight: .medium)
        let chrome = SessionManager.shared.config.chrome
        label.textColor = chrome.contentPrimary
        label.sizeToFit()
        let height = label.frame.height + 8
        let width = label.frame.width + 20
        let box = NSView(frame: NSRect(
            x: max(12, ((contentView.bounds.width - width) / 2).rounded()),
            y: 20,
            width: width,
            height: height
        ))
        box.identifier = NSUserInterfaceItemIdentifier(windowToastAccessibilityIdentifier)
        box.setAccessibilityIdentifier(windowToastAccessibilityIdentifier)
        box.setAccessibilityLabel(message)
        box.autoresizingMask = [.minXMargin, .maxXMargin, .maxYMargin]
        box.wantsLayer = true
        box.layer?.backgroundColor = chrome.surfaceRaised.withAlphaComponent(0.92).cgColor
        box.layer?.cornerRadius = ChromeRadius.control
        label.frame.origin = NSPoint(x: 10, y: (height - label.frame.height) / 2)
        box.addSubview(label)
        box.alphaValue = 1
        contentView.addSubview(box)
        NSAccessibility.post(
            element: window,
            notification: .announcementRequested,
            userInfo: [
                .announcement: message,
                .priority: NSAccessibilityPriorityLevel.high.rawValue,
            ]
        )
        Task { @MainActor [weak box] in
            let nanos = UInt64(max(0.1, duration) * 1_000_000_000)
            try? await Task.sleep(nanoseconds: nanos)
            guard let box, box.superview != nil else { return }
            NSAnimationContext.runAnimationGroup({ ctx in
                ctx.duration = Motion.duration(Motion.fast)
                ctx.timingFunction = Motion.timingFunction
                box.animator().alphaValue = 0
            }, completionHandler: {
                Task { @MainActor [weak box] in
                    box?.removeFromSuperview()
                }
            })
        }
    }

    private func presentCopySessionLinkToast(
        _ message: String,
        in view: TerminalView?,
        duration: TimeInterval = 2.0,
        isFailure: Bool = false,
        toastHandler: ((String) -> Void)?,
        alertPresenter: (@MainActor (NSAlert, NSWindow?) -> Void)? = nil
    ) {
        if let toastHandler {
            toastHandler(message)
        } else if let host = Self.visibleToastView(preferred: view) {
            host.showToast(message, duration: duration)
        } else if isFailure {
            tlog("copy session link failed: \(message)")
            let alert = Self.makeCopySessionLinkFailureAlert(message: message)
            let targetWindow = visibleCopyNoticeWindow(preferred: view)
            if let alertPresenter {
                alertPresenter(alert, targetWindow)
            } else if let targetWindow {
                alert.beginSheetModal(for: targetWindow)
            } else {
                NSApp.activate(ignoringOtherApps: true)
                alert.runModal()
            }
        } else if let targetWindow = visibleCopyNoticeWindow(preferred: view) {
            Self.showTransientWindowToast(message, in: targetWindow, duration: duration)
        }
    }

    /// Whether a configured remote host is currently in automatic startup connection or initial
    /// `ListPanes` reconciliation (never initiated by opening a link).
    func isAwaitingRemoteReconciliation(for host: HostId) -> Bool {
        guard host != localHost, config.remoteNames.contains(host) else { return false }
        let status = sessionLinkTransport.remoteStatus(host)
        if let status, Self.isTerminalRemoteReconciliationStatus(status) {
            return false
        }
        if reconcilingRemoteEpochs[host] != nil {
            return true
        }
        if startupPendingRemoteHosts.contains(host) {
            return true
        }
        if let status, Self.isPendingSupervisorReconciliationStatus(status) {
            return true
        }
        return sessionLinkTransport.isConnecting(host) || sessionLinkTransport.hasPendingRetry(host)
    }

    /// Returns the cached UID for `pane` only when it belongs to a live, reconciled connection.
    /// For remote panes, cached metadata from a prior connection is never trusted while the host
    /// is unconfigured, disconnected, or still reconciling its current connection snapshot.
    private func liveSessionUID(for pane: PaneKey) -> String? {
        if pane.isRemote {
            let host = pane.host
            guard config.remoteNames.contains(host),
                  isSessionHostConnected(host),
                  reconcilingRemoteEpochs[host] == nil,
                  !startupPendingRemoteHosts.contains(host)
            else {
                return nil
            }
        }
        return panes[pane]?.uid
    }

    /// Readiness-aware entry point for `thurm://session` links (used by `AppDelegate.openExternal`).
    /// Holds UID-pinned remote links while their configured host's normal automatic startup
    /// connection and initial pane reconciliation are still pending, verifies placed panes with
    /// missing cached UIDs against `PaneInfo` on a connected UID-capable host without mutating the
    /// live `panes` cache, and never initiates a connection from the link.
    /// Resolves an explicitly configured session-link host alias (`[[remote]].aliases`) to its
    /// canonical macOS remote name before readiness, pane, and UID verification. Never guesses a
    /// match by rewriting spaces or case.
    func resolvingSessionLinkAlias(_ target: SessionLinkTarget) -> SessionLinkTarget {
        guard target.pane.isRemote,
              !config.remoteNames.contains(target.pane.host),
              let canonical = config.remoteSessionLinkAliases[target.pane.host],
              config.remoteNames.contains(canonical) else {
            return target
        }
        return SessionLinkTarget(PaneKey(canonical, target.pane.id), uid: target.uid)
    }

    @discardableResult
    func openSessionLinkWhenReady(
        _ rawTarget: SessionLinkTarget,
        toastTarget: TerminalView? = nil,
        toastHandler: (@MainActor (TerminalView, String) -> Void)? = nil,
        alertPresenter: (@MainActor (NSAlert) -> Void)? = nil,
        onResolved: (@MainActor (ExternalRoute.SessionLinkResolution) -> Void)? = nil
    ) -> ExternalRoute.SessionLinkResolution? {
        sessionLinkOpenToken &+= 1
        let openToken = sessionLinkOpenToken
        let target = resolvingSessionLinkAlias(rawTarget)
        let pane = target.pane
        if pane.isRemote,
           target.uid != nil,
           isAwaitingRemoteReconciliation(for: pane.host) {
            enqueuePendingRemoteSessionLink(
                openToken: openToken,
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
           liveSessionUID(for: pane) == nil,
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
                if pane.isRemote && self.isAwaitingRemoteReconciliation(for: host) {
                    self.enqueuePendingRemoteSessionLink(
                        openToken: openToken,
                        target: target,
                        toastTarget: toastTarget,
                        toastHandler: toastHandler,
                        alertPresenter: alertPresenter,
                        onResolved: onResolved
                    )
                    return
                }
                let verifiedLiveUID: String?
                if let cachedUID = self.liveSessionUID(for: pane) {
                    verifiedLiveUID = cachedUID
                } else if self.sessionLinkTransport.connectionEpoch(host) == epoch,
                          self.isSessionHostConnected(host),
                          (!pane.isRemote || (self.config.remoteNames.contains(host)
                                              && self.reconcilingRemoteEpochs[host] == nil
                                              && !self.startupPendingRemoteHosts.contains(host))),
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
        openToken: UInt64,
        target: SessionLinkTarget,
        toastTarget: TerminalView?,
        toastHandler: (@MainActor (TerminalView, String) -> Void)?,
        alertPresenter: (@MainActor (NSAlert) -> Void)?,
        onResolved: (@MainActor (ExternalRoute.SessionLinkResolution) -> Void)?
    ) {
        let host = target.pane.host
        let entry = PendingRemoteSessionLink(
            openToken: openToken,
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
        guard sessionLinkOpenToken == entry.openToken else {
            return
        }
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
            liveUID: liveSessionUID(for: target.pane),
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
        alertPresenter: (@MainActor (NSAlert, NSWindow?) -> Void)? = nil,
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
                    isFailure: true,
                    toastHandler: toastHandler,
                    alertPresenter: alertPresenter
                )
                completion?(nil)
                return nil
            }
            return publishVerifiedSessionLink(
                url.absoluteString,
                in: view,
                pasteboardWriter: writePasteboard,
                toastHandler: toastHandler,
                alertPresenter: alertPresenter,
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
                alertPresenter: alertPresenter,
                completion: completion
            )
        }

        let host = pane.host
        guard isSessionHostConnected(host) else {
            presentCopySessionLinkToast(
                "Session link unavailable — host is not connected",
                in: view,
                duration: 3.5,
                isFailure: true,
                toastHandler: toastHandler,
                alertPresenter: alertPresenter
            )
            completion?(nil)
            return nil
        }

        guard sessionLinkTransport.supportsPaneUID(host) else {
            presentCopySessionLinkToast(
                "Session link unavailable — update daemon to copy verified links",
                in: view,
                duration: 3.5,
                isFailure: true,
                toastHandler: toastHandler,
                alertPresenter: alertPresenter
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
                    isFailure: true,
                    toastHandler: toastHandler,
                    alertPresenter: alertPresenter
                )
                completion?(nil)
                return
            }
            _ = self.publishVerifiedSessionLink(
                url.absoluteString,
                in: view,
                pasteboardWriter: writePasteboard,
                toastHandler: toastHandler,
                alertPresenter: alertPresenter,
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
        alertPresenter: (@MainActor (NSAlert, NSWindow?) -> Void)?,
        completion: (@MainActor (String?) -> Void)?
    ) -> String? {
        guard pasteboardWriter(text) else {
            presentCopySessionLinkToast(
                "Could not copy session link to the clipboard",
                in: view,
                duration: 3.5,
                isFailure: true,
                toastHandler: toastHandler,
                alertPresenter: alertPresenter
            )
            completion?(nil)
            return nil
        }
        presentCopySessionLinkToast(
            "Copied session link",
            in: view,
            duration: 2.0,
            isFailure: false,
            toastHandler: toastHandler,
            alertPresenter: alertPresenter
        )
        completion?(text)
        return text
    }
}
