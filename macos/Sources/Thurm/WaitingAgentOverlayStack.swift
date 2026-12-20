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

/// Untruncated source text fields used to confirm fallback prompt identity
/// independently of the sanitized, 2,000-scalar truncated display `detail`.
struct FallbackPromptText: Equatable, Hashable, Sendable {
    let detail: String
    let agentMessage: String?
    let oscTitle: String?
    let oscMessage: String?

    init(
        detail: String,
        agentMessage: String? = nil,
        oscTitle: String? = nil,
        oscMessage: String? = nil
    ) {
        self.detail = detail
        self.agentMessage = agentMessage
        self.oscTitle = oscTitle
        self.oscMessage = oscMessage
    }

    /// Returns `self` when raw source text carries data not already captured by
    /// the sanitized display `detail`, otherwise `nil`.
    func identityOverflow(comparedToDisplay displayDetail: String) -> FallbackPromptText? {
        if detail != displayDetail { return self }
        if let agentMessage, agentMessage != displayDetail { return self }
        if oscTitle != nil || oscMessage != nil { return self }
        return nil
    }
}

/// Daemon timestamp marker with explicit provenance for fallback prompt reconciliation.
/// Prefer `statusSince` (stable across metadata updates); fall back to `updatedAt` on older
/// daemons that do not report `status_since_ms`.
enum FallbackDaemonMarker: Equatable, Hashable, Sendable {
    case statusSince(UInt64)
    case updatedAt(UInt64)

    init?(statusSinceMs: UInt64?, updatedAtMs: UInt64?) {
        if let ms = statusSinceMs, ms > 0 {
            self = .statusSince(ms)
        } else if let ms = updatedAtMs, ms > 0 {
            self = .updatedAt(ms)
        } else {
            return nil
        }
    }

    var sanitized: FallbackDaemonMarker? {
        switch self {
        case .statusSince(let ms): return ms > 0 ? self : nil
        case .updatedAt(let ms): return ms > 0 ? self : nil
        }
    }
}

/// Stable identity for one waiting prompt so deferring suppresses only the same prompt,
/// and a new prompt on the same pane surfaces again.
struct WaitingPromptIdentity: Hashable, Sendable {
    enum Kind: Hashable, Sendable {
        case permission(UInt64)
        case oscPermission(episode: UInt64, detail: String)
        case question(episode: UInt64, detail: String)
    }

    let pane: PaneKey
    let kind: Kind
    /// Untruncated source text when a fallback prompt differs from its sanitized display `detail`
    /// (for example after the 2,000-scalar display cap or when OSC title/message fields are set).
    let comparisonText: FallbackPromptText?

    init(pane: PaneKey, kind: Kind, comparisonText: FallbackPromptText? = nil) {
        self.pane = pane
        self.kind = kind
        self.comparisonText = comparisonText
    }

    /// Only numeric daemon permission prompts have a stable ID across disconnects/reconciliations.
    var hasStableDaemonID: Bool {
        if case .permission = kind { return true }
        return false
    }

    var fallbackKind: BringToMiddleState.ActiveEpisode.Kind? {
        switch kind {
        case .question: return .question
        case .oscPermission: return .oscPermission
        case .permission: return nil
        }
    }
}

/// Snapshot of a waiting agent pane evaluated by `BringToMiddleState`.
struct WaitingAgentCandidate: Equatable, Identifiable, Sendable {
    static let maxAgentNameScalars = 64
    static let maxHostLabelScalars = 64
    static let maxTabTitleScalars = 120
    static let maxTitleScalars = 160
    static let maxDetailScalars = 2000
    static let maxReplyErrorScalars = 300
    static let maxAnnouncementScalars = 300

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
    /// Untruncated source text used to compare fallback prompts across updates and reconnects.
    let comparisonPrompt: FallbackPromptText
    /// Daemon waiting-episode marker with explicit provenance (`statusSince` preferred, falling
    /// back to `updatedAt` on older daemons) for fallback prompts (`.question` / `.oscPermission`).
    let daemonMarker: FallbackDaemonMarker?
    /// Leading OSC 7501 program record identifier (`info.leadProgram?.id`) when present, so a
    /// different blocking record cannot inherit a prior deferral across reconnects.
    let oscRecordId: String?

    var isOSCPermission: Bool {
        if case .oscPermission = promptIdentity.kind { return true }
        return false
    }

    init(
        pane: PaneKey,
        kind: WaitingAgentKind,
        promptIdentity: WaitingPromptIdentity,
        waitingSince: Date,
        isBackground: Bool,
        prompt: PermissionPrompt?,
        hostLabel: String?,
        tabTitle: String?,
        agentName: String,
        title: String,
        detail: String,
        comparisonPrompt: FallbackPromptText? = nil,
        daemonMarker: FallbackDaemonMarker? = nil,
        oscRecordId: String? = nil
    ) {
        self.pane = pane
        self.kind = kind
        self.promptIdentity = promptIdentity
        self.waitingSince = waitingSince
        self.isBackground = isBackground
        self.prompt = prompt
        self.hostLabel = hostLabel.map {
            TerminalURLPolicy.sanitizedDisplayString($0, maxScalars: Self.maxHostLabelScalars)
        }
        self.tabTitle = tabTitle.map {
            TerminalURLPolicy.sanitizedDisplayString($0, maxScalars: Self.maxTabTitleScalars)
        }
        self.agentName = TerminalURLPolicy.sanitizedDisplayString(agentName, maxScalars: Self.maxAgentNameScalars)
        self.title = TerminalURLPolicy.sanitizedDisplayString(title, maxScalars: Self.maxTitleScalars)
        self.detail = TerminalURLPolicy.sanitizedDisplayString(detail, maxScalars: Self.maxDetailScalars)
        self.comparisonPrompt = comparisonPrompt ?? FallbackPromptText(detail: detail)
        self.daemonMarker = daemonMarker?.sanitized
        self.oscRecordId = oscRecordId
    }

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
    struct ActiveEpisode: Equatable, Sendable {
        enum Kind: Hashable, Sendable {
            case question
            case oscPermission
        }

        let kind: Kind
        let number: UInt64
    }

    struct FallbackKey: Hashable, Sendable {
        let pane: PaneKey
        let kind: ActiveEpisode.Kind
    }

    struct FallbackSnapshot: Equatable, Sendable {
        let daemonMarker: FallbackDaemonMarker
        let oscRecordId: String?
        let comparisonPrompt: FallbackPromptText
    }

    struct SuspendedFallbackDeferral: Equatable, Sendable {
        let daemonMarker: FallbackDaemonMarker
        let oscRecordId: String?
        let comparisonPrompt: FallbackPromptText
        let firstSeenAt: Date?
    }

    private(set) var stack: [WaitingAgentCandidate] = []
    private(set) var pending: [WaitingAgentCandidate] = []
    private(set) var deferredIdentities: Set<WaitingPromptIdentity> = []
    private(set) var fallbackMarkers: [WaitingPromptIdentity: FallbackSnapshot] = [:]
    private(set) var suspendedFallbackDeferrals: [FallbackKey: SuspendedFallbackDeferral] = [:]
    private(set) var manuallyPeekedIdentities: Set<WaitingPromptIdentity> = []
    private(set) var pinnedFrontPane: PaneKey?
    private(set) var pinnedFrontIdentity: WaitingPromptIdentity?
    private(set) var lastTypingAt: Date?
    private(set) var firstSeenAt: [WaitingPromptIdentity: Date] = [:]
    private(set) var episodeCounters: [PaneKey: UInt64] = [:]
    private(set) var activeEpisodes: [PaneKey: ActiveEpisode] = [:]

