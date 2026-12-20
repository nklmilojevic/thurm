import AppKit
import Combine
import Observation
import SwiftUI

// MARK: - Pure State Machine

/// Urgency tier for agents eligible for the Bring-to-the-Middle overlay stack.
enum WaitingAgentKind: Int, Comparable, Sendable {
    case question = 1
    case permission = 2

    static func < (lhs: WaitingAgentKind, rhs: WaitingAgentKind) -> Bool {
        lhs.rawValue < rhs.rawValue
    }

    var badgeLabel: String {
        switch self {
        case .permission: return "Permission"
        case .question: return "Needs Input"
        }
    }
}

/// Stable identity for one waiting prompt so deferring suppresses only the same prompt,
/// and a new prompt on the same pane surfaces again.
struct WaitingPromptIdentity: Hashable, Sendable {
    enum Kind: Hashable, Sendable {
        case permission(UInt64)
        case question(updatedAtMs: UInt64?, detail: String)
    }

    let pane: PaneKey
    let kind: Kind
}

/// Snapshot of a waiting agent pane evaluated by `BringToMiddleState`.
struct WaitingAgentCandidate: Equatable, Identifiable, Sendable {
    var id: PaneKey { pane }
    let pane: PaneKey
    let kind: WaitingAgentKind
    let promptIdentity: WaitingPromptIdentity
    let waitingSince: Date
    /// True when the pane is NOT currently visible in the active tab of the frontmost window.
    let isBackground: Bool
    let prompt: PermissionPrompt?
    let hostLabel: String?
    let tabTitle: String?
    let agentName: String
    let title: String
    let detail: String

    func waitAgeLabel(now: Date = Date()) -> String {
        let seconds = max(0, now.timeIntervalSince(waitingSince))
        if seconds < 1 { return "now" }
        if seconds < 60 { return "\(Int(seconds))s" }
        if seconds < 3600 { return "\(Int(seconds / 60))m" }
        if seconds < 86400 { return "\(Int(seconds / 3600))h" }
        return "\(Int(seconds / 86400))d"
    }
}

/// Clamped configuration slice consumed by `BringToMiddleState`.
struct BringToMiddleConfig: Equatable, Sendable {
    static let minPauseMs: UInt64 = 200
    static let maxPauseMs: UInt64 = 5000
    static let defaultPauseMs: UInt64 = 800

    let enabled: Bool
    let pauseMs: UInt64

    init(enabled: Bool = true, pauseMs: UInt64 = defaultPauseMs) {
        self.enabled = enabled
        self.pauseMs = min(max(pauseMs, Self.minPauseMs), Self.maxPauseMs)
    }

    var pauseInterval: TimeInterval {
        Double(pauseMs) / 1000.0
    }
}

/// Result of invoking `Peek Next Waiting Agent` (`⇧⌘U`).
enum PeekWaitingAction: Equatable, Sendable {
    case none
    case focusDirectly(PaneKey)
    case showOverlay(PaneKey)
}

/// Pure, deterministic state machine for Bring-to-the-Middle typing-pause gating,
/// urgency stacking, peeking-card promotion, Esc deferral, and `⇧⌘U` peeking.
struct BringToMiddleState: Equatable, Sendable {
    private(set) var stack: [WaitingAgentCandidate] = []
    private(set) var pending: [WaitingAgentCandidate] = []
    private(set) var deferredIdentities: Set<WaitingPromptIdentity> = []
    private(set) var pinnedFrontPane: PaneKey?
    private(set) var lastTypingAt: Date?
    private(set) var firstSeenAt: [WaitingPromptIdentity: Date] = [:]

    var frontCard: WaitingAgentCandidate? { stack.first }

    /// Records the timestamp of user typing so newly waiting agents wait for a typing pause.
    mutating func recordUserTyping(at now: Date) {
        if let lastTypingAt, now < lastTypingAt { return }
        lastTypingAt = now
    }

    private static let pauseEpsilon: TimeInterval = 1e-6

    /// Remaining delay until `pending` cards may surface, or `nil` when no flush timer is needed.
    func nextFlushDelay(now: Date, config: BringToMiddleConfig) -> TimeInterval? {
        guard config.enabled, !pending.isEmpty else { return nil }
        guard let lastTypingAt else { return 0 }
        let elapsed = now.timeIntervalSince(lastTypingAt)
        if elapsed + Self.pauseEpsilon >= config.pauseInterval { return 0 }
        return max(0, config.pauseInterval - elapsed)
    }

    /// Applies updated config. Disabling clears visible cards and pending queue while keeping
    /// `deferredIdentities` so re-enabling does not re-pop deferred prompts.
    mutating func updateConfig(_ config: BringToMiddleConfig) {
        if !config.enabled {
            stack.removeAll()
            pending.removeAll()
            pinnedFrontPane = nil
        }
    }

