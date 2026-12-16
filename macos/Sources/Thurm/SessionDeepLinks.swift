import AppKit

extension SessionManager {
    /// Whether `pane` currently exists in any open tab or background workspace.
    func hasSessionPane(_ pane: PaneKey) -> Bool {
        if tab(for: pane) != nil { return true }
        return workspaces.contains { ws in
            !isShown(ws) && ws.hiddenTabs.contains { $0.panes.contains(pane) }
        }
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

    /// Focuses an existing session pane from a `thurm://session` URL, or shows a concise notice
    /// without auto-connecting or opening a shell when the pane is missing, its identity does not
    /// match, or its remote host is offline/unconfigured.
    @discardableResult
    func openSessionLink(
        _ target: SessionLinkTarget,
        toastTarget: TerminalView? = nil,
        toastHandler: ((TerminalView, String) -> Void)? = nil,
        alertPresenter: ((NSAlert) -> Void)? = nil
    ) -> ExternalRoute.SessionLinkResolution {
        let pane = target.pane
        let hasPane = hasSessionPane(pane)
        let liveUID = panes[pane]?.uid
        let isConfigured = !pane.isRemote || config.remoteNames.contains(pane.host)
        let isConnected = isHostConnectedForTesting?(pane.host) ?? Core.shared.isConnected(pane.host)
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
        toastHandler: ((TerminalView, String) -> Void)? = nil,
        alertPresenter: ((NSAlert) -> Void)? = nil
    ) -> ExternalRoute.SessionLinkResolution {
        openSessionLink(
            SessionLinkTarget(pane, uid: uid),
            toastTarget: toastTarget,
            toastHandler: toastHandler,
            alertPresenter: alertPresenter
        )
    }

    /// Copies the canonical `thurm://session?...` URL for `pane` (including its non-reused `uid`
    /// when known) and shows a brief confirmation toast when a terminal view is visible.
    @discardableResult
    func copySessionLink(
        for pane: PaneKey,
        uid: String? = nil,
        toastIn view: TerminalView? = nil,
        pasteboardWriter: (String) -> Bool = { PasteboardCache.shared.writeString($0) },
        toastHandler: ((String) -> Void)? = nil
    ) -> String? {
        let resolvedUID = uid ?? panes[pane]?.uid
        guard let url = ExternalRoute.sessionURL(for: pane, uid: resolvedUID) else { return nil }
        let text = url.absoluteString
        guard pasteboardWriter(text) else { return nil }
        if let toastHandler {
            toastHandler("Copied session link")
        } else {
            Self.visibleToastView(preferred: view)?.showToast("Copied session link", duration: 2.0)
        }
        return text
    }
}
