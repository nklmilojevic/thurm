import Foundation
import Observation

struct ManagedProvider: Decodable, Identifiable, Equatable {
    let id, name: String
    let models, capabilities: [String]
    let available: Bool
    var fullAccessAvailable: Bool?
    var canRunFullAccess: Bool { id == "codex" && (fullAccessAvailable ?? available) }
    func supports(_ control: String) -> Bool { capabilities.contains(control) }
}

struct ManagedThread: Decodable, Identifiable, Equatable {
    let id, title, provider, status, cwd: String
    let model, parentId, taskId: String?
    let turnId: String?
    let resumable: Bool?
    let seq, pane: UInt64
    var pin, archived, unread: Bool?
    var queueCount: Int?
    var codexFullAccess: Bool?
    var observedTurn: String? { turnId?.isEmpty == false ? turnId : nil }
    var active: Bool { status == "running" || status == "waiting" }
}

struct ManagedEvent: Decodable, Identifiable, Equatable {
    struct Details: Decodable, Equatable {
        let decisionId: String?
        let choices: [String]?
        var itemId: String?
        var freeText: Bool?
    }
    let seq: UInt64
    let sessionId, turnId: String
    var kind, text: String
    let data: Details?
    var allowsFreeText: Bool {
        data?.choices?.isEmpty != false || (kind == "question" && data?.freeText == true)
    }
    var id: UInt64 { seq }
    var end: UInt64 { lastSeq ?? seq }
    var lastSeq: UInt64?
    private enum CodingKeys: String, CodingKey { case seq, sessionId, turnId, kind, text, data }
}

struct ManagedPage: Decodable {
    let thread: ManagedThread
    let events: [ManagedEvent]
    let more, reset: Bool
    var pending: ManagedEvent?
    var queue: [ManagedQueue.Entry]?
    var queueRevision: UInt64?
    var queuePaused: Bool?
}

struct ManagedCatalog: Decodable {
    let threads: [ManagedThread]
    let providers: [ManagedProvider]
    let persistent: Bool
    var features: [String]?
    var terminalPanes: [String: String]?

    func entryThread(pane: UInt64, allowSource: Bool) -> ManagedThread? {
        if let mapped = terminalPanes?[String(pane)] {
            return threads.first { $0.id == mapped }
        }
        guard allowSource, features?.contains("terminal") == true else { return nil }
        let matches = threads.lazy.filter { $0.pane == pane && $0.archived != true }.prefix(2)
        return matches.count == 1 ? matches.first : nil
    }
}

struct ManagedPreview: Decodable {
    let previewId, content, cwd: String
    let omissions: [String]
    let provider, model, isolation: String?
}

struct ManagedFailure: LocalizedError {
    let errorDescription: String?
    init(_ message: String) { errorDescription = message }
}

struct ManagedRequest {
    private var body: [String: Any]
    var payload: String { JSON.encode(body) }
    var isReceiptLookup: Bool { body["receipt_only"] as? Bool == true }
    var requestsFullAccess: Bool { body["codex_full_access"] as? Bool == true }
    var isMutation: Bool { body["operation_id"] != nil }

    func receiptLookup() -> Self {
        var lookup = self
        lookup.body["receipt_only"] = true
        return lookup
    }

    var envelope: [String: [String: String]] { ["ManagedChat": ["payload": payload]] }

    init(_ op: String, _ fields: [String: Any] = [:]) {
        var body = fields
        body.removeValue(forKey: "receipt_only")
        body["op"] = op
        if !["list", "page", "unsubscribe", "tasks", "result", "changes", "catalog", "terminal"].contains(op) {
            body["operation_id"] = UUID().uuidString
            body["issued_at_ms"] = Int64(Date().timeIntervalSince1970 * 1000)
        }
        self.body = body
    }

    static func unwrap(_ response: Any?) throws -> String {
        guard response != nil else { throw DeliveryUnknown() }
        let object = response as? [String: Any]
        if let error = (object?["error"] ?? object?["Error"]) as? String {
            // The FFI flattens transport failures and daemon rejections into the same field.
            if object?["error"] != nil && [
                "thurmd did not answer in time", "the host did not answer in time",
                "connection to thurmd lost", "the daemon's answer could not be read"
            ].contains(error) {
                throw DeliveryUnknown()
            }
            throw ManagedFailure(error)
        }
        guard let wrapper = object?["ManagedChat"] as? [String: Any],
              let json = wrapper["payload"] as? String else { throw ManagedFailure("Invalid managed chat response. Check history.") }
        return json
    }