    /// Reconciles the state machine against the latest snapshot of all waiting agent panes.
    /// Returns the delay (in seconds) before the single coalesced typing-pause timer should fire,
    /// or `nil` if no timer is needed.
    @discardableResult
    mutating func reconcile(
        candidates rawCandidates: [WaitingAgentCandidate],
        now: Date,
        config: BringToMiddleConfig
    ) -> TimeInterval? {
        let normalized = rawCandidates.map { candidate -> WaitingAgentCandidate in
            let stableSince = firstSeenAt[candidate.promptIdentity] ?? candidate.waitingSince
            if firstSeenAt[candidate.promptIdentity] == nil {
                firstSeenAt[candidate.promptIdentity] = stableSince
            }
            if stableSince != candidate.waitingSince {
                return WaitingAgentCandidate(
                    pane: candidate.pane,
                    kind: candidate.kind,
                    promptIdentity: candidate.promptIdentity,
                    waitingSince: stableSince,
                    isBackground: candidate.isBackground,
                    prompt: candidate.prompt,
                    hostLabel: candidate.hostLabel,
                    tabTitle: candidate.tabTitle,
                    agentName: candidate.agentName,
                    title: candidate.title,
                    detail: candidate.detail
                )
            }
            return candidate
        }

        let liveIdentities = Set(normalized.map(\.promptIdentity))
        firstSeenAt = firstSeenAt.filter { liveIdentities.contains($0.key) }
        deferredIdentities = deferredIdentities.filter { liveIdentities.contains($0) }

        guard config.enabled else {
            stack.removeAll()
            pending.removeAll()
            pinnedFrontPane = nil
            return nil
        }

        let eligibleByPane: [PaneKey: WaitingAgentCandidate] = Dictionary(
            uniqueKeysWithValues: normalized
                .filter { $0.isBackground && !deferredIdentities.contains($0.promptIdentity) }
                .map { ($0.pane, $0) }
        )

        let existingStackPanes = Set(stack.map(\.pane))
        var nextStack: [WaitingAgentCandidate] = []
        for card in stack {
            if let fresh = eligibleByPane[card.pane] {
                nextStack.append(fresh)
            }
        }

        let paused = isTypingPauseActive(now: now, config: config)
        var nextPending: [WaitingAgentCandidate] = []

        for candidate in eligibleByPane.values where !existingStackPanes.contains(candidate.pane) {
            if paused {
                nextPending.append(candidate)
            } else {
                nextStack.append(candidate)
            }
        }

        if let pinned = pinnedFrontPane, !nextStack.contains(where: { $0.pane == pinned }) {
            pinnedFrontPane = nil
        }

        stack = Self.sortStack(nextStack, pinnedFrontPane: pinnedFrontPane)
        pending = Self.sortStack(nextPending, pinnedFrontPane: nil)
        return nextFlushDelay(now: now, config: config)
    }

    /// Moves pending cards into `stack` if the typing pause has elapsed.
    @discardableResult
    mutating func flushPending(now: Date, config: BringToMiddleConfig) -> Bool {
        guard config.enabled, !pending.isEmpty else { return false }
        guard !isTypingPauseActive(now: now, config: config) else { return false }
        var combined = stack
        let existing = Set(combined.map(\.pane))
        for candidate in pending where !existing.contains(candidate.pane) && !deferredIdentities.contains(candidate.promptIdentity) {
            combined.append(candidate)
        }
        pending.removeAll()
        stack = Self.sortStack(combined, pinnedFrontPane: pinnedFrontPane)
        return true
    }

    /// Promotes a peeking card to the front of the stack.
    mutating func promote(pane: PaneKey) {
        guard stack.contains(where: { $0.pane == pane }) else { return }
        pinnedFrontPane = pane
        stack = Self.sortStack(stack, pinnedFrontPane: pane)
    }

    /// Defers the front card to `AgentAttentionInbox`, suppressing the same prompt identity
    /// until a new prompt identity arrives on that pane.
    @discardableResult
    mutating func deferFront() -> WaitingAgentCandidate? {
        guard !stack.isEmpty else { return nil }
        let card = stack.removeFirst()
        deferredIdentities.insert(card.promptIdentity)
        pending.removeAll { $0.pane == card.pane }
        if pinnedFrontPane == card.pane {
            pinnedFrontPane = nil
        }
        stack = Self.sortStack(stack, pinnedFrontPane: pinnedFrontPane)
        return card
    }

    /// Removes a pane from both the visible stack and pending queue (on resolution, close, or focus).
    mutating func removePane(_ pane: PaneKey) {
        stack.removeAll { $0.pane == pane }
        pending.removeAll { $0.pane == pane }
        if pinnedFrontPane == pane {
            pinnedFrontPane = nil
        }
        stack = Self.sortStack(stack, pinnedFrontPane: pinnedFrontPane)
    }

    /// Selects the longest-waiting unresolved agent across all tabs/hosts, including previously
    /// deferred prompts.
    static func pickNextWaiting(from candidates: [WaitingAgentCandidate]) -> WaitingAgentCandidate? {
        candidates.min { a, b in
            if a.waitingSince != b.waitingSince {
                return a.waitingSince < b.waitingSince
            }
            if a.kind != b.kind {
                return a.kind > b.kind
            }
            if a.pane.host != b.pane.host {
                return a.pane.host < b.pane.host
            }
            return a.pane.id < b.pane.id
        }
    }

