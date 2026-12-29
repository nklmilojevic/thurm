import Foundation

/// Reactive, host-scoped (`PaneKey`) store for pending agent permission prompts and interrupt
/// requests across all connected local and remote daemons.
///
/// Lifecycle invariants:
/// - **NEVER** clears an active permission prompt on `Event::PaneRead` (`Focus`, `Input`, `Key`).
/// - Clears solely on `PaneInfo`/`PaneActivity` (`!alive` or `agent?.permission == nil` or changed
///   prompt id), `PaneClosed`, `PaneExited`, host disconnect (`evictHost`), or `Ok`/`.stalePrompt`
///   answer completion.
/// - Enforces verbatim-only Allow safety (`PermissionPrompt.hasVerbatimRequest`) and refuses
///   silent downgrade of extended permission actions when `CAP_PERMISSION_ACTIONS` is absent.
@MainActor
final class PendingPermissionStore: ObservableObject {
    static let shared = PendingPermissionStore()

    @Published private(set) var prompts: [PaneKey: PermissionPrompt] = [:]
    @Published private(set) var submittingAction: [PaneKey: UInt64] = [:]
    @Published private(set) var interruptingPanes: Set<PaneKey> = []
    @Published private(set) var lastErrors: [PaneKey: String] = [:]
    @Published private(set) var hostEpoch: [HostId: Int] = [:]
    @Published private(set) var refreshingPanes: Set<PaneKey> = []

    /// Tracks single-flight `GetPendingPrompt` refreshes keyed by `PaneKey`.
    private var inFlightRefreshes: [PaneKey: (promptId: UInt64, epoch: Int)] = [:]
    /// Ensures at most one `GetPendingPrompt` fetch per `(host, epoch, pane, promptId)`.
    private var attemptedRefreshes: [PaneKey: (promptId: UInt64, epoch: Int)] = [:]

    // MARK: Dependency Hooks (overridable for unit tests)

    var isConnected: @MainActor (HostId) -> Bool
    var supportsPendingPrompt: @MainActor (HostId) -> Bool
    var supportsPermissionActions: @MainActor (HostId) -> Bool
    var supportsAgentInterrupt: @MainActor (HostId) -> Bool
    var fetchPendingPrompt: @MainActor (PaneKey, @escaping @MainActor @Sendable (Result<PermissionPrompt?, PermissionRequestError>) -> Void) -> Void
    var answerPermissionRPC: @MainActor (PaneKey, UInt64, PermissionAction, @escaping @MainActor @Sendable (Result<Void, PermissionRequestError>) -> Void) -> Void
    var interruptAgentRPC: @MainActor (PaneKey, @escaping @MainActor @Sendable (InterruptOutcome) -> Void) -> Void
    var paneInfoProvider: @MainActor (PaneKey) -> PaneInfo?
    var withdrawPermissionNotification: @MainActor (PaneKey) -> Void
    var markUserInteraction: @MainActor (PaneKey) -> Void
    var refreshPaneAfterStale: @MainActor (PaneKey) -> Void
    var onPromptsChanged: @MainActor (Set<PaneKey>) -> Void

