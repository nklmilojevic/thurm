import AppKit
import Combine
import CoreGraphics
import Darwin
import Foundation
import ImageIO
import Observation
import UniformTypeIdentifiers

/// Proportional typography scale for macOS Agent Chat, clamped to `10...28` pt relative to `13` pt.
struct AgentChatTypography: Equatable, Sendable {
    static let minBaseSize: CGFloat = 10
    static let maxBaseSize: CGFloat = 28
    static let defaultBaseSize: CGFloat = 13

    let baseSize: CGFloat
    let scale: CGFloat

    init(baseSize: CGFloat = Self.defaultBaseSize) {
        let valid = baseSize.isFinite ? baseSize : Self.defaultBaseSize
        let clamped = min(max(valid, Self.minBaseSize), Self.maxBaseSize)
        self.baseSize = clamped
        self.scale = clamped / Self.defaultBaseSize
    }

    func scaled(_ referenceSize: CGFloat) -> CGFloat {
        (referenceSize * scale * 2).rounded() / 2
    }

    var body: CGFloat { scaled(13.5) }
    var heading1: CGFloat { scaled(17) }
    var heading2: CGFloat { scaled(15.5) }
    var heading3: CGFloat { scaled(14.5) }
    var inlineCode: CGFloat { max(8.5, scaled(12)) }
    var codeBlock: CGFloat { scaled(12) }
    var table: CGFloat { scaled(12) }
    var activity: CGFloat { scaled(12) }
    var metadata: CGFloat { scaled(11) }
    var caption: CGFloat { scaled(11.5) }
    var notice: CGFloat { scaled(12.5) }
    var composer: CGFloat { scaled(13.5) }
    var emptyTitle: CGFloat { scaled(15) }
    var emptySubtitle: CGFloat { scaled(13) }
}

/// Error returned by `AgentStreamStore` operations.
struct AgentStoreError: LocalizedError, Equatable, Sendable {
    enum DeliveryDisposition: Equatable, Sendable {
        case definiteRejection
        case uncertainDelivery
    }

    let message: String
    let disposition: DeliveryDisposition

    init(message: String, disposition: DeliveryDisposition = .definiteRejection) {
        self.message = message
        self.disposition = disposition
    }

    var errorDescription: String? { message }
}

/// Pending permission prompt details (including verbatim hook request when `CAP_PENDING_PROMPT` is available).
struct AgentPromptDetails: Equatable, Sendable {
    let pane: PaneKey
    let promptId: UInt64
    let title: String
    let body: String
    let request: String?
}

/// Extended permission action matching `thurm_proto::PermissionAction`.
enum AgentPermissionActionChoice: Equatable, Sendable {
    case allowOnce
    case allowForSession
    case deny
    case denyWithReason(String)
}

/// An image attachment staged in the macOS composer before sending.
struct AgentPendingAttachment: Identifiable, Equatable, Sendable {
    let id: UUID
    let filename: String
    let mimeType: String
    /// Local file URL if picked/dropped from disk, or materialized into private `thurm-drops`.
    let localURL: URL?
    /// Raw raster bytes (e.g. lossless PNG from clipboard paste).
    let imageData: Data?
    let pixelWidth: Int?
    let pixelHeight: Int?
    let byteCount: UInt64
    var thumbnail: CGImage?
    var isUploading: Bool
    var error: String?

    init(
        id: UUID = UUID(),
        filename: String,
        mimeType: String,
        localURL: URL? = nil,
        imageData: Data? = nil,
        pixelWidth: Int? = nil,
        pixelHeight: Int? = nil,
        byteCount: UInt64,
        thumbnail: CGImage? = nil,
        isUploading: Bool = false,
        error: String? = nil
    ) {
        self.id = id
        self.filename = filename
        self.mimeType = mimeType
        self.localURL = localURL
        self.imageData = imageData
        self.pixelWidth = pixelWidth
        self.pixelHeight = pixelHeight
        self.byteCount = byteCount
        self.thumbnail = thumbnail
        self.isUploading = isUploading
        self.error = error
    }

    static func == (lhs: AgentPendingAttachment, rhs: AgentPendingAttachment) -> Bool {
        lhs.id == rhs.id
            && lhs.filename == rhs.filename
            && lhs.mimeType == rhs.mimeType
            && lhs.localURL == rhs.localURL
            && lhs.imageData == rhs.imageData
            && lhs.pixelWidth == rhs.pixelWidth
            && lhs.pixelHeight == rhs.pixelHeight
            && lhs.byteCount == rhs.byteCount
            && lhs.isUploading == rhs.isUploading
            && lhs.error == rhs.error
    }
}

/// Reason why a pane's follow-up prompt queue is paused and requires explicit user resume.
enum AgentQueuePauseReason: Equatable, Sendable {
    case user
    case turnError
    case interrupted
    case disconnected
    case sendFailed(String)
    case unconfirmedDelivery(String)

    var label: String {
        switch self {
        case .user: return "Paused"
        case .turnError: return "Paused after turn error"
        case .interrupted: return "Paused after stop"
        case .disconnected: return "Paused after disconnect"
        case .sendFailed(let msg): return "Paused: \(msg)"
        case .unconfirmedDelivery(let msg): return "Delivery unconfirmed: \(msg)"
        }
    }
}

/// Bounded per-pane FIFO follow-up queue with explicit pause state and session binding.
struct AgentPanePromptQueue: Equatable, Sendable {
    static let maxItems = 8

    var items: [AgentQueuedPrompt] = []
    var isPaused: Bool = false
    var pauseReason: AgentQueuePauseReason? = nil
    var boundSessionId: String? = nil
    var boundAgentKind: String? = nil
    /// Reserved slot count (0 or 1) for an in-flight queued send so definitive rejection always has room to restore.
    var reservedInFlightCount: Int = 0
    /// Non-retrying status note shown when a dispatched follow-up timed out without acknowledgement.
    var unconfirmedDeliveryMessage: String? = nil

    static let empty = AgentPanePromptQueue()

    var isEmpty: Bool { items.isEmpty }
    var effectiveCount: Int { items.count + reservedInFlightCount }
    var isFull: Bool { effectiveCount >= Self.maxItems }
    var first: AgentQueuedPrompt? { items.first }
}

/// A prompt queued by the user while the agent is mid-turn.
struct AgentQueuedPrompt: Identifiable, Equatable, Sendable {
    let id: UUID
    var text: String
    var attachments: [AgentPendingAttachment]
    let createdAt: Date

    init(id: UUID = UUID(), text: String, attachments: [AgentPendingAttachment] = [], createdAt: Date = Date()) {
        self.id = id
        self.text = text
        self.attachments = attachments
        self.createdAt = createdAt
    }
}

/// Outcome of `Request::AgentPrompt`.
enum AgentPromptSubmitOutcome: String, Equatable, Sendable {
    case submitted = "Submitted"
    case completed = "Completed"
    case needsInput = "NeedsInput"
    case timeout = "Timeout"
    case exited = "Exited"
}

/// Autocomplete suggestion for `@file` mentions via `Request::SearchPaths`.
struct AgentPathSuggestion: Identifiable, Equatable, Sendable {
    let path: String
    let isDirectory: Bool
    var id: String { path }
}

/// Slash command hint surfaced when typing `/` at the start of the composer.
struct AgentSlashHint: Identifiable, Equatable, Sendable {
    let command: String
    let summary: String
    var id: String { command }
}

/// Scoped theme/typography invalidation carrier observed by Agent Chat views instead of
/// subscribing to the global `AgentStreamStore.shared` `ObservableObject`.
@MainActor
@Observable
final class AgentChatThemeState {
    private(set) var revision: UInt64 = 0

    func bump() {
        revision &+= 1
    }
}

/// Shared live-tool liveness derivation used by both `AgentMacLiveWorkingRow` and
/// `AgentMacActivityRailView`. Allows a newly arrived in-flight `ToolCall` to surface immediately
/// before `PaneInfo.agent.status` flips to `.working`, while clearing inferred liveness when a
/// newer pane status reports a settled or blocked state even without a matching `ToolResult`.
struct AgentLiveToolState: Equatable, Sendable {
    let isLiveWorking: Bool
    let activeToolLabel: String?

    static func resolve(
        agentStatus: AgentStatus?,
        activeToolRun: AgentToolRun?,
        suppressedThroughToolSeq: UInt64,
        gitRoot: String? = nil,
        cwd: String? = nil
    ) -> AgentLiveToolState {
        let unsuppressedRun: AgentToolRun? = {
            guard let run = activeToolRun, !run.completed, run.seq > suppressedThroughToolSeq else {
                return nil
            }
            return run
        }()
        let isWorking = agentStatus == .working
        let isLive = isWorking || unsuppressedRun != nil
        let label = unsuppressedRun.map {
            AgentChatActivityGroup.actionLabel(for: $0, active: true, gitRoot: gitRoot, cwd: cwd)
        }
        return AgentLiveToolState(isLiveWorking: isLive, activeToolLabel: label)
    }
}

/// Scoped per-pane live metadata carrier observed by one `AgentChatPaneView` so background
/// updates on other panes never invalidate this pane's SwiftUI view tree.
@MainActor
@Observable
final class AgentPaneLiveState {
    let pane: PaneKey
    private(set) var paneInfoRevision: UInt64 = 0
    private(set) var hasAgent: Bool = false
    private(set) var agentStatus: AgentStatus? = nil
    private(set) var isWorking: Bool = false
    private(set) var isNeedsUnstructuredInput: Bool = false
    private(set) var agentName: String = "Agent"
    private(set) var statusDetail: String? = nil
    private(set) var gitRoot: String? = nil
    private(set) var cwd: String? = nil
    private(set) var promptQueue: AgentPanePromptQueue = .empty
    var queuedPrompt: AgentQueuedPrompt? { promptQueue.first }
    private(set) var isSending: Bool = false
    private(set) var isEditingQueuedPrompt: Bool = false
    private(set) var suppressedThroughToolSeq: UInt64 = 0
    private(set) var acpState: AcpSessionState? = nil
    private(set) var acpTurnRevision: UInt64 = 0

    init(
        pane: PaneKey,
        info: PaneInfo? = nil,
        promptQueue: AgentPanePromptQueue = .empty,
        isSending: Bool = false,
        isEditingQueuedPrompt: Bool = false,
        acpState: AcpSessionState? = nil
    ) {
        self.pane = pane
        self.promptQueue = promptQueue
        self.isSending = isSending
        self.isEditingQueuedPrompt = isEditingQueuedPrompt
        self.acpState = acpState
        sync(info: info, bumpRevision: false)
    }

    func sync(info: PaneInfo?, bumpRevision: Bool) {
        let nextHasAgent = info?.agent != nil
        if hasAgent != nextHasAgent { hasAgent = nextHasAgent }

        let nextStatus = info?.agent?.status
        if agentStatus != nextStatus { agentStatus = nextStatus }

        let nextWorking = nextStatus == .working
        if isWorking != nextWorking { isWorking = nextWorking }

        let nextNeedsInput = info?.agent?.status == .needsInput && info?.agent?.permission == nil
        if isNeedsUnstructuredInput != nextNeedsInput { isNeedsUnstructuredInput = nextNeedsInput }

        let nextName = info?.agent?.name ?? "Agent"
        if agentName != nextName { agentName = nextName }

        let nextDetail = info?.agent?.statusDetail(blockedKind: info?.blockedKind)
        if statusDetail != nextDetail { statusDetail = nextDetail }

        let nextGitRoot = info?.git?.root
        if gitRoot != nextGitRoot { gitRoot = nextGitRoot }

        let nextCwd = info?.cwd
        if cwd != nextCwd { cwd = nextCwd }

        if bumpRevision {
            paneInfoRevision &+= 1
        }
    }

    func setPromptQueue(_ queue: AgentPanePromptQueue) {
        if promptQueue != queue {
            promptQueue = queue
        }
    }

    func setIsSending(_ sending: Bool) {
        if isSending != sending {
            isSending = sending
        }
    }

    func setIsEditingQueuedPrompt(_ editing: Bool) {
        if isEditingQueuedPrompt != editing {
            isEditingQueuedPrompt = editing
        }
    }

    func suppressInFlightTools(throughSeq seq: UInt64) {
        let next = max(suppressedThroughToolSeq, seq)
        if suppressedThroughToolSeq != next {
            suppressedThroughToolSeq = next
        }
    }

    func resetSuppressedToolSeq() {
        if suppressedThroughToolSeq != 0 {
            suppressedThroughToolSeq = 0
        }
    }

    func setAcpState(_ state: AcpSessionState?) {
        guard acpState != state else { return }
        // A queued prompt can start before the client sees an idle notice.
        if acpState?.turnActive != state?.turnActive || acpState?.sessionId != state?.sessionId ||
            acpState?.agent != state?.agent || acpState?.stopping != state?.stopping ||
            (state?.queueCount ?? 0) < (acpState?.queueCount ?? 0) {
            acpTurnRevision &+= 1
        }
        acpState = state
    }
}

/// O(1)-fast-path cache for `AgentChatDisplayItem.turnSummaries(in:gitRoot:cwd:)`.
/// Keyed by `(stream, displayItemsRevision, gitRoot, cwd)` when passed a `PaneAgentStream`
/// (or explicit `revision`), so cache hits and misses both avoid O(N) deep array comparisons
/// and avoid retaining an extra reference that would trigger CoW copies on `displayItems`.
@MainActor
final class AgentTurnSummaryCache {
    private enum CacheSource {
        case none
        case stream
        case displayItems
    }

    private var cacheSource: CacheSource = .none
    private weak var lastStream: PaneAgentStream? = nil
    private var lastDisplayItems: [AgentChatDisplayItem] = []
    private var lastRevision: UInt64? = nil
    private var lastRebuildGeneration: UInt64 = 0
    private var lastGitRoot: String? = nil
    private var lastCwd: String? = nil
    private var cachedSummaries: [String: AgentTurnSummary] = [:]
    /// Fold checkpoint immediately after the last finalized turn boundary (`.user` or `.assistant`)
    /// so live streaming deltas touching only the trailing open turn fold in O(tail) instead of O(N).
    private var settledPrefixCount: Int = 0
    private var settledFoldState = AgentChatDisplayItem.TurnSummaryFoldState()
    private(set) var recomputeCount: Int = 0
    private(set) var fullRecomputeCount: Int = 0

    /// A user row resets all fold inputs. Replay only the truncated first turn
    /// when a later settled user separates it from the cached tail checkpoint.
    private func repairHead(of stream: PaneAgentStream, after revision: UInt64) -> Bool {
        guard revision &+ 1 == stream.displayItemsRevision,
              let trim = stream.lastHeadTrim, trim.revision == stream.displayItemsRevision else { return false }
        let checkpoint = settledPrefixCount - trim.removedRows
        guard checkpoint > 0, trim.firstTailMutation >= checkpoint,
              let boundary = stream.displayItems.prefix(checkpoint).firstIndex(where: {
                  if case .user = $0 { return true }
                  return false
              }) else { return false }

        if let id = trim.removedAssistantID {
            settledFoldState.summaries.removeValue(forKey: id)
        }
        var head = AgentChatDisplayItem.TurnSummaryFoldState()
        for item in stream.displayItems.prefix(boundary) {
            if case .assistant = item { settledFoldState.summaries.removeValue(forKey: item.id) }
            head.consume(item, gitRoot: lastGitRoot, cwd: lastCwd)
        }
        for (id, summary) in head.summaries {
            settledFoldState.summaries[id] = summary
        }
        settledPrefixCount = checkpoint
        return true
    }

