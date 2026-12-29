import AppKit
import Combine
import CoreGraphics
import ImageIO
import Observation
import QuickLookUI
import SwiftUI
import UniformTypeIdentifiers

// MARK: - Pure Policies & Helpers (Tested in AgentChatPaneTests)

enum AgentComposerKeyAction: Equatable, Sendable {
    case send
    case insertNewline
    case passToAppKit
    case acceptAutocomplete
    case moveAutocompleteUp
    case moveAutocompleteDown
    case dismissAutocomplete
}

enum AgentChatComposerKeyPolicy: Sendable {
    static func action(
        keyCode: UInt16,
        modifiers: NSEvent.ModifierFlags,
        hasMarkedText: Bool,
        isAutocompleteOpen: Bool
    ) -> AgentComposerKeyAction {
        if hasMarkedText {
            return .passToAppKit
        }
        let relevantMods = modifiers.intersection([.shift, .command, .option, .control])
        let isReturn = keyCode == 0x24 || keyCode == 0x4C
        let isTab = keyCode == 0x30
        let isEscape = keyCode == 0x35
        let isUp = keyCode == 0x7E
        let isDown = keyCode == 0x7D

        if isAutocompleteOpen {
            if isEscape { return .dismissAutocomplete }
            if isUp && relevantMods.isEmpty { return .moveAutocompleteUp }
            if isDown && relevantMods.isEmpty { return .moveAutocompleteDown }
            if (isReturn && !relevantMods.contains(.shift)) || (isTab && relevantMods.isEmpty) {
                return .acceptAutocomplete
            }
        }

        if isReturn {
            if relevantMods.contains(.shift) {
                return .insertNewline
            }
            if relevantMods.isEmpty || relevantMods == [.command] {
                return .send
            }
        }
        return .passToAppKit
    }
}

struct AgentFileReferenceMatch: Equatable, Sendable {
    let rawToken: String
    let path: String
    let line: Int?
    let column: Int?
    let utf16Range: NSRange
}

enum AgentSmartFileScanner: Sendable {
    private static let tokenRegex = try! NSRegularExpression(
        pattern: #"(?:^|[\s(\[{"'`])((?:~/|\./|\.\./|/|[A-Za-z0-9_.\-]+/)[A-Za-z0-9_.\-/]+\.[A-Za-z0-9]{1,12}(?::\d+(?::\d+)?)?)"#
    )

    static func matches(in text: String) -> [AgentFileReferenceMatch] {
        guard !text.isEmpty else { return [] }
        let ns = text as NSString
        var out: [AgentFileReferenceMatch] = []
        for match in tokenRegex.matches(in: text, range: NSRange(location: 0, length: ns.length)) {
            let range = match.range(at: 1)
            guard range.location != NSNotFound, range.length > 0 else { continue }
            let token = ns.substring(with: range)
            if token.lowercased().hasPrefix("http://") || token.lowercased().hasPrefix("https://") {
                continue
            }
            let (path, line, col) = splitLocation(token)
            guard !path.isEmpty, !path.hasSuffix("/") else { continue }
            out.append(AgentFileReferenceMatch(rawToken: token, path: path, line: line, column: col, utf16Range: range))
        }
        return out
    }

    static func splitLocation(_ token: String) -> (path: String, line: Int?, column: Int?) {
        let parts = token.split(separator: ":", omittingEmptySubsequences: false)
        if parts.count >= 3,
           let col = Int(parts[parts.count - 1]),
           let line = Int(parts[parts.count - 2]) {
            let base = parts.dropLast(2).joined(separator: ":")
            if !base.isEmpty { return (base, line, col) }
        }
        if parts.count >= 2, let line = Int(parts[parts.count - 1]) {
            let base = parts.dropLast().joined(separator: ":")
            if !base.isEmpty { return (base, line, nil) }
        }
        return (token, nil, nil)
    }
}

enum AgentUserPasteCollapsePolicy: Sendable {
    static let maxLines = 8
    static let maxCharacters = 600
    static let previewLines = 6

    static func shouldCollapse(_ text: String) -> Bool {
        if text.count > maxCharacters { return true }
        var lines = 1
        for ch in text where ch == "\n" {
            lines += 1
            if lines > maxLines { return true }
        }
        return false
    }

    static func lineCount(_ text: String) -> Int {
        guard !text.isEmpty else { return 0 }
        return text.reduce(1) { $1 == "\n" ? $0 + 1 : $0 }
    }
}

enum AgentChatDraftRestorePolicy: Sendable {
    static func restore(
        failedText: String,
        failedAttachments: [AgentPendingAttachment],
        intoDraft draftText: inout String,
        attachments: inout [AgentPendingAttachment]
    ) {
        let trimmedCurrent = draftText.trimmingCharacters(in: .whitespacesAndNewlines)
        let trimmedFailed = failedText.trimmingCharacters(in: .whitespacesAndNewlines)
        if trimmedCurrent.isEmpty {
            draftText = failedText
        } else if !trimmedFailed.isEmpty {
            draftText = "\(failedText)\n\n\(draftText)"
        }
        if !failedAttachments.isEmpty {
            attachments = failedAttachments + attachments
        }
    }
}

enum AgentChatAcpPolicy: Sendable {
    static func shouldApplyRewoundDraft(
        expectedGeneration: UInt64,
        currentGeneration: UInt64,
        originalText: String,
        currentText: String,
        originalAttachmentIDs: [UUID],
        currentAttachmentIDs: [UUID]
    ) -> Bool {
        currentGeneration == expectedGeneration
            && currentText == originalText
            && currentAttachmentIDs == originalAttachmentIDs
    }

    static func canOfferRewindAndEdit(isRemote: Bool, acpState: AcpSessionState?) -> Bool {
        !isRemote && (acpState?.canRewind ?? false)
    }

    static func resolvedPermissionRequest(promptRequest: String?, acpRequest: String?) -> String? {
        if let promptRequest, !promptRequest.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            return promptRequest
        }
        if let acpRequest, !acpRequest.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            return acpRequest
        }
        return nil
    }

    static func isPermissionOptionEnabled(_ option: AcpPermissionOption, hasRequestDetails: Bool) -> Bool {
        hasRequestDetails || option.kind.isReject
    }

    static func composerSendCopy(
        isAgentAvailable: Bool,
        isLaunching: Bool,
        isWorking: Bool,
        acpState: AcpSessionState?,
        agentName: String
    ) -> (title: String, symbol: String, help: String, placeholder: String) {
        if !isAgentAvailable {
            return (
                title: isLaunching ? "Starting…" : "Start",
                symbol: "play.fill",
                help: "Launch agent and send prompt (Enter)",
                placeholder: "Select an agent above and type your first prompt…"
            )
        }
        if AgentChatWorkspacePolicy.primaryDelivery(isWorking: isWorking, acp: acpState) == .queue {
            return (
                title: "Queue next",
                symbol: "text.append",
                help: "Queue next without interrupting (Return or ⌘Return)",
                placeholder: "Queue a follow-up for \(agentName)…"
            )
        }
        return (
            title: "Send",
            symbol: "arrow.up",
            help: "Send prompt (Enter)",
            placeholder: "Message \(agentName)… (@file, /command, $skill)"
        )
    }
}

enum AgentChatAttachmentError: LocalizedError, Equatable, Sendable {
    case unsupportedExtension(String)
    case unreadable(String)
    case emptyOrTooLarge(String)
    case invalidRasterImage(String)

    var errorDescription: String? {
        switch self {
        case .unsupportedExtension:
            return "Only PNG, JPEG, WebP, GIF, and HEIC images can be attached."
        case .unreadable(let name):
            return "Could not read \(name)."
        case .emptyOrTooLarge(let name):
            return "\(name) exceeds the 24 MiB limit or is empty."
        case .invalidRasterImage(let name):
            return "\(name) is not a valid raster image."
        }
    }
}

enum AgentChatAttachmentBuilder: Sendable {
    static func loadFileAttachment(at url: URL) -> Result<AgentPendingAttachment, AgentChatAttachmentError> {
        let name = url.lastPathComponent
        let ext = url.pathExtension.lowercased()
        guard AgentMediaPolicy.allowedExtensions.contains(ext),
              let declaredMime = AgentMediaPolicy.mimeType(forPathOrURL: url.path) else {
            return .failure(.unsupportedExtension(name))
        }
        guard let data = AgentStreamStore.readRegularFileNoFollow(at: url) else {
            return .failure(.unreadable(name))
        }
        guard !data.isEmpty, UInt64(data.count) <= AgentMediaPolicy.maxBytes else {
            return .failure(.emptyOrTooLarge(name))
        }
        guard let validatedMime = try? AgentMediaLoader.validateRasterPayload(data, declaredMime: declaredMime) else {
            return .failure(.invalidRasterImage(name))
        }
        let thumb = AgentMediaLoader.decodeThumbnailCGImage(from: data, maxPixelSize: 160)
        return .success(AgentPendingAttachment(
            filename: name,
            mimeType: validatedMime,
            localURL: url,
            imageData: nil,
            pixelWidth: thumb?.width,
            pixelHeight: thumb?.height,
            byteCount: UInt64(data.count),
            thumbnail: thumb
        ))
    }

    static func loadMemoryAttachment(data: Data, filename: String) -> Result<AgentPendingAttachment, AgentChatAttachmentError> {
        guard !data.isEmpty, UInt64(data.count) <= AgentMediaPolicy.maxBytes else {
            return .failure(.emptyOrTooLarge(filename))
        }
        guard let validatedMime = try? AgentMediaLoader.validateRasterPayload(data, declaredMime: "image/png") else {
            return .failure(.invalidRasterImage(filename))
        }
        let thumb = AgentMediaLoader.decodeThumbnailCGImage(from: data, maxPixelSize: 160)
        return .success(AgentPendingAttachment(
            filename: filename,
            mimeType: validatedMime,
            localURL: nil,
            imageData: data,
            pixelWidth: thumb?.width,
            pixelHeight: thumb?.height,
            byteCount: UInt64(data.count),
            thumbnail: thumb
        ))
    }
}

enum AgentChatSearchMatcher: Sendable {
    static func matchingItemIDs(query: String, in displayItems: [AgentChatDisplayItem]) -> [String] {
        let q = query.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !q.isEmpty else { return [] }
        var ids: [String] = []
        for item in displayItems {
            let text: String
            switch item {
            case .user(_, let t, _), .assistant(_, let t, _):
                text = t
            case .activity(let group):
                text = group.steps.map { step in
                    switch step {
                    case .thinking(_, let t): return t
                    case .tool(let r): return [r.name, r.summary, r.detail ?? "", r.output ?? ""].joined(separator: " ")
                    }
                }.joined(separator: "\n")
            case .notice(_, let t, _):
                text = t
            case .other(_, let label, let t):
                text = "\(label) \(t)"
            }
            if text.localizedCaseInsensitiveContains(q) {
                ids.append(item.id)
            }
        }
        return ids
    }
}

/// Pure scroll-pin state machine for `AgentChatTimelineView`: preserves bottom auto-scroll only
/// while already pinned to the bottom, and never jumps when scrolled up or loading earlier turns.
struct AgentChatScrollPinPolicy: Equatable, Sendable {
    private(set) var isPinnedToBottom: Bool = true

    mutating func bottomAnchorAppeared() {
        isPinnedToBottom = true
    }

    mutating func bottomAnchorDisappeared() {
        isPinnedToBottom = false
    }

    mutating func userRequestedScrollToBottom() {
        isPinnedToBottom = true
    }

    mutating func userScrolledToSearchMatch() {
        isPinnedToBottom = false
    }

    func shouldAutoScrollOnStreamUpdate(isPrepend: Bool) -> Bool {
        !isPrepend && isPinnedToBottom
    }

    func shouldScrollToBottomOnAppear() -> Bool {
        isPinnedToBottom
    }
}

// MARK: - View Model & AppKit Controller

/// Identifiable payload for `.sheet(item:)` media lightbox presentation.
struct AgentLightboxGallery: Identifiable, Equatable, Sendable {
    let id = UUID()
    let items: [AgentMediaRef]
    let index: Int
}

/// Non-send-ready recovery state for an initial prompt whose RPC reply timed out, dropped,
/// or failed after the source draft/pane moved on, so the user can copy (or optionally reload) it.
struct UnconfirmedPromptRecovery: Identifiable, Equatable, Sendable {
    let id: UUID
    let prompt: String
    let reason: String
    let allowLoadIntoDraft: Bool
    let attachments: [AgentPendingAttachment]

    init(
        id: UUID = UUID(),
        prompt: String,
        reason: String,
        allowLoadIntoDraft: Bool = true,
        attachments: [AgentPendingAttachment] = []
    ) {
        self.id = id
        self.prompt = prompt
        self.reason = reason
        self.allowLoadIntoDraft = allowLoadIntoDraft
        self.attachments = attachments
    }
}

/// Shared eligibility predicate for starting a new agent from a shell pane's unified composer
/// (used by both the Start button and the Return key).
enum AgentChatLauncherEligibility: Sendable {
    static func canStart(
        isLaunching: Bool,
        selectedOptionAvailable: Bool,
        hasAttachments: Bool,
        workspaceMode: AgentLaunchWorkspaceMode,
        canUseWorktree: Bool,
        hasCurrentEpochOptions: Bool = true,
        modeSupported: Bool = true
    ) -> Bool {
        !isLaunching
            && selectedOptionAvailable
            && hasCurrentEpochOptions
            && modeSupported
            && !hasAttachments
            && (workspaceMode == .currentDirectory || canUseWorktree)
    }
}

/// Isolated composer draft state so typing, attaching images, or showing/clearing composer
/// errors never invalidates `AgentChatPaneViewModel` or the chat timeline subtree.
@MainActor
@Observable
final class ComposerDraftState {
    var draftText = ""
    var attachments: [AgentPendingAttachment] = []
    var composerBannerError: String? = nil
    var sendingAcp = false
    static let recoveryLimit = 8
    static let recoveryByteLimit = 64 * 1024 * 1024
    private(set) var unconfirmedPromptRecoveries: [UnconfirmedPromptRecovery] = []

    private static func recoveryBytes(_ prompt: String, _ attachments: [AgentPendingAttachment]) -> Int {
        prompt.utf8.count + attachments.reduce(0) { $0 + ($1.imageData?.count ?? 0) }
    }

    var recoveryLimitMessage: String? {
        guard canRecover(draftText, attachments) else {
            return "Recovery limit (8 prompts or 64 MB). Review saved prompts or reduce attachments before sending."
        }
        return nil
    }

    private func canRecover(_ text: String, _ images: [AgentPendingAttachment]) -> Bool {
        guard unconfirmedPromptRecoveries.count < Self.recoveryLimit else { return false }
        let used = unconfirmedPromptRecoveries.reduce(0) { $0 + Self.recoveryBytes($1.prompt, $1.attachments) }
        return Self.recoveryBytes(text, images) <= Self.recoveryByteLimit - used
    }
    /// Monotonic generation bumped on send, clear, or replace so late async attachment decodes
    /// never bleed into a newer draft.
    @ObservationIgnored private(set) var generation: UInt64 = 0
    /// Incremented only on full `clear()` (pane close / host discard / session wipe) so a
    /// superseded in-flight launch can distinguish explicit draft clears from in-place edits
    /// or an agent appearing in the pane.
    @ObservationIgnored private(set) var clearGeneration: UInt64 = 0

    func clear() {
        generation &+= 1
        clearGeneration &+= 1
        sendingAcp = false
        draftText = ""
        attachments = []
        composerBannerError = nil
        unconfirmedPromptRecoveries = []
    }

    @discardableResult
    func appendUnconfirmedPromptRecovery(
        prompt: String,
        reason: String,
        allowLoadIntoDraft: Bool = true,
        attachments: [AgentPendingAttachment] = []
    ) -> Bool {
        guard canRecover(prompt, attachments) else {
            composerBannerError = "Recovery is full. The latest unconfirmed prompt could not be saved. Check the transcript."
            return false
        }
        unconfirmedPromptRecoveries.append(
            UnconfirmedPromptRecovery(
                prompt: prompt,
                reason: reason,
                allowLoadIntoDraft: allowLoadIntoDraft,
                attachments: attachments
            )
        )
        return true
    }

    func removeUnconfirmedPromptRecovery(id: UUID) {
        unconfirmedPromptRecoveries.removeAll { $0.id == id }
    }

    func loadUnconfirmedPromptRecovery(id: UUID) {
        guard let idx = unconfirmedPromptRecoveries.firstIndex(where: { $0.id == id }),
              unconfirmedPromptRecoveries[idx].allowLoadIntoDraft else { return }
        let recovery = unconfirmedPromptRecoveries.remove(at: idx)
        AgentChatDraftRestorePolicy.restore(
            failedText: recovery.prompt,
            failedAttachments: recovery.attachments,
            intoDraft: &draftText,
            attachments: &attachments
        )
    }

    /// Restores a failed ACP submission inline when the draft generation still matches, or stores
    /// its text and attachments in an independent recovery entry if a newer submission advanced it.
    /// Skips recovery altogether when `clearGeneration` changed (e.g. a full session/identity clear).
    func restoreOrRecoverFailedAcpSend(
        text: String,
        attachments: [AgentPendingAttachment],
        errorMessage: String,
        expectedGeneration: UInt64,
        expectedClearGeneration: UInt64? = nil
    ) {
        if let expectedClearGeneration, clearGeneration != expectedClearGeneration {
            return
        }
        if generation == expectedGeneration {
            restoreFailedSend(
                text: text,
                attachments: attachments,
                errorMessage: errorMessage,
                expectedGeneration: expectedGeneration
            )
        } else {
            composerBannerError = errorMessage
            appendUnconfirmedPromptRecovery(
                prompt: text,
                reason: errorMessage,
                allowLoadIntoDraft: true,
                attachments: attachments
            )
        }
    }

    func recordUncertainSend(text: String, attachments: [AgentPendingAttachment]) {
        let message = "Delivery unconfirmed. Check the transcript before sending again."
        composerBannerError = message
        appendUnconfirmedPromptRecovery(prompt: text, reason: message, attachments: attachments)
    }

    func clearDraft() {
        draftText = ""
        attachments = []
        generation &+= 1
    }

    func replaceDraft(text: String, attachments: [AgentPendingAttachment] = []) {
        draftText = text
        self.attachments = attachments
        composerBannerError = nil
        generation &+= 1
    }

    func restoreFailedSend(
        text: String,
        attachments: [AgentPendingAttachment],
        errorMessage: String,
        expectedGeneration: UInt64
    ) {
        guard generation == expectedGeneration else { return }
        composerBannerError = errorMessage
        AgentChatDraftRestorePolicy.restore(
            failedText: text,
            failedAttachments: attachments,
            intoDraft: &draftText,
            attachments: &self.attachments
        )
    }
}

/// Scoped per-pane permission observer for `AgentChatBottomStackView` so global
/// `PendingPermissionStore.shared` updates for other panes never invalidate this pane's
/// timeline or bottom dock.
@MainActor
@Observable
final class AgentPanePermissionState {
    let pane: PaneKey
    @ObservationIgnored private let permissionStore: PendingPermissionStore
    @ObservationIgnored private var cancellable: AnyCancellable?
    @ObservationIgnored private var refreshScheduled = false
    @ObservationIgnored private(set) var refreshCount = 0

    private(set) var prompt: PermissionPrompt? = nil
    private(set) var supportsPermissionActions: Bool = false
    private(set) var supportsInterrupt: Bool = false
    private(set) var isSubmitting: Bool = false
    private(set) var isInterrupting: Bool = false
    private(set) var errorMessage: String? = nil

    init(pane: PaneKey, permissionStore: PendingPermissionStore = .shared) {
        self.pane = pane
        self.permissionStore = permissionStore
        refresh(info: SessionManager.shared.panes[pane])
        cancellable = permissionStore.objectWillChange.sink { [weak self] _ in
            guard let self, !self.refreshScheduled else { return }
            self.refreshScheduled = true
            DispatchQueue.main.async { [weak self] in
                MainActor.assumeIsolated {
                    guard let self else { return }
                    self.refreshScheduled = false
                    self.refresh(info: SessionManager.shared.panes[pane])
                }
            }
        }
    }

    func refresh(info: PaneInfo? = nil) {
        refreshCount += 1
        let resolvedInfo = info ?? SessionManager.shared.panes[pane]
        var nextPrompt = permissionStore.effectivePrompt(for: pane, info: resolvedInfo)
        if let current = prompt,
           let candidate = nextPrompt,
           current.identity == candidate.identity,
           !current.hasVerbatimRequest,
           !candidate.hasVerbatimRequest,
           permissionStore.prompts[pane]?.id != candidate.id
        {
            nextPrompt = PermissionPrompt(
                pane: candidate.pane,
                id: candidate.id,
                title: candidate.title,
                body: candidate.body,
                verbatimRequest: candidate.verbatimRequest,
                receivedAt: current.receivedAt
            )
        }
        if prompt != nextPrompt { prompt = nextPrompt }

        let nextSupportsActions = permissionStore.supportsPermissionActions(pane.host)
        if supportsPermissionActions != nextSupportsActions { supportsPermissionActions = nextSupportsActions }

        let nextSupportsInterrupt = permissionStore.supportsAgentInterrupt(pane.host)
        if supportsInterrupt != nextSupportsInterrupt { supportsInterrupt = nextSupportsInterrupt }

        let nextSubmitting = nextPrompt.map { permissionStore.isSubmitting(pane, promptId: $0.id) } ?? false
        if isSubmitting != nextSubmitting { isSubmitting = nextSubmitting }

        let nextInterrupting = permissionStore.isInterrupting(pane)
        if isInterrupting != nextInterrupting { isInterrupting = nextInterrupting }

        let nextError = permissionStore.lastErrors[pane]
        if errorMessage != nextError { errorMessage = nextError }
    }

    func answerPermission(promptId: UInt64, action: PermissionAction) {
        permissionStore.answerPermission(pane: pane, promptId: promptId, action: action)
    }

    func interruptAgent() {
        permissionStore.interruptAgent(pane: pane)
    }

    func clearError() {
        permissionStore.clearError(for: pane)
    }
}

/// Applies macOS 26+ Liquid Glass capsule chrome to interactive floating pills while preserving
/// the themed `Capsule` fill, hairline border, and shadow fallback on macOS 14–15.
private struct FloatingGlassCapsuleModifier: ViewModifier {
    let tint: Color
    let fallbackFill: Color
    let fallbackStroke: Color
    let fallbackStrokeWidth: CGFloat
    let fallbackShadowColor: Color
    let fallbackShadowRadius: CGFloat
    let fallbackShadowY: CGFloat
    let isInteractive: Bool

    func body(content: Content) -> some View {
        if #available(macOS 26, *) {
            if isInteractive {
                content.glassEffect(.regular.tint(tint).interactive(), in: .capsule)
            } else {
                content.glassEffect(.regular.tint(tint), in: .capsule)
            }
        } else {
            content
                .background(
                    Capsule(style: .continuous)
                        .fill(fallbackFill)
                )
                .overlay {
                    Capsule(style: .continuous)
                        .strokeBorder(fallbackStroke, lineWidth: fallbackStrokeWidth)
                }
                .shadow(color: fallbackShadowColor, radius: fallbackShadowRadius, y: fallbackShadowY)
        }
    }
}

extension View {
    func floatingGlassCapsule(
        tint: Color,
        fallbackFill: Color,
        fallbackStroke: Color,
        fallbackStrokeWidth: CGFloat = 0.5,
        fallbackShadowColor: Color = .clear,
        fallbackShadowRadius: CGFloat = 0,
        fallbackShadowY: CGFloat = 0,
        interactive: Bool = true
    ) -> some View {
        modifier(FloatingGlassCapsuleModifier(
            tint: tint,
            fallbackFill: fallbackFill,
            fallbackStroke: fallbackStroke,
            fallbackStrokeWidth: fallbackStrokeWidth,
            fallbackShadowColor: fallbackShadowColor,
            fallbackShadowRadius: fallbackShadowRadius,
            fallbackShadowY: fallbackShadowY,
            isInteractive: interactive
        ))
    }
}

@MainActor
final class AgentChatPaneViewModel: ObservableObject {
    let pane: PaneKey
    let composerDraft: ComposerDraftState
    let launcherState = AgentLauncherState()
    var fetchWorkingDiff: AgentChatDiffLoader = { pane in
        try await withCheckedThrowingContinuation { continuation in
            Core.shared.fetchGitDiffAsync(pane, scope: .working) { result in
                continuation.resume(with: result)
            }
        }
    }

    let permissionState: AgentPanePermissionState
    @Published private(set) var stream: PaneAgentStream
    @Published private(set) var paneState: AgentPaneLiveState
    @Published var showsFloatingTerminalPill = false
    @Published var isDimmed = false
    @Published var isFindVisible = false
    @Published var findQuery = ""
    @Published var findMatches: [String] = []
    @Published var activeFindMatchIndex = 0
    @Published var findFocusToken = 0
    @Published var composerFocusToken = 0
    @Published var scrollToBottomToken = 0
    @Published var scrollToItemRequest: (id: String, token: Int)? = nil
    @Published var lightboxGallery: AgentLightboxGallery? = nil

    init(
        pane: PaneKey,
        store: AgentStreamStore = .shared,
        composerDraft: ComposerDraftState? = nil,
        permissionStore: PendingPermissionStore = .shared
    ) {
        self.pane = pane
        self.composerDraft = composerDraft ?? store.terminalComposerDraft(for: pane)
        self.stream = store.stream(for: pane)
        self.paneState = store.paneState(for: pane)
        self.permissionState = AgentPanePermissionState(pane: pane, permissionStore: permissionStore)
        store.registerMountedDraftOwner(self, for: pane)
    }

    func bindStream(_ nextStream: PaneAgentStream) {
        if stream !== nextStream {
            stream = nextStream
        }
    }

    func bindPaneState(_ nextState: AgentPaneLiveState) {
        if paneState !== nextState {
            paneState = nextState
        }
    }

    func rebindLiveState(from store: AgentStreamStore = .shared) {
        bindStream(store.stream(for: pane))
        bindPaneState(store.paneState(for: pane))
        permissionState.refresh(info: SessionManager.shared.panes[pane])
    }

    func beginEditAndResend(text: String) {
        composerDraft.replaceDraft(text: text)
        composerFocusToken &+= 1
    }

    @discardableResult
    func submitAcpDraft(
        delivery: AcpPromptDelivery,
        store: AgentStreamStore = .shared,
        onScrollToBottom: @MainActor () -> Void = {}
    ) -> Bool {
        guard composerDraft.recoveryLimitMessage == nil,
              let acp = paneState.acpState, !acp.closed, !composerDraft.sendingAcp,
              acp.pendingPermissionId == nil, permissionState.prompt == nil,
              delivery == .followUp || AgentChatWorkspacePolicy.secondaryDelivery(acp: acp) != nil
        else { return false }
        let text = composerDraft.draftText
        let attachments = composerDraft.attachments
        let trimmed = text.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty || !attachments.isEmpty else { return false }

        let draftState = composerDraft
        draftState.composerBannerError = nil
        draftState.clearDraft()
        let generation = draftState.generation
        let clearGeneration = draftState.clearGeneration
        onScrollToBottom()
        draftState.sendingAcp = true
        store.steerAcpPrompt(pane: pane, text: text, attachments: attachments, delivery: delivery,
                             expectedTurnId: delivery == .interrupt ? acp.turnId : nil) { err in
            guard draftState.clearGeneration == clearGeneration else { return }
            draftState.sendingAcp = false
            if let err {
                if AgentStreamStore.isAmbiguousTransportErrorMessage(err) || err.hasSuffix(" is not connected") {
                    draftState.recordUncertainSend(text: text, attachments: attachments)
                    return
                }
                draftState.restoreOrRecoverFailedAcpSend(
                    text: text,
                    attachments: attachments,
                    errorMessage: err,
                    expectedGeneration: generation,
                    expectedClearGeneration: clearGeneration
                )
            }
        }
        return true
    }

    @discardableResult
    func submitDraftIfAllowed(
        store: AgentStreamStore = .shared,
        onScrollToBottom: @MainActor () -> Void = {}
    ) -> Bool {
        guard paneState.hasAgent, !paneState.isSending, permissionState.prompt == nil,
              composerDraft.recoveryLimitMessage == nil else { return false }
        let text = composerDraft.draftText
        let attachments = composerDraft.attachments
        let trimmed = text.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty || !attachments.isEmpty else { return false }

        composerDraft.composerBannerError = nil
        let lane = AgentChatWorkspacePolicy.primaryDelivery(isWorking: paneState.isWorking, acp: paneState.acpState)
        if paneState.acpState != nil {
            return submitAcpDraft(delivery: .followUp, store: store, onScrollToBottom: onScrollToBottom)
        }
        if lane == .queue {
            let queued = store.queuePrompt(pane: pane, text: text, attachments: attachments)
            if !queued {
                composerDraft.composerBannerError = "Queue is full (max \(AgentPanePromptQueue.maxItems) items)."
                return false
            }
            composerDraft.clearDraft()
            onScrollToBottom()
            return true
        }

        composerDraft.clearDraft()
        onScrollToBottom()
        let draftState = composerDraft
        let generation = draftState.generation
        let clearGeneration = draftState.clearGeneration
        store.sendPrompt(pane: pane, text: text, attachments: attachments) { result in
            guard draftState.clearGeneration == clearGeneration else { return }
            if case .failure(let err) = result {
                if err.disposition == .uncertainDelivery {
                    draftState.recordUncertainSend(text: text, attachments: attachments)
                    return
                }
                draftState.restoreFailedSend(
                    text: text,
                    attachments: attachments,
                    errorMessage: err.message,
                    expectedGeneration: generation
                )
            }
        }
        return true
    }

