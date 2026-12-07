import Foundation
import CoreGraphics

/// Pure backoff, font-size, grid-size, and window-frame clamping policies for `SessionManager`.
enum SessionReconnectPolicy {
    static func shouldKillPanesOnTermination(quitTerminates: Bool, isRelaunchingForUpdate: Bool) -> Bool {
        quitTerminates && !isRelaunchingForUpdate
    }

    static func reconnectDelay(attempt: Int) -> TimeInterval {
        min(5.0, 0.25 * pow(2.0, Double(max(0, attempt))))
    }

    static func restoreRetryDelay(failureCount: Int) -> TimeInterval? {
        guard failureCount >= 0, failureCount < 5 else { return nil }
        return 0.25 * Double(1 << failureCount)
    }

    static func nextFontSize(current: CGFloat, delta: CGFloat) -> CGFloat {
        max(6, min(72, current + delta))
    }

    static func clampedPaneSize(cols: Int, rows: Int) -> (cols: Int, rows: Int) {
        (max(2, min(1000, cols)), max(1, min(1000, rows)))
    }

    static func clampedGridSize(
        points: CGSize,
        scale: CGFloat,
        paddingX: CGFloat,
        paddingY: CGFloat,
        cellWidth: Int,
        cellHeight: Int,
        fallbackCols: Int,
        fallbackRows: Int
    ) -> (cols: Int, rows: Int) {
        guard points.width > 0, points.height > 0, scale > 0, cellWidth > 0, cellHeight > 0 else {
            return (fallbackCols, fallbackRows)
        }
        let w = points.width * scale - 2 * (paddingX * scale).rounded()
        let h = points.height * scale - 2 * (paddingY * scale).rounded()
        return (max(2, Int(w / CGFloat(cellWidth))), max(1, Int(h / CGFloat(cellHeight))))
    }

    static func splitChildGridSize(cols: Int, rows: Int, direction: SplitDirName) -> (cols: Int, rows: Int) {
        switch direction {
        case .right, .left:
            return (max(2, cols / 2), max(1, rows))
        case .down, .up:
            return (max(2, cols), max(1, rows / 2))
        }
    }

    /// Computes the frame for a torn-off window: centered horizontally on `dropPoint` (with its
    /// top edge near `dropPoint.y`) when provided, or cascaded from `sourceFrame` otherwise, and
    /// clamped onto the visible screen area.
    static func tornOffWindowFrame(
        size: CGSize,
        dropPoint: CGPoint?,
        sourceFrame: CGRect?,
        screens: [CGRect],
        preferredScreen: CGRect?
    ) -> CGRect {
        let width = max(240, size.width)
        let height = max(140, size.height)
        let rawOrigin: CGPoint
        if let dropPoint {
            rawOrigin = CGPoint(x: dropPoint.x - width / 2, y: dropPoint.y - height + 16)
        } else if let sourceFrame {
            rawOrigin = CGPoint(x: sourceFrame.minX + 26, y: sourceFrame.maxY - 26 - height)
        } else if let screen = preferredScreen ?? screens.first {
            rawOrigin = CGPoint(x: screen.midX - width / 2, y: screen.midY - height / 2)
        } else {
            rawOrigin = CGPoint(x: 120, y: 120)
        }
        let candidate = CGRect(x: rawOrigin.x, y: rawOrigin.y, width: width, height: height)
        guard let screen = screens.first(where: { $0.contains(dropPoint ?? CGPoint(x: candidate.midX, y: candidate.midY)) })
            ?? screens.first(where: { $0.intersects(candidate) })
            ?? preferredScreen
            ?? screens.first
        else { return candidate }
        let clampedW = min(candidate.width, screen.width)
        let clampedH = min(candidate.height, screen.height)
        let x = min(max(candidate.minX, screen.minX), screen.maxX - clampedW)
        let y = min(max(candidate.minY, screen.minY), screen.maxY - clampedH)
        return CGRect(x: x, y: y, width: clampedW, height: clampedH)
    }