    func summaries(
        for stream: PaneAgentStream,
        gitRoot: String?,
        cwd: String?
    ) -> [String: AgentTurnSummary] {
        let rev = stream.displayItemsRevision
        let rebuildGen = stream.displayItemsRebuildGeneration
        if cacheSource == .stream,
           lastStream === stream,
           lastRebuildGeneration == rebuildGen,
           lastGitRoot == gitRoot,
           lastCwd == cwd {
            if lastRevision == rev {
                return settledFoldState.summaries
            }
            if let lastRev = lastRevision,
               let minMutated = stream.earliestMutatedDisplayIndex(after: lastRev, rebuildGeneration: rebuildGen),
               minMutated >= settledPrefixCount || repairHead(of: stream, after: lastRev),
               settledPrefixCount <= stream.displayItems.count {
                let items = stream.displayItems
                // Fast-path: advance the settled checkpoint across any newly finalized turns in the tail;
                // trailing open-turn items cannot emit a summary yet.
                var lastBoundary = settledPrefixCount
                for idx in settledPrefixCount..<items.count {
                    switch items[idx] {
                    case .user, .assistant:
                        lastBoundary = idx + 1
                    case .activity, .notice, .other:
                        break
                    }
                }
                if lastBoundary > settledPrefixCount {
                    for idx in settledPrefixCount..<lastBoundary {
                        settledFoldState.consume(items[idx], gitRoot: gitRoot, cwd: cwd)
                    }
                    settledPrefixCount = lastBoundary
                }
                // Trailing `.activity`/`.notice`/`.other` items after `settledPrefixCount` cannot
                // emit a new turn summary until an `.assistant` item arrives, so `settledFoldState.summaries`
                // is already exact.
                lastRevision = rev
                recomputeCount += 1
                return settledFoldState.summaries
            }
        }

        let items = stream.displayItems
        var lastBoundary = 0
        for idx in 0..<items.count {
            switch items[idx] {
            case .user, .assistant:
                lastBoundary = idx + 1
            case .activity, .notice, .other:
                break
            }
        }
        var state = AgentChatDisplayItem.TurnSummaryFoldState()
        for idx in 0..<lastBoundary {
            state.consume(items[idx], gitRoot: gitRoot, cwd: cwd)
        }
        settledFoldState = state
        settledPrefixCount = lastBoundary
        cachedSummaries = [:]
        cacheSource = .stream
        lastStream = stream
        lastDisplayItems = []
        lastRevision = rev
        lastRebuildGeneration = rebuildGen
        lastGitRoot = gitRoot
        lastCwd = cwd
        recomputeCount += 1
        fullRecomputeCount += 1
        return settledFoldState.summaries
    }

    func summaries(
        for displayItems: [AgentChatDisplayItem],
        gitRoot: String?,
        cwd: String?
    ) -> [String: AgentTurnSummary] {
        if cacheSource == .displayItems, lastGitRoot == gitRoot, lastCwd == cwd {
            let sameStorage = lastDisplayItems.withUnsafeBufferPointer { prev in
                displayItems.withUnsafeBufferPointer { curr in
                    prev.count == curr.count && prev.baseAddress == curr.baseAddress
                }
            }
            if sameStorage {
                return cachedSummaries
            }
            if lastDisplayItems == displayItems {
                lastDisplayItems = displayItems
                return cachedSummaries
            }
        }
        let computed = AgentChatDisplayItem.turnSummaries(
            in: displayItems,
            gitRoot: gitRoot,
            cwd: cwd
        )
        cacheSource = .displayItems
        lastStream = nil
        lastDisplayItems = displayItems
        lastRevision = nil
        lastRebuildGeneration = 0
        settledPrefixCount = 0
        settledFoldState = AgentChatDisplayItem.TurnSummaryFoldState()
        lastGitRoot = gitRoot
        lastCwd = cwd
        cachedSummaries = computed
        recomputeCount += 1
        fullRecomputeCount += 1
        return computed
    }

    func reset() {
        cacheSource = .none
        lastStream = nil
        lastDisplayItems = []
        lastRevision = nil
        lastRebuildGeneration = 0
        settledPrefixCount = 0
        settledFoldState = AgentChatDisplayItem.TurnSummaryFoldState()
        lastGitRoot = nil
        lastCwd = nil
        cachedSummaries = [:]
    }
}

/// Renderable segment produced by grouping `MarkdownBlock.split(_:)` output for an assistant turn.
enum AgentAssistantRenderSegment: Identifiable, Equatable, Sendable {
    case proseRun(id: String, blocks: [MarkdownBlock])
    case code(id: String, language: String?, body: String)
    case table(id: String, headers: [String], alignments: [MarkdownBlock.TableAlignment], rows: [[String]])
    case image(id: String, alt: String, source: String)
    case rule(id: String)

    var id: String {
        switch self {
        case .proseRun(let id, _), .code(let id, _, _), .table(let id, _, _, _),
             .image(let id, _, _), .rule(let id):
            return id
        }
    }
}

/// Parsed segments and extracted image sources for one assistant turn body.
struct AgentParsedAssistantTurn: Equatable, Sendable {
    let segments: [AgentAssistantRenderSegment]
    let imageSources: [String]
}

/// Zero-copy byte-exact wrapper around `String` so caches distinguish canonically equivalent
/// Unicode forms (e.g. NFC vs NFD) without allocating `Data(text.utf8)` on every lookup.
struct UTF8ExactStringKey: Hashable, Sendable {
    let string: String

    nonisolated static func == (lhs: Self, rhs: Self) -> Bool {
        lhs.string.utf8.elementsEqual(rhs.string.utf8)
    }

    nonisolated func hash(into hasher: inout Hasher) {
        let utf8 = string.utf8
        hasher.combine(utf8.count)
        let hashedContiguous = utf8.withContiguousStorageIfAvailable { buf -> Bool in
            hasher.combine(bytes: UnsafeRawBufferPointer(buf))
            return true
        } ?? false
        if !hashedContiguous {
            for byte in utf8 {
                hasher.combine(byte)
            }
        }
    }
}

/// Bounded cache of parsed assistant Markdown segments so `AgentMacAssistantTurnView` parses
/// each unique assistant message at most once across body evaluations and scrolls.
final class AgentAssistantMarkdownCache: @unchecked Sendable {
    static let shared = AgentAssistantMarkdownCache(maxEntries: 512)
    static let maxCachedTextBytes = 64 * 1024

    private let cache: BoundedValueCache<UTF8ExactStringKey, AgentParsedAssistantTurn>

    init(maxEntries: Int = 512) {
        self.cache = BoundedValueCache<UTF8ExactStringKey, AgentParsedAssistantTurn>(maxEntries: maxEntries)
    }

    var entryCount: Int { cache.entryCount }

    nonisolated static func parseUncached(_ text: String) -> AgentParsedAssistantTurn {
        let blocks = MarkdownBlock.split(text)
        var result: [AgentAssistantRenderSegment] = []
        var imageSources: [String] = []
        var pendingProse: [MarkdownBlock] = []
        var idx = 0

        func flushProse() {
            guard !pendingProse.isEmpty else { return }
            result.append(.proseRun(id: "p-\(idx)", blocks: pendingProse))
            pendingProse.removeAll(keepingCapacity: true)
            idx += 1
        }

        for block in blocks {
            switch block {
            case .prose, .heading, .list, .blockquote:
                pendingProse.append(block)
            case .code(let lang, let body):
                flushProse()
                result.append(.code(id: "c-\(idx)", language: lang, body: body))
                idx += 1
            case .table(let headers, let alignments, let rows):
                flushProse()
                result.append(.table(id: "t-\(idx)", headers: headers, alignments: alignments, rows: rows))
                idx += 1
            case .image(let alt, let source):
                flushProse()
                result.append(.image(id: "i-\(idx)", alt: alt, source: source))
                imageSources.append(source)
                idx += 1
            case .rule:
                flushProse()
                result.append(.rule(id: "r-\(idx)"))
                idx += 1
            }
        }
        flushProse()
        return AgentParsedAssistantTurn(segments: result, imageSources: imageSources)
    }

    nonisolated func parsedTurn(for text: String) -> AgentParsedAssistantTurn {
        guard text.utf8.count <= Self.maxCachedTextBytes else {
            return Self.parseUncached(text)
        }
        return cache.value(forKey: UTF8ExactStringKey(string: text)) {
            Self.parseUncached(text)
        }
    }

    nonisolated func removeAll() {
        cache.removeAll()
    }
}

/// Per-pane coordinator for `CAP_AGENT_STREAM` / `CAP_AGENT_MEDIA` subscriptions, pagination,
/// permission prompts, media fetching, prompt queuing, and `@file` path completion on macOS.
@MainActor
final class AgentStreamStore: ObservableObject {
    static let shared = AgentStreamStore()

    @Published private(set) var streams: [PaneKey: PaneAgentStream] = [:]
    @Published private(set) var pendingPrompts: [PaneKey: AgentPromptDetails] = [:]
    @Published private(set) var acpStates: [PaneKey: AcpSessionState] = [:]
    private var acpNoticeHistory: [PaneKey: AcpNoticeHistory] = [:]
    @Published private(set) var promptQueues: [PaneKey: AgentPanePromptQueue] = [:]
    @Published private(set) var queuedPrompts: [PaneKey: AgentQueuedPrompt] = [:]
    @Published private(set) var sendingPanes: Set<PaneKey> = []
    @Published private(set) var themeRevision: UInt64 = 0
    @Published private(set) var paneInfoRevision: [PaneKey: UInt64] = [:]

    let themeState = AgentChatThemeState()
    private var paneStates: [PaneKey: AgentPaneLiveState] = [:]
    private var turnSummaryCaches: [PaneKey: AgentTurnSummaryCache] = [:]
    private var lastKnownPaneInfo: [PaneKey: PaneInfo] = [:]
    private var paneInfoEpoch: [PaneKey: Int] = [:]
    private var hostsRequiringFreshPaneInfo: Set<HostId> = []
    private var activeSendTokens: [PaneKey: Set<UUID>] = [:]
    private var queueDrainGeneration: [PaneKey: UInt64] = [:]
    private var editingQueuePanes: Set<PaneKey> = []
    private enum DeferredQueueDrain {
        case editing(head: UUID, generation: UInt64, epoch: Int, allowErrorStatus: Bool)
        case awaitingReply(token: UUID, head: UUID)
    }
    private var deferredQueueDrains: [PaneKey: DeferredQueueDrain] = [:]

    private struct InFlightQueuedSend {
        enum Phase {
            case preparingAttachments
            case requestIssued
        }

        let token: UUID
        let item: AgentQueuedPrompt
        var boundSessionId: String?
        var boundAgentKind: String?
        let precedingIDs: [UUID]
        let followingIDs: [UUID]
        let isManualSendNow: Bool
        var phase: Phase = .preparingAttachments
        var invalidated: Bool = false
    }
    private var inFlightQueuedSends: [PaneKey: InFlightQueuedSend] = [:]
    private final class WeakViewModelBox {
        weak var value: AgentChatPaneViewModel?
        init(_ value: AgentChatPaneViewModel) { self.value = value }
    }
    private var streamObservers: [PaneKey: [WeakViewModelBox]] = [:]
    private struct PendingResumeBackfillContext {
        let sessionId: String?
        let agentKind: String?
        let previousItems: [AgentItem]
        let targetEarliestSeq: UInt64
    }
    private var subscribedPanes: Set<PaneKey> = []
    private var bridgingPanes: Set<PaneKey> = []
    private var resumeBridgeGeneration: [PaneKey: UInt64] = [:]
    private var pendingResumeBackfills: [PaneKey: PendingResumeBackfillContext] = [:]
    private var pendingDeltas: [PaneKey: AgentStreamDelta] = [:]
    private var deltaFlushTasks: [PaneKey: DispatchWorkItem] = [:]
    private var lastDeltaFlushTime: [PaneKey: CFTimeInterval] = [:]
    private var qlTempFilesByPane: [PaneKey: Set<URL>] = [:]
    private(set) var drainInFlight: Set<PaneKey> = []

    /// Page size used when backfilling/verifying earlier history during a `preserveHistory` resume.
    nonisolated static let resumeBridgePageSize: UInt32 = 150

    /// Maximum backward verification/gap-bridging pages fetched during a `preserveHistory` resume,
    /// sized to cover the stream's full retained history ceiling (`maxItems * 3`).
    nonisolated static func maxResumeBridgePages(
        forHistoryCeiling historyCeiling: Int,
        pageSize: UInt32 = resumeBridgePageSize
    ) -> Int {
        let step = max(1, Int(pageSize))
        return max(1, (max(0, historyCeiling) + step - 1) / step + 2)
    }

    /// Frame-boundary coalescing interval (~60 Hz / 16.7 ms) for rapid `Event::AgentStreamV2` bursts.
    nonisolated static let defaultDeltaCoalesceInterval: TimeInterval = 1.0 / 60.0
    var deltaCoalesceInterval: TimeInterval = AgentStreamStore.defaultDeltaCoalesceInterval
    var nowProvider: @MainActor () -> CFTimeInterval = { CACurrentMediaTime() }

    // MARK: Transport Hooks (overridable in tests)

    var hasCapability: @MainActor (HostId, String) -> Bool = { host, cap in
        Core.shared.hasCapability(host, cap)
    }
    var isConnected: @MainActor (HostId) -> Bool = { host in
        Core.shared.isConnected(host)
    }
    var connectionEpoch: @MainActor (HostId) -> Int = { host in
        Core.shared.connectionEpoch(for: host)
    }
    var connectionID: @MainActor (HostId) -> UInt64 = { host in
        Core.shared.connectionID(for: host)
    }
    var requestAsync: @MainActor (_ object: Any, _ host: HostId, _ timeout: TimeInterval,
                                  _ completion: @escaping @MainActor @Sendable (Any?) -> Void) -> Void = { object, host, timeout, completion in
        Core.shared.requestAsync(object: object, host: host, timeout: timeout, completion: completion)
    }
    var scheduleAcpRefresh: @MainActor (TimeInterval, @escaping @MainActor @Sendable () -> Void) -> Void = {
        delay, action in DispatchQueue.main.asyncAfter(deadline: .now() + delay, execute: action)
    }
    var sendOneWay: @MainActor (_ object: Any, _ host: HostId) -> Void = { object, host in
        Core.shared.send(object: object, host: host)
    }
    var readAgentMediaAll: @MainActor @Sendable (_ host: HostId, _ pane: UInt64, _ id: String) async throws -> (mime: String?, data: Data) = { host, pane, id in
        try await Core.shared.readAgentMediaAll(host: host, pane: pane, id: id)
    }
    var writeTempFileAsync: @MainActor (_ host: HostId, _ name: String, _ data: Data,
                                        _ completion: @escaping @MainActor @Sendable ((path: String?, error: String?)) -> Void) -> Void = { host, name, data, completion in
        Core.shared.writeTempFileAsync(host: host, name: name, data: data, completion: completion)
    }

    private init() {}

    // MARK: Streams & Subscriptions

    func registerStreamObserver(_ viewModel: AgentChatPaneViewModel, for pane: PaneKey) {
        var list = streamObservers[pane, default: []].filter { $0.value != nil && $0.value !== viewModel }
        list.append(WeakViewModelBox(viewModel))
        streamObservers[pane] = list
    }

    func unregisterStreamObserver(_ viewModel: AgentChatPaneViewModel, for pane: PaneKey) {
        guard var list = streamObservers[pane] else { return }
        list.removeAll { $0.value == nil || $0.value === viewModel }
        if list.isEmpty {
            streamObservers.removeValue(forKey: pane)
        } else {
            streamObservers[pane] = list
        }
    }

    private func notifyStreamObservers(for pane: PaneKey, stream: PaneAgentStream) {
        guard var list = streamObservers[pane] else { return }
        list.removeAll { $0.value == nil }
        for box in list {
            box.value?.bindStream(stream)
        }
        if list.isEmpty {
            streamObservers.removeValue(forKey: pane)
        } else {
            streamObservers[pane] = list
        }
    }

    private func notifyPaneStateObservers(for pane: PaneKey, state: AgentPaneLiveState) {
        guard var list = streamObservers[pane] else { return }
        list.removeAll { $0.value == nil }
        for box in list {
            box.value?.bindPaneState(state)
        }
        if list.isEmpty {
            streamObservers.removeValue(forKey: pane)
        } else {
            streamObservers[pane] = list
        }
    }

    private func hasLiveStreamObserver(for pane: PaneKey) -> Bool {
        guard var list = streamObservers[pane] else { return false }
        list.removeAll { $0.value == nil }
        if list.isEmpty {
            streamObservers.removeValue(forKey: pane)
            return false
        }
        streamObservers[pane] = list
        return true
    }

    /// Marks `host` as freshly resynced once `SessionManager.shared.panes` has been repopulated
    /// after reconnect or restore, so newly listed/created panes without a live `PaneActivity` yet
    /// can safely read `SessionManager.shared.panes` again.
    func noteHostResynced(_ host: HostId) {
        hostsRequiringFreshPaneInfo.remove(host)
    }