    @discardableResult
    func launchAgentFromDraft(service: AgentLauncherService = .shared) -> Task<Void, Never>? {
        guard !paneState.hasAgent, !launcherState.isLaunching, composerDraft.recoveryLimitMessage == nil else { return nil }
        guard composerDraft.attachments.isEmpty else {
            let msg = "Remove attached images before starting a new agent, or launch first and attach them in the new chat."
            launcherState.errorMessage = msg
            composerDraft.composerBannerError = msg
            return nil
        }
        guard !launcherState.isLoadingOptions, service.transport.isConnected(pane.host) else {
            return nil
        }
        if launcherState.loadedViaOfflineFallback {
            return nil
        }
        if let loadedEpoch = launcherState.loadedConnectionEpoch,
           service.transport.connectionEpoch(pane.host) != loadedEpoch {
            return nil
        }
        guard let option = launcherState.selectedOption, option.available else {
            let msg = launcherState.selectedOption.map { AgentLauncherError.unavailablePreset($0.name).localizedDescription }
                ?? AgentLauncherError.noOptionSelected.localizedDescription
            launcherState.errorMessage = msg
            composerDraft.composerBannerError = msg
            return nil
        }
        let mode = launcherState.selectedMode
        if mode == .plan && !option.allowedModes.contains(.plan) {
            let msg = AgentLauncherError.unsupportedMode(mode, option.name).localizedDescription
            launcherState.errorMessage = msg
            composerDraft.composerBannerError = msg
            return nil
        }
        let workspace = launcherState.workspaceMode
        let explicitLocalRepoPath = launcherState.explicitLocalRepositoryPath
        if workspace == .newWorktree {
            if pane.isRemote {
                guard let chosen = explicitLocalRepoPath,
                      !chosen.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
                    let msg = AgentLauncherError.unverifiedRemoteRepositoryRoot.localizedDescription
                    launcherState.errorMessage = msg
                    composerDraft.composerBannerError = msg
                    return nil
                }
            } else {
                let resolvedGitRoot = paneState.gitRoot ?? service.transport.paneInfo(pane)?.git?.root
                guard let root = resolvedGitRoot,
                      !root.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
                    let msg = AgentLauncherError.missingRepositoryPath.localizedDescription
                    launcherState.errorMessage = msg
                    composerDraft.composerBannerError = msg
                    return nil
                }
            }
        }
        let prompt = composerDraft.draftText
        let model = launcherState.selectedModel
        let skipProjectHooks = launcherState.skipProjectHooks

        // Consume the submitted snapshot before awaiting so text typed during launch is never cleared.
        composerDraft.clearDraft()
        let launchGeneration = composerDraft.generation
        let launchClearGeneration = composerDraft.clearGeneration
        launcherState.isLaunching = true
        launcherState.errorMessage = nil
        composerDraft.composerBannerError = nil

        let paneKey = pane
        return Task { @MainActor [weak self] in
            guard let self else { return }
            do {
                let outcome = try await service.launch(
                    sourcePane: paneKey,
                    option: option,
                    model: model,
                    mode: mode,
                    workspace: workspace,
                    initialPrompt: prompt,
                    skipProjectHooks: skipProjectHooks,
                    explicitLocalRepoPath: explicitLocalRepoPath
                )
                self.launcherState.isLaunching = false
                guard self.composerDraft.clearGeneration == launchClearGeneration else {
                    return
                }
                let isSuperseded = self.composerDraft.generation != launchGeneration || self.paneState.hasAgent
                if !outcome.preservedInDestination, let undeliveredPrompt = outcome.initialPrompt {
                    switch outcome.initialPromptOutcome {
                    case .notRequested, .delivered:
                        break
                    case .definiteRejection(let msg), .connectionSuperseded(let msg):
                        let banner = "Agent pane opened, but initial prompt was not delivered: \(msg)"
                        if isSuperseded {
                            if !undeliveredPrompt.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                                self.composerDraft.appendUnconfirmedPromptRecovery(
                                    prompt: undeliveredPrompt,
                                    reason: banner,
                                    allowLoadIntoDraft: false
                                )
                            }
                        } else {
                            self.launcherState.errorMessage = banner
                            self.composerDraft.composerBannerError = banner
                            AgentChatDraftRestorePolicy.restore(
                                failedText: undeliveredPrompt,
                                failedAttachments: [],
                                intoDraft: &self.composerDraft.draftText,
                                attachments: &self.composerDraft.attachments
                            )
                        }
                    case .unconfirmedDelivery(let msg):
                        self.composerDraft.appendUnconfirmedPromptRecovery(
                            prompt: undeliveredPrompt,
                            reason: msg,
                            allowLoadIntoDraft: !isSuperseded
                        )
                    }
                }
            } catch {
                self.launcherState.isLaunching = false
                guard self.composerDraft.clearGeneration == launchClearGeneration else {
                    return
                }
                let message = error.localizedDescription
                let isSuperseded = self.composerDraft.generation != launchGeneration || self.paneState.hasAgent
                if isSuperseded {
                    if !prompt.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                        self.composerDraft.appendUnconfirmedPromptRecovery(
                            prompt: prompt,
                            reason: message,
                            allowLoadIntoDraft: false
                        )
                    }
                } else {
                    self.launcherState.errorMessage = message
                    self.composerDraft.composerBannerError = message
                    AgentChatDraftRestorePolicy.restore(
                        failedText: prompt,
                        failedAttachments: [],
                        intoDraft: &self.composerDraft.draftText,
                        attachments: &self.composerDraft.attachments
                    )
                }
            }
        }
    }

    var activeFindMatchID: String? {
        guard !findMatches.isEmpty, findMatches.indices.contains(activeFindMatchIndex) else { return nil }
        return findMatches[activeFindMatchIndex]
    }

    func updateFindMatches(in displayItems: [AgentChatDisplayItem], navigate: Bool = true) {
        let matches = AgentChatSearchMatcher.matchingItemIDs(query: findQuery, in: displayItems)
        guard navigate || matches != findMatches else { return }
        let selected = activeFindMatchID
        findMatches = matches
        guard !matches.isEmpty else {
            activeFindMatchIndex = 0
            scrollToItemRequest = nil
            return
        }
        if navigate {
            activeFindMatchIndex = 0
            scrollToItemRequest = (matches[0], (scrollToItemRequest?.token ?? 0) + 1)
        } else if let selected, let index = matches.firstIndex(of: selected) {
            activeFindMatchIndex = index
        } else {
            activeFindMatchIndex = min(activeFindMatchIndex, matches.count - 1)
            scrollToItemRequest = nil
        }
    }

    func stepFind(forward: Bool) {
        guard !findMatches.isEmpty else { return }
        if forward {
            activeFindMatchIndex = (activeFindMatchIndex + 1) % findMatches.count
        } else {
            activeFindMatchIndex = (activeFindMatchIndex - 1 + findMatches.count) % findMatches.count
        }
        let token = (scrollToItemRequest?.token ?? 0) + 1
        scrollToItemRequest = (findMatches[activeFindMatchIndex], token)
    }
}

/// AppKit host view implementing `QLPreviewPanel` responder methods while `TerminalView` is hidden.
@MainActor
final class AgentChatHostView: NSView {
    weak var controller: AgentChatPaneController?
    var previewURL: URL?
    var pinchZoom = PinchZoomAccumulator()

    override var isFlipped: Bool { true }

    override var acceptsFirstResponder: Bool { true }

    static func enclosingHost(for view: NSView?) -> AgentChatHostView? {
        var cursor = view
        while let current = cursor {
            if let host = current as? AgentChatHostView {
                return host
            }
            cursor = current.superview
        }
        return nil
    }

    func claimFocusIfNeeded(in window: NSWindow) {
        let currentResponder = window.firstResponder as? NSView
        let alreadyInsideChat = currentResponder?.isDescendant(of: self) ?? false
        guard !alreadyInsideChat else { return }
        controller?.onFocusPane()
        if let preferred = controller?.preferredFirstResponder,
           !preferred.isHiddenOrHasHiddenAncestor,
           window.firstResponder !== preferred {
            window.makeFirstResponder(preferred)
        }
    }

    override func mouseDown(with event: NSEvent) {
        if let window {
            claimFocusIfNeeded(in: window)
        }
        super.mouseDown(with: event)
    }

    override func magnify(with event: NSEvent) {
        handleMagnify(
            phase: event.phase,
            magnification: event.magnification
        )
    }

    func handleMagnify(
        phase: NSEvent.Phase,
        magnification: CGFloat,
        pinchToZoomEnabled: Bool? = nil,
        applyDelta: ((CGFloat) -> Void)? = nil
    ) {
        let enabled = pinchToZoomEnabled ?? SessionManager.shared.config.pinchToZoom
        guard enabled else { return }
        let steps = pinchZoom.step(
            magnification: magnification,
            begins: phase == .began || phase == .mayBegin,
            ends: phase == .ended || phase == .cancelled
        )
        if steps != 0 {
            if let applyDelta {
                applyDelta(CGFloat(steps))
            } else {
                SessionManager.shared.changeFontSize(by: CGFloat(steps))
            }
        }
    }

    override func acceptsPreviewPanelControl(_ panel: QLPreviewPanel!) -> Bool {
        MainActor.assumeIsolated { previewURL != nil && window != nil }
    }

    override func beginPreviewPanelControl(_ panel: QLPreviewPanel!) {
        MainActor.assumeIsolated {
            panel.dataSource = controller
            panel.delegate = controller
        }
    }

    override func endPreviewPanelControl(_ panel: QLPreviewPanel!) {
        MainActor.assumeIsolated {
            panel.dataSource = nil
            panel.delegate = nil
            controller?.quickLookDidEnd()
        }
    }
}

@MainActor
final class AgentChatPaneController: NSViewController, @preconcurrency QLPreviewPanelDataSource, QLPreviewPanelDelegate {
    let pane: PaneKey
    let viewModel: AgentChatPaneViewModel
    let onSwitchToTerminal: @MainActor () -> Void
    let onFocusPane: @MainActor () -> Void
    let onOpenFileDiff: (@MainActor (String) -> Void)?

    weak var composerTextView: NSTextView?
    private var hostingController: NSHostingController<AgentChatPaneView>?
    private var hostView: AgentChatHostView?
    private var activeTempQLURL: URL?
    private var isTornDown = false

    init(
        pane: PaneKey,
        composerDraft: ComposerDraftState? = nil,
        onSwitchToTerminal: @escaping @MainActor () -> Void,
        onFocusPane: @escaping @MainActor () -> Void,
        onOpenFileDiff: (@MainActor (String) -> Void)? = nil
    ) {
        self.pane = pane
        self.viewModel = AgentChatPaneViewModel(pane: pane, composerDraft: composerDraft)
        self.onSwitchToTerminal = onSwitchToTerminal
        self.onFocusPane = onFocusPane
        self.onOpenFileDiff = onOpenFileDiff
        super.init(nibName: nil, bundle: nil)
        AgentStreamStore.shared.registerStreamObserver(viewModel, for: pane)
    }

    required init?(coder: NSCoder) {
        fatalError("init(coder:) is not supported")
    }

    func rebindLiveStream() {
        viewModel.rebindLiveState(from: AgentStreamStore.shared)
    }

    override func loadView() {
        let container = AgentChatHostView(frame: NSRect(x: 0, y: 0, width: 640, height: 480))
        container.controller = self
        container.wantsLayer = true
        container.layer?.masksToBounds = true

        let rootView = AgentChatPaneView(
            pane: pane,
            store: AgentStreamStore.shared,
            viewModel: viewModel,
            onSwitchToTerminal: onSwitchToTerminal,
            onFocusPane: onFocusPane,
            onRegisterComposerTextView: { [weak self] tv in
                self?.composerTextView = tv
            },
            onQuickLookMedia: { [weak self] media in
                self?.presentQuickLook(for: media)
            },
            onQuickLookPath: { [weak self] path in
                self?.presentQuickLook(path: path)
            },
            onOpenFileDiff: onOpenFileDiff
        )
        let hosting = NSHostingController(rootView: rootView)
        hosting.sizingOptions = []
        hosting.view.translatesAutoresizingMaskIntoConstraints = true
        hosting.view.autoresizingMask = [.width, .height]
        hosting.view.frame = container.bounds
        container.addSubview(hosting.view)
        addChild(hosting)
        self.hostingController = hosting
        self.hostView = container
        self.view = container
    }

    var preferredFirstResponder: NSView {
        composerTextView ?? view
    }

    func focusComposer() {
        _ = view
        viewModel.composerFocusToken &+= 1
        if let tv = composerTextView, let window = view.window {
            window.makeFirstResponder(tv)
        }
    }

    func setShowsFloatingTerminalPill(_ show: Bool) {
        if viewModel.showsFloatingTerminalPill != show {
            viewModel.showsFloatingTerminalPill = show
        }
    }

    func setDimmed(_ dimmed: Bool) {
        if viewModel.isDimmed != dimmed {
            viewModel.isDimmed = dimmed
        }
    }

    func showFind() {
        viewModel.isFindVisible = true
        viewModel.findFocusToken &+= 1
    }

    func findNext() {
        if !viewModel.isFindVisible {
            showFind()
        } else {
            viewModel.stepFind(forward: true)
        }
    }

    func findPrevious() {
        if !viewModel.isFindVisible {
            showFind()
        } else {
            viewModel.stepFind(forward: false)
        }
    }

    func closeFind() {
        viewModel.isFindVisible = false
        viewModel.findQuery = ""
        viewModel.findMatches = []
        focusComposer()
    }

    // MARK: Quick Look (`QLPreviewPanel`)

    func presentQuickLook(path: String) {
        let cwd = SessionManager.shared.panes[pane]?.cwd
        let request = FilePreviewRequest(reference: .path(path), cwd: cwd, isRemote: pane.isRemote)
        if request.isRemote, Core.shared.canTransfer(pane.host) {
            let draftGeneration = viewModel.composerDraft.generation
            _ = RemoteFileCache.shared.fetch(.path(path), pane: pane, cwd: cwd, progress: { _ in }) { [weak self] result in
                guard let self, !self.isTornDown, self.viewModel.composerDraft.generation == draftGeneration else { return }
                if case .success(let url) = result {
                    self.presentQuickLookURL(url, isTemporary: false)
                }
            }
            return
        }
        if let url = try? request.reference.localFile(cwd: cwd, isRemote: pane.isRemote) {
            presentQuickLookURL(url, isTemporary: false)
        }
    }

    @discardableResult
    func presentQuickLook(
        for media: AgentMediaRef,
        loadOriginalData: (@Sendable () async throws -> AgentMediaLoader.LoadedMedia)? = nil,
        presentURL: ((URL, Bool) -> Void)? = nil
    ) -> Task<Void, Never>? {
        let present: (URL, Bool) -> Void = presentURL ?? { [weak self] url, isTemporary in
            self?.presentQuickLookURL(url, isTemporary: isTemporary)
        }
        if !pane.isRemote, let rawPath = media.filePath {
            let cwd = media.cwdPath ?? SessionManager.shared.panes[pane]?.cwd
            if let local = try? TerminalFileReference.path(rawPath).localFile(cwd: cwd, isRemote: false) {
                present(local, false)
                return nil
            }
        }
        let scope = AgentStreamStore.shared.mediaScope(for: pane, media: media)
        let fetcher = AgentStreamStore.shared.mediaFetcher(for: pane)
        let loader: @Sendable () async throws -> AgentMediaLoader.LoadedMedia = loadOriginalData ?? {
            try await AgentMediaLoader.shared.loadOriginalData(scope: scope, fetcher: fetcher)
        }
        let paneKey = pane
        let draftGeneration = viewModel.composerDraft.generation
        return Task { @MainActor [weak self] in
            guard let self, !self.isTornDown, self.viewModel.composerDraft.generation == draftGeneration else { return }
            do {
                let loaded = try await loader()
                guard !self.isTornDown, self.viewModel.composerDraft.generation == draftGeneration else { return }
                if let tempURL = AgentStreamStore.shared.materializeQLTempFile(
                    for: paneKey,
                    data: loaded.data,
                    mimeType: loaded.mimeType,
                    preferredName: media.displayTitle
                ) {
                    present(tempURL, true)
                }
            } catch {
                guard !self.isTornDown, self.viewModel.composerDraft.generation == draftGeneration else { return }
                self.viewModel.composerDraft.composerBannerError = "Quick Look could not load \(media.displayTitle)."
            }
        }
    }

    private func presentQuickLookURL(_ url: URL, isTemporary: Bool) {
        guard let hostView, let window = hostView.window, let panel = QLPreviewPanel.shared() else { return }
        if let prev = activeTempQLURL, prev != url {
            AgentStreamStore.shared.cleanupQLTempFile(prev, for: pane)
            activeTempQLURL = nil
        }
        if isTemporary {
            activeTempQLURL = url
        }
        hostView.previewURL = url
        window.makeKeyAndOrderFront(nil)
        window.makeFirstResponder(hostView)
        panel.makeKeyAndOrderFront(nil)
        panel.updateController()
        panel.reloadData()
    }

    fileprivate func quickLookDidEnd() {
        hostView?.previewURL = nil
        if let temp = activeTempQLURL {
            activeTempQLURL = nil
            AgentStreamStore.shared.cleanupQLTempFile(temp, for: pane)
        }
    }

    func numberOfPreviewItems(in panel: QLPreviewPanel!) -> Int {
        hostView?.previewURL == nil ? 0 : 1
    }

    func previewPanel(_ panel: QLPreviewPanel!, previewItemAt index: Int) -> (any QLPreviewItem)! {
        hostView?.previewURL as NSURL?
    }

    func teardown() {
        isTornDown = true
        AgentStreamStore.shared.unregisterMountedDraftOwner(viewModel, for: pane)
        AgentStreamStore.shared.unregisterStreamObserver(viewModel, for: pane)
        if QLPreviewPanel.sharedPreviewPanelExists(),
           let panel = QLPreviewPanel.shared(),
           panel.currentController as AnyObject? === hostView {
            hostView?.previewURL = nil
            panel.orderOut(nil)
            panel.updateController()
        }
        if let temp = activeTempQLURL {
            activeTempQLURL = nil
            AgentStreamStore.shared.cleanupQLTempFile(temp, for: pane)
        }
        AgentStreamStore.shared.cleanupQLTempFiles(for: pane)
        composerTextView = nil
    }
}

// MARK: - Main Chat SwiftUI Surface

@MainActor
private func resolvedChatChromeColors() -> ChromeColors {
    let t = SessionManager.shared.config.theme
    return ChromeColors(
        background: t.background,
        foreground: t.foreground,
        cursor: t.cursor,
        palette: t.palette,
        isDark: t.isDark,
        p3: themeColorsAreDisplayP3
    )
}

struct AgentChatPaneView: View {
    let pane: PaneKey
    let store: AgentStreamStore
    @ObservedObject var viewModel: AgentChatPaneViewModel
    let onSwitchToTerminal: @MainActor () -> Void
    let onFocusPane: @MainActor () -> Void
    let onRegisterComposerTextView: @MainActor (NSTextView?) -> Void
    let onQuickLookMedia: @MainActor (AgentMediaRef) -> Void
    let onQuickLookPath: @MainActor (String) -> Void
    let onOpenFileDiff: (@MainActor (String) -> Void)?

    @AppStorage("agentChatWorkspaceEnabled") private var workspace = true
    @State private var inspection: ChatInspection?
    @State private var transcriptSession: String?
    @State private var viewportGeneration = 0
    private var needsInput: Bool {
        paneState.agentStatus == .needsInput || paneState.acpState?.pendingPermissionId != nil ||
            viewModel.permissionState.prompt != nil
    }

    private func resetWorkspace() {
        inspection = nil
        viewportGeneration &+= 1
        viewModel.activeFindMatchIndex = 0
        viewModel.scrollToItemRequest = nil
        viewModel.findMatches = []
    }
    @State private var connected = false
    @State private var isWide = false
    private var showWorkspace: Bool { workspace && paneState.hasAgent }
    private var covered: Bool { showWorkspace && inspection != nil && !isWide }
    @State private var isDragTargeted = false

    private var themeState: AgentChatThemeState { store.themeState }
    private var stream: PaneAgentStream { viewModel.stream }
    private var paneState: AgentPaneLiveState { viewModel.paneState }

    private var chrome: ChromePalette {
        _ = themeState.revision
        return SessionManager.shared.config.chrome
    }

    private var horizontalPad: CGFloat { isWide ? 24 : 16 }

    private var topScrollPadding: CGFloat {
        switch (!showWorkspace && viewModel.showsFloatingTerminalPill, viewModel.isFindVisible) {
        case (true, true):
            return 84
        case (true, false), (false, true):
            return 48
        case (false, false):
            return 18
        }
    }

    var body: some View {
        VStack(spacing: 0) {
            if showWorkspace {
                AgentChatWorkspaceBar(pane: pane, state: paneState, chrome: chrome, connected: connected,
                                      inspection: Binding(
                                        get: { inspection },
                                        set: { inspection = needsInput && !isWide ? nil : $0 }
                                      ), onTerminal: onSwitchToTerminal)
            }
            GeometryReader { paneFrame in
                let width = paneFrame.size.width
                let sidebar: CGFloat = showWorkspace && inspection != nil && isWide ? 318 : 0
                HStack(spacing: 0) {
                    conversation
                        .frame(width: max(0, width - sidebar))
                        .disabled(covered)
                        .accessibilityHidden(covered)
                    if showWorkspace, let inspection {
                        AgentChatInspector(selection: inspection, pane: pane, stream: stream, state: paneState,
                                           chrome: chrome, onQuickLook: onQuickLookPath, onDiff: onOpenFileDiff,
                                           fetchWorkingDiff: viewModel.fetchWorkingDiff,
                                           close: { self.inspection = nil })
                            .frame(width: isWide ? sidebar : width)
                    }
                }
                .frame(width: width, height: paneFrame.size.height, alignment: .trailing)
                .clipped()
            }
        }
        .onAppear { connected = store.isConnected(pane.host) }
        .onChange(of: needsInput) { _, needed in
            if needed { inspection = nil }
        }
        .onReceive(stream.$sessionId) { id in
            guard transcriptSession != id else { return }
            transcriptSession = id
            resetWorkspace()
        }
        .onChange(of: paneState.acpState?.sessionId) { _, _ in resetWorkspace() }
        .onChange(of: paneState.agentName) { _, _ in resetWorkspace() }
        .onReceive(Core.shared.connectionDidChange) { host in
            if host == pane.host { connected = store.isConnected(host) }
        }
        .onChange(of: viewModel.isFindVisible) { _, visible in
            if visible && !isWide { inspection = nil }
        }
        .onChange(of: viewModel.findFocusToken) { _, _ in
            if !isWide { inspection = nil }
        }
        .onGeometryChange(for: Bool.self) { $0.size.width > 840 } action: { wide in
            isWide = wide
            if !wide && needsInput { inspection = nil }
        }
        .background(Color(nsColor: chrome.canvas))
    }

    private var conversation: some View {
        ZStack(alignment: .topTrailing) {
            VStack(spacing: 0) {
                AgentChatTimelineView(
                    pane: pane,
                    store: store,
                    stream: stream,
                    themeState: themeState,
                    paneState: paneState,
                    launcherState: viewModel.launcherState,
                    horizontalPad: horizontalPad,
                    topScrollPadding: topScrollPadding,
                    activeFindMatchID: viewModel.activeFindMatchID,
                    scrollToBottomToken: viewModel.scrollToBottomToken,
                    scrollToItemRequest: viewModel.scrollToItemRequest,
                    onResend: { text in
                        viewModel.beginEditAndResend(text: text)
                    },
                    onForkSession: forkAgentSession,
                    onRewindAndEdit: paneState.acpState.flatMap { acp -> ((UInt64, String) -> Void)? in
                        guard AgentChatAcpPolicy.canOfferRewindAndEdit(isRemote: pane.isRemote, acpState: acp) else {
                            return nil
                        }
                        return { seq, text in
                            guard !pane.isRemote,
                                  let msgId = paneState.acpState?.rewindMessageId(forUserSeq: seq)
                            else {
                                return
                            }
                            let draftState = viewModel.composerDraft
                            let expectedGeneration = draftState.generation
                            let originalText = draftState.draftText
                            let originalAttachmentIDs = draftState.attachments.map(\.id)
                            store.rewindAcpSession(pane: pane, messageId: msgId) { err in
                                if let err {
                                    draftState.composerBannerError = err
                                } else if AgentChatAcpPolicy.shouldApplyRewoundDraft(
                                    expectedGeneration: expectedGeneration,
                                    currentGeneration: draftState.generation,
                                    originalText: originalText,
                                    currentText: draftState.draftText,
                                    originalAttachmentIDs: originalAttachmentIDs,
                                    currentAttachmentIDs: draftState.attachments.map(\.id)
                                ) {
                                    viewModel.beginEditAndResend(text: text)
                                } else {
                                    draftState.appendUnconfirmedPromptRecovery(
                                        prompt: text,
                                        reason: "Rewound session while your draft changed. Load or copy the previous prompt here.",
                                        allowLoadIntoDraft: true
                                    )
                                }
                            }
                        }
                    },
                    onOpenLightbox: { items, index in
                        viewModel.lightboxGallery = AgentLightboxGallery(items: items, index: index)
                    },
                    onQuickLookMedia: onQuickLookMedia,
                    onQuickLookPath: onQuickLookPath,
                    onRunCommandInSplit: runCommandInSiblingSplit,
                    onOpenFileDiff: onOpenFileDiff,
                    onScrollToBottom: {
                        viewModel.scrollToBottomToken &+= 1
                    },
                    onRefreshSearch: {
                        if viewModel.isFindVisible && !viewModel.findQuery.isEmpty {
                            viewModel.updateFindMatches(in: stream.displayItems, navigate: viewModel.findMatches.isEmpty)
                        }
                    },
                    onRefreshLauncherOptions: {
                        Task { @MainActor in
                            await viewModel.launcherState.loadOptions(for: pane.host)
                        }
                    }
                )
                .id(viewportGeneration)

                AgentChatBottomStackView(
                    pane: pane,
                    store: store,
                    viewModel: viewModel,
                    themeState: themeState,
                    paneState: paneState,
                    permissionState: viewModel.permissionState,
                    draftState: viewModel.composerDraft,
                    composerFocusToken: viewModel.composerFocusToken,
                    horizontalPad: horizontalPad,
                    onSwitchToTerminal: onSwitchToTerminal,
                    onFocusPane: onFocusPane,
                    onRequestComposerFocus: {
                        viewModel.composerFocusToken &+= 1
                    },
                    onScrollToBottom: {
                        viewModel.scrollToBottomToken &+= 1
                    },
                    onRegisterComposerTextView: onRegisterComposerTextView,
                    onQuickLookPath: onQuickLookPath
                )
            }

            if !covered {
                AgentChatFloatingControlsView(
                    showTerminal: !showWorkspace,
                    viewModel: viewModel,
                    themeState: themeState,
                    onSwitchToTerminal: onSwitchToTerminal
                )
                .padding(.top, 10)
                .padding(.trailing, 14)
            }
        }
        .background(Color(nsColor: chrome.canvas))
        .overlay {
            RoundedRectangle(cornerRadius: 8, style: .continuous)
                .strokeBorder(
                    isDragTargeted ? Color(nsColor: chrome.accent) : Color.clear,
                    lineWidth: 2
                )
                .padding(4)
                .allowsHitTesting(false)
        }
        .overlay {
            Color(nsColor: chrome.surface)
                .opacity(viewModel.isDimmed ? Double(min(0.35, SessionManager.shared.config.unfocusedSplitDim)) : 0)
                .allowsHitTesting(false)
        }
        .onDrop(of: [.fileURL, .image, .png], isTargeted: $isDragTargeted) { providers in
            handleDropProviders(providers)
        }
        .sheet(item: $viewModel.lightboxGallery) { gallery in
            AgentMacMediaLightboxView(
                pane: pane,
                items: gallery.items,
                initialIndex: gallery.index,
                chrome: chrome,
                store: store,
                onQuickLook: { media in
                    viewModel.lightboxGallery = nil
                    onQuickLookMedia(media)
                },
                onClose: { viewModel.lightboxGallery = nil }
            )
        }
        .onChange(of: viewModel.findQuery) { _, _ in
            viewModel.updateFindMatches(in: stream.displayItems)
        }
    }

    // MARK: Actions

    private func forkAgentSession() {
        guard let tab = SessionManager.shared.tab(for: pane),
              let controller = tab.windowController else { return }
        SessionManager.shared.splitFocused(in: controller, direction: .right, fork: true)
    }

    private func runCommandInSiblingSplit(_ command: String) {
        let trimmed = command.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return }
        let alert = NSAlert()
        alert.messageText = "Run command in a shell split?"
        alert.informativeText = trimmed
        alert.alertStyle = .warning
        alert.addButton(withTitle: "Run")
        alert.addButton(withTitle: "Cancel")
        guard alert.runModal() == .alertFirstButtonReturn else { return }
        guard let tab = SessionManager.shared.tab(for: pane) else { return }
        let sibling = tab.content.paneIds.first { candidate in
            candidate != pane
                && candidate.host == pane.host
                && !tab.content.isChatActive(candidate)
                && SessionManager.shared.panes[candidate]?.agent == nil
                && SessionManager.shared.panes[candidate]?.alive == true
        }
        if let target = sibling {
            tab.content.focus(target)
            Core.shared.paste(target, text: trimmed + "\n")
            return
        }
        let base = SessionManager.shared.gridSize(forPoints: tab.content.bounds.size)
        let size = SessionReconnectPolicy.splitChildGridSize(cols: base.cols, rows: base.rows, direction: .down)
        guard let newPane = SessionManager.shared.createPane(
            cols: size.cols,
            rows: size.rows,
            inheritFrom: pane,
            host: pane.host
        ) else { return }
        tab.content.split(target: pane, newPane: newPane, direction: .down, takeFocus: false)
        SessionManager.shared.scheduleLayoutSave()
        DispatchQueue.main.asyncAfter(deadline: .now() + .milliseconds(250)) {
            MainActor.assumeIsolated {
                Core.shared.paste(newPane, text: trimmed + "\n")
            }
        }
    }

    private func handleDropProviders(_ providers: [NSItemProvider]) -> Bool {
        guard viewModel.paneState.hasAgent else { return false }
        let draft = viewModel.composerDraft
        return ComposerDraftState.handleDropProviders(
            providers,
            for: draft,
            onError: ComposerDraftState.makeErrorReporter(for: draft)
        )
    }
}

// MARK: - Scoped Timeline, Bottom Stack & Floating Controls

private struct AgentChatTimelineView: View {
    let pane: PaneKey
    let store: AgentStreamStore
    @ObservedObject var stream: PaneAgentStream
    let themeState: AgentChatThemeState
    let paneState: AgentPaneLiveState
    let launcherState: AgentLauncherState
    let horizontalPad: CGFloat
    let topScrollPadding: CGFloat
    let activeFindMatchID: String?
    let scrollToBottomToken: Int
    let scrollToItemRequest: (id: String, token: Int)?
    let onResend: (String) -> Void
    let onForkSession: () -> Void
    var onRewindAndEdit: ((UInt64, String) -> Void)? = nil
    let onOpenLightbox: ([AgentMediaRef], Int) -> Void
    let onQuickLookMedia: (AgentMediaRef) -> Void
    let onQuickLookPath: (String) -> Void
    let onRunCommandInSplit: (String) -> Void
    let onOpenFileDiff: ((String) -> Void)?
    let onScrollToBottom: () -> Void
    let onRefreshSearch: () -> Void
    let onRefreshLauncherOptions: () -> Void