    /// Executes `Peek Next Waiting Agent` (`⇧⌘U`), bypassing typing pause and prior deferrals.
    mutating func peekNextWaiting(from candidates: [WaitingAgentCandidate], now: Date) -> PeekWaitingAction {
        guard let target = Self.pickNextWaiting(from: candidates) else {
            return .none
        }
        if firstSeenAt[target.promptIdentity] == nil {
            firstSeenAt[target.promptIdentity] = target.waitingSince
        }
        if !target.isBackground {
            removePane(target.pane)
            return .focusDirectly(target.pane)
        }
        deferredIdentities.remove(target.promptIdentity)
        pending.removeAll { $0.pane == target.pane }
        var nextStack = stack.filter { $0.pane != target.pane }
        let stableSince = firstSeenAt[target.promptIdentity] ?? target.waitingSince
        let resolved = WaitingAgentCandidate(
            pane: target.pane,
            kind: target.kind,
            promptIdentity: target.promptIdentity,
            waitingSince: stableSince,
            isBackground: true,
            prompt: target.prompt,
            hostLabel: target.hostLabel,
            tabTitle: target.tabTitle,
            agentName: target.agentName,
            title: target.title,
            detail: target.detail
        )
        nextStack.append(resolved)
        pinnedFrontPane = resolved.pane
        stack = Self.sortStack(nextStack, pinnedFrontPane: resolved.pane)
        return .showOverlay(resolved.pane)
    }

    /// Builds a `WaitingAgentCandidate` from a `PaneInfo` and optional cached prompt.
    /// Returns `nil` when the pane is dead or not in a waiting (`.permission` / `.question`) state.
    static func candidate(
        info: PaneInfo,
        cachedPrompt: PermissionPrompt?,
        hostLabel: String?,
        tabTitle: String?,
        isBackground: Bool,
        now: Date
    ) -> WaitingAgentCandidate? {
        guard info.alive, let agent = info.agent else { return nil }
        let detail = agent.statusDetail(blockedKind: info.blockedKind)
        let title = agent.title(paneTitle: info.title, cwd: info.cwd)
        let sinceDate: Date = {
            if let ms = agent.updatedAtMs, ms > 0 {
                return Date(timeIntervalSince1970: Double(ms) / 1000.0)
            }
            if let received = cachedPrompt?.receivedAt {
                return received
            }
            return now
        }()

        if agent.permission != nil
            || cachedPrompt != nil
            || (agent.status == .needsInput && info.blockedKind == .permission)
        {
            let resolvedPrompt: PermissionPrompt?
            let promptId: UInt64
            if let permId = agent.permission {
                promptId = permId
                if let cachedPrompt, cachedPrompt.id == permId {
                    resolvedPrompt = cachedPrompt
                } else {
                    resolvedPrompt = PermissionPrompt(
                        pane: info.key,
                        id: permId,
                        title: agent.name,
                        body: detail,
                        verbatimRequest: nil,
                        receivedAt: sinceDate
                    )
                }
            } else if let cachedPrompt {
                promptId = cachedPrompt.id
                resolvedPrompt = cachedPrompt
            } else {
                // OSC 7501 blocked=permission without a numeric daemon prompt id.
                promptId = 0
                resolvedPrompt = nil
            }
            return WaitingAgentCandidate(
                pane: info.key,
                kind: .permission,
                promptIdentity: WaitingPromptIdentity(pane: info.key, kind: .permission(promptId)),
                waitingSince: sinceDate,
                isBackground: isBackground,
                prompt: resolvedPrompt,
                hostLabel: hostLabel,
                tabTitle: tabTitle,
                agentName: agent.name,
                title: title,
                detail: detail
            )
        }

        if agent.status == .needsInput || info.blockedKind == .question {
            return WaitingAgentCandidate(
                pane: info.key,
                kind: .question,
                promptIdentity: WaitingPromptIdentity(
                    pane: info.key,
                    kind: .question(updatedAtMs: agent.updatedAtMs, detail: detail)
                ),
                waitingSince: sinceDate,
                isBackground: isBackground,
                prompt: nil,
                hostLabel: hostLabel,
                tabTitle: tabTitle,
                agentName: agent.name,
                title: title,
                detail: detail
            )
        }

        return nil
    }

    private func isTypingPauseActive(now: Date, config: BringToMiddleConfig) -> Bool {
        guard let lastTypingAt else { return false }
        return now.timeIntervalSince(lastTypingAt) + Self.pauseEpsilon < config.pauseInterval
    }

    private static func sortStack(
        _ cards: [WaitingAgentCandidate],
        pinnedFrontPane: PaneKey?
    ) -> [WaitingAgentCandidate] {
        cards.sorted { a, b in
            if let pinnedFrontPane {
                if a.pane == pinnedFrontPane && b.pane != pinnedFrontPane { return true }
                if b.pane == pinnedFrontPane && a.pane != pinnedFrontPane { return false }
            }
            if a.kind != b.kind {
                return a.kind > b.kind
            }
            if a.waitingSince != b.waitingSince {
                return a.waitingSince < b.waitingSince
            }
            if a.pane.host != b.pane.host {
                return a.pane.host < b.pane.host
            }
            return a.pane.id < b.pane.id
        }
    }
}

// MARK: - Isolated Draft State & Coordinator