    static func decode<T: Decodable>(_ json: String, as type: T.Type) throws -> T {
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        guard let reply = try? decoder.decode(T.self, from: Data(json.utf8)) else {
            throw ManagedFailure("Invalid managed chat payload. Check history.")
        }
        return reply
    }
}

struct DeliveryUnknown: LocalizedError {
    var errorDescription: String? { "No valid reply. Check history before retrying." }
}

struct ManagedHistory {
    private(set) var rows: [ManagedEvent] = []
    private(set) var cursor: UInt64 = 0
    private(set) var trimmed = false
    private var bytes = 0
    private var pendingDecision: ManagedEvent?

    mutating func apply(_ page: ManagedPage) throws {
        if page.reset { self = Self() }
        pendingDecision = page.pending
        for var event in page.events where event.seq > cursor {
            if (cursor != 0 || !page.reset) && event.seq - cursor != 1 {
                self = Self()
                throw ManagedFailure("Missing chat events. Resyncing…")
            }
            if cursor == 0 && event.seq > 1 { trimmed = true }
            cursor = event.seq
            bytes += event.text.utf8.count
            if let previous = rows.last, previous.turnId == event.turnId,
               previous.sessionId == event.sessionId,
               previous.data?.itemId == event.data?.itemId,
               previous.text.utf8.count + event.text.utf8.count <= 65536,
               event.kind == "delta", previous.kind == "assistant" {
                rows[rows.count - 1].text += event.text
                rows[rows.count - 1].lastSeq = cursor
            } else {
                if event.kind == "delta" { event.kind = "assistant" }
                rows.append(event)
            }
        }
        while rows.count > 4096 || bytes > 8 * 1024 * 1024 {
            guard !rows.isEmpty else { break }
            bytes -= rows.removeFirst().text.utf8.count
            trimmed = true
        }
    }

    func pending(for thread: ManagedThread?) -> ManagedEvent? {
        guard let thread, thread.status == "waiting", cursor == thread.seq else { return nil }
        if let pendingDecision {
            guard pendingDecision.turnId == thread.observedTurn,
                  pendingDecision.kind == "question" || pendingDecision.kind == "approval" else { return nil }
            return pendingDecision
        }
        return rows.last {
            (thread.turnId == nil || $0.turnId == thread.turnId) && ($0.kind == "question" || $0.kind == "approval")
        }
    }
}

struct ManagedDraft: Equatable {
    var text = ""
    var plan = false
    var effort = ""
    var images: [ManagedImage] = []

    var fullAccess = false
    var hasContent: Bool { !text.isEmpty || !images.isEmpty }

    var mention: String? {
        let token = text.reversed().prefix { !$0.isWhitespace }.reversed()
        guard token.first == "@", token.count < 256 else { return nil }
        return String(token.dropFirst())
    }

    mutating func completeMention(_ query: String, path: String) {
        guard mention == query else { return }
        text = String(text.dropLast(query.count)) + path + " "
    }

    func options(for provider: ManagedProvider) -> [String: Any] {
        var values: [String: Any] = [:]
        if provider.supports("effort"), !effort.isEmpty { values["effort"] = effort }
        if provider.supports("plan"), plan { values["plan"] = true }
        if provider.supports("images"), !images.isEmpty { values["images"] = images.map(\.data) }
        return values
    }
}

@MainActor @Observable
final class ManagedChat {
    typealias Transport = @MainActor (ManagedRequest) async throws -> String
    let pane: PaneKey
    private let transport: Transport
    private(set) var catalog: ManagedCatalog?
    private(set) var thread: ManagedThread?
    private(set) var history = ManagedHistory()
    private(set) var tasks: [ManagedThread] = []
    private(set) var offline: String?
    private(set) var busy = false
    private var answered: String?
    var decision: ManagedEvent? {
        guard let event = history.pending(for: thread), let id = event.data?.decisionId,
              id != answered, provider?.supports(event.kind == "approval" ? "approval" : "questions") == true else {
            return nil
        }
        return event
    }
    var failure: String?
    var providerId = "" {
        didSet {
            guard oldValue != providerId, thread == nil else { return }
            cancelImageImport()
            model = ""
            draft.effort = ""
        }
    }
    var model = "" {
        didSet { if oldValue != model { draft.effort = "" } }
    }
    struct QueueEdit: Equatable {
        let snapshot: ManagedQueue
        let id: String
        var text: String
    }
    var queueEdit: QueueEdit?
    private(set) var serverQueue: ManagedQueue?
    private var discovery: (scope: ManagedScope, value: ManagedDiscovery)?