    @AppStorage("agentChatWorkspaceEnabled") private var workspace = true
    @State private var expandedActivityGroups: Set<UInt64> = []
    @State private var launcherConnectedEpoch: Int? = nil
    @State private var expandedThinking: Set<UInt64> = []
    @State private var expandedTools: Set<String> = []
    @State private var scrollPin = AgentChatScrollPinPolicy()
    @State private var reading = AgentChatReadingPosition()
    @Namespace private var transcriptSpace

    private var chrome: ChromePalette {
        _ = themeState.revision
        return SessionManager.shared.config.chrome
    }

    private var chromeColors: ChromeColors {
        _ = themeState.revision
        return resolvedChatChromeColors()
    }

    private var typography: AgentChatTypography {
        _ = themeState.revision
        return AgentChatTypography(baseSize: SessionManager.shared.effectiveFontSize)
    }

    var body: some View {
        let currentChrome = chrome
        let currentChromeColors = chromeColors
        let currentTypography = typography
        let gitRoot = paneState.gitRoot
        let cwd = paneState.cwd
        let taskEpoch = launcherConnectedEpoch
        let summaries = store.turnSummaries(
            for: pane,
            stream: stream,
            gitRoot: gitRoot,
            cwd: cwd
        )
        let liveToolState = AgentChatActivityState(stream: stream, pane: paneState)

        ZStack(alignment: .bottom) {
            ScrollViewReader { proxy in
                ScrollView {
                    LazyVStack(alignment: .leading, spacing: 20) {
                        if stream.hasMore {
                            HStack {
                                Spacer()
                                Button {
                                    if stream.earliestSeq != nil {
                                        store.loadOlder(pane, limit: 150)
                                    }
                                } label: {
                                    HStack(spacing: 6) {
                                        if stream.isLoadingOlder {
                                            ProgressView().controlSize(.mini)
                                        } else {
                                            Image(systemName: "arrow.up")
                                                .font(.system(size: 10.5, weight: .semibold))
                                        }
                                        Text(stream.isLoadingOlder ? "Loading earlier turns…" : "Load earlier turns")
                                            .font(.system(size: currentTypography.caption, weight: .medium))
                                    }
                                    .foregroundStyle(Color(nsColor: currentChrome.contentSecondary))
                                    .padding(.horizontal, 12)
                                    .padding(.vertical, 5)
                                    .background(
                                        Capsule().fill(Color(nsColor: currentChrome.surface))
                                    )
                                    .overlay {
                                        Capsule().strokeBorder(Color(nsColor: currentChrome.stroke), lineWidth: 0.5)
                                    }
                                }
                                .buttonStyle(.plain)
                                .disabled(stream.isLoadingOlder)
                                Spacer()
                            }
                            .padding(.top, 6)
                        }

                        if stream.isLoading && stream.displayItems.isEmpty {
                            HStack(spacing: 10) {
                                ProgressView().controlSize(.small)
                                Text("Loading conversation…")
                                    .font(.system(size: currentTypography.emptySubtitle))
                                    .foregroundStyle(Color(nsColor: currentChrome.contentSecondary))
                            }
                            .frame(maxWidth: .infinity, alignment: .center)
                            .padding(.vertical, 48)
                        } else if stream.displayItems.isEmpty {
                            emptyTranscriptState(chrome: currentChrome, typography: currentTypography)
                        } else {
                            ForEach(stream.displayItems) { item in
                                AgentMacTimelineRowView(
                                    pane: pane,
                                    item: item,
                                    stream: stream,
                                    store: store,
                                    paneState: paneState,
                                    turnSummary: summaries[item.id],
                                    isSearchActiveMatch: activeFindMatchID == item.id,
                                    isLiveActivity: liveToolState.groupID == item.id,
                                    cwd: cwd,
                                    gitRoot: gitRoot,
                                    chrome: currentChrome,
                                    chromeColors: currentChromeColors,
                                    typography: currentTypography,
                                    expandedActivityGroups: $expandedActivityGroups,
                                    expandedThinking: $expandedThinking,
                                    expandedTools: $expandedTools,
                                    onResend: onResend,
                                    onForkSession: onForkSession,
                                    onRewindAndEdit: onRewindAndEdit,
                                    onOpenLightbox: onOpenLightbox,
                                    onQuickLookMedia: onQuickLookMedia,
                                    onQuickLookPath: onQuickLookPath,
                                    onRunCommandInSplit: onRunCommandInSplit,
                                    onOpenFileDiff: onOpenFileDiff
                                )
                                .background {
                                    GeometryReader { row in
                                        Color.clear.preference(key: ChatVisibleRows.self, value: [
                                            ChatLocation(item): row.frame(in: .named(transcriptSpace))
                                        ])
                                    }
                                }
                                .environment(\.chatTranscript, ChatTranscriptContext(
                                    reading: reading, space: transcriptSpace, rowID: item.id
                                ))
                                .id(item.id)
                            }
                        }

                        if paneState.hasAgent && !workspace {
                            AgentMacInlinePlanSection(
                                pane: pane,
                                cachedTranscriptPlan: stream.cachedTranscriptPlan,
                                chrome: currentChrome,
                                typography: currentTypography
                            )
                        }

                        if liveToolState.showsWorkingRow {
                            AgentMacLiveWorkingRow(
                                activeToolLabel: liveToolState.tool.activeToolLabel,
                                paneState: paneState,
                                chrome: currentChrome,
                                typography: currentTypography
                            )
                        }

                        Color.clear
                            .frame(height: 4)
                            .id("bottom-anchor")
                    }
                    .frame(maxWidth: 740, alignment: .leading)
                    .padding(.horizontal, horizontalPad)
                    .padding(.top, topScrollPadding)
                    .padding(.bottom, 16)
                    .frame(maxWidth: .infinity)
                    .background(ChatScrollProbe(reading: reading))
                }
                .coordinateSpace(name: transcriptSpace)
                .onDisappear { reading.cancel() }
                .onPreferenceChange(ChatVisibleRows.self) { frames in
                    reading.observe(frames)
                }
                .onReceive(NotificationCenter.default.publisher(for: NSScrollView.willStartLiveScrollNotification)) { event in
                    guard let scroll = event.object as? NSScrollView, scroll === reading.scrollView else { return }
                    reading.beginScrolling()
                }
                .onReceive(NotificationCenter.default.publisher(for: NSScrollView.didEndLiveScrollNotification)) { event in
                    guard let scroll = event.object as? NSScrollView, scroll === reading.scrollView else { return }
                    reading.endScrolling()
                }
                .onReceive(NotificationCenter.default.publisher(for: NSView.boundsDidChangeNotification)) { event in
                    guard let clip = event.object as? NSClipView, let scroll = reading.scrollView,
                          scroll.contentView === clip, !reading.isFollowing, let document = scroll.documentView else { return }
                    let atEnd = document.bounds.maxY - scroll.documentVisibleRect.maxY < 12
                    if atEnd != scrollPin.isPinnedToBottom {
                        if atEnd { scrollPin.bottomAnchorAppeared() }
                        else { scrollPin.bottomAnchorDisappeared() }
                    }
                }
                .onChange(of: stream.earliestSeq) { old, new in
                    guard let old, let new, new < old else { return }
                    if scrollPin.isPinnedToBottom {
                        reading.latest(using: proxy)
                    } else {
                        reading.restore(using: proxy, items: stream.displayItems)
                    }
                }
                .onGeometryChange(for: CGFloat.self) { $0.size.width } action: { width in
                    guard width > 0, !reading.isFollowing else { return }
                    if scrollPin.isPinnedToBottom {
                        reading.latest(using: proxy)
                    } else {
                        reading.restore(using: proxy, items: stream.displayItems)
                    }
                }
                .onChange(of: stream.liveUpdateRevision) { _, _ in
                    if !reading.isFollowing && scrollPin.shouldAutoScrollOnStreamUpdate(isPrepend: false) {
                        reading.latest(using: proxy)
                    }
                }
                // This revision covers live updates and prepended history, even when the row count is unchanged.
                .onChange(of: stream.displayItemsRevision, initial: true) {
                    onRefreshSearch()
                }
                .onChange(of: scrollToBottomToken) { _, _ in
                    scrollPin.userRequestedScrollToBottom()
                    reading.latest(using: proxy, explicit: true)
                }
                .onChange(of: scrollToItemRequest?.token) { _, _ in
                    if let req = scrollToItemRequest, let item = stream.displayItems.first(where: { $0.id == req.id }) {
                        scrollPin.userScrolledToSearchMatch()
                        reading.showMatch(item, using: proxy)
                    }
                }
                .onAppear {
                    if scrollPin.shouldScrollToBottomOnAppear() {
                        reading.latest(using: proxy)
                    }
                    let nextEpoch: Int? = store.isConnected(pane.host) ? store.connectionEpoch(pane.host) : nil
                    if launcherConnectedEpoch != nextEpoch {
                        launcherConnectedEpoch = nextEpoch
                    }
                }
                .onReceive(Core.shared.connectionDidChange) { changedHost in
                    if changedHost == pane.host {
                        let nextEpoch: Int? = store.isConnected(pane.host) ? store.connectionEpoch(pane.host) : nil
                        if launcherConnectedEpoch != nextEpoch {
                            launcherConnectedEpoch = nextEpoch
                        }
                    }
                }
                .task(id: "\(pane.host)/\(paneState.hasAgent)/\(taskEpoch.map(String.init) ?? "offline")") {
                    guard !paneState.hasAgent else { return }
                    let currentEpoch: Int? = store.isConnected(pane.host) ? store.connectionEpoch(pane.host) : nil
                    if taskEpoch != currentEpoch {
                        if launcherConnectedEpoch != currentEpoch {
                            launcherConnectedEpoch = currentEpoch
                        }
                        return
                    }
                    if currentEpoch == nil, launcherState.hasLoadedOnce {
                        return
                    }
                    if !launcherState.hasLoadedOnce || launcherState.loadedConnectionEpoch != currentEpoch {
                        await launcherState.loadOptions(for: pane.host)
                    }
                }

                if !scrollPin.isPinnedToBottom && !stream.displayItems.isEmpty {
                    Button {
                        scrollPin.userRequestedScrollToBottom()
                        onScrollToBottom()
                    } label: {
                        HStack(spacing: 5) {
                            Image(systemName: "arrow.down")
                                .font(.system(size: 10.5, weight: .semibold))
                            Text("Jump to latest")
                                .font(.system(size: 11.5, weight: .medium))
                        }
                        .foregroundStyle(Color(nsColor: currentChrome.contentPrimary))
                        .padding(.horizontal, 11)
                        .padding(.vertical, 5)
                        .fixedSize()
                        .floatingGlassCapsule(
                            tint: Color(nsColor: currentChrome.surfaceRaised).opacity(currentChrome.isDark ? 0.35 : 0.48),
                            fallbackFill: Color(nsColor: currentChrome.surfaceRaised).opacity(0.96),
                            fallbackStroke: Color(nsColor: currentChrome.stroke),
                            fallbackStrokeWidth: 0.5,
                            fallbackShadowColor: Color.black.opacity(currentChrome.isDark ? 0.28 : 0.1),
                            fallbackShadowRadius: 6,
                            fallbackShadowY: 2,
                            interactive: true
                        )
                    }
                    .buttonStyle(.plain)
                    .fixedSize()
                    .keyboardShortcut(.downArrow, modifiers: .command)
                    .padding(.horizontal, 12)
                    .padding(.bottom, 10)
                    .transition(.opacity.combined(with: .move(edge: .bottom)))
                }
            }
        }
    }

    private func emptyTranscriptState(chrome: ChromePalette, typography: AgentChatTypography) -> some View {
        VStack(alignment: .leading, spacing: 8) {
            if !paneState.hasAgent {
                AgentMacNewChatLauncherView(
                    pane: pane,
                    cwd: paneState.cwd,
                    gitRoot: paneState.gitRoot,
                    launcherState: launcherState,
                    chrome: chrome,
                    typography: typography,
                    onRefreshOptions: onRefreshLauncherOptions
                )
            } else if let err = stream.error {
                Text(err)
                    .font(.system(size: typography.notice))
                    .foregroundStyle(Color(nsColor: chrome.danger))
            } else if stream.supportState == .pending {
                HStack(spacing: 8) {
                    ProgressView().controlSize(.small)
                    Text("Waiting for agent session transcript…")
                        .font(.system(size: typography.emptySubtitle))
                        .foregroundStyle(Color(nsColor: chrome.contentSecondary))
                }
            } else {
                Text(paneState.agentName)
                    .font(.system(size: typography.emptyTitle, weight: .semibold))
                    .foregroundStyle(Color(nsColor: chrome.contentPrimary))
                Text("Send a message below to start or continue this session. Press ⇧⌘M anytime to switch back to Terminal.")
                    .font(.system(size: typography.emptySubtitle))
                    .foregroundStyle(Color(nsColor: chrome.contentSecondary))
            }
        }
        .padding(.vertical, 36)
    }
}

private struct AgentMacLiveWorkingRow: View {
    let activeToolLabel: String?
    let paneState: AgentPaneLiveState
    let chrome: ChromePalette
    let typography: AgentChatTypography

    private var headline: String {
        if let active = activeToolLabel, !active.isEmpty {
            return active
        }
        return paneState.statusDetail ?? "Working…"
    }

    var body: some View {
        HStack(spacing: 8) {
            TodoWorkingDots(color: Color(nsColor: chrome.accent))
            Text(headline)
                .font(.system(size: typography.activity, weight: .medium))
                .foregroundStyle(Color(nsColor: chrome.contentSecondary))
                .lineLimit(1)
        }
        .padding(.vertical, 4)
    }
}

/// Concrete uniform row wrapper so `LazyVStack` inside `ForEach(stream.displayItems)` stays on
/// SwiftUI's fast single-view-type identity path instead of diffing a bare heterogeneous `switch`.
private struct AgentMacTimelineRowView: View {
    let pane: PaneKey
    let item: AgentChatDisplayItem
    let stream: PaneAgentStream
    let store: AgentStreamStore
    let paneState: AgentPaneLiveState
    let turnSummary: AgentTurnSummary?
    let isSearchActiveMatch: Bool
    let isLiveActivity: Bool
    let cwd: String?
    let gitRoot: String?
    let chrome: ChromePalette
    let chromeColors: ChromeColors
    let typography: AgentChatTypography
    @Binding var expandedActivityGroups: Set<UInt64>
    @Binding var expandedThinking: Set<UInt64>
    @Binding var expandedTools: Set<String>
    let onResend: (String) -> Void
    let onForkSession: () -> Void
    var onRewindAndEdit: ((UInt64, String) -> Void)? = nil
    let onOpenLightbox: ([AgentMediaRef], Int) -> Void
    let onQuickLookMedia: (AgentMediaRef) -> Void
    let onQuickLookPath: (String) -> Void
    let onRunCommandInSplit: (String) -> Void
    let onOpenFileDiff: ((String) -> Void)?

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            switch item {
            case .user(let seq, let text, _):
                AgentMacUserTurnView(
                    pane: pane,
                    text: text,
                    attachments: resolvedAttachments(forSeq: seq, text: text),
                    chrome: chrome,
                    typography: typography,
                    store: store,
                    isSearchMatch: isSearchActiveMatch,
                    onResend: onResend,
                    onForkSession: onForkSession,
                    onRewindAndEdit: {
                        guard let onRewindAndEdit,
                              AgentChatAcpPolicy.canOfferRewindAndEdit(isRemote: pane.isRemote, acpState: paneState.acpState),
                              let acp = paneState.acpState,
                              acp.rewindMessageId(forUserSeq: seq) != nil
                        else { return nil }
                        return { value in onRewindAndEdit(seq, value) }
                    }(),
                    onOpenLightbox: onOpenLightbox,
                    onQuickLookMedia: onQuickLookMedia
                )
            case .assistant(let seq, let text, _):
                AgentMacAssistantTurnView(
                    pane: pane,
                    text: text,
                    attachments: stream.attachments(forSeq: seq),
                    turnSummary: turnSummary,
                    cwd: cwd,
                    chrome: chrome,
                    chromeColors: chromeColors,
                    typography: typography,
                    store: store,
                    isSearchMatch: isSearchActiveMatch,
                    onOpenLightbox: onOpenLightbox,
                    onQuickLookMedia: onQuickLookMedia,
                    onQuickLookPath: onQuickLookPath,
                    onRunCommandInSplit: onRunCommandInSplit,
                    onOpenFileDiff: onOpenFileDiff
                )
            case .activity(let group):
                AgentMacActivityRailView(
                    pane: pane,
                    group: group,
                    isLive: isLiveActivity,
                    isExpanded: group.expansionKey(in: expandedActivityGroups) != nil,
                    expandedThinking: $expandedThinking,
                    expandedTools: $expandedTools,
                    gitRoot: gitRoot,
                    cwd: cwd,
                    chrome: chrome,
                    typography: typography,
                    onToggleExpand: {
                        withAnimation(.easeInOut(duration: 0.16)) {
                            group.toggleExpansion(in: &expandedActivityGroups)
                        }
                    },
                    onQuickLookPath: onQuickLookPath,
                    onOpenFileDiff: onOpenFileDiff
                )
            case .notice(_, let text, let isError):
                HStack(spacing: 8) {
                    Image(systemName: isError ? "exclamationmark.triangle.fill" : "info.circle")
                        .font(.system(size: typography.activity))
                        .foregroundStyle(Color(nsColor: isError ? chrome.danger : chrome.contentSecondary))
                    Text(text)
                        .font(.system(size: typography.notice))
                        .foregroundStyle(Color(nsColor: isError ? chrome.danger : chrome.contentSecondary))
                }
                .padding(.horizontal, 12)
                .padding(.vertical, 8)
                .background(
                    RoundedRectangle(cornerRadius: 8, style: .continuous)
                        .fill(Color(nsColor: chrome.surface))
                )
                .overlay {
                    RoundedRectangle(cornerRadius: 8, style: .continuous)
                        .strokeBorder(Color(nsColor: chrome.stroke), lineWidth: 0.5)
                }
            case .other(_, let label, let text):
                VStack(alignment: .leading, spacing: 3) {
                    Text(label)
                        .font(.system(size: typography.metadata, weight: .semibold))
                        .foregroundStyle(Color(nsColor: chrome.contentTertiary))
                    if !text.isEmpty {
                        Text(text)
                            .font(.system(size: typography.notice))
                            .foregroundStyle(Color(nsColor: chrome.contentSecondary))
                    }
                }
                .padding(.vertical, 2)
            }
        }
    }

    private func resolvedAttachments(forSeq seq: UInt64, text: String) -> [AgentMediaRef] {
        let wire = stream.attachments(forSeq: seq)
        if !wire.isEmpty { return wire }
        return ImageReferenceExtractor.extract(from: text).map { ref in
            .path(
                id: "v1-\(seq)-\(AgentMediaRef.deterministicDigest(ref.source))",
                path: ref.source,
                cwd: cwd,
                mime: AgentMediaPolicy.mimeType(forPathOrURL: ref.source),
                alt: ref.alt
            )
        }
    }
}

private struct AgentChatBottomStackView: View {
    let pane: PaneKey
    let store: AgentStreamStore
    let viewModel: AgentChatPaneViewModel
    let themeState: AgentChatThemeState
    let paneState: AgentPaneLiveState
    let permissionState: AgentPanePermissionState
    let draftState: ComposerDraftState
    let composerFocusToken: Int
    let horizontalPad: CGFloat
    let onSwitchToTerminal: @MainActor () -> Void
    let onFocusPane: @MainActor () -> Void
    let onRequestComposerFocus: @MainActor () -> Void
    let onScrollToBottom: @MainActor () -> Void
    let onRegisterComposerTextView: @MainActor (NSTextView?) -> Void
    let onQuickLookPath: @MainActor (String) -> Void

    @State private var permissionDockState = InlinePermissionDock.DockState()
    @State private var tailLines: String? = nil
    @State private var loadingTail = false
    @State private var submittingOptionKey: String? = nil
    @State private var isHostConnected: Bool = true
    @State private var hostConnectionEpoch: Int? = nil

    private var chrome: ChromePalette {
        _ = themeState.revision
        return SessionManager.shared.config.chrome
    }

    private var typography: AgentChatTypography {
        _ = themeState.revision
        return AgentChatTypography(baseSize: SessionManager.shared.effectiveFontSize)
    }

    private var chatChromeColors: ChromeColors {
        _ = themeState.revision
        return resolvedChatChromeColors()
    }

    @AppStorage("agentChatWorkspaceEnabled") private var workspace = true

    private var awaitingInput: Bool {
        permissionState.prompt != nil || paneState.acpState?.pendingPermissionId != nil || paneState.isNeedsUnstructuredInput
    }

    private var needsInputTaskKey: String {
        "\(pane)/\(paneState.isNeedsUnstructuredInput)/\(paneState.statusDetail ?? "")"
    }

    var body: some View {
        let currentChrome = chrome
        let currentTypography = typography

        VStack(spacing: 8) {
            if let acp = paneState.acpState, let id = acp.pendingPermissionId {
                let prompt = permissionState.prompt.flatMap { $0.id == id ? $0 : nil }
                let title = prompt?.title.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
                AgentMacAcpPermissionDock(
                    title: title.isEmpty ? (acp.pendingPermissionTitle ?? "Permission Required") : title,
                    request: AgentChatAcpPolicy.resolvedPermissionRequest(
                        promptRequest: prompt?.verbatimRequest, acpRequest: acp.pendingPermissionRequest
                    ),
                    options: acp.permissionOptions,
                    chrome: currentChrome,
                    typography: currentTypography,
                    onSelect: { answer(acp, prompt: prompt, option: $0) },
                    onCancel: { answer(acp, prompt: prompt, option: nil) }
                )
                .disabled(!isHostConnected || acp.sessionId == nil || submittingPermission != nil ||
                          permissionState.prompt != prompt)
            } else if let prompt = permissionState.prompt {
                InlinePermissionDock(
                    prompt: prompt,
                    agentName: paneState.agentName,
                    agentStatus: paneState.agentStatus,
                    supportsPermissionActions: permissionState.supportsPermissionActions,
                    supportsInterrupt: permissionState.supportsInterrupt,
                    showWorkingInterruptPill: false,
                    isSubmitting: permissionState.isSubmitting,
                    isInterrupting: permissionState.isInterrupting,
                    errorMessage: permissionState.errorMessage,
                    chrome: chatChromeColors,
                    dockState: $permissionDockState,
                    onAction: { action in
                        guard permissionState.prompt == prompt else { return }
                        permissionState.answerPermission(promptId: prompt.id, action: action)
                    },
                    onInterrupt: {
                        permissionState.interruptAgent()
                    },
                    onDismissError: {
                        permissionState.clearError()
                    },
                    onFocusRequested: { wantsFocus in
                        if !wantsFocus {
                            onRequestComposerFocus()
                        }
                    }
                )
            } else if paneState.isNeedsUnstructuredInput {
                AgentMacNeedsInputCard(
                    pane: pane,
                    agentName: paneState.agentName,
                    tailLines: tailLines,
                    loading: loadingTail,
                    submittingOptionKey: submittingOptionKey,
                    chrome: currentChrome,
                    typography: currentTypography,
                    onSelectOption: { key in
                        submittingOptionKey = key
                        store.sendOptionKey(pane: pane, key: key)
                    }
                )
            }

            AgentMacComposerBannerErrorView(
                draftState: draftState,
                chrome: currentChrome,
                typography: currentTypography
            )

            if let count = paneState.acpState?.queueCount, count > 0 {
                Label("\(count) queued with agent", systemImage: "clock")
                    .font(.system(size: typography.caption))
                    .foregroundStyle(Color(nsColor: currentChrome.contentSecondary))
            }

            composer
                .frame(height: workspace && awaitingInput ? 0 : nil)
                .clipped()
                .disabled(awaitingInput)
                .accessibilityHidden(workspace && awaitingInput)
        }
        .frame(maxWidth: 740)
        .padding(.horizontal, horizontalPad)
        .padding(.top, 6)
        .padding(.bottom, 12)
        .frame(maxWidth: .infinity)
        .onAppear {
            isHostConnected = store.isConnected(pane.host)
            hostConnectionEpoch = isHostConnected ? store.connectionEpoch(pane.host) : nil
        }
        .onChange(of: pane) { prevPane, nextPane in
            isHostConnected = store.isConnected(nextPane.host)
            hostConnectionEpoch = isHostConnected ? store.connectionEpoch(nextPane.host) : nil
            if prevPane != nextPane {
                viewModel.launcherState.explicitLocalRepositoryPath = nil
            }
        }
        .onReceive(Core.shared.connectionDidChange) { changedHost in
            if changedHost == pane.host {
                isHostConnected = store.isConnected(pane.host)
                hostConnectionEpoch = isHostConnected ? store.connectionEpoch(pane.host) : nil
            }
        }
        .onChange(of: paneState.paneInfoRevision) { _, _ in
            isHostConnected = store.isConnected(pane.host)
            hostConnectionEpoch = isHostConnected ? store.connectionEpoch(pane.host) : nil
            permissionState.refresh(info: SessionManager.shared.panes[pane])
        }
        .task(id: needsInputTaskKey) {
            submittingOptionKey = nil
            guard paneState.isNeedsUnstructuredInput else {
                loadingTail = false
                tailLines = nil
                return
            }
            loadingTail = true
            store.captureTail(pane: pane, lines: 40) { text in
                loadingTail = false
                tailLines = text
            }
            try? await Task.sleep(for: .milliseconds(650))
            guard !Task.isCancelled, paneState.isNeedsUnstructuredInput else { return }
            store.captureTail(pane: pane, lines: 40) { text in
                tailLines = text
            }
        }
    }

    @State private var submittingPermission: UInt64?

    private func answer(_ expected: AcpSessionState, prompt: PermissionPrompt?, option: String?) {
        guard isHostConnected, let id = expected.pendingPermissionId, submittingPermission == nil,
              permissionState.prompt == prompt,
              let current = store.acpState(for: pane),
              current.matchesSession(expected), current.pendingPermissionId == id,
              current.pendingPermissionTitle == expected.pendingPermissionTitle,
              current.pendingPermissionRequest == expected.pendingPermissionRequest,
              current.permissionOptions == expected.permissionOptions else { return }
        submittingPermission = id
        draftState.composerBannerError = nil
        store.answerAcpPermission(pane: pane, promptId: id, optionId: option, cancelled: option == nil) { error in
            submittingPermission = nil
            guard store.acpState(for: pane)?.matchesSession(expected) == true else { return }
            if let error { draftState.composerBannerError = error }
        }
    }

    private var composer: some View {
        VStack(spacing: 0) {
            let _ = paneState.paneInfoRevision
            let _ = paneState.isEditingQueuedPrompt
            let hasTray = !paneState.promptQueue.isEmpty || paneState.promptQueue.unconfirmedDeliveryMessage != nil
            let canSendNow = isHostConnected
                && permissionState.prompt == nil
                && store.canSendQueuedPromptNow(for: pane)
            let canResume = isHostConnected && store.canResumeQueue(for: pane)
            let canUseWorktree = viewModel.launcherState.canUseWorktree(for: pane, gitRoot: paneState.gitRoot)
            let hasCurrentEpochOptions = viewModel.launcherState.hasOptionsForCurrentEpoch(hostConnectionEpoch)

            if hasTray {
                AgentMacQueueTrayView(
                    queue: paneState.promptQueue,
                    isHostConnected: isHostConnected,
                    canSendNow: canSendNow,
                    canResume: canResume,
                    chrome: chrome,
                    typography: typography,
                    onPause: {
                        store.pauseQueue(for: pane, reason: .user)
                    },
                    onResume: {
                        guard store.canResumeQueue(for: pane) else { return }
                        store.resumeQueue(for: pane)
                    },
                    onClear: {
                        store.clearQueuedPrompts(for: pane)
                    },
                    onDismissUnconfirmed: {
                        store.dismissUnconfirmedDeliveryNotice(for: pane)
                    },
                    onSendNow: { id in
                        guard canSendNow, store.canSendQueuedPromptNow(for: pane) else { return }
                        let generation = draftState.generation
                        store.sendQueuedPromptNow(pane: pane, id: id) { result in
                            guard draftState.generation == generation else { return }
                            if case .failure(let err) = result {
                                draftState.composerBannerError = err.message
                            }
                        }
                    },
                    onSaveEdit: { id, newText in
                        let saved = store.updateQueuedPrompt(id: id, text: newText, for: pane)
                        if !saved {
                            draftState.composerBannerError = "Queued prompt cannot be empty."
                        }
                        return saved
                    },
                    onEditingChanged: { isEditing in
                        store.setEditingQueuedPrompt(isEditing, for: pane)
                    },
                    onMove: { id, direction in
                        store.moveQueuedPrompt(id: id, direction: direction, for: pane)
                    },
                    onRemove: { id in
                        store.removeQueuedPrompt(id: id, for: pane)
                    }
                )
            }

            AgentMacComposerView(
                pane: pane,
                agentName: paneState.agentName,
                isAgentAvailable: paneState.hasAgent,
                isWorking: paneState.isWorking,
                isSending: paneState.isSending || draftState.sendingAcp,
                blocked: !isHostConnected || awaitingInput,
                supportsStop: paneState.acpState == nil ? paneState.isWorking :
                    AgentChatWorkspacePolicy.secondaryDelivery(acp: paneState.acpState) != nil,
                acpState: paneState.acpState,
                hasQueuedTrayDocked: hasTray,
                canUseWorktree: canUseWorktree,
                hasCurrentEpochOptions: hasCurrentEpochOptions,
                launcherState: viewModel.launcherState,
                chrome: chrome,
                chromeColors: chatChromeColors,
                typography: typography,
                store: store,
                draftState: draftState,
                focusToken: composerFocusToken,
                onRegisterTextView: onRegisterComposerTextView,
                onFocusPane: onFocusPane,
                onError: ComposerDraftState.makeErrorReporter(for: draftState),
                onSend: handleSendOrQueue,
                onSecondary: { expected, lane in
                    guard let current = paneState.acpState, current.matchesSession(expected),
                          current.turnId == expected.turnId,
                          AgentChatWorkspacePolicy.secondaryDelivery(acp: current) == lane else { return }
                    viewModel.submitAcpDraft(delivery: .interrupt, store: store, onScrollToBottom: onScrollToBottom)
                },
                onInterrupt: { [expected = paneState.acpState] in
                    guard !awaitingInput, isHostConnected else { return }
                    let generation = draftState.generation
                    if let expected {
                        guard let current = paneState.acpState, current.matchesSession(expected),
                              AgentChatWorkspacePolicy.secondaryDelivery(acp: current) != nil else { return }
                        store.cancelAcpTurn(pane: pane) { err in
                            guard draftState.generation == generation else { return }
                            if let err { draftState.composerBannerError = err }
                        }
                    } else {
                        guard paneState.acpState == nil, paneState.isWorking else { return }
                        store.interruptAgent(pane: pane) { err in
                            guard draftState.generation == generation else { return }
                            if let err { draftState.composerBannerError = err }
                        }
                    }
                },
                onQuickSlashCommand: { cmd in
                    if AgentChatQuickCommandPolicy.apply(
                        command: cmd,
                        to: draftState,
                        confirmReplace: {
                            let alert = NSAlert()
                            alert.messageText = "Replace current draft with \(cmd)?"
                            alert.informativeText = "Your unsent text and attached images will be replaced."
                            alert.alertStyle = .warning
                            alert.addButton(withTitle: "Replace")
                            alert.addButton(withTitle: "Cancel")
                            return alert.runModal() == .alertFirstButtonReturn
                        }
                    ) {
                        onRequestComposerFocus()
                    }
                },
                onQuickLookAttachment: { att in
                    if let url = att.localURL {
                        onQuickLookPath(url.path)
                    } else if let data = att.imageData,
                              let temp = store.materializeQLTempFile(for: pane, data: data, mimeType: att.mimeType, preferredName: att.filename) {
                        onQuickLookPath(temp.path)
                    }
                }
            )
        }
    }

