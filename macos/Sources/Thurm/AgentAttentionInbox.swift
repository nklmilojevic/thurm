import AppKit
import Combine
import Observation
import SwiftUI

/// Classification of an agent pane inside the Global Cross-Host Agent Attention Inbox,
/// ordered by strict permission-first urgency.
enum AgentAttentionKind: Equatable, Sendable {
    case permission(PermissionPrompt?)
    case question
    case failed
    case working

    var isPrimary: Bool {
        switch self {
        case .permission, .question, .failed:
            return true
        case .working:
            return false
        }
    }

    var urgencyRank: Int {
        switch self {
        case .permission: return 3
        case .question: return 2
        case .failed: return 1
        case .working: return 0
        }
    }

    var badgeLabel: String {
        switch self {
        case .permission: return "Permission"
        case .question: return "Needs Input"
        case .failed: return "Failed"
        case .working: return "Working"
        }
    }
}

/// One row in the Global Cross-Host Agent Attention Inbox.
struct AgentAttentionInboxItem: Identifiable, Equatable, Sendable {
    var id: PaneKey { pane }
    let pane: PaneKey
    let hostLabel: String?
    let agentName: String
    let agentStatus: AgentStatus
    let title: String
    let detail: String
    let place: String?
    let workspaceName: String?
    let kind: AgentAttentionKind
    let prompt: PermissionPrompt?
    let updatedAtMs: UInt64?

    func activityAge(now: Date = Date()) -> String? {
        guard let updated = updatedAtMs, updated > 0 else { return nil }
        let seconds = max(0, now.timeIntervalSince1970 - Double(updated) / 1000)
        if seconds < 1 { return "now" }
        if seconds < 60 { return "\(Int(seconds))s" }
        if seconds < 3600 { return "\(Int(seconds / 60))m" }
        if seconds < 86400 { return "\(Int(seconds / 3600))h" }
        return "\(Int(seconds / 86400))d"
    }
}

/// Pure classifier & aggregator for `AgentAttentionInboxItem` lists.
enum AgentAttentionInboxBuilder {
    /// Classifies a pane using strict permission-first precedence BEFORE checking `AgentStatus`,
    /// and filters out dead (`!info.alive`) or non-attention (`.idle`/`.done`) panes.
    static func classify(info: PaneInfo, cachedPrompt: PermissionPrompt?) -> AgentAttentionKind? {
        guard info.alive, let agent = info.agent else { return nil }
        if agent.permission != nil
            || cachedPrompt != nil
            || (agent.status == .needsInput && info.blockedKind == .permission)
        {
            let matchedPrompt: PermissionPrompt?
            if let permId = agent.permission {
                if let cachedPrompt, cachedPrompt.id == permId {
                    matchedPrompt = cachedPrompt
                } else {
                    matchedPrompt = PermissionPrompt(
                        pane: info.key,
                        id: permId,
                        title: agent.name,
                        body: agent.statusDetail(blockedKind: info.blockedKind),
                        verbatimRequest: nil
                    )
                }
            } else {
                matchedPrompt = cachedPrompt
            }
            return .permission(matchedPrompt)
        }
        if agent.status == .needsInput || info.blockedKind == .question {
            return .question
        }
        if agent.status == .error {
            return .failed
        }
        if agent.status == .working {
            return .working
        }
        return nil
    }

    @MainActor
    static func buildItems(
        from agentPanes: [AgentPane],
        prompts: [PaneKey: PermissionPrompt]
    ) -> (primary: [AgentAttentionInboxItem], working: [AgentAttentionInboxItem]) {
        var primaryIndexed: [(index: Int, item: AgentAttentionInboxItem)] = []
        var working: [AgentAttentionInboxItem] = []

        for (index, entry) in agentPanes.enumerated() {
            guard let kind = classify(info: entry.info, cachedPrompt: prompts[entry.pane]) else {
                continue
            }
            let prompt: PermissionPrompt?
            if case .permission(let p) = kind {
                prompt = p
            } else {
                prompt = nil
            }
            let item = AgentAttentionInboxItem(
                pane: entry.pane,
                hostLabel: entry.hostLabel,
                agentName: entry.agent.name,
                agentStatus: entry.agent.status,
                title: entry.title,
                detail: entry.statusDetail,
                place: entry.place,
                workspaceName: entry.hidden?.name,
                kind: kind,
                prompt: prompt,
                updatedAtMs: entry.agent.updatedAtMs
            )
            if kind.isPrimary {
                primaryIndexed.append((index, item))
            } else {
                working.append(item)
            }
        }

        let primary = primaryIndexed
            .sorted { a, b in
                if a.item.kind.urgencyRank != b.item.kind.urgencyRank {
                    return a.item.kind.urgencyRank > b.item.kind.urgencyRank
                }
                return a.index < b.index
            }
            .map(\.item)

        return (primary, working)
    }