    func supports(_ feature: String) -> Bool { catalog?.features?.contains(feature) == true }

    func scope(for id: String) -> ManagedScope? {
        guard visible, supports("catalog"), !id.isEmpty else { return nil }
        return ManagedScope(provider: id, threadId: thread?.id,
                            cwd: thread?.cwd ?? SessionManager.shared.panes[pane]?.cwd, refresh: refresh)
    }

    var currentScope: ManagedScope? { scope(for: provider?.id ?? "") }
    var metadata: ManagedDiscovery? { discovery?.scope == currentScope ? discovery?.value : nil }
    var efforts: [String] {
        if !supports("catalog") || (provider?.id == "claude" && metadata?.models.isEmpty != false) {
            return ["low", "medium", "high"]
        }
        let selected = thread == nil ? model : thread?.model ?? ""
        return metadata?.models.first { $0.id == selected }?.efforts ?? []
    }

    func lookup(_ scope: ManagedScope) async throws -> ManagedDiscovery {
        var fields: [String: Any] = ["provider": scope.provider]
        if let id = scope.threadId { fields["thread_id"] = id }
        else { fields["pane"] = pane.number }
        return try ManagedRequest.decode(await transport(ManagedRequest("catalog", fields)), as: ManagedDiscovery.self)
    }

    func refreshDiscovery(_ scope: ManagedScope?) async {
        guard let scope, scope == currentScope else { return }
        let value = try? await lookup(scope)
        guard !Task.isCancelled, scope == currentScope else { return }
        discovery = value.map { (scope, $0) }
        if provider?.supports("effort") != true || !efforts.contains(draft.effort) { draft.effort = "" }
    }

    func changes(for id: String) async throws -> ManagedChanges {
        guard supports("changes") else { throw ManagedFailure("Changes unavailable.") }
        return try ManagedRequest.decode(await transport(ManagedRequest("changes", ["thread_id": id])), as: ManagedChanges.self)
    }

    private var currentDraft = ManagedDraft()
    var draft: ManagedDraft {
        get { currentDraft }
        set {
            var edited = newValue
            if !edited.hasContent {
                edited.fullAccess = false
            } else if !currentDraft.hasContent && thread == nil {
                edited.fullAccess = codexFullAccess
            }
            currentDraft = edited
        }
    }
    private(set) var imageImport: UUID?

    func cancelImageImport() { imageImport = nil }

    func beginImageImport() -> UUID {
        let token = UUID()
        imageImport = token
        return token
    }

    func finishTextImport(_ token: UUID, text: String?) {
        guard token == imageImport else { return }
        imageImport = nil
        guard queued == nil, !busy else { return }
        guard let text, !text.isEmpty, draft.text.utf8.count + text.utf8.count + (draft.text.isEmpty ? 0 : 1) <= 32768 else {
            failure = "Choose a UTF-8 text file that fits in the 32 KiB draft."
            return
        }
        draft.text += (draft.text.isEmpty ? "" : "\n") + text
    }

    func finishImageImport(_ token: UUID, images additions: [ManagedImage]) {
        guard token == imageImport else { return }
        imageImport = nil
        guard queued == nil, !busy else { return }
        guard !additions.isEmpty else { failure = "Choose valid PNG or JPEG files up to 2 MiB each."; return }
        let images = draft.images + additions
        guard images.count <= 4, JSON.encode(images.map(\.data)).utf8.count < 4 * 1024 * 1024 else {
            failure = "Choose up to four images. The encoded message must fit within 4 MiB."
            return
        }
        draft.images = images
    }
    var preview: ManagedPreview?
    var result: String?
    var visible = true {
        didSet {
            if !visible && oldValue {
                restoreQueued()
                refresh = UUID()
            }
        }
    }
    var refresh = UUID()
    private var followUp: (draft: ManagedDraft, turn: String)?
    var queued: ManagedDraft? { followUp?.draft }
    var unsupportedPlan: Bool { draft.plan && provider?.supports("plan") != true }

    var canAttachImages: Bool {
        guard providerAvailable, provider?.supports("images") == true else { return false }
        guard let thread else { return true }
        return !needsHandoff && thread.observedTurn != nil && !(thread.active && supports("queue"))
    }