    private func handleSendOrQueue() {
        if paneState.hasAgent {
            viewModel.submitDraftIfAllowed(store: store, onScrollToBottom: onScrollToBottom)
        } else {
            viewModel.launchAgentFromDraft()
        }
    }
}

private struct AgentMacComposerBannerErrorView: View {
    let draftState: ComposerDraftState
    let chrome: ChromePalette
    let typography: AgentChatTypography

    @State private var showsRecoveryPopover = false

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            if !draftState.unconfirmedPromptRecoveries.isEmpty {
                let count = draftState.unconfirmedPromptRecoveries.count
                let latest = draftState.unconfirmedPromptRecoveries.last
                HStack(spacing: 8) {
                    Image(systemName: "questionmark.circle.fill")
                        .font(.system(size: typography.metadata))
                        .foregroundStyle(Color(nsColor: chrome.warning))
                    Text(count == 1
                        ? "Delivery of \"\(latest?.prompt.prefix(40) ?? "")\" was not confirmed."
                        : "\(count) saved prompts. Check before resending.")
                        .font(.system(size: typography.caption))
                        .foregroundStyle(Color(nsColor: chrome.contentPrimary))
                        .lineLimit(1)
                        .truncationMode(.tail)
                    Spacer()
                    Button(count == 1 ? "Recover" : "Review (\(count))") {
                        showsRecoveryPopover = true
                    }
                    .font(.system(size: typography.caption, weight: .semibold))
                    .foregroundStyle(Color(nsColor: chrome.accent))
                    .buttonStyle(.plain)
                    .popover(isPresented: $showsRecoveryPopover, arrowEdge: .top) {
                        recoveryPopoverContent
                    }
                }
                .padding(.horizontal, 10)
                .padding(.vertical, 6)
                .background(
                    RoundedRectangle(cornerRadius: 8, style: .continuous)
                        .fill(Color(nsColor: chrome.surfaceRaised))
                )
                .overlay {
                    RoundedRectangle(cornerRadius: 8, style: .continuous)
                        .strokeBorder(Color(nsColor: chrome.warning).opacity(0.45), lineWidth: 0.75)
                }
            }

            if let limit = draftState.recoveryLimitMessage {
                Text(limit)
                    .font(.system(size: typography.caption))
                    .foregroundStyle(Color(nsColor: chrome.warning))
                    .fixedSize(horizontal: false, vertical: true)
            }
            if let err = draftState.composerBannerError {
                HStack(spacing: 8) {
                    Image(systemName: "exclamationmark.triangle.fill")
                        .font(.system(size: typography.metadata))
                        .foregroundStyle(Color(nsColor: chrome.warning))
                    Text(err)
                        .font(.system(size: typography.caption))
                        .foregroundStyle(Color(nsColor: chrome.contentPrimary))
                        .lineLimit(2)
                    Spacer()
                    Button {
                        draftState.composerBannerError = nil
                    } label: {
                        Image(systemName: "xmark")
                            .font(.system(size: typography.scaled(10), weight: .medium))
                            .foregroundStyle(Color(nsColor: chrome.contentTertiary))
                    }
                    .buttonStyle(.plain)
                }
                .padding(.horizontal, 10)
                .padding(.vertical, 6)
                .background(
                    RoundedRectangle(cornerRadius: 8, style: .continuous)
                        .fill(Color(nsColor: chrome.surfaceRaised))
                )
                .overlay {
                    RoundedRectangle(cornerRadius: 8, style: .continuous)
                        .strokeBorder(Color(nsColor: chrome.stroke), lineWidth: 0.5)
                }
            }
        }
        .onChange(of: draftState.unconfirmedPromptRecoveries.isEmpty) { _, isEmpty in
            if isEmpty {
                showsRecoveryPopover = false
            }
        }
    }

    private var recoveryPopoverContent: some View {
        VStack(alignment: .leading, spacing: 8) {
            HStack {
                Text("Saved Prompts")
                    .font(.system(size: typography.metadata, weight: .semibold))
                    .foregroundStyle(Color(nsColor: chrome.contentPrimary))
                Spacer()
                Text("\(draftState.unconfirmedPromptRecoveries.count)")
                    .font(.system(size: typography.scaled(10.5), weight: .medium).monospacedDigit())
                    .foregroundStyle(Color(nsColor: chrome.contentTertiary))
            }
            Text("Check the transcript before resending to avoid running the same turn twice.")
                .font(.system(size: typography.scaled(11)))
                .foregroundStyle(Color(nsColor: chrome.contentSecondary))

            ScrollView {
                LazyVStack(alignment: .leading, spacing: 8) {
                    ForEach(draftState.unconfirmedPromptRecoveries) { recovery in
                        VStack(alignment: .leading, spacing: 6) {
                            HStack(alignment: .top, spacing: 8) {
                                Text(recovery.prompt)
                                    .font(.system(size: typography.caption))
                                    .foregroundStyle(Color(nsColor: chrome.contentPrimary))
                                    .lineLimit(3)
                                    .frame(maxWidth: .infinity, alignment: .leading)
                                Button {
                                    draftState.removeUnconfirmedPromptRecovery(id: recovery.id)
                                    if draftState.unconfirmedPromptRecoveries.isEmpty {
                                        showsRecoveryPopover = false
                                    }
                                } label: {
                                    Image(systemName: "xmark")
                                        .font(.system(size: typography.scaled(10), weight: .medium))
                                        .foregroundStyle(Color(nsColor: chrome.contentTertiary))
                                }
                                .buttonStyle(.plain)
                                .accessibilityLabel("Dismiss unconfirmed prompt notice")
                            }
                            Text(recovery.reason)
                                .font(.system(size: typography.scaled(10.5)))
                                .foregroundStyle(Color(nsColor: chrome.contentTertiary))
                                .lineLimit(2)
                            HStack(spacing: 12) {
                                Button("Copy prompt") {
                                    let pb = NSPasteboard.general
                                    pb.clearContents()
                                    pb.setString(recovery.prompt, forType: .string)
                                }
                                .font(.system(size: typography.caption, weight: .semibold))
                                .foregroundStyle(Color(nsColor: chrome.accent))
                                .buttonStyle(.plain)

                                if recovery.allowLoadIntoDraft {
                                    Button("Load into composer") {
                                        draftState.loadUnconfirmedPromptRecovery(id: recovery.id)
                                        if draftState.unconfirmedPromptRecoveries.isEmpty {
                                            showsRecoveryPopover = false
                                        }
                                    }
                                    .font(.system(size: typography.caption, weight: .medium))
                                    .foregroundStyle(Color(nsColor: chrome.contentSecondary))
                                    .buttonStyle(.plain)
                                }
                            }
                        }
                        .padding(8)
                        .background(
                            RoundedRectangle(cornerRadius: 8, style: .continuous)
                                .fill(Color(nsColor: chrome.surfaceRaised))
                        )
                        .overlay {
                            RoundedRectangle(cornerRadius: 8, style: .continuous)
                                .strokeBorder(Color(nsColor: chrome.stroke), lineWidth: 0.5)
                        }
                    }
                }
            }
            .frame(maxHeight: 240)
        }
        .padding(12)
        .frame(width: 360)
    }
}

private struct AgentChatFloatingControlsView: View {
    let showTerminal: Bool
    @ObservedObject var viewModel: AgentChatPaneViewModel
    let themeState: AgentChatThemeState
    let onSwitchToTerminal: @MainActor () -> Void

    private var chrome: ChromePalette {
        _ = themeState.revision
        return SessionManager.shared.config.chrome
    }

    var body: some View {
        let currentChrome = chrome
        if #available(macOS 26, *) {
            GlassEffectContainer(spacing: 8) {
                controlsContent(chrome: currentChrome)
            }
        } else {
            controlsContent(chrome: currentChrome)
        }
    }

    private func controlsContent(chrome: ChromePalette) -> some View {
        VStack(alignment: .trailing, spacing: 8) {
            if showTerminal && viewModel.showsFloatingTerminalPill {
                Button(action: onSwitchToTerminal) {
                    HStack(spacing: 5) {
                        Image(systemName: "terminal")
                            .font(.system(size: 11, weight: .medium))
                        Text("Terminal")
                            .font(.system(size: 11.5, weight: .medium))
                    }
                    .foregroundStyle(Color(nsColor: chrome.contentPrimary))
                    .padding(.horizontal, 10)
                    .padding(.vertical, 5)
                    .fixedSize()
                    .floatingGlassCapsule(
                        tint: Color(nsColor: chrome.surfaceRaised).opacity(chrome.isDark ? 0.35 : 0.48),
                        fallbackFill: Color(nsColor: chrome.surfaceRaised).opacity(0.94),
                        fallbackStroke: Color(nsColor: chrome.stroke),
                        fallbackStrokeWidth: 0.5,
                        fallbackShadowColor: Color.black.opacity(chrome.isDark ? 0.25 : 0.08),
                        fallbackShadowRadius: 6,
                        fallbackShadowY: 2,
                        interactive: true
                    )
                }
                .buttonStyle(.plain)
                .fixedSize()
                .help("Return to Terminal (⇧⌘M)")
            }

            if viewModel.isFindVisible {
                AgentMacFindBar(
                    query: $viewModel.findQuery,
                    matchCount: viewModel.findMatches.count,
                    activeIndex: viewModel.activeFindMatchIndex,
                    focusToken: viewModel.findFocusToken,
                    chrome: chrome,
                    onNext: { viewModel.stepFind(forward: true) },
                    onPrevious: { viewModel.stepFind(forward: false) },
                    onClose: {
                        viewModel.isFindVisible = false
                        viewModel.findQuery = ""
                        viewModel.findMatches = []
                        viewModel.composerFocusToken &+= 1
                    }
                )
            }
        }
    }
}

// MARK: - User Turn View

private struct AgentMacUserTurnView: View {
    @AppStorage("agentChatWorkspaceEnabled") private var workspace = true
    let pane: PaneKey
    let text: String
    let attachments: [AgentMediaRef]
    let chrome: ChromePalette
    let typography: AgentChatTypography
    let store: AgentStreamStore
    let isSearchMatch: Bool
    let onResend: (String) -> Void
    let onForkSession: () -> Void
    var onRewindAndEdit: ((String) -> Void)? = nil
    let onOpenLightbox: ([AgentMediaRef], Int) -> Void
    let onQuickLookMedia: (AgentMediaRef) -> Void

    @State private var isHovered = false
    @State private var isExpanded = false

    private var cleanedText: String {
        guard !attachments.isEmpty else { return text }
        let attachmentNames = Set(attachments.compactMap { ref -> String? in
            guard let p = ref.filePath else { return nil }
            return (p as NSString).lastPathComponent.lowercased()
        })
        let lines = text.replacingOccurrences(of: "\r\n", with: "\n")
            .split(separator: "\n", omittingEmptySubsequences: false)
        let kept = lines.filter { lineSub in
            let trimmed = lineSub.trimmingCharacters(in: .whitespacesAndNewlines)
            if trimmed.lowercased().hasPrefix("[image:") && trimmed.hasSuffix("]") {
                return false
            }
            if let local = ImageReferenceExtractor.normalizedLocalPath(trimmed),
               attachmentNames.contains((local as NSString).lastPathComponent.lowercased()) {
                return false
            }
            return true
        }
        return kept.joined(separator: "\n").trimmingCharacters(in: .whitespacesAndNewlines)
    }

    private var isCollapsible: Bool {
        AgentUserPasteCollapsePolicy.shouldCollapse(cleanedText)
    }

    private var totalLines: Int {
        AgentUserPasteCollapsePolicy.lineCount(cleanedText)
    }

    var body: some View {
        ZStack(alignment: .topTrailing) {
            VStack(alignment: .leading, spacing: 8) {
                if !attachments.isEmpty {
                    AgentMacMediaGrid(
                        pane: pane,
                        items: attachments,
                        chrome: chrome,
                        store: store,
                        onOpenLightbox: onOpenLightbox,
                        onQuickLook: onQuickLookMedia
                    )
                }

                if !cleanedText.isEmpty {
                    Text(cleanedText)
                        .font(.system(size: typography.body))
                        .foregroundStyle(Color(nsColor: chrome.contentPrimary))
                        .textSelection(.enabled)
                        .lineLimit(isCollapsible && !isExpanded ? AgentUserPasteCollapsePolicy.previewLines : nil)
                        .frame(maxWidth: workspace ? nil : .infinity, alignment: .leading)

                    if isCollapsible {
                        Button {
                            withAnimation(.easeInOut(duration: 0.16)) {
                                isExpanded.toggle()
                            }
                        } label: {
                            HStack(spacing: 4) {
                                Image(systemName: isExpanded ? "chevron.up" : "chevron.down")
                                    .font(.system(size: typography.scaled(9.5), weight: .semibold))
                                Text(isExpanded ? "Show less" : "Show all \(totalLines) lines")
                                    .font(.system(size: typography.caption, weight: .medium))
                            }
                            .foregroundStyle(Color(nsColor: chrome.accent))
                        }
                        .buttonStyle(.plain)
                    }
                }
            }
            .padding(.horizontal, 14)
            .padding(.vertical, 11)
            .background(
                ZStack {
                    RoundedRectangle(cornerRadius: 14, style: .continuous)
                        .fill(Color(nsColor: chrome.surfaceRaised))
                    RoundedRectangle(cornerRadius: 14, style: .continuous)
                        .fill(Color(nsColor: chrome.accent).opacity(chrome.isDark ? 0.08 : 0.055))
                }
            )
            .overlay {
                RoundedRectangle(cornerRadius: 14, style: .continuous)
                    .strokeBorder(
                        isSearchMatch ? Color(nsColor: chrome.accent) : Color(nsColor: chrome.stroke),
                        lineWidth: isSearchMatch ? 1.5 : 0.5
                    )
            }

            if isHovered {
                HStack(spacing: 2) {
                    hoverActionButton(symbol: "doc.on.doc", help: "Copy Prompt") {
                        PasteboardCache.shared.writeString(text)
                    }
                    hoverActionButton(symbol: "arrow.uturn.up", help: "Edit & Resend") {
                        onResend(text)
                    }
                    if let onRewindAndEdit {
                        hoverActionButton(symbol: "clock.arrow.circlepath", help: "Rewind & Edit") {
                            onRewindAndEdit(text)
                        }
                    }
                    hoverActionButton(symbol: "arrow.triangle.branch", help: "Fork Session From Here", action: onForkSession)
                }
                .padding(.horizontal, 4)
                .padding(.vertical, 3)
                .background(
                    RoundedRectangle(cornerRadius: 7, style: .continuous)
                        .fill(Color(nsColor: chrome.surfaceRaised))
                )
                .overlay {
                    RoundedRectangle(cornerRadius: 7, style: .continuous)
                        .strokeBorder(Color(nsColor: chrome.stroke), lineWidth: 0.5)
                }
                .shadow(color: Color.black.opacity(chrome.isDark ? 0.25 : 0.08), radius: 4, y: 1)
                .offset(x: -8, y: -10)
            }
        }
        .onHover { isHovered = $0 }
        .frame(maxWidth: .infinity, alignment: .trailing)
        .padding(.leading, workspace ? 34 : 0)
        .contextMenu {
            Button("Copy Prompt") {
                PasteboardCache.shared.writeString(text)
            }
            if let firstPath = attachments.compactMap(\.filePath).first {
                Button("Copy Image Path") {
                    PasteboardCache.shared.writeString(firstPath)
                }
            }
            Button("Edit & Resend") {
                onResend(text)
            }
            if let onRewindAndEdit {
                Button("Rewind & Edit") {
                    onRewindAndEdit(text)
                }
            }
            Button("Fork Session From Here", action: onForkSession)
        }
    }

    private func hoverActionButton(symbol: String, help: String, action: @escaping () -> Void) -> some View {
        Button(action: action) {
            Image(systemName: symbol)
                .font(.system(size: 11, weight: .medium))
                .foregroundStyle(Color(nsColor: chrome.contentSecondary))
                .frame(width: 24, height: 22)
                .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .help(help)
    }
}

// MARK: - Assistant Turn View & SelectableProseTextView

private struct AgentMacAssistantTurnView: View {
    @Environment(\.chatTranscript) private var transcript

    @ViewBuilder
    private func blockFrame(_ segment: String) -> some View {
        if let transcript {
            GeometryReader { block in
                Color.clear.preference(key: ChatVisibleRows.self, value: [
                    .block(row: transcript.rowID, segment: segment): block.frame(in: .named(transcript.space))
                ])
            }
        }
    }

    let pane: PaneKey
    let text: String
    let attachments: [AgentMediaRef]
    let turnSummary: AgentTurnSummary?
    let cwd: String?
    let chrome: ChromePalette
    let chromeColors: ChromeColors
    let typography: AgentChatTypography
    let store: AgentStreamStore
    let isSearchMatch: Bool
    let onOpenLightbox: ([AgentMediaRef], Int) -> Void
    let onQuickLookMedia: (AgentMediaRef) -> Void
    let onQuickLookPath: (String) -> Void
    let onRunCommandInSplit: (String) -> Void
    let onOpenFileDiff: ((String) -> Void)?

    @State private var showFilesPopover = false

    private func resolvedMediaRef(alt: String, source: String) -> AgentMediaRef {
        if let matched = AgentMediaRef.matchingAttachment(forMarkdownSource: source, in: attachments) {
            return matched
        }
        return .path(
            id: "md-\(AgentMediaRef.deterministicDigest(source))",
            path: source,
            cwd: cwd ?? SessionManager.shared.panes[pane]?.cwd,
            mime: AgentMediaPolicy.mimeType(forPathOrURL: source),
            alt: alt.isEmpty ? nil : alt
        )
    }

    var body: some View {
        let parsed = AgentAssistantMarkdownCache.shared.parsedTurn(for: text)
        let extra = attachments.isEmpty
            ? []
            : AgentMediaRef.unmatchedAttachments(notReferencedIn: parsed.imageSources, from: attachments)

        VStack(alignment: .leading, spacing: 8) {
            ForEach(parsed.segments) { seg in
                switch seg {
                case .proseRun(let segment, let blocks):
                    SelectableProseTextView(
                        segmentID: segment,
                        pane: pane,
                        blocks: blocks,
                        chrome: chrome,
                        typography: typography,
                        onQuickLookPath: onQuickLookPath,
                        onOpenFileDiff: onOpenFileDiff
                    )
                case .code(_, let language, let body):
                    AgentMacCodeBlockCard(
                        language: language,
                        body: body,
                        chrome: chrome,
                        chromeColors: chromeColors,
                        typography: typography,
                        onRunInSplit: onRunCommandInSplit
                    )
                    .background { blockFrame(seg.id) }
                case .table(_, let headers, let alignments, let rows):
                    AgentMacTableCard(
                        headers: headers,
                        alignments: alignments,
                        rows: rows,
                        chrome: chrome,
                        typography: typography
                    )
                    .background { blockFrame(seg.id) }
                case .image(_, let alt, let source):
                    let ref = resolvedMediaRef(alt: alt, source: source)
                    AgentMacMediaGrid(
                        pane: pane,
                        items: [ref],
                        chrome: chrome,
                        store: store,
                        onOpenLightbox: { _, _ in
                            let gallery = attachments.isEmpty ? [ref] : attachments
                            let idx = gallery.firstIndex(where: { $0.id == ref.id }) ?? 0
                            onOpenLightbox(gallery, idx)
                        },
                        onQuickLook: onQuickLookMedia
                    )
                case .rule:
                    Rectangle()
                        .fill(Color(nsColor: chrome.stroke))
                        .frame(height: 0.5)
                        .padding(.vertical, 4)
                }
            }

            if !extra.isEmpty {
                AgentMacMediaGrid(
                    pane: pane,
                    items: extra,
                    chrome: chrome,
                    store: store,
                    onOpenLightbox: { _, idx in
                        let gallery = attachments.isEmpty ? extra : attachments
                        let tapped = extra[idx]
                        let mappedIdx = gallery.firstIndex(where: { $0.id == tapped.id }) ?? idx
                        onOpenLightbox(gallery, mappedIdx)
                    },
                    onQuickLook: onQuickLookMedia
                )
            }

            if let summary = turnSummary, summary.hasContent {
                turnSummaryFooter(summary)
            }
        }
        .padding(.vertical, 2)
        .overlay {
            RoundedRectangle(cornerRadius: 8, style: .continuous)
                .strokeBorder(isSearchMatch ? Color(nsColor: chrome.accent) : Color.clear, lineWidth: 1.5)
                .padding(-6)
        }
    }

    private func turnSummaryFooter(_ summary: AgentTurnSummary) -> some View {
        HStack(spacing: 6) {
            if summary.editedFiles.isEmpty {
                Text(summary.formattedLabel)
                    .font(.system(size: typography.metadata, weight: .regular))
                    .foregroundStyle(Color(nsColor: chrome.contentTertiary))
            } else {
                let prefixParts: [String] = {
                    var p: [String] = []
                    if summary.stepCount > 0 {
                        p.append(summary.stepCount == 1 ? "1 step" : "\(summary.stepCount) steps")
                    }
                    if let elapsed = summary.elapsedSeconds, elapsed >= 1 {
                        p.append(formatDuration(UInt64((elapsed * 1000.0).rounded())))
                    }
                    return p
                }()
                if !prefixParts.isEmpty {
                    Text(prefixParts.joined(separator: " · ") + " ·")
                        .font(.system(size: typography.metadata))
                        .foregroundStyle(Color(nsColor: chrome.contentTertiary))
                }
                Button {
                    showFilesPopover.toggle()
                } label: {
                    Text(summary.editedFiles.count == 1 ? "1 file" : "\(summary.editedFiles.count) files")
                        .font(.system(size: typography.metadata, weight: .medium))
                        .foregroundStyle(Color(nsColor: chrome.contentSecondary))
                }
                .buttonStyle(.plain)
                .popover(isPresented: $showFilesPopover, arrowEdge: .bottom) {
                    VStack(alignment: .leading, spacing: 4) {
                        Text("Edited Files")
                            .font(.system(size: 11.5, weight: .semibold))
                            .foregroundStyle(Color(nsColor: chrome.contentSecondary))
                            .padding(.horizontal, 6)
                            .padding(.bottom, 2)
                        ForEach(summary.editedFiles, id: \.self) { path in
                            AgentMacFileActionRow(
                                pane: pane,
                                path: path,
                                chrome: chrome,
                                onQuickLook: {
                                    showFilesPopover = false
                                    onQuickLookPath(path)
                                },
                                onOpenDiff: onOpenFileDiff.map { hook in
                                    {
                                        showFilesPopover = false
                                        hook(path)
                                    }
                                }
                            )
                        }
                    }
                    .padding(10)
                    .frame(minWidth: 260, maxWidth: 360)
                }
                if let tokenSummary = summary.tokenSummary, !tokenSummary.isEmpty {
                    Text("· \(tokenSummary)")
                        .font(.system(size: typography.metadata))
                        .foregroundStyle(Color(nsColor: chrome.contentTertiary))
                }
            }
        }
        .padding(.top, 2)
    }
}

/// AppKit `NSTextView` wrapper rendering contiguous assistant prose blocks with true cross-block
/// drag selection, inline code styling, clickable URLs, and smart file pills with native AppKit menus.
struct SelectableProseTextView: NSViewRepresentable {
    @Environment(\.chatTranscript) private var transcript
    let segmentID: String
    let pane: PaneKey
    let blocks: [MarkdownBlock]
    let chrome: ChromePalette
    let typography: AgentChatTypography
    let onQuickLookPath: (String) -> Void
    let onOpenFileDiff: ((String) -> Void)?

    init(
        segmentID: String = "",
        pane: PaneKey,
        blocks: [MarkdownBlock],
        chrome: ChromePalette,
        typography: AgentChatTypography = AgentChatTypography(baseSize: AgentChatTypography.defaultBaseSize),
        onQuickLookPath: @escaping (String) -> Void,
        onOpenFileDiff: ((String) -> Void)?
    ) {
        self.segmentID = segmentID
        self.pane = pane
        self.blocks = blocks
        self.chrome = chrome
        self.typography = typography
        self.onQuickLookPath = onQuickLookPath
        self.onOpenFileDiff = onOpenFileDiff
    }

    func makeCoordinator() -> Coordinator {
        Coordinator(pane: pane, onQuickLookPath: onQuickLookPath, onOpenFileDiff: onOpenFileDiff)
    }

    func makeNSView(context: Context) -> ProseNSTextView {
        let tv = ProseNSTextView()
        tv.isEditable = false
        tv.isSelectable = true
        tv.drawsBackground = false
        tv.isRichText = true
        tv.importsGraphics = false
        tv.isVerticallyResizable = false
        tv.isHorizontallyResizable = false
        tv.textContainerInset = .zero
        tv.textContainer?.lineFragmentPadding = 0
        tv.textContainer?.widthTracksTextView = false
        tv.linkTextAttributes = [
            .foregroundColor: chrome.accent,
            .underlineStyle: NSUnderlineStyle.single.rawValue,
        ]
        tv.delegate = context.coordinator
        return tv
    }

    struct ProseChromeKey: Equatable {
        let isDark: Bool
        let contentPrimary: NSColor
        let contentSecondary: NSColor
        let contentTertiary: NSColor
        let accent: NSColor
        let surfaceRaised: NSColor

        @MainActor
        init(chrome: ChromePalette) {
            self.isDark = chrome.isDark
            self.contentPrimary = chrome.contentPrimary
            self.contentSecondary = chrome.contentSecondary
            self.contentTertiary = chrome.contentTertiary
            self.accent = chrome.accent
            self.surfaceRaised = chrome.surfaceRaised
        }
    }

    struct ProseRenderKey: Equatable {
        let blocks: [MarkdownBlock]
        let chrome: ProseChromeKey
        let typography: AgentChatTypography
    }

    func updateNSView(_ nsView: ProseNSTextView, context: Context) {
        nsView.rowID = transcript?.rowID
        nsView.segmentID = segmentID
        transcript?.reading.prose.add(nsView)
        context.coordinator.pane = pane
        context.coordinator.onQuickLookPath = onQuickLookPath
        context.coordinator.onOpenFileDiff = onOpenFileDiff
        context.coordinator.applyIfNeeded(to: nsView, blocks: blocks, chrome: chrome, typography: typography)
    }

    func sizeThatFits(_ proposal: ProposedViewSize, nsView: ProseNSTextView, context: Context) -> CGSize? {
        let width = max(120, proposal.width ?? 600)
        guard let tc = nsView.textContainer, let lm = nsView.layoutManager else { return nil }
        let proposed = NSSize(width: width, height: .greatestFiniteMagnitude)
        if tc.containerSize != proposed { tc.containerSize = proposed }
        lm.ensureLayout(for: tc)
        let used = lm.usedRect(for: tc)
        return CGSize(width: width, height: ceil(used.height))
    }

    final class ProseNSTextView: NSTextView {
        var rowID: String?
        var segmentID = ""

        override var intrinsicContentSize: NSSize {
            guard let tc = textContainer, let lm = layoutManager else {
                return super.intrinsicContentSize
            }
            lm.ensureLayout(for: tc)
            return NSSize(width: NSView.noIntrinsicMetric, height: ceil(lm.usedRect(for: tc).height))
        }
    }

    @MainActor
    final class Coordinator: NSObject, NSTextViewDelegate {
        var pane: PaneKey
        var onQuickLookPath: (String) -> Void
        var onOpenFileDiff: ((String) -> Void)?
        private(set) var lastRenderKey: ProseRenderKey? = nil
        private(set) var lastChromeKey: ProseChromeKey? = nil
        private(set) var rebuildCount: Int = 0

        init(pane: PaneKey, onQuickLookPath: @escaping (String) -> Void, onOpenFileDiff: ((String) -> Void)?) {
            self.pane = pane
            self.onQuickLookPath = onQuickLookPath
            self.onOpenFileDiff = onOpenFileDiff
        }

        @discardableResult
        func applyIfNeeded(
            to nsView: ProseNSTextView,
            blocks: [MarkdownBlock],
            chrome: ChromePalette,
            typography: AgentChatTypography
        ) -> Bool {
            let chromeKey = ProseChromeKey(chrome: chrome)
            if lastChromeKey != chromeKey {
                lastChromeKey = chromeKey
                nsView.linkTextAttributes = [
                    .foregroundColor: chrome.accent,
                    .underlineStyle: NSUnderlineStyle.single.rawValue,
                ]
            }

            let key = ProseRenderKey(blocks: blocks, chrome: chromeKey, typography: typography)
            guard lastRenderKey != key else {
                return false
            }
            lastRenderKey = key
            rebuildCount += 1

            let attr = SelectableProseTextView.buildAttributedString(
                blocks: blocks,
                chrome: chrome,
                typography: typography
            )
            let selection = nsView.selectedRange()
            let preserve = selection.length > 0 && NSMaxRange(selection) <= attr.length &&
                (nsView.string as NSString).substring(with: selection) == (attr.string as NSString).substring(with: selection)
            nsView.textStorage?.setAttributedString(attr)
            if preserve { nsView.setSelectedRange(selection) }
            nsView.invalidateIntrinsicContentSize()
            return true
        }

        func textView(_ textView: NSTextView, clickedOnLink link: Any, at charIndex: Int) -> Bool {
            guard let url = (link as? URL) ?? (link as? String).flatMap(URL.init(string:)) else {
                return false
            }
            if url.scheme == "thurm-file" {
                let comps = URLComponents(url: url, resolvingAgainstBaseURL: false)
                guard let path = comps?.queryItems?.first(where: { $0.name == "path" })?.value else {
                    return true
                }
                let anchorRect = glyphRect(in: textView, at: charIndex)
                let menu = AgentMacFileMenuBuilder.buildMenu(
                    pane: pane,
                    path: path,
                    onQuickLook: { [onQuickLookPath] in onQuickLookPath(path) },
                    onOpenDiff: onOpenFileDiff.map { hook in { hook(path) } }
                )
                menu.popUp(positioning: nil, at: NSPoint(x: anchorRect.minX, y: anchorRect.maxY + 4), in: textView)
                return true
            }
            if let scheme = url.scheme?.lowercased(), scheme == "http" || scheme == "https" {
                SessionManager.shared.openLink(url, from: pane, in: textView.window)
                return true
            }
            return false
        }

