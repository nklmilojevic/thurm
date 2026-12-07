import AppKit

/// Scope of a guest share requesting interactive keyboard control.
enum ShareScopeKind: Equatable, Sendable {
    case pane(UInt64)
    case workspace(UInt64)
}

/// Decoded payload from `Event::ShareControlRequested`.
struct ShareControlPrompt: Equatable, Sendable {
    let requestID: UInt64
    let shareID: String
    let peerID: UInt64
    let peerDisplay: String
    let peerNode: String?
    let reason: String?
    let scope: ShareScopeKind
    let requestedAtMs: UInt64

    init(
        requestID: UInt64,
        shareID: String,
        peerID: UInt64,
        peerDisplay: String,
        peerNode: String?,
        reason: String?,
        scope: ShareScopeKind,
        requestedAtMs: UInt64
    ) {
        self.requestID = requestID
        self.shareID = shareID
        self.peerID = peerID
        self.peerDisplay = peerDisplay
        self.peerNode = peerNode
        self.reason = reason
        self.scope = scope
        self.requestedAtMs = requestedAtMs
    }

    init?(payload: Any?) {
        guard let dict = payload as? [String: Any],
              let requestID = Self.strictUInt64(dict["request_id"]),
              let shareID = jsonString(dict["share_id"]), !shareID.isEmpty,
              let peerID = Self.strictUInt64(dict["peer_id"]),
              let scopeDict = dict["scope"] as? [String: Any],
              let scope = Self.parseScope(scopeDict)
        else {
            return nil
        }
        let rawDisplay = jsonString(dict["peer_display"])?.trimmingCharacters(in: .whitespacesAndNewlines)
        let peerDisplay = (rawDisplay?.isEmpty == false ? rawDisplay! : "Guest")
        let peerNode = jsonString(dict["peer_node"])?.trimmingCharacters(in: .whitespacesAndNewlines)
        let reason = jsonString(dict["reason"])?.trimmingCharacters(in: .whitespacesAndNewlines)
        let requestedAtMs = Self.strictUInt64(dict["requested_at_ms"]) ?? 0

        self.init(
            requestID: requestID,
            shareID: shareID,
            peerID: peerID,
            peerDisplay: peerDisplay,
            peerNode: peerNode?.isEmpty == false ? peerNode : nil,
            reason: reason?.isEmpty == false ? reason : nil,
            scope: scope,
            requestedAtMs: requestedAtMs
        )
    }

    private static func strictUInt64(_ value: Any?) -> UInt64? {
        guard let number = value as? NSNumber, CFGetTypeID(number) != CFBooleanGetTypeID() else {
            return nil
        }
        let val = number.int64Value
        guard val >= 0 else { return nil }
        return number.uint64Value
    }

    private static func parseScope(_ dict: [String: Any]) -> ShareScopeKind? {
        if let pane = strictUInt64(dict["pane"]) {
            return .pane(pane)
        }
        if let workspace = strictUInt64(dict["workspace"]) {
            return .workspace(workspace)
        }
        return nil
    }
}

/// Host-side coordinator for `Event::ShareControlRequested`, `Event::ShareControlUpdated`,
/// and `Event::ShareRevoked`. Enforces `host == localHost`, deduplicates by `request_id`,
/// auto-dismisses stale/revoked alerts, and dispatches `AnswerShareControl` asynchronously.
@MainActor
final class ShareApprovalCoordinator {
    typealias PromptPresenter = @MainActor (
        _ prompt: ShareControlPrompt,
        _ registerDismiss: @escaping @MainActor (@escaping @MainActor () -> Void) -> Void,
        _ completion: @escaping @MainActor (_ allow: Bool?) -> Void
    ) -> Void

    typealias AnswerDispatcher = @MainActor (
        _ requestID: UInt64,
        _ allow: Bool,
        _ completion: @escaping @MainActor @Sendable (String?) -> Void
    ) -> Void

    static let shared = ShareApprovalCoordinator()

    static let maxQueuedRequests = 64
    static let maxSeenRequestIDs = 256

    private struct PresentedPrompt {
        let prompt: ShareControlPrompt
        var dismiss: (@MainActor () -> Void)?
    }

    private var queuedPrompts: [ShareControlPrompt] = []
    private var activePrompt: PresentedPrompt?
    private var isPresentingSynchronously = false

    private var seenRequestIDs: Set<UInt64> = []
    private var seenRequestOrder: [UInt64] = []
    private var dismissedRequestIDs: Set<UInt64> = []
    private var dismissedRequestOrder: [UInt64] = []

    var presenter: PromptPresenter
    var answerDispatcher: AnswerDispatcher
    var workspaceNameProvider: @MainActor (UInt64) -> String?
    var paneTitleProvider: @MainActor (UInt64) -> String?
    var onAnswerError: (@MainActor (UInt64, String) -> Void)?

    private(set) var lastPresentedPrompt: ShareControlPrompt?