    var needsHandoff: Bool {
        guard let thread else { return false }
        return provider?.supports("resume_session") == false || (!thread.active && thread.resumable == false)
    }
    private var drafts: [String: ManagedDraft] = [:]
    private var draftOrder: [String] = []
    private var revision = 0
    private var retryAction: (() -> Void)?
    var canRetry: Bool { retryAction != nil }
    var provider: ManagedProvider? {
        catalog?.providers.first { $0.id == (thread?.provider ?? providerId) }
    }

    private let defaults: UserDefaults
    private var providerKey: String { "chat.provider.\(pane.host)" }

    private var accessKey: String { "chat.codexFullAccess.\(pane.host)" }
    private var prefersFullAccess = true

    var showsAccessPicker: Bool {
        thread == nil && provider?.id == "codex" && supports("codex_access")
    }

    var hostAllowsFullAccess: Bool { supports("codex_access") && supports("codex_full_access") }
    var allowsFullAccess: Bool { thread == nil && hostAllowsFullAccess && provider?.canRunFullAccess == true }

    func canSelect(_ item: ManagedProvider) -> Bool {
        item.available || (hostAllowsFullAccess && item.canRunFullAccess)
    }

    var providerAvailable: Bool {
        codexFullAccess ? provider?.canRunFullAccess == true : provider?.available == true
    }

    var codexFullAccess: Bool {
        if let thread { return thread.provider == "codex" && thread.codexFullAccess == true }
        return allowsFullAccess && (draft.hasContent ? draft.fullAccess : prefersFullAccess)
    }

    func chooseFullAccess(_ full: Bool) {
        guard allowsFullAccess, !busy, !canRetry, !needsOutcomeCheck else { return }
        if draft.hasContent { draft.fullAccess = full }
        prefersFullAccess = full
        defaults.set(full, forKey: accessKey)
    }

    func chooseProvider(_ id: String) {
        guard thread == nil, !busy, !canRetry,
              catalog?.providers.contains(where: { $0.id == id && canSelect($0) }) == true else { return }
        providerId = id
        defaults.set(id, forKey: providerKey)
    }

    // A temporary fallback must never overwrite a deliberate choice.
    func restoreProvider() {
        guard let catalog, !busy, !canRetry, imageImport == nil,
              providerId.isEmpty || (thread == nil && draft == ManagedDraft() && model.isEmpty) else { return }
        prefersFullAccess = defaults.object(forKey: accessKey) as? Bool ?? true
        let preferred = defaults.string(forKey: providerKey)
        providerId = catalog.providers.first { canSelect($0) && $0.id == preferred }?.id
            ?? catalog.providers.first(where: { canSelect($0) })?.id ?? ""
    }

    init(pane: PaneKey, defaults: UserDefaults = .standard, transport: Transport? = nil) {
        self.pane = pane
        self.defaults = defaults
        self.transport = transport ?? { request in
            let core = Core.shared
            guard core.isConnected(pane.host), core.hasCapability(pane.host, "managed-chat-v2") else {
                throw ManagedFailure("Chat unavailable. Waiting for this host…")
            }
            let epoch = core.connectionEpoch(for: pane.host)
            return try await withCheckedThrowingContinuation { continuation in
                core.requestAsync(object: request.envelope, host: pane.host, timeout: 15) { reply in
                    continuation.resume(with: Result {
                        try ManagedRequest.unwrap(core.connectionEpoch(for: pane.host) == epoch ? reply : nil)
                    })
                }
            }
        }
    }

    private enum Source { case automatic, managed, terminal }
    private var source = Source.automatic
    private(set) var terminalDraft = ComposerDraftState()
    @ObservationIgnored private var terminalAgent: AgentState?

    func updateTerminalAgent(_ agent: AgentState?) {
        if let old = terminalAgent, old.kind != agent?.kind ||
            (old.sessionId != nil && agent?.sessionId != nil && old.sessionId != agent?.sessionId) {
            terminalDraft = ComposerDraftState()
            if source == .terminal { source = .automatic }
        }
        terminalAgent = agent
    }

    private(set) var entering = false

    private var hasNativeSelection: Bool {
        thread != nil || draft != ManagedDraft() || imageImport != nil || !model.isEmpty ||
            busy || canRetry || needsOutcomeCheck
    }