    init(
        isConnected: @escaping @MainActor (HostId) -> Bool = { Core.shared.isConnected($0) },
        supportsPendingPrompt: @escaping @MainActor (HostId) -> Bool = { Core.shared.supportsPendingPrompt(host: $0) },
        supportsPermissionActions: @escaping @MainActor (HostId) -> Bool = { Core.shared.supportsPermissionActions(host: $0) },
        supportsAgentInterrupt: @escaping @MainActor (HostId) -> Bool = { Core.shared.supportsAgentInterrupt(host: $0) },
        fetchPendingPrompt: @escaping @MainActor (PaneKey, @escaping @MainActor @Sendable (Result<PermissionPrompt?, PermissionRequestError>) -> Void) -> Void = { pane, completion in
            Core.shared.fetchPendingPromptAsync(pane, completion: completion)
        },
        answerPermissionRPC: @escaping @MainActor (PaneKey, UInt64, PermissionAction, @escaping @MainActor @Sendable (Result<Void, PermissionRequestError>) -> Void) -> Void = { pane, promptId, action, completion in
            Core.shared.answerPermissionWithAsync(pane, prompt: promptId, action: action, completion: completion)
        },
        interruptAgentRPC: @escaping @MainActor (PaneKey, @escaping @MainActor @Sendable (InterruptOutcome) -> Void) -> Void = { pane, completion in
            Core.shared.interruptAgentAsync(pane, completion: completion)
        },
        paneInfoProvider: @escaping @MainActor (PaneKey) -> PaneInfo? = { SessionManager.shared.panes[$0] },
        withdrawPermissionNotification: @escaping @MainActor (PaneKey) -> Void = { Notifications.shared.withdrawPermission(pane: $0) },
        markUserInteraction: @escaping @MainActor (PaneKey) -> Void = { SessionManager.shared.paneDidReceiveUserInteraction($0) },
        refreshPaneAfterStale: @escaping @MainActor (PaneKey) -> Void = { pane in
            let epoch = Core.shared.connectionEpoch(for: pane.host)
            Core.shared.requestAsync(
                object: ["PaneInfo": ["pane": pane.number]],
                host: pane.host,
                timeout: Core.mainThreadTimeout
            ) { resp in
                guard Core.shared.connectionEpoch(for: pane.host) == epoch,
                      let v = JSON.variant(resp),
                      PaneInfo.singleVariantNames.contains(v.name),
                      let info = PaneInfo(json: v.payload, host: pane.host)
                else { return }
                SessionManager.shared.paneInfoUpdated(info)
            }
        },
        onPromptsChanged: @escaping @MainActor (Set<PaneKey>) -> Void = { panes in
            SessionManager.shared.refreshParkedChips(for: panes)
        }
    ) {
        self.isConnected = isConnected
        self.supportsPendingPrompt = supportsPendingPrompt
        self.supportsPermissionActions = supportsPermissionActions
        self.supportsAgentInterrupt = supportsAgentInterrupt
        self.fetchPendingPrompt = fetchPendingPrompt
        self.answerPermissionRPC = answerPermissionRPC
        self.interruptAgentRPC = interruptAgentRPC
        self.paneInfoProvider = paneInfoProvider
        self.withdrawPermissionNotification = withdrawPermissionNotification
        self.markUserInteraction = markUserInteraction
        self.refreshPaneAfterStale = refreshPaneAfterStale
        self.onPromptsChanged = onPromptsChanged
    }

    // MARK: Queries

    func epoch(for host: HostId) -> Int {
        hostEpoch[host] ?? 0
    }

    /// Resolves the prompt to display for `pane` given its latest `PaneInfo`.
    /// If `PaneInfo` reports an active `permission` ID before `NotifyPrompt`/`GetPendingPrompt`
    /// arrives (or on a legacy daemon without `CAP_PENDING_PROMPT`), returns a non-verbatim
    /// placeholder so Deny/Interrupt remain usable while Allow stays safely disabled.
    func effectivePrompt(for pane: PaneKey, info: PaneInfo? = nil) -> PermissionPrompt? {
        let resolvedInfo = info ?? paneInfoProvider(pane)
        if let resolvedInfo {
            guard resolvedInfo.alive else { return nil }
            if let permId = resolvedInfo.agent?.permission {
                if let cached = prompts[pane], cached.id == permId {
                    return cached
                }
                return PermissionPrompt(
                    pane: pane,
                    id: permId,
                    title: resolvedInfo.agent?.name ?? "Agent",
                    body: resolvedInfo.agent?.statusDetail(blockedKind: resolvedInfo.blockedKind) ?? "Needs permission",
                    verbatimRequest: nil
                )
            }
            return prompts[pane]
        }
        return prompts[pane]
    }

    func isSubmitting(_ pane: PaneKey, promptId: UInt64? = nil) -> Bool {
        guard let active = submittingAction[pane] else { return false }
        return promptId.map { $0 == active } ?? true
    }

    func isInterrupting(_ pane: PaneKey) -> Bool {
        interruptingPanes.contains(pane)
    }

    // MARK: Event & Hydration Lifecycle

    func recordNotifyPrompt(
        pane: PaneKey,
        title: String,
        body: String,
        permission: UInt64,
        request: String?,
        receivedAt: Date = Date()
    ) {
        let existing = prompts[pane]
        var next = PermissionPrompt(
            pane: pane,
            id: permission,
            title: title,
            body: body,
            verbatimRequest: request,
            receivedAt: receivedAt
        )
        // Preserve previously fetched/received verbatim request for the same prompt ID
        // if a subsequent Notify omits `request`.
        if let existing, existing.id == permission {
            if !next.hasVerbatimRequest, existing.hasVerbatimRequest {
                next.verbatimRequest = existing.verbatimRequest
            }
            next.receivedAt = existing.receivedAt
        } else {
            lastErrors.removeValue(forKey: pane)
            submittingAction.removeValue(forKey: pane)
        }
        let promptChanged = existing == nil || existing?.id != permission
        prompts[pane] = next
        if promptChanged {
            onPromptsChanged([pane])
        }
    }

    func syncPaneInfo(_ info: PaneInfo) {
        let key = info.key
        if info.agent?.status != .working {
            interruptingPanes.remove(key)
        }
        guard info.alive, let permId = info.agent?.permission else {
            clearPromptState(for: key)
            return
        }
        if let existing = prompts[key], existing.id != permId {
            clearPromptState(for: key)
        }
        if prompts[key]?.hasVerbatimRequest != true {
            refreshPendingPromptIfNeeded(key, expectedPromptID: permId)
        }
    }