        private func glyphRect(in textView: NSTextView, at charIndex: Int) -> NSRect {
            guard let lm = textView.layoutManager, let tc = textView.textContainer else {
                return NSRect(x: 12, y: 12, width: 1, height: 1)
            }
            let glyphIndex = lm.glyphIndexForCharacter(at: min(charIndex, max(0, textView.string.utf16.count - 1)))
            let rect = lm.boundingRect(forGlyphRange: NSRange(location: glyphIndex, length: 1), in: tc)
            return rect
        }
    }

    // MARK: Attributed Markdown Builder

    @MainActor
    static func buildAttributedString(
        blocks: [MarkdownBlock],
        chrome: ChromePalette,
        typography: AgentChatTypography = AgentChatTypography(baseSize: AgentChatTypography.defaultBaseSize)
    ) -> NSAttributedString {
        let out = NSMutableAttributedString()
        for (index, block) in blocks.enumerated() {
            if index > 0 {
                out.append(NSAttributedString(string: "\n", attributes: [
                    .font: NSFont.systemFont(ofSize: typography.scaled(7)),
                ]))
            }
            appendBlock(block, into: out, chrome: chrome, typography: typography, quoteDepth: 0)
        }
        return out
    }

    @MainActor
    private static func appendBlock(
        _ block: MarkdownBlock,
        into out: NSMutableAttributedString,
        chrome: ChromePalette,
        typography: AgentChatTypography,
        quoteDepth: Int
    ) {
        let baseSize = typography.body
        let baseFont = NSFont.systemFont(ofSize: baseSize, weight: .regular)
        let indent = CGFloat(quoteDepth) * 14

        switch block {
        case .prose(let raw):
            let p = NSMutableParagraphStyle()
            p.paragraphSpacing = 6
            p.lineSpacing = 2.5
            p.firstLineHeadIndent = indent
            p.headIndent = indent
            let color = quoteDepth > 0 ? chrome.contentSecondary : chrome.contentPrimary
            let styled = styledInline(raw, baseFont: baseFont, textColor: color, chrome: chrome, typography: typography, paragraphStyle: p)
            out.append(styled)
            out.append(NSAttributedString(string: "\n", attributes: [.font: baseFont]))

        case .heading(let level, let raw):
            let size: CGFloat
            let weight: NSFont.Weight
            switch level {
            case 1: size = typography.heading1; weight = .bold
            case 2: size = typography.heading2; weight = .semibold
            case 3: size = typography.heading3; weight = .semibold
            default: size = typography.body; weight = .semibold
            }
            let hFont = NSFont.systemFont(ofSize: size, weight: weight)
            let p = NSMutableParagraphStyle()
            p.paragraphSpacingBefore = 6
            p.paragraphSpacing = 4
            p.firstLineHeadIndent = indent
            p.headIndent = indent
            let styled = styledInline(raw, baseFont: hFont, textColor: chrome.contentPrimary, chrome: chrome, typography: typography, paragraphStyle: p)
            out.append(styled)
            out.append(NSAttributedString(string: "\n", attributes: [.font: hFont]))

        case .list(let items):
            for item in items {
                let itemIndent = indent + CGFloat(item.indent) * 14
                let p = NSMutableParagraphStyle()
                p.paragraphSpacing = 3.5
                p.lineSpacing = 2
                p.firstLineHeadIndent = itemIndent
                p.headIndent = itemIndent + 16
                let marker: String
                if let checked = item.checked {
                    marker = checked ? "☑ " : "☐ "
                } else {
                    marker = item.marker + " "
                }
                out.append(NSAttributedString(string: marker, attributes: [
                    .font: baseFont,
                    .foregroundColor: item.checked == true ? chrome.accent : chrome.contentTertiary,
                    .paragraphStyle: p,
                ]))
                let body = styledInline(item.text, baseFont: baseFont, textColor: chrome.contentPrimary, chrome: chrome, typography: typography, paragraphStyle: p)
                out.append(body)
                out.append(NSAttributedString(string: "\n", attributes: [.font: baseFont]))
            }

        case .blockquote(let children):
            for child in children {
                appendBlock(child, into: out, chrome: chrome, typography: typography, quoteDepth: quoteDepth + 1)
            }

        case .code, .table, .image, .rule:
            break
        }
    }

