import AppKit

extension SessionManager {
    /// Whether `pane` currently exists in any open tab or background workspace.
    func hasSessionPane(_ pane: PaneKey) -> Bool {
        if tab(for: pane) != nil { return true }
        return workspaces.contains { ws in
            !isShown(ws) && ws.hiddenTabs.contains { $0.panes.contains(pane) }
        }
    }

    /// Focuses an existing session pane from a `thurm://session` URL, or shows a concise notice
    /// without auto-connecting when the pane is missing or its remote host is offline/unconfigured.
    @discardableResult
    func openSessionLink(
        _ pane: PaneKey,
        toastTarget: TerminalView? = nil,
        toastHandler: ((String) -> Void)? = nil
    ) -> ExternalRoute.SessionLinkResolution {
        let hasPane = hasSessionPane(pane)
        let isConfigured = !pane.isRemote || config.remoteNames.contains(pane.host)
        let isConnected = isHostConnectedForTesting?(pane.host) ?? Core.shared.isConnected(pane.host)
        let resolution = ExternalRoute.resolveSession(
            pane,
            hasPane: hasPane,
            isHostConfigured: isConfigured,
            isHostConnected: isConnected
        )
        switch resolution {
        case .focus(let target):
            focusPane(target, activate: true)
        case .notFound(let message):
            if let toastHandler {
                toastHandler(message)
            } else if let view = toastTarget ?? preferredToastView() {
                view.showToast(message, duration: 3.5)
            } else {
                tlog("session link not found (\(pane)): \(message)")
            }
        }
        return resolution
    }

    /// Copies the canonical `thurm://session?...` URL for `pane` and shows a brief confirmation toast.
    @discardableResult
    func copySessionLink(
        for pane: PaneKey,
        toastIn view: TerminalView? = nil,
        pasteboardWriter: (String) -> Bool = { PasteboardCache.shared.writeString($0) },
        toastHandler: ((String) -> Void)? = nil
    ) -> String? {
        guard let url = ExternalRoute.sessionURL(for: pane) else { return nil }
        let text = url.absoluteString
        guard pasteboardWriter(text) else { return nil }
        if let toastHandler {
            toastHandler("Copied session link")
        } else {
            (view ?? preferredToastView())?.showToast("Copied session link", duration: 2.0)
        }
        return text
    }

    func preferredToastView() -> TerminalView? {
        if let current = currentController {
            if let focused = current.content.focusedView { return focused }
            if let any = current.content.views.values.first { return any }
        }
        for c in liveControllers {
            if let focused = c.content.focusedView { return focused }
            if let any = c.content.views.values.first { return any }
        }
        return nil
    }
}