    init(
        presenter: PromptPresenter? = nil,
        answerDispatcher: AnswerDispatcher? = nil,
        workspaceNameProvider: @escaping @MainActor (UInt64) -> String? = { id in
            SessionManager.shared.workspace(id)?.name
        },
        paneTitleProvider: @escaping @MainActor (UInt64) -> String? = { id in
            SessionManager.shared.panes[PaneKey(localHost, id)]?.title
        }
    ) {
        self.workspaceNameProvider = workspaceNameProvider
        self.paneTitleProvider = paneTitleProvider
        self.presenter = { _, _, _ in }
        self.answerDispatcher = answerDispatcher ?? Self.liveAnswerDispatcher
        self.presenter = presenter ?? { [weak self] prompt, registerDismiss, completion in
            guard let self else {
                completion(nil)
                return
            }
            self.presentAlert(prompt: prompt, registerDismiss: registerDismiss, completion: completion)
        }
    }

    var activeRequestID: UInt64? { activePrompt?.prompt.requestID }
    var queuedRequestIDs: [UInt64] { queuedPrompts.map(\.requestID) }

    // MARK: - Event Entry Points

    func handleControlRequested(_ payload: Any?, host: HostId) {
        guard host == localHost else { return }
        guard let prompt = ShareControlPrompt(payload: payload) else { return }
        guard !seenRequestIDs.contains(prompt.requestID),
              activePrompt?.prompt.requestID != prompt.requestID,
              !queuedPrompts.contains(where: { $0.requestID == prompt.requestID })
        else {
            return
        }
        guard queuedPrompts.count < Self.maxQueuedRequests else { return }
        recordSeen(prompt.requestID)
        queuedPrompts.append(prompt)
        presentNextIfNeeded()
    }

    func handleControlUpdated(_ payload: Any?, host: HostId) {
        guard host == localHost else { return }
        guard let dict = payload as? [String: Any],
              let shareID = jsonString(dict["share_id"]), !shareID.isEmpty,
              let peerNumber = dict["peer_id"] as? NSNumber,
              CFGetTypeID(peerNumber) != CFBooleanGetTypeID(),
              peerNumber.int64Value >= 0
        else {
            return
        }
        let peerID = peerNumber.uint64Value
        dismissMatching { $0.shareID == shareID && $0.peerID == peerID }
    }

    func handleShareRevoked(_ payload: Any?, host: HostId) {
        guard host == localHost else { return }
        guard let dict = payload as? [String: Any],
              let shareID = jsonString(dict["share_id"]), !shareID.isEmpty
        else {
            return
        }
        dismissMatching { $0.shareID == shareID }
    }

    func handleDisconnect(host: HostId) {
        guard host == localHost else { return }
        dismissMatching { _ in true }
        seenRequestIDs.removeAll()
        seenRequestOrder.removeAll()
        dismissedRequestIDs.removeAll()
        dismissedRequestOrder.removeAll()
    }

    func resetForTesting() {
        queuedPrompts.removeAll()
        activePrompt = nil
        isPresentingSynchronously = false
        seenRequestIDs.removeAll()
        seenRequestOrder.removeAll()
        dismissedRequestIDs.removeAll()
        dismissedRequestOrder.removeAll()
        lastPresentedPrompt = nil
        onAnswerError = nil
    }

    // MARK: - Formatting

    func formattedAlertContent(for prompt: ShareControlPrompt) -> (title: String, message: String) {
        let safeDisplay = TerminalURLPolicy.sanitizedDisplayString(prompt.peerDisplay, maxScalars: 64)
        let who: String
        if let node = prompt.peerNode {
            let safeNode = TerminalURLPolicy.sanitizedDisplayString(node, maxScalars: 64)
            who = safeNode.isEmpty ? safeDisplay : "\(safeDisplay) (\(safeNode))"
        } else {
            who = safeDisplay
        }

        let scopeText: String
        switch prompt.scope {
        case .pane(let id):
            if let title = paneTitleProvider(id)?
                .trimmingCharacters(in: .whitespacesAndNewlines),
               !title.isEmpty {
                let safeTitle = TerminalURLPolicy.sanitizedDisplayString(title, maxScalars: 64)
                scopeText = safeTitle.isEmpty ? "Pane #\(id)" : "Pane #\(id) (\(safeTitle))"
            } else {
                scopeText = "Pane #\(id)"
            }
        case .workspace(let id):
            if let name = workspaceNameProvider(id)?
                .trimmingCharacters(in: .whitespacesAndNewlines),
               !name.isEmpty {
                let safeName = TerminalURLPolicy.sanitizedDisplayString(name, maxScalars: 64)
                scopeText = safeName.isEmpty ? "Workspace #\(id)" : "Workspace \"\(safeName)\" (#\(id))"
            } else {
                scopeText = "Workspace #\(id)"
            }
        }

        var lines = [
            "\(who) is requesting keyboard control for \(scopeText)."
        ]
        if let reason = prompt.reason {
            let safeReason = TerminalURLPolicy.sanitizedDisplayString(reason, maxScalars: 160)
            if !safeReason.isEmpty {
                lines.append("Reason: \"\(safeReason)\"")
            }
        }
        return ("Allow keyboard control?", lines.joined(separator: "\n\n"))
    }

