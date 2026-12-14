import Foundation
import Observation

struct ManagedProvider: Decodable, Identifiable, Equatable {
    let id, name: String
    let models, capabilities: [String]
    let available: Bool
    func supports(_ control: String) -> Bool { capabilities.contains(control) }
}

struct ManagedThread: Decodable, Identifiable, Equatable {
    let id, title, provider, status, cwd: String
    let model, parentId, taskId: String?
    let turnId: String?
    let resumable: Bool?
    let seq, pane: UInt64
    var observedTurn: String? { turnId?.isEmpty == false ? turnId : nil }
    var active: Bool { status == "running" || status == "waiting" }
}

struct ManagedEvent: Decodable, Identifiable, Equatable {
    struct Details: Decodable, Equatable {
        let decisionId: String?
        let choices: [String]?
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
}

struct ManagedCatalog: Decodable {
    let threads: [ManagedThread]
    let providers: [ManagedProvider]
    let persistent: Bool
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
        if !["list", "page", "unsubscribe", "tasks", "result"].contains(op) {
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
               previous.text.utf8.count + event.text.utf8.count <= 65536,
               (event.kind == "delta" && previous.kind == "assistant")
                || (event.kind == "tool" && previous.kind == "tool") {
                if event.kind == "tool" {
                    rows[rows.count - 1].text += "\n"
                    bytes += 1
                }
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
    var image: String?
    var filename: String?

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
        if provider.supports("images"), let image { values["images"] = [image] }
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
    var providerId = ""
    var model = ""
    var draft = ManagedDraft()
    private(set) var imageImport: UUID?

    func cancelImageImport() { imageImport = nil }

    func beginImageImport() -> UUID {
        let token = UUID()
        imageImport = token
        return token
    }

    func finishImageImport(_ token: UUID, data: String?, name: String) {
        guard token == imageImport else { return }
        imageImport = nil
        guard queued == nil, !busy else { return }
        guard let data else { failure = "Choose a valid PNG or JPEG up to 2 MiB."; return }
        draft.filename = name
        draft.image = data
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

    init(pane: PaneKey, transport: Transport? = nil) {
        self.pane = pane
        self.transport = transport ?? { request in
            let core = Core.shared
            guard core.isConnected(pane.host), core.hasCapability(pane.host, "managed-chat-v2") else {
                throw ManagedFailure("Managed chat unavailable. Waiting for this host…")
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

    func select(_ next: ManagedThread?) {
        guard queued == nil, !canRetry else { return }
        if thread == nil, next != nil, recoveredDrafts.count >= 32, !draft.text.isEmpty || draft.image != nil {
            failure = "Draft storage is full. Send or clear the current draft before opening another conversation."
            return
        }
        let key = thread?.id ?? ""
        let destination = next?.id ?? ""
        if key != destination {
            history = ManagedHistory()
            answered = nil
            tasks = []
            draftOrder.removeAll { $0 == key || $0 == destination }
            if draft != ManagedDraft() {
                drafts[key] = draft
                draftOrder.append(key)
            }
            if draftOrder.count > 32 { drafts[draftOrder.removeFirst()] = nil }
            draft = drafts.removeValue(forKey: destination) ?? ManagedDraft()
        }
        imageImport = nil
        thread = next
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

    func recover(_ id: UUID) {
        guard thread == nil, !busy, !canRetry, imageImport == nil,
              let index = recoveredDrafts.firstIndex(where: { $0.id == id }) else { return }
        let selected = recoveredDrafts.remove(at: index)
        if draft != ManagedDraft() {
            recoveredDrafts.append(Recovery(title: "Previous draft", draft: draft))
        }
        draft = selected.draft
    }

    private func returnToLibrary() {
        restoreQueued()
        let title = thread?.title ?? "Conversation"
        let unsent = draft
        draft = ManagedDraft()
        select(nil)
        if draft.text.isEmpty && draft.image == nil {
            if unsent != ManagedDraft() { draft = unsent }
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
        var untilRefresh = 0
        let token = refresh
        while !Task.isCancelled && token == refresh {
            let version = revision
            do {
                if untilRefresh <= 0 {
                    let list = try ManagedRequest.decode(await transport(ManagedRequest("list")), as: ManagedCatalog.self)
                    guard token == refresh, !Task.isCancelled else { break }
                    if version != revision { continue }
                    catalog = list
                    if providerId.isEmpty { providerId = list.providers.first(where: \.available)?.id ?? "" }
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
                    offline = nil
                    if queued != nil && (page.reset || followUp?.turn != page.thread.observedTurn ||
                                         thread.provider != page.thread.provider) {
                        restoreQueued()
                    }
                    if page.more && !page.events.isEmpty { continue }
                    if let prior = followUp?.turn, !page.thread.active, !busy {
                        restoreQueued()
                        if page.thread.status == "completed", history.cursor == page.thread.seq,
                           !canRetry, provider?.available == true, !needsHandoff {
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
        if steer && (provider?.supports("steer") != true || draft.image != nil) { return }
        guard draft.text.utf8.count <= 32768 else { failure = "Message exceeds 32 KiB."; return }
        guard !draft.text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else { return }
        if !steer && needsHandoff {
            failure = "Use Hand off → Continue to start a new session."
            return
        }
        if thread?.active == true && !steer {
            guard let turn = thread?.observedTurn else { return }
            followUp = (draft, turn)
            draft = ManagedDraft()
            return
        }
        guard let provider, provider.available else { return }
        let sent = draft
        var fields: [String: Any] = ["text": sent.text]
        if steer {
            guard let turn = thread?.observedTurn, thread?.active == true else { return }
            fields["turn_id"] = turn
        }
        if let after {
            fields["after_turn_id"] = after
        } else if !steer, let turn = thread?.observedTurn {
            fields["expected_turn_id"] = turn
        }
        if !steer { fields["options"] = draft.options(for: provider) }
        if let thread { fields["thread_id"] = thread.id }
        else {
            fields["pane"] = pane.number
            fields["provider"] = provider.id
            if !model.isEmpty { fields["model"] = model }
        }
        let op = thread == nil ? "start" : steer ? "steer" : "submit"
        perform(ManagedRequest(op, fields), as: Outcome.self) { [weak self] reply in
            guard let self else { return }
            if op == "start" && reply.thread == nil {
                self.failure = "Missing new conversation. Check history before sending again."
                return
            }
            if self.draft == sent {
                self.draft.text = ""
                self.draft.image = nil
                self.draft.filename = nil
            }
            if op == "start", let next = reply.thread { self.select(next) }
            if op == "submit", let next = reply.thread, next.id == self.thread?.id { self.thread = next }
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

    func commit(_ preview: ManagedPreview) {
        perform(ManagedRequest("commit", ["preview_id": preview.previewId]), as: Outcome.self) { [weak self] in
            if let next = $0.thread { self?.select(next) }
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
