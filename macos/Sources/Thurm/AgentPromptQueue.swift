import Foundation

/// Bounded per-pane FIFO queue and non-wedging failure recovery for inline diff-to-agent review prompts.
@MainActor
final class AgentPromptQueue: ObservableObject {
    static let shared = AgentPromptQueue()
    static let maxQueuedPerPane = 16

    struct QueuedReviewPrompt: Identifiable, Equatable, Sendable {
        let id: UUID
        let locationLabel: String
        let promptText: String
        let singleLineFallback: String
        let createdAt: Date

        init(
            id: UUID = UUID(),
            locationLabel: String,
            promptText: String,
            singleLineFallback: String,
            createdAt: Date = Date()
        ) {
            self.id = id
            self.locationLabel = locationLabel
            self.promptText = promptText
            self.singleLineFallback = singleLineFallback
            self.createdAt = createdAt
        }
    }

    enum FailureKind: Equatable, Sendable {
        case bracketedPaste
        case alreadyPending
        case notReady
        case shellForeground
        case other
    }

    struct FailedReviewPrompt: Equatable, Sendable {
        let item: QueuedReviewPrompt
        let errorMessage: String
        let kind: FailureKind
    }

    struct PaneQueueState: Equatable, Sendable {
        var queued: [QueuedReviewPrompt] = []
        var isSending: Bool = false
        var isPaused: Bool = false
        var failedPrompt: FailedReviewPrompt? = nil
        var lastSuccessAt: Date? = nil
        var lastAgentName: String? = nil
    }

    enum EnqueueResult: Equatable, Sendable {
        case sent
        case queued(position: Int)
        case rejected(String)
    }

    @Published private(set) var queues: [PaneKey: PaneQueueState] = [:]

    private struct InFlightDispatch {
        let item: QueuedReviewPrompt
        var wasPaused: Bool
        let completion: (@MainActor @Sendable (EnqueueResult) -> Void)?
    }

    private var lastObservedStatus: [PaneKey: AgentStatus] = [:]
    private var lastObservedPermission: [PaneKey: UInt64?] = [:]
    private var lastRefreshRequestAt: [PaneKey: Date] = [:]
    private var dispatchGenerations: [PaneKey: UInt64] = [:]
    private var inFlightDispatches: [PaneKey: InFlightDispatch] = [:]

    // MARK: Transport & State Hooks (overridable in tests)

    var agentForPane: @MainActor (PaneKey) -> AgentState? = { pane in
        SessionManager.shared.panes[pane]?.agent
    }

    var isConnected: @MainActor (HostId) -> Bool = { host in
        Core.shared.isConnected(host)
    }

    var submitPrompt: @MainActor (
        _ pane: PaneKey,
        _ text: String,
        _ timeoutMs: UInt64,
        _ completion: @escaping @MainActor @Sendable (Result<Void, Error>) -> Void
    ) -> Void = { pane, text, timeoutMs, completion in
        Core.shared.submitAgentPromptAsync(pane, text: text, timeoutMs: timeoutMs, completion: completion)
    }

    var refreshPaneInfo: @MainActor (PaneKey) -> Void = { pane in
        guard Core.shared.isConnected(pane.host) else { return }
        let epoch = Core.shared.connectionEpoch(for: pane.host)
        Core.shared.requestAsync(
            object: ["PaneInfo": ["pane": pane.number]],
            host: pane.host,
            timeout: 4
        ) { resp in
            guard Core.shared.connectionEpoch(for: pane.host) == epoch,
                  let v = JSON.variant(resp),
                  PaneInfo.singleVariantNames.contains(v.name),
                  let info = PaneInfo(json: v.payload, host: pane.host) else { return }
            SessionManager.shared.paneInfoUpdated(info)
        }
    }

    private init() {}

    func state(for pane: PaneKey) -> PaneQueueState {
        queues[pane] ?? PaneQueueState()
    }