    // MARK: - Presentation & Lifecycle

    private func presentNextIfNeeded() {
        guard activePrompt == nil, !isPresentingSynchronously, !queuedPrompts.isEmpty else { return }
        let next = queuedPrompts.removeFirst()
        let requestID = next.requestID
        activePrompt = PresentedPrompt(prompt: next, dismiss: nil)
        lastPresentedPrompt = next

        presenter(
            next,
            { [weak self] dismiss in
                guard let self, var active = self.activePrompt, active.prompt.requestID == requestID else {
                    return
                }
                active.dismiss = dismiss
                self.activePrompt = active
            },
            { [weak self] allow in
                guard let self else { return }
                if self.dismissedRequestIDs.contains(requestID) {
                    if self.activePrompt?.prompt.requestID == requestID {
                        self.activePrompt = nil
                    }
                    self.presentNextIfNeeded()
                    return
                }
                guard self.activePrompt?.prompt.requestID == requestID else { return }
                self.activePrompt = nil
                if let allow {
                    self.dispatchAnswer(requestID: requestID, allow: allow)
                }
                self.presentNextIfNeeded()
            }
        )
    }

    private func dismissMatching(_ predicate: (ShareControlPrompt) -> Bool) {
        queuedPrompts.removeAll(where: predicate)
        guard let active = activePrompt, predicate(active.prompt) else { return }
        recordDismissed(active.prompt.requestID)
        let dismiss = active.dismiss
        activePrompt = nil
        dismiss?()
        presentNextIfNeeded()
    }

    private func dispatchAnswer(requestID: UInt64, allow: Bool) {
        answerDispatcher(requestID, allow) { [weak self] error in
            if let error {
                tlog("AnswerShareControl(\(requestID), allow=\(allow)) failed: \(error)")
                self?.onAnswerError?(requestID, error)
            }
        }
    }

    private func presentAlert(
        prompt: ShareControlPrompt,
        registerDismiss: @escaping @MainActor (@escaping @MainActor () -> Void) -> Void,
        completion: @escaping @MainActor (_ allow: Bool?) -> Void
    ) {
        let content = formattedAlertContent(for: prompt)
        let alert = NSAlert()
        alert.alertStyle = .informational
        alert.messageText = content.title
        alert.informativeText = content.message

        // Put Deny first (Escape) and Allow with an empty keyEquivalent so accidental Return
        // never elevates a remote guest to interactive keyboard control.
        let denyButton = alert.addButton(withTitle: "Deny")
        denyButton.keyEquivalent = "\u{1B}"
        let allowButton = alert.addButton(withTitle: "Allow")
        allowButton.keyEquivalent = ""

        registerDismiss { [weak alert] in
            guard let alert else { return }
            if let parent = alert.window.sheetParent {
                parent.endSheet(alert.window, returnCode: .cancel)
            } else if NSApp.modalWindow === alert.window {
                NSApp.abortModal()
            }
        }

        NSApp.requestUserAttention(.informationalRequest)

        let window = Extensions.questionWindow()
        if let window, window.attachedSheet == nil {
            alert.beginSheetModal(for: window) { response in
                completion(Self.decision(for: response))
            }
        } else {
            isPresentingSynchronously = true
            let response = alert.runModal()
            isPresentingSynchronously = false
            completion(Self.decision(for: response))
        }
    }

    private static func decision(for response: NSApplication.ModalResponse) -> Bool? {
        switch response {
        case .alertSecondButtonReturn:
            return true
        case .alertFirstButtonReturn:
            return false
        default:
            return nil
        }
    }

    private static let liveAnswerDispatcher: AnswerDispatcher = { requestID, allow, completion in
        Core.shared.requestAsync(
            object: ["AnswerShareControl": ["request_id": NSNumber(value: requestID), "allow": allow]],
            host: localHost,
            timeout: Core.mainThreadTimeout
        ) { resp in
            if let dict = resp as? [String: Any], let err = jsonString(dict["error"]) {
                completion(err)
            } else if let v = JSON.variant(resp), v.name == "Ok" {
                completion(nil)
            } else if resp == nil {
                completion("daemon is not connected")
            } else {
                completion("unexpected response")
            }
        }
    }

    private func recordSeen(_ requestID: UInt64) {
        if seenRequestIDs.insert(requestID).inserted {
            seenRequestOrder.append(requestID)
            while seenRequestOrder.count > Self.maxSeenRequestIDs {
                let oldest = seenRequestOrder.removeFirst()
                seenRequestIDs.remove(oldest)
            }
        }
    }

    private func recordDismissed(_ requestID: UInt64) {
        if dismissedRequestIDs.insert(requestID).inserted {
            dismissedRequestOrder.append(requestID)
            while dismissedRequestOrder.count > Self.maxSeenRequestIDs {
                let oldest = dismissedRequestOrder.removeFirst()
                dismissedRequestIDs.remove(oldest)
            }
        }
    }
}