    var frontCard: WaitingAgentCandidate? { stack.first }

    /// Returns the active episode number for `pane` if it is already in `kind`,
    /// otherwise the next episode number (without mutating state).
    func currentEpisode(for pane: PaneKey, kind: ActiveEpisode.Kind) -> UInt64 {
        if let active = activeEpisodes[pane], active.kind == kind {
            return active.number
        }
        return (episodeCounters[pane] ?? 0) &+ 1
    }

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

    /// Applies updated config. Disabling clears auto-surfaced cards and pending queue while
    /// keeping `deferredIdentities` and manually peeked cards (via `⇧⌘U`).
    mutating func updateConfig(_ config: BringToMiddleConfig) {
        if !config.enabled {
            stack.removeAll { !manuallyPeekedIdentities.contains($0.promptIdentity) }
            pending.removeAll()
            if let pinned = pinnedFrontIdentity, !stack.contains(where: { $0.promptIdentity == pinned }) {
                pinnedFrontIdentity = nil
                pinnedFrontPane = nil
            }
        }
    }

    private func applyingFirstSeenAt(_ rawCandidates: [WaitingAgentCandidate]) -> [WaitingAgentCandidate] {
        rawCandidates.map { candidate in
            guard let stableSince = firstSeenAt[candidate.promptIdentity],
                  stableSince != candidate.waitingSince
            else { return candidate }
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
                detail: candidate.detail,
                comparisonPrompt: candidate.comparisonPrompt,
                daemonMarker: candidate.daemonMarker,
                oscRecordId: candidate.oscRecordId
            )
        }
    }

    /// Reconciles the state machine against the latest snapshot of all waiting agent panes.
    /// Hosts in `unavailableHosts` are temporarily disconnected/unreachable: their cards are
    /// hidden from `stack`, `pending`, and manual peek. Numeric permission deferrals (stable
    /// daemon `promptId`) and `firstSeenAt` entries survive the outage. Fallback `.question` and
    /// `.oscPermission` deferrals with a daemon episode marker (`daemonMarker`) are suspended as
    /// unconfirmed during the outage and restored on reconnect only when the fresh snapshot has
    /// the same `(pane, kind)`, exact same non-nil `daemonMarker` (including provenance),
    /// `oscRecordId`, and untruncated `comparisonPrompt`; fallback deferrals without
    /// a marker are cleared so ambiguous prompts remain eligible to surface. `activeEpisodes`
    /// clears during the outage while `episodeCounters` stays monotonic.
    /// Returns the delay (in seconds) before the single coalesced typing-pause timer should fire,
    /// or `nil` if no timer is needed.
    @discardableResult
    mutating func reconcile(
        candidates rawCandidates: [WaitingAgentCandidate],
        unavailableHosts: Set<HostId> = [],
        now: Date,
        config: BringToMiddleConfig
    ) -> TimeInterval? {
        let availableCandidates = unavailableHosts.isEmpty
            ? rawCandidates
            : rawCandidates.filter { !unavailableHosts.contains($0.pane.host) }

        // Suspend deferred fallback identities for unavailable hosts when they carry a daemon
        // marker so unchanged prompts stay deferred across brief disconnects.
        if !unavailableHosts.isEmpty {
            for identity in deferredIdentities where unavailableHosts.contains(identity.pane.host) {
                guard let fallbackKind = identity.fallbackKind,
                      let snapshot = fallbackMarkers[identity]
                else { continue }
                suspendedFallbackDeferrals[FallbackKey(pane: identity.pane, kind: fallbackKind)] =
                    SuspendedFallbackDeferral(
                        daemonMarker: snapshot.daemonMarker,
                        oscRecordId: snapshot.oscRecordId,
                        comparisonPrompt: snapshot.comparisonPrompt,
                        firstSeenAt: firstSeenAt[identity]
                    )
            }
        }

        // Resolve suspended fallback deferrals for hosts that are back online.
        let readySuspendedKeys = suspendedFallbackDeferrals.keys.filter {
            !unavailableHosts.contains($0.pane.host)
        }
        for key in readySuspendedKeys {
            guard let suspended = suspendedFallbackDeferrals.removeValue(forKey: key) else { continue }
            if let match = availableCandidates.first(where: {
                $0.pane == key.pane
                    && $0.promptIdentity.fallbackKind == key.kind
                    && $0.daemonMarker == suspended.daemonMarker
                    && $0.oscRecordId == suspended.oscRecordId
                    && $0.comparisonPrompt == suspended.comparisonPrompt
            }) {
                deferredIdentities.insert(match.promptIdentity)
                fallbackMarkers[match.promptIdentity] = FallbackSnapshot(
                    daemonMarker: suspended.daemonMarker,
                    oscRecordId: suspended.oscRecordId,
                    comparisonPrompt: suspended.comparisonPrompt
                )
                if let savedSince = suspended.firstSeenAt {
                    firstSeenAt[match.promptIdentity] = savedSince
                }
            }
        }

        for candidate in availableCandidates {
            if firstSeenAt[candidate.promptIdentity] == nil {
                firstSeenAt[candidate.promptIdentity] = candidate.waitingSince
            }
            if candidate.promptIdentity.fallbackKind != nil {
                if let marker = candidate.daemonMarker {
                    fallbackMarkers[candidate.promptIdentity] = FallbackSnapshot(
                        daemonMarker: marker,
                        oscRecordId: candidate.oscRecordId,
                        comparisonPrompt: candidate.comparisonPrompt
                    )
                } else {
                    fallbackMarkers.removeValue(forKey: candidate.promptIdentity)
                }
            }
        }
        let normalized = applyingFirstSeenAt(availableCandidates)

        syncEpisodes(with: normalized)

        let liveIdentities = Set(normalized.map(\.promptIdentity))
        let backgroundIdentities = Set(normalized.filter(\.isBackground).map(\.promptIdentity))
        firstSeenAt = firstSeenAt.filter {
            liveIdentities.contains($0.key)
                || ($0.key.hasStableDaemonID && unavailableHosts.contains($0.key.pane.host))
        }
        deferredIdentities = deferredIdentities.filter {
            liveIdentities.contains($0)
                || ($0.hasStableDaemonID && unavailableHosts.contains($0.pane.host))
        }
        fallbackMarkers = fallbackMarkers.filter { liveIdentities.contains($0.key) }
        suspendedFallbackDeferrals = suspendedFallbackDeferrals.filter {
            unavailableHosts.contains($0.key.pane.host)
        }
        manuallyPeekedIdentities = manuallyPeekedIdentities.filter { backgroundIdentities.contains($0) }

        guard config.enabled else {
            let kept = normalized.filter {
                $0.isBackground
                    && manuallyPeekedIdentities.contains($0.promptIdentity)
                    && !deferredIdentities.contains($0.promptIdentity)
            }
            if let pinned = pinnedFrontIdentity, !kept.contains(where: { $0.promptIdentity == pinned }) {
                pinnedFrontIdentity = nil
                pinnedFrontPane = nil
            }
            stack = Self.sortStack(kept, pinnedFrontIdentity: pinnedFrontIdentity)
            pending.removeAll()
            return nil
        }

        let eligibleByIdentity: [WaitingPromptIdentity: WaitingAgentCandidate] = Dictionary(
            normalized
                .filter { $0.isBackground && !deferredIdentities.contains($0.promptIdentity) }
                .map { ($0.promptIdentity, $0) },
            uniquingKeysWith: { first, _ in first }
        )

        let existingStackIdentities = Set(stack.map(\.promptIdentity))
        var nextStack: [WaitingAgentCandidate] = []
        for card in stack {
            if let fresh = eligibleByIdentity[card.promptIdentity] {
                nextStack.append(fresh)
            }
        }

        let paused = isTypingPauseActive(now: now, config: config)
        var nextPending: [WaitingAgentCandidate] = []

        for candidate in eligibleByIdentity.values where !existingStackIdentities.contains(candidate.promptIdentity) {
            if paused {
                nextPending.append(candidate)
            } else {
                nextStack.append(candidate)
            }
        }

        if let pinned = pinnedFrontIdentity, !nextStack.contains(where: { $0.promptIdentity == pinned }) {
            pinnedFrontIdentity = nil
            pinnedFrontPane = nil
        }

        stack = Self.sortStack(nextStack, pinnedFrontIdentity: pinnedFrontIdentity)
        pending = Self.sortStack(nextPending, pinnedFrontIdentity: nil)
        return nextFlushDelay(now: now, config: config)
    }

    private mutating func syncEpisodes(with candidates: [WaitingAgentCandidate]) {
        var liveEpisodePanes = Set<PaneKey>()
        for candidate in candidates {
            switch candidate.promptIdentity.kind {
            case .question(let episode, _):
                liveEpisodePanes.insert(candidate.pane)
                activeEpisodes[candidate.pane] = ActiveEpisode(kind: .question, number: episode)
                episodeCounters[candidate.pane] = max(episodeCounters[candidate.pane] ?? 0, episode)
            case .oscPermission(let episode, _):
                liveEpisodePanes.insert(candidate.pane)
                activeEpisodes[candidate.pane] = ActiveEpisode(kind: .oscPermission, number: episode)
                episodeCounters[candidate.pane] = max(episodeCounters[candidate.pane] ?? 0, episode)
            case .permission:
                break
            }
        }
        // Clear fallback episode identities for absent or unavailable panes while keeping
        // `episodeCounters` monotonic so reconnected prompts cannot inherit a stale deferral.
        activeEpisodes = activeEpisodes.filter { liveEpisodePanes.contains($0.key) }
    }

    /// Moves pending cards into `stack` if the typing pause has elapsed.
    @discardableResult
    mutating func flushPending(now: Date, config: BringToMiddleConfig) -> Bool {
        guard config.enabled, !pending.isEmpty else { return false }
        guard !isTypingPauseActive(now: now, config: config) else { return false }
        var combined = stack
        let existingIdentities = Set(combined.map(\.promptIdentity))
        for candidate in pending where !existingIdentities.contains(candidate.promptIdentity) && !deferredIdentities.contains(candidate.promptIdentity) {
            combined.append(candidate)
        }
        pending.removeAll()
        stack = Self.sortStack(combined, pinnedFrontIdentity: pinnedFrontIdentity)
        return true
    }

    /// Promotes a peeking card to the front of the stack.
    mutating func promote(pane: PaneKey) {
        guard let target = stack.first(where: { $0.pane == pane }) else { return }
        pinnedFrontPane = pane
        pinnedFrontIdentity = target.promptIdentity
        stack = Self.sortStack(stack, pinnedFrontIdentity: target.promptIdentity)
    }

    /// Defers the front card to `AgentAttentionInbox`, suppressing the same prompt identity
    /// until a new prompt identity arrives on that pane.
    @discardableResult
    mutating func deferFront() -> WaitingAgentCandidate? {
        guard !stack.isEmpty else { return nil }
        let card = stack.removeFirst()
        deferredIdentities.insert(card.promptIdentity)
        if card.promptIdentity.fallbackKind != nil, let marker = card.daemonMarker {
            fallbackMarkers[card.promptIdentity] = FallbackSnapshot(
                daemonMarker: marker,
                oscRecordId: card.oscRecordId,
                comparisonPrompt: card.comparisonPrompt
            )
        }
        manuallyPeekedIdentities.remove(card.promptIdentity)
        pending.removeAll { $0.promptIdentity == card.promptIdentity }
        if pinnedFrontIdentity == card.promptIdentity || pinnedFrontPane == card.pane {
            pinnedFrontIdentity = nil
            pinnedFrontPane = nil
        }
        stack = Self.sortStack(stack, pinnedFrontIdentity: pinnedFrontIdentity)
        return card
    }

    /// Suppresses an answered prompt identity so stale refreshes cannot re-pop it, and removes
    /// its pane from `stack`/`pending` only if the pane still holds that exact identity.
    @discardableResult
    mutating func markAnswered(_ identity: WaitingPromptIdentity) -> Bool {
        deferredIdentities.insert(identity)
        manuallyPeekedIdentities.remove(identity)
        let prevStack = stack.count
        stack.removeAll { $0.promptIdentity == identity }
        let prevPending = pending.count
        pending.removeAll { $0.promptIdentity == identity }
        if pinnedFrontIdentity == identity {
            pinnedFrontIdentity = nil
            pinnedFrontPane = nil
        }
        stack = Self.sortStack(stack, pinnedFrontIdentity: pinnedFrontIdentity)
        return stack.count != prevStack || pending.count != prevPending
    }

    /// Removes a pane from both the visible stack and pending queue (on resolution, close, or focus).
    mutating func removePane(_ pane: PaneKey) {
        stack.removeAll { $0.pane == pane }
        pending.removeAll { $0.pane == pane }
        manuallyPeekedIdentities = manuallyPeekedIdentities.filter { $0.pane != pane }
        if pinnedFrontPane == pane {
            pinnedFrontIdentity = nil
            pinnedFrontPane = nil
        }
        stack = Self.sortStack(stack, pinnedFrontIdentity: pinnedFrontIdentity)
    }

    /// Clears all state for a closed/exited pane, including its waiting episode counter.
    mutating func paneClosed(_ pane: PaneKey) {
        removePane(pane)
        activeEpisodes.removeValue(forKey: pane)
        episodeCounters.removeValue(forKey: pane)
        fallbackMarkers = fallbackMarkers.filter { $0.key.pane != pane }
        suspendedFallbackDeferrals = suspendedFallbackDeferrals.filter { $0.key.pane != pane }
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
        let normalized = applyingFirstSeenAt(candidates)
        guard let target = Self.pickNextWaiting(from: normalized) else {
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
        manuallyPeekedIdentities.insert(target.promptIdentity)
        if target.promptIdentity.fallbackKind != nil, let marker = target.daemonMarker {
            fallbackMarkers[target.promptIdentity] = FallbackSnapshot(
                daemonMarker: marker,
                oscRecordId: target.oscRecordId,
                comparisonPrompt: target.comparisonPrompt
            )
        }
        switch target.promptIdentity.kind {
        case .question(let episode, _):
            activeEpisodes[target.pane] = ActiveEpisode(kind: .question, number: episode)
            episodeCounters[target.pane] = max(episodeCounters[target.pane] ?? 0, episode)
        case .oscPermission(let episode, _):
            activeEpisodes[target.pane] = ActiveEpisode(kind: .oscPermission, number: episode)
            episodeCounters[target.pane] = max(episodeCounters[target.pane] ?? 0, episode)
        case .permission:
            break
        }
        pending.removeAll { $0.promptIdentity == target.promptIdentity }
        var nextStack = stack.filter { $0.promptIdentity != target.promptIdentity }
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
            detail: target.detail,
            comparisonPrompt: target.comparisonPrompt,
            daemonMarker: target.daemonMarker,
            oscRecordId: target.oscRecordId
        )
        nextStack.append(resolved)
        pinnedFrontPane = resolved.pane
        pinnedFrontIdentity = resolved.promptIdentity
        stack = Self.sortStack(nextStack, pinnedFrontIdentity: resolved.promptIdentity)
        return .showOverlay(resolved.pane)
    }

    /// Builds a `WaitingAgentCandidate` using this state's current waiting episode counter.
    func makeCandidate(
        info: PaneInfo,
        cachedPrompt: PermissionPrompt?,
        hostLabel: String?,
        tabTitle: String?,
        isBackground: Bool,
        now: Date
    ) -> WaitingAgentCandidate? {
        let epKind = Self.episodeKind(info: info, cachedPrompt: cachedPrompt)
        let episode = epKind.map { currentEpisode(for: info.key, kind: $0) } ?? 1
        return Self.candidate(
            info: info,
            cachedPrompt: cachedPrompt,
            hostLabel: hostLabel,
            tabTitle: tabTitle,
            isBackground: isBackground,
            now: now,
            episode: episode
        )
    }

    static func episodeKind(info: PaneInfo, cachedPrompt: PermissionPrompt?) -> ActiveEpisode.Kind? {
        guard info.alive, let agent = info.agent else { return nil }
        if agent.permission != nil || cachedPrompt != nil { return nil }
        if agent.status == .needsInput && info.blockedKind == .permission { return .oscPermission }
        if agent.status == .needsInput || info.blockedKind == .question { return .question }
        return nil
    }

    /// Builds a `WaitingAgentCandidate` from a `PaneInfo` and optional cached prompt.
    /// Returns `nil` when the pane is dead or not in a waiting (`.permission` / `.question`) state.
    static func candidate(
        info: PaneInfo,
        cachedPrompt: PermissionPrompt?,
        hostLabel: String?,
        tabTitle: String?,
        isBackground: Bool,
        now: Date,
        episode: UInt64 = 1
    ) -> WaitingAgentCandidate? {
        guard info.alive, let agent = info.agent else { return nil }
        let rawDetail = agent.statusDetail(blockedKind: info.blockedKind)
        let safeDetail = TerminalURLPolicy.sanitizedDisplayString(
            rawDetail,
            maxScalars: WaitingAgentCandidate.maxDetailScalars
        )
        let comparisonPrompt = FallbackPromptText(
            detail: rawDetail,
            agentMessage: agent.message,
            oscTitle: (info.leadProgram?.id.isEmpty == false) ? info.leadProgram?.title : nil,
            oscMessage: info.leadProgram?.message
        )
        let safeTitle = TerminalURLPolicy.sanitizedDisplayString(
            agent.title(paneTitle: info.title, cwd: info.cwd),
            maxScalars: WaitingAgentCandidate.maxTitleScalars
        )
        let safeAgentName = TerminalURLPolicy.sanitizedDisplayString(
            agent.name,
            maxScalars: WaitingAgentCandidate.maxAgentNameScalars
        )
        let matchingCachedPrompt: PermissionPrompt? = {
            guard let cachedPrompt else { return nil }
            if let permId = agent.permission {
                return cachedPrompt.id == permId ? cachedPrompt : nil
            }
            return cachedPrompt
        }()
        let sinceDate: Date = {
            if let matchingCachedPrompt {
                return matchingCachedPrompt.receivedAt
            }
            if let ms = agent.statusSinceMs, ms > 0 {
                return Date(timeIntervalSince1970: Double(ms) / 1000.0)
            }
            if let ms = agent.updatedAtMs, ms > 0 {
                return Date(timeIntervalSince1970: Double(ms) / 1000.0)
            }
            return now
        }()

        if agent.permission != nil || matchingCachedPrompt != nil {
            let resolvedPrompt: PermissionPrompt
            let promptId: UInt64
            if let permId = agent.permission {
                promptId = permId
                if let matchingCachedPrompt {
                    resolvedPrompt = matchingCachedPrompt
                } else {
                    resolvedPrompt = PermissionPrompt(
                        pane: info.key,
                        id: permId,
                        title: safeAgentName,
                        body: safeDetail,
                        verbatimRequest: nil,
                        receivedAt: sinceDate
                    )
                }
            } else {
                let cached = matchingCachedPrompt!
                promptId = cached.id
                resolvedPrompt = cached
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
                agentName: safeAgentName,
                title: safeTitle,
                detail: safeDetail
            )
        }

        if agent.status == .needsInput && info.blockedKind == .permission {
            // OSC 7501 blocked=permission without a numeric daemon prompt id.
            let daemonMarker = FallbackDaemonMarker(
                statusSinceMs: agent.statusSinceMs,
                updatedAtMs: agent.updatedAtMs
            )
            return WaitingAgentCandidate(
                pane: info.key,
                kind: .permission,
                promptIdentity: WaitingPromptIdentity(
                    pane: info.key,
                    kind: .oscPermission(episode: episode, detail: safeDetail),
                    comparisonText: comparisonPrompt.identityOverflow(comparedToDisplay: safeDetail)
                ),
                waitingSince: sinceDate,
                isBackground: isBackground,
                prompt: nil,
                hostLabel: hostLabel,
                tabTitle: tabTitle,
                agentName: safeAgentName,
                title: safeTitle,
                detail: safeDetail,
                comparisonPrompt: comparisonPrompt,
                daemonMarker: daemonMarker,
                oscRecordId: info.leadProgram?.id
            )
        }

        if agent.status == .needsInput || info.blockedKind == .question {
            let daemonMarker = FallbackDaemonMarker(
                statusSinceMs: agent.statusSinceMs,
                updatedAtMs: agent.updatedAtMs
            )
            return WaitingAgentCandidate(
                pane: info.key,
                kind: .question,
                promptIdentity: WaitingPromptIdentity(
                    pane: info.key,
                    kind: .question(episode: episode, detail: safeDetail),
                    comparisonText: comparisonPrompt.identityOverflow(comparedToDisplay: safeDetail)
                ),
                waitingSince: sinceDate,
                isBackground: isBackground,
                prompt: nil,
                hostLabel: hostLabel,
                tabTitle: tabTitle,
                agentName: safeAgentName,
                title: safeTitle,
                detail: safeDetail,
                comparisonPrompt: comparisonPrompt,
                daemonMarker: daemonMarker,
                oscRecordId: info.leadProgram?.id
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
        pinnedFrontIdentity: WaitingPromptIdentity?
    ) -> [WaitingAgentCandidate] {
        cards.sorted { a, b in
            if let pinnedFrontIdentity {
                if a.promptIdentity == pinnedFrontIdentity && b.promptIdentity != pinnedFrontIdentity { return true }
                if b.promptIdentity == pinnedFrontIdentity && a.promptIdentity != pinnedFrontIdentity { return false }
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
    private var draftsByIdentity: [WaitingPromptIdentity: String] = [:]

    var frontCard: WaitingAgentCandidate? { stack.first }

    init(chrome: ChromeColors) {
        self.chrome = chrome
    }

    func clearDraft(for identity: WaitingPromptIdentity) {
        draftsByIdentity.removeValue(forKey: identity)
        if stack.first?.promptIdentity == identity {
            replyDraft.text = ""
        }
    }

    func adoptStack(
        _ next: [WaitingAgentCandidate],
        now: Date,
        liveIdentities: Set<WaitingPromptIdentity>? = nil
    ) {
        let prevIdentity = stack.first?.promptIdentity
        let nextIdentity = next.first?.promptIdentity
        let unresolved = liveIdentities ?? Set(next.map(\.promptIdentity))
        if prevIdentity != nextIdentity {
            if let prevIdentity {
                if !replyDraft.text.isEmpty && unresolved.contains(prevIdentity) {
                    draftsByIdentity[prevIdentity] = replyDraft.text
                } else {
                    draftsByIdentity.removeValue(forKey: prevIdentity)
                }
            }
            draftsByIdentity = draftsByIdentity.filter { unresolved.contains($0.key) }
            replyDraft.text = nextIdentity.flatMap { draftsByIdentity[$0] } ?? ""
            replyError = nil
            isSendingReply = false
            if case .permission(let permId)? = nextIdentity?.kind, let pane = next.first?.pane {
                dockState.adopt(PromptIdentity(pane: pane, id: permId))
            } else {
                dockState.adopt(nil)
            }
        } else {
            draftsByIdentity = draftsByIdentity.filter { unresolved.contains($0.key) }
        }
        if stack != next {
            stack = next
        }
        self.now = now
    }
}

@MainActor
final class BringToMiddleCoordinator {
    static let shared = BringToMiddleCoordinator()

    private(set) var state = BringToMiddleState()
    let model: WaitingAgentOverlayModel
    private nonisolated(unsafe) var flushWorkItem: DispatchWorkItem?
    private nonisolated(unsafe) var ageTimer: Timer?
    private(set) var flushGeneration: UInt64 = 0
    private var storeObserver: AnyCancellable?
    private var lastAnnouncedFrontIdentity: WaitingPromptIdentity?
    private var overlayHeldFocus = false

    var hasPendingFlush: Bool { flushWorkItem != nil }
    var isAgeTimerRunning: Bool { ageTimer != nil }

    /// Resolves the active regular window controller; overridable in unit tests.
    var activeControllerProvider: @MainActor () -> TerminalWindowController? = {
        guard let c = SessionManager.shared.currentRegularController, !c.isClosed else { return nil }
        return c
    }

    /// Supplies waiting agent candidates; overridable in unit tests.
    var candidateProvider: (@MainActor (Date) -> [WaitingAgentCandidate])? = nil

    /// Checks whether a host is currently connected; overridable in unit tests.
    var isHostConnected: @MainActor (HostId) -> Bool = { Core.shared.isConnected($0) }

    /// Returns whether a `PaneInfo` update should trigger a `BringToMiddleCoordinator` refresh.
    static func shouldRefreshForPaneUpdate(old: PaneInfo?, new: PaneInfo) -> Bool {
        if old?.agent?.status != new.agent?.status
            || old?.agent?.permission != new.agent?.permission
            || old?.blockedKind != new.blockedKind
            || old?.alive != new.alive
            || old?.agent?.message != new.agent?.message
        {
            return true
        }
        let displayTitleChanged = old?.agent?.topic != new.agent?.topic
            || old?.agent?.name != new.agent?.name
            || old?.title != new.title
            || old?.displayTitle != new.displayTitle
            || old?.cwd != new.cwd
        guard displayTitleChanged else { return false }
        return new.agent?.status == .needsInput
            || new.agent?.permission != nil
            || new.blockedKind == .permission
            || new.blockedKind == .question
            || old?.agent?.status == .needsInput
            || old?.agent?.permission != nil
            || old?.blockedKind == .permission
            || old?.blockedKind == .question
    }

    /// Submits a reply to a `.question` agent pane; overridable in unit tests.
    var submitAgentPrompt: @MainActor (PaneKey, String, @escaping @MainActor @Sendable (Result<Void, Error>) -> Void) -> Void = { pane, text, completion in
        Core.shared.submitAgentPromptAsync(pane, text: text, completion: completion)
    }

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

    private func announce(_ message: String) {
        guard activeController != nil else { return }
        let safe = TerminalURLPolicy.sanitizedDisplayString(
            message,
            maxScalars: WaitingAgentCandidate.maxAnnouncementScalars
        )
        guard !safe.isEmpty else { return }
        announcementPoster(safe)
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
        guard let c = activeControllerProvider(), !c.isClosed else { return nil }
        return c
    }

    func recordUserTyping(at now: Date = Date()) {
        state.recordUserTyping(at: now)
        guard activeController != nil else {
            cancelFlushTimer()
            return
        }
        if let delay = state.nextFlushDelay(now: now, config: currentConfig) {
            scheduleFlush(after: delay)
        }
    }

    func shouldRecordTyping(for event: NSEvent, in window: NSWindow) -> Bool {
        guard event.type == .keyDown,
              !event.modifierFlags.contains(.command),
              event.keyCode != 53
        else { return false }
        if let ctrl = window.windowController as? TerminalWindowController,
           !ctrl.isQuick,
           let overlay = ctrl.waitingAgentOverlayIfLoaded,
           let responderView = window.firstResponder as? NSView,
           responderView.isDescendant(of: overlay) {
            return false
        }
        return true
    }

    func refreshTheme() {
        model.chrome = TerminalView.currentChromeColors()
    }

    func applyConfig() {
        refreshTheme()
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
        guard activeController != nil else {
            stopAgeTimer()
            cancelFlushTimer()
            syncUI(now: now, restoreFocusIfEmptied: false)
            return
        }
        let cfg = currentConfig
        let snapshot = gatherSnapshot(now: now)
        let delay = state.reconcile(
            candidates: snapshot.candidates,
            unavailableHosts: snapshot.unavailableHosts,
            now: now,
            config: cfg
        )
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
        state.paneClosed(pane)
        if hadPane {
            syncUI(now: Date(), restoreFocusIfEmptied: true)
        }
    }

    func promote(pane: PaneKey) {
        state.promote(pane: pane)
        if let front = state.frontCard, activeController != nil {
            lastAnnouncedFrontIdentity = front.promptIdentity
            announce("Showing \(front.agentName): \(front.kind.badgeLabel)")
        }
        syncUI(now: Date(), restoreFocusIfEmptied: false)
    }

    func deferFront(restoreFocus: Bool = true) {
        guard let deferred = state.deferFront() else { return }
        announce("Deferred \(deferred.agentName) to Attention Inbox")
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
        let candidates = gatherSnapshot(now: now).candidates
        let action = state.peekNextWaiting(from: candidates, now: now)
        switch action {
        case .none:
            return
        case .focusDirectly(let pane):
            syncUI(now: now, restoreFocusIfEmptied: false)
            SessionManager.shared.focusPane(pane, activate: true, from: host ?? activeController)
        case .showOverlay(let pane):
            let targetHost = (host?.isClosed == false ? host : nil) ?? activeController
            guard let targetHost, let window = targetHost.window else {
                state.removePane(pane)
                syncUI(now: now, restoreFocusIfEmptied: false)
                SessionManager.shared.focusPane(pane, activate: true, from: nil)
                return
            }
            if let delay = state.nextFlushDelay(now: now, config: currentConfig) {
                scheduleFlush(after: delay)
            } else {
                cancelFlushTimer()
            }
            if window.isMiniaturized {
                window.deminiaturize(nil)
            }
            window.makeKeyAndOrderFront(nil)
            NSApp?.activate(ignoringOtherApps: true)
            if let front = state.frontCard, front.pane == pane {
                lastAnnouncedFrontIdentity = front.promptIdentity
                announce("Peeking \(front.agentName): \(front.kind.badgeLabel)")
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
        submitAgentPrompt(targetPane, trimmed) { [weak self] result in
            guard let self else { return }
            if self.model.frontCard?.promptIdentity == expectedIdentity {
                self.model.isSendingReply = false
            }
            switch result {
            case .success:
                self.model.clearDraft(for: expectedIdentity)
                if self.model.frontCard?.promptIdentity == expectedIdentity {
                    self.model.replyError = nil
                }
                self.announce("Reply sent to \(front.agentName)")
                self.state.markAnswered(expectedIdentity)
                self.syncUI(now: Date(), restoreFocusIfEmptied: true)
            case .failure(let error):
                if self.model.frontCard?.promptIdentity == expectedIdentity {
                    self.model.replyError = TerminalURLPolicy.sanitizedDisplayString(
                        error.localizedDescription,
                        maxScalars: WaitingAgentCandidate.maxReplyErrorScalars
                    )
                }
            }
        }
    }

    func noteOverlayFocusChanged(_ wantsFocus: Bool) {
        overlayHeldFocus = wantsFocus
    }

    /// Handles `Esc` when the overlay stack is visible over the active tab.
    /// Returns true if the event was consumed to defer the front card or dismiss the deny editor.
    func handleEscapeKey(in window: NSWindow) -> Bool {
        guard !state.stack.isEmpty,
              let ctrl = window.windowController as? TerminalWindowController,
              !ctrl.isQuick,
              let overlay = ctrl.waitingAgentOverlayIfLoaded,
              overlay.superview != nil,
              !overlay.isHidden,
              !CommandPalette.shared.isVisible,
              window.attachedSheet == nil,
              !AgentAttentionInboxController.shared.isVisible,
              window.childWindows?.contains(where: { $0.isVisible }) != true
        else { return false }
        if (window.firstResponder as? NSTextInputClient)?.hasMarkedText() == true {
            return false
        }
        if (window.firstResponder as? TerminalView)?.isInCopyMode == true {
            return false
        }
        if ctrl.content.findBar?.isHidden == false {
            return false
        }
        let focusInOverlay = (window.firstResponder as? NSView)?.isDescendant(of: overlay) == true
        if !focusInOverlay,
           window.firstResponder is NSText
            || window.firstResponder is NSTextView
            || window.firstResponder is NSTextField
        {
            return false
        }
        // If InlinePermissionDock's deny-reason editor is open, let `.onExitCommand` close it
        // when focus is inside the overlay; otherwise close it here.
        if model.dockState.denyReasonOpen {
            if focusInOverlay {
                return false
            }
            model.dockState.denyReasonOpen = false
            return true
        }
        deferFront(restoreFocus: true)
        return true
    }

    static func filterAndBuildCandidates(
        agentEntries: [AgentPane],
        panes: [PaneKey: PaneInfo],
        prompts: [PaneKey: PermissionPrompt],
        visiblePanes: Set<PaneKey>,
        isHostConnected: @MainActor (HostId) -> Bool,
        state: BringToMiddleState,
        now: Date
    ) -> [WaitingAgentCandidate] {
        var out: [WaitingAgentCandidate] = []
        out.reserveCapacity(agentEntries.count)
        for entry in agentEntries {
            guard isHostConnected(entry.pane.host) else { continue }
            let tabTitle = entry.tab?.displayTitle(panes: panes) ?? entry.hidden?.name
            let cachedPrompt = prompts[entry.pane]
            let isBackground = !visiblePanes.contains(entry.pane)
            if let candidate = state.makeCandidate(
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

    /// Single host-readiness predicate for the live snapshot: a host is ready when connected
    /// and, for remote hosts, not waiting on post-connect pane list reconciliation.
    static func isHostReady(
        _ host: HostId,
        isHostConnected: @MainActor (HostId) -> Bool,
        reconcilingRemoteEpochs: [HostId: Int]
    ) -> Bool {
        guard isHostConnected(host) else { return false }
        if host != localHost && reconcilingRemoteEpochs[host] != nil {
            return false
        }
        return true
    }

    private func gatherSnapshot(now: Date) -> (candidates: [WaitingAgentCandidate], unavailableHosts: Set<HostId>) {
        var unavailable = Set<HostId>()
        let candidates: [WaitingAgentCandidate]
        let isReady: @MainActor (HostId) -> Bool
        if let candidateProvider {
            isReady = isHostConnected
            let raw = candidateProvider(now)
            for candidate in raw where !isReady(candidate.pane.host) {
                unavailable.insert(candidate.pane.host)
            }
            candidates = raw.filter { isReady($0.pane.host) }
        } else {
            let connected = isHostConnected
            let reconciling = SessionManager.shared.reconcilingRemoteEpochs
            isReady = { host in
                Self.isHostReady(
                    host,
                    isHostConnected: connected,
                    reconcilingRemoteEpochs: reconciling
                )
            }
            let controller = activeController
            let visiblePanes: Set<PaneKey> = controller.map { Set($0.selectedTab.content.visiblePaneIds) } ?? []
            let entries = SessionManager.shared.agentPanes(first: controller)
            for entry in entries where !isReady(entry.pane.host) {
                unavailable.insert(entry.pane.host)
            }
            candidates = Self.filterAndBuildCandidates(
                agentEntries: entries,
                panes: SessionManager.shared.panes,
                prompts: PendingPermissionStore.shared.prompts,
                visiblePanes: visiblePanes,
                isHostConnected: isReady,
                state: state,
                now: now
            )
        }
        for identity in state.deferredIdentities where !isReady(identity.pane.host) {
            unavailable.insert(identity.pane.host)
        }
        for key in state.suspendedFallbackDeferrals.keys where !isReady(key.pane.host) {
            unavailable.insert(key.pane.host)
        }
        for identity in state.firstSeenAt.keys where !isReady(identity.pane.host) {
            unavailable.insert(identity.pane.host)
        }
        for pane in state.activeEpisodes.keys where !isReady(pane.host) {
            unavailable.insert(pane.host)
        }
        for card in state.stack where !isReady(card.pane.host) {
            unavailable.insert(card.pane.host)
        }
        for card in state.pending where !isReady(card.pane.host) {
            unavailable.insert(card.pane.host)
        }
        return (candidates, unavailable)
    }

    func scheduleFlush(after delay: TimeInterval) {
        cancelFlushTimer()
        let generation = flushGeneration
        let item = DispatchWorkItem { [weak self] in
            MainActor.assumeIsolated {
                guard let self, self.flushGeneration == generation else { return }
                self.flushWorkItem = nil
                guard self.activeController != nil else {
                    self.stopAgeTimer()
                    return
                }
                let now = Date()
                let cfg = self.currentConfig
                let snapshot = self.gatherSnapshot(now: now)
                if let remaining = self.state.reconcile(
                    candidates: snapshot.candidates,
                    unavailableHosts: snapshot.unavailableHosts,
                    now: now,
                    config: cfg
                ) {
                    self.scheduleFlush(after: remaining)
                }
                self.syncUI(now: now, restoreFocusIfEmptied: true)
            }
        }
        flushWorkItem = item
        DispatchQueue.main.asyncAfter(deadline: .now() + max(0.01, delay), execute: item)
    }

    func cancelFlushTimer() {
        flushGeneration &+= 1
        flushWorkItem?.cancel()
        flushWorkItem = nil
    }

    private func syncUI(now: Date, restoreFocusIfEmptied: Bool) {
        guard let currentActive = activeController else {
            stopAgeTimer()
            cancelFlushTimer()
            lastAnnouncedFrontIdentity = nil
            overlayHeldFocus = false
            model.adoptStack([], now: now)
            for c in SessionManager.shared.liveControllers {
                c.syncWaitingAgentOverlay(visible: false)
            }
            return
        }

        let stack = state.stack
        let wasEmpty = model.stack.isEmpty
        var unresolved = Set(state.firstSeenAt.keys)
        unresolved.formUnion(stack.map(\.promptIdentity))
        model.adoptStack(stack, now: now, liveIdentities: unresolved)

        if let front = stack.first {
            if front.promptIdentity != lastAnnouncedFrontIdentity {
                lastAnnouncedFrontIdentity = front.promptIdentity
                let location = front.tabTitle ?? front.hostLabel ?? "background tab"
                announce("\(front.agentName) needs \(front.kind.badgeLabel.lowercased()) in \(location)")
            }
            startAgeTimerIfNeeded()
        } else {
            lastAnnouncedFrontIdentity = nil
            stopAgeTimer()
        }

        currentActive.syncWaitingAgentOverlay(visible: !stack.isEmpty, coordinator: self)
        for c in SessionManager.shared.liveControllers where c !== currentActive {
            c.syncWaitingAgentOverlay(visible: false, coordinator: self)
        }

        if stack.isEmpty, !wasEmpty, restoreFocusIfEmptied, overlayHeldFocus {
            overlayHeldFocus = false
            if !currentActive.isClosed {
                currentActive.content.focusSurface(currentActive.content.focusedSurface)
            }
        } else if stack.isEmpty {
            overlayHeldFocus = false
        }
    }

    private func startAgeTimerIfNeeded() {
        guard ageTimer == nil, activeController != nil else { return }
        let timer = Timer(timeInterval: 1.0, repeats: true) { [weak self] _ in
            MainActor.assumeIsolated {
                guard let self, self.activeController != nil, !self.state.stack.isEmpty else {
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

// MARK: - AppKit Overlay Host View

@MainActor
final class WaitingAgentOverlayHostView: NSView {
    private let hostingController: OverlayHostingController
    let coordinator: BringToMiddleCoordinator
    private let backdropClickView = BackdropDeferView()
    var hostingFrameForTesting: NSRect { hostingController.view.frame }

    init(coordinator: BringToMiddleCoordinator) {
        self.coordinator = coordinator
        self.hostingController = OverlayHostingController(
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
        hostingController.sizingOptions = [.preferredContentSize]
        hostingController.onSizeChanged = { [weak self] in
            self?.needsLayout = true
        }
        addSubview(backdropClickView)
        addSubview(hostingController.view)
    }

    required init?(coder: NSCoder) {
        fatalError("init(coder:) is not supported")
    }

    override var isFlipped: Bool { true }
    override func acceptsFirstMouse(for event: NSEvent?) -> Bool { true }

    override func layout() {
        super.layout()
        backdropClickView.frame = bounds
        let horizontalMargin: CGFloat = bounds.width < 180 ? 4 : (bounds.width < 320 ? 8 : 24)
        let verticalMargin: CGFloat = bounds.height < 260 ? 8 : 24
        let availableWidth = max(0, bounds.width - horizontalMargin * 2)
        let availableHeight = max(0, bounds.height - verticalMargin * 2)
        let maxWidth = min(560, availableWidth)
        let minCardWidth = min(280, maxWidth)
        let fit = hostingController.sizeThatFits(in: CGSize(width: maxWidth, height: availableHeight))
        let width = min(maxWidth, max(minCardWidth, ceil(fit.width)))
        let height = min(availableHeight, max(0, ceil(fit.height)))
        let x = max(0, min(bounds.width - width, floor((bounds.width - width) / 2)))
        let preferredY = max(verticalMargin, (bounds.height - height) * 0.34)
        let y = max(0, min(bounds.height - height, floor(preferredY)))
        let targetFrame = NSRect(x: x, y: y, width: width, height: height)
        if hostingController.view.frame != targetFrame {
            hostingController.view.frame = targetFrame
        }
        hostingController.view.layoutSubtreeIfNeeded()
    }

    func refreshLayout() {
        needsLayout = true
        layoutSubtreeIfNeeded()
    }

    private final class OverlayHostingController: NSHostingController<WaitingAgentOverlayStackView> {
        var onSizeChanged: (() -> Void)?

        override var preferredContentSize: NSSize {
            didSet {
                if preferredContentSize != oldValue {
                    onSizeChanged?()
                }
            }
        }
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

    struct CardPresentation: Equatable, Sendable {
        enum Mode: Equatable, Sendable {
            case numericPermission
            case oscPermissionFallback
            case question
        }

        let mode: Mode
        let bodyText: String
        let actionTitles: [String]
        let denialEditorActionTitles: [String]
    }

    static func cardPresentation(
        for card: WaitingAgentCandidate,
        prompt: PermissionPrompt?,
        supportsPermissionActions: Bool,
        supportsInterrupt: Bool,
        denyReasonOpen: Bool = false,
        isInterrupting: Bool = false
    ) -> CardPresentation {
        let bodyText = card.detail.isEmpty ? card.title : card.detail
        if card.kind == .permission {
            if prompt != nil {
                return CardPresentation(
                    mode: .numericPermission,
                    bodyText: bodyText,
                    actionTitles: InlinePermissionDock.actionTitles(
                        supportsPermissionActions: supportsPermissionActions,
                        supportsInterrupt: supportsInterrupt,
                        denyReasonOpen: denyReasonOpen
                    ),
                    denialEditorActionTitles: supportsPermissionActions
                        ? InlinePermissionDock.denyEditorActionTitles
                        : []
                )
            }
            return CardPresentation(
                mode: .oscPermissionFallback,
                bodyText: bodyText,
                actionTitles: oscFallbackActionTitles(
                    supportsInterrupt: supportsInterrupt,
                    isInterrupting: isInterrupting
                ),
                denialEditorActionTitles: []
            )
        }
        return CardPresentation(
            mode: .question,
            bodyText: bodyText,
            actionTitles: questionActionTitles(),
            denialEditorActionTitles: []
        )
    }

    static func oscFallbackActionTitles(supportsInterrupt: Bool, isInterrupting: Bool = false) -> [String] {
        supportsInterrupt ? ["Go to tab", isInterrupting ? "Interrupting…" : "Interrupt"] : ["Go to tab"]
    }

    static func questionActionTitles() -> [String] {
        ["Go to tab"]
    }

    var body: some View {
        let stack = model.stack
        if let front = stack.first {
            let peeking = Array(stack.dropFirst().prefix(3)).reversed()
            ScrollView(.vertical) {
                VStack(spacing: -8) {
                    ForEach(Array(peeking.enumerated()), id: \.element.id) { idx, card in
                        let depth = peeking.count - idx
                        peekingHeader(for: card, depth: depth)
                            .padding(.horizontal, CGFloat(min(depth * 10, 24)))
                            .zIndex(Double(idx))
                    }
                    frontCardView(for: front, stackCount: stack.count)
                        .zIndex(10)
                }
                .fixedSize(horizontal: false, vertical: true)
                .frame(maxWidth: 540)
            }
            .scrollIndicators(.automatic)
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
        ViewThatFits(in: .horizontal) {
            HStack(spacing: 7) {
                headerIdentity(for: card, stackCount: stackCount, tint: tint)
                Spacer(minLength: 6)
                headerActions(for: card)
            }
            VStack(alignment: .leading, spacing: 6) {
                HStack(spacing: 6) {
                    headerIdentity(for: card, stackCount: stackCount, tint: tint)
                }
                HStack(spacing: 8) {
                    headerActions(for: card)
                    Spacer(minLength: 0)
                }
            }
        }
        .padding(.horizontal, 12)
        .padding(.vertical, 9)
    }

    @ViewBuilder
    private func headerIdentity(for card: WaitingAgentCandidate, stackCount: Int, tint: Color) -> some View {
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
    }

    @ViewBuilder
    private func headerActions(for card: WaitingAgentCandidate) -> some View {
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

    private func metaBadge(_ text: String) -> some View {
        Text(text)
            .font(.system(size: 10.5, weight: .medium))
            .foregroundStyle(color(model.chrome.contentSecondary))
            .lineLimit(1)
            .padding(.horizontal, 6)
            .padding(.vertical, 1.5)
            .background(Capsule().fill(color(model.chrome.control)))
    }

    @ViewBuilder
    private func permissionBody(for card: WaitingAgentCandidate) -> some View {
        let info = SessionManager.shared.panes[card.pane]
        let prompt = permissionStore.effectivePrompt(for: card.pane, info: info) ?? card.prompt
        let supportsActions = permissionStore.supportsPermissionActions(card.pane.host)
        let supportsInterrupt = info?.agent?.status == .working && permissionStore.supportsAgentInterrupt(card.pane.host)
        let isSubmitting = prompt.map { permissionStore.isSubmitting(card.pane, promptId: $0.id) } ?? false
        let isInterrupting = permissionStore.isInterrupting(card.pane)
        let errorMessage = permissionStore.lastErrors[card.pane].map {
            TerminalURLPolicy.sanitizedDisplayString($0, maxScalars: WaitingAgentCandidate.maxReplyErrorScalars)
        }

        if let prompt {
            InlinePermissionDock(
                prompt: prompt,
                agentName: card.agentName,
                agentStatus: info?.agent?.status,
                supportsPermissionActions: supportsActions,
                supportsInterrupt: supportsInterrupt,
                showWorkingInterruptPill: false,
                isSubmitting: isSubmitting,
                isInterrupting: isInterrupting,
                errorMessage: errorMessage,
                chrome: model.chrome,
                dockState: $model.dockState,
                onAction: { action in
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
        } else {
            oscPermissionFallbackBody(
                for: card,
                supportsInterrupt: supportsInterrupt,
                isInterrupting: isInterrupting,
                errorMessage: errorMessage
            )
        }
    }

    private func oscPermissionFallbackBody(
        for card: WaitingAgentCandidate,
        supportsInterrupt: Bool,
        isInterrupting: Bool,
        errorMessage: String?
    ) -> some View {
        let presentation = Self.cardPresentation(
            for: card,
            prompt: nil,
            supportsPermissionActions: false,
            supportsInterrupt: supportsInterrupt,
            isInterrupting: isInterrupting
        )
        return VStack(alignment: .leading, spacing: 9) {
            ScrollView(.vertical) {
                Text(presentation.bodyText)
                    .font(.system(size: 12.5))
                    .foregroundStyle(color(model.chrome.contentPrimary))
                    .fixedSize(horizontal: false, vertical: true)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .recordRenderedLabel(presentation.bodyText)
            }
            .frame(maxHeight: 140)
            .fixedSize(horizontal: false, vertical: true)

            if let error = errorMessage, !error.isEmpty {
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

            ViewThatFits(in: .horizontal) {
                HStack(spacing: 8) {
                    Button("Go to tab") {
                        onJump()
                    }
                    .buttonStyle(.borderedProminent)
                    .controlSize(.small)
                    .recordRenderedLabel("Go to tab")

                    if supportsInterrupt {
                        let interruptLabel = isInterrupting ? "Interrupting…" : "Interrupt"
                        Button(interruptLabel) {
                            permissionStore.interruptAgent(pane: card.pane)
                        }
                        .buttonStyle(.bordered)
                        .controlSize(.small)
                        .disabled(isInterrupting)
                        .recordRenderedLabel(interruptLabel)
                    }

                    Spacer(minLength: 0)
                }
                VStack(alignment: .leading, spacing: 6) {
                    Button("Go to tab") {
                        onJump()
                    }
                    .buttonStyle(.borderedProminent)
                    .controlSize(.small)
                    .recordRenderedLabel("Go to tab")

                    if supportsInterrupt {
                        let interruptLabel = isInterrupting ? "Interrupting…" : "Interrupt"
                        Button(interruptLabel) {
                            permissionStore.interruptAgent(pane: card.pane)
                        }
                        .buttonStyle(.bordered)
                        .controlSize(.small)
                        .disabled(isInterrupting)
                        .recordRenderedLabel(interruptLabel)
                    }
                }
                .frame(maxWidth: .infinity, alignment: .leading)
            }
        }
        .padding(2)
    }

    private func questionBody(for card: WaitingAgentCandidate) -> some View {
        // `Request::AgentPrompt` rejects `.needsInput` states (PromptTracker::reserve).
        // Navigate directly to the waiting pane until a guarded question-reply RPC exists.
        let presentation = Self.cardPresentation(
            for: card,
            prompt: nil,
            supportsPermissionActions: false,
            supportsInterrupt: false
        )
        return VStack(alignment: .leading, spacing: 9) {
            ScrollView(.vertical) {
                Text(presentation.bodyText)
                    .font(.system(size: 12.5))
                    .foregroundStyle(color(model.chrome.contentPrimary))
                    .fixedSize(horizontal: false, vertical: true)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .recordRenderedLabel(presentation.bodyText)
            }
            .frame(maxHeight: 140)
            .fixedSize(horizontal: false, vertical: true)

            ViewThatFits(in: .horizontal) {
                HStack(spacing: 8) {
                    Button("Go to tab") {
                        onJump()
                    }
                    .buttonStyle(.borderedProminent)
                    .controlSize(.small)

                    Text("Open this tab to answer the agent's question.")
                        .font(.system(size: 11))
                        .foregroundStyle(color(model.chrome.contentSecondary))
                        .lineLimit(2)

                    Spacer(minLength: 0)
                }
                VStack(alignment: .leading, spacing: 6) {
                    Button("Go to tab") {
                        onJump()
                    }
                    .buttonStyle(.borderedProminent)
                    .controlSize(.small)

                    Text("Open this tab to answer the agent's question.")
                        .font(.system(size: 11))
                        .foregroundStyle(color(model.chrome.contentSecondary))
                        .fixedSize(horizontal: false, vertical: true)
                }
                .frame(maxWidth: .infinity, alignment: .leading)
            }
        }
    }
}

#if DEBUG
/// Test seam that records labels emitted by rendered SwiftUI control branches.
/// Headless macOS `xctest` does not materialize SwiftUI accessibility nodes on
/// `NSHostingView` without an active VoiceOver/AX client.
struct RenderedControlLabelsKey: PreferenceKey {
    static let defaultValue: [String] = []
    static func reduce(value: inout [String], nextValue: () -> [String]) {
        value.append(contentsOf: nextValue())
    }
}
#endif

extension View {
    @ViewBuilder
    func recordRenderedLabel(_ label: String) -> some View {
        #if DEBUG
        preference(key: RenderedControlLabelsKey.self, value: [label])
        #else
        self
        #endif
    }
}