    private func resolvedPaneInfo(for pane: PaneKey) -> PaneInfo? {
        if let info = lastKnownPaneInfo[pane] {
            return paneInfoEpoch[pane] == connectionEpoch(pane.host) ? info : nil
        }
        guard !hostsRequiringFreshPaneInfo.contains(pane.host) else {
            return nil
        }
        return SessionManager.shared.panes[pane]
    }

    private func activeReservedInFlightCount(for pane: PaneKey) -> Int {
        inFlightQueuedSends[pane]?.invalidated == false ? 1 : 0
    }

    private func livePaneState(for pane: PaneKey) -> AgentPaneLiveState? {
        if let existing = paneStates[pane] {
            return existing
        }
        guard hasLiveStreamObserver(for: pane) else {
            return nil
        }
        return paneState(for: pane)
    }

    /// Returns the waiting head only for the request that observed it. On failure
    /// the caller discards it, including when attachment preparation fails.
    @discardableResult
    private func finishSendIfCurrent(pane: PaneKey, token: UUID) -> UUID? {
        guard var tokens = activeSendTokens[pane], tokens.remove(token) != nil else { return nil }
        if tokens.isEmpty {
            activeSendTokens.removeValue(forKey: pane)
            sendingPanes.remove(pane)
            livePaneState(for: pane)?.setIsSending(false)
        } else {
            activeSendTokens[pane] = tokens
        }
        guard case .awaitingReply(token, let head) = deferredQueueDrains[pane] else { return nil }
        deferredQueueDrains.removeValue(forKey: pane)
        return tokens.isEmpty ? head : nil
    }

    func stream(for pane: PaneKey) -> PaneAgentStream {
        if let existing = streams[pane] {
            return existing
        }
        let created = PaneAgentStream()
        streams[pane] = created
        notifyStreamObservers(for: pane, stream: created)
        return created
    }

    func existingStream(for pane: PaneKey) -> PaneAgentStream? {
        streams[pane]
    }

    func paneState(for pane: PaneKey) -> AgentPaneLiveState {
        if let existing = paneStates[pane] {
            return existing
        }
        let created = AgentPaneLiveState(
            pane: pane,
            info: lastKnownPaneInfo[pane] ?? SessionManager.shared.panes[pane],
            promptQueue: promptQueues[pane] ?? .empty,
            isSending: sendingPanes.contains(pane),
            isEditingQueuedPrompt: editingQueuePanes.contains(pane),
            acpState: acpStates[pane]
        )
        paneStates[pane] = created
        notifyPaneStateObservers(for: pane, state: created)
        return created
    }

    func turnSummaryCache(for pane: PaneKey) -> AgentTurnSummaryCache {
        if let existing = turnSummaryCaches[pane] {
            return existing
        }
        let created = AgentTurnSummaryCache()
        turnSummaryCaches[pane] = created
        return created
    }

    func turnSummaries(
        for pane: PaneKey,
        stream: PaneAgentStream,
        gitRoot: String?,
        cwd: String?
    ) -> [String: AgentTurnSummary] {
        turnSummaryCache(for: pane).summaries(
            for: stream,
            gitRoot: gitRoot,
            cwd: cwd
        )
    }

    func bumpThemeRevision() {
        themeRevision &+= 1
        themeState.bump()
    }

    private func isSettledOrBlockedForSnapshot(_ pane: PaneKey) -> Bool {
        if let status = paneStates[pane]?.agentStatus ?? SessionManager.shared.panes[pane]?.agent?.status {
            return status != .working
        }
        return SessionManager.shared.panes[pane] != nil
    }

    private func reconcileSettledToolStateAfterSnapshot(
        for pane: PaneKey,
        stream s: PaneAgentStream,
        maxSeq: UInt64? = nil
    ) {
        guard let state = paneStates[pane],
              isSettledOrBlockedForSnapshot(pane),
              let activeSeq = s.activeToolRun?.seq else {
            return
        }
        if let maxSeq, activeSeq > maxSeq {
            return
        }
        state.suppressInFlightTools(throughSeq: activeSeq)
    }

    func notePaneInfoUpdated(_ info: PaneInfo) {
        let key = info.key
        let previousAgent = lastKnownPaneInfo[key]?.agent
        let refresh = acpNoticeHistory[key]?.confirmPaneChange(
            from: previousAgent?.sessionId, to: info.agent?.sessionId
        )
        updateTerminalDraftIdentity(for: key, agent: info.agent)
        lastKnownPaneInfo[key] = info
        if isConnected(key.host) {
            paneInfoEpoch[key] = connectionEpoch(key.host)
            if let refresh, let agent = info.agent {
                refreshAcpState(for: key, agentKind: agent.kind, epoch: connectionEpoch(key.host), request: refresh)
            }
        }
        paneInfoRevision[key, default: 0] &+= 1
        if info.agent?.status != .working, pendingDeltas[key] != nil {
            flushPendingDeltas(for: key)
        }
        if let state = livePaneState(for: key) {
            state.sync(info: info, bumpRevision: true)
            if info.agent?.status != .working {
                let streamActiveSeq = streams[key]?.activeToolRun?.seq
                let pendingToolSeq = pendingDeltas[key].flatMap(Self.highestUnresolvedToolStartSeq)
                let settleSeq: UInt64?
                switch (streamActiveSeq, pendingToolSeq) {
                case let (a?, b?): settleSeq = max(a, b)
                case let (a?, nil): settleSeq = a
                case let (nil, b?): settleSeq = b
                case (nil, nil): settleSeq = nil
                }
                if let settleSeq {
                    state.suppressInFlightTools(throughSeq: settleSeq)
                }
            }
        }
        if let permId = info.agent?.permission {
            if pendingPrompts[key]?.promptId != permId {
                pendingPrompts.removeValue(forKey: key)
            }
        } else {
            pendingPrompts.removeValue(forKey: key)
        }
        if info.agent?.permission != nil || (info.agent?.status != .idle &&
            info.agent?.status != .done && info.agent?.status != .error) {
            deferredQueueDrains.removeValue(forKey: key)
        }
        if let agent = info.agent {
            reconcileQueueSession(for: key, agentKind: agent.kind, sessionId: agent.sessionId)
            if agent.status == .error {
                if previousAgent?.status != .error {
                    pauseQueue(for: key, reason: .turnError)
                }
            } else if agent.permission == nil,
                      agent.status == .idle || agent.status == .done,
                      let queue = promptQueues[key], !queue.isEmpty, !queue.isPaused {
                // SessionStart can bind an ID before prompt-submit. Acknowledging Done also
                // returns to Idle without completing another turn.
                if let previousAgent, previousAgent.permission == nil,
                   previousAgent.status == .done || previousAgent.status == agent.status,
                   agent.turns <= previousAgent.turns { return }
                // A fast turn can finish before the wait=false response releases the
                // sending slot. Only this request's success may consume that event.
                if let tokens = activeSendTokens[key], tokens.count == 1, let token = tokens.first,
                   let head = queue.first?.id {
                    deferredQueueDrains[key] = .awaitingReply(token: token, head: head)
                } else {
                    drainQueuedPromptIfReady(for: key)
                }
            }
        }
    }

    private func endBackfill(for pane: PaneKey, clearSavedContext: Bool) {
        bridgingPanes.remove(pane)
        streams[pane]?.retainHistoryCeilingDuringBackfill = false
        if clearSavedContext {
            pendingResumeBackfills.removeValue(forKey: pane)
        }
    }

    private func compatibleSavedBackfill(
        for pane: PaneKey,
        against snap: AgentStreamSnapshot,
        sortedSnap: [AgentItem]
    ) -> PendingResumeBackfillContext? {
        guard let saved = pendingResumeBackfills[pane], snap.supported, !sortedSnap.isEmpty else {
            return nil
        }
        let sameSession = saved.sessionId == nil || snap.sessionId == nil || saved.sessionId == snap.sessionId
        let sameAgent = saved.agentKind == nil || snap.agentKind == nil || saved.agentKind == snap.agentKind
        let savedLastSeq = saved.previousItems.last?.seq ?? 0
        guard sameSession,
              sameAgent,
              snap.totalItems >= savedLastSeq,
              PaneAgentStream.verifiedContinuity(cached: saved.previousItems, incoming: sortedSnap) != .some(false) else {
            return nil
        }
        return saved
    }

    func subscribe(_ pane: PaneKey, limit: UInt32 = 200, preserveHistory: Bool = false) {
        let s = stream(for: pane)
        _ = paneState(for: pane)
        if pendingDeltas[pane] != nil {
            flushPendingDeltas(for: pane)
        }
        endBackfill(for: pane, clearSavedContext: !preserveHistory)
        let bridgeGen = (resumeBridgeGeneration[pane] ?? 0) &+ 1
        resumeBridgeGeneration[pane] = bridgeGen
        guard isConnected(pane.host) else {
            s.markTransientError(message: "\(pane.host) is not connected")
            return
        }
        guard hasCapability(pane.host, "agent-stream") else {
            s.markUnsupported(message: "This daemon does not support structured agent chat.")
            return
        }
        subscribedPanes.insert(pane)
        if s.items.isEmpty {
            s.isLoading = true
        }
        let useV2 = hasCapability(pane.host, "agent-media")
        let reqName = useV2 ? "SubscribeAgentV2" : "SubscribeAgent"
        let epoch = connectionEpoch(pane.host)
        requestAsync([reqName: ["pane": pane.number, "limit": NSNumber(value: limit)]], pane.host, Core.mainThreadTimeout) { [weak self] resp in
            guard let self else {
                s.isLoading = false
                return
            }
            guard self.subscribedPanes.contains(pane),
                  self.connectionEpoch(pane.host) == epoch,
                  self.resumeBridgeGeneration[pane] == bridgeGen else {
                s.isLoading = false
                return
            }
            if let snap = AgentStreamSnapshot(json: resp) {
                if snap.supported {
                    self.reconcileQueueSession(for: pane, agentKind: snap.agentKind, sessionId: snap.sessionId)
                }
                let sortedSnap = PaneAgentStream.dedupSorted(snap.items)
                let snapLastSeq = sortedSnap.last?.seq
                let previousSession = s.sessionId
                let outcome = s.applySnapshot(snap, prepend: false, preserveHistory: preserveHistory)
                switch outcome {
                case .applied(let didReset):
                    self.acpNoticeHistory[pane]?.confirmChange(from: previousSession, to: s.sessionId)
                    if didReset {
                        self.pendingResumeBackfills.removeValue(forKey: pane)
                        self.paneStates[pane]?.resetSuppressedToolSeq()
                    }
                    self.reconcileSettledToolStateAfterSnapshot(for: pane, stream: s, maxSeq: snapLastSeq)
                    if self.pendingDeltas[pane] != nil {
                        self.flushPendingDeltas(for: pane)
                    }
                    if !snap.supported, s.items.isEmpty,
                       let info = SessionManager.shared.panes[pane],
                       PaneAgentStream.isTranscriptCapable(agentKind: info.agent?.kind)
                    {
                        s.markPendingTranscript()
                    } else if preserveHistory, !didReset,
                              let saved = self.compatibleSavedBackfill(for: pane, against: snap, sortedSnap: sortedSnap),
                              let snapFirstSeq = sortedSnap.first?.seq,
                              saved.targetEarliestSeq < snapFirstSeq,
                              snap.hasMore,
                              snapFirstSeq > 1 {
                        // Resume an interrupted history backfill from an earlier Chat switch even
                        // when the displayed tail already starts at `snapFirstSeq`.
                        self.startResumeHistoryBackfill(
                            pane: pane,
                            stream: s,
                            tailSnapshot: snap,
                            previousItems: saved.previousItems,
                            targetEarliestSeq: saved.targetEarliestSeq,
                            epoch: epoch,
                            generation: bridgeGen
                        )
                    } else {
                        self.pendingResumeBackfills.removeValue(forKey: pane)
                    }
                case .appliedNeedsHistoryBackfill(let previousItems, let targetEarliestSeq):
                    // The fresh tail is already published to `s`; reconcile settled tool status
                    // and flush any pending live deltas immediately, then verify and backfill older
                    // history against `previousItems` without blocking live updates.
                    self.reconcileSettledToolStateAfterSnapshot(for: pane, stream: s, maxSeq: snapLastSeq)
                    if self.pendingDeltas[pane] != nil {
                        self.flushPendingDeltas(for: pane)
                    }
                    let effectivePreviousItems: [AgentItem]
                    let effectiveTargetSeq: UInt64
                    if let saved = self.compatibleSavedBackfill(for: pane, against: snap, sortedSnap: sortedSnap),
                       saved.targetEarliestSeq < targetEarliestSeq {
                        effectivePreviousItems = PaneAgentStream.dedupSorted(saved.previousItems + previousItems)
                        effectiveTargetSeq = saved.targetEarliestSeq
                    } else {
                        effectivePreviousItems = previousItems
                        effectiveTargetSeq = targetEarliestSeq
                    }
                    self.pendingResumeBackfills[pane] = PendingResumeBackfillContext(
                        sessionId: snap.sessionId,
                        agentKind: snap.agentKind,
                        previousItems: effectivePreviousItems,
                        targetEarliestSeq: effectiveTargetSeq
                    )
                    self.startResumeHistoryBackfill(
                        pane: pane,
                        stream: s,
                        tailSnapshot: snap,
                        previousItems: effectivePreviousItems,
                        targetEarliestSeq: effectiveTargetSeq,
                        epoch: epoch,
                        generation: bridgeGen
                    )
                }
            } else if let d = resp as? [String: Any], let err = jsonString(d["error"]) {
                s.markTransientError(message: err)
            } else {
                s.markTransientError(message: "Could not load agent transcript.")
            }
        }
    }

    private func startResumeHistoryBackfill(
        pane: PaneKey,
        stream s: PaneAgentStream,
        tailSnapshot: AgentStreamSnapshot,
        previousItems: [AgentItem],
        targetEarliestSeq: UInt64,
        epoch: Int,
        generation: UInt64
    ) {
        let sortedTail = PaneAgentStream.dedupSorted(tailSnapshot.items)
        guard let tailFirstSeq = sortedTail.first?.seq,
              tailFirstSeq > 1,
              tailSnapshot.hasMore,
              isConnected(pane.host) else {
            return
        }
        let tailLastSeq = sortedTail.last?.seq
        let historyCeiling = s.maxItems * 3
        let maxPages = Self.maxResumeBridgePages(forHistoryCeiling: historyCeiling)
        bridgingPanes.insert(pane)
        s.retainHistoryCeilingDuringBackfill = true
        fetchResumeBackfillPage(
            pane: pane,
            stream: s,
            tailSnapshot: tailSnapshot,
            tailFirstSeq: tailFirstSeq,
            tailLastSeq: tailLastSeq,
            tailCount: sortedTail.count,
            previousItems: previousItems,
            targetEarliestSeq: targetEarliestSeq,
            beforeSeq: tailFirstSeq,
            accumulatedOlderItems: [],
            earliestHasMore: tailSnapshot.hasMore,
            maxTotalItems: tailSnapshot.totalItems,
            remainingPages: maxPages,
            epoch: epoch,
            generation: generation
        )
    }

    private func commitAccumulatedOlderHistory(
        pane: PaneKey,
        stream s: PaneAgentStream,
        tailSnapshot: AgentStreamSnapshot,
        tailFirstSeq: UInt64,
        tailLastSeq: UInt64?,
        olderItems: [AgentItem],
        hasMore: Bool,
        totalItems: UInt64,
        clearSavedContext: Bool
    ) {
        endBackfill(for: pane, clearSavedContext: clearSavedContext)
        guard !olderItems.isEmpty else { return }
        if let currentEarliest = s.earliestSeq, currentEarliest > tailFirstSeq {
            // Live updates pruned past the backfill join point (`tailFirstSeq`); do not merge a
            // disjoint prefix or mark pagination exhausted.
            return
        }
        let olderSnap = AgentStreamSnapshot(
            pane: tailSnapshot.pane,
            supported: tailSnapshot.supported,
            agentKind: tailSnapshot.agentKind,
            sessionId: tailSnapshot.sessionId,
            items: olderItems,
            hasMore: hasMore,
            totalItems: totalItems
        )
        s.applySnapshot(olderSnap, prepend: true)
        reconcileSettledToolStateAfterSnapshot(for: pane, stream: s, maxSeq: tailLastSeq)
    }