/// Isolated reply text draft for `.question` cards so typing never invalidates the overlay stack.
@MainActor
@Observable
final class WaitingAgentReplyDraftState {
    var text: String = ""
}

@MainActor
@Observable
final class WaitingAgentOverlayModel {
    private(set) var stack: [WaitingAgentCandidate] = []
    var chrome: ChromeColors
    var dockState = InlinePermissionDock.DockState()
    var now: Date = Date()
    var replyError: String?
    var isSendingReply = false
    let replyDraft = WaitingAgentReplyDraftState()

    var frontCard: WaitingAgentCandidate? { stack.first }

    init(chrome: ChromeColors) {
        self.chrome = chrome
    }

    func adoptStack(_ next: [WaitingAgentCandidate], now: Date) {
        let prevIdentity = stack.first?.promptIdentity
        let nextIdentity = next.first?.promptIdentity
        if stack != next {
            stack = next
        }
        self.now = now
        if prevIdentity != nextIdentity {
            replyDraft.text = ""
            replyError = nil
            isSendingReply = false
            if case .permission(let permId)? = nextIdentity?.kind, let pane = next.first?.pane {
                dockState.adopt(PromptIdentity(pane: pane, id: permId))
            } else {
                dockState.adopt(nil)
            }
        }
    }
}

@MainActor
final class BringToMiddleCoordinator {
    static let shared = BringToMiddleCoordinator()

    private(set) var state = BringToMiddleState()
    let model: WaitingAgentOverlayModel
    private nonisolated(unsafe) var flushWorkItem: DispatchWorkItem?
    private nonisolated(unsafe) var ageTimer: Timer?
    private var storeObserver: AnyCancellable?
    private var lastAnnouncedFrontIdentity: WaitingPromptIdentity?
    private var overlayHeldFocus = false

    /// Posts a high-priority VoiceOver announcement; overridable in unit tests.
    var announcementPoster: @MainActor (String) -> Void = { message in
        guard !message.isEmpty, let app = NSApp else { return }
        NSAccessibility.post(
            element: app,
            notification: .announcementRequested,
            userInfo: [
                .announcement: message,
                .priority: NSAccessibilityPriorityLevel.high.rawValue,
            ]
        )
    }

    init() {
        self.model = WaitingAgentOverlayModel(chrome: TerminalView.currentChromeColors())
        storeObserver = PendingPermissionStore.shared.objectWillChange.sink { [weak self] _ in
            DispatchQueue.main.async {
                MainActor.assumeIsolated {
                    self?.refresh()
                }
            }
        }
    }

    deinit {
        flushWorkItem?.cancel()
        ageTimer?.invalidate()
    }

    private var currentConfig: BringToMiddleConfig {
        let cfg = SessionManager.shared.config
        return BringToMiddleConfig(
            enabled: cfg.bringToMiddle,
            pauseMs: cfg.bringToMiddlePauseMs
        )
    }

    private var activeController: TerminalWindowController? {
        guard let c = SessionManager.shared.currentRegularController, !c.isClosed else { return nil }
        return c
    }

    func recordUserTyping(at now: Date = Date()) {
        state.recordUserTyping(at: now)
        if let delay = state.nextFlushDelay(now: now, config: currentConfig) {
            scheduleFlush(after: delay)
        }
    }

    func applyConfig() {
        model.chrome = TerminalView.currentChromeColors()
        let cfg = currentConfig
        state.updateConfig(cfg)
        if !cfg.enabled {
            cancelFlushTimer()
            syncUI(now: Date(), restoreFocusIfEmptied: true)
        } else {
            refresh()
        }
    }

    func refresh(now: Date = Date()) {
        let cfg = currentConfig
        let candidates = gatherCandidates(now: now)
        let delay = state.reconcile(candidates: candidates, now: now, config: cfg)
        if let delay {
            scheduleFlush(after: delay)
        } else {
            cancelFlushTimer()
        }
        syncUI(now: now, restoreFocusIfEmptied: true)
    }

    func paneClosedOrExited(_ pane: PaneKey) {
        let hadPane = state.stack.contains(where: { $0.pane == pane })
            || state.pending.contains(where: { $0.pane == pane })
        state.removePane(pane)
        if hadPane {
            syncUI(now: Date(), restoreFocusIfEmptied: true)
        }
    }

    func promote(pane: PaneKey) {
        state.promote(pane: pane)
        if let front = state.frontCard {
            announcementPoster("Showing \(front.agentName): \(front.kind.badgeLabel)")
        }
        syncUI(now: Date(), restoreFocusIfEmptied: false)
    }

    func deferFront(restoreFocus: Bool = true) {
        guard let deferred = state.deferFront() else { return }
        announcementPoster("Deferred \(deferred.agentName) to Attention Inbox")
        if AgentAttentionInboxController.shared.isVisible {
            AgentAttentionInboxController.shared.refreshItems()
        }
        syncUI(now: Date(), restoreFocusIfEmptied: restoreFocus)
    }

    func jumpToFront() {
        guard let front = state.frontCard else { return }
        jumpToPane(front.pane)
    }

    func jumpToPane(_ pane: PaneKey) {
        let origin = activeController
        state.removePane(pane)
        syncUI(now: Date(), restoreFocusIfEmptied: false)
        SessionManager.shared.focusPane(pane, activate: true, from: origin)
    }