    /// Pure overload for unit testing without `TabItem` / `NSWindowController` instances.
    static func buildItems(
        panes: [PaneKey: PaneInfo],
        orderedKeys: [PaneKey],
        prompts: [PaneKey: PermissionPrompt],
        workspaceNames: [PaneKey: String] = [:]
    ) -> (primary: [AgentAttentionInboxItem], working: [AgentAttentionInboxItem]) {
        var primaryIndexed: [(index: Int, item: AgentAttentionInboxItem)] = []
        var working: [AgentAttentionInboxItem] = []
        var seen = Set<PaneKey>()

        for (index, key) in orderedKeys.enumerated() where seen.insert(key).inserted {
            guard let info = panes[key],
                  let agent = info.agent,
                  let kind = classify(info: info, cachedPrompt: prompts[key])
            else { continue }
            let prompt: PermissionPrompt?
            if case .permission(let p) = kind {
                prompt = p
            } else {
                prompt = nil
            }
            let place = info.git.map { ($0.root as NSString).lastPathComponent }
                ?? info.cwd.map { key.isRemote ? $0 : abbreviatePath($0) }
            let item = AgentAttentionInboxItem(
                pane: key,
                hostLabel: key.isRemote ? key.host : nil,
                agentName: agent.name,
                agentStatus: agent.status,
                title: agent.title(paneTitle: info.title, cwd: info.cwd),
                detail: agent.statusDetail(blockedKind: info.blockedKind),
                place: place,
                workspaceName: workspaceNames[key],
                kind: kind,
                prompt: prompt,
                updatedAtMs: agent.updatedAtMs
            )
            if kind.isPrimary {
                primaryIndexed.append((index, item))
            } else {
                working.append(item)
            }
        }

        let primary = primaryIndexed
            .sorted { a, b in
                if a.item.kind.urgencyRank != b.item.kind.urgencyRank {
                    return a.item.kind.urgencyRank > b.item.kind.urgencyRank
                }
                return a.index < b.index
            }
            .map(\.item)

        return (primary, working)
    }
}

/// Normalized key input for the Inbox single-key triage state machine.
enum InboxKeyInput: Equatable, Sendable {
    case upArrow
    case downArrow
    case returnKey
    case escape
    case character(Character)
}

/// Isolated denial-reason text draft so typing in the Inbox denial bar never invalidates
/// `AgentAttentionInboxModel` or the live terminal tail preview.
@MainActor
@Observable
final class AgentAttentionDenialDraftState {
    var text: String = ""
}

@MainActor
final class AgentAttentionInboxModel: ObservableObject {
    struct SelectedHostCapabilities: Equatable, Sendable {
        let host: HostId?
        let supportsPermissionActions: Bool
        let supportsAgentInterrupt: Bool
    }

    @Published private(set) var primaryItems: [AgentAttentionInboxItem] = []
    @Published private(set) var workingItems: [AgentAttentionInboxItem] = []
    @Published var selectedPane: PaneKey?
    @Published var isEditingDenialReason = false
    @Published var validationError: String? = nil
    @Published var statusMessage: String? = nil
    @Published private(set) var capturePreviews: [PaneKey: String] = [:]
    @Published private(set) var permissionErrors: [PaneKey: String] = [:]
    @Published private(set) var selectedHostCapabilities = SelectedHostCapabilities(
        host: nil,
        supportsPermissionActions: false,
        supportsAgentInterrupt: false
    )

    let denialDraft = AgentAttentionDenialDraftState()
    private(set) var inFlightCaptures: Set<PaneKey> = []

    var denyReasonDraft: String {
        get { denialDraft.text }
        set {
            if denialDraft.text != newValue {
                denialDraft.text = newValue
            }
        }
    }

    let permissionStore: PendingPermissionStore
    var isConnected: @MainActor (HostId) -> Bool
    var paneInfoProvider: @MainActor (PaneKey) -> PaneInfo?
    var captureTail: @MainActor (_ pane: PaneKey, _ lines: Int, _ completion: @escaping @MainActor @Sendable (String?) -> Void) -> Void
    var onJumpToPane: @MainActor (PaneKey) -> Void = { _ in }
    var onDismissAndRestoreFocus: @MainActor () -> Void = {}