    private func fetchResumeBackfillPage(
        pane: PaneKey,
        stream s: PaneAgentStream,
        tailSnapshot: AgentStreamSnapshot,
        tailFirstSeq: UInt64,
        tailLastSeq: UInt64?,
        tailCount: Int,
        previousItems: [AgentItem],
        targetEarliestSeq: UInt64,
        beforeSeq: UInt64,
        accumulatedOlderItems: [AgentItem],
        earliestHasMore: Bool,
        maxTotalItems: UInt64,
        remainingPages: Int,
        epoch: Int,
        generation: UInt64
    ) {
        guard beforeSeq > 1,
              earliestHasMore,
              remainingPages > 0,
              isConnected(pane.host) else {
            let completedNormally = beforeSeq <= 1 || !earliestHasMore || remainingPages <= 0
            commitAccumulatedOlderHistory(
                pane: pane,
                stream: s,
                tailSnapshot: tailSnapshot,
                tailFirstSeq: tailFirstSeq,
                tailLastSeq: tailLastSeq,
                olderItems: accumulatedOlderItems,
                hasMore: earliestHasMore,
                totalItems: maxTotalItems,
                clearSavedContext: completedNormally
            )
            return
        }
        let useV2 = hasCapability(pane.host, "agent-media")
        let reqName = useV2 ? "AgentStreamPageV2" : "AgentStreamPage"
        requestAsync(
            [reqName: ["pane": pane.number, "before_seq": NSNumber(value: beforeSeq), "limit": NSNumber(value: Self.resumeBridgePageSize)]],
            pane.host,
            Core.mainThreadTimeout
        ) { [weak self] resp in
            guard let self else { return }
            guard self.subscribedPanes.contains(pane),
                  self.connectionEpoch(pane.host) == epoch,
                  self.resumeBridgeGeneration[pane] == generation,
                  self.bridgingPanes.contains(pane) else {
                return
            }
            guard let page = AgentStreamSnapshot(json: resp),
                  page.supported,
                  !page.items.isEmpty else {
                self.commitAccumulatedOlderHistory(
                    pane: pane,
                    stream: s,
                    tailSnapshot: tailSnapshot,
                    tailFirstSeq: tailFirstSeq,
                    tailLastSeq: tailLastSeq,
                    olderItems: accumulatedOlderItems,
                    hasMore: earliestHasMore,
                    totalItems: maxTotalItems,
                    clearSavedContext: false
                )
                return
            }
            let sameSession = tailSnapshot.sessionId == nil || page.sessionId == nil || tailSnapshot.sessionId == page.sessionId
            let sameAgent = tailSnapshot.agentKind == nil || page.agentKind == nil || tailSnapshot.agentKind == page.agentKind
            guard sameSession && sameAgent else {
                self.endBackfill(for: pane, clearSavedContext: true)
                return
            }

            let olderPageItems = page.items.filter { $0.seq < tailFirstSeq }
            let mergedOlder = PaneAgentStream.dedupSorted(olderPageItems + accumulatedOlderItems)
            guard let newOldest = mergedOlder.first?.seq, newOldest < beforeSeq else {
                self.commitAccumulatedOlderHistory(
                    pane: pane,
                    stream: s,
                    tailSnapshot: tailSnapshot,
                    tailFirstSeq: tailFirstSeq,
                    tailLastSeq: tailLastSeq,
                    olderItems: accumulatedOlderItems,
                    hasMore: earliestHasMore,
                    totalItems: maxTotalItems,
                    clearSavedContext: false
                )
                return
            }
            let updatedTotal = max(maxTotalItems, page.totalItems)
            let historyCeiling = s.maxItems * 3
            let reachedTarget = newOldest <= targetEarliestSeq || !page.hasMore || newOldest <= 1
            let reachedCeiling = mergedOlder.count + tailCount >= historyCeiling

            switch PaneAgentStream.verifiedContinuity(cached: previousItems, incoming: mergedOlder) {
            case .some(false):
                // Cached prefix disagrees with daemon history (rewritten transcript): stop and keep
                // the live tail already displayed without prepending obsolete cached turns.
                self.endBackfill(for: pane, clearSavedContext: true)
            case .some(true), .none:
                if reachedTarget || reachedCeiling || remainingPages <= 1 {
                    self.commitAccumulatedOlderHistory(
                        pane: pane,
                        stream: s,
                        tailSnapshot: tailSnapshot,
                        tailFirstSeq: tailFirstSeq,
                        tailLastSeq: tailLastSeq,
                        olderItems: mergedOlder,
                        hasMore: page.hasMore,
                        totalItems: updatedTotal,
                        clearSavedContext: true
                    )
                } else {
                    self.fetchResumeBackfillPage(
                        pane: pane,
                        stream: s,
                        tailSnapshot: tailSnapshot,
                        tailFirstSeq: tailFirstSeq,
                        tailLastSeq: tailLastSeq,
                        tailCount: tailCount,
                        previousItems: previousItems,
                        targetEarliestSeq: targetEarliestSeq,
                        beforeSeq: newOldest,
                        accumulatedOlderItems: mergedOlder,
                        earliestHasMore: page.hasMore,
                        maxTotalItems: updatedTotal,
                        remainingPages: remainingPages - 1,
                        epoch: epoch,
                        generation: generation
                    )
                }
            }
        }
    }

    func unsubscribe(_ pane: PaneKey) {
        // Cancel any in-flight backfill request, but retain `pendingResumeBackfills[pane]` so the
        // next preserved Chat switch can finish recovering the originally loaded history.
        endBackfill(for: pane, clearSavedContext: false)
        resumeBridgeGeneration[pane, default: 0] &+= 1
        cancelPendingDeltas(for: pane)
        let wasSubscribed = subscribedPanes.remove(pane) != nil
        guard wasSubscribed, isConnected(pane.host) else { return }
        sendOneWay(["UnsubscribeAgent": ["pane": pane.number]], pane.host)
    }

    func loadOlder(_ pane: PaneKey, limit: UInt32 = 150) {
        let s = stream(for: pane)
        guard !bridgingPanes.contains(pane), !s.isLoadingOlder, s.hasMore, let before = s.earliestSeq, before > 1 else { return }
        guard isConnected(pane.host) else { return }
        s.isLoadingOlder = true
        let useV2 = hasCapability(pane.host, "agent-media")
        let reqName = useV2 ? "AgentStreamPageV2" : "AgentStreamPage"
        let epoch = connectionEpoch(pane.host)
        requestAsync(
            [reqName: ["pane": pane.number, "before_seq": NSNumber(value: before), "limit": NSNumber(value: limit)]],
            pane.host,
            Core.mainThreadTimeout
        ) { [weak self] resp in
            guard let self else {
                s.isLoadingOlder = false
                return
            }
            guard self.subscribedPanes.contains(pane), self.connectionEpoch(pane.host) == epoch else {
                s.isLoadingOlder = false
                return
            }
            if let snap = AgentStreamSnapshot(json: resp) {
                s.applySnapshot(snap, prepend: true)
                if let saved = self.pendingResumeBackfills[pane],
                   !s.hasMore || (s.earliestSeq ?? .max) <= saved.targetEarliestSeq {
                    self.pendingResumeBackfills.removeValue(forKey: pane)
                }
            } else if let d = resp as? [String: Any], let err = jsonString(d["error"]) {
                s.markTransientError(message: err)
            } else {
                s.isLoadingOlder = false
            }
        }
    }

    nonisolated static func mergeDeltas(
        _ existing: AgentStreamDelta,
        _ incoming: AgentStreamDelta
    ) -> AgentStreamDelta {
        if incoming.reset {
            return incoming
        }
        return AgentStreamDelta(
            pane: incoming.pane,
            supported: incoming.supported,
            agentKind: incoming.agentKind ?? existing.agentKind,
            sessionId: incoming.sessionId ?? existing.sessionId,
            reset: existing.reset,
            items: existing.items + incoming.items,
            hasMore: existing.hasMore,
            totalItems: max(existing.totalItems, incoming.totalItems)
        )
    }

    nonisolated static func highestUnresolvedToolStartSeq(_ delta: AgentStreamDelta) -> UInt64? {
        var openCallSeqByID: [String: UInt64] = [:]
        var openAnonymousSeqs: [UInt64] = []
        for item in delta.items {
            switch item.kind {
            case .toolCall(let callId, _, _, _, _):
                if callId.isEmpty {
                    openAnonymousSeqs.append(item.seq)
                } else {
                    openCallSeqByID[callId] = item.seq
                }
            case .toolResult(let callId, _, _, _, _):
                if callId.isEmpty {
                    if !openAnonymousSeqs.isEmpty { openAnonymousSeqs.removeLast() }
                } else {
                    openCallSeqByID.removeValue(forKey: callId)
                }
            case .user:
                openCallSeqByID.removeAll(keepingCapacity: true)
                openAnonymousSeqs.removeAll(keepingCapacity: true)
            case .assistant, .thinking, .notice, .other:
                break
            }
        }
        switch (openCallSeqByID.values.max(), openAnonymousSeqs.max()) {
        case let (a?, b?): return max(a, b)
        case let (a?, nil): return a
        case let (nil, b?): return b
        case (nil, nil): return nil
        }
    }

    nonisolated static func containsUnresolvedToolStart(_ delta: AgentStreamDelta) -> Bool {
        highestUnresolvedToolStartSeq(delta) != nil
    }

    func hasPendingDeltas(for pane: PaneKey) -> Bool {
        pendingDeltas[pane] != nil
    }

    func flushPendingDeltas(for pane: PaneKey) {
        if let work = deltaFlushTasks.removeValue(forKey: pane) {
            work.cancel()
        }
        guard let pending = pendingDeltas.removeValue(forKey: pane) else { return }
        guard let s = streams[pane] ?? (subscribedPanes.contains(pane) ? stream(for: pane) : nil) else { return }
        lastDeltaFlushTime[pane] = nowProvider()
        if pending.supported {
            reconcileQueueSession(for: pane, agentKind: pending.agentKind, sessionId: pending.sessionId)
        }
        if pending.reset {
            paneStates[pane]?.resetSuppressedToolSeq()
        }
        let previousSession = s.sessionId
        s.applyDelta(pending)
        acpNoticeHistory[pane]?.confirmChange(from: previousSession, to: s.sessionId)
    }

    func cancelPendingDeltas(for pane: PaneKey) {
        if let work = deltaFlushTasks.removeValue(forKey: pane) {
            work.cancel()
        }
        pendingDeltas.removeValue(forKey: pane)
    }

    func applyEvent(name: String, payload: Any?, host: HostId) {
        guard name == "AgentStream" || name == "AgentStreamV2" else { return }
        guard let delta = AgentStreamDelta(json: payload) else { return }
        let key = PaneKey(host, delta.pane)
        guard streams[key] != nil || subscribedPanes.contains(key) else { return }

        if let existing = pendingDeltas[key] {
            pendingDeltas[key] = Self.mergeDeltas(existing, delta)
        } else {
            pendingDeltas[key] = delta
        }

        if delta.reset {
            // Live reset supersedes any in-flight or saved resume history backfill.
            endBackfill(for: key, clearSavedContext: true)
            resumeBridgeGeneration[key, default: 0] &+= 1
        }

        let interval = max(0, deltaCoalesceInterval)
        let now = nowProvider()
        let lastFlush = lastDeltaFlushTime[key] ?? -.infinity
        let immediateToolStart = Self.containsUnresolvedToolStart(delta)
            && deltaFlushTasks[key] == nil
            && (now - lastFlush) >= interval

        if interval == 0 || immediateToolStart {
            flushPendingDeltas(for: key)
            return
        }

        guard deltaFlushTasks[key] == nil else { return }
        let work = DispatchWorkItem { [weak self] in
            MainActor.assumeIsolated {
                self?.flushPendingDeltas(for: key)
            }
        }
        deltaFlushTasks[key] = work
        DispatchQueue.main.asyncAfter(deadline: .now() + interval, execute: work)
    }

    // MARK: Permission Prompts & NeedsInput

    func recordNotifyPrompt(pane: PaneKey, title: String, body: String, permission: UInt64?, request: String?) {
        guard let permission else { return }
        pendingPrompts[pane] = AgentPromptDetails(
            pane: pane,
            promptId: permission,
            title: title,
            body: body,
            request: request
        )
    }

    func answerPermission(
        pane: PaneKey,
        promptId: UInt64,
        action: AgentPermissionActionChoice,
        completion: (@MainActor @Sendable (String?) -> Void)? = nil
    ) {
        SessionManager.shared.paneDidReceiveUserInteraction(pane)
        let payload: [String: Any]
        if hasCapability(pane.host, "permission-actions") {
            let wireAction: Any
            switch action {
            case .allowOnce: wireAction = "AllowOnce"
            case .allowForSession: wireAction = "AllowForSession"
            case .deny: wireAction = "Deny"
            case .denyWithReason(let reason):
                wireAction = ["DenyWithReason": ["reason": reason]]
            }
            payload = ["AnswerPermissionWith": [
                "pane": pane.number,
                "prompt": NSNumber(value: promptId),
                "action": wireAction,
            ]]
        } else {
            let allow: Bool
            switch action {
            case .allowOnce, .allowForSession: allow = true
            case .deny, .denyWithReason: allow = false
            }
            payload = ["AnswerPermission": [
                "pane": pane.number,
                "prompt": NSNumber(value: promptId),
                "allow": allow,
            ]]
        }
        requestAsync(payload, pane.host, Core.mainThreadTimeout) { [weak self] resp in
            if let d = resp as? [String: Any], let err = jsonString(d["error"]) {
                completion?(err)
                return
            }
            guard resp != nil else {
                completion?("\(pane.host) is not connected")
                return
            }
            Notifications.shared.withdrawPermission(pane: pane)
            if self?.pendingPrompts[pane]?.promptId == promptId {
                self?.pendingPrompts.removeValue(forKey: pane)
            }
            completion?(nil)
        }
    }

    // MARK: ACP Session Controls

    func acpState(for pane: PaneKey) -> AcpSessionState? {
        acpStates[pane]
    }

    private func refreshAcpState(
        for pane: PaneKey, agentKind: String, epoch: Int, request: AcpNoticeHistory.Refresh
    ) {
        // A transcript subscription would also mark an unseen pane as read.
        // Recheck before every read as the session can change during backoff.
        guard isConnected(pane.host), connectionEpoch(pane.host) == epoch,
              acpNoticeHistory[pane]?.isCurrent(request) == true,
              let original = lastKnownPaneInfo[pane]?.agent, original.kind == agentKind,
              original.sessionId == request.sessionId else { return }
        sendAcpExtResult(
            pane: pane, method: "acp.state",
            params: ["pane": pane.number, "session_id": request.sessionId]
        ) { [weak self] payload, error in
            guard let self, self.isConnected(pane.host), self.connectionEpoch(pane.host) == epoch,
                  let agent = self.lastKnownPaneInfo[pane]?.agent, agent.kind == agentKind,
                  agent.sessionId == request.sessionId else { return }
            if let error, AcpNoticeHistory.isTransientFailure(error) || error == "\(pane.host) is not connected",
               let retry = self.acpNoticeHistory[pane]?.retryAfterTimeout(request) {
                self.scheduleAcpRefresh(retry.retryDelay) { [weak self] in
                    self?.refreshAcpState(for: pane, agentKind: agentKind, epoch: epoch, request: retry)
                }
                return
            }
            guard let state = self.acpNoticeHistory[pane]?.recoveredState(
                for: request, pane: pane.id, agent: agent.kind, permission: agent.permission,
                response: payload.flatMap { AcpSessionState(json: $0) }, error: error
            ) else { return }
            self.applyAcpState(state, for: pane)
        }
    }

    func recordAcpState(host: String, payload: [String: Any]) {
        guard let state = AcpSessionState(json: payload) else { return }
        applyAcpState(state, for: PaneKey(host, state.pane))
    }

    private func applyAcpState(_ state: AcpSessionState, for key: PaneKey) {
        guard acpNoticeHistory[key, default: AcpNoticeHistory()].accept(state) else { return }
        if state.closed {
            acpStates.removeValue(forKey: key)
            paneStates[key]?.setAcpState(nil)
            pendingRewinds.removeValue(forKey: key)
        } else {
            acpStates[key] = state
            paneStates[key]?.setAcpState(state)
        }
        SessionManager.shared.acpStateDidChange(for: key)
    }