    /// Keeps restored windows on a connected screen.
    static func clampWindowFrame(_ frame: CGRect, to screens: [CGRect], preferredScreen: CGRect?) -> CGRect {
        if screens.contains(where: { $0.intersects(frame) }) { return frame }
        guard let vf = preferredScreen ?? screens.first else { return frame }
        let w = min(frame.width, vf.width)
        let h = min(frame.height, vf.height)
        return CGRect(x: vf.midX - w / 2, y: vf.midY - h / 2, width: w, height: h)
    }
}

/// Pure connection + Hello handshake state machine for `SessionManager`.
enum SessionHelloCoordinator {
    static func performConnectAndHello(
        buildId: String,
        protocolVersion: UInt32,
        connect: () -> Bool,
        lastError: () -> String?,
        sendHello: (UInt32) -> Any?,
        disconnect: () -> Void,
        upgradeInPlace: () -> Bool,
        helloRefused: (String) -> Bool,
        setLocalDaemonBuild: (String?) -> Void,
        isNewerBuild: (String, String) -> Bool,
        onConnected: () -> Void,
        log: (String) -> Void = { _ in }
    ) -> Bool {
        guard connect() else {
            // The client says Hello while connecting, so a daemon on another protocol fails here.
            if let e = lastError(), e.contains("protocol mismatch") { return helloRefused(e) }
            return false
        }
        let resp = sendHello(protocolVersion)
        if let d = resp as? [String: Any], let e = d["error"] as? String {
            disconnect()
            return helloRefused(e)
        }
        guard resp != nil else {
            disconnect()
            return false
        }
        if let hello = (resp as? [String: Any])?["Hello"] as? [String: Any],
           let build = hello["build"] as? String, build != buildId
        {
            log("thurmd runs build \(build), this app \(buildId)")
            disconnect()
            if upgradeInPlace() {
                return performConnectAndHello(
                    buildId: buildId,
                    protocolVersion: protocolVersion,
                    connect: connect,
                    lastError: lastError,
                    sendHello: sendHello,
                    disconnect: disconnect,
                    upgradeInPlace: upgradeInPlace,
                    helloRefused: helloRefused,
                    setLocalDaemonBuild: setLocalDaemonBuild,
                    isNewerBuild: isNewerBuild,
                    onConnected: onConnected,
                    log: log
                )
            }
            // Compatible: carry on with it, and say so when it is known to be older.
            guard connect() else {
                if let e = lastError(), e.contains("protocol mismatch") { return helloRefused(e) }
                return false
            }
            let fallbackResp = sendHello(protocolVersion)
            if let d = fallbackResp as? [String: Any], let e = d["error"] as? String {
                disconnect()
                return helloRefused(e)
            }
            guard fallbackResp != nil else {
                disconnect()
                return false
            }
            setLocalDaemonBuild(isNewerBuild(buildId, build) ? build : nil)
        } else {
            setLocalDaemonBuild(nil)
        }
        onConnected()
        return true
    }
}

/// Pure decision record for a single `PaneInfo` update in `SessionManager.paneInfoUpdated`.
struct SessionPaneUpdatePlan: Equatable {
    let shouldIgnore: Bool
    let nonProgressDisplayChanged: Bool
    let progressChanged: Bool
    let isProgressOnly: Bool
    let shownProgress: ProgressReport?
    let shownProgressChanged: Bool
    let shouldUpdateSelectedTitle: Bool
    let shouldRefreshHeadersAndToast: Bool
    let shouldAttemptInPlaceSidebarProgress: Bool
    let needsFullSidebarRefresh: Bool
    let agentSettled: Bool
    let shouldPostDoneAttention: Bool
    let shouldClearSeenAlert: Bool
    let shouldWithdrawPermission: Bool
    let shouldRequestUserAttention: Bool
    let shouldUpdateSecureInput: Bool
    let agentJustStarted: Bool