    @MainActor
    private static func styledInline(
        _ raw: String,
        baseFont: NSFont,
        textColor: NSColor,
        chrome: ChromePalette,
        typography: AgentChatTypography,
        paragraphStyle: NSParagraphStyle
    ) -> NSAttributedString {
        let codeFont = NSFont.monospacedSystemFont(ofSize: max(8.5, baseFont.pointSize - 1.5 * typography.scale), weight: .regular)
        let mutable: NSMutableAttributedString
        if let attr = try? AttributedString(
            markdown: raw,
            options: AttributedString.MarkdownParsingOptions(interpretedSyntax: .inlineOnlyPreservingWhitespace)
        ) {
            let nsAttr = NSMutableAttributedString(attr)
            let fullRange = NSRange(location: 0, length: nsAttr.length)
            nsAttr.addAttribute(.foregroundColor, value: textColor, range: fullRange)
            nsAttr.addAttribute(.paragraphStyle, value: paragraphStyle, range: fullRange)

            var offset = 0
            for run in attr.runs {
                let len = String(attr[run.range].characters).utf16.count
                let r = NSRange(location: offset, length: len)
                offset += len
                guard len > 0 else { continue }
                let intent = run[AttributeScopes.FoundationAttributes.InlinePresentationIntentAttribute.self] ?? []
                if intent.contains(.code) {
                    nsAttr.addAttribute(.font, value: codeFont, range: r)
                    nsAttr.addAttribute(.backgroundColor, value: chrome.surfaceRaised, range: r)
                    nsAttr.addAttribute(.foregroundColor, value: chrome.contentPrimary, range: r)
                } else {
                    var font = baseFont
                    if intent.contains(.stronglyEmphasized) && intent.contains(.emphasized) {
                        font = NSFontManager.shared.convert(baseFont, toHaveTrait: [.boldFontMask, .italicFontMask])
                    } else if intent.contains(.stronglyEmphasized) {
                        font = NSFont.systemFont(ofSize: baseFont.pointSize, weight: .semibold)
                    } else if intent.contains(.emphasized) {
                        font = NSFontManager.shared.convert(baseFont, toHaveTrait: .italicFontMask)
                    }
                    nsAttr.addAttribute(.font, value: font, range: r)
                }
                if intent.contains(.strikethrough) {
                    nsAttr.addAttribute(.strikethroughStyle, value: NSUnderlineStyle.single.rawValue, range: r)
                }
                if let link = run[AttributeScopes.FoundationAttributes.LinkAttribute.self] {
                    nsAttr.addAttribute(.link, value: link, range: r)
                }
            }
            mutable = nsAttr
        } else {
            mutable = NSMutableAttributedString(string: raw, attributes: [
                .font: baseFont,
                .foregroundColor: textColor,
                .paragraphStyle: paragraphStyle,
            ])
        }

        // Linkify smart file pills (`src/foo.rs:42`) where no link already exists.
        let plain = mutable.string
        for match in AgentSmartFileScanner.matches(in: plain) {
            var hasExistingLink = false
            mutable.enumerateAttribute(.link, in: match.utf16Range, options: []) { val, _, stop in
                if val != nil {
                    hasExistingLink = true
                    stop.pointee = true
                }
            }
            guard !hasExistingLink else { continue }
            var comps = URLComponents()
            comps.scheme = "thurm-file"
            comps.host = "open"
            comps.queryItems = [URLQueryItem(name: "path", value: match.rawToken)]
            if let fileURL = comps.url {
                mutable.addAttribute(.link, value: fileURL, range: match.utf16Range)
                mutable.addAttribute(.toolTip, value: match.rawToken, range: match.utf16Range)
                mutable.addAttribute(.backgroundColor, value: chrome.accent.withAlphaComponent(0.1), range: match.utf16Range)
            }
        }
        return mutable
    }
}

// MARK: - Smart File Menu & Popover Actions

@MainActor
enum AgentMacFileMenuBuilder {
    static func buildMenu(
        pane: PaneKey,
        path rawPath: String,
        onQuickLook: @escaping @MainActor () -> Void,
        onOpenDiff: (@MainActor () -> Void)? = nil
    ) -> NSMenu {
        let (cleanPath, line, _) = AgentSmartFileScanner.splitLocation(rawPath)
        let menu = NSMenu(title: cleanPath)
        let cwd = SessionManager.shared.panes[pane]?.cwd

        if let leafAction = LeafViewer.fileAction(path: cleanPath, hasAction: {
            Extensions.shared.hasAction($0, on: pane.host)
        }) {
            let item = menu.addItem(withTitle: "Open in Leaf", action: #selector(FileMenuTarget.performAction(_:)), keyEquivalent: "")
            let target = FileMenuTarget {
                SessionManager.shared.runLeafAction(leafAction, on: pane)
            }
            item.target = target
            item.representedObject = target
        }

        let qlItem = menu.addItem(withTitle: "Quick Look", action: #selector(FileMenuTarget.performAction(_:)), keyEquivalent: "")
        let qlTarget = FileMenuTarget(onQuickLook)
        qlItem.target = qlTarget
        qlItem.representedObject = qlTarget

        if !pane.isRemote, let localURL = try? TerminalFileReference.path(cleanPath).localFile(cwd: cwd, isRemote: false) {
            let revealItem = menu.addItem(withTitle: "Reveal in Finder", action: #selector(FileMenuTarget.performAction(_:)), keyEquivalent: "")
            let revealTarget = FileMenuTarget {
                NSWorkspace.shared.activateFileViewerSelecting([localURL])
            }
            revealItem.target = revealTarget
            revealItem.representedObject = revealTarget
        }

        let validPath = NvimOpenPathValidator.isValidPath(cleanPath)
        let hostConnected = !pane.isRemote
            || (SessionManager.shared.isHostConnectedForTesting?(pane.host) ?? Core.shared.isConnected(pane.host))
        if validPath, hostConnected, SessionManager.shared.activeThurmNvimPane(inTabOf: pane) != nil {
            let nvimItem = menu.addItem(withTitle: "Open in Neovim Split", action: #selector(FileMenuTarget.performAction(_:)), keyEquivalent: "")
            let nvimTarget = FileMenuTarget {
                SessionManager.shared.openInNeovimSplit(
                    path: cleanPath,
                    line: line,
                    relativeTo: cwd,
                    pane: pane,
                    mode: .split
                ) { message in
                    SessionManager.shared.view(for: pane)?.showToast(message, duration: 5)
                }
            }
            nvimItem.target = nvimTarget
            nvimItem.representedObject = nvimTarget
        } else if let editorTarget = findEditorPane(for: pane) {
            let edItem = menu.addItem(withTitle: "Open in Editor Split", action: #selector(FileMenuTarget.performAction(_:)), keyEquivalent: "")
            let edTarget = FileMenuTarget {
                openInEditorSplit(editorPane: editorTarget, path: cleanPath, line: line)
            }
            edItem.target = edTarget
            edItem.representedObject = edTarget
        } else if validPath, hostConnected {
            let nvimItem = menu.addItem(withTitle: "Open in Neovim Split", action: #selector(FileMenuTarget.performAction(_:)), keyEquivalent: "")
            let nvimTarget = FileMenuTarget {
                SessionManager.shared.openInNeovimSplit(
                    path: cleanPath,
                    line: line,
                    relativeTo: cwd,
                    pane: pane
                ) { message in
                    SessionManager.shared.view(for: pane)?.showToast(message, duration: 5)
                }
            }
            nvimItem.target = nvimTarget
            nvimItem.representedObject = nvimTarget
        }

        if let onOpenDiff {
            let diffItem = menu.addItem(withTitle: "Open in Diff", action: #selector(FileMenuTarget.performAction(_:)), keyEquivalent: "")
            let diffTarget = FileMenuTarget(onOpenDiff)
            diffItem.target = diffTarget
            diffItem.representedObject = diffTarget
        }

        menu.addItem(NSMenuItem.separator())
        let copyItem = menu.addItem(withTitle: "Copy Path", action: #selector(FileMenuTarget.performAction(_:)), keyEquivalent: "")
        let copyTarget = FileMenuTarget {
            PasteboardCache.shared.writeString(rawPath)
        }
        copyItem.target = copyTarget
        copyItem.representedObject = copyTarget

        return menu
    }

    private static func findEditorPane(for pane: PaneKey) -> PaneKey? {
        guard let tab = SessionManager.shared.tab(for: pane) else { return nil }
        return tab.content.paneIds.first { candidate in
            guard candidate != pane, candidate.host == pane.host,
                  let info = SessionManager.shared.panes[candidate], info.alive else { return false }
            let fg = (info.foregroundName ?? "").lowercased()
            return fg.contains("nvim") || fg.contains("vim") || info.program?.icon == "editor"
        }
    }

    static var editorInputDispatcher: @MainActor (PaneKey, String, String) -> Void = { pane, escape, command in
        Core.shared.input(pane, text: escape)
        Core.shared.paste(pane, text: command)
    }

    static func vimExEscape(_ path: String) -> String? {
        guard NvimOpenPathValidator.isValidPath(path) else { return nil }
        var out = ""
        out.reserveCapacity(path.count)
        for scalar in path.unicodeScalars {
            if scalar.properties.isDefaultIgnorableCodePoint {
                return nil
            }
            let v = scalar.value
            if (0x30...0x39).contains(v)
                || (0x41...0x5A).contains(v)
                || (0x61...0x7A).contains(v)
                || v == 0x2F // '/'
                || v == 0x2E // '.'
                || v == 0x5F // '_'
                || v == 0x2D // '-'
            {
                out.unicodeScalars.append(scalar)
            } else {
                out.append("\\")
                out.unicodeScalars.append(scalar)
            }
        }
        return out
    }

    static func openInEditorSplit(editorPane: PaneKey, path: String, line: Int?) {
        if let line, line <= 0 { return }
        guard let escaped = vimExEscape(path) else { return }
        let cmd = line.map { ":e +\($0) \(escaped)\r" } ?? ":e \(escaped)\r"
        editorInputDispatcher(editorPane, "\u{1b}", cmd)
    }

    @MainActor
    private final class FileMenuTarget: NSObject {
        let block: @MainActor () -> Void
        init(_ block: @escaping @MainActor () -> Void) { self.block = block }
        @objc func performAction(_ sender: Any?) { block() }
    }
}

struct AgentMacFileActionRow: View {
    let pane: PaneKey
    let path: String
    let chrome: ChromePalette
    let onQuickLook: () -> Void
    let onOpenDiff: (() -> Void)?

    var body: some View {
        HStack(spacing: 8) {
            Image(systemName: "doc.text")
                .font(.system(size: 11.5))
                .foregroundStyle(Color(nsColor: chrome.contentSecondary))
            Text(path)
                .font(.system(size: 12, design: .monospaced))
                .foregroundStyle(Color(nsColor: chrome.contentPrimary))
                .lineLimit(2)
                .truncationMode(.middle)
                .fixedSize(horizontal: false, vertical: true)
                .help(path)
            Spacer(minLength: 8)
            Button("Quick Look", action: onQuickLook)
                .font(.system(size: 11, weight: .medium))
                .buttonStyle(.plain)
                .foregroundStyle(Color(nsColor: chrome.accent))
            Menu {
                if let leafAction = LeafViewer.fileAction(path: path, hasAction: {
                    Extensions.shared.hasAction($0, on: pane.host)
                }) {
                    Button("Open in Leaf") {
                        SessionManager.shared.runLeafAction(leafAction, on: pane)
                    }
                }
                Button("Quick Look", action: onQuickLook)
                let (cleanPath, parsedLine, _) = AgentSmartFileScanner.splitLocation(path)
                if NvimOpenPathValidator.isValidPath(cleanPath),
                   !pane.isRemote || (SessionManager.shared.isHostConnectedForTesting?(pane.host) ?? Core.shared.isConnected(pane.host)) {
                    Button("Open in Neovim Split") {
                        let cwd = SessionManager.shared.panes[pane]?.cwd
                        SessionManager.shared.openInNeovimSplit(
                            path: cleanPath,
                            line: parsedLine,
                            relativeTo: cwd,
                            pane: pane
                        ) { message in
                            SessionManager.shared.view(for: pane)?.showToast(message, duration: 5)
                        }
                    }
                }
                if !pane.isRemote,
                   let url = try? TerminalFileReference.path(path).localFile(
                       cwd: SessionManager.shared.panes[pane]?.cwd, isRemote: false
                   ) {
                    Button("Reveal in Finder") {
                        NSWorkspace.shared.activateFileViewerSelecting([url])
                    }
                }
                if let onOpenDiff {
                    Button("Open in Diff", action: onOpenDiff)
                }
                Divider()
                Button("Copy Path") {
                    PasteboardCache.shared.writeString(path)
                }
            } label: {
                Image(systemName: "ellipsis.circle")
                    .font(.system(size: 12))
                    .foregroundStyle(Color(nsColor: chrome.contentSecondary))
            }
            .menuStyle(.borderlessButton)
            .fixedSize()
        }
        .padding(.horizontal, 6)
        .padding(.vertical, 4)
    }
}

// MARK: - Code Block & Markdown Table Cards

/// Bounded cache of formatted syntax-highlighted `AttributedString` values keyed by
/// `(language, text, paletteSignature)` so `AgentMacCodeBlockCard.body` does not rebuild
/// `AttributedString` on every hover, copy, or line-number toggle.
final class AgentCodeBlockAttributedCache: @unchecked Sendable {
    struct PaletteSignature: Hashable, Sendable {
        struct ColorBits: Hashable, Sendable {
            let r: UInt64
            let g: UInt64
            let b: UInt64
            let a: UInt64

            init(_ c: ChromeRGBA) {
                self.r = c.red.bitPattern
                self.g = c.green.bitPattern
                self.b = c.blue.bitPattern
                self.a = c.alpha.bitPattern
            }
        }

        let isDark: Bool
        let surface: ColorBits
        let contentPrimary: ColorBits
        let contentTertiary: ColorBits
        let accent: ColorBits?
        let success: ColorBits?
        let warning: ColorBits?
        let info: ColorBits?
        let danger: ColorBits?

        nonisolated init(chrome: ChromeColors) {
            self.isDark = chrome.isDark
            self.surface = ColorBits(chrome.surface)
            self.contentPrimary = ColorBits(chrome.contentPrimary)
            self.contentTertiary = ColorBits(chrome.contentTertiary)
            self.accent = chrome.accent.map(ColorBits.init)
            self.success = chrome.success.map(ColorBits.init)
            self.warning = chrome.warning.map(ColorBits.init)
            self.info = chrome.info.map(ColorBits.init)
            self.danger = chrome.danger.map(ColorBits.init)
        }
    }

    struct Key: Hashable, Sendable {
        let language: SyntaxHighlighter.Language
        let text: UTF8ExactStringKey
        let palette: PaletteSignature
    }

    static let shared = AgentCodeBlockAttributedCache(maxEntries: 256)

    private let cache: BoundedValueCache<Key, AttributedString>

    init(maxEntries: Int = 256) {
        self.cache = BoundedValueCache<Key, AttributedString>(maxEntries: maxEntries)
    }

    var entryCount: Int { cache.entryCount }

    nonisolated func attributedString(
        for text: String,
        language: SyntaxHighlighter.Language,
        chromeColors: ChromeColors
    ) -> AttributedString {
        guard text.utf8.count <= SyntaxHighlighter.maxBlockBytes else {
            let palette = SyntaxHighlighter.Palette(chrome: chromeColors, background: chromeColors.surface)
            return SyntaxHighlighter.attributedString(
                tokens: [SyntaxHighlighter.Token(kind: .plain, text: text)],
                palette: palette
            )
        }
        let key = Key(
            language: language,
            text: UTF8ExactStringKey(string: text),
            palette: PaletteSignature(chrome: chromeColors)
        )
        return cache.value(forKey: key) {
            let tokens = SyntaxHighlighter.tokenize(text, language: language)
            let palette = SyntaxHighlighter.Palette(chrome: chromeColors, background: chromeColors.surface)
            return SyntaxHighlighter.attributedString(tokens: tokens, palette: palette)
        }
    }

    nonisolated func removeAll() {
        cache.removeAll()
    }
}

private struct AgentMacCodeBlockCard: View {
    let language: String?
    let bodyText: String
    let chrome: ChromePalette
    let chromeColors: ChromeColors
    let typography: AgentChatTypography
    let onRunInSplit: (String) -> Void

    @State private var showLineNumbers = false
    @State private var copied = false
    @State private var asyncHighlight: (key: AgentCodeBlockAttributedCache.Key, value: AttributedString)? = nil

    init(
        language: String?,
        body: String,
        chrome: ChromePalette,
        chromeColors: ChromeColors,
        typography: AgentChatTypography,
        onRunInSplit: @escaping (String) -> Void
    ) {
        self.language = language
        self.bodyText = body
        self.chrome = chrome
        self.chromeColors = chromeColors
        self.typography = typography
        self.onRunInSplit = onRunInSplit
    }

    private var detectedLanguage: SyntaxHighlighter.Language {
        SyntaxHighlighter.Language.detect(languageHint: language)
    }

    private var isShellBlock: Bool {
        detectedLanguage == .shell
    }

    private var highlightKey: AgentCodeBlockAttributedCache.Key {
        AgentCodeBlockAttributedCache.Key(
            language: detectedLanguage,
            text: UTF8ExactStringKey(string: bodyText),
            palette: AgentCodeBlockAttributedCache.PaletteSignature(chrome: chromeColors)
        )
    }

    var body: some View {
        let taskKey = highlightKey
        let highlighted: AttributedString = {
            if let cached = asyncHighlight, cached.key == taskKey {
                return cached.value
            }
            if bodyText.utf8.count <= SyntaxHighlighter.asyncHighlightThresholdBytes {
                return AgentCodeBlockAttributedCache.shared.attributedString(
                    for: bodyText,
                    language: detectedLanguage,
                    chromeColors: chromeColors
                )
            }
            let palette = SyntaxHighlighter.Palette(chrome: chromeColors, background: chromeColors.surface)
            return SyntaxHighlighter.attributedString(
                tokens: [SyntaxHighlighter.Token(kind: .plain, text: bodyText)],
                palette: palette
            )
        }()

        VStack(alignment: .leading, spacing: 0) {
            HStack(spacing: 8) {
                Text((language?.isEmpty == false ? language! : "text").lowercased())
                    .font(.system(size: typography.metadata, weight: .medium, design: .monospaced))
                    .foregroundStyle(Color(nsColor: chrome.contentTertiary))
                Spacer()
                if isShellBlock {
                    Button {
                        onRunInSplit(bodyText)
                    } label: {
                        HStack(spacing: 4) {
                            Image(systemName: "play.fill")
                                .font(.system(size: typography.scaled(9)))
                            Text("Run in Split")
                                .font(.system(size: typography.metadata, weight: .medium))
                        }
                        .foregroundStyle(Color(nsColor: chrome.accent))
                        .padding(.horizontal, 7)
                        .padding(.vertical, 2.5)
                        .background(
                            RoundedRectangle(cornerRadius: 5, style: .continuous)
                                .fill(Color(nsColor: chrome.accent).opacity(0.12))
                        )
                    }
                    .buttonStyle(.plain)
                }
                Button {
                    showLineNumbers.toggle()
                } label: {
                    Image(systemName: "list.number")
                        .font(.system(size: typography.metadata))
                        .foregroundStyle(Color(nsColor: showLineNumbers ? chrome.accent : chrome.contentTertiary))
                        .frame(width: 22, height: 20)
                }
                .buttonStyle(.plain)
                .help("Toggle Line Numbers")
                Button {
                    PasteboardCache.shared.writeString(bodyText)
                    copied = true
                    DispatchQueue.main.asyncAfter(deadline: .now() + 1.5) { copied = false }
                } label: {
                    HStack(spacing: 3) {
                        Image(systemName: copied ? "checkmark" : "doc.on.doc")
                            .font(.system(size: typography.scaled(10.5)))
                        Text(copied ? "Copied" : "Copy")
                            .font(.system(size: typography.metadata, weight: .medium))
                    }
                    .foregroundStyle(Color(nsColor: copied ? chrome.success : chrome.contentSecondary))
                    .padding(.horizontal, 6)
                    .padding(.vertical, 2.5)
                }
                .buttonStyle(.plain)
            }
            .padding(.horizontal, 12)
            .padding(.vertical, 6)
            .background(Color(nsColor: chrome.surfaceRaised).opacity(0.6))

            Rectangle()
                .fill(Color(nsColor: chrome.stroke))
                .frame(height: 0.5)

            ScrollView(.horizontal) {
                HStack(alignment: .top, spacing: 10) {
                    if showLineNumbers {
                        let lines = bodyText.split(separator: "\n", omittingEmptySubsequences: false)
                        VStack(alignment: .trailing, spacing: 0) {
                            ForEach(lines.indices, id: \.self) { idx in
                                Text("\(idx + 1)")
                                    .font(.system(size: typography.codeBlock, design: .monospaced))
                                    .foregroundStyle(Color(nsColor: chrome.contentTertiary).opacity(0.65))
                                    .lineSpacing(3)
                            }
                        }
                        .padding(.leading, 10)
                        .padding(.vertical, 10)
                    }

                    Text(highlighted)
                        .font(.system(size: typography.codeBlock, design: .monospaced))
                        .lineSpacing(3)
                        .textSelection(.enabled)
                        .padding(.horizontal, showLineNumbers ? 4 : 12)
                        .padding(.trailing, 12)
                        .padding(.vertical, 10)
                }
            }
            .scrollIndicators(.visible)
        }
        .background(
            RoundedRectangle(cornerRadius: 10, style: .continuous)
                .fill(Color(nsColor: chrome.surface))
        )
        .overlay {
            RoundedRectangle(cornerRadius: 10, style: .continuous)
                .strokeBorder(Color(nsColor: chrome.stroke), lineWidth: 0.5)
        }
        .clipShape(RoundedRectangle(cornerRadius: 10, style: .continuous))
        .task(id: taskKey) {
            guard bodyText.utf8.count > SyntaxHighlighter.asyncHighlightThresholdBytes else { return }
            let textCopy = bodyText
            let langCopy = detectedLanguage
            let colorsCopy = chromeColors
            let result = await Task.detached(priority: .userInitiated) {
                AgentCodeBlockAttributedCache.shared.attributedString(
                    for: textCopy,
                    language: langCopy,
                    chromeColors: colorsCopy
                )
            }.value
            guard !Task.isCancelled else { return }
            asyncHighlight = (key: taskKey, value: result)
        }
    }
}

private struct AgentMacTableCard: View {
    let headers: [String]
    let alignments: [MarkdownBlock.TableAlignment]
    let rows: [[String]]
    let chrome: ChromePalette
    let typography: AgentChatTypography

    private func swiftAlignment(_ a: MarkdownBlock.TableAlignment) -> Alignment {
        switch a {
        case .leading: .leading
        case .center: .center
        case .trailing: .trailing
        }
    }

    var body: some View {
        ScrollView(.horizontal) {
            Grid(alignment: .leading, horizontalSpacing: 0, verticalSpacing: 0) {
                GridRow {
                    ForEach(headers.indices, id: \.self) { col in
                        let align = col < alignments.count ? swiftAlignment(alignments[col]) : .leading
                        Text(headers[col])
                            .font(.system(size: typography.table, weight: .semibold))
                            .foregroundStyle(Color(nsColor: chrome.contentPrimary))
                            .frame(maxWidth: .infinity, alignment: align)
                            .padding(.horizontal, 10)
                            .padding(.vertical, 7)
                    }
                }
                .background(Color(nsColor: chrome.surfaceRaised).opacity(0.65))

                ForEach(rows.indices, id: \.self) { r in
                    Divider().overlay { Color(nsColor: chrome.stroke) }
                    GridRow {
                        ForEach(headers.indices, id: \.self) { col in
                            let cell = col < rows[r].count ? rows[r][col] : ""
                            let align = col < alignments.count ? swiftAlignment(alignments[col]) : .leading
                            Text(cell)
                                .font(.system(size: typography.table))
                                .foregroundStyle(Color(nsColor: chrome.contentPrimary))
                                .textSelection(.enabled)
                                .frame(maxWidth: .infinity, alignment: align)
                                .padding(.horizontal, 10)
                                .padding(.vertical, 6)
                        }
                    }
                }
            }
        }
        .scrollIndicators(.visible)
        .background(
            RoundedRectangle(cornerRadius: 10, style: .continuous)
                .fill(Color(nsColor: chrome.surface))
        )
        .overlay {
            RoundedRectangle(cornerRadius: 10, style: .continuous)
                .strokeBorder(Color(nsColor: chrome.stroke), lineWidth: 0.5)
        }
        .clipShape(RoundedRectangle(cornerRadius: 10, style: .continuous))
    }
}

// MARK: - Quiet Vertical Timeline Rail

struct AgentMacActivityRailView: View {
    @Environment(\.chatTranscript) private var transcript
    let pane: PaneKey
    let group: AgentChatActivityGroup
    let isLive: Bool
    let isExpanded: Bool
    @Binding var expandedThinking: Set<UInt64>
    @Binding var expandedTools: Set<String>
    let gitRoot: String?
    let cwd: String?
    let chrome: ChromePalette
    let typography: AgentChatTypography
    let onToggleExpand: () -> Void
    let onQuickLookPath: (String) -> Void
    let onOpenFileDiff: ((String) -> Void)?

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            Button(action: onToggleExpand) {
                HStack(spacing: 7) {
                    if isLive {
                        TodoWorkingDots(color: Color(nsColor: chrome.accent))
                    } else if group.failedToolCount > 0 {
                        Image(systemName: "exclamationmark.circle.fill")
                            .font(.system(size: typography.metadata))
                            .foregroundStyle(Color(nsColor: chrome.danger))
                    } else {
                        Circle()
                            .fill(Color(nsColor: chrome.contentTertiary))
                            .frame(width: 5, height: 5)
                    }
                    Text(group.headline(isLive: isLive, gitRoot: gitRoot, cwd: cwd))
                        .font(.system(size: typography.activity, weight: .medium))
                        .foregroundStyle(Color(nsColor: chrome.contentSecondary))
                        .lineLimit(1)
                    if let elapsed = group.elapsedDuration, elapsed >= 1 {
                        Text(formatDuration(UInt64((elapsed * 1000.0).rounded())))
                            .font(.system(size: typography.metadata).monospacedDigit())
                            .foregroundStyle(Color(nsColor: chrome.contentTertiary))
                    }
                    Image(systemName: isExpanded ? "chevron.down" : "chevron.right")
                        .font(.system(size: typography.scaled(9.5), weight: .semibold))
                        .foregroundStyle(Color(nsColor: chrome.contentTertiary))
                }
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)

            if isExpanded {
                VStack(alignment: .leading, spacing: 8) {
                    ForEach(group.steps) { step in
                        stepRow(step)
                            .background {
                                if let transcript {
                                    GeometryReader { row in
                                        Color.clear.preference(key: ChatVisibleRows.self, value: [
                                            .step(step.seq): row.frame(in: .named(transcript.space))
                                        ])
                                    }
                                }
                            }
                    }
                }
                .padding(.leading, 14)
                .overlay(alignment: .leading) {
                    Rectangle()
                        .fill(Color(nsColor: chrome.stroke))
                        .frame(width: 1)
                        .padding(.leading, 3.5)
                        .padding(.vertical, 4)
                }
                .padding(.top, 2)
            } else if let failedRun = group.toolRuns.last(where: { $0.completed && $0.isError }) {
                Button(action: onToggleExpand) {
                    HStack(spacing: 6) {
                        Image(systemName: "exclamationmark.triangle.fill")
                            .font(.system(size: typography.metadata))
                            .foregroundStyle(Color(nsColor: chrome.danger))
                        Text(AgentChatActivityGroup.actionLabel(for: failedRun, active: false, gitRoot: gitRoot, cwd: cwd))
                            .font(.system(size: typography.caption, weight: .medium))
                            .foregroundStyle(Color(nsColor: chrome.danger))
                            .lineLimit(1)
                        if let output = failedRun.output?.trimmingCharacters(in: .whitespacesAndNewlines),
                           let firstLine = output.split(separator: "\n", maxSplits: 1).first,
                           !firstLine.isEmpty {
                            Text("— \(firstLine)")
                                .font(.system(size: typography.caption, design: .monospaced))
                                .foregroundStyle(Color(nsColor: chrome.contentSecondary))
                                .lineLimit(1)
                                .truncationMode(.tail)
                        }
                        Spacer(minLength: 0)
                    }
                    .padding(.horizontal, 9)
                    .padding(.vertical, 5)
                    .background(
                        RoundedRectangle(cornerRadius: 7, style: .continuous)
                            .fill(Color(nsColor: chrome.danger).opacity(chrome.isDark ? 0.12 : 0.08))
                    )
                    .overlay {
                        RoundedRectangle(cornerRadius: 7, style: .continuous)
                            .strokeBorder(Color(nsColor: chrome.danger).opacity(0.3), lineWidth: 0.5)
                    }
                }
                .buttonStyle(.plain)
            }
        }
        .padding(.vertical, 2)
    }

    @ViewBuilder
    private func stepRow(_ step: AgentChatActivityGroup.Step) -> some View {
        switch step {
        case .thinking(let seq, let text):
            let open = expandedThinking.contains(seq)
            VStack(alignment: .leading, spacing: 4) {
                Button {
                    if open { expandedThinking.remove(seq) } else { expandedThinking.insert(seq) }
                } label: {
                    HStack(spacing: 8) {
                        timelineNode(color: chrome.contentTertiary)
                        Text("Thought")
                            .font(.system(size: typography.activity, weight: .medium))
                            .foregroundStyle(Color(nsColor: chrome.contentSecondary))
                        Image(systemName: open ? "chevron.down" : "chevron.right")
                            .font(.system(size: typography.scaled(9)))
                            .foregroundStyle(Color(nsColor: chrome.contentTertiary))
                    }
                }
                .buttonStyle(.plain)
                if open {
                    Text(text)
                        .font(.system(size: typography.activity).italic())
                        .foregroundStyle(Color(nsColor: chrome.contentSecondary))
                        .textSelection(.enabled)
                        .padding(.leading, 15)
                }
            }

        case .tool(let run):
            let open = expandedTools.contains(run.id)
            let isEdit = run.isDiff || AgentChatActivityGroup.category(for: run.name) == .edit
            let nodeColor: NSColor = !run.completed
                ? (isLive ? chrome.accent : chrome.contentTertiary)
                : (run.isError ? chrome.danger : chrome.success)

            VStack(alignment: .leading, spacing: 5) {
                Button {
                    if open { expandedTools.remove(run.id) } else { expandedTools.insert(run.id) }
                } label: {
                    HStack(spacing: 8) {
                        timelineNode(color: nodeColor)
                        Text(AgentChatActivityGroup.actionLabel(for: run, active: isLive && !run.completed, gitRoot: gitRoot, cwd: cwd))
                            .font(.system(size: typography.activity, weight: .medium))
                            .foregroundStyle(Color(nsColor: run.isError ? chrome.danger : chrome.contentPrimary))
                            .lineLimit(1)
                        if isEdit, let path = AgentChatChange.changes(for: run).first?.actionPath {
                            Spacer(minLength: 4)
                            Menu {
                                Button("Quick Look") { onQuickLookPath(path) }
                                if let leaf = LeafViewer.fileAction(path: path, hasAction: {
                                    Extensions.shared.hasAction($0, on: pane.host)
                                }) {
                                    Button("Open in Leaf") { SessionManager.shared.runLeafAction(leaf, on: pane) }
                                }
                                if let onOpenFileDiff {
                                    Button("Open in Diff") { onOpenFileDiff(path) }
                                }
                                Button("Copy Path") { PasteboardCache.shared.writeString(path) }
                            } label: {
                                Text("Open File")
                                    .font(.system(size: typography.scaled(10.5), weight: .medium))
                                    .foregroundStyle(Color(nsColor: chrome.accent))
                            }
                            .menuStyle(.borderlessButton)
                            .fixedSize()
                        }
                    }
                }
                .buttonStyle(.plain)

                if open, isEdit, let diffBody = compactDiffText(for: run) {
                    compactDiffSnippet(diffBody)
                        .padding(.leading, 15)
                }
                if open {
                    AgentToolOutput(run: run, chrome: chrome, typography: typography)
                        .padding(.leading, 15)
                }
            }
        }
    }

    private func timelineNode(color: NSColor) -> some View {
        Circle()
            .fill(Color(nsColor: color))
            .frame(width: 7, height: 7)
            .offset(x: -14)
            .padding(.trailing, -14)
    }

    private func compactDiffText(for run: AgentToolRun) -> String? {
        let candidate = run.detail ?? run.output ?? ""
        let trimmed = candidate.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return nil }
        let lines = trimmed.split(separator: "\n", omittingEmptySubsequences: false)
        return lines.prefix(16).joined(separator: "\n")
    }

    private func compactDiffSnippet(_ diff: String) -> some View {
        let lines = diff.split(separator: "\n", omittingEmptySubsequences: false).map(String.init)
        return VStack(alignment: .leading, spacing: 1) {
            ForEach(lines.indices, id: \.self) { idx in
                let line = lines[idx]
                let color: NSColor = if line.hasPrefix("+") {
                    chrome.success
                } else if line.hasPrefix("-") {
                    chrome.danger
                } else if line.hasPrefix("@@") {
                    chrome.info
                } else {
                    chrome.contentSecondary
                }
                Text(line.isEmpty ? " " : line)
                    .font(.system(size: typography.scaled(11.5), design: .monospaced))
                    .foregroundStyle(Color(nsColor: color))
                    .frame(maxWidth: .infinity, alignment: .leading)
            }
        }
        .padding(.horizontal, 10)
        .padding(.vertical, 8)
        .background(
            RoundedRectangle(cornerRadius: 8, style: .continuous)
                .fill(Color(nsColor: chrome.surface))
        )
        .overlay {
            RoundedRectangle(cornerRadius: 8, style: .continuous)
                .strokeBorder(Color(nsColor: chrome.stroke), lineWidth: 0.5)
        }
    }
}

// MARK: - Inline Multimodal Image Previews & Lightbox

private struct AgentMacMediaGrid: View {
    let pane: PaneKey
    let items: [AgentMediaRef]
    let chrome: ChromePalette
    let store: AgentStreamStore
    let onOpenLightbox: ([AgentMediaRef], Int) -> Void
    let onQuickLook: (AgentMediaRef) -> Void

    var body: some View {
        if items.count == 1 {
            AgentMacMediaCard(
                pane: pane,
                media: items[0],
                maxPixelSize: 840,
                chrome: chrome,
                store: store,
                overflowBadge: nil,
                onTap: { onOpenLightbox(items, 0) },
                onQuickLook: { onQuickLook(items[0]) }
            )
            .frame(maxWidth: 420, maxHeight: 320, alignment: .leading)
        } else {
            let shown = Array(items.prefix(4))
            let overflow = items.count > 4 ? items.count - 4 : 0
            let cols = items.count == 3 ? 3 : 2
            LazyVGrid(
                columns: Array(repeating: GridItem(.flexible(), spacing: 8), count: cols),
                spacing: 8
            ) {
                ForEach(Array(shown.enumerated()), id: \.element.id) { idx, media in
                    AgentMacMediaCard(
                        pane: pane,
                        media: media,
                        maxPixelSize: 480,
                        chrome: chrome,
                        store: store,
                        overflowBadge: (idx == 3 && overflow > 0) ? overflow : nil,
                        onTap: { onOpenLightbox(items, idx) },
                        onQuickLook: { onQuickLook(media) }
                    )
                    .frame(height: 150)
                }
            }
            .frame(maxWidth: 480, alignment: .leading)
        }
    }
}

private struct AgentMacMediaCard: View {
    let pane: PaneKey
    let media: AgentMediaRef
    let maxPixelSize: Int
    let chrome: ChromePalette
    let store: AgentStreamStore
    let overflowBadge: Int?
    let onTap: () -> Void
    let onQuickLook: () -> Void

    @State private var thumbnail: AgentMediaLoader.LoadedThumbnail? = nil
    @State private var thumbnailImage: NSImage? = nil
    @State private var loadError: String? = nil
    @State private var isHovered = false
    @State private var retryNonce = 0

    var body: some View {
        let shape = RoundedRectangle(cornerRadius: 12, style: .continuous)
        ZStack(alignment: .bottomLeading) {
            if let thumbnailImage {
                Image(nsImage: thumbnailImage)
                    .resizable()
                    .aspectRatio(contentMode: overflowBadge != nil ? .fill : .fit)
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
                    .clipped()
            } else if let loadError {
                VStack(spacing: 6) {
                    Image(systemName: "photo.badge.exclamationmark")
                        .font(.system(size: 18))
                        .foregroundStyle(Color(nsColor: chrome.contentTertiary))
                    Text(media.displayTitle)
                        .font(.system(size: 11.5, weight: .medium))
                        .foregroundStyle(Color(nsColor: chrome.contentSecondary))
                        .lineLimit(1)
                    Button("Retry") {
                        retryNonce &+= 1
                    }
                    .font(.system(size: 11, weight: .medium))
                    .foregroundStyle(Color(nsColor: chrome.accent))
                    .buttonStyle(.plain)
                    .help(loadError)
                }
                .padding(12)
                .frame(minWidth: 160, maxWidth: .infinity, minHeight: 110, maxHeight: .infinity)
                .background(Color(nsColor: chrome.surface))
            } else {
                ZStack {
                    Color(nsColor: chrome.surface)
                    ProgressView().controlSize(.small)
                }
                .frame(minWidth: 160, maxWidth: .infinity, minHeight: 110, maxHeight: .infinity)
            }

            if let overflowBadge {
                ZStack {
                    Color.black.opacity(0.45)
                    Text("+\(overflowBadge)")
                        .font(.system(size: 20, weight: .semibold))
                        .foregroundStyle(.white)
                }
            } else if isHovered, let thumbnail {
                let w = media.pixelWidth.map(Int.init) ?? thumbnail.pixelWidth
                let h = media.pixelHeight.map(Int.init) ?? thumbnail.pixelHeight
                Text("\(media.displayTitle) · \(w)×\(h)")
                    .font(.system(size: 10.5, weight: .medium))
                    .foregroundStyle(.white)
                    .lineLimit(1)
                    .padding(.horizontal, 8)
                    .padding(.vertical, 4)
                    .background(Capsule().fill(Color.black.opacity(0.62)))
                    .padding(8)
            }
        }
        .clipShape(shape)
        .overlay {
            shape.strokeBorder(Color(nsColor: chrome.stroke), lineWidth: 0.5)
        }
        .shadow(color: Color.black.opacity(0.08), radius: 5, y: 2)
        .contentShape(shape)
        .onHover { isHovered = $0 }
        .onTapGesture(perform: onTap)
        .contextMenu {
            Button("Open Lightbox", action: onTap)
            Button("Quick Look (Space)", action: onQuickLook)
            Button("Copy Image") {
                let token = AgentMacMediaLightboxView.beginImageCopy()
                Task {
                    let scope = store.mediaScope(for: pane, media: media)
                    if let loaded = try? await AgentMediaLoader.shared.loadOriginalData(
                        scope: scope,
                        fetcher: store.mediaFetcher(for: pane)
                    ) {
                        _ = await AgentMacMediaLightboxView.copyOriginalImageToPasteboard(
                            data: loaded.data,
                            mimeType: loaded.mimeType,
                            token: token
                        )
                    }
                }
            }
            if !pane.isRemote, let rawPath = media.filePath,
               let url = try? TerminalFileReference.path(rawPath).localFile(
                   cwd: media.cwdPath ?? SessionManager.shared.panes[pane]?.cwd,
                   isRemote: false
               ) {
                Button("Reveal in Finder") {
                    NSWorkspace.shared.activateFileViewerSelecting([url])
                }
            }
            if let path = media.filePath {
                Button("Copy Path") {
                    PasteboardCache.shared.writeString(path)
                }
            }
        }
        .task(id: "\(media.versionKey):\(retryNonce)") {
            loadError = nil
            let scope = store.mediaScope(for: pane, media: media)
            let fetcher = store.mediaFetcher(for: pane)
            do {
                let loaded = try await AgentMediaLoader.shared.loadThumbnail(
                    scope: scope,
                    maxPixelSize: maxPixelSize,
                    fetcher: fetcher
                )
                guard !Task.isCancelled else { return }
                thumbnail = loaded
                thumbnailImage = NSImage(
                    cgImage: loaded.image,
                    size: NSSize(width: loaded.pixelWidth, height: loaded.pixelHeight)
                )
            } catch is CancellationError {
                return
            } catch {
                guard !Task.isCancelled else { return }
                loadError = error.localizedDescription
            }
        }
    }
}

struct AgentMacMediaLightboxView: View {
    let pane: PaneKey
    let items: [AgentMediaRef]
    let initialIndex: Int
    let chrome: ChromePalette
    let store: AgentStreamStore
    let onQuickLook: (AgentMediaRef) -> Void
    let onClose: () -> Void

    @State private var currentIndex: Int
    @State private var loadedData: AgentMediaLoader.LoadedMedia? = nil
    @State private var fullImage: NSImage? = nil
    @State private var scale: CGFloat = 1.0
    @State private var gestureBaseScale: CGFloat = 1.0
    @State private var offset: CGSize = .zero
    @State private var dragStart: CGSize = .zero
    @State private var errorMsg: String? = nil

    /// Decodes raster image bytes with a strict pixel dimension bound, immediate decompression
    /// (`kCGImageSourceShouldCacheImmediately`), and EXIF orientation applied. Returns `nil` when
    /// ImageIO cannot supply dimensions or produce a bounded transformed decode.
    nonisolated static func decodeFullCGImage(from data: Data, maxDimension: Int = 8192) -> CGImage? {
        guard !data.isEmpty, maxDimension > 0 else { return nil }
        let sourceOptions: [CFString: Any] = [
            kCGImageSourceShouldCache: false,
        ]
        guard let source = CGImageSourceCreateWithData(data as CFData, sourceOptions as CFDictionary),
              CGImageSourceGetCount(source) > 0 else {
            return nil
        }

        let props = CGImageSourceCopyPropertiesAtIndex(source, 0, nil) as? [CFString: Any]
        let width = (props?[kCGImagePropertyPixelWidth] as? NSNumber)?.intValue ?? 0
        let height = (props?[kCGImagePropertyPixelHeight] as? NSNumber)?.intValue ?? 0
        let largestEdge = max(width, height)
        guard largestEdge > 0 else { return nil }

        let clamped = max(1, min(largestEdge, maxDimension))
        let thumbOptions: [CFString: Any] = [
            kCGImageSourceCreateThumbnailFromImageAlways: true,
            kCGImageSourceCreateThumbnailWithTransform: true,
            kCGImageSourceShouldCacheImmediately: true,
            kCGImageSourceThumbnailMaxPixelSize: clamped,
        ]
        return CGImageSourceCreateThumbnailAtIndex(source, 0, thumbOptions as CFDictionary)
    }

    /// Production async lightbox decode path: always dispatches `decoder` off the main actor.
    static func decodeImageOffMainThread(
        _ data: Data,
        maxDimension: Int = 8192,
        decoder: @escaping @Sendable (Data, Int) -> CGImage? = { decodeFullCGImage(from: $0, maxDimension: $1) }
    ) async -> CGImage? {
        await Task.detached(priority: .userInitiated) {
            decoder(data, maxDimension)
        }.value
    }

    /// Maps a validated raster MIME type to its `NSPasteboard.PasteboardType`.
    nonisolated static func pasteboardType(forMimeType mimeType: String) -> NSPasteboard.PasteboardType? {
        switch mimeType.lowercased() {
        case "image/png":
            return .png
        case "image/jpeg", "image/jpg":
            return NSPasteboard.PasteboardType(UTType.jpeg.identifier)
        case "image/webp":
            return NSPasteboard.PasteboardType(UTType.webP.identifier)
        case "image/gif":
            return NSPasteboard.PasteboardType(UTType.gif.identifier)
        case "image/heic":
            return NSPasteboard.PasteboardType(UTType.heic.identifier)
        default:
            return nil
        }
    }

    struct ImageCopyToken: Equatable, Sendable {
        let id: UInt64
        let initialChangeCount: Int
    }

    @MainActor
    private static let latestCopyTokenByPasteboard = NSMapTable<NSPasteboard, NSNumber>.weakToStrongObjects()
    @MainActor
    private static var nextCopyTokenID: UInt64 = 0

    /// Captures a monotonic request token and the pasteboard's current `changeCount` synchronously
    /// when Copy is invoked so an older async fetch/transcode never overwrites a newer copy.
    @MainActor
    static func beginImageCopy(on pasteboard: NSPasteboard = .general) -> ImageCopyToken {
        nextCopyTokenID &+= 1
        let id = nextCopyTokenID
        latestCopyTokenByPasteboard.setObject(NSNumber(value: id), forKey: pasteboard)
        return ImageCopyToken(id: id, initialChangeCount: pasteboard.changeCount)
    }

    @MainActor
    static func isImageCopyCurrent(_ token: ImageCopyToken, on pasteboard: NSPasteboard = .general) -> Bool {
        latestCopyTokenByPasteboard.object(forKey: pasteboard)?.uint64Value == token.id
            && pasteboard.changeCount == token.initialChangeCount
    }

    nonisolated static func transcodeToPNG(_ data: Data) -> Data? {
        guard let cg = decodeFullCGImage(from: data, maxDimension: 16384) else {
            return nil
        }
        let out = NSMutableData()
        guard let dest = CGImageDestinationCreateWithData(out, UTType.png.identifier as CFString, 1, nil) else {
            return nil
        }
        CGImageDestinationAddImage(dest, cg, nil)
        guard CGImageDestinationFinalize(dest) else { return nil }
        return out as Data
    }

    /// Copies the validated original encoded image bytes without downsampling through the preview
    /// bitmap. For non-PNG formats, prepares a PNG representation off the main thread before writing
    /// both types together so neither Copy nor Paste blocks the main thread. Skips writing if a newer
    /// image copy superseded `token` or any external write advanced `pasteboard.changeCount`.
    @discardableResult
    @MainActor
    static func copyOriginalImageToPasteboard(
        data: Data,
        mimeType: String,
        pasteboard: NSPasteboard = .general,
        token: ImageCopyToken? = nil,
        transcoder: @escaping @Sendable (Data) -> Data? = { transcodeToPNG($0) }
    ) async -> Bool {
        guard !data.isEmpty, let pbType = pasteboardType(forMimeType: mimeType) else {
            return false
        }
        let effectiveToken = token ?? beginImageCopy(on: pasteboard)
        guard isImageCopyCurrent(effectiveToken, on: pasteboard) else {
            return false
        }
        let preparedPNG: Data?
        if pbType == .png {
            preparedPNG = nil
        } else {
            preparedPNG = await Task.detached(priority: .userInitiated) {
                transcoder(data)
            }.value
        }
        guard isImageCopyCurrent(effectiveToken, on: pasteboard) else {
            return false
        }
        pasteboard.clearContents()
        let item = NSPasteboardItem()
        item.setData(data, forType: pbType)
        if let preparedPNG, pbType != .png {
            item.setData(preparedPNG, forType: .png)
        }
        return pasteboard.writeObjects([item])
    }

    init(
        pane: PaneKey,
        items: [AgentMediaRef],
        initialIndex: Int,
        chrome: ChromePalette,
        store: AgentStreamStore,
        onQuickLook: @escaping (AgentMediaRef) -> Void,
        onClose: @escaping () -> Void
    ) {
        self.pane = pane
        self.items = items
        self.initialIndex = initialIndex
        self.chrome = chrome
        self.store = store
        self.onQuickLook = onQuickLook
        self.onClose = onClose
        _currentIndex = State(initialValue: min(max(0, initialIndex), max(0, items.count - 1)))
    }

    private var currentMedia: AgentMediaRef? {
        items.indices.contains(currentIndex) ? items[currentIndex] : nil
    }

    var body: some View {
        VStack(spacing: 0) {
            if let media = currentMedia {
                HStack(spacing: 12) {
                    Text(media.displayTitle)
                        .font(.system(size: 13, weight: .semibold))
                        .foregroundStyle(Color(nsColor: chrome.contentPrimary))
                        .lineLimit(1)
                    if let img = fullImage {
                        Text("\(Int(img.size.width))×\(Int(img.size.height))")
                            .font(.system(size: 11.5).monospacedDigit())
                            .foregroundStyle(Color(nsColor: chrome.contentTertiary))
                    }
                    Spacer()
                    if items.count > 1 {
                        Text("\(currentIndex + 1) / \(items.count)")
                            .font(.system(size: 11.5).monospacedDigit())
                            .foregroundStyle(Color(nsColor: chrome.contentSecondary))
                        Button { step(-1) } label: {
                            Image(systemName: "chevron.left")
                        }
                        .keyboardShortcut(.leftArrow, modifiers: [])
                        Button { step(1) } label: {
                            Image(systemName: "chevron.right")
                        }
                        .keyboardShortcut(.rightArrow, modifiers: [])
                    }
                    Button {
                        scale = max(0.5, scale - 0.25)
                        gestureBaseScale = scale
                    } label: {
                        Image(systemName: "minus.magnifyingglass")
                    }
                    .keyboardShortcut("-", modifiers: .command)
                    Button {
                        scale = 1.0
                        gestureBaseScale = 1.0
                        offset = .zero
                        dragStart = .zero
                    } label: {
                        Text("\(Int((scale * 100).rounded()))%")
                            .font(.system(size: 11.5).monospacedDigit())
                    }
                    .keyboardShortcut("0", modifiers: .command)
                    Button {
                        scale = min(5.0, scale + 0.25)
                        gestureBaseScale = scale
                    } label: {
                        Image(systemName: "plus.magnifyingglass")
                    }
                    .keyboardShortcut("+", modifiers: .command)
                    Divider().frame(height: 14)
                    Button("Copy") { copyCurrentImage() }
                    Button("Save…") { saveCurrentImage(media: media) }
                    Button("Quick Look") { onQuickLook(media) }
                        .keyboardShortcut(.space, modifiers: [])
                    Button("Done", action: onClose)
                        .keyboardShortcut(.escape, modifiers: [])
                }
                .padding(.horizontal, 16)
                .padding(.vertical, 10)
                .background(Color(nsColor: chrome.surface))

                Divider().overlay { Color(nsColor: chrome.stroke) }

                ZStack {
                    Color(nsColor: chrome.canvas)
                    if let fullImage {
                        Image(nsImage: fullImage)
                            .resizable()
                            .aspectRatio(contentMode: .fit)
                            .scaleEffect(scale)
                            .offset(offset)
                            .gesture(
                                DragGesture()
                                    .onChanged { val in
                                        offset = CGSize(
                                            width: dragStart.width + val.translation.width,
                                            height: dragStart.height + val.translation.height
                                        )
                                    }
                                    .onEnded { _ in dragStart = offset }
                            )
                            .gesture(
                                MagnifyGesture()
                                    .onChanged { val in
                                        scale = min(5.0, max(0.5, gestureBaseScale * val.magnification))
                                    }
                                    .onEnded { _ in
                                        gestureBaseScale = scale
                                    }
                            )
                            .padding(24)
                    } else if let errorMsg {
                        Text(errorMsg)
                            .font(.system(size: 13))
                            .foregroundStyle(Color(nsColor: chrome.danger))
                    } else {
                        ProgressView()
                    }
                }
                .frame(maxWidth: .infinity, maxHeight: .infinity)
                .task(id: media.versionKey) {
                    loadedData = nil
                    fullImage = nil
                    errorMsg = nil
                    scale = 1.0
                    gestureBaseScale = 1.0
                    offset = .zero
                    dragStart = .zero
                    let scope = store.mediaScope(for: pane, media: media)
                    let fetcher = store.mediaFetcher(for: pane)
                    do {
                        let loaded = try await AgentMediaLoader.shared.loadOriginalData(scope: scope, fetcher: fetcher)
                        guard !Task.isCancelled else { return }
                        let decodedCG = await Self.decodeImageOffMainThread(loaded.data)
                        guard !Task.isCancelled else { return }
                        loadedData = loaded
                        if let decodedCG {
                            fullImage = NSImage(
                                cgImage: decodedCG,
                                size: NSSize(width: decodedCG.width, height: decodedCG.height)
                            )
                        } else {
                            errorMsg = "Could not decode image."
                        }
                    } catch is CancellationError {
                        return
                    } catch {
                        guard !Task.isCancelled else { return }
                        errorMsg = error.localizedDescription
                    }
                }
            }
        }
        .frame(minWidth: 720, minHeight: 520)
    }

    private func step(_ delta: Int) {
        guard !items.isEmpty else { return }
        currentIndex = (currentIndex + delta + items.count) % items.count
    }

    private func copyCurrentImage() {
        guard let loadedData else { return }
        let data = loadedData.data
        let mimeType = loadedData.mimeType
        let token = Self.beginImageCopy()
        Task {
            _ = await Self.copyOriginalImageToPasteboard(data: data, mimeType: mimeType, token: token)
        }
    }

    static let imageSaveQueue = DispatchQueue(
        label: "com.thurm.agent-media-image-save",
        qos: .userInitiated
    )

    static func saveImageOptions(for media: AgentMediaRef) -> FilePanelService.SaveOptions {
        FilePanelService.SaveOptions(
            canCreateDirectories: true,
            nameFieldStringValue: media.displayTitle
        )
    }

    static func enqueueImageSave(
        data: Data,
        to destination: URL,
        queue: DispatchQueue = imageSaveQueue,
        writer: @escaping @Sendable (Data, URL) throws -> Void = { data, url in
            try data.write(to: url, options: .atomic)
        }
    ) {
        queue.async {
            try? writer(data, destination)
        }
    }

    static func presentSaveImagePanel(
        for media: AgentMediaRef,
        data: Data,
        using filePanelService: FilePanelService = .shared,
        window: NSWindow? = nil,
        queue: DispatchQueue = imageSaveQueue,
        writer: @escaping @Sendable (Data, URL) throws -> Void = { data, url in
            try data.write(to: url, options: .atomic)
        }
    ) {
        filePanelService.save(options: saveImageOptions(for: media), window: window) { dest in
            guard let dest else { return }
            enqueueImageSave(data: data, to: dest, queue: queue, writer: writer)
        }
    }

    private func saveCurrentImage(media: AgentMediaRef) {
        guard let data = loadedData?.data else { return }
        Self.presentSaveImagePanel(for: media, data: data)
    }
}

// MARK: - Pinned Bottom Stack (NeedsInput, Queue, Composer)

private struct AgentMacNeedsInputCard: View {
    let pane: PaneKey
    let agentName: String
    let tailLines: String?
    let loading: Bool
    let submittingOptionKey: String?
    let chrome: ChromePalette
    let typography: AgentChatTypography
    let onSelectOption: (String) -> Void

    private var parsedPrompt: TUIApprovalPrompt? {
        guard let tailLines, !tailLines.isEmpty else { return nil }
        return TUIApprovalPrompt.parse(tailLines)
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            HStack(spacing: 8) {
                Circle()
                    .fill(Color(nsColor: chrome.warning))
                    .frame(width: 7, height: 7)
                Text("\(agentName) is waiting for input")
                    .font(.system(size: typography.notice, weight: .semibold))
                    .foregroundStyle(Color(nsColor: chrome.contentPrimary))
                Spacer()
            }

            if let parsed = parsedPrompt {
                if !parsed.context.isEmpty {
                    Text(parsed.context)
                        .font(.system(size: typography.codeBlock, design: .monospaced))
                        .foregroundStyle(Color(nsColor: chrome.contentSecondary))
                        .lineLimit(8)
                        .textSelection(.enabled)
                }
                if !parsed.options.isEmpty {
                    VStack(alignment: .leading, spacing: 5) {
                        ForEach(parsed.options) { opt in
                            Button {
                                onSelectOption(opt.key)
                            } label: {
                                HStack(spacing: 8) {
                                    Text(opt.key)
                                        .font(.system(size: typography.metadata, weight: .semibold).monospacedDigit())
                                        .foregroundStyle(Color(nsColor: opt.isSelected ? chrome.accent : chrome.contentSecondary))
                                        .frame(width: 18, height: 18)
                                        .background(
                                            RoundedRectangle(cornerRadius: 4, style: .continuous)
                                                .fill(Color(nsColor: chrome.control))
                                        )
                                    Text(opt.label)
                                        .font(.system(size: typography.notice, weight: opt.isSelected ? .medium : .regular))
                                        .foregroundStyle(Color(nsColor: chrome.contentPrimary))
                                    Spacer()
                                    if submittingOptionKey == opt.key {
                                        ProgressView().controlSize(.mini)
                                    }
                                }
                                .padding(.horizontal, 8)
                                .padding(.vertical, 5)
                                .background(
                                    RoundedRectangle(cornerRadius: 7, style: .continuous)
                                        .fill(Color(nsColor: chrome.surface))
                                )
                                .overlay {
                                    RoundedRectangle(cornerRadius: 7, style: .continuous)
                                        .strokeBorder(Color(nsColor: chrome.stroke), lineWidth: 0.5)
                                }
                            }
                            .buttonStyle(.plain)
                            .disabled(submittingOptionKey != nil)
                        }
                    }
                }
            } else if loading {
                HStack(spacing: 6) {
                    ProgressView().controlSize(.mini)
                    Text("Reading prompt…")
                        .font(.system(size: 12))
                        .foregroundStyle(Color(nsColor: chrome.contentTertiary))
                }
            }
        }
        .padding(12)
        .background(
            RoundedRectangle(cornerRadius: 12, style: .continuous)
                .fill(Color(nsColor: chrome.surfaceRaised))
        )
        .overlay {
            RoundedRectangle(cornerRadius: 12, style: .continuous)
                .strokeBorder(Color(nsColor: chrome.stroke), lineWidth: 0.5)
        }
    }
}

/// Pure policies for quick slash command draft safety, `$skill` token matching, and send button contrast.
enum AgentChatQuickCommandPolicy {
    @MainActor
    @discardableResult
    static func apply(
        command: String,
        to draft: ComposerDraftState,
        confirmReplace: () -> Bool
    ) -> Bool {
        let hasUnsent = !draft.draftText.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
            || !draft.attachments.isEmpty
        if hasUnsent && !confirmReplace() {
            return false
        }
        draft.replaceDraft(text: command + " ")
        return true
    }
}

enum AgentSkillAutocompleteMatcher: Sendable {
    struct Match: Equatable, Sendable {
        let replaceRange: NSRange
        let query: String
    }

    private static func isSkillScalar(_ scalar: Unicode.Scalar) -> Bool {
        CharacterSet.alphanumerics.contains(scalar) || scalar == "_" || scalar == "-"
    }

    nonisolated static func match(in text: String, cursorUTF16: Int) -> Match? {
        let ns = text as NSString
        let clampedCursor = min(max(0, cursorUTF16), ns.length)
        let prefix = ns.substring(to: clampedCursor)
        guard let dollarRange = prefix.range(of: "$", options: .backwards) else { return nil }
        let afterDollar = String(prefix[dollarRange.upperBound...])
        let validBoundary = dollarRange.lowerBound == prefix.startIndex
            || prefix[prefix.index(before: dollarRange.lowerBound)].isWhitespace
        guard validBoundary, !afterDollar.contains(where: \.isWhitespace) else { return nil }
        guard afterDollar.unicodeScalars.allSatisfy(isSkillScalar) else { return nil }

        let utf16Start = prefix[..<dollarRange.lowerBound].utf16.count
        var utf16End = clampedCursor
        let suffix = ns.substring(from: clampedCursor)
        for scalar in suffix.unicodeScalars {
            guard isSkillScalar(scalar) else { break }
            utf16End += scalar.utf16.count
        }
        return Match(
            replaceRange: NSRange(location: utf16Start, length: utf16End - utf16Start),
            query: afterDollar
        )
    }
}

enum AgentChatComposerStyle: Sendable {
    nonisolated static func rgba(from color: NSColor, fallback: ChromeRGBA = ChromeRGBA(0x007AFF)) -> ChromeRGBA {
        guard let srgb = color.usingColorSpace(.sRGB) ?? color.usingColorSpace(.deviceRGB) else {
            return fallback
        }
        return ChromeRGBA(
            red: Double(srgb.redComponent),
            green: Double(srgb.greenComponent),
            blue: Double(srgb.blueComponent),
            alpha: Double(srgb.alphaComponent)
        )
    }

    nonisolated static func sendButtonForegroundRGBA(
        accent: ChromeRGBA,
        chromeColors: ChromeColors,
        increasedContrast: Bool? = nil
    ) -> ChromeRGBA {
        chromeColors.readableRGBA(
            ChromeRGBA(0xFFFFFF),
            on: accent,
            minimumContrast: 4.5,
            increasedContrast: increasedContrast
        )
    }

    nonisolated static func sendButtonForeground(
        accent: NSColor,
        chromeColors: ChromeColors,
        increasedContrast: Bool? = nil
    ) -> Color {
        let accentRGBA = chromeColors.accent ?? rgba(from: accent)
        return Color(chrome: sendButtonForegroundRGBA(
            accent: accentRGBA,
            chromeColors: chromeColors,
            increasedContrast: increasedContrast
        ))
    }
}

/// Docked T3-style multi-item follow-up queue tray (`QueuedRunsControl` cadence) placed flush
/// above the unified composer card.
private struct AgentMacQueueTrayView: View {
    let queue: AgentPanePromptQueue
    let isHostConnected: Bool
    let canSendNow: Bool
    let canResume: Bool
    let chrome: ChromePalette
    let typography: AgentChatTypography
    let onPause: () -> Void
    let onResume: () -> Void
    let onClear: () -> Void
    let onDismissUnconfirmed: () -> Void
    let onSendNow: (UUID) -> Void
    let onSaveEdit: (UUID, String) -> Bool
    let onEditingChanged: (Bool) -> Void
    let onMove: (UUID, AgentQueueMove) -> Void
    let onRemove: (UUID) -> Void

    @State private var editingID: UUID? = nil
    @State private var editingText: String = ""

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            if let unconfirmed = queue.unconfirmedDeliveryMessage {
                HStack(spacing: 8) {
                    Image(systemName: "questionmark.circle.fill")
                        .font(.system(size: typography.caption, weight: .semibold))
                        .foregroundStyle(Color(nsColor: chrome.warning))
                    Text(unconfirmed)
                        .font(.system(size: typography.caption))
                        .foregroundStyle(Color(nsColor: chrome.contentPrimary))
                        .lineLimit(2)
                    Spacer()
                    Button(action: onDismissUnconfirmed) {
                        Image(systemName: "xmark")
                            .font(.system(size: 10, weight: .medium))
                            .foregroundStyle(Color(nsColor: chrome.contentTertiary))
                    }
                    .buttonStyle(.plain)
                    .accessibilityLabel("Dismiss unconfirmed delivery notice")
                }
            }

            if !queue.items.isEmpty {
                HStack(spacing: 8) {
                    Image(systemName: queue.isPaused ? "pause.circle.fill" : "clock")
                        .font(.system(size: typography.caption, weight: .semibold))
                        .foregroundStyle(Color(nsColor: queue.isPaused ? chrome.warning : chrome.accent))

                    Text(queue.isPaused
                         ? (queue.pauseReason?.label ?? "Queue paused")
                         : "\(queue.items.count) queued follow-up\(queue.items.count == 1 ? "" : "s")")
                        .font(.system(size: typography.metadata, weight: .semibold))
                        .foregroundStyle(Color(nsColor: queue.isPaused ? chrome.warning : chrome.contentSecondary))
                        .lineLimit(1)

                    Text("\(queue.items.count)/\(AgentPanePromptQueue.maxItems)")
                        .font(.system(size: typography.scaled(10), weight: .medium).monospacedDigit())
                        .foregroundStyle(Color(nsColor: chrome.contentTertiary))
                        .padding(.horizontal, 5)
                        .padding(.vertical, 1)
                        .background(
                            Capsule().fill(Color(nsColor: chrome.control))
                        )

                    Spacer()

                    let resumeDisabled = queue.isPaused && !canResume
                    Button(queue.isPaused ? "Resume" : "Pause", action: queue.isPaused ? onResume : onPause)
                        .font(.system(size: typography.caption, weight: .semibold))
                        .foregroundStyle(Color(nsColor: resumeDisabled
                            ? chrome.contentDisabled
                            : (queue.isPaused ? chrome.accent : chrome.contentSecondary)))
                        .buttonStyle(.plain)
                        .disabled(resumeDisabled)

                    Button("Clear", action: onClear)
                        .font(.system(size: typography.caption, weight: .medium))
                        .foregroundStyle(Color(nsColor: chrome.contentTertiary))
                        .buttonStyle(.plain)
                }

                ScrollView {
                    VStack(alignment: .leading, spacing: 4) {
                        ForEach(Array(queue.items.enumerated()), id: \.element.id) { idx, item in
                            queuedRow(index: idx, item: item)
                        }
                    }
                }
                .frame(height: min(132, CGFloat(queue.items.count) * max(36, typography.activity + 22)))
                .scrollBounceBehavior(.basedOnSize)
            }
        }
        .padding(.horizontal, 12)
        .padding(.vertical, 8)
        .background(
            UnevenRoundedRectangle(
                topLeadingRadius: 12,
                bottomLeadingRadius: 0,
                bottomTrailingRadius: 0,
                topTrailingRadius: 12,
                style: .continuous
            )
            .fill(Color(nsColor: chrome.surfaceRaised))
        )
        .overlay {
            UnevenRoundedRectangle(
                topLeadingRadius: 12,
                bottomLeadingRadius: 0,
                bottomTrailingRadius: 0,
                topTrailingRadius: 12,
                style: .continuous
            )
            .strokeBorder(Color(nsColor: chrome.stroke), lineWidth: 0.5)
        }
        .onChange(of: isHostConnected) { _, connected in
            if connected, editingID != nil {
                onEditingChanged(true)
            }
        }
        .onChange(of: queue.items) { _, items in
            if let currentEditing = editingID, !items.contains(where: { $0.id == currentEditing }) {
                editingID = nil
                editingText = ""
                onEditingChanged(false)
            }
        }
        .onDisappear {
            if editingID != nil {
                editingID = nil
                editingText = ""
                onEditingChanged(false)
            }
        }
    }

    @ViewBuilder
    private func queuedRow(index: Int, item: AgentQueuedPrompt) -> some View {
        let isEditing = editingID == item.id
        HStack(spacing: 8) {
            Text("\(index + 1)")
                .font(.system(size: typography.scaled(10), weight: .semibold).monospacedDigit())
                .foregroundStyle(Color(nsColor: chrome.contentTertiary))
                .frame(width: 16, height: 16)
                .background(
                    Circle().fill(Color(nsColor: chrome.control))
                )

            if isEditing {
                TextField("Edit queued prompt…", text: $editingText)
                    .textFieldStyle(.plain)
                    .font(.system(size: typography.activity))
                    .foregroundStyle(Color(nsColor: chrome.contentPrimary))
                    .padding(.horizontal, 6)
                    .padding(.vertical, 3)
                    .background(
                        RoundedRectangle(cornerRadius: 6, style: .continuous)
                            .fill(Color(nsColor: chrome.surface))
                    )
                    .overlay {
                        RoundedRectangle(cornerRadius: 6, style: .continuous)
                            .strokeBorder(Color(nsColor: chrome.accent), lineWidth: 0.75)
                    }
                    .onSubmit {
                        commitInlineEdit(for: item.id)
                    }

                Button("Save") {
                    commitInlineEdit(for: item.id)
                }
                .font(.system(size: typography.caption, weight: .semibold))
                .foregroundStyle(Color(nsColor: chrome.accent))
                .buttonStyle(.plain)

                Button("Cancel") {
                    editingID = nil
                    editingText = ""
                    onEditingChanged(false)
                }
                .font(.system(size: typography.caption, weight: .medium))
                .foregroundStyle(Color(nsColor: chrome.contentTertiary))
                .buttonStyle(.plain)
            } else {
                HStack(spacing: 6) {
                    Text(item.text.isEmpty ? "\(item.attachments.count) image(s)" : item.text)
                        .font(.system(size: typography.activity))
                        .foregroundStyle(Color(nsColor: chrome.contentPrimary))
                        .lineLimit(1)
                        .truncationMode(.tail)
                    if !item.attachments.isEmpty && !item.text.isEmpty {
                        Label("\(item.attachments.count)", systemImage: "photo")
                            .font(.system(size: typography.scaled(10), weight: .medium))
                            .foregroundStyle(Color(nsColor: chrome.contentTertiary))
                    }
                }
                .frame(maxWidth: .infinity, alignment: .leading)

                if queue.items.count > 1 {
                    Menu {
                        Button("Move up") { onMove(item.id, .up) }.disabled(index == 0)
                        Button("Move down") { onMove(item.id, .down) }.disabled(index == queue.items.count - 1)
                    } label: {
                        Image(systemName: "arrow.up.arrow.down")
                    }
                    .menuStyle(.borderlessButton)
                    .menuIndicator(.hidden)
                    .fixedSize()
                    .accessibilityLabel("Reorder follow-up \(index + 1)")
                }
                Button("Send now") {
                    onSendNow(item.id)
                }
                .font(.system(size: typography.caption, weight: .medium))
                .foregroundStyle(Color(nsColor: canSendNow ? chrome.accent : chrome.contentDisabled))
                .buttonStyle(.plain)
                .disabled(!canSendNow)

                Button("Edit") {
                    onEditingChanged(true)
                    editingID = item.id
                    editingText = item.text
                }
                .font(.system(size: typography.caption, weight: .medium))
                .foregroundStyle(Color(nsColor: chrome.contentSecondary))
                .buttonStyle(.plain)

                Button {
                    onRemove(item.id)
                } label: {
                    Image(systemName: "xmark")
                        .font(.system(size: 10, weight: .medium))
                        .foregroundStyle(Color(nsColor: chrome.contentTertiary))
                        .frame(width: 18, height: 18)
                        .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .accessibilityLabel("Remove queued follow-up \(index + 1)")
                .help("Remove queued follow-up")
            }
        }
        .padding(.horizontal, 6)
        .padding(.vertical, 4)
        .background(
            RoundedRectangle(cornerRadius: 7, style: .continuous)
                .fill(Color(nsColor: chrome.surface).opacity(0.6))
        )
    }

    private func commitInlineEdit(for id: UUID) {
        guard onSaveEdit(id, editingText) else { return }
        editingID = nil
        editingText = ""
        onEditingChanged(false)
    }
}

// MARK: - Native Composer (`NSTextView` with Enter / Shift+Enter / IME / @file / /slash / $skill / Paste)

struct AgentSkillHint: Identifiable, Equatable, Sendable {
    let skill: String
    let summary: String
    var id: String { skill }
}

struct AgentChatHandoffMenu: View {
    let pane: PaneKey
    var compact = false

    @State private var enabled = false

    var isAvailable: Bool {
        AgentStreamStore.shared.isConnected(pane.host) && SessionManager.shared.supportsAgentChat(for: pane)
    }

    func availability(core: Core = .shared) -> some Publisher<Bool, Never> {
        let hostChanges = core.connectionDidChange
            .filter { [pane] in $0 == pane.host }
            .map { _ in () }
        return SessionManager.shared.chatSourceChanges(for: pane)
            .merge(with: hostChanges)
            .map { isAvailable }
            .removeDuplicates()
    }

    func sheetModel(for mode: WireHandoffMode) -> HandOffSheetModel? {
        guard isAvailable else { return nil }
        return HandOffSheetModel(sourcePane: pane, mode: mode)
    }

    func worktreeSheetModel() -> HandOffSheetModel? {
        guard let model = sheetModel(for: .continue) else { return nil }
        model.createNewWorktree = true
        model.loadProjectTrustIfNeeded()
        return model
    }

    var body: some View {
        Menu {
            ForEach([WireHandoffMode.continue, .review], id: \.rawValue) { mode in
                Button("\(mode.label)…") {
                    guard let model = sheetModel(for: mode) else { return }
                    CrossAgentHandoffCoordinator.shared.showHandOffSheet(model)
                }
            }
            Divider()
            Button("Fork in Worktree…") {
                guard let model = worktreeSheetModel() else { return }
                CrossAgentHandoffCoordinator.shared.showHandOffSheet(model)
            }
        } label: {
            HStack(spacing: 4) {
                Image(systemName: "arrow.triangle.branch")
                    .font(.system(size: 11, weight: .medium))
                if !compact {
                    Text("Hand off").font(.system(size: 11.5, weight: .medium))
                }
            }
        }
        .menuStyle(.borderlessButton)
        .menuIndicator(compact ? .hidden : .visible)
        .fixedSize()
        .disabled(!enabled)
        .onReceive(availability()) { enabled = $0 }
        .help("Continue, review, or fork this chat in a new worktree")
    }
}

private struct AgentMacComposerView: View {
    let pane: PaneKey
    let agentName: String
    let isAgentAvailable: Bool
    let isWorking: Bool
    let isSending: Bool
    let blocked: Bool
    let supportsStop: Bool
    let acpState: AcpSessionState?
    let hasQueuedTrayDocked: Bool
    let canUseWorktree: Bool
    let hasCurrentEpochOptions: Bool
    @Bindable var launcherState: AgentLauncherState
    let chrome: ChromePalette
    let chromeColors: ChromeColors
    let typography: AgentChatTypography
    let store: AgentStreamStore
    @Bindable var draftState: ComposerDraftState
    let focusToken: Int
    let onRegisterTextView: @MainActor (NSTextView?) -> Void
    let onFocusPane: @MainActor () -> Void
    let onError: @MainActor (String) -> Void
    let onSend: @MainActor () -> Void
    let onSecondary: @MainActor (AcpSessionState, AcpPromptLane) -> Void
    let onInterrupt: @MainActor () -> Void
    let onQuickSlashCommand: @MainActor (String) -> Void
    let onQuickLookAttachment: @MainActor (AgentPendingAttachment) -> Void

    @State private var composerHeight: CGFloat = 24
    @State private var autocompleteMode: AutocompleteMode? = nil
    @State private var pathSuggestions: [AgentPathSuggestion] = []
    @State private var selectedSuggestionIndex = 0
    @State private var searchWorkItem: DispatchWorkItem? = nil

    private enum AutocompleteMode: Equatable {
        case file(range: NSRange, query: String)
        case slash(query: String)
        case skill(range: NSRange, query: String)
    }

    private static let slashCommands: [AgentSlashHint] = [
        AgentSlashHint(command: "/model", summary: "Switch or inspect active model"),
        AgentSlashHint(command: "/plan", summary: "Toggle or request planning mode"),
        AgentSlashHint(command: "/compact", summary: "Compact transcript summary"),
        AgentSlashHint(command: "/clear", summary: "Clear conversation context"),
        AgentSlashHint(command: "/status", summary: "Show session status"),
        AgentSlashHint(command: "/review", summary: "Review recent changes"),
        AgentSlashHint(command: "/help", summary: "Show agent help"),
    ]

    private static let skillHints: [AgentSkillHint] = [
        AgentSkillHint(skill: "$plan", summary: "Design a step-by-step plan before editing"),
        AgentSkillHint(skill: "$review", summary: "Audit diff for bugs and regressions"),
        AgentSkillHint(skill: "$test", summary: "Write and run targeted tests"),
        AgentSkillHint(skill: "$debug", summary: "Trace root cause and verify fix"),
        AgentSkillHint(skill: "$refactor", summary: "Simplify structure without behavior change"),
        AgentSkillHint(skill: "$docs", summary: "Update documentation and examples"),
    ]

    private var filteredSlashHints: [AgentSlashHint] {
        guard case .slash(let query) = autocompleteMode else { return [] }
        if query.isEmpty { return Self.slashCommands }
        let q = "/" + query.lowercased()
        return Self.slashCommands.filter { $0.command.hasPrefix(q) }
    }

    private var filteredSkillHints: [AgentSkillHint] {
        guard case .skill(_, let query) = autocompleteMode else { return [] }
        if query.isEmpty { return Self.skillHints }
        let q = "$" + query.lowercased()
        return Self.skillHints.filter { $0.skill.hasPrefix(q) }
    }

    private var activeSuggestionCount: Int {
        switch autocompleteMode {
        case .file: pathSuggestions.count
        case .slash: filteredSlashHints.count
        case .skill: filteredSkillHints.count
        case nil: 0
        }
    }

    private var isAutocompleteOpen: Bool {
        activeSuggestionCount > 0
    }

    private var hasDraftContent: Bool {
        !draftState.draftText.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty || !draftState.attachments.isEmpty
    }

    private var canSend: Bool {
        guard draftState.recoveryLimitMessage == nil else { return false }
        if isAgentAvailable {
            return !blocked && !isSending && hasDraftContent
        }
        return AgentChatLauncherEligibility.canStart(
            isLaunching: launcherState.isLaunching,
            selectedOptionAvailable: launcherState.selectedOption?.available == true,
            hasAttachments: !draftState.attachments.isEmpty,
            workspaceMode: launcherState.workspaceMode,
            canUseWorktree: canUseWorktree,
            hasCurrentEpochOptions: hasCurrentEpochOptions,
            modeSupported: launcherState.isSelectedModeSupported
        )
    }

    private var isTurnRunning: Bool {
        isWorking || acpState?.turnActive == true
    }

    private var sendCopy: (title: String, symbol: String, help: String, placeholder: String) {
        AgentChatAcpPolicy.composerSendCopy(
            isAgentAvailable: isAgentAvailable,
            isLaunching: launcherState.isLaunching,
            isWorking: isWorking,
            acpState: acpState,
            agentName: agentName
        )
    }

    private var placeholderText: String {
        if !isAgentAvailable {
            if let opt = launcherState.selectedOption {
                return "Start a chat with \(opt.name)…"
            }
            return "Select an agent above and type your first prompt…"
        }
        return sendCopy.placeholder
    }

    private var cardShape: UnevenRoundedRectangle {
        UnevenRoundedRectangle(
            topLeadingRadius: hasQueuedTrayDocked ? 0 : 14,
            bottomLeadingRadius: 14,
            bottomTrailingRadius: 14,
            topTrailingRadius: hasQueuedTrayDocked ? 0 : 14,
            style: .continuous
        )
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            if isAutocompleteOpen {
                autocompletePopover
            }

            VStack(alignment: .leading, spacing: 8) {
                if !draftState.attachments.isEmpty {
                    if !isAgentAvailable {
                        HStack(spacing: 6) {
                            Image(systemName: "photo.badge.exclamationmark")
                                .font(.system(size: typography.metadata))
                                .foregroundStyle(Color(nsColor: chrome.warning))
                            Text("Remove attached images to start a new agent, or launch first and attach them in the new chat.")
                                .font(.system(size: typography.caption))
                                .foregroundStyle(Color(nsColor: chrome.contentSecondary))
                        }
                    }
                    ScrollView(.horizontal) {
                        HStack(spacing: 8) {
                            ForEach(draftState.attachments) { att in
                                attachmentChip(att)
                            }
                        }
                        .padding(.horizontal, 2)
                    }
                    .scrollIndicators(.hidden)
                }

                ZStack(alignment: .topLeading) {
                    if draftState.draftText.isEmpty {
                        Text(placeholderText)
                            .font(.system(size: typography.composer))
                            .foregroundStyle(Color(nsColor: chrome.contentTertiary))
                            .padding(.top, 2)
                            .allowsHitTesting(false)
                    }
                    AgentMacComposerTextView(
                        text: $draftState.draftText,
                        measuredHeight: $composerHeight,
                        focusToken: focusToken,
                        isAutocompleteOpen: isAutocompleteOpen,
                        chrome: chrome,
                        typography: typography,
                        onRegisterTextView: onRegisterTextView,
                        onFocusPane: onFocusPane,
                        onSend: {
                            guard canSend else { return }
                            onSend()
                        },
                        onPasteImages: { dataList, urls in
                            attachPasted(dataList: dataList, urls: urls)
                        },
                        onAutocompleteCommand: { action in
                            handleAutocompleteAction(action)
                        },
                        onTextOrSelectionChanged: { text, selection in
                            updateAutocompleteTrigger(text: text, cursorLocation: selection.location)
                        }
                    )
                    .frame(height: min(max(composerHeight, typography.scaled(24)), typography.scaled(140)))
                }

                Rectangle()
                    .fill(Color(nsColor: chrome.stroke).opacity(0.65))
                    .frame(height: 0.5)

                if isAgentAvailable {
                    GeometryReader { geometry in
                        composerFooterRow(compact: geometry.size.width < 480,
                                          iconsOnly: geometry.size.width < typography.scaled(246))
                            .frame(width: geometry.size.width, height: geometry.size.height)
                            .lineLimit(1)
                    }
                    .frame(height: max(28, typography.caption + 14))
                } else {
                    composerFooterRow(compact: false, iconsOnly: false)
                }
            }
            .padding(.horizontal, 12)
            .padding(.top, 10)
            .padding(.bottom, 8)
            .background(
                cardShape.fill(Color(nsColor: chrome.surface))
            )
            .overlay {
                cardShape.strokeBorder(Color(nsColor: chrome.strokeStrong), lineWidth: 0.5)
            }
        }
    }

    private func composerFooterRow(compact: Bool, iconsOnly: Bool) -> some View {
        HStack(spacing: compact ? 5 : 8) {
            Button {
                pickImageFiles()
            } label: {
                Image(systemName: "plus")
                    .font(.system(size: 12.5, weight: .semibold))
                    .foregroundStyle(Color(nsColor: isAgentAvailable ? chrome.contentSecondary : chrome.contentDisabled))
                    .frame(width: 24, height: 24)
                    .background(
                        Circle().fill(Color(nsColor: chrome.surfaceRaised))
                    )
                    .overlay {
                        Circle().strokeBorder(Color(nsColor: chrome.stroke), lineWidth: 0.5)
                    }
            }
            .buttonStyle(.plain)
            .disabled(!isAgentAvailable)
            .help(isAgentAvailable ? "Attach image" : "Launch an agent to attach images")

            agentAndModelPill(compact: compact)

            if isAgentAvailable {
                AgentChatHandoffMenu(pane: pane, compact: compact)
                    .accessibilityLabel("Hand off")
                    .foregroundStyle(Color(nsColor: chrome.contentSecondary))
            }

            Spacer(minLength: 4)

            if let acpState, let lane = AgentChatWorkspacePolicy.secondaryDelivery(acp: acpState) {
                Menu {
                    Button(lane == .steer ? "Steer active turn" : "Interrupt and send") {
                        onSecondary(acpState, lane)
                    }
                } label: {
                    Image(systemName: "ellipsis.circle")
                        .accessibilityLabel("Other delivery options")
                }
                .menuStyle(.borderlessButton)
                .menuIndicator(.hidden)
                .fixedSize()
                .disabled(!canSend)
                .accessibilityLabel("Other delivery options")
                .help(lane == .steer ? "Steer active turn" : "Interrupt and send")
            }

            if isTurnRunning && supportsStop {
                Button(action: onInterrupt) {
                    Image(systemName: "stop.fill")
                    .font(.system(size: 9.5, weight: .bold))
                    .foregroundStyle(Color(nsColor: chrome.danger))
                    .padding(.horizontal, 9)
                    .padding(.vertical, 4)
                    .background(
                        Capsule().fill(Color(nsColor: chrome.danger).opacity(chrome.isDark ? 0.16 : 0.11))
                    )
                    .overlay {
                        Capsule().strokeBorder(Color(nsColor: chrome.danger).opacity(0.35), lineWidth: 0.5)
                    }
                }
                .buttonStyle(.plain)
                .disabled(blocked)
                .accessibilityLabel("Stop active agent turn")
                .help("Stop active agent turn")
            }

            Button(action: onSend) {
                HStack(spacing: 4) {
                    if !isAgentAvailable && launcherState.isLaunching {
                        ProgressView().controlSize(.mini)
                    } else {
                        Image(systemName: sendButtonSymbol)
                            .font(.system(size: 11.5, weight: .semibold))
                    }
                    if !iconsOnly {
                        Text(isSending ? "Sending…" : sendButtonTitle)
                            .font(.system(size: typography.caption, weight: .semibold))
                            .fixedSize()
                    }
                }
                .foregroundStyle(canSend
                    ? AgentChatComposerStyle.sendButtonForeground(accent: chrome.accent, chromeColors: chromeColors)
                    : Color(nsColor: chrome.contentDisabled))
                .padding(.horizontal, iconsOnly ? 8 : 11)
                .padding(.vertical, 5)
                .background(
                    Capsule().fill(Color(nsColor: canSend ? chrome.accent : chrome.control))
                )
            }
            .buttonStyle(.plain)
            .disabled(!canSend)
            .layoutPriority(1)
            .accessibilityLabel(isSending ? "Sending" : sendButtonTitle)
            .help(sendButtonHelp)
        }
    }

    private var sendButtonSymbol: String {
        sendCopy.symbol
    }

    private var sendButtonTitle: String {
        sendCopy.title
    }

    private var sendButtonHelp: String {
        sendCopy.help
    }

    @ViewBuilder
    private func agentAndModelPill(compact: Bool) -> some View {
        if isAgentAvailable {
            Menu {
                Button("/model — Switch model") { onQuickSlashCommand("/model") }
                Button("/plan — Plan mode") { onQuickSlashCommand("/plan") }
                Button("/compact — Compact transcript") { onQuickSlashCommand("/compact") }
                Divider()
                Button("/clear — Clear context") { onQuickSlashCommand("/clear") }
            } label: {
                if compact {
                    Image(systemName: "command")
                        .frame(width: 20, height: 22)
                } else {
                    Label(agentName, systemImage: "chevron.down")
                        .font(.system(size: typography.caption, weight: .medium))
                        .foregroundStyle(Color(nsColor: chrome.contentPrimary))
                        .lineLimit(1)
                        .padding(.horizontal, 8)
                        .padding(.vertical, 4)
                        .background(Color(nsColor: chrome.surfaceRaised), in: Capsule())
                }
            }
            .menuStyle(.borderlessButton)
            .menuIndicator(.hidden)
            .fixedSize()
            .accessibilityLabel("Quick agent commands")
            .help("Quick agent commands (/model, /plan, /compact)")
        } else {
            let labelText: String = {
                guard let opt = launcherState.selectedOption else { return "Select Agent" }
                var parts = [opt.name]
                if let model = launcherState.selectedModel, !model.isEmpty {
                    parts.append(model)
                }
                if launcherState.selectedMode != .standard {
                    parts.append(launcherState.selectedMode.displayLabel)
                }
                return parts.joined(separator: " · ")
            }()

            Menu {
                if !launcherState.options.isEmpty {
                    Section("Agent") {
                        ForEach(launcherState.options) { opt in
                            Button {
                                launcherState.selectPreset(opt.preset, host: pane.host)
                            } label: {
                                if launcherState.selectedOption?.preset == opt.preset {
                                    Label(opt.name, systemImage: "checkmark")
                                } else {
                                    Text(opt.available ? opt.name : "\(opt.name) (Unavailable)")
                                }
                            }
                            .disabled(!opt.available)
                        }
                    }
                }
                if !launcherState.availableModels.isEmpty {
                    Section("Model") {
                        Button("Default") { launcherState.selectModel(nil) }
                        ForEach(launcherState.availableModels, id: \.self) { model in
                            Button(model) { launcherState.selectModel(model) }
                        }
                    }
                }
                if launcherState.availableModes.count > 1 || !launcherState.isSelectedModeSupported {
                    Section("Mode") {
                        ForEach(launcherState.availableModes) { mode in
                            Button(mode.displayLabel) { launcherState.selectMode(mode) }
                        }
                    }
                }
            } label: {
                HStack(spacing: 5) {
                    Image(systemName: "sparkles")
                        .font(.system(size: 10.5, weight: .semibold))
                        .foregroundStyle(Color(nsColor: chrome.accent))
                    Text(labelText)
                        .font(.system(size: typography.caption, weight: .medium))
                        .foregroundStyle(Color(nsColor: chrome.contentPrimary))
                        .lineLimit(1)
                    Image(systemName: "chevron.down")
                        .font(.system(size: 8.5, weight: .semibold))
                        .foregroundStyle(Color(nsColor: chrome.contentTertiary))
                }
                .padding(.horizontal, 8)
                .padding(.vertical, 4)
                .background(
                    Capsule().fill(Color(nsColor: chrome.surfaceRaised))
                )
                .overlay {
                    Capsule().strokeBorder(Color(nsColor: chrome.stroke), lineWidth: 0.5)
                }
            }
            .menuStyle(.borderlessButton)
            .fixedSize()
            .disabled(launcherState.options.isEmpty || launcherState.isLaunching)
            .help("Choose agent, model, and mode")
        }
    }

    @ViewBuilder
    private var autocompletePopover: some View {
        VStack(alignment: .leading, spacing: 2) {
            switch autocompleteMode {
            case .file:
                ForEach(Array(pathSuggestions.prefix(8).enumerated()), id: \.element.id) { idx, item in
                    Button {
                        acceptSuggestion(at: idx)
                    } label: {
                        HStack(spacing: 8) {
                            Image(systemName: item.isDirectory ? "folder" : "doc.text")
                                .font(.system(size: 11.5))
                                .foregroundStyle(Color(nsColor: chrome.contentSecondary))
                            Text(item.path)
                                .font(.system(size: 12, design: .monospaced))
                                .foregroundStyle(Color(nsColor: chrome.contentPrimary))
                                .lineLimit(1)
                                .truncationMode(.middle)
                            Spacer()
                        }
                        .padding(.horizontal, 8)
                        .padding(.vertical, 5)
                        .background(
                            RoundedRectangle(cornerRadius: 6, style: .continuous)
                                .fill(idx == selectedSuggestionIndex ? Color(nsColor: chrome.controlSelected) : Color.clear)
                        )
                        .contentShape(Rectangle())
                    }
                    .buttonStyle(.plain)
                }
            case .slash:
                ForEach(Array(filteredSlashHints.prefix(8).enumerated()), id: \.element.id) { idx, hint in
                    Button {
                        acceptSuggestion(at: idx)
                    } label: {
                        HStack(spacing: 10) {
                            Text(hint.command)
                                .font(.system(size: 12, weight: .semibold, design: .monospaced))
                                .foregroundStyle(Color(nsColor: chrome.accent))
                            Text(hint.summary)
                                .font(.system(size: 12))
                                .foregroundStyle(Color(nsColor: chrome.contentSecondary))
                                .lineLimit(1)
                            Spacer()
                        }
                        .padding(.horizontal, 8)
                        .padding(.vertical, 5)
                        .background(
                            RoundedRectangle(cornerRadius: 6, style: .continuous)
                                .fill(idx == selectedSuggestionIndex ? Color(nsColor: chrome.controlSelected) : Color.clear)
                        )
                        .contentShape(Rectangle())
                    }
                    .buttonStyle(.plain)
                }
            case .skill:
                ForEach(Array(filteredSkillHints.prefix(8).enumerated()), id: \.element.id) { idx, hint in
                    Button {
                        acceptSuggestion(at: idx)
                    } label: {
                        HStack(spacing: 10) {
                            Text(hint.skill)
                                .font(.system(size: 12, weight: .semibold, design: .monospaced))
                                .foregroundStyle(Color(nsColor: chrome.info))
                            Text(hint.summary)
                                .font(.system(size: 12))
                                .foregroundStyle(Color(nsColor: chrome.contentSecondary))
                                .lineLimit(1)
                            Spacer()
                        }
                        .padding(.horizontal, 8)
                        .padding(.vertical, 5)
                        .background(
                            RoundedRectangle(cornerRadius: 6, style: .continuous)
                                .fill(idx == selectedSuggestionIndex ? Color(nsColor: chrome.controlSelected) : Color.clear)
                        )
                        .contentShape(Rectangle())
                    }
                    .buttonStyle(.plain)
                }
            case nil:
                EmptyView()
            }
        }
        .padding(6)
        .background(
            RoundedRectangle(cornerRadius: 10, style: .continuous)
                .fill(Color(nsColor: chrome.surfaceRaised))
        )
        .overlay {
            RoundedRectangle(cornerRadius: 10, style: .continuous)
                .strokeBorder(Color(nsColor: chrome.stroke), lineWidth: 0.5)
        }
        .shadow(color: Color.black.opacity(chrome.isDark ? 0.28 : 0.1), radius: 8, y: 2)
    }

    private func attachmentChip(_ att: AgentPendingAttachment) -> some View {
        ZStack(alignment: .topTrailing) {
            Button {
                onQuickLookAttachment(att)
            } label: {
                ZStack {
                    if let cg = att.thumbnail {
                        Image(decorative: cg, scale: 1.0)
                            .resizable()
                            .aspectRatio(contentMode: .fill)
                    } else {
                        Image(systemName: "photo")
                            .foregroundStyle(Color(nsColor: chrome.contentSecondary))
                    }
                }
                .frame(width: 54, height: 54)
                .background(Color(nsColor: chrome.surfaceRaised))
                .clipShape(RoundedRectangle(cornerRadius: 8, style: .continuous))
                .overlay {
                    RoundedRectangle(cornerRadius: 8, style: .continuous)
                        .strokeBorder(Color(nsColor: chrome.stroke), lineWidth: 0.5)
                }
            }
            .buttonStyle(.plain)
            .accessibilityLabel("Preview \(att.filename)")
            .help(att.filename)

            Button {
                draftState.attachments.removeAll { $0.id == att.id }
            } label: {
                Image(systemName: "xmark.circle.fill")
                    .font(.system(size: 13))
                    .foregroundStyle(.white, Color.black.opacity(0.65))
                    .accessibilityHidden(true)
            }
            .buttonStyle(.plain)
            .accessibilityLabel("Remove \(att.filename)")
            .offset(x: 4, y: -4)
        }
        .padding(.top, 4)
        .padding(.trailing, 4)
    }

    private func handleAutocompleteAction(_ action: AgentComposerKeyAction) {
        let count = min(8, activeSuggestionCount)
        guard count > 0 else { return }
        switch action {
        case .moveAutocompleteUp:
            selectedSuggestionIndex = (selectedSuggestionIndex - 1 + count) % count
        case .moveAutocompleteDown:
            selectedSuggestionIndex = (selectedSuggestionIndex + 1) % count
        case .acceptAutocomplete:
            acceptSuggestion(at: selectedSuggestionIndex)
        case .dismissAutocomplete:
            autocompleteMode = nil
            pathSuggestions = []
        default:
            break
        }
    }

    private func acceptSuggestion(at idx: Int) {
        switch autocompleteMode {
        case .file(let range, _):
            let visible = Array(pathSuggestions.prefix(8))
            guard visible.indices.contains(idx) else { return }
            let chosen = visible[idx].path
            let ns = draftState.draftText as NSString
            if range.location != NSNotFound, range.location + range.length <= ns.length {
                draftState.draftText = ns.replacingCharacters(in: range, with: "@\(chosen) ")
            }
            autocompleteMode = nil
            pathSuggestions = []
        case .slash:
            let visible = Array(filteredSlashHints.prefix(8))
            guard visible.indices.contains(idx) else { return }
            draftState.draftText = visible[idx].command + " "
            autocompleteMode = nil
        case .skill(let range, _):
            let visible = Array(filteredSkillHints.prefix(8))
            guard visible.indices.contains(idx) else { return }
            let chosen = visible[idx].skill
            let ns = draftState.draftText as NSString
            if range.location != NSNotFound, range.location + range.length <= ns.length {
                draftState.draftText = ns.replacingCharacters(in: range, with: "\(chosen) ")
            }
            autocompleteMode = nil
        case nil:
            break
        }
    }

    private func updateAutocompleteTrigger(text: String, cursorLocation: Int) {
        searchWorkItem?.cancel()
        searchWorkItem = nil

        let ns = text as NSString
        let clampedCursor = min(max(0, cursorLocation), ns.length)
        let prefix = ns.substring(to: clampedCursor)

        // `/` command at start of input with no whitespace
        if prefix.hasPrefix("/"), !prefix.dropFirst().contains(where: \.isWhitespace) {
            autocompleteMode = .slash(query: String(prefix.dropFirst()))
            pathSuggestions = []
            selectedSuggestionIndex = 0
            return
        }

        // `$skill` trigger before cursor (replaces the full skill token even when editing mid-word)
        if let skillMatch = AgentSkillAutocompleteMatcher.match(in: text, cursorUTF16: clampedCursor) {
            autocompleteMode = .skill(range: skillMatch.replaceRange, query: skillMatch.query)
            pathSuggestions = []
            selectedSuggestionIndex = 0
            return
        }

        // `@file` mention before cursor
        if let atRange = prefix.range(of: "@", options: .backwards) {
            let afterAt = String(prefix[atRange.upperBound...])
            let validBoundary = atRange.lowerBound == prefix.startIndex
                || prefix[prefix.index(before: atRange.lowerBound)].isWhitespace
            if validBoundary, !afterAt.contains(where: \.isWhitespace) {
                let utf16Start = prefix[..<atRange.lowerBound].utf16.count
                let replaceRange = NSRange(location: utf16Start, length: clampedCursor - utf16Start)
                autocompleteMode = .file(range: replaceRange, query: afterAt)
                selectedSuggestionIndex = 0
                let work = DispatchWorkItem { [pane, store] in
                    MainActor.assumeIsolated {
                        store.searchPaths(pane: pane, query: afterAt) { items in
                            if case .file(_, let currentQuery) = autocompleteMode, currentQuery == afterAt {
                                pathSuggestions = items
                                selectedSuggestionIndex = 0
                            }
                        }
                    }
                }
                searchWorkItem = work
                DispatchQueue.main.asyncAfter(deadline: .now() + .milliseconds(80), execute: work)
                return
            }
        }

        autocompleteMode = nil
        pathSuggestions = []
    }

    private func pickImageFiles() {
        ComposerDraftState.presentImageFilePicker(for: draftState, onError: onError)
    }

    private func attachPasted(dataList: [Data], urls: [URL]) {
        guard isAgentAvailable else { return }
        ComposerDraftState.attach(dataList: dataList, urls: urls, to: draftState, onError: onError)
    }
}

extension ComposerDraftState {
    static let imageAttachmentOpenOptions = FilePanelService.OpenOptions(
        prompt: "Attach",
        allowedContentTypes: [.png, .jpeg, .webP, .gif, .heic],
        allowsMultipleSelection: true,
        canChooseFiles: true,
        canChooseDirectories: false
    )

    static func makeErrorReporter(for draft: ComposerDraftState) -> @MainActor (String) -> Void {
        { [weak draft] message in
            draft?.composerBannerError = message
        }
    }

    static func presentImageFilePicker(
        for draft: ComposerDraftState,
        using filePanelService: FilePanelService = .shared,
        fileLoader: @escaping @Sendable (URL) -> Result<AgentPendingAttachment, AgentChatAttachmentError> = {
            AgentChatAttachmentBuilder.loadFileAttachment(at: $0)
        },
        onError: @escaping @MainActor (String) -> Void,
        onFinished: (@MainActor ([Task<Void, Never>]) -> Void)? = nil
    ) {
        let generation = draft.generation
        filePanelService.open(options: imageAttachmentOpenOptions) { [weak draft] urls in
            guard let draft, draft.generation == generation, let urls, !urls.isEmpty else {
                onFinished?([])
                return
            }
            let tasks = attach(
                dataList: [],
                urls: urls,
                to: draft,
                expectedGeneration: generation,
                fileLoader: fileLoader,
                onError: onError
            )
            onFinished?(tasks)
        }
    }

    @discardableResult
    static func handleDropProviders(
        _ providers: [NSItemProvider],
        for draft: ComposerDraftState,
        fileLoader: @escaping @Sendable (URL) -> Result<AgentPendingAttachment, AgentChatAttachmentError> = {
            AgentChatAttachmentBuilder.loadFileAttachment(at: $0)
        },
        memoryLoader: @escaping @Sendable (Data, String) -> Result<AgentPendingAttachment, AgentChatAttachmentError> = {
            AgentChatAttachmentBuilder.loadMemoryAttachment(data: $0, filename: $1)
        },
        onError: @escaping @MainActor (String) -> Void,
        onProviderFinished: (@MainActor () -> Void)? = nil
    ) -> Bool {
        let generation = draft.generation
        var accepted = false
        for provider in providers {
            if provider.hasItemConformingToTypeIdentifier(UTType.fileURL.identifier) {
                accepted = true
                provider.loadItem(forTypeIdentifier: UTType.fileURL.identifier, options: nil) { [weak draft] item, _ in
                    let url: URL? = {
                        if let data = item as? Data {
                            return URL(dataRepresentation: data, relativeTo: nil)
                        }
                        if let u = item as? URL { return u }
                        if let s = item as? String { return URL(string: s) }
                        return nil
                    }()
                    Task { @MainActor in
                        defer { onProviderFinished?() }
                        guard let draft, draft.generation == generation, let url, url.isFileURL else { return }
                        let tasks = attach(
                            dataList: [],
                            urls: [url],
                            to: draft,
                            expectedGeneration: generation,
                            fileLoader: fileLoader,
                            memoryLoader: memoryLoader,
                            onError: onError
                        )
                        for task in tasks { await task.value }
                    }
                }
            } else if provider.hasItemConformingToTypeIdentifier(UTType.image.identifier) {
                accepted = true
                provider.loadDataRepresentation(forTypeIdentifier: UTType.png.identifier) { [weak draft] data, _ in
                    Task { @MainActor in
                        defer { onProviderFinished?() }
                        guard let draft, draft.generation == generation, let data, !data.isEmpty else { return }
                        let tasks = attach(
                            dataList: [data],
                            urls: [],
                            to: draft,
                            expectedGeneration: generation,
                            filenamePrefix: "dropped",
                            fileLoader: fileLoader,
                            memoryLoader: memoryLoader,
                            onError: onError
                        )
                        for task in tasks { await task.value }
                    }
                }
            }
        }
        return accepted
    }

    @MainActor
    private final class OrderedAttachCoordinator {
        private weak var draft: ComposerDraftState?
        private let generation: UInt64
        private let onError: @MainActor (String) -> Void
        private var pending: [Result<AgentPendingAttachment, AgentChatAttachmentError>?]
        private var nextIndex = 0

        init(
            draft: ComposerDraftState,
            generation: UInt64,
            totalCount: Int,
            onError: @escaping @MainActor (String) -> Void
        ) {
            self.draft = draft
            self.generation = generation
            self.onError = onError
            self.pending = Array(repeating: nil, count: totalCount)
        }

        func complete(index: Int, outcome: Result<AgentPendingAttachment, AgentChatAttachmentError>) {
            guard index >= 0, index < pending.count else { return }
            pending[index] = outcome
            while nextIndex < pending.count, let next = pending[nextIndex] {
                pending[nextIndex] = nil
                nextIndex += 1
                guard let draft, draft.generation == generation else { return }
                switch next {
                case .success(let item):
                    draft.attachments.append(item)
                case .failure(let error):
                    onError(error.localizedDescription)
                }
            }
        }
    }

    @discardableResult
    static func attach(
        dataList: [Data],
        urls: [URL],
        to draft: ComposerDraftState,
        expectedGeneration: UInt64? = nil,
        filenamePrefix: String = "paste",
        fileLoader: @escaping @Sendable (URL) -> Result<AgentPendingAttachment, AgentChatAttachmentError> = {
            AgentChatAttachmentBuilder.loadFileAttachment(at: $0)
        },
        memoryLoader: @escaping @Sendable (Data, String) -> Result<AgentPendingAttachment, AgentChatAttachmentError> = {
            AgentChatAttachmentBuilder.loadMemoryAttachment(data: $0, filename: $1)
        },
        onError: @escaping @MainActor (String) -> Void
    ) -> [Task<Void, Never>] {
        let generation = expectedGeneration ?? draft.generation
        guard draft.generation == generation else { return [] }
        let fileURLs = urls.filter(\.isFileURL)
        let total = fileURLs.count + dataList.count
        guard total > 0 else { return [] }
        let coordinator = OrderedAttachCoordinator(
            draft: draft,
            generation: generation,
            totalCount: total,
            onError: onError
        )
        var tasks: [Task<Void, Never>] = []
        tasks.reserveCapacity(total)
        for (index, url) in fileURLs.enumerated() {
            tasks.append(Task.detached(priority: .userInitiated) {
                let outcome = fileLoader(url)
                await MainActor.run {
                    coordinator.complete(index: index, outcome: outcome)
                }
            })
        }
        let offset = fileURLs.count
        for (index, data) in dataList.enumerated() {
            let filename = "\(filenamePrefix)-\(UUID().uuidString.prefix(6)).png"
            let slot = offset + index
            tasks.append(Task.detached(priority: .userInitiated) {
                let outcome = memoryLoader(data, filename)
                await MainActor.run {
                    coordinator.complete(index: slot, outcome: outcome)
                }
            })
        }
        return tasks
    }
}

/// AppKit `NSTextView` backing `AgentMacComposerView` so `Enter` sends (when `!hasMarkedText()` and
/// autocomplete inactive), `Shift+Enter` inserts newline, and `⌘V` captures clipboard images.
struct AgentMacComposerTextView: NSViewRepresentable {
    @Binding var text: String
    @Binding var measuredHeight: CGFloat
    let focusToken: Int
    let isAutocompleteOpen: Bool
    let chrome: ChromePalette
    let typography: AgentChatTypography
    let onRegisterTextView: @MainActor (NSTextView?) -> Void
    let onFocusPane: @MainActor () -> Void
    let onSend: @MainActor () -> Void
    let onPasteImages: @MainActor ([Data], [URL]) -> Void
    let onAutocompleteCommand: @MainActor (AgentComposerKeyAction) -> Void
    let onTextOrSelectionChanged: @MainActor (String, NSRange) -> Void

    func makeCoordinator() -> Coordinator {
        Coordinator(parent: self)
    }

    func makeNSView(context: Context) -> NSScrollView {
        let scroll = NSScrollView()
        scroll.hasVerticalScroller = true
        scroll.hasHorizontalScroller = false
        scroll.autohidesScrollers = true
        scroll.drawsBackground = false

        let tv = ComposerNSTextView()
        tv.isEditable = true
        tv.isSelectable = true
        tv.isRichText = false
        tv.allowsUndo = true
        tv.drawsBackground = false
        tv.font = .systemFont(ofSize: typography.composer)
        tv.textColor = chrome.contentPrimary
        tv.insertionPointColor = chrome.accent
        tv.textContainerInset = NSSize(width: 0, height: 2)
        tv.textContainer?.lineFragmentPadding = 0
        tv.textContainer?.widthTracksTextView = true
        tv.isVerticallyResizable = true
        tv.isHorizontallyResizable = false
        tv.delegate = context.coordinator

        let coordinator = context.coordinator
        tv.onAction = { action in
            coordinator.handleKeyAction(action)
        }
        tv.onDidFocus = {
            coordinator.parent.onFocusPane()
        }
        tv.onPasteOverride = { pb in
            coordinator.handlePaste(from: pb)
        }

        scroll.documentView = tv
        context.coordinator.textView = tv
        DispatchQueue.main.async {
            onRegisterTextView(tv)
        }
        return scroll
    }

    func updateNSView(_ nsView: NSScrollView, context: Context) {
        context.coordinator.parent = self
        guard let tv = context.coordinator.textView else { return }
        tv.isAutocompleteOpen = isAutocompleteOpen
        tv.textColor = chrome.contentPrimary
        tv.insertionPointColor = chrome.accent

        let targetFont = NSFont.systemFont(ofSize: typography.composer)
        if tv.font?.pointSize != targetFont.pointSize {
            tv.font = targetFont
            let coordinator = context.coordinator
            DispatchQueue.main.async { [weak coordinator] in
                coordinator?.updateHeight()
            }
        }

        if tv.string != text && !tv.hasMarkedText() {
            context.coordinator.suppressTextChange = true
            tv.string = text
            context.coordinator.suppressTextChange = false
            let coordinator = context.coordinator
            DispatchQueue.main.async { [weak coordinator] in
                coordinator?.updateHeight()
            }
        }

        if context.coordinator.lastFocusToken != focusToken {
            context.coordinator.lastFocusToken = focusToken
            DispatchQueue.main.async { [weak tv] in
                guard let tv, let window = tv.window else { return }
                if window.firstResponder !== tv {
                    window.makeFirstResponder(tv)
                }
            }
        }
    }

    @MainActor
    final class ComposerNSTextView: NSTextView {
        var isAutocompleteOpen = false
        var onAction: ((AgentComposerKeyAction) -> Void)?
        var onDidFocus: (() -> Void)?
        var onPasteOverride: ((NSPasteboard) -> Bool)?

        override func becomeFirstResponder() -> Bool {
            let ok = super.becomeFirstResponder()
            if ok { onDidFocus?() }
            return ok
        }

        override func keyDown(with event: NSEvent) {
            let action = AgentChatComposerKeyPolicy.action(
                keyCode: event.keyCode,
                modifiers: event.modifierFlags,
                hasMarkedText: hasMarkedText(),
                isAutocompleteOpen: isAutocompleteOpen
            )
            switch action {
            case .passToAppKit:
                super.keyDown(with: event)
            case .insertNewline:
                insertNewline(nil)
            case .send, .acceptAutocomplete, .moveAutocompleteUp, .moveAutocompleteDown, .dismissAutocomplete:
                onAction?(action)
            }
        }

        override func paste(_ sender: Any?) {
            if onPasteOverride?(NSPasteboard.general) == true {
                return
            }
            super.paste(sender)
        }
    }

    @MainActor
    final class Coordinator: NSObject, NSTextViewDelegate {
        var parent: AgentMacComposerTextView
        weak var textView: ComposerNSTextView?
        var suppressTextChange = false
        var lastFocusToken = 0

        init(parent: AgentMacComposerTextView) {
            self.parent = parent
            self.lastFocusToken = parent.focusToken
        }

        func textDidChange(_ notification: Notification) {
            guard !suppressTextChange, let tv = textView else { return }
            let val = tv.string
            if parent.text != val {
                parent.text = val
            }
            updateHeight()
            parent.onTextOrSelectionChanged(val, tv.selectedRange())
        }

        func textViewDidChangeSelection(_ notification: Notification) {
            guard !suppressTextChange, let tv = textView else { return }
            parent.onTextOrSelectionChanged(tv.string, tv.selectedRange())
        }

        func handleKeyAction(_ action: AgentComposerKeyAction) {
            switch action {
            case .send:
                parent.onSend()
            case .acceptAutocomplete, .moveAutocompleteUp, .moveAutocompleteDown, .dismissAutocomplete:
                parent.onAutocompleteCommand(action)
            case .insertNewline, .passToAppKit:
                break
            }
        }

        func handlePaste(from pb: NSPasteboard) -> Bool {
            let fileURLs = PasteboardCache.shared.fileURLs(pb).filter {
                AgentMediaPolicy.allowedExtensions.contains($0.pathExtension.lowercased())
            }
            if !fileURLs.isEmpty {
                parent.onPasteImages([], fileURLs)
                return true
            }
            if PasteboardCache.shared.string(pb) == nil,
               PasteboardCache.shared.hasImage(pb),
               let png = TerminalView.pngData(pb) {
                parent.onPasteImages([png], [])
                return true
            }
            return false
        }

        func updateHeight() {
            guard let tv = textView, let tc = tv.textContainer, let lm = tv.layoutManager else { return }
            lm.ensureLayout(for: tc)
            let h = ceil(lm.usedRect(for: tc).height) + 4
            if abs(parent.measuredHeight - h) > 0.5 {
                parent.measuredHeight = h
            }
        }
    }
}

// MARK: - Find in Chat Bar

private struct AgentMacFindBar: View {
    @Binding var query: String
    let matchCount: Int
    let activeIndex: Int
    let focusToken: Int
    let chrome: ChromePalette
    let onNext: () -> Void
    let onPrevious: () -> Void
    let onClose: () -> Void

    @FocusState private var isFocused: Bool

    var body: some View {
        HStack(spacing: 6) {
            Image(systemName: "magnifyingglass")
                .font(.system(size: 11.5))
                .foregroundStyle(Color(nsColor: chrome.contentTertiary))
            TextField("Find in Chat", text: $query)
                .textFieldStyle(.plain)
                .font(.system(size: 12.5))
                .foregroundStyle(Color(nsColor: chrome.contentPrimary))
                .frame(width: 170)
                .focused($isFocused)
                .onSubmit(onNext)
                .onExitCommand(perform: onClose)
            if !query.isEmpty {
                Text(matchCount == 0 ? "0 matches" : "\(activeIndex + 1)/\(matchCount)")
                    .font(.system(size: 11).monospacedDigit())
                    .foregroundStyle(Color(nsColor: chrome.contentSecondary))
            }
            Button(action: onPrevious) {
                Image(systemName: "chevron.up")
                    .font(.system(size: 11, weight: .semibold))
                    .frame(width: 20, height: 20)
            }
            .buttonStyle(.plain)
            .disabled(matchCount == 0)
            Button(action: onNext) {
                Image(systemName: "chevron.down")
                    .font(.system(size: 11, weight: .semibold))
                    .frame(width: 20, height: 20)
            }
            .buttonStyle(.plain)
            .disabled(matchCount == 0)
            Button(action: onClose) {
                Image(systemName: "xmark")
                    .font(.system(size: 10.5, weight: .medium))
                    .frame(width: 20, height: 20)
            }
            .buttonStyle(.plain)
        }
        .padding(.horizontal, 10)
        .padding(.vertical, 6)
        .background(
            RoundedRectangle(cornerRadius: ChromeRadius.control, style: .continuous)
                .fill(Color(nsColor: chrome.surfaceRaised).opacity(0.96))
        )
        .overlay {
            RoundedRectangle(cornerRadius: ChromeRadius.control, style: .continuous)
                .strokeBorder(Color(nsColor: chrome.stroke), lineWidth: 0.5)
        }
        .shadow(color: Color.black.opacity(chrome.isDark ? 0.25 : 0.1), radius: 6, y: 2)
        .onAppear { isFocused = true }
        .onChange(of: focusToken) { _, _ in isFocused = true }
    }
}

private struct AgentMacAcpPermissionDock: View {
    let title: String
    let request: String?
    let options: [AcpPermissionOption]
    let chrome: ChromePalette
    let typography: AgentChatTypography
    let onSelect: (String) -> Void
    let onCancel: () -> Void

    private var hasRequestDetails: Bool {
        request.map { !$0.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty } ?? false
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            HStack(spacing: 6) {
                Image(systemName: "hand.raised.fill")
                    .font(.system(size: typography.caption))
                    .foregroundStyle(Color(nsColor: chrome.warning))
                Text(title)
                    .font(.system(size: typography.caption, weight: .semibold))
                    .foregroundStyle(Color(nsColor: chrome.contentPrimary))
                    .fixedSize(horizontal: false, vertical: true)
            }
            if let request, hasRequestDetails {
                ScrollView(.vertical, showsIndicators: true) {
                    Text(request)
                        .font(.system(size: typography.caption, design: .monospaced))
                        .foregroundStyle(Color(nsColor: chrome.contentSecondary))
                        .textSelection(.enabled)
                        .fixedSize(horizontal: false, vertical: true)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .padding(8)
                }
                .frame(maxHeight: 240)
                .background(
                    RoundedRectangle(cornerRadius: 6, style: .continuous)
                        .fill(Color(nsColor: chrome.surface))
                )
            } else {
                Text("Request details are unavailable — review is not possible, so approval is disabled. Cancel or deny this request.")
                    .font(.system(size: typography.caption))
                    .foregroundStyle(Color(nsColor: chrome.warning))
                    .fixedSize(horizontal: false, vertical: true)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .padding(8)
                    .background(
                        RoundedRectangle(cornerRadius: 6, style: .continuous)
                            .fill(Color(nsColor: chrome.warning).opacity(0.12))
                    )
            }
            ScrollView(.horizontal, showsIndicators: false) {
                HStack(spacing: 6) {
                    ForEach(options) { opt in
                        let enabled = AgentChatAcpPolicy.isPermissionOptionEnabled(
                            opt,
                            hasRequestDetails: hasRequestDetails
                        )
                        Button(opt.name) {
                            guard enabled else { return }
                            onSelect(opt.optionId)
                        }
                        .font(.system(size: typography.caption, weight: .medium))
                        .padding(.horizontal, 10)
                        .padding(.vertical, 5)
                        .background(
                            RoundedRectangle(cornerRadius: 6, style: .continuous)
                                .fill(buttonFill(for: opt.kind))
                        )
                        .foregroundStyle(buttonForeground(for: opt.kind))
                        .buttonStyle(.plain)
                        .disabled(!enabled)
                        .opacity(enabled ? 1 : 0.45)
                        .help(enabled ? opt.name : "Approval disabled until request details are available")
                    }
                    Button("Cancel", action: onCancel)
                        .font(.system(size: typography.caption, weight: .medium))
                        .padding(.horizontal, 10)
                        .padding(.vertical, 5)
                        .background(
                            RoundedRectangle(cornerRadius: 6, style: .continuous)
                                .fill(Color(nsColor: chrome.surfaceRaised))
                        )
                        .foregroundStyle(Color(nsColor: chrome.contentSecondary))
                        .buttonStyle(.plain)
                }
            }
        }
        .padding(10)
        .background(
            RoundedRectangle(cornerRadius: ChromeRadius.control, style: .continuous)
                .fill(Color(nsColor: chrome.surfaceRaised))
        )
        .overlay {
            RoundedRectangle(cornerRadius: ChromeRadius.control, style: .continuous)
                .strokeBorder(Color(nsColor: chrome.stroke), lineWidth: 0.75)
        }
    }

    private func buttonFill(for kind: AcpPermissionOption.Kind) -> Color {
        if kind.isAllow { return Color(nsColor: chrome.accent) }
        if kind.isReject { return Color(nsColor: chrome.warning).opacity(0.18) }
        return Color(nsColor: chrome.surface)
    }

    private func buttonForeground(for kind: AcpPermissionOption.Kind) -> Color {
        if kind.isAllow { return .white }
        if kind.isReject { return Color(nsColor: chrome.warning) }
        return Color(nsColor: chrome.contentPrimary)
    }
}