    struct PendingRewindIdentity: Equatable {
        let token: UInt64
        let agentKind: String
        let previousSessionId: String?
        var branchSessionId: String?
        var tentativelyPreservedSessionId: String? = nil
    }

    private var pendingRewinds: [PaneKey: PendingRewindIdentity] = [:]
    private var nextPendingRewindToken: UInt64 = 1

    func hasPendingRewindInFlight(for pane: PaneKey) -> Bool {
        guard let pending = pendingRewinds[pane] else { return false }
        return pending.branchSessionId == nil
    }

    @discardableResult
    func beginPendingRewind(for pane: PaneKey) -> UInt64? {
        if hasPendingRewindInFlight(for: pane) {
            return nil
        }
        let entry = terminalDrafts[pane]
        let acp = acpStates[pane]
        let knownAgent = lastKnownPaneInfo[pane]?.agent
        guard let kind = entry?.agentKind ?? acp?.agent ?? knownAgent?.kind else { return nil }
        let prevSession = entry?.sessionId
            ?? Self.normalizedSessionId(acp?.sessionId)
            ?? Self.normalizedSessionId(knownAgent?.sessionId)
        let token = nextPendingRewindToken
        nextPendingRewindToken &+= 1
        if nextPendingRewindToken == 0 {
            nextPendingRewindToken = 1
        }
        pendingRewinds[pane] = PendingRewindIdentity(
            token: token,
            agentKind: kind,
            previousSessionId: prevSession,
            branchSessionId: nil
        )
        return token
    }

    func finishPendingRewind(for pane: PaneKey, token: UInt64, branchSessionId: String?, succeeded: Bool) {
        guard let pending = pendingRewinds[pane], pending.token == token else { return }
        let branch = Self.normalizedSessionId(branchSessionId)
        if !succeeded {
            pendingRewinds.removeValue(forKey: pane)
            if pending.tentativelyPreservedSessionId != nil,
               terminalDrafts[pane]?.sessionId != pending.previousSessionId
            {
                terminalDrafts[pane]?.draft.clear()
            }
            return
        }
        guard let branch else {
            pendingRewinds.removeValue(forKey: pane)
            return
        }
        if let preserved = pending.tentativelyPreservedSessionId {
            pendingRewinds.removeValue(forKey: pane)
            if preserved != branch {
                terminalDrafts[pane]?.draft.clear()
            }
        } else if terminalDrafts[pane]?.sessionId == branch {
            pendingRewinds.removeValue(forKey: pane)
        } else {
            var updated = pending
            updated.branchSessionId = branch
            pendingRewinds[pane] = updated
        }
    }

    static let acpSessionMutationTimeout: TimeInterval = 30

    nonisolated static func shouldWithdrawAcpPermission(
        answeredPromptId: UInt64,
        pendingPromptId: UInt64?,
        acpPendingPermissionId: UInt64?,
        paneInfoPermissionId: UInt64?
    ) -> Bool {
        if let pendingPromptId, pendingPromptId != answeredPromptId { return false }
        if let acpPendingPermissionId, acpPendingPermissionId != answeredPromptId { return false }
        if let paneInfoPermissionId, paneInfoPermissionId != answeredPromptId { return false }
        return pendingPromptId == answeredPromptId
            || acpPendingPermissionId == answeredPromptId
            || paneInfoPermissionId == answeredPromptId
    }

    private func sendAcpExt(
        pane: PaneKey,
        method: String,
        params: [String: Any],
        timeout: TimeInterval = Core.mainThreadTimeout,
        completion: (@MainActor @Sendable (String?) -> Void)?
    ) {
        sendAcpExtResult(pane: pane, method: method, params: params, timeout: timeout) { _, err in
            completion?(err)
        }
    }

    private func sendAcpExtResult(
        pane: PaneKey,
        method: String,
        params: [String: Any],
        timeout: TimeInterval = Core.mainThreadTimeout,
        completion: (@MainActor @Sendable ([String: Any]?, String?) -> Void)?
    ) {
        guard let data = try? JSONSerialization.data(withJSONObject: params),
              let paramsText = String(data: data, encoding: .utf8)
        else {
            completion?(nil, "failed to encode ACP request")
            return
        }
        requestAsync(["Ext": ["method": method, "params": paramsText]], pane.host, timeout) { resp in
            if let d = resp as? [String: Any], let err = jsonString(d["error"]) {
                completion?(nil, err)
                return
            }
            guard let d = resp as? [String: Any] else {
                completion?(nil, "\(pane.host) is not connected")
                return
            }
            let payload: [String: Any]? = jsonString(d["Text"]).flatMap { text in
                guard let textData = text.data(using: .utf8) else { return nil }
                return (try? JSONSerialization.jsonObject(with: textData)) as? [String: Any]
            }
            completion?(payload, nil)
        }
    }

    func answerAcpPermission(
        pane: PaneKey,
        promptId: UInt64,
        optionId: String?,
        cancelled: Bool = false,
        completion: (@MainActor @Sendable (String?) -> Void)? = nil
    ) {
        SessionManager.shared.paneDidReceiveUserInteraction(pane)
        var params: [String: Any] = [
            "pane": pane.number,
            "prompt_id": NSNumber(value: promptId),
            "cancelled": cancelled,
        ]
        if let optionId, !optionId.isEmpty {
            params["option_id"] = optionId
        }
        sendAcpExt(pane: pane, method: "acp.permission", params: params) { [weak self] err in
            if err == nil {
                if let self, Self.shouldWithdrawAcpPermission(
                    answeredPromptId: promptId,
                    pendingPromptId: self.pendingPrompts[pane]?.promptId,
                    acpPendingPermissionId: self.acpStates[pane]?.pendingPermissionId,
                    paneInfoPermissionId: self.lastKnownPaneInfo[pane]?.agent?.permission
                ) {
                    Notifications.shared.withdrawPermission(pane: pane)
                }
                if self?.pendingPrompts[pane]?.promptId == promptId {
                    self?.pendingPrompts.removeValue(forKey: pane)
                }
            }
            completion?(err)
        }
    }

    func steerAcpPrompt(
        pane: PaneKey,
        text: String,
        attachments: [AgentPendingAttachment] = [],
        delivery: AcpPromptDelivery = .followUp,
        expectedTurnId: String? = nil,
        completion: (@MainActor @Sendable (String?) -> Void)? = nil
    ) {
        let turnId = delivery == .interrupt ? (expectedTurnId ?? acpState(for: pane)?.turnId) : nil
        SessionManager.shared.paneDidReceiveUserInteraction(pane)
        guard !attachments.isEmpty else {
            sendAcpSteerRequest(pane: pane, text: text, attachmentPaths: [], delivery: delivery,
                                expectedTurnId: turnId, completion: completion)
            return
        }
        guard let expected = acpState(for: pane), !expected.closed,
              let session = expected.sessionId, !session.isEmpty else {
            completion?("Wait for the agent session before sending attachments.")
            return
        }
        let epoch = connectionEpoch(pane.host)
        guard isConnected(pane.host) else {
            completion?("\(pane.host) is not connected")
            return
        }
        let live = paneState(for: pane)
        let turn = live.acpTurnRevision
        let tail = streams[pane]?.items.last?.seq
        materializeAttachments(pane: pane, attachments: attachments) { [weak self] resolvedResult in
            guard let self else {
                completion?("Cancelled")
                return
            }
            guard self.connectionEpoch(pane.host) == epoch, self.isConnected(pane.host) else {
                completion?("\(pane.host) disconnected")
                return
            }
            switch resolvedResult {
            case .failure(let err):
                completion?(err.message)
            case .success(let paths):
                guard let current = self.acpState(for: pane),
                      current.matchesSession(expected),
                      current.pendingPermissionId == nil,
                      delivery == .followUp || (self.paneStates[pane] === live &&
                        (turnId != nil || (live.acpTurnRevision == turn && !self.hasNewPrompt(for: pane, after: tail))) &&
                        AgentChatWorkspacePolicy.secondaryDelivery(acp: current) != nil &&
                        AgentChatWorkspacePolicy.secondaryDelivery(acp: current) == AgentChatWorkspacePolicy.secondaryDelivery(acp: expected))
                else {
                    completion?("The session changed. Review your draft before sending.")
                    return
                }
                self.sendAcpSteerRequest(
                    pane: pane,
                    text: text,
                    attachmentPaths: paths,
                    delivery: delivery,
                    expectedTurnId: turnId,
                    completion: completion
                )
            }
        }
    }

    private func hasNewPrompt(for pane: PaneKey, after tail: UInt64?) -> Bool {
        // Loading history can reveal the original prompt below the captured transcript tail.
        guard let stream = streams[pane] else { return false }
        for item in stream.items.reversed() {
            if let tail, item.seq <= tail { break }
            if case .user = item.kind { return true }
        }
        return false
    }

    private func sendAcpSteerRequest(
        pane: PaneKey,
        text: String,
        attachmentPaths: [String],
        delivery: AcpPromptDelivery,
        expectedTurnId: String?,
        completion: (@MainActor @Sendable (String?) -> Void)?
    ) {
        var params: [String: Any] = [
            "pane": pane.number,
            "text": text,
            "delivery": delivery.rawValue,
        ]
        if delivery == .interrupt {
            guard expectedTurnId == acpState(for: pane)?.turnId else {
                completion?("The active turn changed. Review your draft before sending.")
                return
            }
            if let expectedTurnId { params["expected_turn_id"] = expectedTurnId }
        }
        if !attachmentPaths.isEmpty {
            params["attachments"] = attachmentPaths
        }
        sendAcpExt(pane: pane, method: "acp.steer", params: params, completion: completion)
    }

    func rewindAcpSession(
        pane: PaneKey,
        messageId: String,
        fingerprint: String? = nil,
        completion: (@MainActor @Sendable (String?) -> Void)? = nil
    ) {
        guard !hasPendingRewindInFlight(for: pane) else {
            completion?("A rewind is already in progress for this pane.")
            return
        }
        var params: [String: Any] = [
            "pane": pane.number,
            "message_id": messageId,
        ]
        if let fingerprint, !fingerprint.isEmpty {
            params["fingerprint"] = fingerprint
        }
        let rewindToken = beginPendingRewind(for: pane)
        sendAcpExtResult(
            pane: pane,
            method: "acp.rewind",
            params: params,
            timeout: Self.acpSessionMutationTimeout
        ) { [weak self] payload, err in
            let branchSessionId = payload.flatMap { AcpSessionState(json: $0)?.sessionId }
            if let rewindToken {
                self?.finishPendingRewind(
                    for: pane,
                    token: rewindToken,
                    branchSessionId: branchSessionId,
                    succeeded: err == nil
                )
            }
            completion?(err)
        }
    }

    func forkAcpSession(
        pane: PaneKey,
        messageId: String? = nil,
        completion: (@MainActor @Sendable (String?) -> Void)? = nil
    ) {
        var params: [String: Any] = ["pane": pane.number]
        if let messageId, !messageId.isEmpty {
            params["message_id"] = messageId
        }
        sendAcpExt(
            pane: pane,
            method: "acp.fork",
            params: params,
            timeout: Self.acpSessionMutationTimeout,
            completion: completion
        )
    }

    func cancelAcpTurn(
        pane: PaneKey,
        completion: (@MainActor @Sendable (String?) -> Void)? = nil
    ) {
        sendAcpExt(pane: pane, method: "acp.cancel", params: ["pane": pane.number], completion: completion)
    }

    func interruptAgent(pane: PaneKey, completion: (@MainActor @Sendable (String?) -> Void)? = nil) {
        SessionManager.shared.paneDidReceiveUserInteraction(pane)
        pauseQueue(for: pane, reason: .interrupted)
        AgentPromptQueue.shared.pauseQueue(for: pane)
        if hasCapability(pane.host, "agent-interrupt") {
            requestAsync(["InterruptAgent": ["pane": pane.number]], pane.host, Core.mainThreadTimeout) { resp in
                if let d = resp as? [String: Any], let err = jsonString(d["error"]) {
                    completion?(err)
                } else {
                    completion?(nil)
                }
            }
        } else {
            // Legacy fallback: send Escape / Ctrl-C directly.
            Core.shared.input(pane, text: "\u{1b}")
            completion?(nil)
        }
    }

    func captureTail(pane: PaneKey, lines: UInt32 = 40, completion: @escaping @MainActor @Sendable (String?) -> Void) {
        let epoch = connectionEpoch(pane.host)
        requestAsync(
            ["Capture": ["pane": pane.number, "opts": ["lines": NSNumber(value: lines), "scrollback": false, "ansi": false]]],
            pane.host,
            4
        ) { [weak self] resp in
            guard let self, self.connectionEpoch(pane.host) == epoch else {
                completion(nil)
                return
            }
            if let v = JSON.variant(resp), v.name == "Text", let text = v.payload as? String {
                completion(text)
            } else {
                completion(nil)
            }
        }
    }

    func sendOptionKey(pane: PaneKey, key: String) {
        SessionManager.shared.paneDidReceiveUserInteraction(pane)
        Core.shared.input(pane, text: key)
        Core.shared.input(pane, text: "\r")
    }

    // MARK: Sending & Queuing Prompts

    func promptQueue(for pane: PaneKey) -> AgentPanePromptQueue {
        var queue = promptQueues[pane] ?? .empty
        queue.reservedInFlightCount = activeReservedInFlightCount(for: pane)
        return queue
    }

    private func setPromptQueue(_ queue: AgentPanePromptQueue, for pane: PaneKey) {
        var normalized = queue
        normalized.reservedInFlightCount = activeReservedInFlightCount(for: pane)
        // A reorder away and back must not revive an earlier completion.
        if normalized.isEmpty || normalized.isPaused || normalized.first?.id != promptQueues[pane]?.first?.id {
            deferredQueueDrains.removeValue(forKey: pane)
        }
        if normalized.isEmpty && normalized.unconfirmedDeliveryMessage == nil && normalized.reservedInFlightCount == 0 {
            promptQueues.removeValue(forKey: pane)
            queuedPrompts.removeValue(forKey: pane)
            livePaneState(for: pane)?.setPromptQueue(.empty)
        } else {
            promptQueues[pane] = normalized
            if let first = normalized.first {
                queuedPrompts[pane] = first
            } else {
                queuedPrompts.removeValue(forKey: pane)
            }
            livePaneState(for: pane)?.setPromptQueue(normalized)
        }
    }

    private static func normalizedIdentity(_ raw: String?) -> String? {
        guard let trimmed = raw?.trimmingCharacters(in: .whitespacesAndNewlines), !trimmed.isEmpty else {
            return nil
        }
        return trimmed
    }

    private func currentConfirmedIdentity(for pane: PaneKey) -> (kind: String?, sessionId: String?) {
        let info = resolvedPaneInfo(for: pane)
        let stream = streams[pane]
        let kind = Self.normalizedIdentity(info?.agent?.kind) ?? Self.normalizedIdentity(stream?.agentKind)
        let session = Self.normalizedIdentity(info?.agent?.sessionId) ?? Self.normalizedIdentity(stream?.sessionId)
        return (kind, session)
    }

    private static func identitiesConflict(
        boundKind: String?,
        boundSession: String?,
        incomingKind: String?,
        incomingSession: String?
    ) -> Bool {
        if let boundSession, let incomingSession, boundSession != incomingSession {
            return true
        }
        if let boundKind, let incomingKind,
           boundKind.caseInsensitiveCompare(incomingKind) != .orderedSame {
            return true
        }
        return false
    }