    static func plan(
        old: PaneInfo?,
        new: PaneInfo,
        hasLiveTab: Bool,
        isSelectedTab: Bool,
        sidebarAllWorkspaces: Bool,
        sidebarByHost: Bool,
        sidebarActiveOnly: Bool,
        isFocused: Bool,
        iconChanged: Bool,
        isMuted: Bool = false
    ) -> SessionPaneUpdatePlan {
        // A dead pane we no longer know: an older daemon's last word after PaneClosed. Kept,
        // its agent would hold the Dock badge with no tab to read it in.
        if old == nil && !new.alive {
            return SessionPaneUpdatePlan(
                shouldIgnore: true,
                nonProgressDisplayChanged: false,
                progressChanged: false,
                isProgressOnly: false,
                shownProgress: nil,
                shownProgressChanged: false,
                shouldUpdateSelectedTitle: false,
                shouldRefreshHeadersAndToast: false,
                shouldAttemptInPlaceSidebarProgress: false,
                needsFullSidebarRefresh: false,
                agentSettled: false,
                shouldPostDoneAttention: false,
                shouldClearSeenAlert: false,
                shouldWithdrawPermission: false,
                shouldRequestUserAttention: false,
                shouldUpdateSecureInput: false,
                agentJustStarted: false
            )
        }

        let programsNonProgressChanged = (old?.programs.map(\.withoutProgress) ?? []) != new.programs.map(\.withoutProgress)
        let programsProgressChanged = (old?.programs.map(\.progress) ?? []) != new.programs.map(\.progress)
        let nonProgressDisplayChanged = old == nil
            || old?.title != new.title
            || old?.displayTitle != new.displayTitle
            || old?.cwd != new.cwd
            || old?.git != new.git
            || old?.foregroundName != new.foregroundName
            || old?.alive != new.alive
            || old?.agent != new.agent
            || programsNonProgressChanged
            || iconChanged
            || old?.restored != new.restored
        let progressChanged = old?.progress != new.progress || programsProgressChanged
        let isProgressOnly = !nonProgressDisplayChanged && progressChanged

        let shownProgress = TerminalRenderPolicy.shownProgress(new)
        let shownProgressChanged = TerminalRenderPolicy.shownProgress(old) != shownProgress

        let shouldUpdateSelectedTitle = hasLiveTab && !isProgressOnly && isSelectedTab
        let shouldRefreshHeadersAndToast = hasLiveTab && !isProgressOnly

        let agentSettled: Bool
        if let status = new.agent?.status, status == .done || status == .error || status == .needsInput,
           old?.agent?.status != status {
            agentSettled = true
        } else {
            agentSettled = false
        }

        let shouldPostDoneAttention = !isMuted && new.agent?.status == .done && old?.agent?.status != .done && !isFocused

        let wasWaiting = old?.agent?.status == .needsInput
        let waiting = new.agent?.status == .needsInput
        let prompt = new.agent?.permission
        let newPrompt = prompt != nil && prompt != old?.agent?.permission
        let newState = old?.noticeState != new.noticeState
        let newMessage = old?.agent?.message != new.agent?.message
        let shouldClearSeenAlert = !isMuted && (newState || newMessage || newPrompt)

        let shouldWithdrawPermission = old?.agent?.permission != nil && old?.agent?.permission != new.agent?.permission
        let shouldRequestUserAttention = !isMuted && waiting && !wasWaiting && !isFocused

        let shouldAttemptInPlaceSidebarProgress = isProgressOnly
            && (hasLiveTab || sidebarAllWorkspaces || sidebarByHost || sidebarActiveOnly)
        let needsFullSidebarRefresh = !isProgressOnly && (
            (hasLiveTab && !isSelectedTab)
                || old?.agent != new.agent
                || old?.noticeState != new.noticeState
                || programsNonProgressChanged
                || iconChanged
                || (!hasLiveTab && nonProgressDisplayChanged && (sidebarAllWorkspaces || sidebarByHost))
        )

        let shouldUpdateSecureInput = old?.passwordInput != new.passwordInput
        let agentJustStarted = old != nil && old?.agent == nil && new.agent != nil

        return SessionPaneUpdatePlan(
            shouldIgnore: false,
            nonProgressDisplayChanged: nonProgressDisplayChanged,
            progressChanged: progressChanged,
            isProgressOnly: isProgressOnly,
            shownProgress: shownProgress,
            shownProgressChanged: shownProgressChanged,
            shouldUpdateSelectedTitle: shouldUpdateSelectedTitle,
            shouldRefreshHeadersAndToast: shouldRefreshHeadersAndToast,
            shouldAttemptInPlaceSidebarProgress: shouldAttemptInPlaceSidebarProgress,
            needsFullSidebarRefresh: needsFullSidebarRefresh,
            agentSettled: agentSettled,
            shouldPostDoneAttention: shouldPostDoneAttention,
            shouldClearSeenAlert: shouldClearSeenAlert,
            shouldWithdrawPermission: shouldWithdrawPermission,
            shouldRequestUserAttention: shouldRequestUserAttention,
            shouldUpdateSecureInput: shouldUpdateSecureInput,
            agentJustStarted: agentJustStarted
        )
    }
}