    /// Reconciles store state after `ListPanes` on launch (`restoreSession`) or reconnect (`resync`).
    func syncFromPanes(_ paneList: [PaneInfo], hostFilter: HostId? = nil) {
        let liveByKey = Dictionary(uniqueKeysWithValues: paneList.map { ($0.key, $0) })
        let trackedKeys = Set(prompts.keys)
            .union(lastErrors.keys)
            .union(submittingAction.keys)
            .union(inFlightRefreshes.keys)
            .union(attemptedRefreshes.keys)
        for key in trackedKeys where hostFilter == nil || key.host == hostFilter {
            guard let info = liveByKey[key], info.alive, info.agent?.permission != nil else {
                clearPromptState(for: key)
                continue
            }
        }
        for info in paneList where hostFilter == nil || info.host == hostFilter {
            syncPaneInfo(info)
        }
    }

    func refreshPendingPromptIfNeeded(_ pane: PaneKey, expectedPromptID: UInt64) {
        if let existing = prompts[pane], existing.id == expectedPromptID, existing.hasVerbatimRequest {
            return
        }
        guard isConnected(pane.host), supportsPendingPrompt(pane.host) else {
            return
        }
        let currentEpoch = epoch(for: pane.host)
        if let inflight = inFlightRefreshes[pane],
           inflight.promptId == expectedPromptID,
           inflight.epoch == currentEpoch {
            return
        }
        if let attempted = attemptedRefreshes[pane],
           attempted.promptId == expectedPromptID,
           attempted.epoch == currentEpoch {
            return
        }

        inFlightRefreshes[pane] = (expectedPromptID, currentEpoch)
        attemptedRefreshes[pane] = (expectedPromptID, currentEpoch)
        refreshingPanes.insert(pane)

        fetchPendingPrompt(pane) { [weak self] result in
            guard let self else { return }
            if self.inFlightRefreshes[pane]?.epoch == currentEpoch,
               self.inFlightRefreshes[pane]?.promptId == expectedPromptID {
                self.inFlightRefreshes.removeValue(forKey: pane)
                self.refreshingPanes.remove(pane)
            }
            guard self.epoch(for: pane.host) == currentEpoch else { return }

            switch result {
            case .failure(let err):
                if err == .unreachable,
                   self.attemptedRefreshes[pane]?.epoch == currentEpoch,
                   self.attemptedRefreshes[pane]?.promptId == expectedPromptID {
                    self.attemptedRefreshes.removeValue(forKey: pane)
                }
                if err == .stalePrompt {
                    if self.prompts[pane]?.id == expectedPromptID {
                        self.clearPromptState(for: pane)
                        self.withdrawPermissionNotification(pane)
                    }
                }
            case .success(let fetched):
                guard let currentInfo = self.paneInfoProvider(pane),
                      currentInfo.alive,
                      currentInfo.agent?.permission == expectedPromptID
                else {
                    return
                }
                guard let fetched else {
                    if self.prompts[pane]?.id == expectedPromptID {
                        self.prompts.removeValue(forKey: pane)
                        self.onPromptsChanged([pane])
                    }
                    return
                }
                guard fetched.id == expectedPromptID else { return }
                let hadPrompt = self.prompts[pane] != nil
                let prevId = self.prompts[pane]?.id
                var merged = fetched
                if let existing = self.prompts[pane], existing.id == fetched.id {
                    if !merged.hasVerbatimRequest, existing.hasVerbatimRequest {
                        merged.verbatimRequest = existing.verbatimRequest
                    }
                    merged.receivedAt = existing.receivedAt
                }
                self.prompts[pane] = merged
                if !hadPrompt || prevId != merged.id {
                    self.onPromptsChanged([pane])
                }
            }
        }
    }

    func evictPane(_ pane: PaneKey) {
        clearPromptState(for: pane)
        interruptingPanes.remove(pane)
    }

    func evictHost(_ host: HostId) {
        hostEpoch[host, default: 0] += 1
        let keys = Set(prompts.keys)
            .union(submittingAction.keys)
            .union(interruptingPanes)
            .union(lastErrors.keys)
            .union(inFlightRefreshes.keys)
            .union(attemptedRefreshes.keys)
            .union(refreshingPanes)
        var removedPromptKeys = Set<PaneKey>()
        for key in keys where key.host == host {
            if prompts.removeValue(forKey: key) != nil {
                removedPromptKeys.insert(key)
            }
            submittingAction.removeValue(forKey: key)
            interruptingPanes.remove(key)
            lastErrors.removeValue(forKey: key)
            inFlightRefreshes.removeValue(forKey: key)
            attemptedRefreshes.removeValue(forKey: key)
            refreshingPanes.remove(key)
        }
        if !removedPromptKeys.isEmpty {
            onPromptsChanged(removedPromptKeys)
        }
    }