    var prefersTerminal: Bool {
        source == .terminal || (source == .automatic && !hasNativeSelection)
    }

    func enterChat(hasAgent: Bool) -> Bool {
        updateTerminalAgent(SessionManager.shared.panes[pane]?.agent)
        entering = true
        return !hasAgent || !prefersTerminal
    }

    func chooseSource(managed: Bool) {
        entering = false
        source = managed ? .managed : .terminal
        refresh = UUID()
    }

    // Resolve once on entry. Later list refreshes must respect New Chat and manual switches.
    func resolveEntry(_ list: ManagedCatalog, hasAgent: Bool) -> Bool {
        guard entering else { return false }
        entering = false
        let allowSource = !hasAgent && source == .automatic && !hasNativeSelection
        guard !busy, !canRetry, !needsOutcomeCheck,
              let target = list.entryThread(pane: pane.id, allowSource: allowSource) else { return false }
        select(target)
        return thread?.id == target.id
    }

    func checkTerminalMapping() async -> Bool {
        guard entering, visible else { return false }
        let token = refresh
        guard let list = try? ManagedRequest.decode(await transport(ManagedRequest("list")), as: ManagedCatalog.self),
              !Task.isCancelled, token == refresh, visible else { return false }
        return resolveEntry(list, hasAgent: true)
    }

    private struct TerminalReply: Decodable { let pane: UInt64 }
    private(set) var openingTerminal = false

    func openTerminal(reveal: (PaneKey) async -> Void) async {
        guard supports("terminal"), visible, let thread, !openingTerminal, !busy, !canRetry else { return }
        openingTerminal = true
        defer { openingTerminal = false }
        let token = refresh
        do {
            let request = ManagedRequest("terminal", ["thread_id": thread.id])
            let reply = try ManagedRequest.decode(await transport(request), as: TerminalReply.self)
            guard token == refresh, visible, !Task.isCancelled, supports("terminal") else { return }
            await reveal(PaneKey(pane.host, reply.pane))
        } catch {
            if token == refresh, visible, !Task.isCancelled { failure = error.localizedDescription }
        }
    }

    func newChat() {
        select(nil)
        restoreProvider()
    }

    func select(_ next: ManagedThread?) {
        guard queued == nil, !canRetry else { return }
        if thread == nil, next != nil, recoveredDrafts.count >= 32, !draft.text.isEmpty || !draft.images.isEmpty {
            failure = "Draft storage is full. Send or clear the current draft before opening another conversation."
            return
        }
        let key = thread?.id ?? ""
        let destination = next?.id ?? ""
        if key != destination {
            if drafts.count >= 32, drafts[destination] == nil, draft != ManagedDraft() {
                failure = "Draft storage is full. Send or clear this draft before switching conversations."
                return
            }
            serverQueue = nil
            history = ManagedHistory()
            answered = nil
            tasks = []
            draftOrder.removeAll { $0 == key || $0 == destination }
            if draft != ManagedDraft() {
                drafts[key] = draft
                draftOrder.append(key)
            }
            currentDraft = drafts.removeValue(forKey: destination) ?? ManagedDraft()
        }
        imageImport = nil
        thread = next
        entering = false
        source = .managed
        if next == nil && providerId.isEmpty { restoreProvider() }
        preview = nil
        result = nil
        discardError()
        revision &+= 1
        refresh = UUID()
    }

    struct Recovery: Identifiable {
        let id = UUID()
        let title: String
        let draft: ManagedDraft
    }
    private(set) var recoveredDrafts: [Recovery] = []

    private func recoverOrphans(in list: ManagedCatalog) {
        let ids = Set(list.threads.map(\.id))
        // Reserve room for the visible conversation if a library draft is also saved.
        let limit = drafts[""] == nil ? 32 : 31
        for id in draftOrder where !id.isEmpty && !ids.contains(id) {
            guard recoveredDrafts.count < limit else { break }
            guard let saved = drafts.removeValue(forKey: id) else { continue }
            let title = catalog?.threads.first { $0.id == id }?.title ?? "Deleted conversation"
            recoveredDrafts.append(Recovery(title: title, draft: saved))
        }
        draftOrder.removeAll { drafts[$0] == nil }
    }