    func peekNextWaiting(from host: TerminalWindowController? = nil) {
        let now = Date()
        let candidates = gatherCandidates(now: now)
        let action = state.peekNextWaiting(from: candidates, now: now)
        switch action {
        case .none:
            return
        case .focusDirectly(let pane):
            syncUI(now: now, restoreFocusIfEmptied: false)
            SessionManager.shared.focusPane(pane, activate: true, from: host ?? activeController)
        case .showOverlay(let pane):
            cancelFlushTimer()
            if let front = state.frontCard, front.pane == pane {
                announcementPoster("Peeking \(front.agentName): \(front.kind.badgeLabel)")
            }
            syncUI(now: now, restoreFocusIfEmptied: false)
        }
    }

    func handleFocusChanged() {
        refresh()
    }

    func handleReplySubmission() {
        guard let front = state.frontCard, front.kind == .question else { return }
        let trimmed = model.replyDraft.text.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty, !model.isSendingReply else { return }
        model.isSendingReply = true
        model.replyError = nil
        let targetPane = front.pane
        let expectedIdentity = front.promptIdentity
        Core.shared.submitAgentPromptAsync(targetPane, text: trimmed) { [weak self] result in
            guard let self else { return }
            self.model.isSendingReply = false
            switch result {
            case .success:
                if self.model.frontCard?.promptIdentity == expectedIdentity {
                    self.model.replyDraft.text = ""
                    self.model.replyError = nil
                }
                self.announcementPoster("Reply sent to \(front.agentName)")
                self.state.removePane(targetPane)
                self.syncUI(now: Date(), restoreFocusIfEmptied: true)
            case .failure(let error):
                if self.model.frontCard?.promptIdentity == expectedIdentity {
                    self.model.replyError = error.localizedDescription
                }
            }
        }
    }

    func noteOverlayFocusChanged(_ wantsFocus: Bool) {
        overlayHeldFocus = wantsFocus
    }

    /// Handles `Esc` when the overlay stack is visible over the active tab.
    /// Returns true if the event was consumed to defer the front card.
    func handleEscapeKey(in window: NSWindow) -> Bool {
        guard !state.stack.isEmpty,
              window.attachedSheet == nil,
              !AgentAttentionInboxController.shared.isVisible
        else { return false }
        if let tv = window.firstResponder as? NSTextView, tv.hasMarkedText() {
            return false
        }
        // If InlinePermissionDock's deny-reason editor is open, let it close first.
        if model.dockState.denyReasonOpen {
            return false
        }
        deferFront(restoreFocus: true)
        return true
    }

    private func gatherCandidates(now: Date) -> [WaitingAgentCandidate] {
        let controller = activeController
        let visiblePanes: Set<PaneKey> = controller.map { Set($0.selectedTab.content.visiblePaneIds) } ?? []
        let agentEntries = SessionManager.shared.agentPanes(first: controller)
        let panes = SessionManager.shared.panes
        var out: [WaitingAgentCandidate] = []
        out.reserveCapacity(agentEntries.count)
        for entry in agentEntries {
            let tabTitle = entry.tab?.displayTitle(panes: panes) ?? entry.hidden?.name
            let cachedPrompt = PendingPermissionStore.shared.prompts[entry.pane]
            let isBackground = !visiblePanes.contains(entry.pane)
            if let candidate = WaitingAgentStateFactory.make(
                info: entry.info,
                cachedPrompt: cachedPrompt,
                hostLabel: entry.hostLabel,
                tabTitle: tabTitle,
                isBackground: isBackground,
                now: now
            ) {
                out.append(candidate)
            }
        }
        return out
    }

    private func scheduleFlush(after delay: TimeInterval) {
        cancelFlushTimer()
        let item = DispatchWorkItem { [weak self] in
            Task { @MainActor [weak self] in
                guard let self else { return }
                self.flushWorkItem = nil
                let now = Date()
                let cfg = self.currentConfig
                let candidates = self.gatherCandidates(now: now)
                _ = self.state.reconcile(candidates: candidates, now: now, config: cfg)
                if self.state.flushPending(now: now, config: cfg) {
                    self.syncUI(now: now, restoreFocusIfEmptied: false)
                } else if let remaining = self.state.nextFlushDelay(now: now, config: cfg) {
                    self.scheduleFlush(after: remaining)
                }
            }
        }
        flushWorkItem = item
        DispatchQueue.main.asyncAfter(deadline: .now() + max(0.01, delay), execute: item)
    }

    private func cancelFlushTimer() {
        flushWorkItem?.cancel()
        flushWorkItem = nil
    }