    func enqueueOrSend(
        pane: PaneKey,
        locationLabel: String,
        promptText: String,
        singleLineFallback: String,
        completion: (@MainActor @Sendable (EnqueueResult) -> Void)? = nil
    ) {
        let normalizedPrompt = DiffReviewFormatter.sanitizePromptText(promptText)
        let normalizedSingleLine = DiffReviewFormatter.sanitizePromptText(singleLineFallback)
            .components(separatedBy: .whitespacesAndNewlines)
            .filter { !$0.isEmpty }
            .joined(separator: " ")

        guard !normalizedPrompt.isEmpty else {
            completion?(.rejected("Review comment cannot be empty."))
            return
        }
        guard let agent = agentForPane(pane) else {
            completion?(.rejected("No coding agent is active in this pane."))
            return
        }

        let effectiveSingleLine = normalizedSingleLine.isEmpty
            ? normalizedPrompt.components(separatedBy: .whitespacesAndNewlines).filter { !$0.isEmpty }.joined(separator: " ")
            : normalizedSingleLine

        let item = QueuedReviewPrompt(
            locationLabel: locationLabel,
            promptText: normalizedPrompt,
            singleLineFallback: effectiveSingleLine
        )

        var current = queues[pane] ?? PaneQueueState()
        current.lastAgentName = agent.name

        let isAgentBusy = agent.status == .working || agent.status == .needsInput || agent.permission != nil
        if isAgentBusy || current.isSending || !current.queued.isEmpty {
            guard current.queued.count < Self.maxQueuedPerPane else {
                completion?(.rejected("Review queue is full (max \(Self.maxQueuedPerPane) items)."))
                return
            }
            if isAgentBusy {
                syncBusyBaselineIfNeeded(for: pane, agent: agent)
            }
            current.queued.append(item)
            queues[pane] = current
            completion?(.queued(position: current.queued.count))
            return
        }

        queues[pane] = current
        dispatch(
            item: item,
            for: pane,
            insertAtFrontOnBusy: false,
            clearFailedPrompt: false,
            useSingleLine: false,
            completion: completion
        )
    }

    func dispatchNextIfReady(for pane: PaneKey, allowErrorStatus: Bool = false) {
        var current = queues[pane] ?? PaneQueueState()
        guard !current.isSending,
              !current.isPaused,
              current.failedPrompt == nil,
              !current.queued.isEmpty else { return }
        guard let agent = agentForPane(pane),
              agent.permission == nil,
              agent.status == .idle || agent.status == .done || (allowErrorStatus && agent.status == .error) else {
            return
        }
        let next = current.queued.removeFirst()
        current.lastAgentName = agent.name
        queues[pane] = current
        dispatch(
            item: next,
            for: pane,
            insertAtFrontOnBusy: true,
            clearFailedPrompt: false,
            useSingleLine: false,
            completion: nil
        )
    }

    func pauseQueue(for pane: PaneKey) {
        guard var current = queues[pane], !current.queued.isEmpty else { return }
        current.isPaused = true
        queues[pane] = current
    }

    func resumeQueue(for pane: PaneKey) {
        guard isConnected(pane.host) else { return }
        guard var current = queues[pane], !current.queued.isEmpty else { return }
        current.isPaused = false
        queues[pane] = current
        inFlightDispatches[pane]?.wasPaused = false
        if let agent = agentForPane(pane) {
            lastObservedStatus[pane] = agent.status
            lastObservedPermission[pane] = agent.permission
        }
        dispatchNextIfReady(for: pane, allowErrorStatus: true)
    }

    func sendNextNow(for pane: PaneKey, completion: (@MainActor @Sendable (EnqueueResult) -> Void)? = nil) {
        var current = queues[pane] ?? PaneQueueState()
        guard !current.isSending, !current.queued.isEmpty else { return }
        guard let agent = agentForPane(pane) else {
            completion?(.rejected("No coding agent is active in this pane."))
            return
        }
        let wasPaused = current.isPaused
        let next = current.queued.removeFirst()
        if current.queued.isEmpty {
            current.isPaused = false
        }
        current.lastAgentName = agent.name
        queues[pane] = current
        dispatch(
            item: next,
            for: pane,
            insertAtFrontOnBusy: true,
            clearFailedPrompt: false,
            useSingleLine: false,
            wasPaused: wasPaused,
            completion: completion
        )
    }

    func retryFailedPrompt(
        for pane: PaneKey,
        singleLine: Bool = false,
        completion: (@MainActor @Sendable (EnqueueResult) -> Void)? = nil
    ) {
        var current = queues[pane] ?? PaneQueueState()
        guard !current.isSending, let failed = current.failedPrompt else { return }
        guard let agent = agentForPane(pane) else {
            completion?(.rejected("No coding agent is active in this pane."))
            return
        }
        current.failedPrompt = nil
        current.lastAgentName = agent.name
        queues[pane] = current
        dispatch(
            item: failed.item,
            for: pane,
            insertAtFrontOnBusy: false,
            clearFailedPrompt: true,
            useSingleLine: singleLine,
            completion: completion
        )
    }

    func discardFailedPrompt(for pane: PaneKey) {
        guard var current = queues[pane] else { return }
        current.failedPrompt = nil
        storeOrPrune(current, for: pane)
    }

    func removeQueuedItem(id: UUID, for pane: PaneKey) {
        guard var current = queues[pane] else { return }
        current.queued.removeAll { $0.id == id }
        if current.queued.isEmpty {
            current.isPaused = false
        }
        storeOrPrune(current, for: pane)
    }