    func recover(_ id: UUID) {
        guard thread == nil, !busy, !canRetry, imageImport == nil,
              let index = recoveredDrafts.firstIndex(where: { $0.id == id }) else { return }
        let selected = recoveredDrafts.remove(at: index)
        if draft != ManagedDraft() {
            recoveredDrafts.append(Recovery(title: "Previous draft", draft: draft))
        }
        currentDraft = selected.draft
    }

    private func returnToLibrary() {
        restoreQueued()
        let title = thread?.title ?? "Conversation"
        let unsent = draft
        draft = ManagedDraft()
        select(nil)
        if draft.text.isEmpty && draft.images.isEmpty {
            if unsent != ManagedDraft() { currentDraft = unsent }
        } else if unsent != ManagedDraft() {
            recoveredDrafts.append(Recovery(title: title, draft: unsent))
        }
    }

    private func recoverMissingThread() {
        returnToLibrary()
        offline = nil
        failure = "This conversation is no longer available on the host."
    }

    func poll() async {
        guard visible else { return }
        let subscription = UUID().uuidString
        var registered = false
        var firstCatalog = true
        var untilRefresh = 0
        let token = refresh
        while !Task.isCancelled && token == refresh {
            let version = revision
            do {
                if untilRefresh <= 0 {
                    let list = try ManagedRequest.decode(await transport(ManagedRequest("list")), as: ManagedCatalog.self)
                    guard token == refresh, !Task.isCancelled else { break }
                    if version != revision { continue }
                    recoverOrphans(in: list)
                    catalog = list
                    if !supports("queue") { serverQueue = nil }
                    if supports("queue") && queued != nil { restoreQueued() }
                    if resolveEntry(list, hasAgent: SessionManager.shared.panes[pane]?.agent != nil) { break }
                    if firstCatalog || providerId.isEmpty { restoreProvider() }
                    firstCatalog = false
                    if let thread {
                        if !list.threads.contains(where: { $0.id == thread.id }), !busy, !canRetry {
                            recoverMissingThread()
                            break
                        }
                        let children = try ManagedRequest.decode(
                            await transport(ManagedRequest("tasks", ["thread_id": thread.id])), as: Children.self)
                        guard token == refresh, !Task.isCancelled else { break }
                        tasks = children.tasks
                    }
                    untilRefresh = 5
                }
                if let thread {
                    let request = ManagedRequest("page", [
                        "thread_id": thread.id, "subscription_id": subscription,
                        "after": history.cursor, "limit": 100
                    ])
                    registered = true
                    let page = try ManagedRequest.decode(await transport(request), as: ManagedPage.self)
                    guard token == refresh, !Task.isCancelled, page.thread.id == thread.id else { break }
                    if version != revision { continue }
                    try history.apply(page)
                    if page.thread.status != "waiting" { answered = nil }
                    self.thread = page.thread
                    serverQueue = supports("queue") ? ManagedQueue(page) : nil
                    offline = nil
                    if queued != nil && (page.reset || followUp?.turn != page.thread.observedTurn ||
                                         thread.provider != page.thread.provider) {
                        restoreQueued()
                    }
                    if page.more && !page.events.isEmpty { continue }
                    if let prior = followUp?.turn, !page.thread.active, !busy {
                        restoreQueued()
                        if page.thread.status == "completed", history.cursor == page.thread.seq,
                           !canRetry, providerAvailable, !needsHandoff {
                            send(after: prior)
                        }
                    }
                }
                offline = nil
                untilRefresh -= 1
            } catch {
                guard token == refresh, !Task.isCancelled else { break }
                restoreQueued()
                if let rejection = error as? ManagedFailure, rejection.errorDescription == "unknown thread",
                   thread != nil, version == revision, !busy, !canRetry {
                    recoverMissingThread()
                    break
                }
                offline = error.localizedDescription
                untilRefresh = 0
            }
            try? await Task.sleep(for: .milliseconds(offline != nil ? 2500 : thread?.active == true ? 450 : 1200))
        }
        if token == refresh { restoreQueued() }
        if registered {
            _ = try? await transport(ManagedRequest("unsubscribe", ["subscription_id": subscription]))
        }
    }

    private struct Children: Decodable { let tasks: [ManagedThread] }
    private struct Outcome: Decodable {
        let thread: ManagedThread?
    }
    private struct TaskResult: Decodable {
        let threadId, status, text: String
        let error: String?
        let truncated: Bool?
    }

    private(set) var needsOutcomeCheck = false

    func confirmOutcomeChecked() {
        needsOutcomeCheck = false
        discardError()
    }