    private func syncUI(now: Date, restoreFocusIfEmptied: Bool) {
        let stack = state.stack
        let wasEmpty = model.stack.isEmpty
        model.adoptStack(stack, now: now)

        if let front = stack.first {
            if front.promptIdentity != lastAnnouncedFrontIdentity {
                lastAnnouncedFrontIdentity = front.promptIdentity
                let location = front.tabTitle ?? front.hostLabel ?? "background tab"
                announcementPoster("\(front.agentName) needs \(front.kind.badgeLabel.lowercased()) in \(location)")
            }
            startAgeTimerIfNeeded()
        } else {
            lastAnnouncedFrontIdentity = nil
            stopAgeTimer()
        }

        for c in SessionManager.shared.liveControllers {
            if c === activeController {
                c.syncWaitingAgentOverlay(visible: !stack.isEmpty)
            } else {
                c.syncWaitingAgentOverlay(visible: false)
            }
        }

        if stack.isEmpty, !wasEmpty, restoreFocusIfEmptied, overlayHeldFocus {
            overlayHeldFocus = false
            if let c = activeController, !c.isClosed {
                c.content.focus(c.content.focusedPane)
            }
        } else if stack.isEmpty {
            overlayHeldFocus = false
        }
    }

    private func startAgeTimerIfNeeded() {
        guard ageTimer == nil else { return }
        let timer = Timer(timeInterval: 1.0, repeats: true) { [weak self] _ in
            MainActor.assumeIsolated {
                guard let self, !self.state.stack.isEmpty else {
                    self?.stopAgeTimer()
                    return
                }
                self.model.now = Date()
            }
        }
        RunLoop.main.add(timer, forMode: .common)
        ageTimer = timer
    }

    private func stopAgeTimer() {
        ageTimer?.invalidate()
        ageTimer = nil
    }
}

private enum WaitingAgentStateFactory {
    static func make(
        info: PaneInfo,
        cachedPrompt: PermissionPrompt?,
        hostLabel: String?,
        tabTitle: String?,
        isBackground: Bool,
        now: Date
    ) -> WaitingAgentCandidate? {
        BringToMiddleState.candidate(
            info: info,
            cachedPrompt: cachedPrompt,
            hostLabel: hostLabel,
            tabTitle: tabTitle,
            isBackground: isBackground,
            now: now
        )
    }
}

// MARK: - AppKit Overlay Host View

@MainActor
final class WaitingAgentOverlayHostView: NSView {
    private let hostingView: DockIntrinsicTrackingHostingView<WaitingAgentOverlayStackView>
    private let coordinator: BringToMiddleCoordinator
    private let backdropClickView = BackdropDeferView()

    init(coordinator: BringToMiddleCoordinator) {
        self.coordinator = coordinator
        self.hostingView = DockIntrinsicTrackingHostingView(
            rootView: WaitingAgentOverlayStackView(
                model: coordinator.model,
                onPromote: { coordinator.promote(pane: $0) },
                onDefer: { coordinator.deferFront(restoreFocus: true) },
                onJump: { coordinator.jumpToFront() },
                onSubmitReply: { coordinator.handleReplySubmission() },
                onFocusRequested: { coordinator.noteOverlayFocusChanged($0) }
            )
        )
        super.init(frame: .zero)
        wantsLayer = true
        backdropClickView.onClick = { [weak coordinator] in
            coordinator?.deferFront(restoreFocus: true)
        }
        hostingView.sizingOptions = [.intrinsicContentSize]
        hostingView.onIntrinsicSizeChanged = { [weak self] in
            self?.needsLayout = true
        }
        addSubview(backdropClickView)
        addSubview(hostingView)
    }

    required init?(coder: NSCoder) {
        fatalError("init(coder:) is not supported")
    }

    override var isFlipped: Bool { true }
    override func acceptsFirstMouse(for event: NSEvent?) -> Bool { true }

    override func layout() {
        super.layout()
        backdropClickView.frame = bounds
        let maxWidth = min(560, max(280, bounds.width - 48))
        let maxHeight = max(120, bounds.height - 48)
        hostingView.frame = NSRect(x: 0, y: 0, width: maxWidth, height: maxHeight)
        hostingView.layoutSubtreeIfNeeded()
        let fit = hostingView.fittingSize
        let width = min(maxWidth, max(280, ceil(fit.width)))
        let height = min(maxHeight, max(0, ceil(fit.height)))
        let x = floor((bounds.width - width) / 2)
        let y = floor(max(24, (bounds.height - height) * 0.34))
        hostingView.frame = NSRect(x: x, y: y, width: width, height: height)
    }

    func refreshLayout() {
        needsLayout = true
        layoutSubtreeIfNeeded()
    }

    /// Transparent click-catcher behind the card stack: clicking outside defers the front card
    /// without dimming the terminal window.
    private final class BackdropDeferView: NSView {
        var onClick: (() -> Void)?
        override func mouseDown(with event: NSEvent) {
            onClick?()
        }
    }
}

// MARK: - SwiftUI Overlay Stack View

struct WaitingAgentOverlayStackView: View {
    @Bindable var model: WaitingAgentOverlayModel
    @ObservedObject var permissionStore = PendingPermissionStore.shared
    let onPromote: (PaneKey) -> Void
    let onDefer: () -> Void
    let onJump: () -> Void
    let onSubmitReply: () -> Void
    let onFocusRequested: (Bool) -> Void

    @FocusState private var replyFocused: Bool

    private func color(_ rgba: ChromeRGBA) -> Color {
        Color(nsColor: NSColor(chrome: rgba))
    }

    private var warningColor: Color {
        model.chrome.warning.map(color) ?? .orange
    }