    init(
        permissionStore: PendingPermissionStore = .shared,
        isConnected: @escaping @MainActor (HostId) -> Bool = { Core.shared.isConnected($0) },
        paneInfoProvider: @escaping @MainActor (PaneKey) -> PaneInfo? = { SessionManager.shared.panes[$0] },
        captureTail: @escaping @MainActor (_ pane: PaneKey, _ lines: Int, _ completion: @escaping @MainActor @Sendable (String?) -> Void) -> Void = { pane, lines, completion in
            let epoch = Core.shared.connectionEpoch(for: pane.host)
            Core.shared.requestAsync(
                object: [
                    "Capture": [
                        "pane": pane.number,
                        "opts": [
                            "lines": NSNumber(value: lines),
                            "scrollback": false,
                            "ansi": false,
                        ],
                    ],
                ],
                host: pane.host,
                timeout: 3
            ) { resp in
                guard Core.shared.connectionEpoch(for: pane.host) == epoch else {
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
    ) {
        self.permissionStore = permissionStore
        self.isConnected = isConnected
        self.paneInfoProvider = paneInfoProvider
        self.captureTail = captureTail
    }

    var allItems: [AgentAttentionInboxItem] {
        primaryItems + workingItems
    }

    var selectedItem: AgentAttentionInboxItem? {
        guard let selectedPane else { return nil }
        return allItems.first { $0.pane == selectedPane }
    }

    func reconcileItems(primary: [AgentAttentionInboxItem], working: [AgentAttentionInboxItem]) {
        let oldItems = allItems
        let prevPane = selectedPane
        let oldSelectedItem = selectedItem
        let prevIndex = prevPane.flatMap { pane in oldItems.firstIndex { $0.pane == pane } } ?? 0

        if primaryItems != primary {
            primaryItems = primary
        }
        if workingItems != working {
            workingItems = working
        }
        let updated = primary + working

        let liveSet = Set(updated.map(\.pane))
        if capturePreviews.keys.contains(where: { !liveSet.contains($0) }) {
            capturePreviews = capturePreviews.filter { liveSet.contains($0.key) }
        }

        let nextPermissionErrors = permissionStore.lastErrors.filter { liveSet.contains($0.key) }
        if permissionErrors != nextPermissionErrors {
            permissionErrors = nextPermissionErrors
        }

        if let prevPane, liveSet.contains(prevPane) {
            let newSelectedItem = selectedItem
            switch (oldSelectedItem?.kind, newSelectedItem?.kind) {
            case (.permission(let oldPrompt?), .permission(let newPrompt?)) where oldPrompt.id == newPrompt.id:
                break
            default:
                exitDenialReasonMode()
            }
        } else if updated.isEmpty {
            if selectedPane != nil {
                selectedPane = nil
            }
            exitDenialReasonMode()
        } else {
            let clamped = min(max(0, prevIndex), updated.count - 1)
            let nextPane = updated[clamped].pane
            if selectedPane != nextPane {
                selectedPane = nextPane
            }
            exitDenialReasonMode()
        }

        syncSelectedHostCapabilities()
        if let item = selectedItem {
            hydrateSelectedPromptIfNeeded(item)
        }
    }

    func selectPane(_ pane: PaneKey) {
        guard allItems.contains(where: { $0.pane == pane }) else { return }
        if selectedPane != pane {
            selectedPane = pane
            exitDenialReasonMode()
            statusMessage = nil
        }
        syncSelectedHostCapabilities()
        if let item = selectedItem {
            hydrateSelectedPromptIfNeeded(item)
        }
        pollCaptureIfNeeded(for: pane)
    }

    func moveSelection(delta: Int) {
        let items = allItems
        guard !items.isEmpty else {
            if selectedPane != nil {
                selectedPane = nil
            }
            syncSelectedHostCapabilities()
            return
        }
        let currentIndex = selectedPane.flatMap { id in items.firstIndex { $0.pane == id } } ?? 0
        let nextIndex = (currentIndex + delta + items.count) % items.count
        selectPane(items[nextIndex].pane)
    }

    func capabilities(for host: HostId) -> SelectedHostCapabilities {
        if selectedHostCapabilities.host == host {
            return selectedHostCapabilities
        }
        return SelectedHostCapabilities(
            host: host,
            supportsPermissionActions: permissionStore.supportsPermissionActions(host),
            supportsAgentInterrupt: permissionStore.supportsAgentInterrupt(host)
        )
    }

    private func syncSelectedHostCapabilities() {
        let next: SelectedHostCapabilities
        if let host = selectedPane?.host {
            next = SelectedHostCapabilities(
                host: host,
                supportsPermissionActions: permissionStore.supportsPermissionActions(host),
                supportsAgentInterrupt: permissionStore.supportsAgentInterrupt(host)
            )
        } else {
            next = SelectedHostCapabilities(
                host: nil,
                supportsPermissionActions: false,
                supportsAgentInterrupt: false
            )
        }
        if selectedHostCapabilities != next {
            selectedHostCapabilities = next
        }
    }

    private func hydrateSelectedPromptIfNeeded(_ item: AgentAttentionInboxItem) {
        guard case .permission(let prompt) = item.kind,
              prompt?.hasVerbatimRequest != true,
              let permId = paneInfoProvider(item.pane)?.agent?.permission ?? prompt?.id
        else { return }
        permissionStore.refreshPendingPromptIfNeeded(item.pane, expectedPromptID: permId)
    }

    func pollSelectedCaptureIfNeeded() {
        guard let pane = selectedPane else { return }
        pollCaptureIfNeeded(for: pane)
    }

    func pollCaptureIfNeeded(for pane: PaneKey) {
        guard !inFlightCaptures.contains(pane),
              isConnected(pane.host),
              paneInfoProvider(pane)?.alive == true
        else { return }

        inFlightCaptures.insert(pane)
        captureTail(pane, 40) { [weak self] text in
            guard let self else { return }
            self.inFlightCaptures.remove(pane)
            if let text, self.capturePreviews[pane] != text {
                self.capturePreviews[pane] = text
            }
        }
    }

    func enterDenialReasonMode() {
        guard let item = selectedItem,
              case .permission(let prompt) = item.kind,
              prompt != nil
        else { return }
        guard permissionStore.supportsPermissionActions(item.pane.host) else {
            statusMessage = "Deny with Reason requires a newer daemon."
            return
        }
        denyReasonDraft = ""
        if validationError != nil { validationError = nil }
        if statusMessage != nil { statusMessage = nil }
        if !isEditingDenialReason { isEditingDenialReason = true }
    }

    func exitDenialReasonMode() {
        if isEditingDenialReason { isEditingDenialReason = false }
        if !denialDraft.text.isEmpty { denialDraft.text = "" }
        if validationError != nil { validationError = nil }
    }

    func submitDenialReasonDraft() {
        guard let item = selectedItem,
              case .permission(let prompt) = item.kind,
              let prompt
        else {
            exitDenialReasonMode()
            return
        }
        switch PermissionAction.sanitizeDenialReason(denyReasonDraft) {
        case .success(let clean):
            exitDenialReasonMode()
            submitPermissionAction(.denyWithReason(clean), for: prompt)
        case .failure(let err):
            validationError = err.localizedDescription
        }
    }

    func submitPermissionAction(_ action: PermissionAction, for prompt: PermissionPrompt) {
        statusMessage = nil
        if action.isAllow && !prompt.hasVerbatimRequest {
            statusMessage = "Exact tool command unavailable — verify in terminal before approving."
            return
        }
        if !permissionStore.supportsPermissionActions(prompt.pane.host),
           action == .allowForSession || {
               if case .denyWithReason = action { return true }
               return false
           }() {
            statusMessage = "This daemon does not support extended permission actions."
            return
        }
        permissionStore.answerPermission(pane: prompt.pane, promptId: prompt.id, action: action) { [weak self] result in
            guard let self else { return }
            switch result {
            case .success:
                self.statusMessage = action.isAllow ? "Approved" : "Denied"
            case .failure(let err):
                self.statusMessage = err.localizedDescription
            }
        }
    }

    func interruptSelectedAgent() {
        guard let item = selectedItem else { return }
        guard item.kind == .working || item.agentStatus == .working else { return }
        guard permissionStore.supportsAgentInterrupt(item.pane.host) else {
            statusMessage = "This daemon does not support agent interrupt."
            return
        }
        statusMessage = nil
        permissionStore.interruptAgent(pane: item.pane) { [weak self] outcome in
            guard let self else { return }
            self.statusMessage = outcome == .interrupted ? "Interrupted" : outcome.userMessage
        }
    }

    /// Handles keyboard triage events. Returns `true` if the event was consumed.
    @discardableResult
    func handleKey(_ key: InboxKeyInput) -> Bool {
        if isEditingDenialReason {
            switch key {
            case .escape:
                exitDenialReasonMode()
                return true
            case .returnKey:
                submitDenialReasonDraft()
                return true
            default:
                return false
            }
        }

        switch key {
        case .upArrow:
            moveSelection(delta: -1)
            return true
        case .downArrow:
            moveSelection(delta: 1)
            return true
        case .returnKey:
            if let item = selectedItem {
                onJumpToPane(item.pane)
            }
            return true
        case .escape:
            onDismissAndRestoreFocus()
            return true
        case .character(let ch):
            switch Character(String(ch).lowercased()) {
            case "k":
                moveSelection(delta: -1)
                return true
            case "j":
                moveSelection(delta: 1)
                return true
            case "q":
                onDismissAndRestoreFocus()
                return true
            case "y":
                guard let item = selectedItem,
                      case .permission(let prompt) = item.kind,
                      let prompt else { return true }
                submitPermissionAction(.allowOnce, for: prompt)
                return true
            case "a":
                guard let item = selectedItem,
                      case .permission(let prompt) = item.kind,
                      let prompt else { return true }
                submitPermissionAction(.allowForSession, for: prompt)
                return true
            case "n":
                guard let item = selectedItem,
                      case .permission(let prompt) = item.kind,
                      let prompt else { return true }
                submitPermissionAction(.deny, for: prompt)
                return true
            case "r":
                enterDenialReasonMode()
                return true
            case "x":
                interruptSelectedAgent()
                return true
            default:
                return false
            }
        }
    }
}

// MARK: - NSPanel Controller

@MainActor
private final class InboxPanel: NSPanel {
    override var canBecomeKey: Bool { true }
    override var canBecomeMain: Bool { false }
    var onKeyEvent: ((NSEvent) -> Bool)?

    override func sendEvent(_ event: NSEvent) {
        if event.type == .keyDown {
            let isEditingField = (firstResponder as? NSTextView)?.isEditable == true
            if !isEditingField, onKeyEvent?(event) == true {
                return
            }
        }
        super.sendEvent(event)
    }

    override func performKeyEquivalent(with event: NSEvent) -> Bool {
        if onKeyEvent?(event) == true {
            return true
        }
        return super.performKeyEquivalent(with: event)
    }

    override func keyDown(with event: NSEvent) {
        if onKeyEvent?(event) == true {
            return
        }
        super.keyDown(with: event)
    }
}

@MainActor
final class AgentAttentionInboxController: NSObject, NSWindowDelegate {
    static let shared = AgentAttentionInboxController()

    private var panel: InboxPanel?
    private var hostingController: NSHostingController<AgentAttentionInboxView>?
    let model: AgentAttentionInboxModel
    private(set) weak var sourceController: TerminalWindowController?
    private nonisolated(unsafe) var refreshTimer: Timer?
    private nonisolated(unsafe) var captureTimer: Timer?
    private var storeObserver: AnyCancellable?

    var isVisible: Bool { panel?.isVisible ?? false }
    var inboxPanelForTesting: NSPanel? { panel }

    init(model: AgentAttentionInboxModel = AgentAttentionInboxModel()) {
        self.model = model
        super.init()
    }

    deinit {
        refreshTimer?.invalidate()
        captureTimer?.invalidate()
    }

    func toggle() {
        if isVisible {
            closeAndRestoreFocus()
        } else {
            show()
        }
    }

    func show() {
        show(from: SessionManager.shared.currentController)
    }

    func show(from host: TerminalWindowController?) {
        sourceController = host

        model.onJumpToPane = { [weak self] pane in
            guard let self else { return }
            let origin = self.sourceController
            self.closeWithoutRestoringFocus()
            SessionManager.shared.focusPane(pane, activate: true, from: origin)
        }
        model.onDismissAndRestoreFocus = { [weak self] in
            self?.closeAndRestoreFocus()
        }

        refreshItems()
        if model.selectedPane == nil, let first = model.allItems.first {
            model.selectPane(first.pane)
        } else if let selected = model.selectedPane {
            model.pollCaptureIfNeeded(for: selected)
        }

        let panel = self.panel ?? buildPanel()
        let windowFrame = host?.window?.frame
        let screenFrame = host?.window?.screen?.visibleFrame ?? NSScreen.main?.visibleFrame
        panel.appearance = NSAppearance(named: SessionManager.shared.config.theme.isDark ? .darkAqua : .aqua)
        panel.setFrameOrigin(CommandPalette.origin(size: panel.frame.size, over: windowFrame, screen: screenFrame))
        panel.makeKeyAndOrderFront(nil)
        startPollingTimers()
    }

    func closeAndRestoreFocus() {
        let controller = sourceController
        closeWithoutRestoringFocus()
        guard let controller, !controller.isClosed else { return }
        controller.window?.makeKeyAndOrderFront(nil)
        controller.content.focus(controller.content.focusedPane)
    }

    func closeWithoutRestoringFocus() {
        stopPollingTimers()
        model.exitDenialReasonMode()
        if model.statusMessage != nil {
            model.statusMessage = nil
        }
        panel?.orderOut(nil)
        sourceController = nil
    }

    func refreshItems() {
        let agents = SessionManager.shared.agentPanes(first: sourceController ?? SessionManager.shared.currentController)
        let built = AgentAttentionInboxBuilder.buildItems(
            from: agents,
            prompts: model.permissionStore.prompts
        )
        model.reconcileItems(primary: built.primary, working: built.working)
    }

    private func startPollingTimers() {
        stopPollingTimers()
        storeObserver = model.permissionStore.objectWillChange.sink { [weak self] _ in
            DispatchQueue.main.async {
                MainActor.assumeIsolated {
                    guard let self, self.isVisible else { return }
                    self.refreshItems()
                }
            }
        }
        let age = Timer(timeInterval: 1.0, repeats: true) { [weak self] _ in
            MainActor.assumeIsolated {
                guard let self, self.isVisible else { return }
                self.refreshItems()
            }
        }
        RunLoop.main.add(age, forMode: .common)
        refreshTimer = age

        let cap = Timer(timeInterval: 0.5, repeats: true) { [weak self] _ in
            MainActor.assumeIsolated {
                guard let self, self.isVisible else { return }
                self.model.pollSelectedCaptureIfNeeded()
            }
        }
        RunLoop.main.add(cap, forMode: .common)
        captureTimer = cap
    }

    private func stopPollingTimers() {
        storeObserver?.cancel()
        storeObserver = nil
        refreshTimer?.invalidate()
        refreshTimer = nil
        captureTimer?.invalidate()
        captureTimer = nil
    }

    private func buildPanel() -> InboxPanel {
        let rect = NSRect(x: 0, y: 0, width: 780, height: 490)
        let panel = InboxPanel(
            contentRect: rect,
            styleMask: [.borderless, .fullSizeContentView],
            backing: .buffered,
            defer: false
        )
        panel.isFloatingPanel = true
        panel.level = .floating
        panel.hasShadow = true
        panel.isOpaque = false
        panel.backgroundColor = .clear
        panel.delegate = self
        panel.hidesOnDeactivate = true
        panel.isReleasedWhenClosed = false

        let host = NSHostingController(rootView: AgentAttentionInboxView(model: model))
        host.sizingOptions = []
        host.view.frame = rect
        host.view.autoresizingMask = [.width, .height]
        panel.contentView = host.view
        self.hostingController = host

        panel.onKeyEvent = { [weak self, weak panel] event in
            guard let self, event.type == .keyDown else { return false }
            let mods = event.modifierFlags.intersection([.command, .control, .option, .shift])
            if mods == [.command, .shift],
               event.charactersIgnoringModifiers?.lowercased() == "i" {
                self.closeAndRestoreFocus()
                return true
            }
            if let tv = panel?.firstResponder as? NSTextView, tv.hasMarkedText() {
                return false
            }
            guard let input = Self.keyInput(for: event) else { return false }
            return self.model.handleKey(input)
        }

        self.panel = panel
        return panel
    }

    nonisolated static func keyInput(for event: NSEvent) -> InboxKeyInput? {
        let mods = event.modifierFlags.intersection([.command, .control, .option])
        if !mods.isEmpty { return nil }
        switch event.keyCode {
        case 126: return .upArrow
        case 125: return .downArrow
        case 36, 76: return .returnKey
        case 53: return .escape
        default:
            guard let chars = event.charactersIgnoringModifiers,
                  chars.count == 1,
                  let ch = chars.first else { return nil }
            return .character(ch)
        }
    }

    func windowDidResignKey(_ notification: Notification) {
        if isVisible {
            closeWithoutRestoringFocus()
        }
    }
}

// MARK: - SwiftUI Inbox View

extension SessionManager {
    /// ⌘⇧I: toggle the Global Cross-Host Agent Attention Inbox.
    func showAgentAttentionInbox() {
        AgentAttentionInboxController.shared.toggle()
    }
}

struct AgentAttentionInboxView: View {
    @ObservedObject var model: AgentAttentionInboxModel

    private var chrome: ChromeColors {
        _ = AgentStreamStore.shared.themeState.revision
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

    private func color(_ rgba: ChromeRGBA) -> Color {
        Color(nsColor: NSColor(chrome: rgba))
    }

    private var accentColor: Color { chrome.accent.map(color) ?? .accentColor }
    private var warningColor: Color { chrome.warning.map(color) ?? .orange }
    private var dangerColor: Color { chrome.danger.map(color) ?? .red }
    private var infoColor: Color { chrome.info.map(color) ?? .blue }

    var body: some View {
        let shape = RoundedRectangle(cornerRadius: ChromeRadius.window, style: .continuous)
        VStack(spacing: 0) {
            topBar
            Divider().overlay { color(chrome.divider) }

            if model.allItems.isEmpty {
                emptyState
            } else {
                HStack(spacing: 0) {
                    queueList
                        .frame(width: 280)
                    Divider().overlay { color(chrome.divider) }
                    detailPane
                        .frame(maxWidth: .infinity, maxHeight: .infinity)
                }
            }
        }
        .frame(width: 780, height: 490)
        .background(shape.fill(color(chrome.surfaceRaised)))
        .clipShape(shape)
        .overlay { shape.strokeBorder(color(chrome.strokeStrong), lineWidth: 0.75) }
    }

    private var topBar: some View {
        HStack(spacing: 10) {
            Image(systemName: "bell.badge.fill")
                .font(.system(size: 13, weight: .semibold))
                .foregroundStyle(model.primaryItems.isEmpty ? infoColor : warningColor)
            Text("Agent Attention Inbox")
                .font(.system(size: 13, weight: .semibold))
                .foregroundStyle(color(chrome.contentPrimary))

            if !model.primaryItems.isEmpty {
                Text("\(model.primaryItems.count)")
                    .font(.system(size: 11, weight: .semibold))
                    .foregroundStyle(color(chrome.contentPrimary))
                    .padding(.horizontal, 7)
                    .padding(.vertical, 1)
                    .background(Capsule(style: .continuous).fill(warningColor.opacity(0.2)))
            }

            Spacer()

            if let status = model.statusMessage, !status.isEmpty {
                Text(status)
                    .font(.system(size: 11))
                    .foregroundStyle(color(chrome.contentSecondary))
                    .lineLimit(1)
            }

            Button("Close (Esc)") {
                model.onDismissAndRestoreFocus()
            }
            .buttonStyle(.plain)
            .font(.system(size: 11))
            .foregroundStyle(color(chrome.contentSecondary))
        }
        .padding(.horizontal, 14)
        .padding(.vertical, 10)
        .background(color(chrome.surface))
    }

    private var emptyState: some View {
        VStack(spacing: 10) {
            Image(systemName: "checkmark.circle.fill")
                .font(.system(size: 30))
                .foregroundStyle(chrome.success.map(color) ?? .green)
            Text("All agents are clear")
                .font(.system(size: 14, weight: .semibold))
                .foregroundStyle(color(chrome.contentPrimary))
            Text("No agents are waiting for approval, input, or actively running.")
                .font(.system(size: 12))
                .foregroundStyle(color(chrome.contentSecondary))
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
    }

    private var queueList: some View {
        ScrollView {
            LazyVStack(alignment: .leading, spacing: 2) {
                ForEach(model.primaryItems) { item in
                    queueRow(item)
                }
                if !model.workingItems.isEmpty {
                    Text("Working")
                        .font(.system(size: 10.5, weight: .semibold))
                        .foregroundStyle(color(chrome.contentTertiary))
                        .textCase(.uppercase)
                        .padding(.horizontal, 10)
                        .padding(.top, model.primaryItems.isEmpty ? 6 : 12)
                        .padding(.bottom, 3)

                    ForEach(model.workingItems) { item in
                        queueRow(item)
                    }
                }
            }
            .padding(8)
        }
        .background(color(chrome.surface).opacity(0.6))
    }

    private func queueRow(_ item: AgentAttentionInboxItem) -> some View {
        let selected = model.selectedPane == item.pane
        return Button {
            model.selectPane(item.pane)
        } label: {
            HStack(alignment: .top, spacing: 8) {
                kindIcon(for: item.kind)
                    .padding(.top, 2)

                VStack(alignment: .leading, spacing: 3) {
                    HStack(spacing: 5) {
                        Text(item.agentName)
                            .font(.system(size: 12, weight: .semibold))
                            .foregroundStyle(color(chrome.contentPrimary))
                            .lineLimit(1)
                        if let host = item.hostLabel {
                            Text(host)
                                .font(.system(size: 10, weight: .medium))
                                .foregroundStyle(color(chrome.contentSecondary))
                                .padding(.horizontal, 5)
                                .padding(.vertical, 1)
                                .background(Capsule(style: .continuous).fill(color(chrome.control)))
                                .lineLimit(1)
                        }
                        Spacer(minLength: 2)
                        InboxRelativeAgeLabel(
                            item: item,
                            color: color(chrome.contentTertiary)
                        )
                    }

                    Text(item.title)
                        .font(.system(size: 11.5))
                        .foregroundStyle(color(chrome.contentPrimary))
                        .lineLimit(1)

                    HStack(spacing: 4) {
                        if let place = item.place {
                            Text(place)
                                .lineLimit(1)
                        }
                        if let ws = item.workspaceName {
                            Text("· \(ws)")
                                .lineLimit(1)
                        }
                    }
                    .font(.system(size: 10.5))
                    .foregroundStyle(color(chrome.contentSecondary))
                }
            }
            .padding(.horizontal, 9)
            .padding(.vertical, 7)
            .frame(maxWidth: .infinity, alignment: .leading)
            .background(
                RoundedRectangle(cornerRadius: 7, style: .continuous)
                    .fill(selected ? color(chrome.selected) : .clear)
            )
            .overlay {
                RoundedRectangle(cornerRadius: 7, style: .continuous)
                    .strokeBorder(selected ? color(chrome.selectedStroke) : .clear, lineWidth: 0.5)
            }
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
    }

    @ViewBuilder
    private func kindIcon(for kind: AgentAttentionKind) -> some View {
        switch kind {
        case .permission:
            Image(systemName: "exclamationmark.shield.fill")
                .font(.system(size: 12))
                .foregroundStyle(warningColor)
        case .question:
            Image(systemName: "questionmark.circle.fill")
                .font(.system(size: 12))
                .foregroundStyle(warningColor)
        case .failed:
            Image(systemName: "exclamationmark.triangle.fill")
                .font(.system(size: 12))
                .foregroundStyle(dangerColor)
        case .working:
            Image(systemName: "circle.dotted")
                .font(.system(size: 12))
                .foregroundStyle(infoColor)
        }
    }

    @ViewBuilder
    private var detailPane: some View {
        if let item = model.selectedItem {
            VStack(alignment: .leading, spacing: 10) {
                detailHeader(item)

                if case .permission(let prompt) = item.kind {
                    permissionPreviewCard(item: item, prompt: prompt)
                }

                // Live pane tail preview (`Capture { lines: 40, scrollback: false, ansi: false }`)
                VStack(alignment: .leading, spacing: 4) {
                    Text("Live Terminal Tail")
                        .font(.system(size: 10.5, weight: .semibold))
                        .foregroundStyle(color(chrome.contentTertiary))
                        .textCase(.uppercase)

                    ScrollView {
                        Text(model.capturePreviews[item.pane] ?? "Loading terminal output…")
                            .font(.system(size: 11, design: .monospaced))
                            .foregroundStyle(color(chrome.contentPrimary))
                            .textSelection(.enabled)
                            .frame(maxWidth: .infinity, alignment: .leading)
                            .padding(8)
                    }
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
                    .background(
                        RoundedRectangle(cornerRadius: 8, style: .continuous)
                            .fill(color(chrome.canvas))
                    )
                    .overlay {
                        RoundedRectangle(cornerRadius: 8, style: .continuous)
                            .strokeBorder(color(chrome.stroke), lineWidth: 0.5)
                    }
                }

                if model.isEditingDenialReason {
                    InboxDenialReasonBarView(
                        model: model,
                        draft: model.denialDraft,
                        validationError: model.validationError,
                        chrome: chrome,
                        dangerColor: dangerColor
                    )
                }

                triageFooter(item)
            }
            .padding(14)
        } else {
            emptyState
        }
    }

    private func detailHeader(_ item: AgentAttentionInboxItem) -> some View {
        HStack(spacing: 8) {
            VStack(alignment: .leading, spacing: 2) {
                HStack(spacing: 6) {
                    Text(item.agentName)
                        .font(.system(size: 13, weight: .semibold))
                        .foregroundStyle(color(chrome.contentPrimary))
                    if let host = item.hostLabel {
                        Text(host)
                            .font(.system(size: 10.5, weight: .medium))
                            .foregroundStyle(color(chrome.contentSecondary))
                            .padding(.horizontal, 6)
                            .padding(.vertical, 1)
                            .background(Capsule(style: .continuous).fill(color(chrome.control)))
                    }
                    Text(item.kind.badgeLabel)
                        .font(.system(size: 10.5, weight: .semibold))
                        .foregroundStyle(item.kind == .failed ? dangerColor : (item.kind == .working ? infoColor : warningColor))
                        .padding(.horizontal, 6)
                        .padding(.vertical, 1)
                        .background(Capsule(style: .continuous).fill(color(chrome.control)))
                }
                Text([item.place, item.workspaceName, item.detail].compactMap { $0 }.joined(separator: " · "))
                    .font(.system(size: 11))
                    .foregroundStyle(color(chrome.contentSecondary))
                    .lineLimit(1)
            }

            Spacer()

            Button("Jump to Pane (↩)") {
                model.onJumpToPane(item.pane)
            }
            .buttonStyle(.bordered)
            .controlSize(.small)
        }
    }

    private func permissionPreviewCard(item: AgentAttentionInboxItem, prompt: PermissionPrompt?) -> some View {
        let shape = RoundedRectangle(cornerRadius: 8, style: .continuous)
        return VStack(alignment: .leading, spacing: 6) {
            HStack(spacing: 6) {
                Image(systemName: "lock.shield")
                    .font(.system(size: 11.5, weight: .semibold))
                    .foregroundStyle(warningColor)
                Text(prompt?.title ?? item.agentName)
                    .font(.system(size: 12, weight: .semibold))
                    .foregroundStyle(color(chrome.contentPrimary))
                Spacer()
                if prompt?.hasVerbatimRequest != true {
                    Text("Unverified")
                        .font(.system(size: 10, weight: .medium))
                        .foregroundStyle(color(chrome.contentSecondary))
                }
            }

            if let verbatim = prompt?.trimmedVerbatimRequest {
                ScrollView {
                    Text(verbatim)
                        .font(.system(size: 11.5, design: .monospaced))
                        .foregroundStyle(color(chrome.contentPrimary))
                        .textSelection(.enabled)
                        .frame(maxWidth: .infinity, alignment: .leading)
                }
                .frame(maxHeight: 90)
                .fixedSize(horizontal: false, vertical: true)
            } else {
                Text("Exact tool command unavailable — inspect terminal before approving.")
                    .font(.system(size: 11.5))
                    .foregroundStyle(color(chrome.contentSecondary))
            }

            if let err = model.permissionErrors[item.pane] ?? model.permissionStore.lastErrors[item.pane], !err.isEmpty {
                Text(err)
                    .font(.system(size: 11))
                    .foregroundStyle(dangerColor)
            }
        }
        .padding(9)
        .background(shape.fill(color(chrome.surface)))
        .overlay { shape.strokeBorder(warningColor.opacity(0.45), lineWidth: 0.5) }
    }

    private func triageFooter(_ item: AgentAttentionInboxItem) -> some View {
        let caps = model.capabilities(for: item.pane.host)
        let supportsActions = caps.supportsPermissionActions
        let supportsInterrupt = caps.supportsAgentInterrupt

        return HStack(spacing: 8) {
            if case .permission(let prompt) = item.kind, let prompt {
                let canAllow = prompt.hasVerbatimRequest
                Button("[y] Allow Once") {
                    model.submitPermissionAction(.allowOnce, for: prompt)
                }
                .buttonStyle(.borderedProminent)
                .tint(accentColor)
                .controlSize(.small)
                .disabled(!canAllow)

                if supportsActions {
                    Button("[a] Allow Session") {
                        model.submitPermissionAction(.allowForSession, for: prompt)
                    }
                    .buttonStyle(.bordered)
                    .controlSize(.small)
                    .disabled(!canAllow)
                }

                Button("[n] Deny") {
                    model.submitPermissionAction(.deny, for: prompt)
                }
                .buttonStyle(.bordered)
                .controlSize(.small)

                if supportsActions {
                    Button("[r] Reason…") {
                        model.enterDenialReasonMode()
                    }
                    .buttonStyle(.bordered)
                    .controlSize(.small)
                }
            } else if (item.kind == .working || item.agentStatus == .working) && supportsInterrupt {
                Button("[x] Interrupt") {
                    model.interruptSelectedAgent()
                }
                .buttonStyle(.bordered)
                .controlSize(.small)
            }

            Spacer()

            Text("↑↓ / jk navigate · ↩ open · q close")
                .font(.system(size: 10.5))
                .foregroundStyle(color(chrome.contentTertiary))
        }
    }
}

/// Leaf 1 Hz clock view so ticking relative timestamps never invalidates the inbox root,
/// queue list, or 40-line terminal tail.
private struct InboxRelativeAgeLabel: View {
    let item: AgentAttentionInboxItem
    let color: Color

    var body: some View {
        if let updated = item.updatedAtMs, updated > 0 {
            TimelineView(.periodic(from: .now, by: 1)) { context in
                if let age = item.activityAge(now: context.date) {
                    Text(age)
                        .font(.system(size: 10, design: .monospaced))
                        .foregroundStyle(color)
                }
            }
        }
    }
}

/// Isolated denial-reason editor leaf bound directly to `AgentAttentionDenialDraftState`.
private struct InboxDenialReasonBarView: View {
    let model: AgentAttentionInboxModel
    @Bindable var draft: AgentAttentionDenialDraftState
    let validationError: String?
    let chrome: ChromeColors
    let dangerColor: Color

    @FocusState private var reasonFieldFocused: Bool

    private func color(_ rgba: ChromeRGBA) -> Color {
        Color(nsColor: NSColor(chrome: rgba))
    }

    var body: some View {
        let byteCount = draft.text.utf8.count
        VStack(alignment: .leading, spacing: 4) {
            if let err = validationError {
                Text(err)
                    .font(.system(size: 11))
                    .foregroundStyle(dangerColor)
            }
            HStack(spacing: 6) {
                TextField("Tell the agent why or what to do instead…", text: $draft.text)
                    .textFieldStyle(.plain)
                    .font(.system(size: 12))
                    .foregroundStyle(color(chrome.contentPrimary))
                    .focused($reasonFieldFocused)
                    .padding(.horizontal, 8)
                    .padding(.vertical, 5)
                    .background(
                        RoundedRectangle(cornerRadius: 6, style: .continuous)
                            .fill(color(chrome.canvas))
                    )
                    .overlay {
                        RoundedRectangle(cornerRadius: 6, style: .continuous)
                            .strokeBorder(color(chrome.strokeStrong), lineWidth: 0.5)
                    }
                    .onSubmit {
                        model.submitDenialReasonDraft()
                    }
                    .onExitCommand {
                        model.exitDenialReasonMode()
                    }
                if byteCount > 3500 {
                    Text("\(byteCount)/\(PermissionAction.maxDenialReasonBytes)")
                        .font(.system(size: 10.5, design: .monospaced))
                        .foregroundStyle(byteCount > PermissionAction.maxDenialReasonBytes ? dangerColor : color(chrome.contentSecondary))
                }
                Button("Send (↩)") {
                    model.submitDenialReasonDraft()
                }
                .buttonStyle(.borderedProminent)
                .tint(dangerColor)
                .controlSize(.small)

                Button("Cancel (Esc)") {
                    model.exitDenialReasonMode()
                }
                .buttonStyle(.bordered)
                .controlSize(.small)
            }
        }
        .onAppear {
            reasonFieldFocused = true
        }
    }
}