    func reconcileQueueSession(for pane: PaneKey, agentKind: String?, sessionId: String?) {
        let incomingKind = Self.normalizedIdentity(agentKind)
        let incomingSession = Self.normalizedIdentity(sessionId)

        if var inFlight = inFlightQueuedSends[pane] {
            if Self.identitiesConflict(
                boundKind: inFlight.boundAgentKind,
                boundSession: inFlight.boundSessionId,
                incomingKind: incomingKind,
                incomingSession: incomingSession
            ) {
                inFlight.invalidated = true
                inFlightQueuedSends[pane] = inFlight
                queueDrainGeneration[pane, default: 0] &+= 1
            } else {
                if inFlight.boundSessionId == nil, let incomingSession {
                    inFlight.boundSessionId = incomingSession
                }
                if inFlight.boundAgentKind == nil, let incomingKind {
                    inFlight.boundAgentKind = incomingKind
                }
                inFlightQueuedSends[pane] = inFlight
            }
        }

        guard var queue = promptQueues[pane] else { return }
        if Self.identitiesConflict(
            boundKind: queue.boundAgentKind,
            boundSession: queue.boundSessionId,
            incomingKind: incomingKind,
            incomingSession: incomingSession
        ) {
            clearQueuedPrompts(for: pane)
            return
        }

        var changed = false
        if queue.boundSessionId == nil, let incomingSession {
            queue.boundSessionId = incomingSession
            changed = true
        }
        if queue.boundAgentKind == nil, let incomingKind {
            queue.boundAgentKind = incomingKind
            changed = true
        }
        if changed {
            setPromptQueue(queue, for: pane)
        }
    }

    /// Classifies live FFI transport failure messages whose request may already have reached the daemon.
    nonisolated static func isAmbiguousTransportErrorMessage(_ message: String) -> Bool {
        let normalized = message.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        return normalized == "thurmd did not answer in time"
            || normalized == "the host did not answer in time"
            || normalized == "connection to thurmd lost"
            || normalized == "the daemon's answer could not be read"
    }

    func setEditingQueuedPrompt(_ isEditing: Bool, for pane: PaneKey) {
        if isEditing {
            editingQueuePanes.insert(pane)
            livePaneState(for: pane)?.setIsEditingQueuedPrompt(true)
        } else {
            let wasEditing = editingQueuePanes.remove(pane) != nil
            livePaneState(for: pane)?.setIsEditingQueuedPrompt(false)
            if wasEditing, case let .editing(head, generation, epoch, allowError) = deferredQueueDrains[pane] {
                deferredQueueDrains.removeValue(forKey: pane)
                resumeDeferredDrain(for: pane, head: head, generation: generation,
                                    epoch: epoch, allowErrorStatus: allowError)
            }
        }
    }

    private func resumeDeferredDrain(
        for pane: PaneKey, head: UUID, generation: UInt64, epoch: Int, allowErrorStatus: Bool = false
    ) {
        guard isConnected(pane.host),
              connectionEpoch(pane.host) == epoch,
              (queueDrainGeneration[pane] ?? 0) == generation,
              let agent = resolvedPaneInfo(for: pane)?.agent,
              agent.permission == nil,
              agent.status == .idle || agent.status == .done || (allowErrorStatus && agent.status == .error),
              let queue = promptQueues[pane], queue.first?.id == head, !queue.isPaused,
              !Self.identitiesConflict(
                boundKind: queue.boundAgentKind, boundSession: queue.boundSessionId,
                incomingKind: agent.kind, incomingSession: Self.normalizedIdentity(agent.sessionId)
              ) else { return }
        drainQueuedPromptIfReady(for: pane, allowErrorStatus: allowErrorStatus)
    }

    func canResumeQueue(for pane: PaneKey) -> Bool {
        guard isConnected(pane.host),
              let queue = promptQueues[pane],
              !queue.isEmpty,
              queue.isPaused,
              resolvedPaneInfo(for: pane) != nil else {
            return false
        }
        return true
    }

    func canSendQueuedPromptNow(for pane: PaneKey) -> Bool {
        guard isConnected(pane.host),
              !editingQueuePanes.contains(pane),
              !drainInFlight.contains(pane),
              !sendingPanes.contains(pane),
              inFlightQueuedSends[pane] == nil,
              let queue = promptQueues[pane],
              !queue.isEmpty,
              let freshInfo = resolvedPaneInfo(for: pane),
              let agent = freshInfo.agent,
              agent.permission == nil,
              agent.status == .idle || agent.status == .done || agent.status == .error else {
            return false
        }
        if Self.identitiesConflict(
            boundKind: queue.boundAgentKind,
            boundSession: queue.boundSessionId,
            incomingKind: Self.normalizedIdentity(agent.kind),
            incomingSession: Self.normalizedIdentity(agent.sessionId)
        ) {
            return false
        }
        return true
    }

    func dismissUnconfirmedDeliveryNotice(for pane: PaneKey) {
        guard var queue = promptQueues[pane], queue.unconfirmedDeliveryMessage != nil else { return }
        queue.unconfirmedDeliveryMessage = nil
        setPromptQueue(queue, for: pane)
    }

    @discardableResult
    func queuePrompt(pane: PaneKey, text: String, attachments: [AgentPendingAttachment]) -> Bool {
        let trimmed = Self.normalizePromptText(text).trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty || !attachments.isEmpty else { return false }
        var queue = promptQueues[pane] ?? .empty
        queue.reservedInFlightCount = activeReservedInFlightCount(for: pane)
        guard !queue.isFull else { return false }
        if queue.boundSessionId == nil || queue.boundAgentKind == nil {
            let identity = currentConfirmedIdentity(for: pane)
            if queue.boundAgentKind == nil { queue.boundAgentKind = identity.kind }
            if queue.boundSessionId == nil { queue.boundSessionId = identity.sessionId }
        }
        queue.items.append(AgentQueuedPrompt(text: text, attachments: attachments))
        setPromptQueue(queue, for: pane)
        return true
    }

    @discardableResult
    func updateQueuedPrompt(
        id: UUID,
        text: String,
        attachments: [AgentPendingAttachment]? = nil,
        for pane: PaneKey
    ) -> Bool {
        guard var queue = promptQueues[pane],
              let idx = queue.items.firstIndex(where: { $0.id == id }) else { return false }
        let nextAttachments = attachments ?? queue.items[idx].attachments
        let trimmed = Self.normalizePromptText(text).trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty || !nextAttachments.isEmpty else { return false }
        queue.items[idx].text = text
        queue.items[idx].attachments = nextAttachments
        setPromptQueue(queue, for: pane)
        return true
    }

    func moveQueuedPrompt(id: UUID, direction: AgentQueueMove, for pane: PaneKey) {
        guard var queue = promptQueues[pane],
              let index = queue.items.firstIndex(where: { $0.id == id }) else { return }
        let target = index + direction.rawValue
        guard queue.items.indices.contains(target) else { return }
        queue.items.swapAt(index, target)
        setPromptQueue(queue, for: pane)
    }

    func removeQueuedPrompt(id: UUID, for pane: PaneKey) {
        guard var queue = promptQueues[pane] else { return }
        queue.items.removeAll { $0.id == id }
        if queue.isEmpty {
            queue.isPaused = false
            queue.pauseReason = nil
        }
        setPromptQueue(queue, for: pane)
    }

    func clearQueuedPrompts(for pane: PaneKey) {
        queueDrainGeneration[pane, default: 0] &+= 1
        editingQueuePanes.remove(pane)
        deferredQueueDrains.removeValue(forKey: pane)
        livePaneState(for: pane)?.setIsEditingQueuedPrompt(false)
        if var inFlight = inFlightQueuedSends[pane] {
            inFlight.invalidated = true
            inFlightQueuedSends[pane] = inFlight
        }
        setPromptQueue(.empty, for: pane)
    }

    func cancelQueuedPrompt(for pane: PaneKey) {
        clearQueuedPrompts(for: pane)
    }

    func takeQueuedPromptForEditing(id: UUID? = nil, for pane: PaneKey) -> AgentQueuedPrompt? {
        guard var queue = promptQueues[pane], !queue.isEmpty else { return nil }
        let idx: Int
        if let id {
            guard let found = queue.items.firstIndex(where: { $0.id == id }) else { return nil }
            idx = found
        } else {
            idx = 0
        }
        let taken = queue.items.remove(at: idx)
        if queue.isEmpty {
            queue.isPaused = false
            queue.pauseReason = nil
        }
        setPromptQueue(queue, for: pane)
        return taken
    }

    func pauseQueue(for pane: PaneKey, reason: AgentQueuePauseReason = .user) {
        deferredQueueDrains.removeValue(forKey: pane)
        guard var queue = promptQueues[pane], !queue.isEmpty else { return }
        queue.isPaused = true
        queue.pauseReason = reason
        setPromptQueue(queue, for: pane)
    }

    func resumeQueue(for pane: PaneKey) {
        guard isConnected(pane.host) else { return }
        guard let freshInfo = resolvedPaneInfo(for: pane) else { return }
        if lastKnownPaneInfo[pane] == nil {
            lastKnownPaneInfo[pane] = freshInfo
            paneInfoEpoch[pane] = connectionEpoch(pane.host)
        }

        if let agent = freshInfo.agent {
            reconcileQueueSession(for: pane, agentKind: agent.kind, sessionId: agent.sessionId)
        }
        guard var queue = promptQueues[pane], !queue.isEmpty else { return }
        queue.isPaused = false
        queue.pauseReason = nil
        queue.unconfirmedDeliveryMessage = nil
        setPromptQueue(queue, for: pane)

        deferredQueueDrains.removeValue(forKey: pane)
        if let agent = freshInfo.agent,
           agent.permission == nil,
           agent.status == .idle || agent.status == .done || agent.status == .error {
            drainQueuedPromptIfReady(for: pane, allowErrorStatus: true)
        }
    }

    private static func restorationIndex(
        for record: InFlightQueuedSend,
        in items: [AgentQueuedPrompt]
    ) -> Int {
        guard record.isManualSendNow else { return 0 }
        let followingSet = Set(record.followingIDs)
        if let firstFollowing = items.firstIndex(where: { followingSet.contains($0.id) }) {
            return firstFollowing
        }
        let precedingSet = Set(record.precedingIDs)
        if let lastPreceding = items.lastIndex(where: { precedingSet.contains($0.id) }) {
            return lastPreceding + 1
        }
        return 0
    }

    private func handleQueuedSendCompletion(
        pane: PaneKey,
        record: InFlightQueuedSend,
        generation: UInt64,
        epoch: Int,
        result: Result<AgentPromptSubmitOutcome, AgentStoreError>
    ) {
        let wasActive = inFlightQueuedSends[pane]?.token == record.token
        let currentRecord = wasActive ? inFlightQueuedSends.removeValue(forKey: pane) : nil
        let isValid = wasActive
            && (currentRecord?.invalidated == false)
            && (queueDrainGeneration[pane] ?? 0) == generation
            && connectionEpoch(pane.host) == epoch
            && isConnected(pane.host)

        switch result {
        case .success:
            if var queue = promptQueues[pane] {
                queue.reservedInFlightCount = 0
                setPromptQueue(queue, for: pane)
            }
        case .failure(let err):
            guard isValid else {
                if var queue = promptQueues[pane] {
                    queue.reservedInFlightCount = 0
                    setPromptQueue(queue, for: pane)
                }
                return
            }

            var restored = promptQueues[pane] ?? .empty
            restored.reservedInFlightCount = 0
            if restored.boundSessionId == nil {
                restored.boundSessionId = currentRecord?.boundSessionId ?? record.boundSessionId
            }
            if restored.boundAgentKind == nil {
                restored.boundAgentKind = currentRecord?.boundAgentKind ?? record.boundAgentKind
            }

            switch err.disposition {
            case .definiteRejection:
                let insertIdx = Self.restorationIndex(for: record, in: restored.items)
                if restored.items.count < AgentPanePromptQueue.maxItems {
                    restored.items.insert(record.item, at: insertIdx)
                }
                if !restored.isPaused || restored.pauseReason == nil {
                    restored.isPaused = true
                    restored.pauseReason = .sendFailed(err.message)
                }
            case .uncertainDelivery:
                restored.unconfirmedDeliveryMessage = "Delivery of \"\(record.item.text.prefix(48))\" was not confirmed (\(err.message))."
                if !restored.items.isEmpty {
                    restored.isPaused = true
                    if restored.pauseReason == nil {
                        restored.pauseReason = .unconfirmedDelivery(err.message)
                    }
                }
            }
            setPromptQueue(restored, for: pane)
        }
    }

    func sendQueuedPromptNow(
        pane: PaneKey,
        id: UUID? = nil,
        completion: (@MainActor @Sendable (Result<AgentPromptSubmitOutcome, AgentStoreError>) -> Void)? = nil
    ) {
        guard isConnected(pane.host) else {
            completion?(.failure(AgentStoreError(message: "\(pane.host) is not connected")))
            return
        }
        guard let freshInfo = resolvedPaneInfo(for: pane) else {
            completion?(.failure(AgentStoreError(message: "Waiting for pane metadata after reconnect")))
            return
        }
        if let agent = freshInfo.agent {
            reconcileQueueSession(for: pane, agentKind: agent.kind, sessionId: agent.sessionId)
        } else {
            clearQueuedPrompts(for: pane)
            completion?(.failure(AgentStoreError(message: "No agent is running in this pane")))
            return
        }
        guard !editingQueuePanes.contains(pane) else {
            completion?(.failure(AgentStoreError(message: "Finish editing the queued prompt before sending")))
            return
        }
        guard !drainInFlight.contains(pane), !sendingPanes.contains(pane), inFlightQueuedSends[pane] == nil else {
            completion?(.failure(AgentStoreError(message: "Another prompt is currently being sent")))
            return
        }
        guard let agent = freshInfo.agent,
              agent.permission == nil,
              agent.status == .idle || agent.status == .done || agent.status == .error else {
            completion?(.failure(AgentStoreError(message: "Agent is not ready to accept a prompt right now")))
            return
        }
        guard var queue = promptQueues[pane], !queue.isEmpty else {
            completion?(.failure(AgentStoreError(message: "Queued follow-up is no longer available")))
            return
        }
        let idx: Int
        if let id {
            guard let found = queue.items.firstIndex(where: { $0.id == id }) else {
                completion?(.failure(AgentStoreError(message: "Queued follow-up is no longer available")))
                return
            }
            idx = found
        } else {
            idx = 0
        }

        let precedingIDs = queue.items[..<idx].map(\.id)
        let followingIDs = queue.items[(idx + 1)...].map(\.id)
        let queued = queue.items.remove(at: idx)
        if queue.isEmpty {
            queue.isPaused = false
            queue.pauseReason = nil
        }

        let token = UUID()
        let record = InFlightQueuedSend(
            token: token,
            item: queued,
            boundSessionId: queue.boundSessionId ?? currentConfirmedIdentity(for: pane).sessionId,
            boundAgentKind: queue.boundAgentKind ?? currentConfirmedIdentity(for: pane).kind,
            precedingIDs: precedingIDs,
            followingIDs: followingIDs,
            isManualSendNow: true
        )
        inFlightQueuedSends[pane] = record
        let gen = queueDrainGeneration[pane] ?? 0
        let epoch = connectionEpoch(pane.host)
        setPromptQueue(queue, for: pane)

        sendPrompt(
            pane: pane,
            text: queued.text,
            attachments: queued.attachments,
            beforeSendCheck: { [weak self] in
                guard let self,
                      let active = self.inFlightQueuedSends[pane],
                      active.token == token,
                      !active.invalidated,
                      (self.queueDrainGeneration[pane] ?? 0) == gen else {
                    return AgentStoreError(message: "Session changed before prompt could be sent")
                }
                return nil
            },
            onBeforeRequestIssued: { [weak self] in
                guard let self,
                      var active = self.inFlightQueuedSends[pane],
                      active.token == token else { return }
                active.phase = .requestIssued
                self.inFlightQueuedSends[pane] = active
            }
        ) { [weak self] result in
            self?.handleQueuedSendCompletion(
                pane: pane,
                record: record,
                generation: gen,
                epoch: epoch,
                result: result
            )
            completion?(result)
        }
    }