    private var accentColor: Color {
        model.chrome.accent.map(color) ?? .accentColor
    }

    private var dangerColor: Color {
        model.chrome.danger.map(color) ?? .red
    }

    var body: some View {
        let stack = model.stack
        if let front = stack.first {
            let peeking = Array(stack.dropFirst().prefix(3)).reversed()
            VStack(spacing: -8) {
                ForEach(Array(peeking.enumerated()), id: \.element.id) { idx, card in
                    let depth = peeking.count - idx
                    peekingHeader(for: card, depth: depth)
                        .padding(.horizontal, CGFloat(depth * 10))
                        .zIndex(Double(idx))
                }
                frontCardView(for: front, stackCount: stack.count)
                    .zIndex(10)
            }
            .frame(maxWidth: 540)
            .accessibilityElement(children: .contain)
            .accessibilityLabel("Waiting agent prompt stack")
        }
    }

    private func peekingHeader(for card: WaitingAgentCandidate, depth: Int) -> some View {
        let shape = RoundedRectangle(cornerRadius: 10, style: .continuous)
        let tint = card.kind == .permission ? warningColor : accentColor
        return Button {
            onPromote(card.pane)
        } label: {
            HStack(spacing: 8) {
                Image(systemName: card.kind == .permission ? "exclamationmark.shield.fill" : "bubble.left.and.exclamationmark.bubble.right.fill")
                    .font(.system(size: 11, weight: .semibold))
                    .foregroundStyle(tint)
                    .accessibilityHidden(true)

                Text(card.agentName)
                    .font(.system(size: 11.5, weight: .semibold))
                    .foregroundStyle(color(model.chrome.contentPrimary))
                    .lineLimit(1)

                if let loc = card.tabTitle ?? card.hostLabel {
                    Text(loc)
                        .font(.system(size: 11))
                        .foregroundStyle(color(model.chrome.contentSecondary))
                        .lineLimit(1)
                }

                Spacer(minLength: 4)

                Text(card.waitAgeLabel(now: model.now))
                    .font(.system(size: 10.5, weight: .medium, design: .monospaced))
                    .foregroundStyle(color(model.chrome.contentTertiary))
            }
            .padding(.horizontal, 12)
            .padding(.top, 7)
            .padding(.bottom, 13)
            .background(shape.fill(color(model.chrome.surface).opacity(0.95)))
            .overlay {
                shape.strokeBorder(tint.opacity(0.32), lineWidth: 0.75)
            }
            .shadow(color: .black.opacity(model.chrome.isDark ? 0.25 : 0.10), radius: 6, y: 2)
        }
        .buttonStyle(.plain)
        .accessibilityLabel("Show \(card.agentName) \(card.kind.badgeLabel.lowercased()) prompt")
        .accessibilityHint("Brings this waiting agent card to the front")
    }

    private func frontCardView(for card: WaitingAgentCandidate, stackCount: Int) -> some View {
        let shape = RoundedRectangle(cornerRadius: 12, style: .continuous)
        let tint = card.kind == .permission ? warningColor : accentColor
        return VStack(alignment: .leading, spacing: 0) {
            cardHeader(for: card, stackCount: stackCount, tint: tint)
                .contentShape(Rectangle())
                .onTapGesture(count: 2) {
                    onJump()
                }

            Divider()
                .overlay { color(model.chrome.divider) }

            if card.kind == .permission {
                permissionBody(for: card)
                    .padding(10)
            } else {
                questionBody(for: card)
                    .padding(12)
            }
        }
        .background(shape.fill(color(model.chrome.surfaceRaised).opacity(0.98)))
        .overlay {
            shape.strokeBorder(tint.opacity(0.48), lineWidth: 0.75)
        }
        .shadow(color: .black.opacity(model.chrome.isDark ? 0.42 : 0.18), radius: 18, y: 8)
    }

    private func cardHeader(for card: WaitingAgentCandidate, stackCount: Int, tint: Color) -> some View {
        HStack(spacing: 7) {
            Image(systemName: card.kind == .permission ? "exclamationmark.shield.fill" : "questionmark.bubble.fill")
                .font(.system(size: 12.5, weight: .semibold))
                .foregroundStyle(tint)
                .accessibilityHidden(true)

            Text(card.agentName)
                .font(.system(size: 12.5, weight: .semibold))
                .foregroundStyle(color(model.chrome.contentPrimary))
                .lineLimit(1)

            if let host = card.hostLabel {
                metaBadge(host)
            }
            if let tab = card.tabTitle {
                metaBadge(tab)
            }

            Text(card.waitAgeLabel(now: model.now))
                .font(.system(size: 11, weight: .medium, design: .monospaced))
                .foregroundStyle(color(model.chrome.contentTertiary))
                .accessibilityLabel("Waiting \(card.waitAgeLabel(now: model.now))")

            if stackCount > 1 {
                Text("+\(stackCount - 1)")
                    .font(.system(size: 10.5, weight: .semibold, design: .monospaced))
                    .foregroundStyle(color(model.chrome.contentSecondary))
                    .padding(.horizontal, 5)
                    .padding(.vertical, 1)
                    .background(Capsule().fill(color(model.chrome.control)))
                    .accessibilityLabel("\(stackCount - 1) more waiting")
            }

            Spacer(minLength: 6)

            Button("Go to tab") {
                onJump()
            }
            .buttonStyle(.plain)
            .font(.system(size: 11, weight: .medium))
            .foregroundStyle(accentColor)
            .help("Jump to this agent's tab")
            .accessibilityLabel("Go to \(card.agentName) tab")

            Button {
                onDefer()
            } label: {
                Text("Defer")
                    .font(.system(size: 11, weight: .medium))
                    .foregroundStyle(color(model.chrome.contentSecondary))
                    .padding(.horizontal, 7)
                    .padding(.vertical, 2)
                    .background(RoundedRectangle(cornerRadius: 5, style: .continuous).fill(color(model.chrome.control)))
            }
            .buttonStyle(.plain)
            .help("Defer to Agent Attention Inbox (Esc)")
            .accessibilityLabel("Defer to Attention Inbox")
        }
        .padding(.horizontal, 12)
        .padding(.vertical, 9)
    }