    private func clearPromptState(for pane: PaneKey) {
        let removedPrompt = prompts.removeValue(forKey: pane) != nil
        submittingAction.removeValue(forKey: pane)
        lastErrors.removeValue(forKey: pane)
        inFlightRefreshes.removeValue(forKey: pane)
        attemptedRefreshes.removeValue(forKey: pane)
        refreshingPanes.remove(pane)
        if removedPrompt {
            onPromptsChanged([pane])
        }
    }

    func clearError(for pane: PaneKey) {
        lastErrors.removeValue(forKey: pane)
    }

    // MARK: User Actions

    func answerPermission(
        pane: PaneKey,
        promptId: UInt64,
        action: PermissionAction,
        completion: (@MainActor @Sendable (Result<Void, PermissionRequestError>) -> Void)? = nil
    ) {
        let validatedAction: PermissionAction
        if case .denyWithReason(let rawReason) = action {
            switch PermissionAction.sanitizeDenialReason(rawReason) {
            case .success(let clean):
                validatedAction = .denyWithReason(clean)
            case .failure(let err):
                let msg = err.localizedDescription
                lastErrors[pane] = msg
                completion?(.failure(.invalidDenialReason(msg)))
                return
            }
        } else {
            validatedAction = action
        }

        if validatedAction.isAllow {
            let active = effectivePrompt(for: pane)
            guard let active, active.id == promptId, active.hasVerbatimRequest else {
                let msg = "Exact tool command is unavailable — inspect the terminal before approving."
                lastErrors[pane] = msg
                completion?(.failure(.daemonError(msg)))
                return
            }
        }

        if !supportsPermissionActions(pane.host) {
            switch validatedAction {
            case .allowOnce, .deny:
                break
            case .allowForSession, .denyWithReason:
                let msg = PermissionRequestError.unsupported.localizedDescription
                lastErrors[pane] = msg
                completion?(.failure(.unsupported))
                return
            }
        }

        guard isConnected(pane.host) else {
            let msg = PermissionRequestError.unreachable.localizedDescription
            lastErrors[pane] = msg
            completion?(.failure(.unreachable))
            return
        }

        guard submittingAction[pane] != promptId else { return }

        submittingAction[pane] = promptId
        lastErrors.removeValue(forKey: pane)
        markUserInteraction(pane)
        let currentEpoch = epoch(for: pane.host)

        answerPermissionRPC(pane, promptId, validatedAction) { [weak self] result in
            guard let self else { return }
            if self.submittingAction[pane] == promptId {
                self.submittingAction.removeValue(forKey: pane)
            }
            guard self.epoch(for: pane.host) == currentEpoch else {
                completion?(.failure(.unreachable))
                return
            }
            switch result {
            case .success:
                if self.prompts[pane]?.id == promptId {
                    self.clearPromptState(for: pane)
                } else {
                    self.lastErrors.removeValue(forKey: pane)
                }
                self.withdrawPermissionNotification(pane)
                completion?(.success(()))
            case .failure(.stalePrompt):
                if self.prompts[pane]?.id == promptId {
                    self.clearPromptState(for: pane)
                } else {
                    self.lastErrors.removeValue(forKey: pane)
                }
                self.withdrawPermissionNotification(pane)
                self.refreshPaneAfterStale(pane)
                completion?(.failure(.stalePrompt))
            case .failure(let err):
                self.lastErrors[pane] = err.localizedDescription
                completion?(.failure(err))
            }
        }
    }

    func interruptAgent(
        pane: PaneKey,
        completion: (@MainActor @Sendable (InterruptOutcome) -> Void)? = nil
    ) {
        guard isConnected(pane.host) else {
            lastErrors[pane] = InterruptOutcome.unreachable.userMessage
            completion?(.unreachable)
            return
        }
        guard supportsAgentInterrupt(pane.host) else {
            lastErrors[pane] = InterruptOutcome.unsupported.userMessage
            completion?(.unsupported)
            return
        }
        guard !interruptingPanes.contains(pane) else { return }

        interruptingPanes.insert(pane)
        lastErrors.removeValue(forKey: pane)
        markUserInteraction(pane)
        let currentEpoch = epoch(for: pane.host)

        interruptAgentRPC(pane) { [weak self] outcome in
            guard let self else { return }
            self.interruptingPanes.remove(pane)
            guard self.epoch(for: pane.host) == currentEpoch else {
                completion?(.unreachable)
                return
            }
            if outcome == .interrupted {
                self.lastErrors.removeValue(forKey: pane)
            } else {
                self.lastErrors[pane] = outcome.userMessage
            }
            completion?(outcome)
        }
    }
}