    private func drainQueuedPromptIfReady(for pane: PaneKey, allowErrorStatus: Bool = false) {
        // Finishing an edit can resume this head, never transfer a completed turn
        // to a different item after a reorder, removal or reconnect.
        if editingQueuePanes.contains(pane) {
            guard let head = promptQueues[pane]?.first?.id else { return }
            deferredQueueDrains[pane] = .editing(
                head: head, generation: queueDrainGeneration[pane] ?? 0,
                epoch: connectionEpoch(pane.host), allowErrorStatus: allowErrorStatus
            )
            return
        }
        guard isConnected(pane.host),
              !drainInFlight.contains(pane),
              !sendingPanes.contains(pane),
              inFlightQueuedSends[pane] == nil,
              var queue = promptQueues[pane],
              !queue.isPaused,
              !queue.isEmpty else { return }
        drainInFlight.insert(pane)
        let followingIDs = queue.items.dropFirst().map(\.id)
        let queued = queue.items.removeFirst()
        let token = UUID()
        let record = InFlightQueuedSend(
            token: token,
            item: queued,
            boundSessionId: queue.boundSessionId ?? currentConfirmedIdentity(for: pane).sessionId,
            boundAgentKind: queue.boundAgentKind ?? currentConfirmedIdentity(for: pane).kind,
            precedingIDs: [],
            followingIDs: followingIDs,
            isManualSendNow: false
        )
        inFlightQueuedSends[pane] = record
        let gen = queueDrainGeneration[pane] ?? 0
        let epoch = connectionEpoch(pane.host)
        setPromptQueue(queue, for: pane)

        sendPrompt(
            pane: pane,
            text: queued.text,
            attachments: queued.attachments,
            beforeSendCheck: { [weak self] in
                guard let self,
                      let active = self.inFlightQueuedSends[pane],
                      active.token == token,
                      !active.invalidated,
                      (self.queueDrainGeneration[pane] ?? 0) == gen else {
                    return AgentStoreError(message: "Session changed before prompt could be sent")
                }
                return nil
            },
            onBeforeRequestIssued: { [weak self] in
                guard let self,
                      var active = self.inFlightQueuedSends[pane],
                      active.token == token else { return }
                active.phase = .requestIssued
                self.inFlightQueuedSends[pane] = active
            }
        ) { [weak self] result in
            guard let self else { return }
            if self.inFlightQueuedSends[pane]?.token == token {
                self.drainInFlight.remove(pane)
            }
            self.handleQueuedSendCompletion(
                pane: pane,
                record: record,
                generation: gen,
                epoch: epoch,
                result: result
            )
        }
    }

    nonisolated static let defaultPromptTimeoutMs: UInt64 = 10_000

    nonisolated static func normalizePromptText(_ text: String) -> String {
        text
            .replacingOccurrences(of: "\r\n", with: "\n")
            .replacingOccurrences(of: "\r", with: "\n")
    }

    nonisolated static func makeAgentPromptPayload(
        pane: UInt64,
        text: String,
        timeoutMs: UInt64 = defaultPromptTimeoutMs
    ) -> [String: Any] {
        [
            "AgentPrompt": [
                "pane": NSNumber(value: pane),
                "text": normalizePromptText(text),
                "wait": false,
                "timeout_ms": NSNumber(value: timeoutMs),
            ],
        ]
    }

    func sendPrompt(
        pane: PaneKey,
        text: String,
        attachments: [AgentPendingAttachment],
        beforeSendCheck: (@MainActor () -> AgentStoreError?)? = nil,
        onBeforeRequestIssued: (@MainActor () -> Void)? = nil,
        completion: @escaping @MainActor @Sendable (Result<AgentPromptSubmitOutcome, AgentStoreError>) -> Void
    ) {
        SessionManager.shared.paneDidReceiveUserInteraction(pane)
        let trimmed = Self.normalizePromptText(text).trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty || !attachments.isEmpty else {
            completion(.failure(AgentStoreError(message: "Prompt cannot be empty")))
            return
        }
        guard isConnected(pane.host) else {
            completion(.failure(AgentStoreError(message: "\(pane.host) is not connected")))
            return
        }

        let sendToken = UUID()
        let generation = queueDrainGeneration[pane] ?? 0
        activeSendTokens[pane, default: []].insert(sendToken)
        sendingPanes.insert(pane)
        livePaneState(for: pane)?.setIsSending(true)
        let epoch = connectionEpoch(pane.host)

        materializeAttachments(pane: pane, attachments: attachments) { [weak self] resolvedResult in
            guard let self else {
                completion(.failure(AgentStoreError(message: "Cancelled")))
                return
            }
            guard self.connectionEpoch(pane.host) == epoch, self.isConnected(pane.host) else {
                self.finishSendIfCurrent(pane: pane, token: sendToken)
                completion(.failure(AgentStoreError(message: "\(pane.host) disconnected")))
                return
            }
            if let preflightError = beforeSendCheck?() {
                self.finishSendIfCurrent(pane: pane, token: sendToken)
                completion(.failure(preflightError))
                return
            }
            switch resolvedResult {
            case .failure(let err):
                self.finishSendIfCurrent(pane: pane, token: sendToken)
                completion(.failure(err))
            case .success(let paths):
                let composedText = Self.composePromptText(text: trimmed, attachmentPaths: paths)
                // A completion observed during attachment preparation predates the request.
                if self.activeSendTokens[pane]?.contains(sendToken) == true {
                    self.deferredQueueDrains.removeValue(forKey: pane)
                }
                onBeforeRequestIssued?()
                self.requestAsync(
                    Self.makeAgentPromptPayload(pane: pane.id, text: composedText),
                    pane.host,
                    15
                ) { [weak self] resp in
                    guard let self else {
                        completion(.failure(AgentStoreError(message: "Cancelled", disposition: .uncertainDelivery)))
                        return
                    }
                    let readyHead = self.finishSendIfCurrent(pane: pane, token: sendToken)
                    if let d = resp as? [String: Any], let err = jsonString(d["error"]) {
                        let disposition: AgentStoreError.DeliveryDisposition =
                            Self.isAmbiguousTransportErrorMessage(err) ? .uncertainDelivery : .definiteRejection
                        completion(.failure(AgentStoreError(message: err, disposition: disposition)))
                        return
                    }
                    if let v = JSON.variant(resp), v.name == "AgentPrompt",
                       let raw = v.payload as? String,
                       let outcome = AgentPromptSubmitOutcome(rawValue: raw) {
                        // Release the queued item's reservation before looking at the next one.
                        completion(.success(outcome))
                        if let readyHead, outcome == .submitted || outcome == .completed {
                            self.resumeDeferredDrain(for: pane, head: readyHead, generation: generation, epoch: epoch)
                        }
                    } else if resp == nil {
                        completion(.failure(AgentStoreError(
                            message: "Request timed out",
                            disposition: .uncertainDelivery
                        )))
                    } else {
                        completion(.success(.submitted))
                    }
                }
            }
        }
    }

    nonisolated static func composePromptText(text: String, attachmentPaths: [String]) -> String {
        guard !attachmentPaths.isEmpty else { return text }
        let formattedPaths = attachmentPaths.compactMap { path -> String? in
            TerminalTextInputLogic.shellEscape(path)
        }
        guard !formattedPaths.isEmpty else { return text }
        let header = formattedPaths.joined(separator: "\n")
        return text.isEmpty ? header : "\(header)\n\n\(text)"
    }

    private func materializeAttachments(
        pane: PaneKey,
        attachments: [AgentPendingAttachment],
        completion: @escaping @MainActor @Sendable (Result<[String], AgentStoreError>) -> Void
    ) {
        guard !attachments.isEmpty else {
            completion(.success([]))
            return
        }
        if !pane.isRemote {
            Task.detached(priority: .userInitiated) {
                var paths: [String] = []
                for item in attachments {
                    if let url = item.localURL {
                        guard await MainActor.run(body: { TerminalTextInputLogic.shellEscape(url.path) != nil }) else {
                            await MainActor.run {
                                completion(.failure(AgentStoreError(message: "Attachment path contains unsafe control characters.")))
                            }
                            return
                        }
                        paths.append(url.path)
                    } else if let data = item.imageData {
                        guard let url = Self.writePrivateDropImage(data: data, filename: item.filename) else {
                            await MainActor.run {
                                completion(.failure(AgentStoreError(message: "Could not write image attachment \(item.filename).")))
                            }
                            return
                        }
                        paths.append(url.path)
                    }
                }
                let finalPaths = paths
                await MainActor.run {
                    completion(.success(finalPaths))
                }
            }
            return
        }

        // Remote host: read any local files off-main, then upload each via `writeTempFileAsync`.
        Task.detached(priority: .userInitiated) { [weak self] in
            var payloads: [(name: String, data: Data)] = []
            for item in attachments {
                if let data = item.imageData {
                    guard UInt64(data.count) <= AgentMediaPolicy.maxBytes else {
                        await MainActor.run {
                            completion(.failure(AgentStoreError(message: "\(item.filename) exceeds the 24 MiB attachment limit.")))
                        }
                        return
                    }
                    payloads.append((item.filename, data))
                } else if let url = item.localURL {
                    guard let data = Self.readRegularFileNoFollow(at: url) else {
                        await MainActor.run {
                            completion(.failure(AgentStoreError(message: "Could not read \(item.filename) safely.")))
                        }
                        return
                    }
                    payloads.append((item.filename, data))
                }
            }
            let readyPayloads = payloads
            let store = self
            await MainActor.run {
                guard let store else {
                    completion(.failure(AgentStoreError(message: "Cancelled")))
                    return
                }
                store.uploadTempPayloads(host: pane.host, payloads: readyPayloads, index: 0, accumulated: [], completion: completion)
            }
        }
    }

    private func uploadTempPayloads(
        host: HostId,
        payloads: [(name: String, data: Data)],
        index: Int,
        accumulated: [String],
        completion: @escaping @MainActor @Sendable (Result<[String], AgentStoreError>) -> Void
    ) {
        guard index < payloads.count else {
            completion(.success(accumulated))
            return
        }
        let item = payloads[index]
        writeTempFileAsync(host, item.name, item.data) { [weak self] written in
            guard let self else {
                completion(.failure(AgentStoreError(message: "Cancelled")))
                return
            }
            if let error = written.error {
                completion(.failure(AgentStoreError(message: "Upload failed for \(item.name): \(error)")))
                return
            }
            guard let remotePath = written.path,
                  TerminalTextInputLogic.shellEscape(remotePath) != nil else {
                completion(.failure(AgentStoreError(message: "Upload returned invalid path for \(item.name)")))
                return
            }
            self.uploadTempPayloads(
                host: host,
                payloads: payloads,
                index: index + 1,
                accumulated: accumulated + [remotePath],
                completion: completion
            )
        }
    }

    // MARK: Path Autocomplete (`SearchPaths`)

    func searchPaths(
        pane: PaneKey,
        query: String,
        completion: @escaping @MainActor @Sendable ([AgentPathSuggestion]) -> Void
    ) {
        guard isConnected(pane.host) else {
            completion([])
            return
        }
        let epoch = connectionEpoch(pane.host)
        requestAsync(["SearchPaths": ["pane": pane.number, "query": query]], pane.host, 3) { [weak self] resp in
            guard let self, self.connectionEpoch(pane.host) == epoch else {
                completion([])
                return
            }
            guard let v = JSON.variant(resp), v.name == "PathMatches",
                  let payload = v.payload as? [String: Any],
                  let items = payload["items"] as? [[String: Any]]
            else {
                completion([])
                return
            }
            var suggestions: [AgentPathSuggestion] = []
            suggestions.reserveCapacity(items.count)
            for item in items {
                guard let text = jsonString(item["text"]), !text.isEmpty else { continue }
                let isDir = jsonString(item["kind"]) == "Directory"
                suggestions.append(AgentPathSuggestion(path: text, isDirectory: isDir))
            }
            completion(suggestions)
        }
    }

    // MARK: Media Fetching & Scope

    func mediaScope(for pane: PaneKey, media: AgentMediaRef) -> AgentMediaLoader.Scope {
        let connID = connectionID(pane.host)
        let epochStr = connID != 0 ? "conn-\(connID)" : "epoch-\(connectionEpoch(pane.host))"
        return AgentMediaLoader.Scope(
            hostId: pane.host,
            daemonIdOrEpoch: epochStr,
            paneId: pane.id,
            media: media
        )
    }

    func mediaFetcher(for pane: PaneKey) -> AgentMediaLoader.FetchHandler {
        let host = pane.host
        let isRemote = pane.isRemote
        let cwd = SessionManager.shared.panes[pane]?.cwd
        let supportsMediaRPC = hasCapability(host, "agent-media")
        let supportsTransfer = hasCapability(host, "transfer")
        let readChunked = self.readAgentMediaAll

        return { paneId, media in
            let isSynthesizedFallback = media.mediaID.hasPrefix("md-") || media.mediaID.hasPrefix("v1-")
            if supportsMediaRPC && !isSynthesizedFallback && AgentMediaPolicy.isValidMediaID(media.mediaID) {
                do {
                    return try await readChunked(host, paneId, media.mediaID)
                } catch {
                    let canFallbackLocal = !isRemote && media.filePath != nil
                    let canFallbackRemote = isRemote && supportsTransfer && media.filePath != nil
                    if !canFallbackLocal && !canFallbackRemote {
                        throw error
                    }
                }
            }

            if !isRemote, let rawPath = media.filePath {
                let effectiveCwd = media.cwdPath ?? cwd
                let ref = TerminalFileReference.path(rawPath)
                let url = try ref.localFile(cwd: effectiveCwd, isRemote: false)
                guard let data = Self.readRegularFileNoFollow(at: url) else {
                    throw AgentMediaError.fetchFailed("Could not read image safely")
                }
                let mime = media.mimeType ?? AgentMediaPolicy.mimeType(forPathOrURL: url.path)
                return (mime, data)
            }

            // Remote V1 fallback via `CAP_TRANSFER` (`RemoteFileCache`).
            if isRemote, let rawPath = media.filePath, supportsTransfer {
                let effectiveCwd = media.cwdPath ?? cwd
                let localURL = try await Self.fetchViaRemoteFileCache(
                    pane: PaneKey(host, paneId),
                    path: rawPath,
                    cwd: effectiveCwd
                )
                guard let data = Self.readRegularFileNoFollow(at: localURL) else {
                    throw AgentMediaError.fetchFailed("Could not read downloaded image")
                }
                let mime = media.mimeType ?? AgentMediaPolicy.mimeType(forPathOrURL: rawPath)
                return (mime, data)
            }

            throw AgentMediaError.fetchFailed("Media download requires daemon agent-media or transfer capability")
        }
    }

    private static func fetchViaRemoteFileCache(pane: PaneKey, path: String, cwd: String?) async throws -> URL {
        try await withCheckedThrowingContinuation { cont in
            Task { @MainActor in
                _ = RemoteFileCache.shared.fetch(.path(path), pane: pane, cwd: cwd, progress: { _ in }) { result in
                    switch result {
                    case .success(let url): cont.resume(returning: url)
                    case .failure(let err): cont.resume(throwing: err)
                    }
                }
            }
        }
    }

    // MARK: Secure Private File Helpers (`O_NOFOLLOW`, `0o700`/`0o600`)

    nonisolated static func ensurePrivateTempDir(subpath: String) -> URL? {
        let fm = FileManager.default
        let dir = fm.temporaryDirectory.appendingPathComponent(subpath, isDirectory: true)
        if let attrs = try? fm.attributesOfItem(atPath: dir.path) {
            guard (attrs[.type] as? FileAttributeType) == .typeDirectory else { return nil }
        } else {
            do {
                try fm.createDirectory(at: dir, withIntermediateDirectories: true,
                                       attributes: [.posixPermissions: 0o700])
            } catch {
                return nil
            }
        }
        var st = Darwin.stat()
        guard Darwin.lstat(dir.path, &st) == 0,
              (st.st_mode & S_IFMT) == S_IFDIR,
              st.st_uid == Darwin.getuid() else { return nil }
        _ = Darwin.chmod(dir.path, 0o700)
        return dir
    }

    nonisolated static func writePrivateFileNoFollow(in dir: URL, filename: String, data: Data) -> URL? {
        let sanitized = filename
            .replacingOccurrences(of: "/", with: "_")
            .replacingOccurrences(of: "\0", with: "")
        let leaf = sanitized.isEmpty || sanitized.hasPrefix(".") ? "image-\(UUID().uuidString.prefix(8)).png" : sanitized
        let file = dir.appendingPathComponent("\(UUID().uuidString.prefix(8))-\(leaf)", isDirectory: false)
        let fd = Darwin.open(file.path, O_WRONLY | O_CREAT | O_EXCL | O_NOFOLLOW | O_CLOEXEC, 0o600)
        guard fd >= 0 else { return nil }
        let ok = data.withUnsafeBytes { buf -> Bool in
            guard let base = buf.baseAddress else { return true }
            var written = 0
            while written < buf.count {
                let n = Darwin.write(fd, base.advanced(by: written), buf.count - written)
                if n > 0 {
                    written += n
                } else if n < 0 && errno == EINTR {
                    continue
                } else {
                    return false
                }
            }
            return true
        }
        _ = Darwin.fchmod(fd, 0o600)
        _ = Darwin.close(fd)
        guard ok else {
            _ = Darwin.unlink(file.path)
            return nil
        }
        return file
    }