    private func metaBadge(_ text: String) -> some View {
        Text(text)
            .font(.system(size: 10.5, weight: .medium))
            .foregroundStyle(color(model.chrome.contentSecondary))
            .lineLimit(1)
            .padding(.horizontal, 6)
            .padding(.vertical, 1.5)
            .background(Capsule().fill(color(model.chrome.control)))
    }

    private func permissionBody(for card: WaitingAgentCandidate) -> some View {
        let info = SessionManager.shared.panes[card.pane]
        let prompt = permissionStore.effectivePrompt(for: card.pane, info: info) ?? card.prompt
        let supportsActions = permissionStore.supportsPermissionActions(card.pane.host)
        let supportsInterrupt = permissionStore.supportsAgentInterrupt(card.pane.host)
        let isSubmitting = prompt.map { permissionStore.isSubmitting(card.pane, promptId: $0.id) } ?? false
        let isInterrupting = permissionStore.isInterrupting(card.pane)
        let errorMessage = permissionStore.lastErrors[card.pane]

        return InlinePermissionDock(
            prompt: prompt,
            agentName: card.agentName,
            agentStatus: .needsInput,
            supportsPermissionActions: supportsActions,
            supportsInterrupt: supportsInterrupt,
            showWorkingInterruptPill: false,
            isSubmitting: isSubmitting,
            isInterrupting: isInterrupting,
            errorMessage: errorMessage,
            chrome: model.chrome,
            dockState: $model.dockState,
            onAction: { action in
                guard let prompt else { return }
                permissionStore.answerPermission(pane: card.pane, promptId: prompt.id, action: action)
            },
            onInterrupt: {
                permissionStore.interruptAgent(pane: card.pane)
            },
            onDismissError: {
                permissionStore.clearError(for: card.pane)
            },
            onFocusRequested: onFocusRequested
        )
    }

    private func questionBody(for card: WaitingAgentCandidate) -> some View {
        let fieldShape = RoundedRectangle(cornerRadius: 7, style: .continuous)
        return VStack(alignment: .leading, spacing: 9) {
            Text(card.detail.isEmpty ? card.title : card.detail)
                .font(.system(size: 12.5))
                .foregroundStyle(color(model.chrome.contentPrimary))
                .fixedSize(horizontal: false, vertical: true)
                .frame(maxWidth: .infinity, alignment: .leading)

            if let error = model.replyError, !error.isEmpty {
                HStack(spacing: 6) {
                    Image(systemName: "exclamationmark.triangle.fill")
                        .font(.system(size: 11))
                        .foregroundStyle(dangerColor)
                        .accessibilityHidden(true)
                    Text(error)
                        .font(.system(size: 11.5))
                        .foregroundStyle(color(model.chrome.contentPrimary))
                        .lineLimit(2)
                    Spacer(minLength: 0)
                }
                .padding(.horizontal, 8)
                .padding(.vertical, 5)
                .background(RoundedRectangle(cornerRadius: 6, style: .continuous).fill(dangerColor.opacity(0.14)))
            }

            HStack(spacing: 8) {
                TextField("Reply to \(card.agentName)…", text: Binding(
                    get: { model.replyDraft.text },
                    set: {
                        model.replyDraft.text = $0
                        if model.replyError != nil { model.replyError = nil }
                    }
                ))
                .textFieldStyle(.plain)
                .font(.system(size: 12))
                .foregroundStyle(color(model.chrome.contentPrimary))
                .focused($replyFocused)
                .padding(.horizontal, 9)
                .padding(.vertical, 6)
                .background(fieldShape.fill(color(model.chrome.canvas)))
                .overlay { fieldShape.strokeBorder(color(model.chrome.strokeStrong), lineWidth: 0.5) }
                .onSubmit {
                    onSubmitReply()
                }
                .onExitCommand {
                    onDefer()
                }
                .onChange(of: replyFocused) { _, focused in
                    onFocusRequested(focused)
                }
                .accessibilityLabel("Reply to \(card.agentName)")

                Button("Send") {
                    onSubmitReply()
                }
                .buttonStyle(.borderedProminent)
                .controlSize(.small)
                .disabled(
                    model.isSendingReply
                    || model.replyDraft.text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
                )
            }
        }
    }
}