    func clearQueue(for pane: PaneKey) {
        guard var current = queues[pane] else { return }
        current.queued.removeAll()
        current.isPaused = false
        storeOrPrune(current, for: pane)
    }

    func handlePaneInfoUpdated(_ info: PaneInfo) {
        let key = info.key
        let oldStatus = lastObservedStatus[key]
        let oldPermission = lastObservedPermission[key] ?? nil
        let newStatus = info.agent?.status
        let newPermission = info.agent?.permission

        lastObservedStatus[key] = newStatus
        lastObservedPermission[key] = newPermission

        if let name = info.agent?.name, var current = queues[key] {
            current.lastAgentName = name
            queues[key] = current
        }

        if newStatus == .error {
            if oldStatus != .error {
                pauseQueue(for: key)
            }
            return
        }

        guard let newStatus, newPermission == nil else { return }
        let becameReadyFromBusy = (oldStatus == .working || oldStatus == .needsInput || oldStatus == .error)
            && (newStatus == .idle || newStatus == .done)
        let clearedPermission = oldPermission != nil
            && (newStatus == .idle || newStatus == .done)
        if becameReadyFromBusy || clearedPermission {
            dispatchNextIfReady(for: key, allowErrorStatus: false)
        }
    }

    func handleDisconnect(host: HostId) {
        let affectedPanes = Set(queues.keys.filter { $0.host == host })
            .union(dispatchGenerations.keys.filter { $0.host == host })
            .union(inFlightDispatches.keys.filter { $0.host == host })
        for pane in affectedPanes {
            dispatchGenerations[pane] = (dispatchGenerations[pane] ?? 0) &+ 1
        }
        var disconnectedCompletions: [@MainActor () -> Void] = []
        for pane in affectedPanes {
            let inFlight = inFlightDispatches.removeValue(forKey: pane)
            var state = queues[pane] ?? PaneQueueState()
            var changed = false
            if !state.queued.isEmpty {
                state.isPaused = true
                changed = true
            } else if state.isPaused {
                state.isPaused = false
                changed = true
            }
            if state.isSending || inFlight != nil {
                state.isSending = false
                if let item = inFlight?.item {
                    state.failedPrompt = FailedReviewPrompt(
                        item: item,
                        errorMessage: "Disconnected",
                        kind: .other
                    )
                }
                changed = true
                if let completion = inFlight?.completion {
                    disconnectedCompletions.append { completion(.rejected("Disconnected")) }
                }
            }
            if changed {
                queues[pane] = state
            }
        }
        lastObservedStatus = lastObservedStatus.filter { $0.key.host != host }
        lastObservedPermission = lastObservedPermission.filter { $0.key.host != host }
        lastRefreshRequestAt = lastRefreshRequestAt.filter { $0.key.host != host }
        for notify in disconnectedCompletions {
            notify()
        }
    }

    func clearHost(_ host: HostId) {
        let affectedPanes = Set(queues.keys.filter { $0.host == host })
            .union(dispatchGenerations.keys.filter { $0.host == host })
            .union(inFlightDispatches.keys.filter { $0.host == host })
        var removedCompletions: [@MainActor () -> Void] = []
        for pane in affectedPanes {
            dispatchGenerations[pane] = (dispatchGenerations[pane] ?? 0) &+ 1
            if let completion = inFlightDispatches.removeValue(forKey: pane)?.completion {
                removedCompletions.append { completion(.rejected("Host removed")) }
            }
            queues.removeValue(forKey: pane)
        }
        lastObservedStatus = lastObservedStatus.filter { $0.key.host != host }
        lastObservedPermission = lastObservedPermission.filter { $0.key.host != host }
        lastRefreshRequestAt = lastRefreshRequestAt.filter { $0.key.host != host }
        for notify in removedCompletions {
            notify()
        }
    }

    func clearPane(_ pane: PaneKey) {
        dispatchGenerations[pane] = (dispatchGenerations[pane] ?? 0) &+ 1
        let inFlight = inFlightDispatches.removeValue(forKey: pane)
        queues.removeValue(forKey: pane)
        lastObservedStatus.removeValue(forKey: pane)
        lastObservedPermission.removeValue(forKey: pane)
        lastRefreshRequestAt.removeValue(forKey: pane)
        inFlight?.completion?(.rejected("Pane closed"))
    }

    func resetAllForTesting() {
        queues.removeAll()
        dispatchGenerations.removeAll()
        inFlightDispatches.removeAll()
        lastObservedStatus.removeAll()
        lastObservedPermission.removeAll()
        lastRefreshRequestAt.removeAll()
    }

    // MARK: Internals