    nonisolated static func writePrivateDropImage(data: Data, filename: String) -> URL? {
        guard let dir = ensurePrivateTempDir(subpath: "thurm-drops") else { return nil }
        pruneOldTempFiles(in: dir)
        return writePrivateFileNoFollow(in: dir, filename: filename, data: data)
    }

    nonisolated private static func pruneOldTempFiles(in dir: URL, olderThan age: TimeInterval = 24 * 60 * 60) {
        let fm = FileManager.default
        guard let files = try? fm.contentsOfDirectory(
            at: dir,
            includingPropertiesForKeys: [.contentModificationDateKey],
            options: [.skipsSubdirectoryDescendants]
        ) else { return }
        let cutoff = Date().addingTimeInterval(-age)
        for file in files {
            let date = (try? file.resourceValues(forKeys: [.contentModificationDateKey]))?.contentModificationDate
            if let date, date < cutoff {
                _ = Darwin.unlink(file.path)
            }
        }
    }

    nonisolated static func readRegularFileNoFollow(at url: URL) -> Data? {
        guard url.isFileURL else { return nil }
        let fd = Darwin.open(url.path, O_RDONLY | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC)
        guard fd >= 0 else { return nil }
        defer { _ = Darwin.close(fd) }

        var st = Darwin.stat()
        guard Darwin.fstat(fd, &st) == 0,
              (st.st_mode & S_IFMT) == S_IFREG,
              st.st_size >= 0,
              UInt64(st.st_size) <= AgentMediaPolicy.maxBytes else {
            return nil
        }

        let length = Int(st.st_size)
        guard length > 0 else { return Data() }
        var buffer = Data(count: length)
        let readBytes: Int = buffer.withUnsafeMutableBytes { raw in
            guard let base = raw.baseAddress else { return -1 }
            var total = 0
            while total < length {
                let n = Darwin.read(fd, base.advanced(by: total), length - total)
                if n > 0 {
                    total += n
                } else if n < 0 && errno == EINTR {
                    continue
                } else {
                    return -1
                }
            }
            return total
        }
        guard readBytes == length else { return nil }
        return buffer
    }

    // MARK: Quick Look Materialization & Lifecycle Cleanup

    func materializeQLTempFile(for pane: PaneKey, data: Data, mimeType: String, preferredName: String?) -> URL? {
        guard let dir = Self.ensurePrivateTempDir(subpath: "thurm-ql") else { return nil }
        let ext: String
        switch mimeType {
        case "image/png": ext = "png"
        case "image/jpeg": ext = "jpg"
        case "image/webp": ext = "webp"
        case "image/gif": ext = "gif"
        case "image/heic": ext = "heic"
        default: return nil
        }
        let rawBase = (preferredName as NSString?)?.deletingPathExtension ?? "preview"
        let cleanBase = rawBase
            .replacingOccurrences(of: "/", with: "_")
            .replacingOccurrences(of: "\0", with: "")
        let name = (cleanBase.isEmpty ? "preview" : cleanBase) + "." + ext
        guard let url = Self.writePrivateFileNoFollow(in: dir, filename: name, data: data) else { return nil }
        qlTempFilesByPane[pane, default: []].insert(url)
        return url
    }

    func cleanupQLTempFile(_ url: URL, for pane: PaneKey) {
        _ = Darwin.unlink(url.path)
        qlTempFilesByPane[pane]?.remove(url)
        if qlTempFilesByPane[pane]?.isEmpty == true {
            qlTempFilesByPane.removeValue(forKey: pane)
        }
    }

    func cleanupQLTempFiles(for pane: PaneKey) {
        guard let urls = qlTempFilesByPane.removeValue(forKey: pane) else { return }
        for url in urls {
            _ = Darwin.unlink(url.path)
        }
    }

    private struct TerminalDraftEntry {
        let draft: ComposerDraftState
        var agentKind: String?
        var sessionId: String?
    }

    private struct WeakDraftOwner {
        weak var value: AnyObject?
    }

    private var terminalDrafts: [PaneKey: TerminalDraftEntry] = [:]
    private var mountedDraftOwners: [PaneKey: [WeakDraftOwner]] = [:]

    func registerMountedDraftOwner(_ owner: AnyObject, for pane: PaneKey) {
        var owners = (mountedDraftOwners[pane] ?? []).filter { $0.value != nil }
        if !owners.contains(where: { $0.value === owner }) {
            owners.append(WeakDraftOwner(value: owner))
        }
        mountedDraftOwners[pane] = owners
    }

    func unregisterMountedDraftOwner(_ owner: AnyObject, for pane: PaneKey) {
        guard var owners = mountedDraftOwners[pane] else { return }
        owners.removeAll { $0.value == nil || $0.value === owner }
        if owners.isEmpty {
            mountedDraftOwners.removeValue(forKey: pane)
        } else {
            mountedDraftOwners[pane] = owners
        }
    }

    private func hasMountedDraftOwner(for pane: PaneKey) -> Bool {
        guard var owners = mountedDraftOwners[pane] else { return false }
        owners.removeAll { $0.value == nil }
        if owners.isEmpty {
            mountedDraftOwners.removeValue(forKey: pane)
            return false
        }
        mountedDraftOwners[pane] = owners
        return true
    }

    private static func normalizedSessionId(_ raw: String?) -> String? {
        guard let trimmed = raw?.trimmingCharacters(in: .whitespacesAndNewlines),
              !trimmed.isEmpty else {
            return nil
        }
        return trimmed
    }

    func terminalComposerDraft(for pane: PaneKey) -> ComposerDraftState {
        if let existing = terminalDrafts[pane] {
            return existing.draft
        }
        let agent = SessionManager.shared.panes[pane]?.agent
        let entry = TerminalDraftEntry(
            draft: ComposerDraftState(),
            agentKind: agent?.kind,
            sessionId: Self.normalizedSessionId(agent?.sessionId)
        )
        terminalDrafts[pane] = entry
        return entry.draft
    }

    private func updateTerminalDraftIdentity(for pane: PaneKey, agent: AgentState?) {
        guard var entry = terminalDrafts[pane] else { return }
        let nextKind = agent?.kind
        let nextSession = Self.normalizedSessionId(agent?.sessionId)

        let agentDisappeared = entry.agentKind != nil && nextKind == nil
        let kindChanged = entry.agentKind != nil && nextKind != nil && entry.agentKind != nextKind
        let sessionChanged: Bool = {
            guard let prev = entry.sessionId, let next = nextSession else { return false }
            return prev != next
        }()

        if agentDisappeared || kindChanged {
            pendingRewinds.removeValue(forKey: pane)
            entry.draft.clear()
        } else if sessionChanged {
            if var pending = pendingRewinds[pane], pending.agentKind == nextKind {
                if let branch = pending.branchSessionId, branch == nextSession {
                    // Confirmed rewind branch identity update: keep draft & rewind recovery intact.
                    pendingRewinds.removeValue(forKey: pane)
                } else if pending.branchSessionId == nil,
                          pending.previousSessionId == entry.sessionId
                {
                    // Rewind RPC is still in flight on this live ACP session: tentatively preserve.
                    pending.tentativelyPreservedSessionId = nextSession
                    pendingRewinds[pane] = pending
                } else {
                    pendingRewinds.removeValue(forKey: pane)
                    entry.draft.clear()
                }
            } else {
                pendingRewinds.removeValue(forKey: pane)
                entry.draft.clear()
            }
        }

        if agent == nil || kindChanged {
            entry.agentKind = nextKind
            entry.sessionId = nextSession
        } else {
            if let nextKind {
                entry.agentKind = nextKind
            }
            if let nextSession {
                entry.sessionId = nextSession
            }
        }
        terminalDrafts[pane] = entry
    }

    func clearPane(_ pane: PaneKey) {
        unsubscribe(pane)
        pendingResumeBackfills.removeValue(forKey: pane)
        resumeBridgeGeneration.removeValue(forKey: pane)
        queueDrainGeneration[pane, default: 0] &+= 1
        editingQueuePanes.remove(pane)
        deferredQueueDrains.removeValue(forKey: pane)
        inFlightQueuedSends.removeValue(forKey: pane)
        lastDeltaFlushTime.removeValue(forKey: pane)
        lastKnownPaneInfo.removeValue(forKey: pane)
        paneInfoEpoch.removeValue(forKey: pane)
        streams.removeValue(forKey: pane)
        terminalDrafts.removeValue(forKey: pane)?.draft.clear()
        mountedDraftOwners.removeValue(forKey: pane)
        pendingPrompts.removeValue(forKey: pane)
        acpStates.removeValue(forKey: pane)
        acpNoticeHistory.removeValue(forKey: pane)
        pendingRewinds.removeValue(forKey: pane)
        promptQueues.removeValue(forKey: pane)
        queuedPrompts.removeValue(forKey: pane)
        activeSendTokens.removeValue(forKey: pane)
        sendingPanes.remove(pane)
        drainInFlight.remove(pane)
        paneInfoRevision.removeValue(forKey: pane)
        if let state = paneStates.removeValue(forKey: pane) {
            state.setPromptQueue(.empty)
            state.setIsSending(false)
            state.setIsEditingQueuedPrompt(false)
            state.setAcpState(nil)
        }
        turnSummaryCaches.removeValue(forKey: pane)
        AgentMediaLoader.shared.cancelPane(hostId: pane.host, paneId: pane.id)
        cleanupQLTempFiles(for: pane)
    }

    func discardTerminalDrafts(for host: HostId) {
        hostsRequiringFreshPaneInfo.insert(host)
        let draftKeys = terminalDrafts.keys.filter { $0.host == host }
        for key in draftKeys {
            if hasMountedDraftOwner(for: key), var entry = terminalDrafts[key] {
                // Keep mounted/cached composers registered so re-adding the host name and
                // reconciling this pane still tracks and invalidates future session changes.
                entry.draft.clear()
                entry.agentKind = nil
                entry.sessionId = nil
                terminalDrafts[key] = entry
            } else {
                terminalDrafts.removeValue(forKey: key)?.draft.clear()
                mountedDraftOwners.removeValue(forKey: key)
            }
        }
        let hostKeys = Set(promptQueues.keys)
            .union(queuedPrompts.keys)
            .union(inFlightQueuedSends.keys)
            .union(editingQueuePanes)
            .union(deferredQueueDrains.keys)
            .union(lastKnownPaneInfo.keys)
            .union(paneInfoEpoch.keys)
            .union(activeSendTokens.keys)
            .union(sendingPanes)
            .union(drainInFlight)
            .union(paneStates.keys)
            .union(streamObservers.keys)
        for key in hostKeys where key.host == host {
            queueDrainGeneration[key, default: 0] &+= 1
            inFlightQueuedSends.removeValue(forKey: key)
            editingQueuePanes.remove(key)
            deferredQueueDrains.removeValue(forKey: key)
            lastKnownPaneInfo.removeValue(forKey: key)
            paneInfoEpoch.removeValue(forKey: key)
            promptQueues.removeValue(forKey: key)
            queuedPrompts.removeValue(forKey: key)
            activeSendTokens.removeValue(forKey: key)
            sendingPanes.remove(key)
            drainInFlight.remove(key)
            if let state = livePaneState(for: key) {
                state.setPromptQueue(.empty)
                state.setIsSending(false)
                state.setIsEditingQueuedPrompt(false)
            }
        }
    }

    func clearHost(_ host: HostId) {
        hostsRequiringFreshPaneInfo.insert(host)
        let keys = Set(streams.keys)
            .union(subscribedPanes)
            .union(bridgingPanes)
            .union(resumeBridgeGeneration.keys)
            .union(pendingResumeBackfills.keys)
            .union(pendingDeltas.keys)
            .union(deltaFlushTasks.keys)
            .union(lastDeltaFlushTime.keys)
            .union(lastKnownPaneInfo.keys)
            .union(paneInfoEpoch.keys)
            .union(editingQueuePanes)
            .union(deferredQueueDrains.keys)
            .union(inFlightQueuedSends.keys)
            .union(pendingPrompts.keys)
            .union(acpStates.keys)
            .union(acpNoticeHistory.keys)
            .union(promptQueues.keys)
            .union(queuedPrompts.keys)
            .union(activeSendTokens.keys)
            .union(sendingPanes)
            .union(qlTempFilesByPane.keys)
            .union(paneInfoRevision.keys)
            .union(drainInFlight)
            .union(paneStates.keys)
            .union(turnSummaryCaches.keys)
        for key in keys where key.host == host {
            endBackfill(for: key, clearSavedContext: true)
            resumeBridgeGeneration.removeValue(forKey: key)
            queueDrainGeneration[key, default: 0] &+= 1
            if let inFlight = inFlightQueuedSends.removeValue(forKey: key),
               !inFlight.invalidated {
                var restored = promptQueues[key] ?? .empty
                if restored.boundSessionId == nil { restored.boundSessionId = inFlight.boundSessionId }
                if restored.boundAgentKind == nil { restored.boundAgentKind = inFlight.boundAgentKind }
                switch inFlight.phase {
                case .preparingAttachments:
                    // Disconnect occurred before `AgentPrompt` was issued: restore to FIFO so it is not lost.
                    let insertIdx = Self.restorationIndex(for: inFlight, in: restored.items)
                    if restored.items.count < AgentPanePromptQueue.maxItems {
                        restored.items.insert(inFlight.item, at: insertIdx)
                    }
                case .requestIssued:
                    // Disconnect occurred after `AgentPrompt` was sent: never auto-requeue, surface notice.
                    restored.unconfirmedDeliveryMessage =
                        "Delivery of \"\(inFlight.item.text.prefix(48))\" was not confirmed (connection lost)."
                }
                promptQueues[key] = restored
            }
            cancelPendingDeltas(for: key)
            lastDeltaFlushTime.removeValue(forKey: key)
            lastKnownPaneInfo.removeValue(forKey: key)
            paneInfoEpoch.removeValue(forKey: key)
            subscribedPanes.remove(key)
            streams.removeValue(forKey: key)
            pendingPrompts.removeValue(forKey: key)
            acpStates.removeValue(forKey: key)
            acpNoticeHistory.removeValue(forKey: key)
            pendingRewinds.removeValue(forKey: key)
            if var remainingQueue = promptQueues[key],
               !remainingQueue.isEmpty || remainingQueue.unconfirmedDeliveryMessage != nil {
                if !remainingQueue.isEmpty {
                    remainingQueue.isPaused = true
                    remainingQueue.pauseReason = .disconnected
                    queuedPrompts[key] = remainingQueue.first
                } else {
                    remainingQueue.isPaused = false
                    remainingQueue.pauseReason = nil
                    editingQueuePanes.remove(key)
                    queuedPrompts.removeValue(forKey: key)
                }
                remainingQueue.reservedInFlightCount = 0
                promptQueues[key] = remainingQueue
            } else {
                editingQueuePanes.remove(key)
                promptQueues.removeValue(forKey: key)
                queuedPrompts.removeValue(forKey: key)
            }
            activeSendTokens.removeValue(forKey: key)
            deferredQueueDrains.removeValue(forKey: key)
            sendingPanes.remove(key)
            drainInFlight.remove(key)
            paneInfoRevision.removeValue(forKey: key)
            if let state = paneStates.removeValue(forKey: key) {
                state.setPromptQueue(promptQueues[key] ?? .empty)
                state.setIsSending(false)
                state.setIsEditingQueuedPrompt(editingQueuePanes.contains(key))
                state.setAcpState(nil)
            }
            turnSummaryCaches.removeValue(forKey: key)
            cleanupQLTempFiles(for: key)
        }
        AgentMediaLoader.shared.cancelHost(host)
    }
}


enum AgentQueueMove: Int {
    case up = -1
    case down = 1
}

extension AcpSessionState {
    func matchesSession(_ expected: AcpSessionState) -> Bool {
        guard !closed, !expected.closed, let id = sessionId, !id.isEmpty else { return false }
        return id == expected.sessionId && agent == expected.agent && pane == expected.pane
    }
}