    func discardError() {
        guard !canRetry else { return }
        failure = nil
    }

    func checkOutcomeManually() {
        guard canRetry, !busy else { return }
        needsOutcomeCheck = true
        retryAction = nil
        restoreQueued()
        failure = nil
    }

    func retry() {
        guard !busy else { return }
        let action = retryAction
        retryAction = nil
        action?()
    }

    private func perform<T: Decodable>(_ request: ManagedRequest, as type: T.Type,
                                        success: @escaping (T) -> Void) {
        guard !busy, !canRetry, !needsOutcomeCheck || !request.isMutation else { return }
        busy = true
        discardError()
        let origin = thread?.id
        Task { [weak self] in
            guard let self else { return }
            defer { busy = false }
            do {
                if !request.isReceiptLookup && request.requestsFullAccess && !allowsFullAccess {
                    throw ManagedFailure("Full Access is no longer available on this host. Check conversation history.")
                }
                let response = try ManagedRequest.decode(await transport(request), as: type)
                guard origin == thread?.id else { return }
                revision &+= 1
                success(response)
            } catch {
                guard origin == thread?.id else { return }
                failure = error.localizedDescription
                if request.isMutation, let message = (error as? ManagedFailure)?.errorDescription,
                   message.hasPrefix("No receipt available") || message.hasPrefix("Chat request expired") {
                    restoreQueued()
                    needsOutcomeCheck = true
                } else if request.isReceiptLookup || (error is DeliveryUnknown && request.isMutation) {
                    retryAction = { [weak self] in
                        self?.perform(request.receiptLookup(), as: type, success: success)
                    }
                }
            }
        }
    }

    func restoreQueued() {
        guard let queued else { return }
        draft = queued
        followUp = nil
    }

    func send(steer: Bool = false, observedTurn: String? = nil, after: String? = nil) {
        guard !busy, !canRetry, !needsOutcomeCheck, queued == nil, imageImport == nil else { return }
        if let observedTurn, observedTurn != thread?.observedTurn || thread?.active != true { return }
        if unsupportedPlan && provider != nil {
            failure = "This provider cannot use plan mode. Turn it off before sending."
            return
        }
        if steer && (provider?.supports("steer") != true || !draft.images.isEmpty) { return }
        guard draft.text.utf8.count <= 32768 else { failure = "Message exceeds 32 KiB."; return }
        guard !draft.text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else { return }
        if !steer && needsHandoff {
            failure = "Use Hand off → Continue to start a new session."
            return
        }
        if thread?.active == true && !steer {
            guard let turn = thread?.observedTurn else { return }
            if supports("queue") {
                guard draft.images.isEmpty, !draft.plan, draft.effort.isEmpty else {
                    failure = "The host queue accepts plain text only. Remove images and reset plan and effort."
                    return
                }
                guard let queue = serverQueue, queue.turn == turn else {
                    failure = "Waiting for the latest queue."
                    return
                }
                updateQueue(queue, .add(draft.text))
                return
            }
            followUp = (draft, turn)
            draft = ManagedDraft()
            return
        }
        guard let provider, providerAvailable else { return }
        guard draft.images.count <= 4, draft.images.isEmpty || provider.supports("images") else {
            failure = "Remove unsupported images before sending."
            return
        }
        guard steer || draft.effort.isEmpty || (provider.supports("effort") && efforts.contains(draft.effort)) else {
            failure = "Reset effort or select a supported model."
            return
        }
        let sent = draft
        var fields: [String: Any] = ["text": sent.text]
        if steer {
            guard let turn = thread?.observedTurn, thread?.active == true else { return }
            fields["turn_id"] = turn
        }
        if let after {
            fields["after_turn_id"] = after
        } else if !steer, let thread {
            guard let turn = thread.observedTurn else {
                failure = "Refresh the conversation before sending. The host did not identify the last turn."
                return
            }
            fields["expected_turn_id"] = turn
        }
        if !steer { fields["options"] = draft.options(for: provider) }
        if let thread { fields["thread_id"] = thread.id }
        else {
            fields["pane"] = pane.number
            fields["provider"] = provider.id
            if codexFullAccess { fields["codex_full_access"] = true }
            if !model.isEmpty { fields["model"] = model }
        }
        let op = thread == nil ? "start" : steer ? "steer" : "submit"
        let request = ManagedRequest(op, fields)
        guard request.receiptLookup().payload.utf8.count < 4 * 1024 * 1024 else {
            failure = "Encoded message exceeds 4 MiB. Remove an image or shorten the message."
            return
        }
        perform(request, as: Outcome.self) { [weak self] reply in
            guard let self else { return }
            if op == "start" && reply.thread == nil {
                self.failure = "Missing new conversation. Check history before sending again."
                return
            }
            if self.draft == sent {
                self.draft.text = ""
                self.draft.images = []
            }
            if op == "start", let next = reply.thread { self.select(next) }
            if op == "submit", let next = reply.thread, next.id == self.thread?.id { self.thread = next }
        }
    }