    private func syncBusyBaselineIfNeeded(for pane: PaneKey, agent: AgentState) {
        let recordedStatus = lastObservedStatus[pane]
        let recordedIsBusy = recordedStatus == .working || recordedStatus == .needsInput
        if !recordedIsBusy {
            lastObservedStatus[pane] = agent.status
        }
        if agent.permission != nil, lastObservedPermission[pane] != agent.permission {
            lastObservedPermission[pane] = agent.permission
        }
    }

    private func dispatch(
        item: QueuedReviewPrompt,
        for pane: PaneKey,
        insertAtFrontOnBusy: Bool,
        clearFailedPrompt: Bool,
        useSingleLine: Bool,
        wasPaused: Bool = false,
        completion: (@MainActor @Sendable (EnqueueResult) -> Void)?
    ) {
        let gen = dispatchGenerations[pane] ?? 0
        var current = queues[pane] ?? PaneQueueState()
        current.isSending = true
        if clearFailedPrompt {
            current.failedPrompt = nil
        }
        queues[pane] = current
        inFlightDispatches[pane] = InFlightDispatch(item: item, wasPaused: wasPaused, completion: completion)

        let text = useSingleLine ? item.singleLineFallback : item.promptText
        submitPrompt(pane, text, AgentStreamStore.defaultPromptTimeoutMs) { [weak self] result in
            guard let self, (self.dispatchGenerations[pane] ?? 0) == gen else { return }
            let inFlight = self.inFlightDispatches.removeValue(forKey: pane)
            var state = self.queues[pane] ?? PaneQueueState()
            state.isSending = false

            switch result {
            case .success:
                state.lastSuccessAt = Date()
                if state.queued.isEmpty {
                    state.isPaused = false
                }
                if let name = self.agentForPane(pane)?.name {
                    state.lastAgentName = name
                }
                self.queues[pane] = state
                completion?(.sent)
            case .failure(let error):
                let message = error.localizedDescription
                let classification = Self.classifyDaemonError(message)
                if classification.isBusy {
                    if insertAtFrontOnBusy {
                        state.queued.insert(item, at: 0)
                        if inFlight?.wasPaused == true {
                            state.isPaused = true
                        }
                    } else if state.queued.count < Self.maxQueuedPerPane {
                        state.queued.append(item)
                    } else {
                        state.failedPrompt = FailedReviewPrompt(
                            item: item,
                            errorMessage: "Review queue is full",
                            kind: .other
                        )
                        self.queues[pane] = state
                        completion?(.rejected("Review queue is full"))
                        return
                    }
                    self.queues[pane] = state
                    let knownAgent = self.agentForPane(pane)
                    let knownIsBusy = knownAgent.map {
                        $0.status == .working || $0.status == .needsInput || $0.permission != nil
                    } ?? false
                    if let knownAgent, knownIsBusy {
                        self.syncBusyBaselineIfNeeded(for: pane, agent: knownAgent)
                    } else {
                        self.schedulePaneInfoRefresh(for: pane)
                    }
                    let pos = state.queued.firstIndex(where: { $0.id == item.id }).map { $0 + 1 } ?? state.queued.count
                    completion?(.queued(position: pos))
                } else {
                    state.failedPrompt = FailedReviewPrompt(
                        item: item,
                        errorMessage: message,
                        kind: classification.kind
                    )
                    if state.queued.isEmpty {
                        state.isPaused = false
                    }
                    self.queues[pane] = state
                    completion?(.rejected(message))
                }
            }
        }
    }

    private func schedulePaneInfoRefresh(for pane: PaneKey) {
        let now = Date()
        if let prev = lastRefreshRequestAt[pane], now.timeIntervalSince(prev) < 0.75 {
            return
        }
        lastRefreshRequestAt[pane] = now
        refreshPaneInfo(pane)
    }

    private func storeOrPrune(_ state: PaneQueueState, for pane: PaneKey) {
        var normalized = state
        if normalized.queued.isEmpty && !normalized.isSending {
            normalized.isPaused = false
        }
        if normalized.queued.isEmpty && !normalized.isSending && normalized.failedPrompt == nil && normalized.lastSuccessAt == nil {
            queues.removeValue(forKey: pane)
        } else {
            queues[pane] = normalized
        }
    }

    nonisolated static func classifyDaemonError(_ error: String) -> (isBusy: Bool, kind: FailureKind) {
        let lower = error.lowercased()
        if lower.contains("agent is working")
            || lower.contains("agent needs input")
            || lower.contains("input request") {
            return (true, .other)
        }
        if lower.contains("bracketed paste") {
            return (false, .bracketedPaste)
        }
        if lower.contains("already pending") {
            return (false, .alreadyPending)
        }
        if lower.contains("not ready for an agent prompt") {
            return (false, .notReady)
        }
        if lower.contains("shell, not an agent") {
            return (false, .shellForeground)
        }
        return (false, .other)
    }
}