/// Pure notification & bell gating policy respecting per-tab mute state.
enum SessionNotificationPolicy {
    static func shouldPostNotification(enabled: Bool, appActive: Bool, paneFocused: Bool, tabMuted: Bool) -> Bool {
        enabled && !tabMuted && (!appActive || !paneFocused)
    }

    static func bellEffects(appActive: Bool, paneFocused: Bool, tabMuted: Bool)
        -> (flash: Bool, requestAttention: Bool, tabAttention: Bool) {
        guard !tabMuted else { return (false, false, false) }
        return (flash: true, requestAttention: !appActive || !paneFocused, tabAttention: !paneFocused)
    }
}

/// Pure string formatting, payload-building, and workspace prewarm-planning helpers for `SessionManager`.
enum SessionStringLogic {
    /// `s` as a TOML basic string, the value `SetSetting` parses: quotes, backslashes and
    /// control characters escaped, so any host name saves as itself.
    static func tomlString(_ s: String) -> String {
        var out = "\""
        for u in s.unicodeScalars {
            switch u {
            case "\"": out += "\\\""
            case "\\": out += "\\\\"
            case "\n": out += "\\n"
            case "\r": out += "\\r"
            case "\t": out += "\\t"
            case _ where u.value < 0x20 || u.value == 0x7F: out += String(format: "\\u%04X", u.value)
            default: out.unicodeScalars.append(u)
            }
        }
        return out + "\""
    }

    /// The light (or dark) sibling of a theme, for turning on "Match System Appearance".
    static func themePartner(_ name: String, wantDark: Bool) -> String {
        let pairs = [("thurm-light", "thurm"), ("catppuccin-latte", "catppuccin-mocha")]
        for (light, dark) in pairs {
            if name == light || name == dark { return wantDark ? dark : light }
        }
        return wantDark ? "thurm" : "thurm-light"
    }

    static func createPanePayload(
        cols: Int,
        rows: Int,
        cellWidth: Int,
        cellHeight: Int,
        inheritFrom: PaneKey?,
        preset: String? = nil,
        forkFrom: PaneKey? = nil,
        host: HostId,
        cwd: String? = nil,
        command: [String]? = nil,
        hold: Bool = false
    ) -> [String: Any] {
        // Only a pane of the same daemon can pass on its directory or session.
        let inherit = inheritFrom.flatMap { $0.host == host ? $0 : nil }
        let fork = forkFrom.flatMap { $0.host == host ? $0 : nil }
        let clamped = SessionReconnectPolicy.clampedPaneSize(cols: cols, rows: rows)
        return ["CreatePane": [
            "fork_from": orNull(fork?.number),
            "command": orNull(command),
            "cwd": orNull(cwd),
            "env": [Any](),
            "size": [
                "cols": NSNumber(value: clamped.cols),
                "rows": NSNumber(value: clamped.rows),
                "cell_width": NSNumber(value: cellWidth),
                "cell_height": NSNumber(value: cellHeight),
            ],
            "agent_preset": orNull(preset),
            "inherit_cwd_from": orNull(inherit?.number),
            "hold": hold,
        ] as [String: Any]]
    }