    func updateQueue(_ snapshot: ManagedQueue, _ action: ManagedQueue.Action) {
        guard supports("queue"), snapshot.threadId == thread?.id, snapshot == serverQueue,
              snapshot.turn == thread?.observedTurn else {
            failure = "Queue changed. Check the latest items before editing."
            return
        }
        let sent = draft
        perform(snapshot.request(action), as: Outcome.self) { [weak self] reply in
            guard let self, reply.thread?.id == snapshot.threadId else { return }
            if case .add = action, self.draft == sent { self.draft = ManagedDraft() }
            if case let .edit(id, text) = action,
               self.queueEdit == QueueEdit(snapshot: snapshot, id: id, text: text) {
                self.queueEdit = nil
            }
            self.serverQueue = nil
            self.refresh = UUID()
        }
    }

    enum Organization: String { case pin, archived, unread }

    func organize(_ target: ManagedThread, _ key: Organization, _ value: Bool) {
        guard supports("library") else { return }
        let request = ManagedRequest("organize", ["thread_id": target.id, key.rawValue: value])
        perform(request, as: Outcome.self) { [weak self] reply in
            guard let self, let updated = reply.thread, updated.id == target.id else { return }
            if self.thread?.id == target.id { self.thread = updated }
            if let index = self.tasks.firstIndex(where: { $0.id == target.id }) { self.tasks[index] = updated }
            self.refresh = UUID()
        }
    }

    static func validAnswer(_ answer: String) -> Bool {
        answer.utf8.count <= 4096 && !answer.utf8.contains(0) && !answer.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
    }

    func control(_ op: String, fields: [String: Any] = [:]) {
        guard let thread else { return }
        guard !canRetry else { return }
        var payload = fields
        if op == "respond" {
            guard let answer = fields["answer"] as? String, Self.validAnswer(answer) else { return }
        }
        if op == "interrupt" {
            restoreQueued()
            guard thread.active, let turn = thread.observedTurn else { return }
            if let observed = fields["turn_id"] as? String, observed != turn { return }
            payload["turn_id"] = turn
        }
        if op == "cancel" {
            guard let turn = fields["turn_id"] as? String, !turn.isEmpty else { return }
        }
        if op != "cancel" { payload["thread_id"] = thread.id }
        perform(ManagedRequest(op, payload), as: Outcome.self) { [weak self] _ in
            if op == "respond" { self?.answered = fields["decision_id"] as? String }
            if op == "delete" {
                self?.returnToLibrary()
            }
        }
    }

    func prepare(_ fields: [String: Any]) {
        perform(ManagedRequest("preview", fields), as: ManagedPreview.self) { [weak self] in self?.preview = $0 }
    }

    func commit(_ preview: ManagedPreview, continuing sourceDraft: ManagedDraft? = nil) {
        perform(ManagedRequest("commit", ["preview_id": preview.previewId]), as: Outcome.self) { [weak self] in
            guard let self, let next = $0.thread else { return }
            if next.id == self.thread?.id, let sourceDraft, sourceDraft.images.isEmpty, self.draft == sourceDraft {
                self.draft = ManagedDraft()
            }
            self.select(next)
        }
    }

    func showResult(_ task: ManagedThread) {
        guard let id = task.taskId else { return }
        result = nil
        perform(ManagedRequest("result", ["task_id": id]), as: TaskResult.self) { [weak self] reply in
            guard reply.threadId == task.id else {
                self?.failure = "Result belongs to a different task."
                return
            }
            var lines = ["\(task.title) · \(reply.status)"]
            if let error = reply.error, !error.isEmpty { lines.append(error) }
            if reply.truncated == true { lines.append("Earlier output unavailable.") }
            if !reply.text.isEmpty { lines.append(reply.text) }
            self?.result = lines.joined(separator: "\n")
        }
    }
}