    static func prewarmPlan(
        hiddenWorkspaces: [(host: HostId, selectedIndex: Int, tabPanes: [[PaneKey]])],
        filterHost: HostId?,
        limitPerHost: Int,
        isConnected: (HostId) -> Bool
    ) -> [PaneKey] {
        guard limitPerHost > 0 else { return [] }
        var remaining: [HostId: Int] = [:]
        var result: [PaneKey] = []
        func appendIfAllowed(_ pane: PaneKey) {
            guard isConnected(pane.host) else { return }
            let left = remaining[pane.host] ?? limitPerHost
            guard left > 0 else { return }
            result.append(pane)
            remaining[pane.host] = left - 1
        }
        let targets = hiddenWorkspaces.filter { filterHost == nil || $0.host == filterHost }
        // Pass 1: each hidden workspace's selected tab first so switching to any workspace is instant.
        for ws in targets {
            guard !ws.tabPanes.isEmpty else { continue }
            let idx = min(max(0, ws.selectedIndex), ws.tabPanes.count - 1)
            for pane in ws.tabPanes[idx] { appendIfAllowed(pane) }
        }
        // Pass 2: remaining hidden tabs while budget allows.
        for ws in targets {
            guard !ws.tabPanes.isEmpty else { continue }
            let selectedIdx = min(max(0, ws.selectedIndex), ws.tabPanes.count - 1)
            for (i, panes) in ws.tabPanes.enumerated() where i != selectedIdx {
                for pane in panes { appendIfAllowed(pane) }
            }
        }
        return result
    }
}

private extension ProgramRecord {
    var withoutProgress: ProgramRecord {
        var copy = self
        copy.progress = nil
        return copy
    }
}

/// Disposition for an asynchronous `CreatePane` completion once it returns on `@MainActor`.
enum AsyncPaneCompletionDecision: Equatable, Sendable {
    /// Host epoch, controller, workspace, and split target are all valid: insert the pane.
    case proceed
    /// Still connected at the expected epoch, but the controller/window/workspace/target pane
    /// disappeared while `CreatePane` was in flight: send `ClosePane` so the remote shell/mosh
    /// process never leaks.
    case orphanClosePane
    /// Terminating, disconnected, or connection epoch changed: drop without mutating UI and without
    /// sending `ClosePane` to a newer connection epoch.
    case dropWithoutClose
}

enum AsyncPaneCompletionPolicy {
    static func decide(
        isTerminating: Bool,
        isConnected: Bool,
        expectedEpoch: Int,
        currentEpoch: Int,
        requiresController: Bool,
        controllerClosed: Bool,
        hasWindow: Bool,
        expectedWorkspaceID: UInt64?,
        currentWorkspaceID: UInt64?,
        requiredTargetPane: PaneKey?,
        controllerPaneIDs: Set<PaneKey>?
    ) -> AsyncPaneCompletionDecision {
        guard !isTerminating, isConnected, expectedEpoch == currentEpoch else {
            return .dropWithoutClose
        }
        if requiresController {
            guard !controllerClosed, hasWindow else {
                return .orphanClosePane
            }
            if let expectedWorkspaceID, currentWorkspaceID != expectedWorkspaceID {
                return .orphanClosePane
            }
            if let requiredTargetPane {
                guard controllerPaneIDs?.contains(requiredTargetPane) == true else {
                    return .orphanClosePane
                }
            }
        }
        return .proceed
    }
}
